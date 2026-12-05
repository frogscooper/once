"""Storage for effect records: the Store protocol and the SQLite store."""

from __future__ import annotations

import enum
import re
import sqlite3
import threading
import time
from collections.abc import Iterable, Sequence
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Protocol

SCHEMA = """
CREATE TABLE IF NOT EXISTS effects (
    key TEXT PRIMARY KEY,
    status TEXT NOT NULL, -- pending | done | failed | unknown
    result TEXT,
    error TEXT,
    args_hash TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    expires_at TEXT, -- done records with a ttl; NULL means never
    args TEXT -- JSON of the compared arguments, for tools with an intent
)
"""

# Partial, so it only holds records with a ttl. Used by purge_expired.
EXPIRES_INDEX = (
    "CREATE INDEX IF NOT EXISTS effects_expires_at ON effects (expires_at) "
    "WHERE expires_at IS NOT NULL"
)
_COLUMNS = "key, status, result, error, args_hash, created_at, updated_at, expires_at, args"
_SELECT_ONE_SQL = f"SELECT {_COLUMNS} FROM effects WHERE key = ?"
_CLAIM_SQL = (
    "INSERT INTO effects (key, status, args_hash, created_at, updated_at, args) "
    "VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(key) DO NOTHING"
)
_FINISH_SQL = (
    "UPDATE effects SET status = ?, result = ?, error = ?, updated_at = ?, expires_at = ? "
    "WHERE key = ? AND status = ? AND updated_at = ?"
)
_TAKE_SQL = _FINISH_SQL
_RENEW_SQL = (
    "UPDATE effects SET status = ?, result = NULL, error = NULL, args_hash = ?, "
    "args = ?, created_at = ?, updated_at = ?, expires_at = NULL "
    "WHERE key = ? AND status = ? AND updated_at = ?"
)
_DELETE_SQL = "DELETE FROM effects WHERE key = ?"
_PURGE_EXPIRED_SQL = (
    "DELETE FROM effects WHERE status = ? AND expires_at IS NOT NULL AND expires_at <= ?"
)
_PREFIX_SQL = "SELECT key FROM effects WHERE substr(key, 1, ?) = ? ORDER BY key LIMIT ?"
_UTC = timezone.utc
# Columns added after the first release, with their types.
ADDED_COLUMNS = (("expires_at", "TEXT"), ("args", "TEXT"))


class Status(str, enum.Enum):
    PENDING = "pending"
    DONE = "done"
    FAILED = "failed"
    UNKNOWN = "unknown"


_STATUS_BY_VALUE: dict[str, Status] = {s.value: s for s in Status}


@dataclass(frozen=True, slots=True)
class Record:
    key: str
    status: Status
    result: str | None
    error: str | None
    args_hash: str | None
    created_at: str
    updated_at: str
    expires_at: str | None = None
    args: str | None = None
    """JSON of the arguments an intent compares on a replay, from the first call."""

    def age(self) -> float:
        """Seconds since the record was last updated."""
        updated = datetime.fromisoformat(self.updated_at)
        return (datetime.now(timezone.utc) - updated).total_seconds()

    def expired(self) -> bool:
        """True for a done record whose ttl has run out."""
        return (
            self.status is Status.DONE and self.expires_at is not None and self.expires_at <= _now()
        )


def _now() -> str:
    return datetime.now(_UTC).isoformat(timespec="microseconds")


def _next_token(previous: str) -> str:
    """A new updated_at value that is always different from ``previous``."""
    now = _now()
    if now <= previous:
        # Coarse clocks (Windows) can return the same time twice. The new
        # value has to differ from the old one, since it is the owner token.
        later = datetime.fromisoformat(previous) + timedelta(microseconds=1)
        now = later.isoformat(timespec="microseconds")
    return now


def expiry(ttl: float) -> str:
    """The expires_at value for a record that finishes now with this ttl."""
    then = datetime.now(timezone.utc) + timedelta(seconds=ttl)
    return then.isoformat(timespec="microseconds")


def _cutoff(older_than: float) -> str:
    then = datetime.now(timezone.utc) - timedelta(seconds=older_than)
    return then.isoformat(timespec="microseconds")


