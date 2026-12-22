"""Exercise real model SDKs with loopback fixtures and a disposable Qulight server.

python -I scripts/test-providers.py path/to/qulight [--agents path/to/local-fixtures]
Use the disposable Python environment described in sdk/python/README.md.
"""
import argparse
import asyncio
import base64
import contextlib
import io
import json
import os
import runpy
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import zlib
from collections import Counter
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.request import ProxyHandler, build_opener

HOST = "127.0.0.1"
PROMPT, ANSWER, KEY = "request-marker-42", "response-marker-84", "dummy-local-only"
MESSAGES = [{"role": "user", "content": PROMPT}]


def frame(name, obj):
    # AWS EventStream framing, using real checksums for botocore's parser.
    headers = b""
    for k, v in [(b":message-type", b"event"), (b":event-type", name.encode()),
                 (b":content-type", b"application/json")]:
        headers += bytes([len(k)]) + k + b"\x07" + struct.pack(">H", len(v)) + v
    payload = json.dumps(obj).encode()
    prelude = struct.pack(">II", 16 + len(headers) + len(payload), len(headers))
    data = prelude + struct.pack(">I", zlib.crc32(prelude)) + headers + payload
    return data + struct.pack(">I", zlib.crc32(data))


class Model(BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def reply(self, body, mime="application/json", status=200):
        if not isinstance(body, bytes):
            body = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", mime)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        path = self.path.partition("?")[0]
        self.server.requests.append(path)
        if "nano-v9" in path or data.get("model") == "missing":
            return self.reply({"message": "synthetic failure", "error": "failure"}, status=400)
        if path.endswith("GenerateContent") or path.endswith("generateContent"):
            response = {"candidates": [{"content": {"role": "model", "parts": [{"text": ANSWER}]},
                                        "finishReason": "STOP", "index": 0}],
                        "usageMetadata": {"promptTokenCount": 11, "candidatesTokenCount": 7,
                                          "thoughtsTokenCount": 2, "cachedContentTokenCount": 3,
                                          "totalTokenCount": 20}}
            if "streamGenerateContent" in path:
                return self.reply(("data: " + json.dumps(response) + "\n\n").encode(), "text/event-stream")
            return self.reply(response)
        if path in ("/api/chat", "/api/generate"):
            body = {"model": "llama3", "done": True, "done_reason": "stop",
                    "prompt_eval_count": 11, "eval_count": 9}
            if path.endswith("chat"):
                body["message"] = {"role": "assistant", "content": ANSWER}
            else:
                body["response"] = ANSWER
            if data.get("stream"):
                return self.reply((json.dumps(body) + "\n").encode(), "application/x-ndjson")
            return self.reply(body)
        if path.endswith("/converse-stream"):
            return self.reply(b"".join((
                frame("messageStart", {"role": "assistant"}),
                frame("contentBlockDelta", {"contentBlockIndex": 0, "delta": {"text": ANSWER}}),
                frame("messageStop", {"stopReason": "end_turn"}),
                frame("metadata", {"usage": {"inputTokens": 11, "outputTokens": 9, "totalTokens": 20},
                                   "metrics": {"latencyMs": 5}}))),
                "application/vnd.amazon.eventstream")
        if path.endswith("/converse"):
            content, stop = [{"text": ANSWER}], "end_turn"
            if data.get("toolConfig") and len(data["messages"]) == 1:
                content, stop = [{"toolUse": {"name": "get_weather", "toolUseId": "tool-42",
                                              "input": {"city": "Paris"}}}], "tool_use"
            return self.reply({"output": {"message": {"role": "assistant", "content": content}},
                               "usage": {"inputTokens": 11, "outputTokens": 9, "totalTokens": 20},
                               "stopReason": stop, "metrics": {"latencyMs": 1}})
        if path.endswith("/invoke-with-response-stream"):
            events = [
                {"type": "message_start", "message": {"usage": {"input_tokens": 8, "output_tokens": 0,
                                                                "cache_read_input_tokens": 3}}},
                {"type": "content_block_delta", "delta": {"type": "text_delta", "text": ANSWER}},
                {"type": "message_delta", "usage": {"output_tokens": 9}},
            ]
            return self.reply(b"".join(frame("chunk", {"bytes": base64.b64encode(json.dumps(event).encode()).decode()})
                                       for event in events), "application/vnd.amazon.eventstream")
        if path.endswith("/invoke"):
            return self.reply({"type": "message", "content": [{"type": "text", "text": ANSWER}],
                               "usage": {"input_tokens": 11, "output_tokens": 9}})
        if path.endswith("/chat/completions"):
            body = dict(id="chatcmpl-fixture", model="gpt-4o-mini", created=int(time.time()),
                        usage={"prompt_tokens": 11, "completion_tokens": 9, "total_tokens": 20})
            msg = {"role": "assistant", "content": ANSWER}
            if data.get("stream"):
                body.update(object="chat.completion.chunk",
                            choices=[dict(index=0, delta=msg, finish_reason="stop")])
                return self.reply(("data: " + json.dumps(body) + "\n\ndata: [DONE]\n\n").encode(),
                                  "text/event-stream")
            body.update(object="chat.completion", choices=[dict(index=0, message=msg, finish_reason="stop")])
            return self.reply(body)
        self.reply({"error": "unexpected route"}, status=404)


def adapters(url):
    import ollama
    from google import genai
    import openai
    import boto3
    import litellm
    from langchain_openai import ChatOpenAI
    from langchain_core.tools import tool
    from langgraph.graph import StateGraph, START, END
    from typing import TypedDict

    google = genai.Client(api_key=KEY, http_options={"base_url": url, "api_version": "v1beta"})
    gem = dict(model="gemini-2.5-flash", contents=PROMPT)
    ol = ollama.Client(host=url)
    az = dict(api_key=KEY, api_version="2025-01-01-preview", azure_endpoint=url)
    chat = dict(model="gpt-4o-mini", messages=MESSAGES)
    ll = dict(model="openai/gpt-4o-mini", messages=MESSAGES, api_key=KEY, api_base=url + "/v1")
    chat_model = ChatOpenAI(model="gpt-4o-mini", api_key=KEY, base_url=url + "/v1", max_retries=0,
                            stream_usage=True)
    br = boto3.client("bedrock-runtime", endpoint_url=url)
    conv = dict(modelId="amazon.nova-micro-v1:0",
                messages=[{"role": "user", "content": [{"text": PROMPT}]}])

    @tool
    def lookup(key: str) -> str:
        """Look up a local fixture."""
        return "tool-result-" + key

    class State(TypedDict):
        text: str

    graph = StateGraph(State)
    graph.add_node("lookup", lambda s: {"text": lookup.invoke({"key": s["text"]})})
    graph.add_node("answer", lambda s: {"text": chat_model.invoke(s["text"]).content})
    graph.add_edge(START, "lookup")
    graph.add_edge("lookup", "answer")
    graph.add_edge("answer", END)
    agent = graph.compile(name="demo")

    assert google.models.generate_content(**gem).text == ANSWER
    assert "".join(x.text for x in google.models.generate_content_stream(**gem)) == ANSWER
    assert ol.chat(model="llama3", messages=MESSAGES).message.content == ANSWER
    assert "".join(x.response for x in ol.generate(model="llama3", prompt=PROMPT, stream=True)) == ANSWER
    try:
        ol.chat(model="missing", messages=MESSAGES)
    except ollama.ResponseError:
        pass
    else:
        raise AssertionError("missing provider error")
    assert br.converse(**conv)["output"]["message"]["content"][0]["text"] == ANSWER
    assert ANSWER in str(list(br.converse_stream(**conv)["stream"]))
    raw = br.invoke_model(modelId="anthropic.claude-v2", body=json.dumps({"messages": MESSAGES}))["body"]
    with raw as stream:
        assert ANSWER in stream.read().decode()
    events = br.invoke_model_with_response_stream(
        modelId="anthropic.claude-v2", body=json.dumps({"messages": MESSAGES}))["body"]
    assert ANSWER in b"".join(e["chunk"]["bytes"] for e in events).decode()
    with openai.AzureOpenAI(**az) as client:
        assert client.chat.completions.create(**chat).choices[0].message.content == ANSWER
        stream = client.chat.completions.create(**chat, stream=True)
        assert next(stream).choices[0].delta.content == ANSWER
        list(stream)
    assert litellm.completion(**ll).choices[0].message.content == ANSWER
    assert ANSWER in str(list(litellm.completion(**ll, stream=True)))
    assert agent.invoke({"text": PROMPT})["text"] == ANSWER
    assert ANSWER in "".join(c.content for c in chat_model.stream(PROMPT))

    async def run_async():
        assert (await google.aio.models.generate_content(**gem)).text == ANSWER
        items = await google.aio.models.generate_content_stream(**gem)
        assert "".join([x.text async for x in items]) == ANSWER
        local = ollama.AsyncClient(host=url)
        assert (await local.generate(model="llama3", prompt=PROMPT)).response == ANSWER
        stream = await local.chat(model="llama3", messages=MESSAGES, stream=True)
        assert "".join([x.message.content async for x in stream]) == ANSWER
        async with openai.AsyncAzureOpenAI(**az) as client:
            assert (await client.chat.completions.create(**chat)).choices[0].message.content == ANSWER
        assert (await litellm.acompletion(**ll)).choices[0].message.content == ANSWER
        chunks = await litellm.acompletion(**ll, stream=True, stream_options={"include_usage": True})
        assert ANSWER in str([x async for x in chunks])
        assert (await agent.ainvoke({"text": PROMPT}))["text"] == ANSWER
        assert ANSWER in "".join([c.content async for c in chat_model.astream(PROMPT)])
    asyncio.run(run_async())


def existing(agents, url):
    """Use the existing agents unmodified. Replace only their setup function in memory."""
    sys.path.insert(0, str(agents / "agents"))
    import _common
    import sc_common
    _common.setup_tracing = lambda *args, **kwargs: None
    sc_common.setup = lambda *args, **kwargs: None
    sc_common.FAKE = os.environ["AGENT_URL"]

    def run(file, *args):
        path = agents / "agents" / (file + ".py")
        sys.argv = [str(path), *args]
        with contextlib.redirect_stdout(io.StringIO()):
            runpy.run_path(str(path), run_name="__main__")
        print("Agent", file, *args, "passed", flush=True)

    for file in ("chat_stream", "tool_agent", "rag", "errors"):
        run(file, "none")
    for provider in ("openai", "anthropic"):
        for case in ("tools", "multi", "chat", "errors"):
            run("sc_langchain", provider, "none", case)


def child():
    blocked = []

    def guard(event, args):
        if event in ("socket.connect", "socket.sendto", "socket.getaddrinfo", "socket.gethostbyname"):
            host, port = (args[1][:2] if event in ("socket.connect", "socket.sendto")
                          else (args[0], args[1] if len(args) > 1 else None))
            if host != HOST or port in (4318, 8000):
                blocked.append(event)
                raise OSError("loopback test")
    sys.addaudithook(guard)
    import qulight
    for mode in ("full", "metadata"):
        assert qulight.init("matrix-" + mode, env_file=".env", capture_content=mode == "full")
        if mode == "full":
            assert not any(name in sys.modules for name in ("litellm", "openai", "ollama", "boto3"))
        try:
            with qulight.span("matrix"):
                adapters(os.environ["MODEL_URL"])
            assert qulight.flush(15), qulight.stats()
            print(mode, qulight.stats(), flush=True)
        finally:
            qulight.shutdown()
    if "TEST_AGENTS" in os.environ:
        assert qulight.init("external-agents", env_file=".env")
        try:
            with qulight.span("matrix"):
                existing(Path(os.environ["TEST_AGENTS"]), os.environ["MODEL_URL"])
            assert qulight.flush(15), qulight.stats()
        finally:
            qulight.shutdown()
    assert not blocked, blocked


@contextlib.contextmanager
def fixture(handler):
    with ThreadingHTTPServer((HOST, 0), handler) as server:
        server.requests = []
        t = threading.Thread(target=server.serve_forever, daemon=True)
        t.start()
        try:
            yield server
        finally:
            server.shutdown()
            t.join(10)


def verify(detail, service):
    spans = detail["spans"]
    models = [s for s in spans if s["kind"] == "llm"]
    counts = Counter(s["provider"] for s in models)
    tools = [s for s in spans if s["kind"] == "tool"]
    agents = [s for s in spans if s["kind"] == "agent" and s["name"] != "matrix"]
    print(service, counts, "tools", len(tools), "graphs", len(agents), flush=True)
    assert len([s for s in spans if not s["parent_span_id"]]) == 1
    assert all(s["parent_span_id"] in {p["span_id"] for p in spans} for s in models + tools)
    if service == "external-agents":
        assert counts["aws.bedrock"] == 7 and len(tools) >= 8 and len(agents) >= 6
        assert sum(s["status"] == "error" for s in models) == 3
        assert "get_weather" in str(detail) and "ask_worker" in str(detail)
        assert {"planner", "worker", "weather_agent"} <= {s["name"] for s in agents}
        return len(models)
    assert counts == {"gcp.gemini": 4, "aws.bedrock": 4, "ollama": 5, "azure.ai.openai": 3, "litellm": 4, "openai": 4}
    assert sum(s["name"] == "langchain.chat" for s in models) == 4
    assert len(tools) == len(agents) == 2
    assert all(s["name"] == "demo" for s in agents)
    assert all(t["parent_span_id"] in {a["span_id"] for a in agents} for t in tools)
    assert sum(s["status"] == "error" for s in models) == 1
    assert KEY not in str(detail)
    assert sum("time_to_first_token_ms" in s["metadata"] for s in models) == 11
    for s in models:
        if s["status"] == "error":
            continue
        assert s["usage"]["total_tokens"] == 20, (s["name"], s["usage"])
        if s["name"] == "bedrock.invoke" and s["metadata"].get("time_to_first_token_ms") is not None:
            assert s["usage"]["cache_read_tokens"] == 3
        if s["provider"] == "gcp.gemini":
            assert s["usage"]["reasoning_tokens"] == 2 and s["usage"]["cache_read_tokens"] == 3
        if service == "matrix-full":
            assert PROMPT in str([detail["content"][i] for i in s["input"]]), s["name"]
            assert ANSWER in str([detail["content"][i] for i in s["output"]]), s["name"]
    if service == "matrix-metadata":
        assert not any(x in str(detail) for x in (PROMPT, ANSWER, "tool-result-"))
    return len(models)


def run(root, binary, agents):
    with socket.socket() as s:
        s.bind((HOST, 0))
        address = f"{HOST}:{s.getsockname()[1]}"
    env = {k: v for k, v in os.environ.items()
           if k.upper() in {"PATH", "SYSTEMROOT", "WINDIR", "COMSPEC"}}
    endpoint = "http://" + address
    if os.environ.get("TIKTOKEN_CACHE_DIR"):
        env["CUSTOM_TIKTOKEN_CACHE_DIR"] = env["TIKTOKEN_CACHE_DIR"] = os.environ["TIKTOKEN_CACHE_DIR"]
    env.update(HOME=str(root), USERPROFILE=str(root), TEMP=str(root), TMP=str(root),
               QULIGHT_CONFIG=str(root / "qulight.toml"), QULIGHT_HOOK_CONFIG=str(root / "hook.toml"),
               QULIGHT_ENDPOINT=endpoint, QULIGHT_EXIT_ON_STDIN_EOF="1", NO_PROXY=HOST,
               AWS_EC2_METADATA_DISABLED="true", AWS_DEFAULT_REGION="us-east-1",
               AWS_CONFIG_FILE=str(root / "aws-config"), AWS_SHARED_CREDENTIALS_FILE=str(root / "aws-creds"),
               AWS_ACCESS_KEY_ID="dummy", AWS_SECRET_ACCESS_KEY="dummy",
               LITELLM_LOCAL_MODEL_COST_MAP="True", LITELLM_TELEMETRY="False",
               LANGSMITH_TRACING="false", HF_HUB_OFFLINE="1", TOKENIZERS_PARALLELISM="false")
    (root / "qulight.toml").write_text("# isolated")
    (root / "requirements.txt").write_text("google-genai\nboto3\nollama\nlitellm\nlangchain-openai\nlanggraph\n")
    (root / "agent.py").write_bytes(Path(__file__).read_bytes())

    def cli(*args):
        return json.loads(subprocess.check_output([binary, *args, "--json"], env=env, cwd=root, timeout=35))

    with subprocess.Popen([binary, "serve", "--data-dir", str(root / "data"),
                           "--http-listen", address, "--grpc-listen", "off", "--updates", "off"],
                          env=env, cwd=root, stdin=subprocess.PIPE) as process, contextlib.ExitStack() as stack:
        try:
            opener = build_opener(ProxyHandler({}))
            for _ in range(200):
                try:
                    with opener.open(endpoint + "/health", timeout=1):
                        break
                except OSError:
                    time.sleep(.05)
            else:
                raise RuntimeError("Qulight failed to start")
            plan = cli("init")
            assert [step["recipe"] for step in plan["steps"]] == ["python-qulight"]
            check = cli("init", "--install-python", "--write", "--check", "--service", "matrix-full")
            assert check["check"]["stored"]
            model = stack.enter_context(fixture(Model))
            env["AWS_ENDPOINT_URL_BEDROCK_RUNTIME"] = env["MODEL_URL"] = f"http://{HOST}:{model.server_port}"
            ledger = root / "fixture.jsonl"
            if agents:
                sys.path.insert(0, str(agents / "tools"))
                import fakemodel
                fakemodel.LEDGER = str(ledger)
                extra = stack.enter_context(fixture(fakemodel.H))
                env.update(TEST_AGENTS=str(agents), AGENT_URL=f"http://{HOST}:{extra.server_port}")
            subprocess.run([sys.executable, "-E", "-s", "-B", "agent.py", "--child"],
                           cwd=root, env=env, check=True, timeout=400)
            requests = len(model.requests) + (len(ledger.read_text().splitlines()) if agents else 0)
            traced = 0
            for service in ["matrix-full", "matrix-metadata"] + (["external-agents"] if agents else []):
                rows = cli("traces", "list", "--service", service)["data"]
                assert len(rows) == 1, (service, len(rows))
                trace_id = rows[0]["trace_id"]
                traced += verify(cli("traces", "show", trace_id, "--format", "json"), service)
                if service == "matrix-full":
                    assert cli("init", "--service", service, "--after-check", check["check"]["trace_id"],
                               "--verify-trace", trace_id)["application"]["verified"]
            assert requests == traced, (requests, traced)
            print("Verified", traced, "spans against", requests, "loopback model requests")
        finally:
            process.stdin.close()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()


if __name__ == "__main__":
    if sys.prefix == sys.base_prefix or not __debug__:
        raise SystemExit("Use a disposable virtual environment without -O.")
    if sys.argv[1:] == ["--child"]:
        child()
    else:
        parser = argparse.ArgumentParser()
        parser.add_argument("binary", type=Path)
        parser.add_argument("--agents", type=Path)
        args = parser.parse_args()
        with tempfile.TemporaryDirectory(prefix="qulight-adapters-") as directory:
            run(Path(directory), args.binary.resolve(), args.agents.resolve() if args.agents else None)
