# once (`agent-once`)

[![PyPI](https://img.shields.io/pypi/v/agent-once)](https://pypi.org/project/agent-once/) [![Python](https://img.shields.io/pypi/pyversions/agent-once)](https://pypi.org/project/agent-once/) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE) [![M8ven Score](https://m8ven.ai/badge/mcp/frogscooper-once-bbz0ey?v=40e24baa3d2614a2be9a544f0275caf6)](https://m8ven.ai/mcp/frogscooper-once-bbz0ey?s=readme)

**Stop AI agents from charging cards, sending emails, or creating tickets twice.**

`once` (`pip install agent-once`, `import once`, repo [`frogscooper/once`](https://github.com/frogscooper/once)) makes side-effecting tool calls safe to retry. Each distinct call runs at most once; replays return the stored result from a Rust-accelerated SQLite or Postgres ledger without firing the side effect again.

- **Zero runtime dependencies** — prebuilt wheels for Linux (`manylinux` + `musllinux`/Alpine), macOS (`universal2`), and Windows bundle the Rust core and SQLite.
- **Works with any MCP server without touching its code** — drop `once mcp-proxy` in front of any third-party stdio MCP server.
- **Handles real agent chaos** — fuzzy argument re-plans (`intent`), timeouts/crashes (`verify` + `stale_after`), Pydantic/dataclass/UUID/Decimal/datetime types, async, and pooled Postgres.

**Docs:** https://frogscooper.dev/once/

## Install

```bash
pip install agent-once
```

Optional extras: `agent-once[postgres]` (Postgres), `agent-once[otel]` (OpenTelemetry), `agent-once[stripe]` (Stripe verifier), `agent-once[mcp]`, `agent-once[langchain]`, `agent-once[openai-agents]`, `agent-once[pydantic-ai]`, `agent-once[crewai]`.

## 10-Second Quickstart

```python
from once import Once

once = Once("demo.db")


@once.tool
def send_email(to: str) -> str:
    print("sending to", to)
    return "sent"


with once.scope("run_1"):
    send_email("a@example.com")  # prints "sending to a@example.com"
    send_email("a@example.com")  # returns "sent" — does not send again
```

Or guard **any third-party MCP server** in Claude Desktop, Cursor, or your agent client with zero code changes:

```json
{
  "mcpServers": {
    "stripe": {
      "command": "once",
      "args": ["mcp-proxy", "--db", "stripe.db", "--scope-arg", "order_id", "--", "npx", "-y", "@stripe/mcp"]
    }
  }
}
```

`once mcp-proxy` speaks MCP JSON-RPC 2.0 directly (no extra packages needed), automatically skips tools marked `readOnlyHint: true` in `tools/list`, and replays duplicate `tools/call` results without hitting the upstream server.

## Why `once`?

- **vs. a Redis lock:** a lock only stops *simultaneous* calls—a retry 30 seconds later still runs twice. `once` stores the outcome, detects argument mismatches (`KeyConflict`), and blocks ambiguous crashed calls until verified.
- **vs. Temporal / Restate:** no workflow server to operate or code to rewrite; `once` is a library and one table that wraps your existing tool functions.
- **vs. Stripe idempotency keys alone:** most APIs (email, Slack, Linear, internal services) have no idempotency key, and Stripe only keeps keys for 24h. `once` derives stable keys across retries and forwards `idempotency_key` to Stripe too.

See [Why not just X](https://frogscooper.dev/once/why-not/) for the full comparison.

## Framework Integrations

Zero-dependency helpers in `once.integrations` read the scope from the framework's run/thread/session context and hide `idempotency_key` from the tool schema:

| Framework | Import | Scope source |
|---|---|---|
| **Any MCP server (proxy)** | `once mcp-proxy` / `once.integrations.mcp.MCPProxy` | `--scope-arg`, `--scope`, or `once.scope()` |
| **MCP (`FastMCP` / `MCPServer`)** | `once.integrations.mcp.once_tool` | `scope_arg`, MCP session id, or `once.scope()` |
| **LangChain / LangGraph** | `once.integrations.langchain.once_tool` | `config["configurable"]["thread_id"]` |
| **OpenAI Agents SDK** | `once.integrations.openai_agents.once_tool` | `scope_arg`, `scope_from(ctx)`, or `RunConfig.group_id` |
| **Pydantic AI** | `once.integrations.pydantic_ai.once_tool` | `scope_arg`, `scope_from(ctx)`, `once.scope()`, or `ctx.conversation_id` |
| **CrewAI** | `once.integrations.crewai.once_tool` | `scope_arg` or enclosing `once.scope()` |

```python
from once.integrations.langchain import once_tool


@tool
@once_tool(once)
def charge_card(customer: str, amount: int, config: RunnableConfig) -> dict: ...
```

Runnable examples (no API key required) live in [`examples/`](https://github.com/frogscooper/once/tree/main/examples).

## Key Features

### Intents: survive LLM re-planning

If a model retries with a reworded memo or a slightly rounded amount, an [`intent`](https://frogscooper.dev/once/intents/) matches the identity fields and checks tolerances on the rest:

```python
from once import ignore, intent, within

REFUND = intent(
    "refund",
    id={"order_id": str},
    match={"amount": within(pct=1), "memo": ignore},
)


@once.tool(intent=REFUND)
def refund(order_id: str, amount: int, currency: str = "usd", memo: str = "") -> str:
    return stripe.Refund.create(...).id


refund("o1", 500, memo="damaged")  # runs
refund("o1", 499, memo="damaged item")  # within 1%: returns stored result
refund("o1", 450)  # raises KeyConflict naming `amount`
```

### Rich Python Types Out of the Box

Arguments and return values accept standard JSON types **plus** Pydantic v2 models (`model_dump(mode="json")`), `dataclasses`, `UUID`, `Decimal`, `datetime`/`date`/`time`, `Enum`, `Path`, and `set`/`frozenset` (canonically sorted)—handled directly in the Rust core with zero overhead on primitive hot paths.

### Crash Safety, `verify`, and Built-in Verifiers

| Status | Meaning | On replay |
|---|---|---|
| `pending` | claimed, running now (or owner died) | raises `EffectPending` (or waits up to `wait=`) |
| `done` | finished, result stored | returns stored result |
| `failed` | raised a known error | raises `EffectFailed` |
| `unknown` | timed out or interrupted mid-call | raises `EffectUnknown` |

Failed and unknown calls never auto-retry. Attach a `verify` callback (or use the built-in `stripe_verifier` / `http_verifier` in `once.verifiers`) so `once` can confirm whether the downstream effect happened before re-running:

```python
import stripe
from once.verifiers import stripe_params, stripe_verifier

client = stripe.StripeClient("sk_...")


@once.tool(name="charge_card", verify=stripe_verifier("payment_intent", client=client))
def charge_card(amount: int, customer: str, idempotency_key: str | None = None) -> dict:
    params = {"amount": amount, "currency": "usd", "customer": customer, "confirm": True}
    return client.v1.payment_intents.create(**stripe_params(idempotency_key, params)).to_dict()
```

### Pooled Postgres, Async, TTL, Hooks & OpenTelemetry

- **SQLite (default)** — bundled in the wheel, WAL mode, per-thread prepared statements, non-blocking async fast path.
- **Postgres** — `Once("postgresql://user:pass@db/app")` for multi-host workers. Pass `PostgresStore(dsn, pool_size=8)` for built-in concurrent connection pooling, or `PostgresStore(pool=my_pool)` to share an existing `psycopg_pool.ConnectionPool`.
- **Async** — `@once.tool` works on `async def` functions (`await once.aexecute(...)`); same-process sync/async callers share an in-flight lock.
- **TTL** — `Once(..., ttl=timedelta(days=30))` or `@once.tool(ttl=3600)` expires `done` records; clean up with `once gc --expired`.
- **Observability** — `Hooks(on_claim=..., on_done=..., on_replay=...)` and `agent-once[otel]` OpenTelemetry spans (`once <tool_name>`).

### CLI

```bash
once ls [--status unknown] [--limit 20] [--json]
once show 3f2a
once reset [--force] 3f2a
once gc --older-than 7d | --expired
once mcp-proxy --db once.db [--scope-arg order_id] -- <upstream-mcp-command...>
```

## Performance

The hot path (`canonical_json`, `make_key`, `args_hash`, JSON codecs, `vectorcall` tool wrappers, and a WAL `-shm` header-validated replay cache) runs in Rust (`once._native`).

Measured with `python benchmarks/bench.py` (Python 3.12, AMD Ryzen 7 PRO 5850U, file-backed SQLite WAL):

| Operation | Latency | Throughput |
|---|---|---|
| `canonical_json` (small) | 0.64 µs/op | 1,564,000 ops/s |
| `make_key` (small) | 1.08 µs/op | 930,000 ops/s |
| `sync @once.tool` replay (file SQLite) | 1.91 µs/op | 524,000 ops/s |
| `sync @once.tool(intent=...)` replay (file SQLite) | 1.81 µs/op | 552,000 ops/s |
| `sync @once.tool` cold write (file SQLite) | 98.3 µs/op | 10,170 ops/s |
| `async @once.tool` replay (file SQLite) | 2.37 µs/op | 423,000 ops/s |
| 8-thread replay (file SQLite) | 1.91 µs/op | 523,000 ops/s |

## Documentation & Limitations

`once` is **at-most-once**, not magic exactly-once: if a process dies *after* the downstream side effect completes but *before* the result is stored, the record stays `pending` and blocks retries until `verify` (with `stale_after`) or `once reset` resolves it. Forwarding `idempotency_key` to downstream APIs closes that gap completely.

Full documentation: **[Quickstart](https://frogscooper.dev/once/quickstart/)** · **[Concepts](https://frogscooper.dev/once/concepts/)** · **[Intents](https://frogscooper.dev/once/intents/)** · **[Backends](https://frogscooper.dev/once/backends/)** · **[Verifiers](https://frogscooper.dev/once/verifiers/)** · **[Integrations](https://frogscooper.dev/once/integrations/)** · **[CLI](https://frogscooper.dev/once/cli/)**

## License

MIT
