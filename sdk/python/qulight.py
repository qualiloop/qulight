# Qulight Observability Python instrumentation. Apache-2.0.
# SPDX-License-Identifier: Apache-2.0
"""Dependency-free OTLP/HTTP tracing for Python 3.9+.

Call init() once at startup. Use span() for requests, @tool for tools, and
flush() before a short-lived worker exits. No changes to provider endpoints.
"""
from __future__ import annotations

import atexit
import contextvars
import functools
import http.client
import importlib.machinery
import sys
import inspect
import ipaddress
import json
import logging
import math
import os
import secrets
import threading
import time
import weakref
from collections import deque
from contextlib import suppress
from urllib.parse import urlsplit

__version__ = "0.1.3"
__all__ = ["init", "shutdown", "flush", "stats", "span", "current_span", "trace", "tool", "traceparent", "suppress_tracing", "ASGI"]

_current = contextvars.ContextVar("qulight_span", default=None)
_muted = contextvars.ContextVar("qulight_suppressed", default=False)
_lock = threading.RLock()
_active = None
_patches = []
_last_error = None
_MAX_SPAN = 256 * 1024
_MAX_PENDING = 4 * 1024 * 1024
_MAX_TEXT = 65536
_MAX_BATCH = 512 * 1024


def _json(value):
    return json.dumps(value, separators=(",", ":"), allow_nan=False, ensure_ascii=False)


def _attribute(key, value):
    if isinstance(value, bool):
        item = {"boolValue": value}
    elif isinstance(value, int):
        item = {"intValue": str(value)}
    elif isinstance(value, float):
        item = {"doubleValue": value}
    else:
        item = {"stringValue": value if isinstance(value, str) else _json(value)}
    return {"key": key, "value": item}


def _env(file):
    # Only these names are read. Do not execute shell code or mutate os.environ.
    names = ("ENDPOINT", "HEADERS", "CONTENT", "ENABLED", "SERVICE", "SAMPLE_RATE")
    fields = {"QULIGHT_TRACE_" + n for n in names}
    values = {}
    if file is not None:
        with suppress(FileNotFoundError):
            with open(file, encoding="utf-8-sig") as stream:
                text = stream.read(128 * 1024 + 1)
                if len(text) > 128 * 1024:
                    raise ValueError("oversized configuration")
                for line in text.splitlines():
                    key, sep, value = line.strip().removeprefix("export ").partition("=")
                    key, value = key.strip(), value.strip()
                    if sep and key in fields:
                        if len(value) >= 2 and value[0] in ("'", '"') and value[-1] == value[0]:
                            value = value[1:-1]
                        values[key] = value
    return {k[14:]: os.environ.get(k, values.get(k)) for k in fields}


def _enabled(value):
    return str(value).lower().strip() in ("1", "true", "on", "yes")


def _endpoint(url):
    if not isinstance(url, str) or any(ord(c) <= 32 or ord(c) == 127 for c in url):
        raise ValueError("invalid endpoint")
    parsed = urlsplit(url)
    host = parsed.hostname
    if (not host or parsed.username is not None or parsed.query or parsed.fragment
            or parsed.scheme not in ("http", "https") or parsed.port == 0):
        raise ValueError("invalid endpoint")
    if parsed.scheme == "http" and host != "localhost":
        if not ipaddress.ip_address(host).is_loopback:
            raise ValueError("remote tracing requires HTTPS")
    path = parsed.path.rstrip("/")
    if not path.endswith("/v1/traces"):
        path += "/v1/traces"
    return parsed.scheme, host, parsed.port, path


class _Exporter:
    """One daemon per active process. Never perform I/O on a producer thread."""

    def __init__(self, config):
        self.config = config
        service, self.address, self.key, self.content, self.rate, self.providers, overrides = config
        self.overrides = dict(overrides)
        self.prefix = ('{"resourceSpans":[{"resource":{"attributes":[' +
                       _json(_attribute("service.name", service)) +
                       ']},"scopeSpans":[{"scope":{"name":"qulight.python","version":"' +
                       __version__ + '"},"spans":[').encode("utf-8", "replace")
        self.condition = threading.Condition()
        self.items = deque()
        self.pending = self.enqueued = self.finished = self.sent = self.dropped = 0
        self.last_error = None
        self.delivery_failed = False
        self.thread = self.connection = None
        self.last_post = 0
        self.closing = self.flushing = False
        self.patched = []

    def delivery(self, error, count=1):
        failed = error is not None
        if self.delivery_failed == failed:
            return
        self.delivery_failed = failed
        # Never log URLs, response bodies, credentials or application data.
        with suppress(Exception):
            logger = logging.getLogger("qulight")
            if failed:
                logger.warning("Qulight dropped %d span(s) (%s). Check the endpoint and qulight.stats() for totals.", count, error)
            else:
                logger.warning("Qulight trace delivery recovered. Previously dropped spans were not replayed.")

    def submit(self, data):
        with self.condition:
            if self.closing or len(data) > _MAX_SPAN or len(self.items) >= 512 or self.pending + len(data) > _MAX_PENDING:
                self.dropped += 1
                if not self.closing:
                    self.last_error = "queue or span size limit"
                    self.delivery(self.last_error)
                return
            if self.thread is None:
                worker = threading.Thread(target=self.run, name="qulight-export", daemon=True)
                worker.start()
                self.thread = worker
            self.enqueued += 1
            self.items.append(data)
            self.pending += len(data)
            self.condition.notify_all()

    def drain(self, timeout, close=False):
        deadline = time.monotonic() + max(0, timeout)
        with self.condition:
            target = self.enqueued
            self.closing |= close
            self.flushing = True
            self.condition.notify_all()
            while self.finished < target:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return False
                self.condition.wait(remaining)
            return self.dropped == 0

    def disconnect(self):
        if self.connection is not None:
            with suppress(Exception):
                self.connection.close()
            self.connection = None

    def post(self, body):
        # Reconnect after quiet periods instead of reusing a potentially stale socket.
        if self.connection is not None and time.monotonic() - self.last_post > 5:
            self.disconnect()
        self.last_post = time.monotonic()
        scheme, host, port, path = self.address
        headers = {"Content-Type": "application/json", "User-Agent": "qulight-python/" + __version__}
        if self.key:
            headers["x-api-key"] = self.key
        # Direct connections only. No redirects, ambient proxy or credential lookup.
        for attempt in range(2):
            try:
                if self.connection is None:
                    cls = http.client.HTTPSConnection if scheme == "https" else http.client.HTTPConnection
                    self.connection = cls(host, port, timeout=2)
                self.connection.request("POST", path, body, headers)
                response = self.connection.getresponse()
                status = response.status
                raw = response.read(32769)
                if len(raw) > 32768:
                    self.disconnect()
                    return "oversized response"
                if 200 <= status < 300:
                    partial = (json.loads(raw) if raw else {}).get("partialSuccess") or {}
                    if int(partial.get("rejectedSpans", 0)):
                        return "partial rejection"
                    return None
                if status not in (429, 502, 503, 504) or attempt:
                    return _http_error(status)
                delay = min(2, max(0.1, float(response.getheader("Retry-After", "0.1"))))
            except Exception as exc:
                self.disconnect()
                # A lost acknowledgement could mean a successful write. Avoid duplicates.
                if isinstance(exc, TimeoutError):
                    return "trace server timed out"
                if isinstance(exc, ConnectionRefusedError):
                    return "trace server refused the connection"
                return type(exc).__name__
            if self.closing:
                return "shutdown during retry"
            time.sleep(delay)

    def run(self):
        try:
            while True:
                with self.condition:
                    self.condition.wait_for(lambda: self.items or self.closing)
                    if not self.items:
                        return
                    self.condition.wait_for(lambda: self.flushing or self.closing or
                                            len(self.items) >= 64 or self.pending >= _MAX_BATCH, 0.08)
                    batch, size = [], 0
                    while self.items and len(batch) < 64 and size + len(self.items[0]) <= _MAX_BATCH:
                        entry = self.items.popleft()
                        size += len(entry)
                        batch.append(entry)
                    self.pending -= size
                    self.flushing = self.flushing and bool(self.items)
                try:
                    error = self.post(self.prefix + b",".join(batch) + b"]}]}]}")
                except Exception as exc:
                    error = type(exc).__name__
                self.delivery(error, len(batch))
                with self.condition:
                    self.finished += len(batch)
                    if error:
                        self.last_error = error
                        self.dropped += len(batch)
                    else:
                        self.sent += len(batch)
                    self.condition.notify_all()
        finally:
            self.disconnect()


