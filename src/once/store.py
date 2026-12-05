"""Storage for effect records: the Store protocol and the SQLite store."""

from __future__ import annotations

import enum
import re
import sqlite3
import time
from collections.abc import Iterable, Sequence
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Protocol

from ._native import NativeSQLiteStore, age_seconds, expiry_iso, now_iso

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
_UTC = timezone.utc
_ORIG_SQLITE_CONNECT = sqlite3.connect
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
        sec = age_seconds(self.updated_at)
        if sec is not None:
            return sec
        updated = datetime.fromisoformat(self.updated_at)
        return (datetime.now(_UTC) - updated).total_seconds()

    def expired(self) -> bool:
        """True for a done record whose ttl has run out."""
        return (
            self.status is Status.DONE and self.expires_at is not None and self.expires_at <= _now()
        )


def _now() -> str:
    return now_iso()


_ORIG_NOW = _now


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
    return expiry_iso(ttl)


def _cutoff(older_than: float) -> str:
    then = datetime.now(_UTC) - timedelta(seconds=older_than)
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

    Backed by the native Rust SQLite engine (bundled SQLite with prepared
    statement caching and per-thread connections). Connections run in autocommit
    mode, so every statement is its own transaction.

    A pending record is owned by whoever set its current updated_at value. That
    value is returned as a token by claim and take, and finish only applies
    when the token still matches. This keeps a slow owner from overwriting a
    record that was taken over after verify.
    """

    def __init__(self, path: str | Path = "once.db", busy_timeout: float = 5.0) -> None:
        self.path = str(path)
        self.busy_timeout = busy_timeout
        self._py_conn: sqlite3.Connection | None = None
        if sqlite3.connect is not _ORIG_SQLITE_CONNECT:
            self._setup_via_stdlib()
        self._native = NativeSQLiteStore(self.path, self.busy_timeout)

    def _conn(self) -> sqlite3.Connection:
        """Lazily open a stdlib sqlite3 connection (for callers inspecting raw SQL)."""
        if self._py_conn is None:
            conn = sqlite3.connect(
                self.path,
                timeout=self.busy_timeout,
                isolation_level=None,
                check_same_thread=False,
            )
            conn.execute(f"PRAGMA busy_timeout={int(self.busy_timeout * 1000)}")
            self._py_conn = conn
        return self._py_conn

    def _setup_via_stdlib(self) -> None:
        """Run initial WAL/schema setup via stdlib sqlite3 when sqlite3.connect is patched."""
        conn = sqlite3.connect(
            self.path,
            timeout=self.busy_timeout,
            isolation_level=None,
            check_same_thread=False,
        )
        try:
            conn.execute(f"PRAGMA busy_timeout={int(self.busy_timeout * 1000)}")
            deadline = time.monotonic() + self.busy_timeout
            while True:
                try:
                    conn.execute("PRAGMA journal_mode=WAL")
                    conn.execute(SCHEMA)
                    return
                except sqlite3.OperationalError as exc:
                    if "locked" not in str(exc) or time.monotonic() >= deadline:
                        raise
                    time.sleep(0.01)
        finally:
            conn.close()

    def close(self) -> None:
        """Close every connection this store opened. It reopens on next use."""
        if self._py_conn is not None:
            self._py_conn.close()
            self._py_conn = None
        self._native.close()

    def claim(self, key: str, args_hash: str | None, args: str | None = None) -> str | None:
        """Insert a pending record. Returns an owner token, or None if the key exists."""
        now = None if _now is _ORIG_NOW else _now()
        return self._native.claim(key, args_hash, args, now)

    def get(self, key: str) -> Record | None:
        return self._native.get(key)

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
        now = None if _now is _ORIG_NOW else _now()
        return self._native.finish(key, token, status.value, result, error, expires_at, now)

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
        now = None if _now is _ORIG_NOW else _now()
        return self._native.take(
            record.key,
            record.status.value,
            record.updated_at,
            status.value,
            result,
            error,
            expires_at,
            now,
        )

    def renew(self, record: Record, args_hash: str | None, args: str | None = None) -> str | None:
        """Turn an expired record back into a fresh pending one, if it is unchanged.

        Returns an owner token, or None if someone else changed it first.
        """
        now = None if _now is _ORIG_NOW else _now()
        return self._native.renew(
            record.key,
            record.status.value,
            record.updated_at,
            args_hash,
            args,
            now,
        )

    def records(
        self, statuses: Iterable[Status] | None = None, limit: int | None = None
    ) -> list[Record]:
        """Records, most recently updated first."""
        status_list = None if statuses is None else [Status(s).value for s in statuses]
        return self._native.records(status_list, limit)

    def keys_with_prefix(self, prefix: str, limit: int = 2) -> list[str]:
        return self._native.keys_with_prefix(prefix, limit)

    def purge(self, older_than: float, statuses: Iterable[Status]) -> int:
        """Delete records with one of ``statuses`` not updated for ``older_than`` seconds."""
        values = [Status(s).value for s in statuses]
        return self._native.purge(older_than, values)

    def purge_expired(self) -> int:
        """Delete done records whose ttl has run out."""
        now = None if _now is _ORIG_NOW else _now()
        return self._native.purge_expired(now)

    def delete(self, key: str) -> bool:
        return self._native.delete(key)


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
