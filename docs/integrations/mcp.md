# MCP

```
pip install 'agent-once[mcp]'
```

`once.integrations.mcp.once_tool` wraps an MCP server tool. Register the result with your server as usual:

```python
from mcp.server.mcpserver import Context, MCPServer

from once import Once
from once.integrations.mcp import once_tool

mcp = MCPServer("payments")
once = Once("once.db")


@mcp.tool()
@once_tool(once, name="charge_card", scope_arg="order_id")
async def charge_card(
    order_id: str, amount: int, customer: str, ctx: Context, idempotency_key: str | None = None
) -> dict:
    charge = await payments.charge(customer, amount, idempotency_key=idempotency_key)
    return {"charge_id": charge.id}
```

This is `mcp` 2.x. On 1.x the server class is `FastMCP`: `from mcp.server.fastmcp import Context, FastMCP`.

```python
once_tool(
    once,
    fn=None,
    /,
    *,
    name=None,
    timeout=None,
    ttl=None,
    key=None,
    intent=None,
    verify=None,
    scope_arg=None,
    context_arg=None,
)
```

`name`, `timeout`, `ttl`, `key`, [`intent`](../intents.md) and `verify` work as in `@once.tool`; `ttl` is seconds or a `timedelta` (see [Expiry and gc](../ttl.md)).

The scope is, in order:

1. the value of the `scope_arg` tool argument, if set.
2. the MCP session id, from the `mcp-session-id` header of the request, found through the tool's `Context` argument.
3. the enclosing `once.scope()`, if any.

The context argument is found by its `Context` annotation or the names `ctx` and `context`; `context_arg=` names it explicitly. It is left out of the key. An `idempotency_key` parameter gets the computed key like with `@once.tool`, and is hidden from the tool's signature so the model is never asked for it.

A session id only scopes one client session. Retries from a reconnected client get a new session, so for effects that must happen once per order or per job, use `scope_arg`.

`examples/mcp_server.py` in the repo is a runnable server.

## MCP Proxy (any third-party server)

To guard a third-party MCP server without modifying its code, put `once mcp-proxy` in front of it:

```bash
once mcp-proxy --db stripe.db --scope-arg order_id -- npx -y @stripe/mcp
```

Or in an MCP client config (Claude Desktop, Cursor, etc.):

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

`once mcp-proxy` speaks MCP JSON-RPC 2.0 directly (no extra packages required). It passively inspects `tools/list` responses and skips tools annotated with `readOnlyHint: true` unless `--guard-readonly` is passed. Use `--tool NAME` (allowlist), `--exclude-tool NAME` (denylist), `--scope`, `--ttl`, and `--timeout` to customize behavior.

Programmatically, use `once.integrations.mcp.MCPProxy` (`handle_message` for custom transports or `run_stdio` for subprocesses).
