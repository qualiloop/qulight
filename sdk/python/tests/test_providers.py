"""Regression tests for the optional adapters. No provider packages or sockets."""
import asyncio
import io
import json
from pathlib import Path
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import qulight as q


class Providers(unittest.TestCase):
    def setUp(self):
        self.addCleanup(q.shutdown)
        self.rows = []
        submit = patch.object(q._Exporter, "submit", side_effect=lambda b: self.rows.append(json.loads(b)))
        submit.start()
        self.addCleanup(submit.stop)
        self.init()

    def init(self, **kwargs):
        self.assertTrue(q.init("local", endpoint="http://127.0.0.1:1", providers=(), **kwargs))

    def call(self, provider="bedrock"):
        return q._ProviderCall(provider, "chat", {"model": "fixture"})

    def test_shutdown_uninstalls_watcher(self):
        initial = sys.meta_path[:]
        self.assertTrue(q.init("qa", endpoint="http://127.0.0.1:1", providers=("ollama",)))
        self.assertEqual(len(sys.meta_path), len(initial) + 1)
        q.shutdown()
        self.assertEqual(sys.meta_path, initial)

    def test_unread_stream_close(self):
        closed = []

        class Source:
            def __next__(self):
                raise AssertionError("read ahead")

            def close(self):
                closed.append(True)

        class AsyncSource:
            async def __anext__(self):
                raise AssertionError("read ahead")

            async def aclose(self):
                closed.append(True)

        q._receive(self.call("ollama"), Source(), "chat").close()
        asyncio.run(q._receive(self.call("gemini"), AsyncSource(), "generate").aclose())
        self.assertEqual(closed, [True, True])
        self.assertEqual(len(self.rows), 2)
        self.assertTrue(all("qulight.stream_closed_early" in str(row) for row in self.rows))

    def test_body_read_patterns_and_cache(self):
        payload = json.dumps({"content": [{"type": "text", "text": "visible"}],
                              "usage": {"input_tokens": 10, "output_tokens": 2,
                                        "cache_read_input_tokens": 4,
                                        "cache_creation_input_tokens": 3}}).encode()
        for read in ("bytewise", "exact", "readinto", "context"):
            buf = io.BytesIO(payload)
            body = SimpleNamespace(_raw_stream=buf, _content_length=str(len(payload)))
            q._observe_body(body, self.call())
            self.assertEqual(buf.tell(), 0)
            if read == "readinto":
                target = bytearray(len(payload))
                self.assertEqual(buf.readinto(target), len(payload))
                self.assertEqual(target, payload)
            elif read == "context":
                with buf as stream:
                    self.assertEqual(stream.read(), payload)
            elif read == "bytewise":
                self.assertEqual(b"".join(iter(lambda: buf.read(1), b"")), payload)
            else:
                self.assertEqual(buf.read(0), b"")
                self.assertEqual(buf.read(len(payload)), payload)
            buf.close()
            attrs = {a["key"]: a["value"] for a in self.rows[-1]["attributes"]}
            self.assertEqual(attrs["gen_ai.usage.input_tokens"]["intValue"], "17")
            self.assertIn("visible", str(attrs))
        self.assertEqual(len(self.rows), 4)

    def test_no_second_sampling_decision(self):
        self.init(sample_rate=.5)

        inner = q._adapter("ollama", "chat")(lambda: {"response": "hello"}, [True])
        outer = q._adapter("langchain", "invoke")(inner, [True])
        ids = ["f" * 32, "a" * 16, "1" * 32, "b" * 16]
        with patch.object(q.secrets, "token_hex", side_effect=ids) as token:
            self.assertEqual(outer(), {"response": "hello"})
        self.assertEqual(token.call_count, 2)
        self.assertEqual(self.rows, [])

    def test_tool_preserves_result_and_error(self):
        class Result:
            @property
            def content(self):
                raise RuntimeError("private")

        result = Result()
        wrap = q._framework("langchain", "tool")
        sync = wrap(lambda obj: result, [True])
        self.assertIs(sync(object()), result)

        async def run(obj):
            return result
        self.assertIs(asyncio.run(wrap(run, [True])(object())), result)
        self.assertEqual(len(self.rows), 2)
        self.assertNotIn("private", str(self.rows))

    def test_multiple_results_and_hidden_reasoning(self):
        parts = [{"toolResult": {"toolUseId": "a", "content": [{"text": "first"}]}},
                 {"function_response": {"name": "lookup", "response": {"value": "second"}}},
                 {"text": "visible"}, {"thought": True, "text": "private"}]
        result = q._dialog([{"role": "user", "parts": parts}])
        self.assertEqual([p["role"] for p in result], ["tool", "tool", "user"])
        for token in ("first", "second", "visible"):
            self.assertIn(token, str(result))
        self.assertNotIn("private", str(result))
        blocks = [{"type": "reasoning", "text": "private"}, {"type": "text", "text": "public"}]
        call = self.call("langchain")
        call.capture_request({"messages": [{"role": "user", "content": blocks}]})
        call.chunk({"content": blocks})
        call.finish()
        self.assertIn("public", str(self.rows))
        self.assertNotIn("private", str(self.rows))

    def test_prompt_value_and_metadata_only(self):
        fields = q._request_fields("langchain", "invoke",
                                   {"input": SimpleNamespace(text="fixture")})
        self.assertEqual(fields["messages"][0]["content"], "fixture")
        self.init(capture_content=False)
        call = self.call()
        call.chunk({"chunk": {"bytes": b'{"type":"content_block_delta","delta":{"text":"private"}}'}})
        call.finish()
        self.assertNotIn("private", str(self.rows))

    def test_stream_failures_are_propagated(self):
        def source():
            yield {"response": "hello"}
            raise ValueError("fixture")
        stream = q._receive(self.call("ollama"), source(), "chat")
        self.assertEqual(next(stream), {"response": "hello"})
        with self.assertRaisesRegex(ValueError, "fixture"):
            next(stream)
        self.assertEqual(self.rows[0]["status"]["code"], 2)
        self.assertFalse(q._model.get())
