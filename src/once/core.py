"""The Once runner: claim a key, run the side effect, store the outcome."""

from __future__ import annotations

import asyncio
import contextvars
import enum
import functools
import hashlib
import inspect
import math
import threading
import time
import weakref
from collections.abc import Callable, Collection, Iterable, Iterator
from contextlib import contextmanager, suppress
from contextvars import ContextVar
from dataclasses import dataclass, field
from datetime import timedelta
from pathlib import Path
from typing import Any, ParamSpec, TypeVar, cast, overload

from ._native import NativeInFlight, make_fast_tool, miss_sentinel
from ._native import fast_dumps as _native_dumps
from ._native import fast_loads as _native_loads
from ._otel import active_tracer, aspan, span
from .exceptions import EffectFailed, EffectPending, EffectUnknown, KeyConflict, OnceError
from .hooks import Event, Hook, Hooks, Kind, Outcome, acall_hook, call_sync_hook, logger
from .intent import Intent, _keep, exact, ignore, within
from .key import canonical_json, key_and_hash_for_call
from .store import Record, SQLiteStore, Status, Store, _now, expiry, open_store

P = ParamSpec("P")
R = TypeVar("R")

KEY_PARAM = "idempotency_key"

Verifier = Callable[..., Any]
# Gets the bound arguments, returns the identity of the call.
KeyFn = Callable[[dict[str, Any]], Any]
"""verify(key, args) returns the effect's result if it happened, or NOT_HAPPENED.

For async tools it may also be an async function. If it has a parameter named
``stored``, it also gets the first call's compared arguments for a tool with
an intent, or None.
"""

TTL = float | timedelta
"""Seconds (int or float) or a timedelta. math.inf means never expire."""

_current_scope: ContextVar[str | None] = ContextVar("once_scope", default=None)


def current_scope() -> str | None:
    """The scope set by the innermost ``once.scope(...)`` block, or None."""
    return _current_scope.get()


# The keys this context is running right now, as (Once id, key, [finished]).
# A call for one of them from inside its own fn would wait on itself.
_active: ContextVar[tuple[tuple[int, str, list[bool]], ...]] = ContextVar("once_active", default=())


_sha256 = hashlib.sha256
_LOADS = _native_loads
_NO_EXCLUDE: frozenset[str] = frozenset()
_MISS = miss_sentinel()


class _SigPlan:
    """Pre-analyzed function signature for fast repeated argument binding."""

    __slots__ = (
        "all_names",
        "defaults",
        "has_key_param",
        "n_pos",
        "pos_names",
        "required_count",
        "sig",
        "simple",
        "valid_kw",
    )

    def __init__(self, func: Callable[..., Any]) -> None:
        sig = inspect.signature(func)
        self.sig = sig
        params = list(sig.parameters.values())
        self.has_key_param = KEY_PARAM in sig.parameters
        simple = True
        pos_names: list[str] = []
        all_names: list[str] = []
        defaults: dict[str, Any] = {}
        empty = inspect.Parameter.empty
        for p in params:
            kind = p.kind
            if kind is inspect.Parameter.POSITIONAL_OR_KEYWORD:
                pos_names.append(p.name)
                all_names.append(p.name)
            elif kind is inspect.Parameter.KEYWORD_ONLY:
                all_names.append(p.name)
            else:
                simple = False
            if p.default is not empty:
                defaults[p.name] = p.default
        self.simple = simple
        self.pos_names = tuple(pos_names)
        self.n_pos = len(pos_names)
        self.all_names = tuple(all_names)
        self.valid_kw = frozenset(all_names)
        self.defaults = defaults
        self.required_count = len(all_names) - len(defaults)

    def bind(
        self,
        args: tuple[Any, ...],
        kwargs: dict[str, Any],
        exclude: frozenset[str],
    ) -> tuple[dict[str, Any], Any, inspect.BoundArguments | None]:
        """Bind args/kwargs, returning (call_args, explicit_key, bound_if_needed).

        When ``simple`` is True and ``has_key_param`` is False, avoids constructing
        ``inspect.BoundArguments`` completely (returns ``None`` for the third item).
        Falls back to ``self.sig.bind`` on any signature mismatch for exact errors.
        """
        if self.simple:
            n_args = len(args)
            if n_args <= self.n_pos:
                pos_names = self.pos_names
                if not kwargs:
                    if n_args == len(self.all_names):
                        # Fast path: every parameter supplied positionally, no defaults needed.
                        bound_map: dict[str, Any] = dict(zip(pos_names, args, strict=False))
                    else:
                        bound_map = dict(zip(pos_names, args, strict=False))
                        defaults = self.defaults
                        ok = True
                        for name in self.all_names[n_args:]:
                            if name in defaults:
                                bound_map[name] = defaults[name]
                            else:
                                ok = False
                                break
                        if not ok:
                            return self._bind_slow(args, kwargs, exclude)
                else:
                    bound_map = dict(zip(pos_names, args, strict=False))
                    valid_kw = self.valid_kw
                    ok = True
                    for k, v in kwargs.items():
                        if k in valid_kw and k not in bound_map:
                            bound_map[k] = v
                        else:
                            ok = False
                            break
                    if not ok:
                        return self._bind_slow(args, kwargs, exclude)
                    if len(bound_map) < len(self.all_names):
                        defaults = self.defaults
                        for name in self.all_names:
                            if name not in bound_map:
                                if name in defaults:
                                    bound_map[name] = defaults[name]
                                else:
                                    return self._bind_slow(args, kwargs, exclude)

                explicit = bound_map.pop(KEY_PARAM, None) if self.has_key_param else None
                if exclude:
                    call_args = {k: v for k, v in bound_map.items() if k not in exclude}
                else:
                    call_args = bound_map
                if self.has_key_param:
                    bound = inspect.BoundArguments(self.sig, bound_map)
                    return call_args, explicit, bound
                return call_args, explicit, None
        return self._bind_slow(args, kwargs, exclude)

    def _bind_slow(
        self,
        args: tuple[Any, ...],
        kwargs: dict[str, Any],
        exclude: frozenset[str],
    ) -> tuple[dict[str, Any], Any, inspect.BoundArguments]:
        bound = self.sig.bind(*args, **kwargs)
        bound.apply_defaults()
        explicit = bound.arguments.pop(KEY_PARAM, None)
        if exclude:
            call_args = {k: v for k, v in bound.arguments.items() if k not in exclude}
        else:
            call_args = dict(bound.arguments)
        return call_args, explicit, bound


_SIG_CACHE: weakref.WeakKeyDictionary[Any, _SigPlan] = weakref.WeakKeyDictionary()
_SIG_LOCK = threading.Lock()


def _get_sig_plan(func: Callable[..., Any]) -> _SigPlan:
    try:
        plan = _SIG_CACHE.get(func)
    except TypeError:
        return _SigPlan(func)
    if plan is None:
        plan = _SigPlan(func)
        with _SIG_LOCK:
            _SIG_CACHE[func] = plan
    return plan


_VERIFY_STORED_CACHE: weakref.WeakKeyDictionary[Any, bool] = weakref.WeakKeyDictionary()


class _NotHappened(enum.Enum):
    NOT_HAPPENED = "not_happened"


NOT_HAPPENED = _NotHappened.NOT_HAPPENED
"""Return this from a verify callback when the side effect did not happen."""

# Rounds of "claim, read, verify" before giving up when other callers keep
# changing the record under us.
_MAX_ROUNDS = 5

_NOT_STARTED = "interrupted before the call started"


class _TimedOut(Exception):
    pass


@dataclass(frozen=True, slots=True)
class _InFlight:
    """A call this process is running right now."""

    done: threading.Event
    thread: int
    is_async: bool
    waiters: list[tuple[asyncio.AbstractEventLoop, asyncio.Future[None]]] = field(
        default_factory=list
    )


