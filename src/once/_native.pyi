from __future__ import annotations

from collections.abc import Callable, Mapping
from typing import Any

from .store import Record

def canonical_json(value: Any) -> str: ...
def fast_dumps(value: Any) -> str: ...
def fast_loads(payload: str | None) -> Any: ...
def args_hash(args: Mapping[str, Any]) -> str: ...
def make_key(tool_name: str, args: Mapping[str, Any], scope: str | None = None) -> str: ...
def key_and_hash_from_json(
    tool_json: str,
    args_json: str,
    scope: str | None,
    explicit_key: str | None,
) -> tuple[str, str]: ...
def key_and_hash_for_call(
    tool_json: str,
    call_args: Any,
    scope: str | None,
    explicit_key: str | None,
) -> tuple[str, str]: ...
def now_iso() -> str: ...
def expiry_iso(ttl: float) -> str: ...
def age_seconds(ts: str) -> float | None: ...
def miss_sentinel() -> object: ...

class NativeInFlight:
    def __init__(self) -> None: ...
    def wait(self, key: str) -> bool: ...

class NativeSQLiteStore:
    path: str
    busy_timeout: float

    def __init__(self, path: str = "once.db", busy_timeout: float = 5.0) -> None: ...
    def close(self) -> None: ...
    def claim(
        self,
        key: str,
        args_hash: str | None = None,
        args: str | None = None,
        now: str | None = None,
    ) -> str | None: ...
    def try_claim_nowait(
        self,
        key: str,
        args_hash: str | None = None,
        args: str | None = None,
    ) -> tuple[int, str | None]: ...
    def try_finish_nowait(
        self,
        key: str,
        token: str,
        status: str,
        result: str | None = None,
        error: str | None = None,
        expires_at: str | None = None,
    ) -> int: ...
    def get(self, key: str) -> Record | None: ...
    def try_replay_done(self, key: str, expected_hash: str) -> tuple[int, Any]: ...
    def finish(
        self,
        key: str,
        token: str,
        status: str,
        result: str | None = None,
        error: str | None = None,
        expires_at: str | None = None,
        now: str | None = None,
    ) -> bool: ...
    def take(
        self,
        key: str,
        prev_status: str,
        prev_updated_at: str,
        status: str,
        result: str | None = None,
        error: str | None = None,
        expires_at: str | None = None,
        now: str | None = None,
    ) -> str | None: ...
    def renew(
        self,
        key: str,
        prev_status: str,
        prev_updated_at: str,
        args_hash: str | None = None,
        args: str | None = None,
        now: str | None = None,
    ) -> str | None: ...
    def records(
        self, statuses: list[str] | None = None, limit: int | None = None
    ) -> list[Record]: ...
    def keys_with_prefix(self, prefix: str, limit: int = 2) -> list[str]: ...
    def purge(self, older_than: float, statuses: list[str]) -> int: ...
    def purge_expired(self, now: str | None = None) -> int: ...
    def delete(self, key: str) -> bool: ...

def make_fast_tool(
    once: Any,
    py_store: Any,
    native_store: NativeSQLiteStore,
    native_inflight: NativeInFlight,
    func: Callable[..., Any],
    fallback: Callable[..., Any],
    tool_json: str,
    param_specs: tuple[tuple[str, bool, Any, bool, bool], ...],
    n_pos: int,
    key_param_idx: int | None,
    tool_ttl: float | None,
    can_native_cold_write: bool,
    replay_only: bool,
    key_fn: Callable[..., Any] | None = None,
    intent_spec: tuple[Any, ...] | None = None,
    precomputed_fallback: Callable[..., Any] | None = None,
) -> Any: ...