def stats():
    """Local counters only. Error details never include provider data or credentials."""
    ex = _active
    if ex is None:
        return {"enabled": False, "last_error": _last_error}
    with ex.condition:
        return {"enabled": True, "sent": ex.sent, "dropped": ex.dropped,
                "pending": ex.enqueued - ex.finished, "last_error": ex.last_error,
                "instrumented": list(ex.patched), "capture_content": ex.content}


def flush(timeout=5):
    """Wait at most timeout seconds for submitted spans. False on loss or timeout."""
    ex = _active
    return ex is None or ex.drain(timeout)


def shutdown(timeout=2):
    """Detach Qulight wrappers and drain the queue. Safe to call repeatedly."""
    global _active, _watcher
    with _lock:
        ex, _active = _active, None
        if _watcher is not None:
            with suppress(ValueError):
                sys.meta_path.remove(_watcher)
            _watcher = None
        while _patches:
            owner, name, previous, wrapper, token, inherited = _patches.pop()
            token.clear()
            with suppress(Exception):
                if getattr(owner, name) is wrapper:
                    if inherited:
                        delattr(owner, name)
                    else:
                        setattr(owner, name, previous)
    return ex is None or ex.drain(timeout, close=True)


def _fork():
    global _lock, _active
    _lock = threading.RLock()
    _model.set(False)
    _current.set(None)
    if _active is not None:
        ex = _Exporter(_active.config)
        ex.patched = list(_active.patched)
        _active = ex
        if _watcher is not None:
            _watcher.ex = ex


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_fork)
atexit.register(shutdown)


def init(service_name=None, *, endpoint=None, api_key=None, env_file=None, capture_content=None,
         sample_rate=None, providers=None, enabled=None, provider_overrides=None):
    """Enable tracing. Returns False when disabled or configuration is invalid.

    Explicit options override QULIGHT_TRACE_* environment variables, then env_file.
    Pass providers=() for manual spans only. HTTP is allowed on loopback only.
    """
    global _active, _last_error
    try:
        env = _env(env_file)
        if enabled is None:
            enabled = env["ENABLED"] if env["ENABLED"] is not None else True
        if not _enabled(enabled):
            shutdown(0)
            _last_error = None
            return False
        service = service_name or env["SERVICE"] or "python"
        if env_file is not None and endpoint is None and not env["ENDPOINT"]:
            shutdown(0)
            _last_error = "configuration: env file missing or QULIGHT_TRACE_ENDPOINT unset"
            return False
        address = _endpoint(endpoint if endpoint is not None else
                            (env["ENDPOINT"] if env["ENDPOINT"] is not None else "http://127.0.0.1:4318"))
        if api_key is None:
            header = env["HEADERS"] or ""
            if header and not header.lower().startswith("x-api-key="):
                raise ValueError("invalid trace headers")
            api_key = header.partition("=")[2]
        if not isinstance(api_key, str) or any(not 33 <= ord(c) <= 126 for c in api_key):
            raise ValueError("invalid key")
        if capture_content is None:
            capture_content = env["CONTENT"] if env["CONTENT"] is not None else True
        rate = float(sample_rate if sample_rate is not None else env["SAMPLE_RATE"] or 1)
        if providers is None:
            providers = _PROVIDERS
        names = (providers,) if isinstance(providers, str) else tuple(dict.fromkeys(providers))
        if not 0 <= rate <= 1 or not isinstance(service, str) or len(service) > 256:
            raise ValueError("invalid configuration")
        if any(name not in _PROVIDERS for name in names):
            raise ValueError("unknown provider")
        overrides = tuple((host.lower().rstrip("."), provider) for host, provider in
                          (provider_overrides or {}).items())
        if any(not _valid_label(host) or not _valid_label(provider) for host, provider in overrides):
            raise ValueError("use host names and provider identifiers")
        config = (service, address, api_key, _enabled(capture_content), rate, names, overrides)
        with _lock:
            if _active is not None and _active.config == config:
                return True
            shutdown(0)
            _last_error = None
            _active = _Exporter(config)
            _install(_active)
        return True
    except Exception as exc:
        shutdown(0)
        _last_error = "configuration: " + type(exc).__name__
        return False


def _safe(value, budget=None, depth=0):
    """Bound content before copying it. Never consume iterators or call arbitrary repr."""
    if budget is None:
        budget = [_MAX_TEXT, 1500]
    budget[1] -= 1
    if depth > 10 or min(budget) < 0:
        return "[truncated]"
    if type(value) is str:
        if value.startswith("data:") and ";base64," in value[:120]:
            return "[media]"
        if len(value) > budget[0]:
            value = value[:budget[0]] + "[truncated]"
        budget[0] -= len(value)
        return value
    if value is None or type(value) in (int, bool):
        return value
    if type(value) is float:
        return value if math.isfinite(value) else None
    if type(value) in (list, tuple):
        items = []
        for entry in value:
            items.append(_safe(entry, budget, depth + 1))
            if min(budget) <= 0:
                break
        return items
    if type(value) is dict:
        result = {}
        for key, entry in value.items():
            if min(budget) <= 0:
                break
            if not isinstance(key, str):
                budget[1] -= 1
                continue
            name = key[:256]
            if name.lower().replace("-", "_") in ("authorization", "api_key", "x_api_key",
                                                   "cookie", "password", "access_token", "secret",
                                                   "client_secret", "refresh_token", "token", "apikey",
                                                   "private_key", "proxy_authorization", "set_cookie"):
                result[name] = "[redacted]"
                budget[1] -= 1
            elif name in ("image_url", "audio", "file_data", "b64_json"):
                result[name] = "[media]"
                budget[1] -= 1
            else:
                result[name] = _safe(entry, budget, depth + 1)
        return result
    return "[object]"


def traceparent():
    """The current W3C traceparent header, for explicit propagation."""
    s = _current.get()
    if s is not None and s.ex is _active and _active is not None and not _muted.get():
        return "00-" + s.trace_id + "-" + s.span_id + ("-01" if s.recording else "-00")
    return None


class suppress_tracing:
    """Suppress all instrumented calls in this task until the block exits."""

    def __enter__(self):
        self.token = _muted.set(True)
        return self

    def __exit__(self, *args):
        _muted.reset(self.token)


def current_span():
    """The active recording span, or None outside a traced block."""
    active = _current.get()
    if (active is not None and active.recording and active.ex is _active
            and not active.done and not _muted.get()):
        return active
    return None


def _valid_label(value):
    return (type(value) is str and 0 < len(value) <= 253 and value.isascii()
            and all(c.isalnum() or c in "-_." for c in value))


_ERROR_CODES = ("budget_exceeded", "not_configured", "tool_failed",
                "timeout", "rate_limited", "unavailable")


def _http_error(status):
    # Only use standard descriptions. A provider's response may repeat the prompt.
    return ("HTTP " + str(status) + " " + http.client.responses.get(status, "")).rstrip()


def _error_summary(exc):
    # Never export arbitrary exception text, headers, host paths or response bodies.
    status = _get(exc, "status_code")
    if status is None:
        status = _get(_get(exc, "response"), "status_code")
    if type(status) is int and 400 <= status <= 599:
        return _http_error(status)
    if isinstance(exc, ConnectionRefusedError):
        return "Provider refused the connection"
    if isinstance(exc, TimeoutError) or "Timeout" in type(exc).__name__:
        return "Request timed out"
    if isinstance(exc, ConnectionError) or "Connection" in type(exc).__name__:
        return "Could not connect to provider"
    if isinstance(exc, str) and exc in _ERROR_CODES:
        return exc.replace("_", " ")
    return None


