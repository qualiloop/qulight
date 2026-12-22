"""Local setup regression. Run in a test venv with OpenAI and the Python recipe.

Usage: python -I scripts/test-flights.py path/to/qulight
The app subprocess receives no cloud credentials. Both servers use loopback only.
"""
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from threading import Thread
from urllib.request import build_opener, ProxyHandler


def flights():
    # Fail if an SDK tries to connect anywhere outside this test.
    def local_only(event, args):
        if event in ("socket.connect", "socket.getaddrinfo"):
            address = args[1][0] if event == "socket.connect" else args[0]
            if address != "127.0.0.1":
                raise RuntimeError("Only the local test endpoints are allowed")

    sys.addaudithook(local_only)
    from traceloop.sdk import Traceloop

    Traceloop.init(app_name="flights-demo", disable_batch=True)
    from openai import OpenAI

    client = OpenAI(base_url=os.environ["FAKE_URL"], api_key="synthetic",
                    max_retries=0, timeout=5)
    result = client.chat.completions.create(
        model="gpt-4o-mini",
        messages=[{"role": "user", "content": "Which gate is flight QL42 using?"}],
    )
    assert result.choices[0].message.content == "QL42 departs from gate B7."


class Model(BaseHTTPRequestHandler):
    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path != "/v1/chat/completions" or "QL42" not in request["messages"][0]["content"]:
            self.send_error(400)
            return
        message = {"role": "assistant", "content": "QL42 departs from gate B7."}
        body = json.dumps({
            "id": "chatcmpl-flights", "object": "chat.completion", "created": int(time.time()),
            "model": request["model"],
            "choices": [{"index": 0, "finish_reason": "stop", "message": message}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 8, "total_tokens": 19},
        }).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def run(binary, root):
    env = {k: v for k, v in os.environ.items()
           if k.upper() in {"PATH", "SYSTEMROOT", "WINDIR", "TEMP", "TMP", "COMSPEC"}}
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        address = "127.0.0.1:%d" % sock.getsockname()[1]
    base = "http://" + address
    config = root / "qulight.toml"
    config.write_text("# isolated\n", encoding="utf8")
    env.update(QULIGHT_ENDPOINT=base, QULIGHT_CONFIG=str(config),
               QULIGHT_HOOK_CONFIG=str(root / "hook.toml"), HOME=str(root),
               USERPROFILE=str(root), NO_PROXY="127.0.0.1")
    (root / "requirements.txt").write_text("openai\n", encoding="utf8")

    def command(*args):
        return json.loads(subprocess.check_output(
            [binary, *args, "--json"], env=env, cwd=root, timeout=20))

    service = ["--service", "flights-demo"]
    with subprocess.Popen([binary, "serve", "--data-dir", str(root / "data"),
                           "--http-listen", address, "--grpc-listen", "off", "--updates", "off"],
                          env=env, cwd=root) as server:
        try:
            local = build_opener(ProxyHandler({}))
            for _ in range(100):
                if server.poll() is not None:
                    raise RuntimeError("Server exited during startup")
                try:
                    with local.open(base + "/health", timeout=1):
                        break
                except OSError:
                    time.sleep(.05)
            else:
                raise RuntimeError("Server did not start")

            plan = command("init", "--recipe", "python-openllmetry", *service, "--write", "--check")
            assert plan["check"]["stored"] and not plan["application"]["verified"]
            check = plan["check"]["trace_id"]
            assert command("usage")["total"]["trace_count"] == 0
            assert command("doctor", *service)["latest_trace_start"] is None
            assert not command("traces", "list", *service)["data"]
            assert plan["env"]["TRACELOOP_BASE_URL"] == base
            with ThreadingHTTPServer(("127.0.0.1", 0), Model) as fake:
                Thread(target=fake.serve_forever, daemon=True).start()
                try:
                    fake_url = "http://127.0.0.1:%d/v1" % fake.server_port
                    subprocess.run([sys.executable, "-I", str(Path(__file__).resolve()), "--app"], cwd=root,
                                   env={**env, **plan["env"], "FAKE_URL": fake_url},
                                   timeout=60, check=True)
                finally:
                    fake.shutdown()
            rows = command("traces", "list", *service)["data"]
            assert rows, "The SDK never exported the model request"
            trace = rows[0]["trace_id"]
            assert command("doctor", *service)["latest_trace_start"]
            assert command("usage")["total"]["trace_count"] == 1
            detail = command("traces", "show", trace, "--format", "json")
            assert "QL42" in json.dumps(detail["content"])
            assert "gate B7" in json.dumps(detail["content"])
            result = command("init", "--recipe", "python-openllmetry", *service, "--after-check", check, "--verify-trace", trace)
            assert result["application"]["verified"], result["application"]
            print("Flights passed: check isolated, local model traced, prompt and reply verified.")
        finally:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()


if __name__ == "__main__":
    if sys.prefix == sys.base_prefix:
        raise SystemExit("Use a disposable Python virtual environment")
    if sys.argv[1:] == ["--app"]:
        flights()
    else:
        with tempfile.TemporaryDirectory(prefix="qulight-flights-") as directory:
            run(Path(sys.argv[1]).resolve(), Path(directory))