class Store(Protocol):
    """What Once needs from a storage backend.

    Timestamps are ISO 8601 UTC strings with microseconds. A pending record is
    owned by whoever set its current updated_at value; claim and take return
    that value as the owner token, and finish only applies while it matches.
    """

    def claim(self, key: str, args_hash: str | None, args: str | None = None) -> str | None:
        """Insert a pending record. Returns an owner token, or None if the key exists.

        ``args`` is only passed for tools with an intent. A store that doesn't
        take it still works for every other tool.
        """
        ...

    def get(self, key: str) -> Record | None: ...

    def finish(
        self,
        key: str,
        token: str,
        status: Status,
        result: str | None = None,
        error: str | None = None,
        expires_at: str | None = None,
    ) -> bool:
        """Move a pending record we own to its final state."""
        ...

    def take(
        self,
        record: Record,
        status: Status,
        result: str | None = None,
        error: str | None = None,
        expires_at: str | None = None,
    ) -> str | None:
        """Change a record only if it is unchanged since it was read."""
        ...

    def renew(self, record: Record, args_hash: str | None, args: str | None = None) -> str | None:
        """Turn an expired record back into a fresh pending one, if it is unchanged.

        Returns an owner token, or None if someone else changed it first.
        """
        ...

    def records(
        self, statuses: Iterable[Status] | None = None, limit: int | None = None
    ) -> list[Record]: ...

    def keys_with_prefix(self, prefix: str, limit: int = 2) -> list[str]: ...

    def purge(self, older_than: float, statuses: Iterable[Status]) -> int: ...

    def purge_expired(self) -> int: ...

    def delete(self, key: str) -> bool: ...

    def close(self) -> None: ...


# postgres:// or postgresql://, any case, with an optional SQLAlchemy style
# driver suffix such as +psycopg.
_PG_SCHEME = re.compile(r"(?i)postgres(?:ql)?(?:\+\w+)?://")


def is_postgres_dsn(target: object) -> bool:
    return isinstance(target, str) and _PG_SCHEME.match(target) is not None


def libpq_dsn(dsn: str) -> str:
    """The DSN with its URL scheme rewritten to the plain postgresql:// libpq accepts."""
    match = _PG_SCHEME.match(dsn)
    return dsn if match is None else "postgresql://" + dsn[match.end() :]


def open_store(target: str | Path, busy_timeout: float = 5.0) -> Store:
    """A PostgresStore for a postgresql:// URL, otherwise a SQLiteStore for a file path."""
    if is_postgres_dsn(target):
        from .postgres import PostgresStore

        return PostgresStore(str(target))
    return SQLiteStore(target, busy_timeout=busy_timeout)