@dataclass(frozen=True, slots=True)
class _Call:
    key: str
    tool_name: str
    args_hash: str
    args: dict[str, Any]
    invoke: Callable[[], Any]
    intent: Intent | None = None
    # For an intent: the compared args as stored (JSON), and read back.
    stored: str | None = None
    compared: dict[str, Any] | None = None


@dataclass(slots=True)
class _Trace:
    """What one execute did, for hooks and spans."""

    key: str
    tool_name: str
    started_at: float = field(default_factory=time.time)
    t0: float = field(default_factory=time.monotonic)
    outcome: Outcome | None = None
    status: Status | None = None
    waited: bool = False
    started: bool = False  # the tool function was called

    def event(self, kind: Kind, record: Record | None, error: BaseException | None) -> Event:
        status = self.status if self.status is not None else Status.PENDING
        duration = time.monotonic() - self.t0
        return Event(
            kind,
            self.key,
            self.tool_name,
            status,
            self.outcome or "ran",
            self.started_at,
            duration,
            record,
            error,
        )


def _ttl(ttl: TTL | None) -> float | None:
    if ttl is None:
        return None
    seconds = ttl.total_seconds() if isinstance(ttl, timedelta) else float(ttl)
    if math.isnan(seconds) or seconds <= 0:
        raise ValueError(f"ttl must be positive, got {ttl!r}")
    try:
        expiry(seconds)
    except OverflowError:
        return math.inf  # past year 9999, so it never runs out
    return seconds


def _timeout(timeout: float | None) -> float | None:
    """Check a timeout. A zero or negative one would start the call and give up
    on it at once, marking an effect that is about to happen as unknown."""
    if timeout is None:
        return None
    seconds = float(timeout)
    if math.isnan(seconds) or seconds <= 0:
        raise ValueError(f"timeout must be positive, got {timeout!r}")
    return None if math.isinf(seconds) else seconds


def _expiry(ttl: float | None) -> str | None:
    return None if ttl is None or math.isinf(ttl) else expiry(ttl)


def _describe(exc: BaseException) -> str:
    return f"{type(exc).__name__}: {exc}"


def _call_with_timeout(fn: Callable[[], Any], timeout: float) -> Any:
    """Run fn in a daemon thread and stop waiting after ``timeout`` seconds.

    Python cannot kill the thread, so on timeout the call keeps running in the
    background and its outcome is discarded. fn runs in a copy of the
    caller's context, so once.scope and tracing still apply inside it.
    """
    box: dict[str, Any] = {}
    ctx = contextvars.copy_context()

    def target() -> None:
        try:
            box["result"] = ctx.run(fn)
        except BaseException as exc:
            box["error"] = exc

    thread = threading.Thread(target=target, daemon=True, name="once-timeout")
    thread.start()
    thread.join(timeout)
    if thread.is_alive():
        raise _TimedOut(f"no response after {timeout}s")
    if "error" in box:
        raise box["error"]
    return box["result"]


