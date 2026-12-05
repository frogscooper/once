"""Correctness tests for the native vectorcall FastTool and WAL -shm replay cache."""

from __future__ import annotations

import asyncio
import sqlite3
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any

import pytest

from once import (
    EffectFailed,
    EffectUnknown,
    Hooks,
    KeyConflict,
    Once,
    OnceError,
    Status,
    equal_after,
    ignore,
    intent,
    within,
)


def test_cross_process_reset_invalidates_wal_shm_cache(tmp_path: Path) -> None:
    db = tmp_path / "cross.db"
    calls = 0
    once = Once(db)

    @once.tool
    def compute(x: int) -> dict[str, int]:
        nonlocal calls
        calls += 1
        return {"calls": calls, "x": x}

    assert compute(7) == {"calls": 1, "x": 7}
    # Warm WAL-shm cache hits
    for _ in range(5):
        assert compute(7) == {"calls": 1, "x": 7}
    assert calls == 1

    # Another process deletes the record from SQLite
    script = (
        f"import sqlite3; c = sqlite3.connect({str(db)!r}); "
        "c.execute('DELETE FROM effects'); c.commit(); c.close()"
    )
    subprocess.run([sys.executable, "-c", script], check=True)

    # Same Once instance must immediately observe the external delete via -shm header
    assert compute(7) == {"calls": 2, "x": 7}
    assert compute(7) == {"calls": 2, "x": 7}
    assert calls == 2
    once.close()


def test_external_update_invalidates_wal_shm_cache(tmp_path: Path) -> None:
    db = tmp_path / "ext_upd.db"
    once = Once(db)

    @once.tool
    def greet(name: str) -> str:
        return f"hi {name}"

    assert greet("ada") == "hi ada"
    assert greet("ada") == "hi ada"

    conn = sqlite3.connect(db)
    conn.execute("UPDATE effects SET result = '\"patched\"'")
    conn.commit()
    conn.close()

    assert greet("ada") == "patched"
    once.close()


def test_mutable_result_isolation_on_cached_replays(tmp_path: Path) -> None:
    once = Once(tmp_path / "mut.db")

    @once.tool
    def payload(k: str) -> dict[str, Any]:
        return {"k": k, "items": [1, 2, {"nested": "ok"}]}

    r1 = payload("a")
    r1["k"] = "mutated"
    r1["items"].append(999)
    r1["items"][2]["nested"] = "corrupted"

    r2 = payload("a")
    assert r2 == {"k": "a", "items": [1, 2, {"nested": "ok"}]}
    r2["items"].clear()

    r3 = payload("a")
    assert r3 == {"k": "a", "items": [1, 2, {"nested": "ok"}]}
    once.close()


def test_tuple_normalized_to_list_on_native_cold_write(tmp_path: Path) -> None:
    once = Once(tmp_path / "tup.db")

    @once.tool
    def pair(x: int) -> Any:
        return (x, (x + 1, x + 2))

    assert pair(1) == [1, [2, 3]]
    assert pair(1) == [1, [2, 3]]
    once.close()


def test_ttl_expiry_bypasses_wal_cache(tmp_path: Path) -> None:
    once = Once(tmp_path / "ttl.db")
    n = 0

    @once.tool(ttl=0.05)
    def tick(x: int) -> int:
        nonlocal n
        n += 1
        return n

    assert tick(1) == 1
    assert tick(1) == 1
    time.sleep(0.08)
    assert tick(1) == 2
    assert tick(1) == 2
    once.close()


def test_hooks_attached_dynamically_bypass_fast_cache(tmp_path: Path) -> None:
    once = Once(tmp_path / "hooks.db")
    replays: list[str] = []

    @once.tool
    def ping(x: int) -> int:
        return x

    assert ping(1) == 1
    assert ping(1) == 1
    once.hooks = Hooks(on_replay=lambda e: replays.append(e.key))
    assert ping(1) == 1
    assert len(replays) == 1
    once.close()