class span:
    """A sync or async request, tool or model span. Exceptions always propagate."""

    def __init__(self, name, *, kind="agent", session_id=None, user_id=None,
                 attributes=None, parent=None, model=None, provider=None, agent=None, route=None):
        ex = self.ex = _active
        previous = _current.get()
        if previous is not None and previous.ex is not ex:
            previous = None
        self.name = name[:256] if isinstance(name, str) else "operation"
        self.kind = kind
        self.start = time.time_ns()
        self.ticks = time.perf_counter_ns()
        self.attrs = {}
        self.done = False
        self.failed = None
        self.events = None
        self.token = None
        self.trace_id = previous.trace_id if previous else secrets.token_hex(16)
        self.span_id = secrets.token_hex(8)
        self.parent_id = previous.span_id if previous else None
        self.session = session_id or (previous.session if previous else None)
        self.user = user_id or (previous.user if previous else None)
        sampled = previous.recording if previous else (ex and (ex.rate == 1 or
                  (ex.rate > 0 and int(self.trace_id[:16], 16) < ex.rate * (1 << 64))))
        if previous is None and isinstance(parent, str) and len(parent) == 55:
            fields = parent.split("-")
            if (len(fields) == 4 and fields[0] == "00" and len(fields[1]) == 32
                    and len(fields[2]) == 16 and all(c in "0123456789abcdef" for c in "".join(fields))
                    and int(fields[1], 16) and int(fields[2], 16)):
                self.trace_id, self.parent_id = fields[1:3]
                sampled = int(fields[3], 16) & 1 and ex and ex.rate > 0
        self.recording = bool(ex and sampled and not _muted.get())
        self.capture = self.recording and ex.content
        if self.recording:
            self._put("gen_ai.operation.name", {"agent": "invoke_agent", "tool": "execute_tool",
                      "llm": "chat", "model": "chat"}.get(kind, kind))
            if kind in ("tool", "agent"):
                self._put("gen_ai." + kind + ".name", self.name)
            if isinstance(agent, str) and agent:
                self._put("gen_ai.agent.name", agent[:256])
            if isinstance(route, str) and route.startswith("/") and "?" not in route and "#" not in route:
                self._put("http.route", route[:256])
            self._put("session.id", self.session)
            self._put("user.id", self.user)
            self._put("gen_ai.request.model", model)
            self._put("gen_ai.provider.name", provider)
            if self.capture and type(attributes) is dict:
                for k, v in list(_safe(attributes).items())[:64]:
                    self.set_attribute(k, v)

    def _put(self, key, value):
        if self.recording and value is not None and len(self.attrs) < 100:
            if isinstance(value, str) and len(value) > _MAX_TEXT:
                self.attrs["qulight.content_truncated"] = True
                value = value[:_MAX_TEXT - 11] + "[truncated]"
            self.attrs[key] = value

    def set_attribute(self, key, value):
        if key == "cache.hit" and type(value) is bool:
            self._put("cache.hit", value)
        elif self.capture and isinstance(key, str):
            with suppress(Exception):
                self._put(key[:256], _safe({key: value})[key[:256]])
        return self

    def input(self, value):
        return self.set_attribute("gen_ai.tool.call.arguments" if self.kind == "tool" else "input.value", value)

    def output(self, value):
        return self.set_attribute("gen_ai.tool.call.result" if self.kind == "tool" else "output.value", value)

    def usage(self, *, input_tokens=None, output_tokens=None, cache_read=None,
              cache_write=None, reasoning=None, cost_usd=None):
        """Input includes cached tokens. Output includes reasoning tokens."""
        for key, count in (("input_tokens", input_tokens), ("output_tokens", output_tokens),
                           ("cache_read.input_tokens", cache_read), ("cache_write.input_tokens", cache_write),
                           ("reasoning.output_tokens", reasoning)):
            if type(count) is int and 0 <= count < (1 << 63):
                self._put("gen_ai.usage." + key, count)
        if type(cost_usd) in (int, float) and 0 <= cost_usd < 1e15:
            self._put("gen_ai.usage.cost", float(cost_usd))
        return self

    def error(self, exc, *, code=None):
        """Mark a failure. An optional safe code can accompany the exception type."""
        self.failed = type(exc).__name__ if isinstance(exc, BaseException) else "Error"
        if isinstance(exc, str) and exc in _ERROR_CODES:
            self.failed = exc
        self._put("error.type", self.failed)
        with suppress(Exception):
            detail = _error_summary(exc)
            if isinstance(code, str) and code in _ERROR_CODES:
                self._put("qulight.error.code", code)
                detail = detail or _error_summary(code)
            if detail:
                self._put("qulight.error.summary", detail)

    def finish(self, error=None):
        if self.done or not self.recording or self.ex is not _active:
            return
        self.done = True
        try:
            if error is not None:
                self.error(error)
            data = {"traceId": self.trace_id, "spanId": self.span_id, "name": self.name,
                    "kind": 3 if self.kind in ("model", "llm") else 1,
                    "startTimeUnixNano": str(self.start),
                    "endTimeUnixNano": str(self.start + time.perf_counter_ns() - self.ticks),
                    "status": {"code": 2, "message": self.failed} if self.failed else {"code": 1}}
            if self.parent_id:
                data["parentSpanId"] = self.parent_id
            if self.events:
                data["events"] = self.events
            data["attributes"] = [_attribute(k, v) for k, v in self.attrs.items()]
            payload = _json(data).encode("utf-8", "replace")
            if len(payload) > _MAX_SPAN:
                data["attributes"] = [a for a in data["attributes"] if len(_json(a)) < 1024]
                data["attributes"].append(_attribute("qulight.content_truncated", True))
                payload = _json(data).encode("utf-8", "replace")
            self.ex.submit(payload)
        except Exception as exc:
            with self.ex.condition:
                self.ex.dropped += 1
                self.ex.last_error = type(exc).__name__

    def __enter__(self):
        self.token = _current.set(self)
        return self

    def __exit__(self, typ, value, tb):
        _current.reset(self.token)
        self.finish(value)

    async def __aenter__(self):
        return self.__enter__()

    async def __aexit__(self, *args):
        self.__exit__(*args)


class ASGI:
    """Optional request grouping for ASGI apps, including FastAPI and Starlette.

    Only the route template and status are collected. No headers, URL or body.
    An incoming parent is accepted only with trust_parent=True.
    """
    def __init__(self, app, *, name="request", trust_parent=False):
        self.app, self.name, self.trust_parent = app, name, trust_parent

    async def __call__(self, scope, receive, send):
        if scope["type"] != "http" or _active is None or _muted.get():
            return await self.app(scope, receive, send)
        parent = None
        if self.trust_parent:
            with suppress(Exception):
                parent = next(v.decode("ascii") for k, v in scope.get("headers", ())
                              if k == b"traceparent" and len(v) == 55)
        with span(self.name, kind="http", parent=parent) as request:
            async def forward(message):
                if message["type"] == "http.response.start":
                    status = message.get("status")
                    if type(status) is int:
                        request._put("http.response.status_code", status)
                        if status >= 500:
                            request.error("http")
                await send(message)
            try:
                return await self.app(scope, receive, forward)
            finally:
                with suppress(Exception):
                    path = getattr(scope.get("route"), "path", None)
                    if isinstance(path, str):
                        request._put("http.route", path[:256])


class _GeneratorContext:
    """A generator can suspend inside a nested span or a suppression block."""

    def __init__(self, root):
        self.current, self.muted = root, _muted.get()

    def resume(self):
        self.outer = _current.set(self.current)
        self.suppression = _muted.set(self.muted)

    def suspend(self):
        self.current, self.muted = _current.get(), _muted.get()
        _current.reset(self.outer)
        _muted.reset(self.suppression)
        self.outer = self.suppression = None


