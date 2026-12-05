"""Tests for the Rust native extension (`once._native`) parity and edge cases."""

from __future__ import annotations

import enum
import json
from typing import Any

import pytest

from once import args_hash, canonical_json, make_key
from once._native import fast_dumps, fast_loads


class _IntEnum(enum.IntEnum):
    A = 42


class _StrEnum(str, enum.Enum):
    X = "hello"


@pytest.mark.parametrize(
    "value",
    [
        None,
        True,
        False,
        0,
        -1,
        2**62,
        -(2**62),
        10**80,
        -(10**80),
        0.0,
        -0.0,
        3.141592653589793,
        1e25,
        1e-25,
        "",
        "plain ascii",
        'quotes " and \\ slash',
        "\x00\x08\x0c\n\r\t\x1f\x7f",
        "caf\u00e9",
        "\U0001f600\U00010000",
        "\ud800",
        "\udfff",
        [],
        (),
        [1, "a", None, True, False, {"b": 2, "a": 1}],
        {"z": 1, "a": [2, 3], "\u00e9": 4, "\U0001f600": 5},
        _IntEnum.A,
        _StrEnum.X,
        {1: "one", 2: "two"},
    ],
)
def test_canonical_json_matches_stdlib_exactly(value: Any) -> None:
    expected = json.dumps(
        value, sort_keys=True, separators=(",", ":"), ensure_ascii=True, allow_nan=False
    )
    assert canonical_json(value) == expected


def test_canonical_json_errors() -> None:
    with pytest.raises(ValueError, match="Out of range"):
        canonical_json(float("nan"))
    with pytest.raises(ValueError, match="Out of range"):
        canonical_json(float("inf"))
    with pytest.raises(ValueError, match="Out of range"):
        canonical_json(float("-inf"))
    with pytest.raises(TypeError, match="not JSON serializable"):
        canonical_json(object())
    with pytest.raises(TypeError):
        canonical_json({(1, 2): "bad"})

    cyclic_list: list[Any] = []
    cyclic_list.append(cyclic_list)
    with pytest.raises(ValueError, match="Circular"):
        canonical_json(cyclic_list)

    cyclic_dict: dict[str, Any] = {}
    cyclic_dict["self"] = cyclic_dict
    with pytest.raises(ValueError, match="Circular"):
        canonical_json(cyclic_dict)


@pytest.mark.parametrize(
    "value",
    [
        None,
        True,
        False,
        0,
        -42,
        10**50,
        3.5,
        "",
        "hello",
        'a"b\\c\nd\te\u00e9\U0001f600',
        "\ud800",
        [],
        [1, 2, {"k": [True, False, None]}],
        {"nested": {"a": 1, "b": "two", "c": 3.25}},
    ],
)
def test_fast_dumps_and_loads_roundtrip(value: Any) -> None:
    dumped = fast_dumps(value)
    assert fast_loads(dumped) == value
    assert json.loads(dumped) == value


def test_fast_dumps_rejects_nan_as_type_error() -> None:
    with pytest.raises(TypeError):
        fast_dumps(float("nan"))
    with pytest.raises(TypeError):
        fast_dumps(object())


def test_fast_loads_none_and_invalid() -> None:
    assert fast_loads(None) is None
    with pytest.raises(json.JSONDecodeError):
        fast_loads("{invalid")


def test_make_key_and_args_hash_accept_non_dict_mappings() -> None:
    from collections import OrderedDict

    od = OrderedDict([("b", 2), ("a", 1)])
    assert make_key("t", od, "s") == make_key("t", {"a": 1, "b": 2}, "s")
    assert args_hash(od) == args_hash({"a": 1, "b": 2})


def test_record_age_uses_consistent_clock() -> None:
    from once import Record, Status
    from once._native import now_iso

    now = now_iso()
    rec = Record("k", Status.PENDING, None, None, None, now, now)
    assert rec.age() >= 0.0
    # Non-UTC offset falls back cleanly to datetime.fromisoformat
    old = Record(
        "k",
        Status.PENDING,
        None,
        None,
        None,
        "2000-01-01T00:00:00+02:00",
        "2000-01-01T00:00:00+02:00",
    )
    assert old.age() > 0.0
