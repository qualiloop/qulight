"""Regression coverage for decorator redaction and patch ownership."""
import json
from pathlib import Path
import socket
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import qulight


class AuditTests(unittest.TestCase):
    def setUp(self):
        self.addCleanup(qulight.shutdown)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.endpoint = "http://127.0.0.1:%d" % sock.getsockname()[1]
        self.payloads = []
        submit = patch.object(qulight._Exporter, "submit", side_effect=self.payloads.append)
        submit.start()
        self.addCleanup(submit.stop)

    def test_redact_positional_tool_arguments(self):
        self.assertTrue(qulight.init("qa", endpoint=self.endpoint, providers=(), capture_content=True))

        class Lookup:
            @qulight.tool
            def run(self, code, password, /, api_key, **kwargs):
                return code

        self.assertEqual(Lookup().run("QL42", "fake-password", "fake-key", secret="fake-token"), "QL42")
        self.assertEqual(len(self.payloads), 1)
        payload = self.payloads[0]
        self.assertIn(b"QL42", payload)
        self.assertIn(b"[redacted]", payload)
        self.assertNotIn(b"fake-", payload)

    def test_reinit_with_another_wrapper(self):
        class Client:
            def request(self, cast_to, options):
                return {"choices": []}

        module = SimpleNamespace(SyncAPIClient=Client, AsyncAPIClient=type("Async", (Client,), {}))
        options = SimpleNamespace(method="post", url="/chat/completions", json_data={"model": "fixture"})
        with patch.dict(sys.modules, {"openai._base_client": module}):
            self.assertTrue(qulight.init("qa", endpoint=self.endpoint, providers=("openai",)))
            previous = Client.request

            def other_wrapper(*args, **kwargs):
                return previous(*args, **kwargs)

            Client.request = other_wrapper
            qulight.shutdown()
            self.assertIs(Client.request, other_wrapper)
            self.assertTrue(qulight.init("qa", endpoint=self.endpoint, providers=("openai",)))
            self.assertEqual(Client().request(dict, options), {"choices": []})
            self.assertEqual(len(self.payloads), 1)
            self.assertEqual(json.loads(self.payloads[0])["name"], "openai.chat")
            qulight.shutdown()
            self.assertIs(Client.request, other_wrapper)


if __name__ == "__main__":
    unittest.main()
