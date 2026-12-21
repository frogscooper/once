"""Idempotent stdio / JSON-RPC proxy for any third-party MCP server.

Sits between an MCP client (Claude Desktop, Cursor, an agent framework, etc.)
and any upstream MCP server without modifying the server's code:

    once mcp-proxy --db stripe.db -- npx -y @stripe/mcp

Every ``tools/call`` request is guarded by ``Once`` using the tool name,
arguments, and scope. Duplicate calls return the stored MCP tool result
without forwarding to the upstream server. Tools that advertise
``annotations.readOnlyHint = true`` in ``tools/list`` pass through unguarded
by default.

Requires no third-party dependencies (speaks MCP JSON-RPC 2.0 directly).
"""

from __future__ import annotations

import asyncio
import json
import sys
from collections.abc import Awaitable, Callable, Collection, Mapping, Sequence
from pathlib import Path
from typing import Any

from ..core import TTL, Once, current_scope
from ..exceptions import EffectError, OnceError
from ..key import make_key

ForwardFn = Callable[[dict[str, Any]], Awaitable[dict[str, Any] | None]]


class _UpstreamError(Exception):
    """Carries a JSON-RPC error or MCP isError result returned by the upstream server."""

    def __init__(self, payload: dict[str, Any], *, is_rpc_error: bool) -> None:
        self.payload = payload
        self.is_rpc_error = is_rpc_error
        msg = (
            str(payload.get("message", "upstream MCP error"))
            if is_rpc_error
            else "upstream MCP tool returned isError=true"
        )
        super().__init__(msg)


