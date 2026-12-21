"""Command line tool for inspecting and cleaning up a once database (SQLite or Postgres)."""

from __future__ import annotations

import argparse
import asyncio
import json
import os
import re
import sqlite3
import sys
from collections.abc import Sequence
from pathlib import Path

from .core import Once
from .store import Record, SQLiteStore, Status, Store, is_postgres_dsn

_UNITS = {"s": 1, "m": 60, "h": 3600, "d": 86400, "w": 604800}
_STATUSES = [s.value for s in Status]
_ESCAPES = str.maketrans({"\\": "\\\\", "\t": "\\t", "\n": "\\n", "\r": "\\r"})


class _UsageError(Exception):
    pass


def parse_age(text: str) -> float:
    """Parse ``90``, ``30s``, ``15m``, ``12h``, ``7d`` or ``2w`` into seconds."""
    match = re.fullmatch(r"(\d+(?:\.\d+)?)([smhdw]?)", text.strip())
    if match is None:
        raise argparse.ArgumentTypeError(f"bad age {text!r}, use e.g. 30s, 15m, 12h, 7d")
    return float(match.group(1)) * _UNITS[match.group(2) or "s"]


def _count(text: str) -> int:
    try:
        value = int(text)
    except ValueError:
        raise argparse.ArgumentTypeError(f"bad number {text!r}") from None
    if value < 0:
        raise argparse.ArgumentTypeError(f"{value} is negative, must be 0 or more")
    return value


