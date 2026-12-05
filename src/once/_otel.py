"""OpenTelemetry spans for execute and aexecute.

opentelemetry is imported on the first call, not when once is imported, and
only if it is installed (pip install agent-once[otel]). Without a configured
TracerProvider the API hands out no-op spans.
"""

from __future__ import annotations

from collections.abc import AsyncIterator, Iterator
from contextlib import asynccontextmanager, contextmanager
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from .core import _Trace

_UNSET: Any = object()
_tracer: Any = _UNSET
_otel_trace: Any = None
_proxy_tracer_type: Any = None
_noop_tracer_type: Any = None


def tracer() -> Any:
    """The "once" tracer, or None if opentelemetry is not installed."""
    global _tracer, _otel_trace, _proxy_tracer_type, _noop_tracer_type
    if _tracer is _UNSET:
        try:
            from opentelemetry import trace
        except ImportError:
            _tracer = None
        else:
            from . import __version__

            _otel_trace = trace
            _proxy_tracer_type = getattr(trace, "ProxyTracer", None)
            _noop_tracer_type = getattr(trace, "NoOpTracer", None)
            _tracer = trace.get_tracer("once", __version__)
    return _tracer


def active_tracer() -> Any:
    """Return an active tracer, or None when OTel is absent or unconfigured (no-op).

    Avoids creating span context managers and attribute dicts when no real
    TracerProvider has been installed, while activating immediately as soon as
    ``trace.set_tracer_provider(...)`` is called.
    """
    tr = tracer()
    if tr is None:
        return None
    if _proxy_tracer_type is not None and type(tr) is _proxy_tracer_type:
        real = getattr(tr, "_real_tracer", None)
        if real is not None:
            return None if isinstance(real, _noop_tracer_type) else real
        if getattr(_otel_trace, "_TRACER_PROVIDER", None) is None:
            return None
        real = tr._tracer
        return None if isinstance(real, _noop_tracer_type) else real
    if _noop_tracer_type is not None and isinstance(tr, _noop_tracer_type):
        return None
    return tr


@contextmanager
def span(trace: _Trace) -> Iterator[None]:
    """A span named "once <tool>" around one call. Exceptions are recorded on it."""
    tr = active_tracer()
    if tr is None:
        yield
        return
    attributes = {"once.key": trace.key, "once.tool": trace.tool_name}
    with tr.start_as_current_span(f"once {trace.tool_name}", attributes=attributes) as current:
        try:
            yield
        finally:
            if trace.outcome is not None:
                current.set_attribute("once.outcome", trace.outcome)
            if trace.status is not None:
                current.set_attribute("once.status", trace.status.value)


@asynccontextmanager
async def aspan(trace: _Trace) -> AsyncIterator[None]:
    with span(trace):
        yield
