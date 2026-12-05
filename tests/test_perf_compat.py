"""Tests for fast-path signature binding, single-pass key hashing, and OTel no-op bypass."""

from __future__ import annotations

import asyncio
import functools
from pathlib import Path
from typing import Any

import pytest

from once import Once, _otel, args_hash, canonical_json, make_key
from once.key import key_and_hash_from_json


def test_key_and_hash_from_json_matches_make_key_and_args_hash() -> None:
    args = {"b": [1, True, None, "caf\u00e9"], "a": {"z": 2.5, "y": -0.0}}
    tool = "charge/card"
    for scope in (None, "", "run_1", "scope\nwith\ttabs"):
        tool_json = canonical_json(tool)
        args_json = canonical_json(args)
        key, h = key_and_hash_from_json(tool_json, args_json, scope, None)
        assert key == make_key(tool, args, scope)
        assert h == args_hash({"tool": tool, "args": args})
        exp_key, exp_h = key_and_hash_from_json(tool_json, args_json, scope, "explicit")
        assert exp_key == "explicit"
        assert exp_h == h


def test_sig_plan_binding_edge_cases(tmp_path: Path) -> None:
    once = Once(tmp_path / "sig.db")

    @once.tool
    def kwonly(a: int, *, b: str = "x", c: int) -> list[Any]:
        return [a, b, c]

    assert kwonly(1, c=3) == [1, "x", 3]
    assert kwonly(a=1, b="x", c=3) == [1, "x", 3]
    kwonly_any: Any = kwonly
    with pytest.raises(TypeError):
        kwonly_any(1)
    with pytest.raises(TypeError):
        kwonly_any(1, c=3, extra=4)
    with pytest.raises(TypeError):
        kwonly_any(1, a=2, c=3)
    with pytest.raises(TypeError):
        kwonly_any(1, 2, c=3)

    @once.tool
    def with_varargs(a: int, *rest: int, **extra: Any) -> dict[str, Any]:
        return {"a": a, "rest": list(rest), "extra": extra}

    assert with_varargs(1, 2, 3, k="v") == {"a": 1, "rest": [2, 3], "extra": {"k": "v"}}

    @once.tool
    def with_posonly(a: int, /, b: int = 2) -> int:
        return a + b

    assert with_posonly(1) == 3
    assert with_posonly(1, 2) == 3

    # Non-weakrefable callable (functools.partial)
    def base(x: int, y: int) -> int:
        return x + y

    part = functools.partial(base, 10)
    assert once.execute(part, key="p", y=5) == 15
    assert once.execute(part, key="p", y=5) == 15

    # Missing required positional arg with defaults on later params
    @once.tool
    def req_and_opt(a: int, b: int, c: int = 3) -> int:
        return a + b + c

    with pytest.raises(TypeError):
        req_and_opt(1)  # type: ignore[call-arg]
    assert req_and_opt(1, 2) == 6
    once.close()


def test_async_replay_conflict_on_fast_path(tmp_path: Path) -> None:
    from once import KeyConflict

    once = Once(tmp_path / "async_fast.db")

    async def charge(amount: int) -> int:
        return amount

    assert asyncio.run(once.aexecute(charge, key="k", amount=10)) == 10
    assert asyncio.run(once.aexecute(charge, key="k", amount=10)) == 10
    with pytest.raises(KeyConflict):
        asyncio.run(once.aexecute(charge, key="k", amount=20))
    once.close()


def test_otel_active_tracer_noop_detection(monkeypatch: pytest.MonkeyPatch) -> None:
    class FakeNoOp:
        pass

    class FakeProxy:
        def __init__(self, real: Any) -> None:
            self._real_tracer = real
            self._tracer = real if real is not None else FakeNoOp()

    class FakeMod:
        _TRACER_PROVIDER: Any = None

    monkeypatch.setattr(_otel, "_proxy_tracer_type", FakeProxy)
    monkeypatch.setattr(_otel, "_noop_tracer_type", FakeNoOp)
    monkeypatch.setattr(_otel, "_otel_trace", FakeMod)

    # Unconfigured proxy -> None
    monkeypatch.setattr(_otel, "_tracer", FakeProxy(None))
    assert _otel.active_tracer() is None

    # Configured proxy resolving to real tracer -> returns real tracer
    real = object()
    FakeMod._TRACER_PROVIDER = object()
    monkeypatch.setattr(_otel, "_tracer", FakeProxy(real))
    assert _otel.active_tracer() is real

    # Direct NoOpTracer -> None
    monkeypatch.setattr(_otel, "_tracer", FakeNoOp())
    assert _otel.active_tracer() is None

    # Custom tracer -> returned directly
    monkeypatch.setattr(_otel, "_tracer", real)
    assert _otel.active_tracer() is real