def trace(fn=None, *, name=None, kind="agent", capture=True):
    """Trace a sync or async function. Use capture=False to skip its arguments and result."""
    def decorate(func):
        label = name or func.__name__
        signature = inspect.signature(func)

        def begin(args, kwargs):
            span_name = label
            if callable(label):
                with suppress(Exception):
                    span_name = label(*args, **kwargs)
            s = span(span_name, kind=kind)
            if s.capture and capture:
                try:
                    fields = signature.bind_partial(*args, **kwargs).arguments
                    fields.pop("self", None)
                    fields.pop("cls", None)
                    s.input(fields)
                except Exception:
                    pass
            return s

        @functools.wraps(func)
        def sync(*args, **kwargs):
            if _active is None or _muted.get():
                return func(*args, **kwargs)
            with begin(args, kwargs) as s:
                result = func(*args, **kwargs)
                if capture:
                    s.output(result)
                return result

        @functools.wraps(func)
        async def asynchronous(*args, **kwargs):
            if _active is None or _muted.get():
                return await func(*args, **kwargs)
            with begin(args, kwargs) as s:
                result = await func(*args, **kwargs)
                if capture:
                    s.output(result)
                return result

        # Restore the caller's context at every yield, even on send/throw/close.
        @functools.wraps(func)
        def generate(*args, **kwargs):
            source = func(*args, **kwargs)
            if _active is None or _muted.get():
                return (yield from source)
            s = begin(args, kwargs)
            scope = _GeneratorContext(s)
            step, value = source.send, None
            while True:
                scope.resume()
                try:
                    item = step(value)
                except StopIteration as end:
                    if capture:
                        s.output(end.value)
                    s.finish()
                    return end.value
                except BaseException as exc:
                    s.finish(exc)
                    raise
                finally:
                    scope.suspend()
                try:
                    value = yield item
                    step = source.send
                except GeneratorExit:
                    scope.resume()
                    try:
                        source.close()
                    finally:
                        scope.suspend()
                        s.finish()
                    raise
                except BaseException as exc:
                    step, value = source.throw, exc

        @functools.wraps(func)
        async def generate_async(*args, **kwargs):
            source = func(*args, **kwargs)
            s = begin(args, kwargs)
            scope = _GeneratorContext(s)
            step, value = source.asend, None
            while True:
                scope.resume()
                try:
                    item = await step(value)
                except StopAsyncIteration:
                    s.finish()
                    return
                except BaseException as exc:
                    s.finish(exc)
                    raise
                finally:
                    scope.suspend()
                try:
                    value = yield item
                    step = source.asend
                except GeneratorExit:
                    scope.resume()
                    try:
                        await source.aclose()
                    finally:
                        scope.suspend()
                        s.finish()
                    raise
                except BaseException as exc:
                    step, value = source.athrow, exc

        if inspect.isgeneratorfunction(func):
            return generate
        if inspect.isasyncgenfunction(func):
            return generate_async
        return asynchronous if inspect.iscoroutinefunction(func) else sync

    return decorate(fn) if fn is not None else decorate


def tool(fn=None, *, name=None, capture=True):
    """Trace a function as an executed tool, including nested model calls."""
    return trace(fn, name=name, kind="tool", capture=capture)


def _get(obj, key, default=None):
    return obj.get(key, default) if isinstance(obj, dict) else getattr(obj, key, default)


def _select(obj, *fields):
    return {k: v for k in fields if (v := _get(obj, k)) is not None}


def _public_part(obj):
    return (not _get(obj, "thought") and _get(obj, "type") not in
            ("reasoning", "thinking", "redacted_thinking", "redacted-thinking", "reasoning_content"))


def _messages(items, default_role):
    if isinstance(items, str):
        return [{"role": default_role, "content": _safe(items)}]
    if not isinstance(items, (tuple, list)):
        return []
    messages = []
    budget = [_MAX_TEXT, 1200]
    for item in items:
        if min(budget) <= 0:
            break
        if not _public_part(item):
            continue
        typ = _get(item, "type")
        if typ in ("function_call", "function_call_output"):
            part = _select(item, "type", "call_id", "name", "arguments", "output")
            msg = {"role": "tool" if typ.endswith("_output") else "assistant", "parts": [part]}
        elif typ in ("text", "tool_use", "tool_result", "output_text", "input_text"):
            msg = {"role": default_role, "parts": [_select(item, "type", "text", "name",
                   "id", "input", "tool_use_id", "content")]}
        else:
            msg = _select(item, "role", "tool_call_id", "name")
            msg.setdefault("role", default_role)
            content = _get(item, "content")
            if isinstance(content, str):
                msg["content"] = content
            elif isinstance(content, (list, tuple)):
                msg["parts"] = [_select(p, "type", "text", "id", "name", "input", "tool_use_id", "content")
                                for p in content[:128] if _public_part(p)]
            calls = _get(item, "tool_calls")
            if isinstance(calls, (list, tuple)):
                msg["tool_calls"] = [{"id": _get(c, "id"), "type": "function",
                                      "function": _select(_get(c, "function"), "name", "arguments")}
                                     for c in calls[:64]]
        if len(msg) > 1:
            messages.append(_safe(msg, budget))
        else:
            budget[1] -= 1
    return messages


