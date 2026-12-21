"""Tests for the zero-dependency MCP JSON-RPC / stdio proxy."""

from __future__ import annotations

import asyncio
import json
import subprocess
import sys
from pathlib import Path
from typing import Any

import pytest

from once import Once
from once.cli import main as cli_main
from once.integrations.mcp import MCPProxy


def test_mcp_proxy_deduplicates_and_preserves_request_id(tmp_path: Path) -> None:
    once = Once(tmp_path / "once.db")
    proxy = MCPProxy(once, scope_arg="order_id")
    upstream_calls: list[dict[str, Any]] = []

    async def forward(msg: dict[str, Any]) -> dict[str, Any] | None:
        upstream_calls.append(msg)
        return {
            "jsonrpc": "2.0",
            "id": msg["id"],
            "result": {
                "content": [{"type": "text", "text": f"charge_{len(upstream_calls)}"}],
                "isError": False,
            },
        }

    async def run() -> list[dict[str, Any] | None]:
        req1 = {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "charge_card", "arguments": {"order_id": "o1", "amount": 500}},
        }
        req2 = {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {"name": "charge_card", "arguments": {"order_id": "o1", "amount": 500}},
        }
        req3 = {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "charge_card", "arguments": {"order_id": "o2", "amount": 500}},
        }
        return [
            await proxy.handle_message(req1, forward),
            await proxy.handle_message(req2, forward),
            await proxy.handle_message(req3, forward),
        ]

    r1, r2, r3 = asyncio.run(run())
    assert len(upstream_calls) == 2
    assert r1 is not None and r1["id"] == 1
    assert r2 is not None and r2["id"] == 2
    assert r2["result"] == r1["result"]
    assert r3 is not None and r3["id"] == 3
    assert r3["result"]["content"][0]["text"] == "charge_2"
    once.close()


def test_mcp_proxy_skips_readonly_tools_from_tools_list(tmp_path: Path) -> None:
    once = Once(tmp_path / "once.db")
    proxy = MCPProxy(once)
    calls: list[str] = []

    async def forward(msg: dict[str, Any]) -> dict[str, Any] | None:
        if msg["method"] == "tools/list":
            return {
                "jsonrpc": "2.0",
                "id": msg["id"],
                "result": {
                    "tools": [
                        {"name": "get_balance", "annotations": {"readOnlyHint": True}},
                        {"name": "charge_card", "annotations": {"readOnlyHint": False}},
                        {"name": "send_email"},
                    ]
                },
            }
        name = msg["params"]["name"]
        calls.append(name)
        return {
            "jsonrpc": "2.0",
            "id": msg["id"],
            "result": {"content": [{"type": "text", "text": f"{name}_{len(calls)}"}]},
        }

    async def run() -> None:
        await proxy.handle_message({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}, forward)
        assert not proxy.should_guard("get_balance")
        assert proxy.should_guard("charge_card")
        assert proxy.should_guard("send_email")

        for i in range(2):
            await proxy.handle_message(
                {
                    "jsonrpc": "2.0",
                    "id": 10 + i,
                    "method": "tools/call",
                    "params": {"name": "get_balance", "arguments": {"acct": "a1"}},
                },
                forward,
            )
            await proxy.handle_message(
                {
                    "jsonrpc": "2.0",
                    "id": 20 + i,
                    "method": "tools/call",
                    "params": {"name": "charge_card", "arguments": {"acct": "a1"}},
                },
                forward,
            )

    asyncio.run(run())
    assert calls == ["get_balance", "charge_card", "get_balance"]
    once.close()


def test_mcp_proxy_allowlist_exclude_and_scope_mapping(tmp_path: Path) -> None:
    once = Once(tmp_path / "once.db")
    proxy = MCPProxy(
        once,
        tools=["charge_card", "send_email"],
        exclude_tools=["send_email"],
        scope="default_scope",
        scope_arg={"charge_card": "order_id"},
    )
    assert proxy.should_guard("charge_card")
    assert not proxy.should_guard("send_email")
    assert not proxy.should_guard("other_tool")

    calls = 0

    async def forward(msg: dict[str, Any]) -> dict[str, Any] | None:
        nonlocal calls
        calls += 1
        if "id" not in msg:
            return None
        return {"jsonrpc": "2.0", "id": msg["id"], "result": {"n": calls}}

    async def run() -> None:
        # Notification (no id) passes through directly.
        notif = {"jsonrpc": "2.0", "method": "notifications/initialized"}
        await proxy.handle_message(notif, forward)
        # Excluded tool passes through every time.
        for i in range(2):
            await proxy.handle_message(
                {
                    "jsonrpc": "2.0",
                    "id": i + 1,
                    "method": "tools/call",
                    "params": {"name": "send_email", "arguments": {"to": "a@b.com"}},
                },
                forward,
            )
        # Guarded tool with missing scope_arg falls back to self.scope.
        for i in range(2):
            await proxy.handle_message(
                {
                    "jsonrpc": "2.0",
                    "id": i + 10,
                    "method": "tools/call",
                    "params": {"name": "charge_card", "arguments": {"amount": 100}},
                },
                forward,
            )

    asyncio.run(run())
    assert calls == 4  # 1 notification + 2 send_email + 1 charge_card
    once.close()