class Once:
    """Runs side-effecting calls at most once per key.

    path: SQLite file, or a postgresql:// URL to use PostgresStore. Defaults
        to ./once.db.
    store: a store object to use instead of path, such as
        PostgresStore(dsn, table="..."). Pass path or store, not both.
    wait: seconds to wait for a pending record (owned by another process) to
        finish before raising EffectPending. 0 means raise right away.
    unknown_on: exception types that mean "the effect may have happened". They
        mark the record unknown instead of failed. Defaults to TimeoutError.
    stale_after: seconds after which a pending record counts as abandoned and
        is handed to verify, if the call has one. None means never.
    busy_timeout: SQLite busy timeout in seconds.
    ttl: default time to live for done records, in seconds or as a timedelta.
        Once it runs out, the next call with the same key runs again. Tools and
        calls can set their own. None (the default) means records never expire.
    hooks: a Hooks object with callbacks for claims, outcomes and replays.
    """

    def __init__(
        self,
        path: str | Path | None = None,
        *,
        store: Store | None = None,
        wait: float = 0.0,
        poll_interval: float = 0.05,
        unknown_on: tuple[type[BaseException], ...] = (TimeoutError,),
        stale_after: float | None = None,
        busy_timeout: float = 5.0,
        ttl: TTL | None = None,
        hooks: Hooks | None = None,
    ) -> None:
        if store is not None and path is not None:
            raise TypeError("pass path or store, not both")
        if store is None:
            store = open_store("once.db" if path is None else path, busy_timeout)
        self.store: Store = store
        self.wait = wait
        self.poll_interval = poll_interval
        self.unknown_on = unknown_on
        self.stale_after = stale_after
        self.ttl = _ttl(ttl)
        self.hooks = hooks
        self._locks: dict[str, tuple[threading.Lock, int]] = {}
        self._alocks: dict[tuple[int, str], tuple[asyncio.Lock, int]] = {}
        self._locks_guard = threading.Lock()
        self._inflight: dict[str, _InFlight] = {}
        self._inflight_guard = threading.Lock()
        self._native_inflight = NativeInFlight()

    # public API

    @contextmanager
    def scope(self, scope: str | None) -> Iterator[None]:
        """Set the scope (run, order, or step id) for calls made inside the block."""
        token = _current_scope.set(scope)
        try:
            yield
        finally:
            _current_scope.reset(token)

    @overload
    def tool(self, fn: Callable[P, R]) -> Callable[P, R]: ...

    @overload
    def tool(
        self,
        *,
        name: str | None = None,
        timeout: float | None = None,
        verify: Verifier | None = None,
        exclude: Collection[str] = (),
        ttl: TTL | None = None,
        key: KeyFn | None = None,
        intent: Intent | None = None,
    ) -> Callable[[Callable[P, R]], Callable[P, R]]: ...

    def tool(
        self,
        fn: Callable[..., Any] | None = None,
        *,
        name: str | None = None,
        timeout: float | None = None,
        verify: Verifier | None = None,
        exclude: Collection[str] = (),
        ttl: TTL | None = None,
        key: KeyFn | None = None,
        intent: Intent | None = None,
    ) -> Any:
        """Decorate a tool function so each distinct call runs at most once.

        Works on plain and async functions; an async function gets an async
        wrapper. The key is make_key(name, args, scope), where scope comes from
        ``with once.scope(...)``. If the function has an ``idempotency_key``
        parameter, the computed key is passed in. If the caller passes a
        non-empty ``idempotency_key``, that value is used as the key; "" and
        None mean "compute one".

        ``exclude`` names parameters to leave out of the key, such as a
        framework context object. They are still passed to the function. A name
        that is not a parameter raises ValueError.

        ``ttl`` (seconds or a timedelta) makes a done result expire, after which
        the same call runs again. It overrides the Once default.

        ``key`` picks the identity of a call instead of using all its
        arguments. It gets a dict of the bound arguments (defaults filled in,
        ``idempotency_key`` left out) and returns a str or other JSON value,
        such as ``lambda a: a["order_id"]``. The key is then
        make_key(name, {"key": value}, scope), and calls with the same value
        replay the stored result even if other arguments differ. A non-empty
        ``idempotency_key`` from the caller still wins, and the stored hash is
        still only the value. ``key`` gets a copy, so changing it doesn't
        change the call. ``key`` can't be combined with ``exclude``.

        ``intent`` (from ``once.intent(...)``) says what makes two calls the
        same act: ``id`` fields pick the record, and matchers decide whether
        the other fields are close enough to replay. The first call's
        compared arguments are stored, and a replay outside the matchers
        raises KeyConflict naming the fields. The tool takes the intent's
        name, so it can't be combined with ``name`` or ``key``.
        """
        if key is not None and exclude:
            raise ValueError("pass key or exclude, not both: with key, exclude has no effect")
        return self._decorator(name, timeout, verify, exclude, ttl, key, fn, intent)

    def _decorator(
        self,
        name: str | None,
        timeout: float | None,
        verify: Verifier | None,
        exclude: Collection[str],
        ttl: TTL | None,
        key: KeyFn | None,
        fn: Callable[..., Any] | None = None,
        intent: Intent | None = None,
    ) -> Any:
        # Integrations call this directly: they exclude their context parameter
        # from what ``key`` sees.
        if intent is not None:
            if not isinstance(intent, Intent):
                raise TypeError("intent takes once.intent(...)")
            if key is not None:
                raise ValueError("pass key or intent, not both: the intent's id is the key")
            if name is not None:
                raise ValueError("pass name or intent, not both: the tool takes the intent's name")
            name = intent.name
        if key is not None and not callable(key):
            raise TypeError(f"key must be a callable, not {type(key).__name__}")
        if inspect.iscoroutinefunction(key):
            raise TypeError("key must be a plain function, not async")
        skip = frozenset(exclude)
        seconds = _ttl(ttl)
        timeout = _timeout(timeout)

        def decorate(func: Callable[P, R]) -> Callable[P, R]:
            tool_name = name or func.__name__
            plan = _get_sig_plan(func)
            params = plan.sig.parameters
            unknown = skip - set(params)
            if unknown:
                names = ", ".join(repr(n) for n in sorted(unknown))
                raise ValueError(f"exclude names {names} are not parameters of {tool_name}")
            if intent is not None:
                intent.check(params, skip)
            marker = (func, tool_name, verify, skip, seconds, key, intent)
            tool_json = canonical_json(tool_name)
            intent_tag_json = canonical_json(intent.tag) if intent is not None else None
            use_fast = type(self.store) is SQLiteStore and plan.simple

            if inspect.iscoroutinefunction(func):
                # For async key= tools, let _prepare call key_fn once unless no key_fn.
                if use_fast and key is None:
                    param_specs, key_idx, intent_spec = _build_fast_specs(
                        plan, skip, intent, intent_tag_json
                    )
                    fast_replay = make_fast_tool(
                        self,
                        self.store,
                        cast(SQLiteStore, self.store)._native,
                        self._native_inflight,
                        func,
                        func,
                        tool_json,
                        param_specs,
                        plan.n_pos,
                        key_idx,
                        seconds,
                        False,
                        True,
                        None,
                        intent_spec,
                    )

                    @functools.wraps(func)
                    async def awrapper(*args: P.args, **kwargs: P.kwargs) -> Any:
                        hit = fast_replay(*args, **kwargs)
                        if hit is not _MISS:
                            return hit
                        call = self._prepare(
                            func,
                            tool_name,
                            args,
                            kwargs,
                            None,
                            None,
                            skip,
                            key,
                            intent,
                            plan=plan,
                            tool_json=tool_json,
                            intent_tag_json=intent_tag_json,
                        )
                        return await self._arun(call, True, timeout, verify, self._pick(seconds))
                else:

                    @functools.wraps(func)
                    async def awrapper(*args: P.args, **kwargs: P.kwargs) -> Any:
                        call = self._prepare(
                            func,
                            tool_name,
                            args,
                            kwargs,
                            None,
                            None,
                            skip,
                            key,
                            intent,
                            plan=plan,
                            tool_json=tool_json,
                            intent_tag_json=intent_tag_json,
                        )
                        return await self._arun(call, True, timeout, verify, self._pick(seconds))

                awrapper.__once_tool__ = marker  # type: ignore[attr-defined]
                return cast(Callable[P, R], awrapper)

            @functools.wraps(func)
            def wrapper(*args: P.args, **kwargs: P.kwargs) -> R:
                call = self._prepare(
                    func,
                    tool_name,
                    args,
                    kwargs,
                    None,
                    None,
                    skip,
                    key,
                    intent,
                    plan=plan,
                    tool_json=tool_json,
                    intent_tag_json=intent_tag_json,
                )
                result: R = self._run(call, timeout, verify, self._pick(seconds))
                return result

            wrapper.__once_tool__ = marker  # type: ignore[attr-defined]
            if use_fast:
                param_specs, key_idx, intent_spec = _build_fast_specs(
                    plan, skip, intent, intent_tag_json
                )
                can_cold = (
                    timeout is None
                    and verify is None
                    and intent is None
                    and key is None
                    and not plan.has_key_param
                )
                precomputed_fb: Callable[..., Any] | None = None
                if key is not None:

                    def _keyfn_miss(
                        pre_key: str,
                        pre_hash: str,
                        call_a: tuple[Any, ...],
                        call_kw: dict[str, Any],
                    ) -> R:
                        call = self._prepare(
                            func,
                            tool_name,
                            call_a,
                            call_kw,
                            None,
                            None,
                            skip,
                            key,
                            intent,
                            plan=plan,
                            tool_json=tool_json,
                            intent_tag_json=intent_tag_json,
                            precomputed=(pre_key, pre_hash),
                        )
                        result: R = self._run(call, timeout, verify, self._pick(seconds))
                        return result

                    precomputed_fb = _keyfn_miss
                fast_sync = make_fast_tool(
                    self,
                    self.store,
                    cast(SQLiteStore, self.store)._native,
                    self._native_inflight,
                    func,
                    wrapper,
                    tool_json,
                    param_specs,
                    plan.n_pos,
                    key_idx,
                    seconds,
                    can_cold,
                    False,
                    key,
                    intent_spec,
                    precomputed_fb,
                )
                functools.update_wrapper(fast_sync, func)
                fast_sync.__once_tool__ = marker
                return cast(Callable[P, R], fast_sync)
            return wrapper

        if fn is not None:
            return decorate(fn)
        return decorate

    def execute(
        self,
        fn: Callable[..., Any],
        *,
        key: str | None = None,
        tool_name: str | None = None,
        scope: str | None = None,
        timeout: float | None = None,
        verify: Verifier | None = None,
        ttl: TTL | None = None,
        **kwargs: Any,
    ) -> Any:
        """Call ``fn(**kwargs)`` at most once for ``key``.

        Without ``key``, the key is make_key(tool_name, kwargs, scope). ``fn`` may
        be a plain function or one decorated with ``tool``, in which case its
        name, verify and ttl are used unless given here. Use aexecute for async
        functions.
        """
        _check_key(key)
        timeout = _timeout(timeout)
        func, name, verify, skip, seconds, key_fn, intent = self._unwrap(fn, tool_name, verify, ttl)
        if inspect.iscoroutinefunction(func):
            raise TypeError(f"{name!r} is async, use aexecute")
        call = self._prepare(func, name, (), kwargs, key, scope, skip, key_fn, intent)
        return self._run(call, timeout, verify, seconds)

    async def aexecute(
        self,
        fn: Callable[..., Any],
        *,
        key: str | None = None,
        tool_name: str | None = None,
        scope: str | None = None,
        timeout: float | None = None,
        verify: Verifier | None = None,
        ttl: TTL | None = None,
        **kwargs: Any,
    ) -> Any:
        """Async version of execute.

        ``fn`` may be async or plain; a plain function runs in a worker thread.
        ``verify`` may be async or plain.
        """
        _check_key(key)
        timeout = _timeout(timeout)
        func, name, verify, skip, seconds, key_fn, intent = self._unwrap(fn, tool_name, verify, ttl)
        call = self._prepare(func, name, (), kwargs, key, scope, skip, key_fn, intent)
        is_async = inspect.iscoroutinefunction(func)
        return await self._arun(call, is_async, timeout, verify, seconds)

    def close(self) -> None:
        """Close the store's connections. The instance reconnects if used again."""
        self.store.close()

    def __enter__(self) -> Once:
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def get(self, key: str) -> Record | None:
        """Return the stored record for ``key``, if any."""
        return self.store.get(key)

    def records(
        self, status: Status | str | Iterable[Status | str] | None = None, limit: int | None = None
    ) -> list[Record]:
        """Stored records, most recently updated first, optionally filtered by status."""
        return self.store.records(_statuses(status), limit)

    def purge(
        self,
        older_than: float | None = None,
        status: Status | str | Iterable[Status | str] = Status.DONE,
        *,
        expired: bool = False,
    ) -> int:
        """Delete old records. Returns the count.

        ``older_than`` deletes records not updated for that many seconds, only
        done ones by default. Purging pending or unknown records lets those
        calls run again, so pass them explicitly if that is what you want.
        ``expired=True`` deletes done records whose ttl has run out. Pass
        either or both.
        """
        if older_than is None and not expired:
            raise TypeError("pass older_than, expired=True, or both")
        if older_than is not None and not older_than >= 0:
            raise ValueError(f"older_than must be 0 or more, got {older_than!r}")
        count = self.store.purge_expired() if expired else 0
        if older_than is not None:
            statuses = _statuses(status)
            assert statuses is not None
            count += self.store.purge(older_than, statuses)
        return count

    def reset(self, key: str) -> bool:
        """Delete the record for ``key`` so the next call runs again.

        Use this after you have checked by hand that a failed or unknown effect
        did not happen (or that you want it to happen again).
        """
        return self.store.delete(key)

    # shared internals

    def _unwrap(
        self,
        fn: Callable[..., Any],
        tool_name: str | None,
        verify: Verifier | None,
        ttl: TTL | None,
    ) -> tuple[
        Callable[..., Any],
        str,
        Verifier | None,
        frozenset[str],
        float | None,
        KeyFn | None,
        Intent | None,
    ]:
        func: Callable[..., Any] = fn
        key_fn: KeyFn | None = None
        intent: Intent | None = None
        name = tool_name
        seconds = _ttl(ttl)
        marker = getattr(fn, "__once_tool__", None)
        if marker is not None:
            func, default_name, default_verify, skip, default_ttl, key_fn, intent = marker
            name = name or default_name
            verify = verify or default_verify
            seconds = default_ttl if seconds is None else seconds
        else:
            skip = frozenset()
        name = str(name or getattr(func, "__name__", "tool"))
        return func, name, verify, skip, self._pick(seconds), key_fn, intent

    def _pick(self, ttl: float | None) -> float | None:
        return self.ttl if ttl is None else ttl

    def _is_plain_sqlite(self) -> bool:
        """True when self.store is an un-monkeypatched SQLiteStore."""
        store = self.store
        if type(store) is not SQLiteStore:
            return False
        d = store.__dict__
        return "claim" not in d and "get" not in d and "finish" not in d

    def _prepare(
        self,
        func: Callable[..., Any],
        tool_name: str,
        args: tuple[Any, ...],
        kwargs: dict[str, Any],
        key: str | None,
        scope: str | None,
        exclude: frozenset[str] = _NO_EXCLUDE,
        key_fn: KeyFn | None = None,
        intent: Intent | None = None,
        *,
        plan: _SigPlan | None = None,
        tool_json: str | None = None,
        intent_tag_json: str | None = None,
        precomputed: tuple[str, str] | None = None,
    ) -> _Call:
        if plan is None:
            plan = _get_sig_plan(func)
        call_args, explicit, bound = plan.bind(args, kwargs, exclude)
        if explicit == "":  # often a default; same as None, so compute the key
            explicit = None
        if explicit is not None and not isinstance(explicit, str):
            raise TypeError(
                f"{KEY_PARAM} for {tool_name!r} must be a str, not {type(explicit).__name__}"
            )
        if key is None:
            key = explicit
        stored: str | None = None
        compared: dict[str, Any] | None = None
        if precomputed is not None:
            key, h = precomputed
        elif intent is not None:
            # The id fields pick the record; the compared fields are stored
            # with it and checked against the matchers on a replay.
            ident_json = intent.identity_json(call_args)
            fields = intent.compared(call_args)
            try:
                stored = canonical_json(fields)
            except (TypeError, ValueError) as exc:
                bad = next((name for name, v in fields.items() if not _is_json(v)), None)
                what = "arguments" if bad is None else f"argument {bad!r}"
                raise TypeError(
                    f"{what} to {tool_name!r} must be JSON serializable, or ignored by the intent"
                ) from exc
            compared = _LOADS(stored)
            tag_json = (
                intent_tag_json if intent_tag_json is not None else canonical_json(intent.tag)
            )
            h = _sha256(f'{{"id":{ident_json},"intent":{tag_json}}}'.encode()).hexdigest()
            if key is None:
                if scope is None:
                    scope = _current_scope.get()
                scope_json = "null" if scope is None else canonical_json(scope)
                key = _sha256(
                    f'[{tag_json},{{"id":{ident_json}}},{scope_json}]'.encode()
                ).hexdigest()
        elif key_fn is not None:
            # The identity comes from key_fn, so only its value is hashed and
            # the other arguments may differ (or not be JSON) on a replay. A
            # key from the caller still names the record.
            val_json = _identity_json(key_fn, call_args, tool_name)
            tjson = tool_json if tool_json is not None else canonical_json(tool_name)
            h = _sha256(f'{{"key":{val_json},"tool":{tjson}}}'.encode()).hexdigest()
            if key is None:
                if scope is None:
                    scope = _current_scope.get()
                scope_json = "null" if scope is None else canonical_json(scope)
                key = _sha256(f'[{tjson},{{"key":{val_json}}},{scope_json}]'.encode()).hexdigest()
        else:
            if key is None and scope is None:
                scope = _current_scope.get()
            tjson = tool_json if tool_json is not None else canonical_json(tool_name)
            try:
                key, h = key_and_hash_for_call(tjson, call_args, scope, key)
            except (TypeError, ValueError) as exc:
                bad = next((name for name, v in call_args.items() if not _is_json(v)), None)
                what = "arguments" if bad is None else f"argument {bad!r}"
                raise TypeError(f"{what} to {tool_name!r} must be JSON serializable") from exc

        if bound is not None:
            if plan.has_key_param:
                bound.arguments[KEY_PARAM] = key

            def invoke() -> Any:
                return func(*bound.args, **bound.kwargs)
        elif kwargs:

            def invoke() -> Any:
                return func(*args, **kwargs)
        elif args:

            def invoke() -> Any:
                return func(*args)
        else:
            invoke = func

        return _Call(key, tool_name, h, call_args, invoke, intent, stored, compared)

    def _conflict(self, call: _Call, record: Record) -> KeyConflict | None:
        """The KeyConflict to raise if ``record`` is not the same act as ``call``."""
        if record.args_hash != call.args_hash:
            return KeyConflict(call.key, record.args_hash, call.args_hash)
        if call.intent is None or call.compared is None:
            return None
        if record.args is None:
            return KeyConflict(
                call.key,
                record.args_hash,
                call.args_hash,
                "the stored record has no arguments to compare with",
            )
        differences = call.intent.differences(_LOADS(record.args), call.compared)
        if not differences:
            return None
        return KeyConflict(call.key, record.args_hash, call.args_hash, "; ".join(differences))

    def _verifiable(self, record: Record) -> bool:
        if record.status is Status.UNKNOWN:
            return True
        return (
            record.status is Status.PENDING
            and self.stale_after is not None
            and record.age() >= self.stale_after
        )

    def _error_status(self, exc: BaseException) -> Status:
        # KeyboardInterrupt, CancelledError and friends: we cannot tell if the
        # effect happened.
        if isinstance(exc, self.unknown_on) or not isinstance(exc, Exception):
            return Status.UNKNOWN
        return Status.FAILED

    # Calls in this process that own a key are registered in _inflight, so a
    # caller on the other path (sync vs async, or another loop or thread) that
    # finds the record pending can wait for it instead of raising EffectPending.
    # Claiming and registering happen under one lock so a loser never misses
    # the owner's entry.

    def _claim(
        self, key: str, h: str, stored: str | None, owner: int | None = None
    ) -> tuple[str | None, _InFlight | None]:
        """Claim the key. ``owner`` is the event loop's thread for async callers."""
        with self._inflight_guard:
            # args only goes to the store for intents, so stores written
            # before it existed keep working for every other tool.
            if stored is None:
                token = self.store.claim(key, h)
            else:
                token = self.store.claim(key, h, args=stored)
            if token is not None:
                self._register(key, owner)
                return token, None
            return None, self._inflight.get(key)

    def _take_pending(self, record: Record, owner: int | None = None) -> str | None:
        with self._inflight_guard:
            token = self.store.take(record, Status.PENDING)
            if token is not None:
                self._register(record.key, owner)
            return token

    def _renew(
        self, record: Record, h: str, stored: str | None, owner: int | None = None
    ) -> str | None:
        """Claim an expired record. Only one caller wins, the rest see it pending."""
        with self._inflight_guard:
            if stored is None:
                token = self.store.renew(record, h)
            else:
                token = self.store.renew(record, h, args=stored)
            if token is not None:
                self._register(record.key, owner)
            return token

    def _register(self, key: str, owner: int | None) -> None:
        is_async = owner is not None
        thread = owner if owner is not None else threading.get_ident()
        self._inflight[key] = _InFlight(threading.Event(), thread, is_async)

    def _release(self, key: str) -> None:
        with self._inflight_guard:
            entry = self._inflight.pop(key, None)
        if entry is not None:
            entry.done.set()
            for loop, fut in entry.waiters:
                if not loop.is_closed():
                    loop.call_soon_threadsafe(_resolve_future, fut)

    def _finish(
        self,
        key: str,
        token: str,
        status: Status,
        result: str | None = None,
        error: str | None = None,
        expires_at: str | None = None,
    ) -> None:
        """Store the outcome, retrying once if the store errors.

        By now the effect has run, so a dropped connection should not leave
        the record pending. finish is fenced by the token, so a retry after a
        write that did land changes nothing.
        """
        try:
            stored = self.store.finish(key, token, status, result, error, expires_at)
        except Exception:
            logger.warning("once: storing the outcome of %s failed, retrying", key, exc_info=True)
            self.store.finish(key, token, status, result, error, expires_at)
            return
        if not stored:
            self._log_unstored(status.value, key)

    def _log_unstored(self, status_value: str, key: str) -> None:
        # Reset, purged, or taken over by verify after stale_after while
        # this call ran. Its outcome is returned to the caller but not kept.
        logger.warning(
            "once: %s outcome of %s was not stored: the record changed while the call ran",
            status_value,
            key,
        )

    def _give_back(self, key: str, token: str) -> None:
        """Undo a claim whose call never started, so the next caller runs it.

        finish fences off the record first, so this never deletes a claim
        someone else took over in the meantime.
        """
        try:
            if self.store.finish(key, token, Status.FAILED, error=_NOT_STARTED):
                record = self.store.get(key)
                if record and record.status is Status.FAILED and record.error == _NOT_STARTED:
                    self.store.delete(key)
        except Exception:
            logger.exception("once: could not give back the claim on %s", key)
        finally:
            self._release(key)

    def _record(self, key: str, error: str) -> Record:
        """The stored record, or a stand-in if it was reset in the meantime."""
        record = self.store.get(key)
        if record is None:
            return Record(key, Status.UNKNOWN, None, error, None, "", "")
        return record

    # hooks

    def _hook(self, kind: Kind) -> Hook | None:
        return None if self.hooks is None else self.hooks.get(kind)

    def _emit(
        self,
        kind: Kind,
        trace: _Trace,
        record: Record | None = None,
        error: BaseException | None = None,
    ) -> None:
        hook = self._hook(kind)
        if hook is None:
            return
        try:
            if record is None:
                record = self.store.get(trace.key)
            event = trace.event(kind, record, error)
        except Exception:
            logger.exception("once: could not build the on_%s event for %s", kind, trace.key)
            return
        call_sync_hook(hook, event)

    async def _aemit(
        self,
        kind: Kind,
        trace: _Trace,
        record: Record | None = None,
        error: BaseException | None = None,
    ) -> None:
        hook = self._hook(kind)
        if hook is None:
            return
        try:
            if record is None:
                record = await asyncio.to_thread(self.store.get, trace.key)
            event = trace.event(kind, record, error)
        except Exception:
            logger.exception("once: could not build the on_%s event for %s", kind, trace.key)
            return
        await acall_hook(hook, event)

    def _finished(self, trace: _Trace) -> Kind | None:
        """The hook for this call's own outcome, if it stored one."""
        if trace.status is Status.UNKNOWN:
            trace.outcome = "unknown"
        if trace.status is None or trace.status is Status.PENDING:
            return None
        return cast(Kind, trace.status.value)

    def _settled(self, trace: _Trace, record: Record | None) -> None:
        """Note how a call that could not run or replay ended."""
        if record is None or record.status is Status.PENDING:
            trace.outcome = "pending"
        elif record.status is Status.UNKNOWN:
            trace.outcome = "unknown"
        else:
            trace.outcome = "replayed"
        if record is not None:
            trace.status = record.status

    def _check_reentry(self, key: str) -> tuple[tuple[tuple[int, str, list[bool]], ...], int]:
        running = _active.get()
        self_id = id(self)
        if running:
            for owner, active_key, finished in running:
                if owner == self_id and active_key == key and not finished[0]:
                    raise OnceError(
                        f"{key!r} was called again from inside its own call, which would wait"
                        " on itself forever; use a different key for the inner call"
                    )
        return running, self_id

    # sync path

    def _acquire_key_lock(self, key: str) -> threading.Lock:
        with self._locks_guard:
            entry = self._locks.get(key)
            if entry is None:
                lock = threading.Lock()
                self._locks[key] = (lock, 1)
            else:
                lock, count = entry
                self._locks[key] = (lock, count + 1)
        lock.acquire()
        return lock

    def _release_key_lock(self, key: str, lock: threading.Lock) -> None:
        try:
            lock.release()
        finally:
            with self._locks_guard:
                cur_lock, count = self._locks[key]
                if count <= 1:
                    del self._locks[key]
                else:
                    self._locks[key] = (cur_lock, count - 1)

    def _run(
        self, call: _Call, timeout: float | None, verify: Verifier | None, ttl: float | None
    ) -> Any:
        key = call.key
        running, self_id = self._check_reentry(key)

        # Fast-path read-only replay for un-monkeypatched SQLiteStore:
        # avoids acquiring _key_lock, _inflight_guard, and SQLite write lock.
        plain_sqlite = self._is_plain_sqlite()
        tr = active_tracer()
        read_first = plain_sqlite
        if plain_sqlite and self.hooks is None and tr is None:
            if call.intent is None:
                kind, payload = cast(SQLiteStore, self.store)._native.try_replay_done(
                    key, call.args_hash
                )
                if kind == 1:
                    return payload
                if kind == 2:
                    raise KeyConflict(key, payload, call.args_hash)
            else:
                record = self.store.get(key)
                if (
                    record is not None
                    and record.status is Status.DONE
                    and (record.expires_at is None or record.expires_at > _now())
                ):
                    conflict = self._conflict(call, record)
                    if conflict is not None:
                        raise conflict
                    return _loads(record.result)
            read_first = False

        finished = [False]
        reset = _active.set((*running, (self_id, key, finished)))
        try:
            trace = _Trace(key, call.tool_name)
            if tr is None:
                return self._run_locked(call, trace, timeout, verify, ttl, read_first)
            with span(trace):
                return self._run_locked(call, trace, timeout, verify, ttl, read_first)
        finally:
            finished[0] = True
            _active.reset(reset)

    def _run_locked(
        self,
        call: _Call,
        trace: _Trace,
        timeout: float | None,
        verify: Verifier | None,
        ttl: float | None,
        plain_sqlite: bool,
    ) -> Any:
        key, h = call.key, call.args_hash
        lock = self._acquire_key_lock(key)
        try:
            record: Record | None = None
            if plain_sqlite:
                record = self.store.get(key)
                if (
                    record is not None
                    and record.status is Status.DONE
                    and (record.expires_at is None or record.expires_at > _now())
                ):
                    conflict = self._conflict(call, record)
                    if conflict is not None:
                        trace.outcome = "conflict"
                        raise conflict
                    trace.outcome = "replayed"
                    trace.status = Status.DONE
                    self._emit("replay", trace, record)
                    return _loads(record.result)
            for _ in range(_MAX_ROUNDS):
                token, local = self._claim(key, h, call.stored)
                if token is not None:
                    return self._run_owned(trace, token, call.invoke, timeout, ttl)
                if local is not None and not (
                    local.is_async and local.thread == threading.get_ident()
                ):
                    # Owned by an async call in this process. Waiting is only
                    # safe if that call is not running on our own thread.
                    local.done.wait()
                    trace.waited = True
                    continue
                if self._native_inflight.wait(key):
                    trace.waited = True
                    continue
                record = self._read_settled(trace)
                if record is None:
                    continue  # deleted between claim and read
                if record.expired():
                    # As if it had been purged, so the args may differ too.
                    token = self._renew(record, h, call.stored)
                    if token is not None:
                        trace.outcome = "expired-rerun"
                        return self._run_owned(trace, token, call.invoke, timeout, ttl)
                    continue
                conflict = self._conflict(call, record)
                if conflict is not None:
                    trace.outcome = "conflict"
                    raise conflict
                if record.status is Status.DONE:
                    trace.outcome = "waited" if trace.waited else "replayed"
                    trace.status = Status.DONE
                    self._emit("replay", trace, record)
                    return _loads(record.result)
                if verify is None or not self._verifiable(record):
                    break
                outcome = verify(key, dict(call.args), **_verify_extra(verify, record))
                if outcome is NOT_HAPPENED:
                    token = self._take_pending(record)
                    if token is not None:
                        return self._run_owned(trace, token, call.invoke, timeout, ttl)
                    continue
                payload = _verified(outcome, verify, call.tool_name)
                done = self.store.take(record, Status.DONE, payload, expires_at=_expiry(ttl))
                if done is not None:
                    trace.outcome, trace.status = "verified", Status.DONE
                    self._emit("done", trace)
                    return _loads(payload)
            self._settled(trace, record)
            raise _error_for(key, h, record)
        finally:
            self._release_key_lock(key, lock)

    def _read_settled(self, trace: _Trace) -> Record | None:
        """Read the record, waiting up to self.wait while it is pending."""
        record = self.store.get(trace.key)
        if record is None or record.status is not Status.PENDING or self.wait <= 0:
            return record
        deadline = time.monotonic() + self.wait
        while (
            record is not None and record.status is Status.PENDING and time.monotonic() < deadline
        ):
            time.sleep(self.poll_interval)
            trace.waited = True
            record = self.store.get(trace.key)
        return record

    def _run_owned(
        self,
        trace: _Trace,
        token: str,
        call: Callable[[], Any],
        timeout: float | None,
        ttl: float | None,
    ) -> Any:
        trace.outcome = trace.outcome or "ran"
        error: BaseException | None = None
        try:
            self._emit("claim", trace)
            return self._run_owned_inner(trace, token, call, timeout, ttl)
        except BaseException as exc:
            error = exc
            raise
        finally:
            if trace.started:
                self._release(trace.key)
            else:
                self._give_back(trace.key, token)
            kind = self._finished(trace)
            if kind is not None:
                self._emit(kind, trace, error=error)

    def _run_owned_inner(
        self,
        trace: _Trace,
        token: str,
        call: Callable[[], Any],
        timeout: float | None,
        ttl: float | None,
    ) -> Any:
        key = trace.key
        trace.started = True
        try:
            result = call() if timeout is None else _call_with_timeout(call, timeout)
        except _TimedOut as exc:
            error = f"timeout: {exc}"
            self._finish(key, token, Status.UNKNOWN, error=error)
            trace.status = Status.UNKNOWN
            raise EffectUnknown(self._record(key, error)) from None
        except BaseException as exc:
            status = self._error_status(exc)
            self._finish(key, token, status, error=_describe(exc))
            trace.status = status
            raise

        try:
            payload = _dumps(result)
        except TypeError as exc:
            error = f"result is not JSON serializable: {exc}"
            self._finish(key, token, Status.UNKNOWN, error=error)
            trace.status = Status.UNKNOWN
            raise EffectUnknown(self._record(key, error)) from exc
        self._finish(key, token, Status.DONE, result=payload, expires_at=_expiry(ttl))
        trace.status = Status.DONE
        return _loads(payload)

    # async path
    #
    # Async callers do not take the threading lock. Coroutines on the same loop
    # are serialized by a per-loop, per-key asyncio.Lock; everything else (other
    # threads, loops, processes) is coordinated through the store claim, the
    # same way separate processes are. Store calls run in worker threads.

    async def _acquire_key_alock(self, key: str) -> tuple[tuple[int, str], asyncio.Lock]:
        slot = (id(asyncio.get_running_loop()), key)
        with self._locks_guard:
            entry = self._alocks.get(slot)
            if entry is None:
                lock = asyncio.Lock()
                self._alocks[slot] = (lock, 1)
            else:
                lock, count = entry
                self._alocks[slot] = (lock, count + 1)
        try:
            await lock.acquire()
        except BaseException:
            self._drop_key_alock(slot)
            raise
        return slot, lock

    def _drop_key_alock(self, slot: tuple[int, str]) -> None:
        with self._locks_guard:
            cur_lock, count = self._alocks[slot]
            if count <= 1:
                del self._alocks[slot]
            else:
                self._alocks[slot] = (cur_lock, count - 1)

    def _release_key_alock(self, slot: tuple[int, str], lock: asyncio.Lock) -> None:
        try:
            lock.release()
        finally:
            self._drop_key_alock(slot)

    async def _await_inflight(self, local: _InFlight) -> None:
        """Wait for an in-process owner without blocking the event loop."""
        if local.done.is_set():
            return
        loop = asyncio.get_running_loop()
        fut: asyncio.Future[None] = loop.create_future()
        with self._inflight_guard:
            if local.done.is_set():
                return
            local.waiters.append((loop, fut))
        await fut

    async def _arun(
        self,
        call: _Call,
        is_async: bool,
        timeout: float | None,
        verify: Verifier | None,
        ttl: float | None,
    ) -> Any:
        key = call.key
        running, self_id = self._check_reentry(key)

        # Fast-path read-only replay for un-monkeypatched SQLiteStore in WAL mode:
        # WAL readers never block writers, so reading a settled DONE row directly
        # avoids two asyncio.to_thread roundtrips and asyncio.Lock allocation.
        plain_sqlite = self._is_plain_sqlite()
        tr = active_tracer()
        read_first = plain_sqlite
        if plain_sqlite and self.hooks is None and tr is None:
            if call.intent is None:
                kind, payload = cast(SQLiteStore, self.store)._native.try_replay_done(
                    key, call.args_hash
                )
                if kind == 1:
                    return payload
                if kind == 2:
                    raise KeyConflict(key, payload, call.args_hash)
            else:
                record = self.store.get(key)
                if (
                    record is not None
                    and record.status is Status.DONE
                    and (record.expires_at is None or record.expires_at > _now())
                ):
                    conflict = self._conflict(call, record)
                    if conflict is not None:
                        raise conflict
                    return _loads(record.result)
            read_first = False

        finished = [False]
        reset = _active.set((*running, (self_id, key, finished)))
        try:
            trace = _Trace(key, call.tool_name)
            if tr is None:
                return await self._arun_guarded(
                    call, is_async, timeout, verify, ttl, trace, plain_sqlite, read_first
                )
            async with aspan(trace):
                return await self._arun_guarded(
                    call, is_async, timeout, verify, ttl, trace, plain_sqlite, read_first
                )
        finally:
            finished[0] = True
            _active.reset(reset)

    async def _arun_guarded(
        self,
        call: _Call,
        is_async: bool,
        timeout: float | None,
        verify: Verifier | None,
        ttl: float | None,
        trace: _Trace,
        plain_sqlite: bool = False,
        read_first: bool = False,
    ) -> Any:
        key, h = call.key, call.args_hash
        loop_thread = threading.get_ident()
        slot, lock = await self._acquire_key_alock(key)
        try:
            record: Record | None = None
            if read_first:
                record = self.store.get(key)
                if (
                    record is not None
                    and record.status is Status.DONE
                    and (record.expires_at is None or record.expires_at > _now())
                ):
                    conflict = self._conflict(call, record)
                    if conflict is not None:
                        trace.outcome = "conflict"
                        raise conflict
                    trace.outcome = "replayed"
                    trace.status = Status.DONE
                    await self._aemit("replay", trace, record)
                    return _loads(record.result)
            for _ in range(_MAX_ROUNDS):
                if plain_sqlite:
                    token, local = await self._aclaim_nowait(key, h, call.stored, loop_thread)
                else:
                    token, local = await self._astep(
                        key, self._claim, key, h, call.stored, loop_thread
                    )
                if token is not None:
                    return await self._arun_owned(trace, token, call.invoke, is_async, timeout, ttl)
                if local is not None:
                    await self._await_inflight(local)
                    trace.waited = True
                    continue
                if await asyncio.to_thread(self._native_inflight.wait, key):
                    trace.waited = True
                    continue
                record = await self._aread_settled(trace)
                if record is None:
                    continue
                if record.expired():
                    token = await self._astep(key, self._renew, record, h, call.stored, loop_thread)
                    if token is not None:
                        trace.outcome = "expired-rerun"
                        return await self._arun_owned(
                            trace, token, call.invoke, is_async, timeout, ttl
                        )
                    continue
                conflict = self._conflict(call, record)
                if conflict is not None:
                    trace.outcome = "conflict"
                    raise conflict
                if record.status is Status.DONE:
                    trace.outcome = "waited" if trace.waited else "replayed"
                    trace.status = Status.DONE
                    await self._aemit("replay", trace, record)
                    return _loads(record.result)
                if verify is None or not self._verifiable(record):
                    break
                outcome = await _acall_verify(
                    verify, key, dict(call.args), _verify_extra(verify, record)
                )
                if outcome is NOT_HAPPENED:
                    token = await self._astep(key, self._take_pending, record, loop_thread)
                    if token is not None:
                        return await self._arun_owned(
                            trace, token, call.invoke, is_async, timeout, ttl
                        )
                    continue
                payload = _verified(outcome, verify, call.tool_name)
                taken = await asyncio.to_thread(
                    self.store.take, record, Status.DONE, payload, None, _expiry(ttl)
                )
                if taken is not None:
                    trace.outcome, trace.status = "verified", Status.DONE
                    await self._aemit("done", trace)
                    return _loads(payload)
            self._settled(trace, record)
            raise _error_for(key, h, record)
        finally:
            self._release_key_alock(slot, lock)

    async def _astep(self, key: str, step: Callable[..., R], *args: Any) -> R:
        """Run a claiming store step in a worker thread.

        The thread cannot be stopped, so if we get cancelled it may still claim
        the key. In that case the claim is given back once the step finishes,
        even if the event loop is gone by then.
        """
        lock = threading.Lock()
        state: dict[str, Any] = {}

        def run() -> R:
            result = step(*args)
            with lock:
                state["result"] = result
                abandoned = "abandoned" in state
            if abandoned:
                self._abandon(key, result)
            return result

        try:
            return await asyncio.shield(asyncio.to_thread(run))
        except asyncio.CancelledError:
            with lock:
                state["abandoned"] = True
                finished = "result" in state
            if finished:
                self._abandon(key, state["result"])
            raise

    def _abandon(self, key: str, result: Any) -> None:
        token = result[0] if isinstance(result, tuple) else result
        if token is not None:
            threading.Thread(target=self._give_back, args=(key, token), daemon=True).start()

    async def _aread_settled(self, trace: _Trace) -> Record | None:
        record = await asyncio.to_thread(self.store.get, trace.key)
        if record is None or record.status is not Status.PENDING or self.wait <= 0:
            return record
        deadline = time.monotonic() + self.wait
        while (
            record is not None and record.status is Status.PENDING and time.monotonic() < deadline
        ):
            await asyncio.sleep(self.poll_interval)
            trace.waited = True
            record = await asyncio.to_thread(self.store.get, trace.key)
        return record

    async def _aclaim_nowait(
        self, key: str, h: str, stored: str | None, owner: int
    ) -> tuple[str | None, _InFlight | None]:
        """Non-blocking native SQLite claim (0ms timeout), falling back to a thread on BUSY."""
        native = cast(SQLiteStore, self.store)._native
        with self._inflight_guard:
            rc, token = native.try_claim_nowait(key, h, stored)
            if rc == 1 and token is not None:
                self._register(key, owner)
                return token, None
            if rc == 0:
                return None, self._inflight.get(key)
        return await self._astep(key, self._claim, key, h, stored, owner)

    async def _afinish(
        self,
        key: str,
        token: str,
        status: Status,
        result: str | None = None,
        error: str | None = None,
        expires_at: str | None = None,
    ) -> None:
        if self._is_plain_sqlite():
            native = cast(SQLiteStore, self.store)._native
            rc = native.try_finish_nowait(key, token, status.value, result, error, expires_at)
            if rc == 1:
                return
            if rc == 0:
                self._log_unstored(status.value, key)
                return
        # Shielded so the outcome is still written if we get cancelled again.
        await asyncio.shield(
            asyncio.to_thread(self._finish, key, token, status, result, error, expires_at)
        )

    async def _arun_owned(
        self,
        trace: _Trace,
        token: str,
        invoke: Callable[[], Any],
        is_async: bool,
        timeout: float | None,
        ttl: float | None,
    ) -> Any:
        trace.outcome = trace.outcome or "ran"
        error: BaseException | None = None
        try:
            await self._aemit("claim", trace)
            return await self._arun_owned_inner(trace, token, invoke, is_async, timeout, ttl)
        except BaseException as exc:
            error = exc
            raise
        finally:
            if trace.started:
                self._release(trace.key)
            else:
                # Shielded so the claim is given back even if we get cancelled again.
                await asyncio.shield(asyncio.to_thread(self._give_back, trace.key, token))
            kind = self._finished(trace)
            if kind is not None:
                await self._aemit(kind, trace, error=error)

    async def _arun_owned_inner(
        self,
        trace: _Trace,
        token: str,
        invoke: Callable[[], Any],
        is_async: bool,
        timeout: float | None,
        ttl: float | None,
    ) -> Any:
        key = trace.key
        trace.started = True
        raised: list[BaseException] = []

        async def tracked() -> Any:
            try:
                if is_async:
                    return await invoke()
                return await asyncio.to_thread(invoke)
            except BaseException as exc:
                raised.append(exc)
                raise

        try:
            if timeout is None:
                result = await tracked()
            else:
                result = await asyncio.wait_for(tracked(), timeout)
        except BaseException as exc:
            timed_out = (
                timeout is not None
                and isinstance(exc, asyncio.TimeoutError)
                and not any(e is exc for e in raised)
            )
            if timed_out:
                error = f"timeout: no response after {timeout}s"
                await self._afinish(key, token, Status.UNKNOWN, error=error)
                trace.status = Status.UNKNOWN
                raise EffectUnknown(await asyncio.to_thread(self._record, key, error)) from None
            status = self._error_status(exc)
            await self._afinish(key, token, status, error=_describe(exc))
            trace.status = status
            raise

        try:
            payload = _dumps(result)
        except TypeError as exc:
            error = f"result is not JSON serializable: {exc}"
            await self._afinish(key, token, Status.UNKNOWN, error=error)
            trace.status = Status.UNKNOWN
            raise EffectUnknown(await asyncio.to_thread(self._record, key, error)) from exc
        await self._afinish(key, token, Status.DONE, result=payload, expires_at=_expiry(ttl))
        trace.status = Status.DONE
        return _loads(payload)


