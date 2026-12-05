"""Deterministic keys for tool calls."""

from __future__ import annotations

from ._native import (
    args_hash,
    canonical_json,
    key_and_hash_for_call,
    key_and_hash_from_json,
    make_key,
)

__all__ = [
    "args_hash",
    "canonical_json",
    "key_and_hash_for_call",
    "key_and_hash_from_json",
    "make_key",
]
