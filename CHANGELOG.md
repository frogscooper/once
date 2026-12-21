# Changelog

## 0.4.0 (2026-12-20)

- **Zero-dependency MCP proxy** (`once mcp-proxy` CLI and `once.integrations.mcp.MCPProxy`): sit in front of any third-party stdio MCP server and guard `tools/call` requests with `Once` without modifying server code. Automatically skips tools annotated with `readOnlyHint: true` in `tools/list`, preserves request IDs on replay, and maps `OnceError`s to structured JSON-RPC `-32000` errors.
- **Rich Python type serialization** in the Rust core (`rust/json.rs`): native cold-path support (zero overhead on primitive JSON types) for Pydantic v2 models (`model_dump(mode="json")`), `dataclasses`, `UUID`, `Decimal` (rejecting non-finite values), `datetime`/`date`/`time`, `Enum`, `Path`, and `set`/`frozenset` (canonically sorted), with cycle and recursion-depth guards.
- **Pooled `PostgresStore`**: added `pool_size=` for built-in concurrent multi-connection pooling (zero extra deps) and `pool=` to share an existing `psycopg_pool.ConnectionPool` (left open by `close()`).
- **Expanded prebuilt wheel matrix**: added `musllinux_1_2` (`x86_64` + `aarch64`) wheels for Alpine Docker images, plus Python `3.15` and free-threaded `3.14t`/`3.15t` builds across Linux, macOS, and Windows.
- **PyPI polish**: bumped development status to `4 - Beta`, expanded PyPI keywords and classifiers, and updated `README.md` with a benchmark table from `benchmarks/bench.py` and MCP proxy quickstart.

## 0.3.0 (2026-12-05)

- Native Rust acceleration core (`once._native` via PyO3 + Maturin) with direct CPython `vectorcall` tool wrappers, hardware-accelerated SHA-256 key/hash generation, bundled SQLite with prepared statements, non-blocking async SQLite claims/finishes, and a zero-syscall WAL `-shm` header-validated replay cache (100×–270× faster replays, 18×–25× faster file-backed cold writes). Prebuilt wheels are published for Linux, macOS, and Windows.
- Intents: `@once.tool(intent=intent("refund", id={"order_id": str}, match={"amount": within(pct=1), "memo": ignore}))`. The `id` fields, after their normalizers, pick the record. The other fields are stored with it and checked on a replay by their matchers: `exact` (the default), `ignore`, `within(abs=, pct=)`, `equal_after(fn)` or any `(stored, new) -> bool`. A replay outside them raises `KeyConflict` naming each field, with `.detail`. Replays are always compared with the first call, so tolerances don't add up. The key comes from `name@version`, not the function name. The framework helpers take `intent=` too. See `docs/intents.md`.
- Records have an `args` column holding an intent's compared arguments, added to existing SQLite and Postgres tables on open. `once show` and `once ls --json` print it. `Store.claim` and `Store.renew` take an optional `args`; it is only passed for tools with an intent, so stores without it keep working for other tools.
- A verify function with a parameter named `stored` also gets the first call's compared arguments.
- A `timeout` of zero, a negative number or NaN raises `ValueError` before anything runs. It used to start the call and give up on it at once, so the effect happened and the record said unknown. `math.inf` means no timeout.
- `execute(key=...)` and a caller's `idempotency_key` must be a `str`; `execute(key="")` raises `ValueError`. A number used to be stored as text in SQLite and fail in Postgres.
- `Once.purge(older_than=...)` rejects a negative age, which would have deleted every matching record.
- A warning is logged on the `once` logger when a call's outcome can't be stored because its record was reset, purged or taken over while it ran.
- `once reset` refuses a pending record, whose call may still be running, unless you pass `--force`.
- `once ls` escapes tabs and line breaks in errors so each record stays on one line, and `once ls --json` prints one JSON object per record.

## 0.2.0 (2026-10-30)

- `key=` on `@once.tool` and the framework helpers. It gets a deep copy of the bound arguments as a dict and returns the identity of the call, e.g. `@once.tool(key=lambda a: a["order_id"])`. A replay with the same value returns the stored result even if other arguments changed. This also applies when the caller passes an `idempotency_key`: the record is named by that key, but only the `key` value is checked for conflicts.
- `key` with `exclude` raises `ValueError`. A `key` that raises or returns `None` or an empty value fails before claiming. An async `key`, or passing a function to `execute(key=...)`, raises `TypeError`.

