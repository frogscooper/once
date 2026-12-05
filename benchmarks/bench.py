"""Reproducible microbenchmark suite for agent-once.

Run with:
    python benchmarks/bench.py
"""

from __future__ import annotations

import asyncio
import tempfile
import threading
import time
from collections.abc import Callable
from pathlib import Path
from typing import Any

from once import Once, canonical_json, ignore, intent, make_key, within


def bench(name: str, fn: Callable[[], Any], iters: int) -> None:
    for _ in range(min(5, max(1, iters // 20))):
        fn()
    t0 = time.perf_counter()
    for _ in range(iters):
        fn()
    elapsed = time.perf_counter() - t0
    us_per_op = (elapsed / iters) * 1e6
    ops_per_sec = iters / elapsed
    print(f"{name:<48} {us_per_op:>10.2f} us/op  ({ops_per_sec:>11.1f} ops/s)  [n={iters}]")


def main() -> None:
    small_args = {"amount": 1000, "customer": "cus_123456", "currency": "usd"}
    medium_args = {
        "order_id": "ord_987654321",
        "customer": {"id": "cus_123", "email": "alice@example.com", "tier": "pro"},
        "items": [
            {"sku": f"SKU-{i}", "qty": i + 1, "price": 1999 + i * 100, "tags": ["a", "b"]}
            for i in range(10)
        ],
        "metadata": {"source": "agent", "attempt": 1, "notes": "caf\u00e9 \u2603"},
    }

    print("=== 1. Key / Canonical JSON ===")
    bench("canonical_json (small)", lambda: canonical_json(small_args), 50_000)
    bench("canonical_json (medium)", lambda: canonical_json(medium_args), 10_000)
    bench("make_key (small)", lambda: make_key("charge_card", small_args, "run_1"), 50_000)
    bench("make_key (medium)", lambda: make_key("charge_card", medium_args, "run_1"), 10_000)

    print("\n=== 2. Sync @once.tool (file-backed SQLite) ===")
    with tempfile.TemporaryDirectory() as td:
        once = Once(Path(td) / "once.db")

        @once.tool
        def charge(amount: int, customer: str, currency: str = "usd") -> dict[str, Any]:
            return {"id": "ch_123", "amount": amount, "currency": currency}

        charge(1000, "cus_replay")
        bench("sync @once.tool replay (file SQLite)", lambda: charge(1000, "cus_replay"), 20_000)

        cold_idx = 0

        def cold_file() -> Any:
            nonlocal cold_idx
            cold_idx += 1
            return charge(cold_idx, "cus_cold")

        bench("sync @once.tool cold write (file SQLite)", cold_file, 200)

        @once.tool(key=lambda a: a["order_id"])
        def refund_key(order_id: str, amount: int, memo: str = "") -> dict[str, Any]:
            return {"refund": order_id, "amount": amount}

        refund_key("ord_1", 500, memo="init")
        bench(
            "sync @once.tool(key=...) replay (file)",
            lambda: refund_key("ord_1", 499, memo="retry"),
            20_000,
        )

        refund_intent = intent(
            "refund",
            id={"order_id": str},
            match={"amount": within(pct=1), "memo": ignore},
        )

        @once.tool(intent=refund_intent)
        def refund_int(
            order_id: str, amount: int, currency: str = "usd", memo: str = ""
        ) -> dict[str, Any]:
            return {"refund": order_id, "amount": amount}

        refund_int("ord_1", 500, memo="init")
        bench(
            "sync @once.tool(intent=...) replay (file)",
            lambda: refund_int("ord_1", 499, memo="retry"),
            20_000,
        )
        once.close()

    print("\n=== 3. Sync @once.tool (:memory: SQLite) ===")
    once_mem = Once(":memory:")

    @once_mem.tool
    def charge_mem(amount: int, customer: str, currency: str = "usd") -> dict[str, Any]:
        return {"id": "ch_123", "amount": amount, "currency": currency}

    charge_mem(1000, "cus_replay")
    bench("sync @once.tool replay (:memory:)", lambda: charge_mem(1000, "cus_replay"), 20_000)

    mem_idx = 0

    def cold_mem() -> Any:
        nonlocal mem_idx
        mem_idx += 1
        return charge_mem(mem_idx, "cus_cold")

    bench("sync @once.tool cold write (:memory:)", cold_mem, 2_000)
    once_mem.close()

    print("\n=== 4. Async @once.tool (file-backed SQLite) ===")
    with tempfile.TemporaryDirectory() as td:
        once_a = Once(Path(td) / "once_async.db")

        @once_a.tool
        async def acharge(amount: int, customer: str, currency: str = "usd") -> dict[str, Any]:
            return {"id": "ch_123", "amount": amount, "currency": currency}

        async def run_async() -> None:
            await acharge(1000, "cus_replay")
            for _ in range(10):
                await acharge(1000, "cus_replay")

            n_rep = 10_000
            t0 = time.perf_counter()
            for _ in range(n_rep):
                await acharge(1000, "cus_replay")
            el = time.perf_counter() - t0
            print(
                f"{'async @once.tool replay (file SQLite)':<48} "
                f"{(el / n_rep) * 1e6:>10.2f} us/op  ({n_rep / el:>11.1f} ops/s)  [n={n_rep}]"
            )

            n_cold = 200
            t0 = time.perf_counter()
            for k in range(n_cold):
                await acharge(k, "cus_cold")
            el = time.perf_counter() - t0
            print(
                f"{'async @once.tool cold write (file SQLite)':<48} "
                f"{(el / n_cold) * 1e6:>10.2f} us/op  ({n_cold / el:>11.1f} ops/s)  [n={n_cold}]"
            )

            t0 = time.perf_counter()
            await asyncio.gather(*(acharge(1000, "cus_replay") for _ in range(500)))
            el = time.perf_counter() - t0
            print(
                f"{'async gather 500 same-key replays (file)':<48} "
                f"{(el / 500) * 1e6:>10.2f} us/op  ({500 / el:>11.1f} ops/s)  [n=500]"
            )

        asyncio.run(run_async())
        once_a.close()

    print("\n=== 5. Multi-threaded replay (8 threads, file SQLite) ===")
    with tempfile.TemporaryDirectory() as td:
        once_t = Once(Path(td) / "once_mt.db")

        @once_t.tool
        def mt_charge(amount: int, customer: str) -> dict[str, Any]:
            return {"id": "ch_123", "amount": amount}

        for idx in range(64):
            mt_charge(idx, "cus")

        def worker(tid: int) -> None:
            for step in range(2_000):
                mt_charge((tid * 8 + step) % 64, "cus")

        t0 = time.perf_counter()
        threads = [threading.Thread(target=worker, args=(t,)) for t in range(8)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()
        el = time.perf_counter() - t0
        total_ops = 8 * 2_000
        print(
            f"{'8-thread replay 16000 ops (file SQLite)':<48} "
            f"{(el / total_ops) * 1e6:>10.2f} us/op  "
            f"({total_ops / el:>11.1f} ops/s)  [n={total_ops}]"
        )
        once_t.close()


if __name__ == "__main__":
    main()
