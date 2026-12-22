"""Standard-library tests. All network traffic goes to temporary loopback listeners."""
import asyncio
from collections import OrderedDict
import http.server
import json
import os
from pathlib import Path
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import qulight as q


class Core(unittest.TestCase):
    def setUp(self):
        self.addCleanup(q.shutdown)
        self.payloads = []
        submit = patch.object(q._Exporter, "submit", side_effect=lambda b: self.payloads.append(json.loads(b)))
        submit.start()
        self.addCleanup(submit.stop)
        self.url = "http://127.0.0.1:1"
        self.configure()

    def configure(self, **opts):
        self.assertTrue(q.init("local", endpoint=self.url, providers=(), **opts))

    def test_active_tool_and_agent(self):
        @q.tool
        def lookup():
            active = q.current_span()
            self.assertEqual(active.kind, "tool")
            active.set_attribute("cache.hit", False)
            active.error("tool_failed")

        with q.span("turn", agent="planner", route="/api/chat") as parent:
            lookup()
            self.assertIs(q.current_span(), parent)
            with q.suppress_tracing():
                self.assertIsNone(q.current_span())
        self.assertIsNone(q.current_span())
        self.assertEqual(self.payloads[0]["status"]["code"], 2)
        self.assertIn("cache.hit", str(self.payloads[0]))
        self.assertIn("planner", str(self.payloads[1]))
        self.assertIn("/api/chat", str(self.payloads[1]))

    def test_safe_metadata_and_http_error(self):
        self.configure(capture_content=False)
        with q.span("lookup") as active:
            active.set_attribute("cache.hit", True)
            active.set_attribute("private", "secret")
            exc = ValueError("secret")
            exc.response = type("Response", (), {"status_code": 503})()
            active.error(exc, code="tool_failed")
        with q.span("budget") as active:
            active.error("budget_exceeded")
            active.set_attribute("cache.hit", "secret")
        payload = str(self.payloads)
        self.assertNotIn("secret", payload)
        for label in ("cache.hit", "tool_failed", "HTTP 503 Service Unavailable", "ValueError", "budget_exceeded"):
            self.assertIn(label, payload)

    def test_provider_hosts_and_safe_error_detail(self):
        self.assertTrue(q.init("local", endpoint=self.url, providers=("openai",)))
        for host, expected in [
            ("bedrock-mantle.us-east-1.api.aws", "aws.bedrock"),
            ("bedrock-runtime.us-east-1.amazonaws.com", "aws.bedrock"),
            ("resource.openai.azure.com", "azure.ai.openai"),
            ("resource.openai.azure.com.example.org", "openai"),
            ("api.openai.com", "openai"),
        ]:
            client = {"base_url": "https://name:secret@" + host + ":9000/private?key=secret"}
            call = q._begin("openai", client, [dict, {"method":"post","url":"/responses",
                            "json_data":{"model":"test","tool_choice":"none"}}], {})
            self.assertEqual(call.s.attrs["server.address"], host)
            self.assertEqual(call.s.attrs["gen_ai.provider.name"], expected)
            call.finish(ConnectionError("secret error body"))
        self.assertNotIn("secret", str(self.payloads))
        self.assertNotIn("/private", str(self.payloads))
        self.assertIn("Could not connect", str(self.payloads))

    def test_metadata_only_identifiers(self):
        self.configure(capture_content=False)
        with q.span("turn", route="/chat?secret") as root:
            root.set_attribute("search", "secret")
            call = q._Call("openai", "response", {"reasoning": {"effort": "high"}})
            call.details({"id": "resp_secret", "status": "completed"})
            call.finish()
        self.assertNotIn("secret", str(self.payloads))
        self.assertIn("high", str(self.payloads))

    def test_bad_config_and_privacy(self):
        for address in ["http://example.com", "http://127.0.0.1@evil.invalid",
                        "http://localhost:0", "http://localhost/?secret"]:
            self.assertFalse(q.init(endpoint=address, providers=()))
            self.assertNotIn("secret", str(q.stats()))
        with tempfile.TemporaryDirectory() as tmp, patch.dict(os.environ, {}, clear=True):
            path = Path(tmp) / "settings"
            self.assertFalse(q.init(env_file=path, providers=()))
            self.assertIn("QULIGHT_TRACE_ENDPOINT", q.stats()["last_error"])
            self.assertFalse(q.init(env_file=path, enabled=False, providers=()))
            self.assertIsNone(q.stats()["last_error"])
            path.write_text("QULIGHT_TRACE_ENDPOINT=" + self.url + "\n#" + "a" * 131072 +
                            "\nQULIGHT_TRACE_CONTENT=false\n")
            self.assertFalse(q.init(env_file=path, providers=()))
            path.write_text("export QULIGHT_TRACE_ENDPOINT='" + self.url +
                            "'\nQULIGHT_TRACE_CONTENT=false\nUNRELATED=ignored\n")
            self.assertTrue(q.init(env_file=path, providers=()))
            self.assertFalse(q.stats()["capture_content"])
            self.assertNotIn("UNRELATED", os.environ)
            os.environ["QULIGHT_TRACE_ENABLED"] = "off"
            self.assertFalse(q.init(env_file=path, providers=()))
            self.assertFalse(q.stats()["enabled"])

    def test_reconfigure_and_parent(self):
        with q.span("old", user_id="old-user", session_id="old-session"):
            self.configure(sample_rate=0)
            self.assertIsNone(q.traceparent())
            with q.span("ignored") as ignored:
                self.assertFalse(ignored.recording)
            self.configure()
            with q.span("new") as child:
                self.assertIsNone(child.user)
                self.assertIsNone(child.session)
                self.assertIsNone(child.parent_id)
        self.assertEqual(len(self.payloads), 1)
        with q.span("origin"):
            parent = q.traceparent()
        with q.span("remote", parent=parent):
            with q.suppress_tracing():
                self.assertIsNone(q.traceparent())
                with q.span("private"):
                    pass
        self.assertEqual(self.payloads[-1]["parentSpanId"], self.payloads[-2]["spanId"])
        with q.span("ignored", parent=parent[:-2] + "00"):
            pass
        self.assertEqual(len(self.payloads), 3)

    def test_bounded_content(self):
        with q.span("test", attributes=OrderedDict(password="no")) as s:
            s.input("a" * 70000)
        self.assertIn("qulight.content_truncated", str(self.payloads))
        call = q._Call("openai", "chat", {})
        for fragment in ("data:image/", "png;base64,secret-image"):
            call.add(call.text, fragment)
        call.finish()
        self.assertNotIn("secret-image", str(self.payloads))
        self.assertIn("[media]", str(self.payloads))

    def test_metadata_only_and_failure(self):
        self.configure(capture_content=False)

        @q.tool
        def get(query):
            raise RuntimeError(query)

        with self.assertRaisesRegex(RuntimeError, "sensitive"):
            with q.span("root", attributes={"extra": "sensitive"}) as s:
                s.input("sensitive").output("sensitive")
                get("sensitive")
        self.assertNotIn("sensitive", str(self.payloads))
        self.assertTrue(all(p["status"]["code"] == 2 for p in self.payloads))
        self.assertEqual(self.payloads[0]["parentSpanId"], self.payloads[1]["spanId"])

    def test_stream_failure_early_close_and_deltas(self):
        def response():
            yield {"choices": [{"delta": {"content": "result"}}]}
            raise RuntimeError("private")

        call = q._Call("openai", "chat", {})
        items = call.sync_items(response())
        next(items)
        items.close()
        self.assertIn("qulight.stream_closed_early", str(self.payloads))
        self.assertIn("result", str(self.payloads))
        call = q._Call("openai", "chat", {})
        with self.assertRaises(RuntimeError):
            list(call.sync_items(response()))
        self.assertEqual(self.payloads[-1]["status"]["code"], 2)
        self.assertNotIn("private", str(self.payloads))

    def test_generator_context(self):
        @q.trace
        def sequence():
            try:
                item = yield q.traceparent()
                yield item
            except ValueError:
                yield "caught"

        with q.span("outer"):
            parent = q.traceparent()
            it = sequence()
            self.assertNotEqual(next(it), parent)
            self.assertEqual(q.traceparent(), parent)
            self.assertEqual(it.send(7), 7)
            self.assertEqual(it.throw(ValueError()), "caught")
            it.close()
            self.assertEqual(q.traceparent(), parent)
        self.assertEqual(len(self.payloads), 2)

    def test_yield_inside_nested_span_and_suppression(self):
        @q.trace
        def nested():
            with q.span("inner"):
                yield q.traceparent()
                yield q.traceparent()
            with q.suppress_tracing():
                yield q.traceparent()
                yield q.traceparent()

        @q.trace
        async def nested_async():
            with q.span("inner"):
                yield q.traceparent()
                yield q.traceparent()
            with q.suppress_tracing():
                yield q.traceparent()
                yield q.traceparent()

        async def consume():
            with q.span("caller"):
                caller = q.traceparent()
                for iterator in (nested(), nested_async()):
                    values = []
                    if hasattr(iterator, "__anext__"):
                        async for item in iterator:
                            self.assertEqual(q.traceparent(), caller)
                            values.append(item)
                    else:
                        for item in iterator:
                            self.assertEqual(q.traceparent(), caller)
                            values.append(item)
                    self.assertTrue(values[0])
                    self.assertNotEqual(values[0], caller)
                    self.assertEqual(values, [values[0], values[0], None, None])
        asyncio.run(consume())

    def test_concurrent_requests(self):
        @q.tool
        async def tool():
            await asyncio.sleep(0)
            return 42

        @q.trace
        async def sequence():
            yield await tool()

        async def app(scope, receive, send):
            parent = q.traceparent()
            self.assertEqual([v async for v in sequence()], [42])
            self.assertEqual(q.traceparent(), parent)
            await send({"type": "http.response.start", "status": 503})

        async def send(message):
            self.assertEqual(message["status"], 503)

        async def run():
            middleware = q.ASGI(app)
            await asyncio.gather(*(middleware({"type": "http", "path": "/private"}, None, send)
                                   for _ in range(30)))
        asyncio.run(run())
        self.assertNotIn("private", str(self.payloads))
        self.assertEqual(len(self.payloads), 90)
        roots = [p for p in self.payloads if "parentSpanId" not in p]
        self.assertEqual(len({p["traceId"] for p in roots}), 30)
        for root in roots:
            self.assertEqual(root["status"]["code"], 2)
            tool_span, generator, _ = [p for p in self.payloads if p["traceId"] == root["traceId"]]
            self.assertEqual(tool_span["parentSpanId"], generator["spanId"])
            self.assertEqual(generator["parentSpanId"], root["spanId"])


