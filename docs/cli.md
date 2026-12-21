# CLI

Installing the package adds a `once` command (`python -m once` works too) for looking at and cleaning up the database.

```
once ls                          # most recent first: key, status, updated_at, error
once ls --status unknown         # repeat --status to show several
once ls --limit 20
once ls --json                   # one JSON object per line, with results
once show 3f9a                   # one record as JSON; a unique key prefix is enough
once reset 3f9a                  # delete it so the next call runs again
once reset --force 3f9a          # also for a pending record
once gc --expired                # delete done records whose ttl has passed
once gc --older-than 7d          # delete done records not updated for 7 days
once gc --older-than 30d --status failed --status done
once gc --older-than 30d --status all
once mcp-proxy --db once.db --scope-arg order_id -- npx -y @stripe/mcp
```

## Options

Every command takes:

- `--db`: a SQLite file or a `postgresql://` URL. Defaults to `$ONCE_DB`, else `once.db`.
- `--table`: the Postgres table. Defaults to `$ONCE_TABLE`, else `once_effects`. Ignored for SQLite.

The inspection/cleanup commands (`ls`, `show`, `reset`, `gc`) never create anything; a missing SQLite file or Postgres table is an error (exit code 1). `mcp-proxy` opens or creates the database like `Once(...)`.

## gc

`gc` needs `--older-than`, `--expired`, or both.

- `--older-than AGE` deletes records not updated for that long. AGE is seconds (`90`) or a number with `s`, `m`, `h`, `d` or `w` (`30s`, `15m`, `12h`, `7d`, `2w`).
- `--status` picks which statuses `--older-than` deletes. It defaults to `done` and can be repeated; `all` means every status.
- `--expired` deletes done records past their ttl. See [Expiry and gc](ttl.md).

Deleting pending or unknown records lets those calls run again, so pick statuses on purpose.

`reset` refuses a pending record, since its call may still be running and deleting it could let the effect run twice. Pass `--force` once you know it isn't running.

In `ls` output, tabs, line breaks and backslashes in errors are escaped (`\t`, `\n`, `\\`) so each record is one line.

`show` and `reset` match a unique key prefix, and fail if the prefix matches no key or more than one.

## mcp-proxy

`once mcp-proxy` sits in front of any third-party stdio MCP server and guards `tools/call` requests with `Once` without modifying server code (no extra packages required):

```
once mcp-proxy --db stripe.db --scope-arg order_id -- npx -y @stripe/mcp
```

Options:

- `--scope SCOPE`: default scope for proxied calls.
- `--scope-arg ARG`: tool argument name whose value becomes the scope (e.g. `order_id`).
- `--tool NAME`: allowlist a tool to guard (repeatable; default: all non-readonly tools).
- `--exclude-tool NAME`: pass a tool straight through unguarded (repeatable).
- `--guard-readonly`: also guard tools annotated with `readOnlyHint: true` in `tools/list`.
- `--ttl AGE`: result TTL (e.g. `1h`, `7d`).
- `--timeout SECONDS`: per-call timeout in seconds.

See [MCP Proxy](integrations/mcp.md#mcp-proxy-any-third-party-server) for MCP client configuration examples.
