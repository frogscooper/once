"""Deterministic keys for tool calls."""

from __future__ import annotations

import hashlib
import json
from collections.abc import Mapping
from typing import Any

_CANONICAL_ENCODE = json.JSONEncoder(
    sort_keys=True, separators=(",", ":"), ensure_ascii=True, allow_nan=False
).encode
_sha256 = hashlib.sha256


def canonical_json(value: Any) -> str:
    """Serialize ``value`` to JSON with sorted keys, no extra whitespace, ASCII only."""
    return _CANONICAL_ENCODE(value)


def args_hash(args: Mapping[str, Any]) -> str:
    """Hash of the call arguments, used to detect key reuse with different args."""
    obj = args if type(args) is dict else dict(args)
    return _sha256(_CANONICAL_ENCODE(obj).encode()).hexdigest()


def make_key(tool_name: str, args: Mapping[str, Any], scope: str | None = None) -> str:
    """Build an idempotency key from a tool name, its arguments, and an optional scope.

    The key is sha256(canonical_json([tool_name, args, scope])), as hex. Encoding
    the three parts as one JSON array keeps them apart, so no choice of tool
    name, arguments, or scope can collide with another. The scope is usually a
    run, order, or step id; None and "" are different scopes.
    """
    obj = args if type(args) is dict else dict(args)
    payload = _CANONICAL_ENCODE([tool_name, obj, scope])
    return _sha256(payload.encode()).hexdigest()


def key_and_hash_from_json(
    tool_json: str, args_json: str, scope: str | None, explicit_key: str | None
) -> tuple[str, str]:
    """Compute (key, args_hash) from pre-serialized canonical JSON fragments.

    Matches ``make_key(tool_name, args, scope)`` and
    ``args_hash({"tool": tool_name, "args": args})`` byte-for-byte while only
    serializing ``args`` once.
    """
    h = _sha256(f'{{"args":{args_json},"tool":{tool_json}}}'.encode()).hexdigest()
    if explicit_key is not None:
        return explicit_key, h
    scope_json = "null" if scope is None else _CANONICAL_ENCODE(scope)
    key = _sha256(f"[{tool_json},{args_json},{scope_json}]".encode()).hexdigest()
    return key, h