def test_mcp_proxy_upstream_errors_and_is_error(tmp_path: Path) -> None:
    once = Once(tmp_path / "once.db")
    proxy = MCPProxy(once)
    calls = 0

    async def forward(msg: dict[str, Any]) -> dict[str, Any] | None:
        nonlocal calls
        calls += 1
        name = msg["params"]["name"]
        if name == "rpc_fail":
            return {"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32602, "message": "bad"}}
        return {
            "jsonrpc": "2.0",
            "id": msg["id"],
            "result": {"content": [{"type": "text", "text": "declined"}], "isError": True},
        }

    async def run() -> tuple[Any, Any, Any, Any]:
        req_rpc = {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {"name": "rpc_fail", "arguments": {"x": 1}},
        }
        r1 = await proxy.handle_message(req_rpc, forward)
        r2 = await proxy.handle_message({**req_rpc, "id": 2}, forward)

        req_is_err = {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "tool_fail", "arguments": {"x": 1}},
        }
        r3 = await proxy.handle_message(req_is_err, forward)
        r4 = await proxy.handle_message({**req_is_err, "id": 4}, forward)
        return r1, r2, r3, r4

    r1, r2, r3, r4 = asyncio.run(run())
    assert calls == 2
    assert r1["error"]["code"] == -32602
    assert r2["error"]["code"] == -32000
    assert r2["error"]["data"]["once_error"] == "EffectFailed"
    assert r2["error"]["data"]["status"] == "failed"
    assert r3["result"]["isError"] is True
    assert r4["error"]["code"] == -32000
    assert r4["error"]["data"]["once_error"] == "EffectFailed"
    once.close()


FAKE_MCP_SERVER = """
import json, sys

counter_path = sys.argv[1]

def bump(name):
    with open(counter_path, "a", encoding="utf-8") as f:
        f.write(name + "\\n")

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        resp = {"jsonrpc": "2.0", "id": req_id, "result": {"protocolVersion": "2024-11-05"}}
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [
                    {"name": "read_item", "annotations": {"readOnlyHint": True}},
                    {"name": "create_charge", "annotations": {"readOnlyHint": False}},
                ]
            },
        }
    elif method == "tools/call":
        name = msg["params"]["name"]
        bump(name)
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"content": [{"type": "text", "text": f"ok:{name}"}], "isError": False},
        }
    else:
        continue
    sys.stdout.write(json.dumps(resp) + "\\n")
    sys.stdout.flush()
"""


def test_mcp_proxy_stdio_end_to_end_cli(tmp_path: Path) -> None:
    server_script = tmp_path / "fake_server.py"
    server_script.write_text(FAKE_MCP_SERVER, encoding="utf-8")
    counter_file = tmp_path / "calls.log"
    db_file = tmp_path / "proxy.db"

    messages = [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "create_charge", "arguments": {"order_id": "o1", "amount": 100}},
        },
        {
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "create_charge", "arguments": {"order_id": "o1", "amount": 100}},
        },
        {
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {"name": "read_item", "arguments": {"id": "1"}},
        },
        {
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {"name": "read_item", "arguments": {"id": "1"}},
        },
    ]
    stdin_payload = "\n".join(json.dumps(m) for m in messages) + "\n"

    proc = subprocess.run(
        [
            sys.executable,
            "-m",
            "once",
            "mcp-proxy",
            "--db",
            str(db_file),
            "--scope-arg",
            "order_id",
            "--",
            sys.executable,
            str(server_script),
            str(counter_file),
        ],
        input=stdin_payload,
        text=True,
        capture_output=True,
        timeout=20,
        check=True,
    )
    responses = [json.loads(line) for line in proc.stdout.strip().splitlines()]
    by_id = {r["id"]: r for r in responses}
    assert set(by_id) == {1, 2, 3, 4, 5, 6}
    assert by_id[3]["result"] == by_id[4]["result"]
    assert by_id[3]["result"]["content"][0]["text"] == "ok:create_charge"
    # create_charge ran once; read_item (readOnlyHint=True) ran twice.
    logged = counter_file.read_text(encoding="utf-8").splitlines()
    assert logged.count("create_charge") == 1
    assert logged.count("read_item") == 2