class _Call:
    """One logical SDK operation, across SDK retries and streamed chunks."""

    def __init__(self, provider, operation, body):
        self.provider = provider
        self.s = span(provider + "." + operation, kind="llm", model=body.get("model"), provider=provider)
        self.text, self.calls, self.size, self.counts = [], {}, 0, {}
        self.first = True
        effort = body.get("reasoning_effort") or _get(body.get("reasoning"), "effort")
        if effort in ("none", "minimal", "low", "medium", "high", "xhigh", "max"):
            self.s._put("gen_ai.request.reasoning_effort", effort)
        choice = body.get("tool_choice")
        if type(choice) is dict:
            choice = choice.get("type")
        if choice in ("none", "auto", "any", "required", "function", "tool", "allowed_tools"):
            self.s._put("gen_ai.request.tool_choice", choice)
        if operation == "embeddings":
            self.s._put("gen_ai.operation.name", "embeddings")
        if self.s.capture and len(body) > 1:
            self.capture_request(body)

    def capture_request(self, body):
        if self.s.capture:
            system = body.get("instructions", body.get("system"))
            if system:
                self.s.set_attribute("gen_ai.system_instructions", system)
            messages = _messages(body.get("messages", body.get("input", body.get("prompt"))), "user")
            if messages:
                self.s._put("gen_ai.input.messages", messages)
            if body.get("tools"):
                self.s.set_attribute("gen_ai.tool.definitions", body["tools"])

    def details(self, obj):
        s = self.s
        model = _get(obj, "model")
        if isinstance(model, str):
            s._put("gen_ai.response.model", model)
        rid = _get(obj, "id")
        if self.s.capture and _valid_label(rid):
            s._put("gen_ai.response.id", rid)
        reason = _get(obj, "stop_reason") or _get(_get(obj, "incomplete_details"), "reason")
        if not reason and _get(obj, "status") in ("completed", "incomplete", "failed", "cancelled"):
            reason = _get(obj, "status")
        if reason:
            s._put("gen_ai.response.finish_reasons", [reason])
        usage = _get(obj, "usage")
        if usage is None:
            return
        inputs = _get(usage, "input_tokens_details") or _get(usage, "prompt_tokens_details")
        outputs = _get(usage, "output_tokens_details") or _get(usage, "completion_tokens_details")
        values = {
            "input_tokens": _get(usage, "input_tokens", _get(usage, "prompt_tokens")),
            "output_tokens": _get(usage, "output_tokens", _get(usage, "completion_tokens")),
            "cache_read": _get(usage, "cache_read_input_tokens", _get(inputs, "cached_tokens")),
            "cache_write": _get(usage, "cache_creation_input_tokens"),
            "reasoning": _get(outputs, "reasoning_tokens"),
        }
        self.counts.update({k: v for k, v in values.items() if type(v) is int})
        counts = self.counts.copy()
        if self.provider in ("anthropic", "bedrock") and "input_tokens" in counts:
            counts["input_tokens"] += counts.get("cache_read", 0) + counts.get("cache_write", 0)
        s.usage(**counts)

    def result(self, response):
        self.details(response)
        if _get(response, "status") in ("failed", "cancelled", "incomplete"):
            self.s.error("provider")
        choices = _get(response, "choices")
        out = _get(response, "output") or _get(response, "content")
        if choices:
            reasons = [_get(c, "finish_reason") for c in choices[:64] if _get(c, "finish_reason")]
            if reasons:
                self.s._put("gen_ai.response.finish_reasons", reasons)
            if self.s.capture:
                out = [_get(c, "message") or {"content": _get(c, "text")} for c in choices[:64]]
        if self.s.capture and out:
            messages = _messages(out, "assistant")
            if messages:
                self.s._put("gen_ai.output.messages", messages)

    def add(self, dest, fragment):
        if isinstance(fragment, str) and fragment and self.size < _MAX_TEXT:
            text = fragment[:_MAX_TEXT-self.size]
            if len(text) < len(fragment):
                self.s._put("qulight.content_truncated", True)
            dest.append(text)
            self.size += len(text)
        elif isinstance(fragment, str) and fragment:
            self.s._put("qulight.content_truncated", True)

    def tool_delta(self, index, call, function):
        if type(index) is not int or not 0 <= index < 64:
            return
        entry = self.calls.setdefault(index, {"id": [], "name": [], "arguments": []})
        self.add(entry["id"], _get(call, "id"))
        self.add(entry["name"], _get(function, "name"))
        self.add(entry["arguments"], _get(function, "arguments", _get(function, "partial_json")))

    def event(self, event):
        if self.first:
            self.first = False
            self.s._put("gen_ai.response.time_to_first_chunk", (time.perf_counter_ns() - self.s.ticks) / 1e9)
        typ = _get(event, "type")
        if typ in ("response.completed", "response.failed", "response.incomplete"):
            self.result(_get(event, "response"))
            if typ != "response.completed":
                self.s.error("provider")
            return
        if typ == "error":
            self.s.error("provider")
        if typ == "message_start":
            self.details(_get(event, "message"))
        self.details(event)
        delta = _get(event, "delta")
        if typ == "message_delta":
            self.details(delta)
        choices = _get(event, "choices")
        if choices:
            c = choices[0]
            if _get(c, "finish_reason"):
                self.s._put("gen_ai.response.finish_reasons", [_get(c, "finish_reason")])
            if self.s.capture:
                delta = _get(c, "delta")
                self.add(self.text, _get(delta, "content") or _get(c, "text"))
                for call in _get(delta, "tool_calls") or ():
                    self.tool_delta(_get(call, "index", 0), call, _get(call, "function"))
        if not self.s.capture:
            return
        if typ == "response.output_text.delta":
            self.add(self.text, delta)
        elif typ == "content_block_start":
            block = _get(event, "content_block")
            if _get(block, "type") == "tool_use":
                self.tool_delta(_get(event, "index"), block, block)
        elif typ == "content_block_delta":
            self.add(self.text, _get(delta, "text"))
            if _get(delta, "partial_json"):
                self.tool_delta(_get(event, "index"), None, delta)

    def finish(self, error=None, *, early=False):
        if self.s.done:
            return
        with suppress(Exception):
            if early:
                self.s._put("qulight.stream_closed_early", True)
            if (self.text or self.calls) and "gen_ai.output.messages" not in self.s.attrs:
                message = {"role": "assistant", "content": "".join(self.text)}
                if self.calls:
                    message["tool_calls"] = [
                        {"id": "".join(c["id"]), "type": "function",
                         "function": {"name": "".join(c["name"]), "arguments": "".join(c["arguments"])}}
                        for c in self.calls.values()]
                self.s._put("gen_ai.output.messages", _safe([message]))
        self.s.finish(error)

    def sync_items(self, source):
        try:
            for item in source:
                with suppress(Exception):
                    self.event(item)
                yield item
        except GeneratorExit:
            self.finish(early=True)
            raise
        except BaseException as exc:
            self.finish(exc)
            raise
        finally:
            self.finish()

    async def async_items(self, source):
        try:
            async for item in source:
                with suppress(Exception):
                    self.event(item)
                yield item
        except GeneratorExit:
            self.finish(early=True)
            raise
        except BaseException as exc:
            self.finish(exc)
            raise
        finally:
            self.finish()

    def receive(self, result, streaming, asynchronous):
        try:
            if streaming and hasattr(result, "_iterator"):
                # Retain the SDK stream object, context manager and helper methods.
                source = result._iterator
                result._iterator = self.async_items(source) if asynchronous else self.sync_items(source)
                original = type(result).close
                ref = weakref.ref(result)
                if asynchronous:
                    async def close(*args, **kwargs):
                        try:
                            return await original(ref(), *args, **kwargs)
                        finally:
                            self.finish(early=True)
                else:
                    def close(*args, **kwargs):
                        try:
                            return original(ref(), *args, **kwargs)
                        finally:
                            self.finish(early=True)
                result.close = close
                return
            self.result(result)
        except Exception:
            self.s._put("qulight.capture_incomplete", True)
        self.finish()


def _client_host(client):
    base = _get(client, "base_url")
    host = urlsplit(base).hostname if isinstance(base, str) else _get(base, "host")
    if _valid_label(host):
        return host.lower().rstrip(".")
    return None


def _host_provider(host, default, overrides):
    if not host:
        return default
    if host in overrides:
        return overrides[host]
    if host.endswith((".openai.azure.com", ".services.ai.azure.com", ".cognitiveservices.azure.com")):
        return "azure.ai.openai"
    if host.endswith((".amazonaws.com", ".amazonaws.com.cn", ".api.aws")) and any(
            label in ("bedrock", "bedrock-runtime", "bedrock-mantle", "bedrock-runtime-fips")
            for label in host.split(".")):
        return "aws.bedrock"
    return default


_retry_call = contextvars.ContextVar("qulight_retry", default=None)


def _retry_wrapper(fn, token):
    @functools.wraps(fn)
    def calculate(client, *args, **kwargs):
        delay = fn(client, *args, **kwargs)
        current = _retry_call.get()
        if token and current and current[0] is client:
            with suppress(Exception):
                s = current[1]
                if s.events is None:
                    s.events = []
                if len(s.events) < 32 and type(delay) in (int, float) and math.isfinite(delay):
                    s.events.append({"name": "gen_ai.client.retry", "timeUnixNano": str(time.time_ns()),
                                     "attributes": [_attribute("retry.number", len(s.events) + 1),
                                                    _attribute("retry.delay_ms", round(delay * 1000))]})
        return delay
    return calculate


def _begin(provider, client, args, kwargs):
    if _model.get() or _active is None or _active.rate == 0 or _muted.get():
        return None
    with suppress(Exception):
        if provider == "openai":
            if any(cls.__name__ in ("AzureOpenAI", "AsyncAzureOpenAI") for cls in type(client).__mro__):
                provider = "azure.ai.openai"
            elif "openai" not in _active.providers:
                return None
        options = args[1] if len(args) > 1 else kwargs.get("options")
        path = _get(options, "url", "").split("?", 1)[0].rstrip("/")
        body = _get(options, "json_data")
        if not isinstance(body, dict) or _get(options, "method", "").lower() != "post":
            return None
        for suffix, name in (("/chat/completions", "chat"), ("/responses", "response"),
                             ("/messages", "messages"), ("/completions", "completion"),
                             ("/embeddings", "embeddings")):
            if path.endswith(suffix):
                host = _client_host(client)
                call = _Call(provider, name, body)
                actual = _host_provider(host, provider, _active.overrides)
                call.s._put("gen_ai.provider.name", actual)
                call.s._put("server.address", host)
                if actual != provider:
                    call.s._put("qulight.client.sdk", provider)
                    call.s.name = actual + "." + name
                return call if call.s.recording else None
    return None


def _wrap(request, provider, asynchronous, token):
    @functools.wraps(request)
    def sync(client, *args, **kwargs):
        call = _begin(provider, client, args, kwargs) if token else None
        state = _retry_call.set((client, call.s)) if call else None
        try:
            result = request(client, *args, **kwargs)
        except BaseException as exc:
            if call:
                call.finish(exc)
            raise
        finally:
            if state is not None:
                _retry_call.reset(state)
        if call:
            call.receive(result, kwargs.get("stream"), False)
        return result

    @functools.wraps(request)
    async def async_request(client, *args, **kwargs):
        call = _begin(provider, client, args, kwargs) if token else None
        state = _retry_call.set((client, call.s)) if call else None
        try:
            result = await request(client, *args, **kwargs)
        except BaseException as exc:
            if call:
                call.finish(exc)
            raise
        finally:
            if state is not None:
                _retry_call.reset(state)
        if call:
            call.receive(result, kwargs.get("stream"), True)
        return result

    return async_request if asynchronous else sync