def _build_fast_specs(
    plan: _SigPlan,
    skip: frozenset[str],
    intent: Intent | None,
    intent_tag_json: str | None,
) -> tuple[
    tuple[tuple[str, bool, Any, bool, bool], ...],
    int | None,
    tuple[Any, ...] | None,
]:
    """Build compact metadata tuples consumed once by Rust ``make_fast_tool``."""
    defaults = plan.defaults
    specs: list[tuple[str, bool, Any, bool, bool]] = []
    idx_by_name: dict[str, int] = {}
    key_idx: int | None = None
    for i, name in enumerate(plan.all_names):
        idx_by_name[name] = i
        has_def = name in defaults
        is_kp = name == KEY_PARAM
        if is_kp:
            key_idx = i
        specs.append((name, has_def, defaults[name] if has_def else None, name in skip, is_kp))

    if intent is None:
        return tuple(specs), key_idx, None

    id_specs: list[tuple[int, str, int, Any]] = []
    for name, norm in intent.id.items():
        if norm is _keep:
            nkind = 0
        elif norm is str:
            nkind = 1
        else:
            nkind = 2
        id_specs.append((idx_by_name[name], name, nkind, norm))

    cmp_specs: list[tuple[int, str, int, float | None, float | None, Any]] = []
    for i, name in enumerate(plan.all_names):
        if name in skip or name == KEY_PARAM or name in intent.id:
            continue
        matcher = intent.match.get(name, exact)
        if matcher is ignore:
            continue
        if matcher is exact:
            cmp_specs.append((i, name, 0, None, None, None))
        elif isinstance(matcher, within):
            cmp_specs.append((i, name, 1, matcher.abs, matcher.pct, None))
        else:
            cmp_specs.append((i, name, 2, None, None, matcher))

    tag_json = intent_tag_json if intent_tag_json is not None else canonical_json(intent.tag)
    return tuple(specs), key_idx, (tag_json, tuple(id_specs), tuple(cmp_specs))