def test_fast_tool_works_on_class_method(tmp_path: Path) -> None:
    once = Once(tmp_path / "method.db")
    calls = 0

    class Client:
        def __init__(self, prefix: str) -> None:
            self.prefix = prefix

        @once.tool(exclude=["self"])
        def send(self, msg: str) -> str:
            nonlocal calls
            calls += 1
            return f"{self.prefix}:{msg}"

    c = Client("srv")
    assert c.send("hi") == "srv:hi"
    assert c.send("hi") == "srv:hi"
    assert calls == 1
    once.close()


def test_fast_tool_native_cold_write_errors_and_recursion(tmp_path: Path) -> None:
    once = Once(tmp_path / "errs.db")

    @once.tool
    def fail_known(x: int) -> int:
        raise ValueError(f"bad {x}")

    with pytest.raises(ValueError, match="bad 1"):
        fail_known(1)
    with pytest.raises(EffectFailed):
        fail_known(1)

    @once.tool
    def fail_unknown(x: int) -> int:
        raise TimeoutError("timed out")

    with pytest.raises(TimeoutError):
        fail_unknown(1)
    with pytest.raises(EffectUnknown):
        fail_unknown(1)

    @once.tool
    def bad_result(x: int) -> object:
        return object()

    with pytest.raises(EffectUnknown, match="not JSON serializable"):
        bad_result(1)

    @once.tool
    def recursive(x: int) -> int:
        return recursive(x)

    with pytest.raises(OnceError, match="inside its own call"):
        recursive(1)
    rec = once.records(Status.FAILED)[-1]
    assert rec.status is Status.FAILED
    once.close()


def test_fast_tool_intent_and_key_fn_replays(tmp_path: Path) -> None:
    once = Once(tmp_path / "ik.db")
    calls = 0

    @once.tool(
        intent=intent(
            "pay",
            id={"order_id": str},
            match={
                "amount": within(abs=2, pct=1),
                "note": equal_after(str.strip),
                "memo": ignore,
            },
        )
    )
    def pay(
        order_id: str, amount: int, currency: str = "usd", note: str = "", memo: str = ""
    ) -> str:
        nonlocal calls
        calls += 1
        return f"paid_{calls}"

    assert pay("o1", 500, "usd", " ok ", "m1") == "paid_1"
    assert pay("o1", 502, "usd", "ok", "m2") == "paid_1"
    assert calls == 1
    with pytest.raises(KeyConflict, match="amount"):
        pay("o1", 600, "usd", "ok", "m3")
    with pytest.raises(KeyConflict, match="currency"):
        pay("o1", 500, "eur", "ok", "m3")
    with pytest.raises(KeyConflict, match="note"):
        pay("o1", 500, "usd", "different", "m3")

    kcalls = 0

    def pick_key(a: dict[str, Any]) -> Any:
        a["tags"].append("mutated")
        return a["id"]

    @once.tool(key=pick_key)
    def tagged(id: str, tags: list[str]) -> list[str]:
        nonlocal kcalls
        kcalls += 1
        return list(tags)

    orig = ["x"]
    assert tagged("k1", orig) == ["x"]
    assert orig == ["x"]
    assert tagged("k1", ["y"]) == ["x"]
    assert kcalls == 1
    once.close()


def test_concurrent_threads_and_async_on_native_fast_path(tmp_path: Path) -> None:
    once = Once(tmp_path / "conc.db")
    calls = 0
    lock = threading.Lock()
    barrier = threading.Barrier(8)

    @once.tool
    def slow_sync(x: int) -> str:
        nonlocal calls
        with lock:
            calls += 1
        time.sleep(0.05)
        return f"sync_{x}"

    out: list[str] = []

    def worker() -> None:
        barrier.wait()
        out.append(slow_sync(1))

    threads = [threading.Thread(target=worker) for _ in range(8)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    assert calls == 1
    assert out == ["sync_1"] * 8

    # Async fast replay & cold write
    acalls = 0

    @once.tool
    async def fast_async(x: int) -> dict[str, int]:
        nonlocal acalls
        acalls += 1
        return {"v": x}

    async def run() -> None:
        assert await fast_async(5) == {"v": 5}
        assert await fast_async(5) == {"v": 5}
        res = await asyncio.gather(*(fast_async(5) for _ in range(20)))
        assert res == [{"v": 5}] * 20

    asyncio.run(run())
    assert acalls == 1
    once.close()