def _patch(provider, ex, module):
    for name, is_async in (("SyncAPIClient", False), ("AsyncAPIClient", True)):
        try:
            cls = getattr(module, name)
            _replace(cls, "request", lambda fn, token: _wrap(fn, provider, is_async, token))
            _replace(cls, "_calculate_retry_timeout", _retry_wrapper)
            label = provider + ("-async" if is_async else "-sync")
            if label not in ex.patched:
                ex.patched.append(label)
        except Exception:
            ex.last_error = provider + ": unsupported SDK"


# Model adapters normalize only known fields. Never inspect transport headers,
# credentials, image bytes, hidden reasoning, or consume user input iterators.
_model = contextvars.ContextVar("qulight_model", default=False)


def _list(value):
    return value[:128] if isinstance(value, (tuple, list)) else ()


def _field(obj, *names):
    for key in names:
        v = _get(obj, key)
        if v is not None:
            return v


def _parts(value):
    """Gemini and Converse text and function blocks, including typed SDK objects."""
    if isinstance(value, str):
        return [value]
    if value is None:
        return []
    return _list(value) if isinstance(value, (tuple, list)) else [value]


def _part_message(role, parts):
    text, calls = [], []
    for item in _parts(parts):
        if not _public_part(item):
            continue
        value = item if isinstance(item, str) else _get(item, "text")
        if isinstance(value, str):
            text.append(value[:_MAX_TEXT])
        tool = _field(item, "function_call", "functionCall", "toolUse")
        if tool:
            calls.append({"id": _field(tool, "id", "toolUseId"),
                          "function": {"name": _get(tool, "name"),
                                       "arguments": _json(_safe(_field(tool, "args", "input")))}})
    msg = {"role": role, "content": "".join(text)[:_MAX_TEXT]}
    if calls:
        msg["tool_calls"] = calls
    return msg


def _dialog(value):
    result = []
    for entry in _parts(value):
        role = _get(entry, "role", "user")
        parts = _field(entry, "parts", "content")
        plain = []
        for part in _parts(parts if parts is not None else entry):
            reply = _field(part, "function_response", "functionResponse", "toolResult")
            if reply and _public_part(part):
                result.append({"role": "tool", "tool_call_id": _field(reply, "id", "toolUseId"),
                               "name": _get(reply, "name"),
                               "content": _json(_safe(_field(reply, "response", "content")))})
            else:
                plain.append(part)
        if plain:
            result.append(_part_message("assistant" if role == "model" else role, plain))
    return result


def _chat_message(obj):
    if isinstance(obj, str):
        return {"role": "user", "content": obj}
    if isinstance(obj, tuple) and len(obj) == 2:
        return {"role": obj[0], "content": obj[1]}
    role = _field(obj, "role", "type")
    msg = {"role": {"human": "user", "ai": "assistant"}.get(role, role or "user"),
           "content": _get(obj, "content"), "tool_call_id": _get(obj, "tool_call_id")}
    tools = []
    for tool in _list(_get(obj, "tool_calls")):
        fn = _get(tool, "function", tool)
        args = _field(fn, "arguments", "args")
        tools.append({"id": _get(tool, "id"), "function": {
            "name": _get(fn, "name"), "arguments": args if isinstance(args, str) else _json(_safe(args))}})
    if tools:
        msg["tool_calls"] = tools
    return msg


def _json_body(data):
    if type(data) in (str, bytes, bytearray) and len(data) <= _MAX_SPAN:
        with suppress(ValueError, RecursionError):
            obj = json.loads(data)
            if isinstance(obj, dict):
                return obj
    return {}


def _request_fields(provider, method, args):
    body = {}
    if provider == "gemini":
        body["messages"] = _dialog(_field(args, "contents", "content"))
        config = args.get("config")
        system = _field(config, "system_instruction", "systemInstruction")
        if system:
            body["system"] = _dialog(system)
        definitions = []
        for tool in _list(_get(config, "tools")):
            for declaration in _list(_field(tool, "function_declarations", "functionDeclarations")):
                definitions.append(_select(declaration, "name", "description", "parameters"))
        body["tools"] = definitions
    elif provider == "bedrock":
        request = _json_body(args.get("body")) if method.startswith("Invoke") else args
        body["messages"] = _dialog(request.get("messages"))
        if not body["messages"]:
            body["messages"] = _field(request, "prompt", "inputText")
        body["system"] = request.get("system")
        body["tools"] = [_get(t, "toolSpec", t) for t in _list(
            _get(request.get("toolConfig"), "tools", request.get("tools")))]
    elif provider in ("ollama", "langchain"):
        messages = _field(args, "messages", "input", "prompt")
        if provider == "langchain":
            messages = _field(messages, "messages", "text") or messages
        body["messages"] = [_chat_message(x) for x in _parts(messages)]
        body["system"] = args.get("system")
        body["tools"] = args.get("tools")
    else:
        body.update(_select(args, "messages", "input", "prompt", "tools"))
    return body


class _ProviderCall(_Call):
    def __init__(self, provider, operation, body):
        super().__init__(provider, operation, body)
        self.raw = bytearray()
        self.tool_index = 0

    def _usage(self, usage, names, *, extra=()):
        if not usage:
            return
        found = False
        for key, field in zip(("input_tokens", "output_tokens", "cache_read", "cache_write",
                               "reasoning"), names):
            n = _get(usage, field)
            if type(n) is int and n >= 0:
                self.counts[key] = n
                found = True
        if not found:
            return
        counts = self.counts.copy()
        for key, field in extra:
            if field in counts:
                counts[key] = counts.get(key, 0) + counts[field]
        self.s.usage(**counts)

    def chunk(self, item, streamed=True):
        if not self.s.recording or self.s.done or self.s.ex is not _active:
            return
        try:
            if streamed and self.first:
                self.first = False
                self.s._put("gen_ai.response.time_to_first_chunk",
                            (time.perf_counter_ns() - self.s.ticks) / 1e9)
            self._decode(item, streamed)
        except Exception:
            self.s._put("qulight.capture_incomplete", True)

    def _message(self, msg):
        text = msg.get("content")
        if isinstance(text, (list, tuple)):
            for part in _list(text):
                if _public_part(part):
                    self.add(self.text, part if isinstance(part, str) else _get(part, "text"))
        else:
            self.add(self.text, text)
        for call in _list(msg.get("tool_calls")):
            self.tool_delta(self.tool_index, call, _get(call, "function"))
            self.tool_index += 1

    def _decode(self, item, streamed):
        reason = None
        if self.provider == "gemini":
            self._usage(_get(item, "usage_metadata"), ("prompt_token_count", "candidates_token_count",
                        "cached_content_token_count", "", "thoughts_token_count"),
                        extra=(("output_tokens", "reasoning"),))
            candidates = _get(item, "candidates")
            if candidates:
                c = candidates[0]
                reason = _get(c, "finish_reason")
                if self.s.capture:
                    self._message(_part_message("assistant", _get(_get(c, "content"), "parts")))
        elif self.provider == "ollama":
            self._usage(item, ("prompt_eval_count", "eval_count"))
            reason = _get(item, "done_reason")
            if self.s.capture:
                self.add(self.text, _get(item, "response"))
                if _get(item, "message"):
                    self._message(_chat_message(_get(item, "message")))
        elif self.provider == "langchain":
            usage = _get(item, "usage_metadata")
            self._usage(usage, ("input_tokens", "output_tokens"))
            self.s.usage(cache_read=_get(_get(usage, "input_token_details"), "cache_read"),
                         reasoning=_get(_get(usage, "output_token_details"), "reasoning"))
            meta = _get(item, "response_metadata")
            reason = _field(meta, "finish_reason", "stop_reason")
            model = _field(meta, "model_name", "model")
            if isinstance(model, str):
                self.s._put("gen_ai.response.model", model)
            if self.s.capture:
                chunks = _get(item, "tool_call_chunks")
                if chunks:
                    self.add(self.text, _get(item, "content"))
                    for tc in _list(chunks):
                        self.tool_delta(_get(tc, "index") or 0, tc,
                                        {"name": _get(tc, "name"), "arguments": _get(tc, "args")})
                else:
                    self._message(_chat_message(item))
        elif self.provider == "bedrock":
            reason = self._bedrock(item, streamed)
        elif streamed:
            self.event(item)
            if self.provider == "litellm" and not _get(item, "usage"):
                # Some LiteLLM versions move provider counts off the final chunk.
                usage = _get(_get(item, "_hidden_params"), "usage")
                if usage:
                    self.details({"usage": usage})
        else:
            self.result(item)
        if reason:
            self.s._put("gen_ai.response.finish_reasons", [str(_get(reason, "value", reason))[:100]])

    def _bedrock(self, item, streamed):
        if "chunk" in item:
            item = _json_body(item["chunk"].get("bytes"))
        if any(k.endswith("Exception") for k in item):
            self.s.error("provider")
        meta = item.get("metadata") or item
        usage = meta.get("usage")
        if (usage and "input_tokens" in usage) or ("type" in item and "message" in item):
            if streamed:
                self.event(item)
            else:
                self.result(item)
        elif item.get("type") in ("message_delta", "content_block_delta", "content_block_start"):
            self.event(item)
        else:
            self._usage(usage, ("inputTokens", "outputTokens", "cacheReadInputTokens",
                                "cacheWriteInputTokens"), extra=(("input_tokens", "cache_read"),
                                                                  ("input_tokens", "cache_write")))
        self._usage(item.get("amazon-bedrock-invocationMetrics"), ("inputTokenCount", "outputTokenCount"))
        self._usage(item, ("prompt_token_count", "generation_token_count"))
        if self.s.capture:
            message = _get(item.get("output"), "message")
            if message:
                self._message(_part_message("assistant", message.get("content")))
            if item.get("generation"):
                self.add(self.text, item["generation"])
            start = item.get("contentBlockStart", {})
            tool = _get(start.get("start"), "toolUse")
            if tool:
                self.tool_delta(start.get("contentBlockIndex"), {"id": tool.get("toolUseId")}, tool)
            block = item.get("contentBlockDelta", {})
            delta = block.get("delta", {})
            self.add(self.text, delta.get("text"))
            if "toolUse" in delta:
                self.tool_delta(block.get("contentBlockIndex"), None,
                                {"arguments": delta["toolUse"].get("input")})
        return item.get("stopReason") or _get(item.get("messageStop"), "stopReason")