def _resolve_future(fut: asyncio.Future[None]) -> None:
    if not fut.done():
        fut.set_result(None)


def _verify_extra(verify: Verifier, record: Record) -> dict[str, Any]:
    """``stored=`` for a verify function that has a ``stored`` parameter."""
    wants: bool | None
    try:
        wants = _VERIFY_STORED_CACHE.get(verify)
    except TypeError:
        wants = None
    if wants is None:
        try:
            wants = "stored" in inspect.signature(verify).parameters
        except (TypeError, ValueError):
            wants = False
        with suppress(TypeError):
            _VERIFY_STORED_CACHE[verify] = wants
    if not wants:
        return {}
    return {"stored": None if record.args is None else _LOADS(record.args)}


async def _acall_verify(
    verify: Verifier, key: str, args: dict[str, Any], extra: dict[str, Any]
) -> Any:
    if inspect.iscoroutinefunction(verify):
        return await verify(key, args, **extra)
    outcome = await asyncio.to_thread(functools.partial(verify, key, args, **extra))
    if inspect.isawaitable(outcome):
        outcome = await outcome
    return outcome


def _statuses(
    status: Status | str | Iterable[Status | str] | None,
) -> list[Status] | None:
    if status is None:
        return None
    if isinstance(status, str):  # Status is a str too
        return [Status(status)]
    return [Status(s) for s in status]