class SQLiteStore:
    """Effect records in a SQLite file, using WAL mode and a busy timeout.

    Each thread gets its own connection. Connections run in autocommit mode, so
    every statement is its own transaction.

    A pending record is owned by whoever set its current updated_at value. That
    value is returned as a token by claim and take, and finish only applies
    when the token still matches. This keeps a slow owner from overwriting a
    record that was taken over after verify.
    """

    def __init__(self, path: str | Path = "once.db", busy_timeout: float = 5.0) -> None:
        self.path = str(path)
        self.busy_timeout = busy_timeout
        self._local = threading.local()
        self._conns: dict[threading.Thread, sqlite3.Connection] = {}
        self._conns_lock = threading.Lock()
        self._setup()

    def _setup(self) -> None:
        # Switching to WAL can fail with "database is locked" without going
        # through the busy handler when several connections open a new file at
        # once, so retry here until busy_timeout runs out.
        conn = self._conn()
        deadline = time.monotonic() + self.busy_timeout
        while True:
            try:
                conn.execute("PRAGMA journal_mode=WAL")
                conn.execute(SCHEMA)
                self._migrate(conn)
                return
            except sqlite3.OperationalError as exc:
                if "locked" not in str(exc) or time.monotonic() >= deadline:
                    raise
                time.sleep(0.01)

    def _migrate(self, conn: sqlite3.Connection) -> None:
        # Older databases lack the columns in ADDED_COLUMNS and the
        # expires_at index. The write lock keeps two processes from both
        # adding them.
        if self._migrated(conn):
            return
        conn.execute("BEGIN IMMEDIATE")
        try:
            have = self._columns(conn)
            for name, kind in ADDED_COLUMNS:
                if name not in have:
                    conn.execute(f"ALTER TABLE effects ADD COLUMN {name} {kind}")
            conn.execute(EXPIRES_INDEX)
            conn.execute("COMMIT")
        except BaseException:
            conn.execute("ROLLBACK")
            raise

    def _migrated(self, conn: sqlite3.Connection) -> bool:
        row = conn.execute(
            "SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'effects_expires_at'"
        ).fetchone()
        have = self._columns(conn)
        return row is not None and all(name in have for name, _ in ADDED_COLUMNS)

    @staticmethod
    def _columns(conn: sqlite3.Connection) -> set[str]:
        return {row[1] for row in conn.execute("PRAGMA table_info(effects)")}

    def _conn(self) -> sqlite3.Connection:
        conn: sqlite3.Connection | None = getattr(self._local, "conn", None)
        if conn is None:
            # Each connection is only used by the thread that opened it;
            # check_same_thread is off so close() can close them all.
            conn = sqlite3.connect(
                self.path,
                timeout=self.busy_timeout,
                isolation_level=None,
                check_same_thread=False,
            )
            conn.execute(f"PRAGMA busy_timeout={int(self.busy_timeout * 1000)}")
            conn.execute("PRAGMA synchronous=NORMAL")
            conn.execute("PRAGMA temp_store=MEMORY")
            conn.execute("PRAGMA cache_size=-16000")
            conn.execute("PRAGMA mmap_size=67108864")
            self._local.conn = conn
            with self._conns_lock:
                # Close connections left behind by threads that have exited.
                for thread in [t for t in self._conns if not t.is_alive()]:
                    self._conns.pop(thread).close()
                self._conns[threading.current_thread()] = conn
        return conn

    def close(self) -> None:
        """Close every connection this store opened. It reopens on next use."""
        with self._conns_lock:
            conns, self._conns = self._conns, {}
        for conn in conns.values():
            conn.close()
        self._local = threading.local()

    def claim(self, key: str, args_hash: str | None, args: str | None = None) -> str | None:
        """Insert a pending record. Returns an owner token, or None if the key exists."""
        now = _now()
        cur = self._conn().execute(_CLAIM_SQL, (key, "pending", args_hash, now, now, args))
        return now if cur.rowcount == 1 else None

    def get(self, key: str) -> Record | None:
        row = self._conn().execute(_SELECT_ONE_SQL, (key,)).fetchone()
        return None if row is None else to_record(row)

    def finish(
        self,
        key: str,
        token: str,
        status: Status,
        result: str | None = None,
        error: str | None = None,
        expires_at: str | None = None,
    ) -> bool:
        """Move a pending record we own to its final state."""
        cur = self._conn().execute(
            _FINISH_SQL,
            (status.value, result, error, _now(), expires_at, key, "pending", token),
        )
        return cur.rowcount == 1

    def take(
        self,
        record: Record,
        status: Status,
        result: str | None = None,
        error: str | None = None,
        expires_at: str | None = None,
    ) -> str | None:
        """Change a record only if it is unchanged since it was read.

        Returns the new token, or None if someone else changed it first.
        """
        now = _next_token(record.updated_at)
        cur = self._conn().execute(
            _TAKE_SQL,
            (
                status.value,
                result,
                error,
                now,
                expires_at,
                record.key,
                record.status.value,
                record.updated_at,
            ),
        )
        return now if cur.rowcount == 1 else None

    def renew(self, record: Record, args_hash: str | None, args: str | None = None) -> str | None:
        """Turn an expired record back into a fresh pending one, if it is unchanged.

        Returns an owner token, or None if someone else changed it first.
        """
        now = _next_token(record.updated_at)
        cur = self._conn().execute(
            _RENEW_SQL,
            (
                "pending",
                args_hash,
                args,
                now,
                now,
                record.key,
                record.status.value,
                record.updated_at,
            ),
        )
        return now if cur.rowcount == 1 else None

    def records(
        self, statuses: Iterable[Status] | None = None, limit: int | None = None
    ) -> list[Record]:
        """Records, most recently updated first."""
        sql = f"SELECT {_COLUMNS} FROM effects"
        params: list[Any] = []
        if statuses is not None:
            values = [Status(s).value for s in statuses]
            sql += f" WHERE status IN ({','.join('?' * len(values))})"
            params += values
        sql += " ORDER BY updated_at DESC, key"
        if limit is not None:
            sql += " LIMIT ?"
            params.append(limit)
        rows = self._conn().execute(sql, params).fetchall()
        return [to_record(r) for r in rows]

    def keys_with_prefix(self, prefix: str, limit: int = 2) -> list[str]:
        rows = self._conn().execute(_PREFIX_SQL, (len(prefix), prefix, limit)).fetchall()
        return [r[0] for r in rows]

    def purge(self, older_than: float, statuses: Iterable[Status]) -> int:
        """Delete records with one of ``statuses`` not updated for ``older_than`` seconds."""
        values = [Status(s).value for s in statuses]
        if not values:
            return 0
        cutoff = _cutoff(older_than)
        marks = ",".join("?" * len(values))
        cur = self._conn().execute(
            f"DELETE FROM effects WHERE updated_at < ? AND status IN ({marks})",
            [cutoff, *values],
        )
        return cur.rowcount

    def purge_expired(self) -> int:
        """Delete done records whose ttl has run out."""
        cur = self._conn().execute(_PURGE_EXPIRED_SQL, ("done", _now()))
        return cur.rowcount

    def delete(self, key: str) -> bool:
        cur = self._conn().execute(_DELETE_SQL, (key,))
        return cur.rowcount == 1


def to_record(row: Sequence[Any]) -> Record:
    return Record(
        row[0],
        _STATUS_BY_VALUE[row[1]],
        row[2],
        row[3],
        row[4],
        row[5],
        row[6],
        row[7],
        row[8],
    )