# Isolate model wrappers so a framework calling another instrumented SDK owns
# exactly one operation. Reset before returning each chunk to the application.
class _ObservedStream:
    """Preserve close-before-first-read and release the context between chunks."""

    def __init__(self, call, source):
        self.call, self.source = call, source

    def __getattr__(self, key):
        return getattr(self.source, key)

    def __iter__(self):
        return self

    def __next__(self):
        return self._step(next, self.source)

    def send(self, value):
        return self._step(self.source.send, value)

    def throw(self, *args):
        return self._step(self.source.throw, *args)

    def _step(self, fn, *args):
        token = _model.set(True)
        try:
            item = fn(*args)
        except StopIteration:
            self.call.finish()
            raise
        except BaseException as exc:
            self.call.finish(exc)
            raise
        finally:
            _model.reset(token)
        self.call.chunk(item)
        return item

    def close(self):
        try:
            if hasattr(self.source, "close"):
                return self.source.close()
        finally:
            self.call.finish(early=True)


class _ObservedAsyncStream:
    def __init__(self, call, source):
        self.call, self.source = call, source

    def __getattr__(self, key):
        return getattr(self.source, key)

    def __aiter__(self):
        return self

    async def __anext__(self):
        return await self._step(self.source.__anext__)

    async def asend(self, value):
        return await self._step(self.source.asend, value)

    async def athrow(self, *args):
        return await self._step(self.source.athrow, *args)

    async def _step(self, fn, *args):
        token = _model.set(True)
        try:
            item = await fn(*args)
        except StopAsyncIteration:
            self.call.finish()
            raise
        except BaseException as exc:
            self.call.finish(exc)
            raise
        finally:
            _model.reset(token)
        self.call.chunk(item)
        return item

    async def aclose(self):
        try:
            if hasattr(self.source, "aclose"):
                return await self.source.aclose()
        finally:
            self.call.finish(early=True)


def _observe_body(body, call):
    """Observe bytes on the actual response instance, including with-body reads.

    No read ahead. Never patch the HTTP client's shared class or connection.
    """
    raw = getattr(body, "_raw_stream", body)
    expected = getattr(body, "_content_length", None)
    count = 0
    reading = False

    def wrap(fn, method):
        @functools.wraps(fn)
        def read(*args, **kw):
            nonlocal count, reading
            if reading or call.s.done or call.s.ex is not _active:
                return fn(*args, **kw)
            reading = True
            try:
                result = fn(*args, **kw)
            except BaseException as exc:
                call.finish(exc)
                raise
            finally:
                reading = False
            try:
                if method == "close":
                    call.finish(early=True)
                    call.raw.clear()
                    return result
                arg = args[0] if args else kw.get("amt", kw.get("b"))
                if method == "readinto":
                    buf = memoryview(arg).cast("B")
                    part, eof = buf[:result], not result and len(buf) > 0
                else:
                    part, eof = result, arg is None or arg == -1 or not result and arg != 0
                count += len(part)
                if count <= _MAX_SPAN:
                    call.raw.extend(part)
                else:
                    call.s._put("qulight.content_truncated", True)
                    call.raw.clear()
                if eof or str(count) == str(expected):
                    call.chunk(_json_body(call.raw), False)
                    call.raw.clear()
                    call.finish()
            except Exception:
                call.s._put("qulight.capture_incomplete", True)
                call.finish()
            return result
        return read

    for method in ("read", "readinto", "close"):
        fn = getattr(raw, method, None)
        if fn is not None:
            setattr(raw, method, wrap(fn, method))


def _replace(owner, name, factory):
    """Only undo methods still owned by this installation."""
    previous = getattr(owner, name, None)
    if previous is None or any(o is owner and n == name for o, n, *_ in _patches):
        return
    token = [True]
    inherited = name not in vars(owner)
    wrapper = factory(previous, token)
    setattr(owner, name, wrapper)
    _patches.append((owner, name, previous, wrapper, token, inherited))


def _stream_hook(method):
    # Preserve SDK stream classes, close methods and context managers.
    def build(original, token):
        @functools.wraps(original)
        def sync(obj, *a, **kw):
            call = getattr(obj, "_qulight_observer", None) if token else None
            if not call or call.s.done or _model.get() or call.s.ex is not _active:
                return original(obj, *a, **kw)
            t = _model.set(True)
            try:
                value = original(obj, *a, **kw)
            except StopIteration:
                call.finish()
                raise
            except BaseException as exc:
                call.finish(exc)
                raise
            finally:
                _model.reset(t)
            if method == "__iter__":
                return _ObservedStream(call, value)
            if method == "close":
                call.finish(early=True)
            else:
                call.chunk(value)
            return value

        @functools.wraps(original)
        async def asynchronous(obj, *a, **kw):
            call = getattr(obj, "_qulight_observer", None) if token else None
            if not call or call.s.done or _model.get() or call.s.ex is not _active:
                return await original(obj, *a, **kw)
            t = _model.set(True)
            try:
                value = await original(obj, *a, **kw)
            except StopAsyncIteration:
                call.finish()
                raise
            except BaseException as exc:
                call.finish(exc)
                raise
            finally:
                _model.reset(t)
            if method == "aclose":
                call.finish(early=True)
            else:
                call.chunk(value)
            return value
        return asynchronous if method in ("__anext__", "aclose") else sync
    return build


def _watch_stream(obj, call, methods):
    with _lock:
        if call.s.ex is not _active:
            return
        for name in methods:
            _replace(type(obj), name, _stream_hook(name))
        obj._qulight_observer = call