def _check_key(key: object) -> None:
    if callable(key):
        raise TypeError(
            "execute(key=...) takes the key itself; to compute it from the args,"
            " use @once.tool(key=fn)"
        )
    if key is not None and not isinstance(key, str):
        raise TypeError(f"key must be a str, not {type(key).__name__}")
    if key == "":
        raise ValueError("key must not be empty; pass None to compute one")


def _copy(value: Any, memo: dict[int, Any]) -> Any:
    """Copy dicts, lists, tuples and sets all the way down; share anything else."""
    if type(value) not in (dict, list, tuple, set):
        return value
    if id(value) in memo:
        return memo[id(value)]
    if type(value) is dict:
        out: Any = memo.setdefault(id(value), {})
        out.update((k, _copy(v, memo)) for k, v in value.items())
        return out
    if type(value) is list:
        out = memo.setdefault(id(value), [])
        out.extend(_copy(v, memo) for v in value)
        return out
    return type(value)(_copy(v, memo) for v in value)


def _copy_args(args: dict[str, Any]) -> dict[str, Any]:
    """Fast copy of bound call args, avoiding memo overhead when values are flat primitives."""
    out: dict[str, Any] = {}
    memo: dict[int, Any] | None = None
    for k, v in args.items():
        tv = type(v)
        if tv is dict or tv is list or tv is tuple or tv is set:
            if memo is None:
                memo = {}
            out[k] = _copy(v, memo)
        else:
            out[k] = v
    return out


