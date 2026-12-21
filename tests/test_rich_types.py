"""Tests for rich Python type serialization (Pydantic, dataclass, UUID, Decimal, etc.)."""

from __future__ import annotations

import dataclasses
import datetime
import decimal
import enum
import json
import uuid
from pathlib import Path, PurePosixPath
from typing import Any, ClassVar

import pytest

from once import Once, canonical_json, make_key
from once._native import fast_dumps


class _PlainEnum(enum.Enum):
    PENDING = "pending"
    COUNT = 7


class _NestedEnum(enum.Enum):
    PAIR = (1, "two")


@dataclasses.dataclass
class _Address:
    city: str
    zip_code: str


@dataclasses.dataclass
class _Order:
    order_id: uuid.UUID
    amount: decimal.Decimal
    created_at: datetime.datetime
    status: _PlainEnum
    tags: set[str]
    address: _Address


class _FakePydanticModel:
    """Duck-typed Pydantic v2 BaseModel (works whether pydantic is installed or not)."""

    model_fields: ClassVar[dict[str, Any]] = {"id": None, "amount": None, "when": None}

    def __init__(self, id: uuid.UUID, amount: decimal.Decimal, when: datetime.date) -> None:
        self.id = id
        self.amount = amount
        self.when = when

    def model_dump(self, *, mode: str = "python") -> dict[str, Any]:
        if mode == "json":
            return {
                "id": str(self.id),
                "amount": str(self.amount),
                "when": self.when.isoformat(),
            }
        return {"id": self.id, "amount": self.amount, "when": self.when}


def test_uuid_datetime_decimal_path_enum_canonical_json() -> None:
    uid = uuid.UUID("12345678-1234-5678-1234-567812345678")
    dt = datetime.datetime(2026, 12, 20, 15, 30, 45, tzinfo=datetime.timezone.utc)
    d = datetime.date(2026, 12, 20)
    t = datetime.time(15, 30, 45)
    dec = decimal.Decimal("19.95")
    p = PurePosixPath("/tmp/once/demo.db")

    assert canonical_json(uid) == '"12345678-1234-5678-1234-567812345678"'
    assert canonical_json(dt) == '"2026-12-20T15:30:45+00:00"'
    assert canonical_json(d) == '"2026-12-20"'
    assert canonical_json(t) == '"15:30:45"'
    assert canonical_json(dec) == '"19.95"'
    assert canonical_json(p) == '"/tmp/once/demo.db"'
    assert canonical_json(_PlainEnum.PENDING) == '"pending"'
    assert canonical_json(_PlainEnum.COUNT) == "7"
    assert canonical_json(_NestedEnum.PAIR) == '[1,"two"]'


def test_decimal_non_finite_rejected() -> None:
    for bad in (decimal.Decimal("NaN"), decimal.Decimal("Infinity"), decimal.Decimal("-Infinity")):
        with pytest.raises(ValueError, match="Out of range Decimal"):
            canonical_json(bad)
        with pytest.raises(TypeError, match="Out of range Decimal"):
            fast_dumps(bad)


def test_set_and_frozenset_deterministic() -> None:
    assert canonical_json(set()) == "[]"
    assert canonical_json(frozenset()) == "[]"
    assert canonical_json({"b", "a", "c"}) == '["a","b","c"]'
    assert canonical_json(frozenset([3, 1, 2])) == "[1,2,3]"
    assert make_key("t", {"tags": {"x", "y"}}) == make_key("t", {"tags": frozenset(["y", "x"])})


def test_dataclass_and_pydantic_canonical_json() -> None:
    uid = uuid.UUID("12345678-1234-5678-1234-567812345678")
    dt = datetime.datetime(2026, 12, 20, 12, 0, tzinfo=datetime.timezone.utc)
    order = _Order(
        order_id=uid,
        amount=decimal.Decimal("42.50"),
        created_at=dt,
        status=_PlainEnum.PENDING,
        tags={"vip", "rush"},
        address=_Address(city="NYC", zip_code="10001"),
    )
    dumped = json.loads(canonical_json(order))
    assert dumped == {
        "address": {"city": "NYC", "zip_code": "10001"},
        "amount": "42.50",
        "created_at": "2026-12-20T12:00:00+00:00",
        "order_id": "12345678-1234-5678-1234-567812345678",
        "status": "pending",
        "tags": ["rush", "vip"],
    }

    model = _FakePydanticModel(uid, decimal.Decimal("9.99"), datetime.date(2026, 12, 20))
    assert json.loads(canonical_json(model)) == {
        "amount": "9.99",
        "id": "12345678-1234-5678-1234-567812345678",
        "when": "2026-12-20",
    }

    # Classes themselves (not instances) are still rejected.
    with pytest.raises(TypeError, match="not JSON serializable"):
        canonical_json(_Order)
    with pytest.raises(TypeError, match="not JSON serializable"):
        canonical_json(_FakePydanticModel)


def test_dataclass_cycle_detection() -> None:
    @dataclasses.dataclass
    class Node:
        child: Node | None = None

    n = Node()
    n.child = n
    with pytest.raises(ValueError, match="Circular"):
        canonical_json(n)


def test_once_tool_with_rich_args_and_return_value(tmp_path: Path) -> None:
    once = Once(tmp_path / "once.db")
    calls = 0

    @dataclasses.dataclass
    class Receipt:
        charge_id: str
        amount: decimal.Decimal
        at: datetime.date

    @once.tool
    def charge(
        order_id: uuid.UUID,
        amount: decimal.Decimal,
        when: datetime.date,
        status: _PlainEnum = _PlainEnum.PENDING,
    ) -> Receipt:
        nonlocal calls
        calls += 1
        return Receipt(charge_id=f"ch_{calls}", amount=amount, at=when)

    uid = uuid.UUID("12345678-1234-5678-1234-567812345678")
    first: Any = charge(uid, decimal.Decimal("12.34"), datetime.date(2026, 12, 20))
    second: Any = charge(uid, decimal.Decimal("12.34"), datetime.date(2026, 12, 20))
    assert calls == 1
    assert first == {"charge_id": "ch_1", "amount": "12.34", "at": "2026-12-20"}
    assert second == first
    once.close()