## 0.1.0 (2026-10-26)

First release.

- `Once` with `@once.tool`, `execute` and `aexecute`, backed by SQLite.
- Records move through pending, done, failed and unknown. Failed and unknown are never re-run on their own.
- `verify` callbacks and `stale_after` to resolve unknown and abandoned pending records.
- Async tools, `timeout=`, cancellation marks unknown. Sync and async callers in one process wait for each other.
- `once` command line tool: `ls`, `show`, `reset`, `gc`. `Once.records()` and `Once.purge()`.
- `Once.close()`, and `Once` works as a context manager.
- `exclude=` on `once.tool` to leave parameters out of the key.
- `once.integrations.mcp` and `once.integrations.langchain` decorators, with examples.
- `once.integrations.openai_agents`, `once.integrations.pydantic_ai` and `once.integrations.crewai` decorators, with examples and extras. The `crewai` and `openai-agents` extras can't be installed together. Pydantic AI tools take their scope from `scope_arg`, then `scope_from(ctx)`, then the enclosing `once.scope()` (read with `current_scope()`), then `ctx.conversation_id`, or `ctx.run_id` with `scope="run"`.
- The framework helpers take `ttl=`.
- `PostgresStore` for workers on several machines, behind the `postgres` extra. Use `Once("postgresql://...")` or `Once(store=PostgresStore(dsn, table=...))`. The CLI accepts a Postgres URL for `--db` and has a `--table` option.
- `Store` protocol, so `Once(store=...)` takes any backend that implements it.
- `once.verifiers`: `stripe_verifier` and `stripe_params` for Stripe charges, PaymentIntents and refunds (`stripe` extra, or pass a client), and `http_verifier` for any API that can look an effect up by key. `stripe_verifier` falls back to listing when search isn't available to the account.
- `ttl=` on `Once`, `@once.tool`, `execute` and `aexecute`. Done records expire and the next call runs again; failed and unknown never expire. Stored in a new `expires_at` column, added to existing SQLite and Postgres tables on open. `once gc --expired` and `Once.purge(expired=True)` delete expired records.
- `current_scope()` returns the active `once.scope()` value. An `idempotency_key` parameter that gets `""` or `None` now means "no key", so one is computed. A `""` default used to become the key itself, so two tools with that default hit `KeyConflict`.
- `expires_at` is indexed in both stores, so `gc --expired` doesn't scan the whole table. The index is added to existing tables on open.
- `Once(hooks=Hooks(...))` with `on_claim`, `on_done`, `on_failed`, `on_unknown` and `on_replay`. Hooks get an `Event`, may be async under `aexecute`, and an error in one is logged, not raised.
- OpenTelemetry spans (`once <tool_name>`) behind the `otel` extra. No-op without a configured tracer.

Fixes from a review before the release:

- A sync call with `timeout=` runs in a thread that keeps the caller's context, so `once.scope()` and tracing still apply inside it.
- A `ttl` that would expire after year 9999 is treated as never expiring instead of raising `OverflowError`.
- A claim is given back if the call is interrupted (or an async store step is cancelled) before the tool starts, so the key isn't left pending.
- Storing the outcome is retried once after a store error, so a dropped connection doesn't leave a finished call pending.
- Calling the same key from inside its own call raises `OnceError` instead of deadlocking. This includes a sync call inside an async owner.
- `exclude=` names that are not parameters of the function raise an error.
- `EffectUnknown` is raised even if the record was reset while the call was finishing.
- `stripe_verifier` reads the status of the object it finds: failed or canceled counts as not happened, and a status still in flux raises `StripeInconclusive` so the record stays unknown. It also stays unknown when the list scan runs out before the end.
- `http_verifier` JSON-encodes non-string arguments in the URL, and rejects an argument named `key` that would clash with `{key}`.
- `PostgresStore` takes `statement_timeout` (30 seconds by default) and retries a statement once after a dropped connection. Postgres URLs are accepted in any case and with `+psycopg`.
- The CLI refuses SQLite files without an effects table and rejects a negative `--limit`.
- JSON errors name the argument or the verify function that couldn't be serialized.
- README and docs have a Gotchas section.

Changes made before the release that break keys from earlier development builds:

- `make_key` is now `sha256(canonical_json([tool_name, args, scope]))`. It used to concatenate the parts, which let some tool names and scopes collide.
- `canonical_json` now escapes non-ASCII characters (`ensure_ascii=True`), so strings with lone surrogates can be hashed.