def _parser() -> argparse.ArgumentParser:
    common = argparse.ArgumentParser(add_help=False)
    common.add_argument(
        "--db",
        default=os.environ.get("ONCE_DB", "once.db"),
        help="SQLite file or postgresql:// URL (default: $ONCE_DB or ./once.db)",
    )
    common.add_argument(
        "--table",
        default=os.environ.get("ONCE_TABLE", "once_effects"),
        help="Postgres table (default: $ONCE_TABLE or once_effects)",
    )
    parser = argparse.ArgumentParser(prog="once", description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    ls = sub.add_parser("ls", parents=[common], help="list records")
    ls.add_argument("--status", action="append", choices=_STATUSES, help="filter, repeatable")
    ls.add_argument("--limit", type=_count, default=None)
    ls.add_argument("--json", action="store_true", help="one JSON object per line")

    show = sub.add_parser("show", parents=[common], help="show one record")
    show.add_argument("key", help="key or a unique prefix of it")

    reset = sub.add_parser("reset", parents=[common], help="delete a record so it can run again")
    reset.add_argument("key", help="key or a unique prefix of it")
    reset.add_argument(
        "--force", action="store_true", help="also delete a pending record (a call may be running)"
    )

    gc = sub.add_parser("gc", parents=[common], help="delete old records")
    gc.add_argument("--older-than", type=parse_age, metavar="AGE")
    gc.add_argument("--expired", action="store_true", help="delete done records past their ttl")
    gc.add_argument(
        "--status",
        action="append",
        choices=[*_STATUSES, "all"],
        help="statuses to delete with --older-than, repeatable (default: done)",
    )

    proxy = sub.add_parser(
        "mcp-proxy",
        parents=[common],
        help="proxy a stdio MCP server and guard tool calls with once",
    )
    proxy.add_argument("--scope", default=None, help="default scope for proxied calls")
    proxy.add_argument(
        "--scope-arg",
        default=None,
        help="tool argument name whose value becomes the scope (e.g. order_id)",
    )
    proxy.add_argument(
        "--tool",
        action="append",
        dest="tools",
        default=None,
        help="only guard this tool (repeatable; default: all non-readonly tools)",
    )
    proxy.add_argument(
        "--exclude-tool",
        action="append",
        dest="exclude_tools",
        default=[],
        help="pass this tool straight through unguarded (repeatable)",
    )
    proxy.add_argument(
        "--guard-readonly",
        action="store_true",
        help="also guard tools annotated with readOnlyHint=true",
    )
    proxy.add_argument("--ttl", type=parse_age, default=None, metavar="AGE", help="result TTL")
    proxy.add_argument(
        "--timeout", type=float, default=None, metavar="SECONDS", help="per-call timeout in seconds"
    )
    proxy.add_argument(
        "upstream",
        nargs=argparse.REMAINDER,
        help="upstream MCP server command (prefix with --)",
    )
    return parser


def _run_mcp_proxy(parser: argparse.ArgumentParser, args: argparse.Namespace) -> int:
    from .integrations.mcp_proxy import MCPProxy

    upstream: list[str] = list(args.upstream)
    if upstream and upstream[0] == "--":
        upstream = upstream[1:]
    if not upstream:
        parser.error("mcp-proxy needs an upstream command after --")

    if is_postgres_dsn(args.db):
        from .postgres import PostgresStore

        once = Once(store=PostgresStore(args.db, table=args.table))
    else:
        once = Once(args.db)
    proxy = MCPProxy(
        once,
        tools=args.tools,
        exclude_tools=args.exclude_tools,
        skip_readonly=not args.guard_readonly,
        scope=args.scope,
        scope_arg=args.scope_arg,
        ttl=args.ttl,
        timeout=args.timeout,
    )
    try:
        return asyncio.run(proxy.run_stdio(upstream))
    finally:
        once.close()


def _open(path: str, table: str) -> Store:
    if is_postgres_dsn(path):
        from .postgres import PostgresStore

        pg = PostgresStore(path, table=table, create=False)
        if not pg.table_exists():
            pg.close()
            raise _UsageError(f"no table {table} in that database")
        return pg
    if not Path(path).is_file():
        raise _UsageError(f"no database at {path}")
    if not _has_effects_table(path):
        raise _UsageError(f"no effects table in {path}")
    return SQLiteStore(path)


def _has_effects_table(path: str) -> bool:
    """Check without writing, so the CLI never changes a file that is not ours."""
    uri = Path(path).resolve().as_uri() + "?mode=ro"
    try:
        conn = sqlite3.connect(uri, uri=True)
        try:
            row = conn.execute(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'effects'"
            ).fetchone()
        finally:
            conn.close()
    except sqlite3.DatabaseError as exc:
        raise _UsageError(f"cannot read {path}: {exc}") from None
    return row is not None


def _resolve(store: Store, key: str) -> str:
    if store.get(key) is not None:
        return key
    matches = store.keys_with_prefix(key)
    if not matches:
        raise _UsageError(f"no record for {key}")
    if len(matches) > 1:
        raise _UsageError(f"{key} matches more than one key, use more characters")
    return matches[0]


def _cell(text: str) -> str:
    """One tab separated field: escape tabs and line breaks so a row stays one line."""
    return text.translate(_ESCAPES)


def _data(record: Record) -> dict[str, object]:
    result = json.loads(record.result) if record.result is not None else None
    return {
        "key": record.key,
        "status": record.status.value,
        "result": result,
        "error": record.error,
        "args_hash": record.args_hash,
        "created_at": record.created_at,
        "updated_at": record.updated_at,
        "expires_at": record.expires_at,
        "args": json.loads(record.args) if record.args is not None else None,
    }


def _show(record: Record) -> str:
    return json.dumps(_data(record), indent=2)


def main(argv: Sequence[str] | None = None) -> int:
    parser = _parser()
    args = parser.parse_args(argv)
    if args.command == "mcp-proxy":
        return _run_mcp_proxy(parser, args)
    if args.command == "gc" and args.older_than is None and not args.expired:
        parser.error("gc needs --older-than, --expired, or both")
    try:
        store = _open(args.db, args.table)
    except _UsageError as exc:
        print(f"once: {exc}", file=sys.stderr)
        return 1
    try:
        if args.command == "ls":
            statuses = [Status(s) for s in args.status] if args.status else None
            for r in store.records(statuses, args.limit):
                if args.json:
                    print(json.dumps(_data(r)))
                else:
                    print("\t".join([r.key, r.status.value, r.updated_at, _cell(r.error or "")]))
        elif args.command == "show":
            record = store.get(_resolve(store, args.key))
            assert record is not None
            print(_show(record))
        elif args.command == "reset":
            key = _resolve(store, args.key)
            record = store.get(key)
            if record is not None and record.status is Status.PENDING and not args.force:
                raise _UsageError(
                    f"{key} is pending, so its call may still be running and resetting it"
                    " could run the effect twice; use --force if you know it is not running"
                )
            store.delete(key)
            print(f"deleted {key}")
        else:
            count = store.purge_expired() if args.expired else 0
            if args.older_than is not None:
                chosen = args.status or ["done"]
                statuses = list(Status) if "all" in chosen else [Status(s) for s in chosen]
                count += store.purge(args.older_than, statuses)
            print(f"deleted {count} record{'' if count == 1 else 's'}")
    except _UsageError as exc:
        print(f"once: {exc}", file=sys.stderr)
        return 1
    finally:
        store.close()
    return 0