class Delivery(unittest.TestCase):
    def setUp(self):
        requests = self.requests = []
        responses = self.responses = []

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["content-length"])))
                requests.append((self.path, self.headers["x-api-key"], body))
                code, reply = responses.pop(0) if responses else (200, b"{}")
                self.send_response(code)
                self.send_header("Content-Length", str(len(reply)))
                self.send_header("Location", "/must-not-follow")
                self.end_headers()
                self.wfile.write(reply)

            def log_message(self, *args):
                pass

        server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        self.addCleanup(server.server_close)
        t = threading.Thread(target=server.serve_forever, args=(0.02,), daemon=True)
        t.start()
        self.addCleanup(t.join, 2)
        self.addCleanup(server.shutdown)
        self.addCleanup(q.shutdown)
        self.endpoint = "http://127.0.0.1:%d/prefix/v1/traces/" % server.server_port
        self.assertTrue(q.init("local", endpoint=self.endpoint, api_key="dummy", providers=()))

    def test_auth_retry_and_partial_rejection(self):
        self.responses.append((429, b""))
        for _ in range(70):
            with q.span("span"):
                pass
        self.assertTrue(q.flush(), q.stats())
        self.assertEqual(q.stats()["sent"], 70)
        self.assertEqual(self.requests[0], self.requests[1])
        path, header, body = self.requests[0]
        self.assertEqual(path, "/prefix/v1/traces")
        self.assertEqual(header, "dummy")
        self.assertNotIn("dummy", str(body))
        self.responses.append((200, b'{"partialSuccess":{"rejectedSpans":1}}'))
        with q.span("rejected"):
            pass
        self.assertFalse(q.flush())
        self.assertEqual(q.stats()["last_error"], "partial rejection")

    def test_warn_once_on_failure_and_recovery(self):
        self.responses.extend([(500, b""), (500, b""), (200, b""), (200, b"")])
        with self.assertLogs("qulight", "WARNING") as logs:
            for _ in range(4):
                with q.span("turn"):
                    pass
                q.flush()
        self.assertEqual(len(logs.output), 2)
        self.assertIn("HTTP 500 Internal Server Error", logs.output[0])
        self.assertIn("dropped 1 span", logs.output[0])
        self.assertIn("recovered", logs.output[1])

    def test_no_redirect(self):
        self.responses.append((307, b""))
        with q.span("redirect"):
            pass
        self.assertFalse(q.flush())
        self.assertEqual(len(self.requests), 1)
        self.assertEqual(q.stats()["dropped"], 1)

    def test_backpressure(self):
        entered, release = threading.Event(), threading.Event()

        def stall(body):
            entered.set()
            release.wait(5)

        with patch.object(q._Exporter, "post", side_effect=stall):
            try:
                with q.span("hold"):
                    pass
                self.assertTrue(entered.wait(2))
                for _ in range(600):
                    with q.span("queue"):
                        pass
                self.assertFalse(q.flush(0))
                self.assertEqual(q.stats()["dropped"], 88)
            finally:
                release.set()
            self.assertFalse(q.flush())
            self.assertEqual(q.stats()["pending"], 0)


if __name__ == "__main__":
    unittest.main()