def test_mcp_proxy_cli_requires_upstream_command() -> None:
    with pytest.raises(SystemExit) as exc:
        cli_main(["mcp-proxy"])
    assert exc.value.code == 2


def test_mcp_proxy_in_process_stdio_and_edge_cases(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    import io

    server_script = tmp_path / "fake_server.py"
    server_script.write_text(FAKE_MCP_SERVER, encoding="utf-8")
    counter_file = tmp_path / "calls_inproc.log"
    db_file = tmp_path / "proxy_inproc.db"

    once = Once(db_file)
    proxy = MCPProxy(once, scope_arg="order_id")

    with pytest.raises(ValueError, match="must not be empty"):
        asyncio.run(proxy.run_stdio([]))

    messages: list[Any] = [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}},
        {"jsonrpc": "2.0", "method": "notifications/initialized"},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/list"},
        {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "create_charge", "arguments": {"order_id": "o1", "amount": 50}},
        },
        {
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {"name": "create_charge", "arguments": {"order_id": "o1", "amount": 50}},
        },
    ]
    raw_lines = "\n".join(json.dumps(m) for m in messages) + "\nnot-json\n[]\n\n"
    in_buf = io.BytesIO(raw_lines.encode("utf-8"))
    out_buf = io.BytesIO()

    code = asyncio.run(
        proxy.run_stdio(
            [sys.executable, str(server_script), str(counter_file)],
            stdin=in_buf,
            stdout=out_buf,
        )
    )
    assert code == 0
    responses = [json.loads(line) for line in out_buf.getvalue().decode().strip().splitlines()]
    by_id = {r["id"]: r for r in responses}
    assert set(by_id) == {1, 2, 3, 4}
    assert by_id[3]["result"] == by_id[4]["result"]
    assert counter_file.read_text(encoding="utf-8").splitlines() == ["create_charge"]

    # Edge cases in handle_message: malformed params / tools/list / None response.
    async def edge_checks() -> None:
        async def echo(msg: dict[str, Any]) -> dict[str, Any] | None:
            return {"jsonrpc": "2.0", "id": msg.get("id"), "result": "ok"}

        assert (
            await proxy.handle_message(
                {"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": "bad"}, echo
            )
        ) == {"jsonrpc": "2.0", "id": 1, "result": "ok"}
        assert (
            await proxy.handle_message(
                {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": ""}}, echo
            )
        ) == {"jsonrpc": "2.0", "id": 2, "result": "ok"}
        proxy._observe_tools_list({"result": "not-a-dict"})
        proxy._observe_tools_list({"result": {"tools": "not-a-list"}})
        proxy._observe_tools_list({"result": {"tools": ["skip-me"]}})

        async def none_forward(msg: dict[str, Any]) -> dict[str, Any] | None:
            return None

        with pytest.raises(RuntimeError, match="no response"):
            await proxy.handle_message(
                {
                    "jsonrpc": "2.0",
                    "id": 9,
                    "method": "tools/call",
                    "params": {"name": "boom", "arguments": {}},
                },
                none_forward,
            )

    asyncio.run(edge_checks())
    once.close()

    # In-process CLI invocation via monkeypatched stdin/stdout.
    cli_in = io.BytesIO(
        (
            json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}) + "\n"
        ).encode("utf-8")
    )
    cli_out = io.BytesIO()
    monkeypatch.setattr(sys, "stdin", type("S", (), {"buffer": cli_in})())
    monkeypatch.setattr(sys, "stdout", type("S", (), {"buffer": cli_out})())
    rc = cli_main(
        [
            "mcp-proxy",
            "--db",
            str(tmp_path / "cli_proxy.db"),
            "--",
            sys.executable,
            str(server_script),
            str(tmp_path / "cli_calls.log"),
        ]
    )
    assert rc == 0
    assert json.loads(cli_out.getvalue().decode().strip())["id"] == 1
