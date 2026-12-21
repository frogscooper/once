# once

`once` makes side-effecting tool calls (charge a card, send an email, create a ticket) safe for an AI agent to retry. Each distinct call runs at most once. A repeat gets the stored result instead of running the side effect again.

Agents retry after timeouts, crash and resume, or re-plan and call the same tool twice. `once` records every call in SQLite or Postgres under an idempotency key, so the duplicates do nothing.

```python
from once import Once

once = Once()  # SQLite in ./once.db


@once.tool
def send_invoice(customer: str, amount: int) -> str:
    return billing.send(customer, amount)


with once.scope("order_456"):
    send_invoice("cus_123", 1000)  # sends
    send_invoice("cus_123", 1000)  # returns the stored result, sends nothing
```

## Install

```
pip install agent-once
```

The import name is `once`. It needs Python 3.10 or newer and has no runtime dependencies. Wheels for Linux (`manylinux` and `musllinux`/Alpine), macOS (`universal2`), and Windows bundle the Rust core and SQLite; building from the sdist needs a Rust toolchain. Extras add optional pieces:

| extra | adds |
|-------|------|
| `postgres` | `PostgresStore` (psycopg 3) |
| `stripe` | the Stripe client for `stripe_verifier` |
| `otel` | OpenTelemetry spans |

The `mcp`, `langchain`, `openai-agents`, `pydantic-ai` and `crewai` extras install the frameworks for the [integrations](integrations/index.md).

## Performance

Key, hash and JSON handling runs in a small Rust extension (`once._native`), and settled replays come from a WAL `-shm` cache without a SQLite call. In `benchmarks/bench.py`, replays are sub-microsecond (over 1M ops/s, 100x-270x faster than the pure-Python path), and file-backed SQLite cold writes are 18x-25x faster. [Backends](backends.md#sqlite) has the storage details.

## Where to go next

- [Quickstart](quickstart.md): a tool, a scope, an explicit key.
- [Concepts](concepts.md): statuses, unknown outcomes, `verify`, `stale_after`, scopes and keys.
- [Intents](intents.md): replay when a retry rounds an amount or rewords a memo, with a tolerance per field.
- [Expiry and gc](ttl.md): let a result run again after a while.
- [Backends](backends.md): SQLite, pooled Postgres, or your own store.
- [Verifiers](verifiers.md): ready-made `verify` callbacks for Stripe and HTTP.
- [Hooks and OpenTelemetry](hooks.md): see what each call did.
- [Integrations](integrations/index.md): MCP (including `once mcp-proxy` for any third-party server), LangChain, OpenAI Agents SDK, Pydantic AI, CrewAI.
- [CLI](cli.md): inspect, clean up, and proxy MCP servers.
- [Why not just X](why-not.md): Stripe keys, Temporal, a Redis lock.

`once` is at-most-once, not exactly-once. If a process dies after the effect happened but before the result was written, the call is not run again on its own. [Concepts](concepts.md#stale_after) explains what happens then and how `verify` closes the gap.
