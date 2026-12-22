"""Exercise the installed module with the real OpenAI and Anthropic clients and local HTTP fixtures.

Run python -I scripts/test-native-qa.py path/to/qulight in a venv with openai and anthropic.
Run python -I scripts/test-native-qa.py --serve-model for a standalone loopback fixture.
"""
import asyncio
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
from threading import Thread
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.request import build_opener, ProxyHandler


HOST = "127.0.0.1"
MODEL = "gpt-4o-mini"
PROMPT = "gate-query-QL42"
ANSWER = "gate-result-B7"
TOOL = dict(name="lookup", parameters=dict(type="object", properties={"code": {"type": "string"}}))
TOOL_ARGS = '{"code":"tool-argument"}'
CHAT = dict(model=MODEL, messages=[dict(role="user", content=PROMPT)],
            tools=[dict(type="function", function=TOOL)])
RESPONSES = dict(model=MODEL, input=PROMPT, tools=[dict(type="function", **TOOL)])
MESSAGES = dict(model="claude-sonnet-4-5", max_tokens=20, messages=CHAT["messages"])


def chat(stream):
    data = dict(id="chatcmpl-fixture", object="chat.completion", created=int(time.time()),
                model=MODEL)
    usage = dict(prompt_tokens=11, completion_tokens=8, total_tokens=19)
    if not stream:
        call = dict(id="call_qa", type="function", function=dict(name="lookup", arguments=TOOL_ARGS))
        message = dict(role="assistant", content=ANSWER, tool_calls=[call])
        return dict(data, choices=[dict(index=0, finish_reason="tool_calls", message=message)], usage=usage)
    data["object"] += ".chunk"
    start = dict(index=0, id="call_qa", type="function", function=dict(name="lookup", arguments=TOOL_ARGS[:5]))
    end = dict(index=0, function=dict(arguments=TOOL_ARGS[5:]))
    return [
        dict(data, choices=[dict(index=0, finish_reason=None,
                                 delta=dict(content=ANSWER[:5], tool_calls=[start]))]),
        dict(data, choices=[dict(index=0, finish_reason="tool_calls",
                                 delta=dict(content=ANSWER[5:], tool_calls=[end]))]),
        dict(data, choices=[], usage=usage),
    ]


def responses(stream):
    message = dict(id="msg_qa", type="message", role="assistant", status="completed",
                   content=[dict(type="output_text", text=ANSWER, annotations=[])])
    call = dict(type="function_call", call_id="call_qa", name="lookup", arguments=TOOL_ARGS)
    data = dict(id="resp_qa", object="response", created_at=int(time.time()), model=MODEL,
                status="completed", output=[message, call],
                usage=dict(input_tokens=12, output_tokens=9, total_tokens=21,
                           input_tokens_details=dict(cached_tokens=0),
                           output_tokens_details=dict(reasoning_tokens=0)))
    if not stream:
        return data
    return [
        dict(type="response.output_text.delta", sequence_number=0, item_id="msg_qa",
             output_index=0, content_index=0, delta=ANSWER),
        dict(type="response.completed", sequence_number=1, response=data),
    ]


def messages(stream):
    usage = dict(input_tokens=13, output_tokens=10, cache_read_input_tokens=3, cache_creation_input_tokens=2)
    data = dict(id="msg_qa", type="message", role="assistant", model=MESSAGES["model"], stop_sequence=None)
    if not stream:
        return dict(data, content=[dict(type="text", text=ANSWER)], stop_reason="end_turn", usage=usage)
    return [
        dict(type="message_start", message=dict(data, content=[], stop_reason=None,
                                                usage=dict(usage, output_tokens=0))),
        dict(type="content_block_start", index=0, content_block=dict(type="text", text="")),
        dict(type="content_block_delta", index=0, delta=dict(type="text_delta", text=ANSWER)),
        dict(type="content_block_stop", index=0),
        dict(type="message_delta", delta=dict(stop_reason="end_turn", stop_sequence=None),
             usage=dict(output_tokens=10)),
        dict(type="message_stop"),
    ]