def _identity_json(key_fn: KeyFn, args: dict[str, Any], tool_name: str) -> str:
    """Run a tool's ``key`` callable, validate it, and return its canonical JSON.

    It gets a copy of the args, so changing them doesn't change the call.
    """
    try:
        value = key_fn(_copy_args(args))
    except Exception as exc:
        raise ValueError(f"key for {tool_name!r} raised {exc!r}") from exc
    if value is None or (isinstance(value, (str, list, tuple, dict)) and not value):
        raise ValueError(f"key for {tool_name!r} returned {value!r}, need a non-empty value")
    try:
        return canonical_json(value)
    except (TypeError, ValueError) as exc:
        raise TypeError(
            f"key for {tool_name!r} returned {type(value).__name__}, need JSON"
        ) from exc


def _is_json(value: Any) -> bool:
    try:
        canonical_json(value)
    except (TypeError, ValueError):
        return False
    return True


def _verified(outcome: Any, verify: Any, tool_name: str) -> str:
    try:
        return _dumps(outcome)
    except TypeError as exc:
        name = getattr(verify, "__name__", None) or type(verify).__name__
        raise TypeError(
            f"verify function {name!r} for {tool_name!r} returned a value that is not "
            f"JSON serializable: {exc}"
        ) from exc


def _dumps(value: Any) -> str:
    return _native_dumps(value)


def _loads(payload: str | None) -> Any:
    return _native_loads(payload)


def _error_for(key: str, h: str, record: Record | None) -> Exception:
    if record is None:
        return EffectPending(Record(key, Status.PENDING, None, "record keeps changing", h, "", ""))
    if record.status is Status.PENDING:
        return EffectPending(record)
    if record.status is Status.FAILED:
        return EffectFailed(record)
    return EffectUnknown(record)