def _receive(call, value, method):
    try:
        if call.provider == "bedrock":
            if not call.s.recording:
                return value
            if method in ("ConverseStream", "InvokeModelWithResponseStream"):
                _watch_stream(value.get("stream", value.get("body")), call, ("__iter__", "close"))
                return value
            if method == "InvokeModel":
                _observe_body(value["body"], call)
                return value
        if call.provider == "litellm" and hasattr(value, "__next__"):
            _watch_stream(value, call, ("__next__", "__anext__", "close", "aclose"))
            return value
        if hasattr(value, "__anext__"):
            return _ObservedAsyncStream(call, value)
        if hasattr(value, "__next__"):
            return _ObservedStream(call, value)
        call.chunk(value, False)
    except Exception:
        call.s._put("qulight.capture_incomplete", True)
    call.finish()
    return value


def _adapter(provider, method):
    def build(fn, token):
        signature = inspect.signature(fn)

        def prepare(args, kwargs):
            ex = _active
            if not token or ex is None or not ex.rate or _muted.get() or _model.get():
                return None
            with suppress(Exception):
                obj = args[0] if args else None
                if provider == "bedrock":
                    op = args[1] if len(args) > 1 else kwargs.get("operation_name")
                    if op not in ("Converse", "ConverseStream", "InvokeModel",
                                  "InvokeModelWithResponseStream"):
                        return None
                    if obj.meta.service_model.service_name != "bedrock-runtime":
                        return None
                    params = args[2] if len(args) > 2 else kwargs["api_params"]
                else:
                    op = method
                    params = signature.bind_partial(*args, **kwargs).arguments
                    if provider == "litellm":
                        params = dict(kwargs, **{k: v for k, v in params.items() if k not in kwargs})
                        if args:
                            params.setdefault("model", args[0])
                model = _field(params, "model", "modelId")
                if provider == "langchain":
                    model = _field(obj, "model_name", "model", "deployment_name")
                body = {"model": model if isinstance(model, str) else None}
                name = ("embeddings" if "embed" in op else "generate" if op.startswith("generate")
                        else "converse" if op.startswith("Converse") else "invoke" if op.startswith("Invoke")
                        else "chat")
                call = _ProviderCall(provider, name, body)
                if provider == "ollama":
                    with suppress(Exception):
                        host = obj._client.base_url.host
                        if host == "ollama.com" or host.endswith(".ollama.com"):
                            call.s._put("server.address", "ollama.com")
                if call.s.capture:
                    with suppress(Exception):
                        call.capture_request(_request_fields(provider, op, params))
                # Unsampled outer calls also own the sampling decision.
                return call, op
            return None

        @functools.wraps(fn)
        def sync(*args, **kwargs):
            pair = prepare(args, kwargs)
            if pair is None:
                return fn(*args, **kwargs)
            call, op = pair
            t = _model.set(True)
            try:
                result = fn(*args, **kwargs)
            except BaseException as exc:
                call.finish(exc)
                raise
            finally:
                _model.reset(t)
            return _receive(call, result, op)

        @functools.wraps(fn)
        async def asynchronous(*args, **kwargs):
            pair = prepare(args, kwargs)
            if pair is None:
                return await fn(*args, **kwargs)
            call, op = pair
            t = _model.set(True)
            try:
                result = await fn(*args, **kwargs)
            except BaseException as exc:
                call.finish(exc)
                raise
            finally:
                _model.reset(t)
            return _receive(call, result, op)

        return asynchronous if inspect.iscoroutinefunction(fn) or method in ("acompletion", "aembedding") else sync
    return build


def _framework(provider, kind):
    def build(fn, token):
        def start(obj, args, kw):
            name = provider
            with suppress(Exception):
                name = getattr(obj, "name", None) or provider
            s = span(name, kind=kind)
            if s.capture:
                s.input(args[0] if args else kw.get("tool_input"))
            return s

        if kind == "agent":
            # invoke and ainvoke drain stream and astream internally.
            def graph_name(obj, *args, **kwargs):
                return getattr(obj, "name", None) or provider

            traced = trace(fn, name=graph_name, capture=False)

            @functools.wraps(fn)
            def graph(*a, **kw):
                enabled = token and _active and not _muted.get()
                return (traced if enabled else fn)(*a, **kw)
            return graph

        @functools.wraps(fn)
        def tool_sync(obj, *a, **kw):
            if not token or _active is None or _muted.get():
                return fn(obj, *a, **kw)
            with start(obj, a, kw) as s:
                value = fn(obj, *a, **kw)
                if s.capture:
                    with suppress(Exception):
                        s.output(_get(value, "content", value))
                return value

        @functools.wraps(fn)
        async def tool_async(obj, *a, **kw):
            if not token or _active is None or _muted.get():
                return await fn(obj, *a, **kw)
            with start(obj, a, kw) as s:
                value = await fn(obj, *a, **kw)
                if s.capture:
                    with suppress(Exception):
                        s.output(_get(value, "content", value))
                return value

        return tool_async if inspect.iscoroutinefunction(fn) else tool_sync
    return build


# Only attach to imports the application performs, including imports after init.
_TARGETS = {
    "openai._base_client": ("openai",),
    "anthropic._base_client": ("anthropic",),
    "google.genai.models": ("gemini", ("Models", "AsyncModels"),
                            ("generate_content", "generate_content_stream", "embed_content")),
    "ollama._client": ("ollama", ("Client", "AsyncClient"), ("chat", "generate", "embed", "embeddings")),
    "botocore.client": ("bedrock", ("BaseClient",), ("_make_api_call",)),
    "litellm": ("litellm", (None,), ("completion", "acompletion", "embedding", "aembedding")),
    "langchain_core.language_models.chat_models": ("langchain", ("BaseChatModel",),
                                                   ("invoke", "ainvoke", "stream", "astream")),
    "langchain_core.tools.base": ("langchain", ("BaseTool",), ("run", "arun"), "tool"),
    "langgraph.pregel.main": ("langgraph", ("Pregel",), ("stream", "astream"), "agent"),
}
_PROVIDERS = tuple(dict.fromkeys(target[0] for target in _TARGETS.values())) + ("azure",)
_watcher = None


def _attach(module, target, ex):
    with _lock:
        if _active is not ex:
            return
        provider = target[0]
        try:
            if len(target) == 1:
                _patch(provider, ex, module)
                return
            before = len(_patches)
            for cls in target[1]:
                owner = getattr(module, cls) if cls else module
                for method in target[2]:
                    factory = _framework(provider, target[3]) if len(target) > 3 else _adapter(provider, method)
                    _replace(owner, method, factory)
                    if provider == "ollama" and cls == "Client":
                        package = sys.modules.get("ollama")
                        if inspect.ismethod(getattr(package, method, None)):
                            _replace(package, method, factory)
            if len(_patches) > before and provider not in ex.patched:
                ex.patched.append(provider)
        except Exception as exc:
            ex.last_error = provider + ": " + type(exc).__name__


class _Loader:
    def __init__(self, loader, target, ex):
        self.loader, self.target, self.ex = loader, target, ex

    def __getattr__(self, name):
        return getattr(self.loader, name)

    def exec_module(self, module):
        module.__spec__.loader = module.__loader__ = self.loader
        self.loader.exec_module(module)
        _attach(module, self.target, self.ex)


class _Watcher:
    def __init__(self, ex, targets):
        self.ex, self.targets = ex, targets

    def find_spec(self, fullname, path=None, target=None):
        entry = self.targets.get(fullname)
        if entry is None or self.ex is not _active:
            return None
        spec = importlib.machinery.PathFinder.find_spec(fullname, path, target)
        if spec and isinstance(spec.loader, importlib.machinery.SourceFileLoader):
            spec.loader = _Loader(spec.loader, entry, self.ex)
        return spec


def _install(ex):
    global _watcher
    wanted = set(ex.providers)
    if "langgraph" in wanted:
        wanted.add("langchain")
    if "azure" in wanted:
        wanted.add("openai")
    targets = {k: v for k, v in _TARGETS.items() if v[0] in wanted}
    if not targets:
        return
    _watcher = _Watcher(ex, targets)
    index = sys.meta_path.index(importlib.machinery.PathFinder)
    sys.meta_path.insert(index, _watcher)
    for path, target in targets.items():
        module = sys.modules.get(path)
        if module is not None:
            _attach(module, target, ex)