class Model(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        stream = request.get("stream", False)
        if request["model"] == "bad":
            body = b'{"error":{"message":"synthetic-error-detail","type":"invalid_request_error"}}'
            self.send_response(400)
        else:
            anthropic = self.path == "/v1/messages"
            if anthropic:
                assert request["messages"] == MESSAGES["messages"]
                result = messages(stream)
            elif self.path == "/v1/chat/completions":
                assert request["messages"] == CHAT["messages"]
                if stream:
                    assert request["stream_options"]["include_usage"]
                result = chat(stream)
            elif self.path == "/v1/responses":
                assert request["input"] == PROMPT
                result = responses(stream)
            else:
                self.send_error(404)
                return
            self.reply(result, stream, anthropic)
            return
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def reply(self, result, stream, anthropic):
        if stream and anthropic:
            body = "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in result).encode()
        elif stream:
            body = "".join(f"data: {json.dumps(e)}\n\n" for e in result).encode()
            body += b"data: [DONE]\n\n"
        else:
            body = json.dumps(result).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream" if stream else "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class SmokeModel(Model):
    """Fixed text only. Never request a tool, forward requests or log inputs."""

    def do_POST(self):
        route = self.path.partition("?")[0]
        if route not in ("/v1/chat/completions", "/v1/responses", "/v1/messages"):
            self.send_error(404)
            return
        try:
            size = int(self.headers.get("Content-Length", "0"))
            if not 0 < size <= 4 * 1024 * 1024:
                self.send_error(413)
                return
            stream = json.loads(self.rfile.read(size)).get("stream") is True
        except (AttributeError, ValueError, RecursionError):
            self.send_error(400)
            return
        if route == "/v1/chat/completions":
            result = chat(stream)
            for part in result if stream else [result]:
                for choice in part["choices"]:
                    choice["delta" if stream else "message"].pop("tool_calls", None)
                    if choice["finish_reason"]:
                        choice["finish_reason"] = "stop"
        elif route == "/v1/responses":
            result = responses(stream)
            response = result[-1]["response"] if stream else result
            response["output"] = response["output"][:1]
        else:
            result = messages(stream)
        print("Received", route, "stream" if stream else "standard", flush=True)
        self.reply(result, stream, route == "/v1/messages")


def app():
    blocked = []

    def guard(event, args):
        if event in ("socket.connect", "socket.sendto", "socket.getaddrinfo", "socket.gethostbyname"):
            host, port = (args[1][:2] if event in ("socket.connect", "socket.sendto")
                          else (args[0], args[1] if len(args) > 1 else None))
            # Windows asyncio uses an additional ephemeral loopback socketpair.
            if host != HOST or port in (4318, 8000):
                blocked.append((event, host, port))
                raise OSError("Unexpected outbound connection")

    sys.addaudithook(guard)
    import anthropic
    import openai

    import qulight

    assert Path(qulight.__file__).resolve() == Path.cwd() / "qulight.py"
    options = dict(base_url=os.environ["FAKE_URL"], api_key="qa-model-key", max_retries=0, timeout=5)
    claude = dict(options, base_url=options["base_url"].removesuffix("/v1"))
    streaming = dict(stream=True, stream_options={"include_usage": True})

    @qulight.tool
    def lookup(code):
        return "tool-result-" + code

    def sync_calls(client):
        message = client.chat.completions.create(**CHAT).choices[0].message
        assert message.content == ANSWER
        assert lookup(**json.loads(message.tool_calls[0].function.arguments)) == "tool-result-tool-argument"
        assert client.responses.create(**RESPONSES).output_text == ANSWER
        with client.chat.completions.create(**CHAT, **streaming) as stream:
            assert "".join(c.choices[0].delta.content for c in stream if c.choices) == ANSWER
        with client.responses.create(**RESPONSES, stream=True) as stream:
            assert [e.type for e in stream] == ["response.output_text.delta", "response.completed"]
        try:
            client.chat.completions.create(model="bad", messages=CHAT["messages"])
        except openai.BadRequestError as exc:
            assert "synthetic-error-detail" in str(exc)
        else:
            raise AssertionError("Provider error swallowed")

        with anthropic.Anthropic(**claude) as other:
            assert other.messages.create(**MESSAGES).content[0].text == ANSWER
            with other.messages.stream(**MESSAGES) as stream:
                assert "".join(stream.text_stream) == ANSWER

    async def async_calls():
        async with openai.AsyncOpenAI(**options) as client:
            completion = await client.chat.completions.create(**CHAT)
            assert completion.choices[0].message.content == ANSWER
            assert (await client.responses.create(**RESPONSES)).output_text == ANSWER
            async with await client.chat.completions.create(**CHAT, **streaming) as stream:
                assert "".join([c.choices[0].delta.content async for c in stream if c.choices]) == ANSWER
            async with await client.responses.create(**RESPONSES, stream=True) as stream:
                assert [e.type async for e in stream] == ["response.output_text.delta", "response.completed"]

        async with anthropic.AsyncAnthropic(**claude) as other:
            assert (await other.messages.create(**MESSAGES)).content[0].text == ANSWER
            async with other.messages.stream(**MESSAGES) as stream:
                assert "".join([s async for s in stream.text_stream]) == ANSWER

    with openai.OpenAI(**options) as client:
        for capture in (True, False):
            name = "qa-full" if capture else "qa-metadata"
            assert qulight.init(service_name=name, env_file=".env", capture_content=capture)
            try:
                with qulight.span("turn", session_id=name):
                    sync_calls(client)
                    asyncio.run(async_calls())
                assert qulight.flush(timeout=5), qulight.stats()
            finally:
                qulight.shutdown()
        assert client.responses.create(**RESPONSES).output_text == ANSWER
    assert not blocked, blocked
    print("OpenAI", openai.__version__, "Anthropic", anthropic.__version__)


def verify(detail, service):
    spans = detail["spans"]
    roots = [s for s in spans if s["parent_span_id"] is None]
    assert len(roots) == 1 and roots[0]["name"] == "turn", spans
    assert all(s["session_id"] == service and s["service"] == service for s in spans), spans
    children = [s for s in spans if s["parent_span_id"] == roots[0]["span_id"]]
    assert len(children) == len(spans) - 1 == 14, spans
    assert sum(s["kind"] == "tool" for s in children) == 1
    models = [s for s in children if s["kind"] == "llm"]
    assert len(models) == 13 and sum(s["status"] == "error" for s in models) == 1, models
    usage = [s["usage"]["total_tokens"] for s in models if s["status"] != "error"]
    assert sorted(usage) == [19] * 4 + [21] * 4 + [28] * 4, usage
    streamed = [s["metadata"] for s in models if "time_to_first_token_ms" in s["metadata"]]
    assert len(streamed) == 6 and all(s["time_to_first_token_ms"] >= 0 for s in streamed), len(streamed)
    priced = [s for s in models if s["provider"] == "openai" and s["status"] != "error"]
    assert len(priced) == 8 and all(s["metadata"].get("cost", {}).get("source") == "computed" and s["cost_usd"] > 0 for s in priced)
    for model in priced:
        rates = model["metadata"]["cost"]["usd_per_million"]
        assert rates["table"] == "bundled" and rates["provider"] == "openai"
        assert rates["input"] > 0 and rates["output"] > 0
    claude = [s["usage"] for s in models if s["provider"] == "anthropic"]
    assert len(claude) == 4 and all(u["cache_read_tokens"] == 3 and u["cache_write_tokens"] == 2
                                    for u in claude), claude
    payload = json.dumps(detail)
    assert "qa-model-key" not in payload
    if service == "qa-metadata":
        for marker in [PROMPT, ANSWER, "tool-argument", "tool-result", "synthetic-error-detail"]:
            assert marker not in payload, marker
    else:
        content = detail["content"]
        assert "tool-result-tool-argument" in json.dumps(content), content
        for model in models:
            if model["status"] != "error":
                assert PROMPT in json.dumps([content[i] for i in model["input"]]), model
                output = json.dumps([content[i] for i in model["output"]])
                assert ANSWER in output, model
                if model["provider"] == "openai":
                    assert "tool-argument" in output and "lookup" in output, output


def run(binary, root):
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        address = "%s:%d" % sock.getsockname()
    endpoint = "http://" + address
    config = root / "qulight.toml"
    config.write_text("# qa\n", encoding="utf8")
    env = {k: v for k, v in os.environ.items()
           if k.upper() in {"PATH", "SYSTEMROOT", "WINDIR", "COMSPEC"}}
    env.update(QULIGHT_CONFIG=str(config), QULIGHT_HOOK_CONFIG=str(root / "hook.toml"),
               QULIGHT_ENDPOINT=endpoint, QULIGHT_EXIT_ON_STDIN_EOF="1",
               HOME=str(root), USERPROFILE=str(root),
               TEMP=str(root), TMP=str(root), TMPDIR=str(root), NO_PROXY=HOST)
    (root / "requirements.txt").write_text("openai\nanthropic\n", encoding="utf8")

    def command(*args):
        return json.loads(subprocess.check_output(
            [binary, *args, "--json"], env=env, cwd=root, timeout=30))

    with subprocess.Popen([binary, "serve", "--data-dir", str(root / "data"),
                           "--http-listen", address, "--grpc-listen", "off", "--updates", "off"],
                          env=env, cwd=root, stdin=subprocess.PIPE) as server:
        try:
            local = build_opener(ProxyHandler({}))
            for _ in range(200):
                if server.poll() is not None:
                    raise RuntimeError("Server exited during startup")
                try:
                    with local.open(endpoint + "/health", timeout=1):
                        break
                except OSError:
                    time.sleep(.05)
            else:
                raise RuntimeError("Server did not start")
            setup = command("init", "--service", "qa-full", "--dir", str(root),
                            "--install-python", "--write", "--check")
            assert setup["check"]["stored"] and not setup["application"]["verified"]
            assert setup["env"]["QULIGHT_TRACE_ENDPOINT"] == endpoint
            assert (root / "qulight.py").is_file()
            # Exercise the generated startup code under a different working directory.
            launch = root / "launch"
            launch.mkdir()
            snippet = root / "bootstrap.py"
            snippet.write_text(setup["steps"][0]["snippet"] + "\nassert qulight.stats()['enabled']\n",
                               encoding="utf8")
            subprocess.run([sys.executable, "-s", "-E", "-B", str(snippet)],
                           cwd=launch, env=env, check=True, timeout=30)
            project_env = env.copy()
            del project_env["QULIGHT_ENDPOINT"]
            repeat = json.loads(subprocess.check_output(
                [binary, "init", "--json"], env=project_env, cwd=root, timeout=30))
            assert repeat["server"]["endpoint"] == endpoint and repeat["server"]["reachable"]
            assert not repeat["existing_tracing"]
            assert command("usage")["total"]["trace_count"] == 0
            # Launch a local script using the app's normal import path.
            (root / "app.py").write_bytes(Path(__file__).read_bytes())
            with ThreadingHTTPServer((HOST, 0), Model) as fake:
                Thread(target=fake.serve_forever, daemon=True).start()
                try:
                    env["FAKE_URL"] = f"http://{HOST}:{fake.server_port}/v1"
                    subprocess.run([sys.executable, "-s", "-E", "-B", "app.py", "--app"],
                                   cwd=root, env=env, check=True, timeout=180)
                finally:
                    fake.shutdown()
            for service in ("qa-full", "qa-metadata"):
                rows = command("traces", "list", "--service", service)["data"]
                assert len(rows) == 1, rows
                detail = command("traces", "show", rows[0]["trace_id"], "--format", "json")
                verify(detail, service)
                if service == "qa-full":
                    args = ["init", "--service", service, "--after-check",
                            setup["check"]["trace_id"], "--verify-trace", rows[0]["trace_id"]]
                    result = command(*args, "--expect-models", "13", "--expect-tool", "lookup",
                                     "--expect-session")
                    assert result["application"]["verified"], result["application"]
                    assert result["application"]["coverage"]["structure_checked"]
                    assert not command(*args, "--expect-models", "12")["application"]["verified"]
                    assert not command(*args, "--expect-tool", "missing")["application"]["verified"]
                    assert command("doctor", "--service", service)["latest_trace_start"]
            assert command("usage")["total"]["trace_count"] == 2
            print("Passed native OpenAI and Anthropic QA with sync, async, streams, errors, tools and metadata only.")
        finally:
            server.stdin.close()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()


if __name__ == "__main__":
    if sys.prefix == sys.base_prefix or not __debug__:
        raise SystemExit("Use a disposable Python venv without -O")
    if sys.argv[1:] == ["--serve-model"]:
        with ThreadingHTTPServer((HOST, 0), SmokeModel) as server:
            print(f"http://{HOST}:{server.server_port}", flush=True)
            try:
                server.serve_forever()
            except KeyboardInterrupt:
                pass
    elif sys.argv[1:] == ["--app"]:
        app()
    else:
        with tempfile.TemporaryDirectory(prefix="qulight-native-qa-") as directory:
            run(Path(sys.argv[1]).resolve(), Path(directory))