class MCPProxy:
    """Guard ``tools/call`` JSON-RPC requests to any upstream MCP server with ``Once``.

    Parameters
    ----------
    once:
        The ``Once`` instance backing idempotency records.
    tools:
        Optional allowlist of tool names to guard. When ``None`` (the default),
        every tool is guarded except those in ``exclude_tools`` (and tools
        marked ``readOnlyHint=True`` when ``skip_readonly=True``).
    exclude_tools:
        Tool names that always pass straight through to the upstream server.
    skip_readonly:
        When ``True`` (default), passively inspect ``tools/list`` responses and
        skip guarding tools whose ``annotations.readOnlyHint`` is ``True``.
    scope:
        Default scope for proxied calls when ``scope_arg`` is not set or absent.
        Falls back to the enclosing ``once.scope()`` if ``None``.
    scope_arg:
        Name of a tool argument whose value becomes the scope (e.g.
        ``"order_id"``), or a mapping ``{tool_name: arg_name}``.
    ttl:
        Optional TTL for stored tool results (seconds or ``timedelta``).
    timeout:
        Optional per-call timeout in seconds.
    """

    def __init__(
        self,
        once: Once,
        *,
        tools: Collection[str] | None = None,
        exclude_tools: Collection[str] = (),
        skip_readonly: bool = True,
        scope: str | None = None,
        scope_arg: str | Mapping[str, str] | None = None,
        ttl: TTL | None = None,
        timeout: float | None = None,
    ) -> None:
        self.once = once
        self.tools: frozenset[str] | None = frozenset(tools) if tools is not None else None
        self.exclude_tools: frozenset[str] = frozenset(exclude_tools)
        self.skip_readonly = skip_readonly
        self.scope = scope
        self.scope_arg = scope_arg
        self.ttl = ttl
        self.timeout = timeout
        self._readonly_tools: set[str] = set()
        self._tools_list_ready: asyncio.Event | None = None

    def should_guard(self, tool_name: str) -> bool:
        """Return whether calls to ``tool_name`` should be guarded by ``Once``."""
        if tool_name in self.exclude_tools:
            return False
        if self.tools is not None:
            return tool_name in self.tools
        return not (self.skip_readonly and tool_name in self._readonly_tools)

    def _scope_for(self, tool_name: str, arguments: Mapping[str, Any]) -> str | None:
        arg_name: str | None = None
        if isinstance(self.scope_arg, str):
            arg_name = self.scope_arg
        elif isinstance(self.scope_arg, Mapping):
            arg_name = self.scope_arg.get(tool_name)
        if arg_name is not None and arg_name in arguments and arguments[arg_name] is not None:
            return str(arguments[arg_name])
        if self.scope is not None:
            return self.scope
        return current_scope()

    def _observe_tools_list(self, response: dict[str, Any]) -> None:
        result = response.get("result")
        if not isinstance(result, dict):
            return
        tool_list = result.get("tools")
        if not isinstance(tool_list, list):
            return
        readonly: set[str] = set()
        for item in tool_list:
            if not isinstance(item, dict):
                continue
            name = item.get("name")
            annotations = item.get("annotations")
            if (
                isinstance(name, str)
                and isinstance(annotations, dict)
                and annotations.get("readOnlyHint") is True
            ):
                readonly.add(name)
        self._readonly_tools = readonly

    async def handle_message(
        self, message: dict[str, Any], forward: ForwardFn
    ) -> dict[str, Any] | None:
        """Process one client->server JSON-RPC message and return the response (or None)."""
        method = message.get("method")
        has_id = "id" in message and message["id"] is not None

        if method == "tools/list" and has_id:
            ready = asyncio.Event()
            self._tools_list_ready = ready
            try:
                resp = await forward(message)
                if resp is not None:
                    self._observe_tools_list(resp)
                return resp
            finally:
                ready.set()

        if method != "tools/call" or not has_id:
            return await forward(message)

        if self.skip_readonly and self._tools_list_ready is not None:
            await self._tools_list_ready.wait()

        req_id = message["id"]
        params = message.get("params")
        if not isinstance(params, dict):
            return await forward(message)
        tool_name = params.get("name")
        if not isinstance(tool_name, str) or not tool_name:
            return await forward(message)
        raw_args = params.get("arguments")
        arguments: dict[str, Any] = dict(raw_args) if isinstance(raw_args, Mapping) else {}

        if not self.should_guard(tool_name):
            return await forward(message)

        call_scope = self._scope_for(tool_name, arguments)
        key = make_key(tool_name, arguments, call_scope)

        async def _invoke() -> Any:
            resp = await forward(message)
            if resp is None:
                raise RuntimeError("upstream MCP server returned no response for tools/call")
            if "error" in resp:
                raise _UpstreamError(resp["error"], is_rpc_error=True)
            result = resp.get("result")
            if isinstance(result, dict) and result.get("isError") is True:
                raise _UpstreamError(result, is_rpc_error=False)
            return result

        try:
            result = await self.once.aexecute(
                _invoke,
                key=key,
                tool_name=tool_name,
                scope=call_scope,
                timeout=self.timeout,
                ttl=self.ttl,
            )
        except _UpstreamError as exc:
            if exc.is_rpc_error:
                return {"jsonrpc": "2.0", "id": req_id, "error": exc.payload}
            return {"jsonrpc": "2.0", "id": req_id, "result": exc.payload}
        except OnceError as exc:
            data: dict[str, Any] = {"once_error": type(exc).__name__, "key": key}
            if isinstance(exc, EffectError):
                data["status"] = exc.record.status.value
            return {
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32000,
                    "message": str(exc),
                    "data": data,
                },
            }

        return {"jsonrpc": "2.0", "id": req_id, "result": result}

    async def run_stdio(
        self,
        command: Sequence[str],
        *,
        env: Mapping[str, str] | None = None,
        cwd: str | Path | None = None,
        stdin: Any = None,
        stdout: Any = None,
    ) -> int:
        """Spawn an upstream MCP stdio server and proxy stdin/stdout through ``Once``."""
        if not command:
            raise ValueError("upstream command must not be empty")

        in_stream = sys.stdin.buffer if stdin is None else stdin
        out_stream = sys.stdout.buffer if stdout is None else stdout

        proc = await asyncio.create_subprocess_exec(
            *command,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=None,
            env=dict(env) if env is not None else None,
            cwd=str(cwd) if cwd is not None else None,
        )
        assert proc.stdin is not None and proc.stdout is not None

        loop = asyncio.get_running_loop()
        pending: dict[Any, asyncio.Future[dict[str, Any]]] = {}
        upstream_write_lock = asyncio.Lock()
        stdout_write_lock = asyncio.Lock()

        async def write_stdout(msg: dict[str, Any]) -> None:
            line = (json.dumps(msg, separators=(",", ":")) + "\n").encode("utf-8")
            async with stdout_write_lock:
                await loop.run_in_executor(None, _write_flush, out_stream, line)

        async def write_upstream(msg: dict[str, Any]) -> None:
            assert proc.stdin is not None
            line = (json.dumps(msg, separators=(",", ":")) + "\n").encode("utf-8")
            async with upstream_write_lock:
                proc.stdin.write(line)
                await proc.stdin.drain()

        async def forward(msg: dict[str, Any]) -> dict[str, Any] | None:
            has_id = "id" in msg and msg["id"] is not None
            if not has_id:
                await write_upstream(msg)
                return None
            req_id = msg["id"]
            fut: asyncio.Future[dict[str, Any]] = loop.create_future()
            pending[req_id] = fut
            try:
                await write_upstream(msg)
                return await fut
            finally:
                pending.pop(req_id, None)

        async def pump_upstream_stdout() -> None:
            assert proc.stdout is not None
            while True:
                raw = await proc.stdout.readline()
                if not raw:
                    break
                text = raw.decode("utf-8", errors="replace").strip()
                if not text:
                    continue
                try:
                    msg = json.loads(text)
                except json.JSONDecodeError:
                    continue
                if isinstance(msg, dict) and "id" in msg and "method" not in msg:
                    fut = pending.get(msg["id"])
                    if fut is not None and not fut.done():
                        fut.set_result(msg)
                        continue
                if isinstance(msg, dict):
                    await write_stdout(msg)
            # Fail any still-waiting callers if upstream exits unexpectedly.
            for fut in list(pending.values()):
                if not fut.done():
                    fut.set_exception(RuntimeError("upstream MCP server closed stdout"))

        async def handle_line(raw: bytes) -> None:
            text = raw.decode("utf-8", errors="replace").strip()
            if not text:
                return
            try:
                msg = json.loads(text)
            except json.JSONDecodeError:
                return
            if not isinstance(msg, dict):
                return
            resp = await self.handle_message(msg, forward)
            if resp is not None:
                await write_stdout(resp)

        upstream_task = asyncio.create_task(pump_upstream_stdout())
        in_flight_tasks: set[asyncio.Task[None]] = set()
        try:
            while True:
                raw = await loop.run_in_executor(None, in_stream.readline)
                if not raw:
                    break
                task = asyncio.create_task(handle_line(raw))
                in_flight_tasks.add(task)
                task.add_done_callback(in_flight_tasks.discard)
            if in_flight_tasks:
                await asyncio.gather(*in_flight_tasks, return_exceptions=True)
        finally:
            if proc.stdin is not None and not proc.stdin.is_closing():
                proc.stdin.close()
            try:
                await asyncio.wait_for(upstream_task, timeout=5.0)
            except (asyncio.TimeoutError, Exception):
                upstream_task.cancel()
            try:
                code = await asyncio.wait_for(proc.wait(), timeout=5.0)
            except asyncio.TimeoutError:
                proc.terminate()
                code = await proc.wait()
        return code


def _write_flush(stream: Any, data: bytes) -> None:
    stream.write(data)
    stream.flush()
