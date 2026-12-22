"""Local CLI regression. Run with -I in the same venv as test-native-qa.py."""
import contextlib
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
from urllib.request import build_opener, ProxyHandler


def agent():
    def guard(event, args):
        if event in ("socket.connect", "socket.getaddrinfo"):
            host = args[1][0] if event == "socket.connect" else args[0]
            if host != "127.0.0.1":
                raise RuntimeError("Only loopback allowed")
    sys.addaudithook(guard)
    import qulight
    assert qulight.init("probe", env_file=".env", provider_overrides={"127.0.0.1": "aws.bedrock"})
    from openai import OpenAI, InternalServerError
    from anthropic import Anthropic

    @qulight.tool
    def search(query):
        qulight.current_span().set_attribute("cache.hit", True)
        return "synthetic"

    url, failure, scripted = sys.argv[2:]
    tool = {"name": "search", "description": "test", "parameters": {"type": "object"}}
    messages = [{"role": "user", "content": "test"}]
    with OpenAI(base_url=url + "/v1", api_key="dummy", timeout=5, max_retries=0) as client:
        with qulight.span("turn", agent="qa-agent", route="/chat", session_id="session") as turn:
            turn.input("Synthetic preview marker")
            args = dict(model="gpt-4o", tools=[dict(type="function", **tool)], reasoning={"effort":"low"})
            first = client.responses.create(input="test", **args)
            call = first.output[0]
            assert call.name == "search"
            result = search(**json.loads(call.arguments))
            final = client.responses.create(
                previous_response_id=first.id, tool_choice="none",
                input=[dict(type="function_call_output", call_id=call.call_id, output=result)], **args)
            assert final.output_text == "Local test complete."
            assert first.id != final.id
        assert qulight.current_span() is None
        assert qulight.flush()
        qulight.shutdown()
        fields = dict(model="gpt-4o", tools=[dict(type="function", function=tool)], messages=messages)
        assert client.chat.completions.create(**fields).choices[0].message.tool_calls[0].function.name == "search"
        chunks = list(client.chat.completions.create(stream=True, **fields))
        assert chunks[0].choices[0].delta.tool_calls[0].function.name == "search"
        with client.responses.stream(input="test", **args) as stream:
            assert stream.get_final_response().output[0].name == "search"
        with client.responses.stream(input="test", tool_choice="none", **args) as stream:
            assert stream.get_final_response().output_text == "Local test complete."
    with Anthropic(base_url=url, api_key="dummy", timeout=5, max_retries=0) as client:
        fields = dict(model="claude", max_tokens=20, messages=messages,
                      tools=[dict(name="search",input_schema={"type":"object"})])
        tool_use = client.messages.create(**fields).content[0]
        assert tool_use.name == "search"
        with client.messages.stream(**fields) as stream:
            assert stream.get_final_message().content[0].input["query"] == "synthetic test"
        messages.append(dict(role="assistant", content=[tool_use]))
        messages.append(dict(role="user", content=[dict(type="tool_result", tool_use_id=tool_use.id, content="ok")]))
        assert client.messages.create(**fields).stop_reason == "end_turn"
    assert qulight.init("priced", env_file=".env", provider_overrides={"127.0.0.1": "aws.bedrock"})
    with OpenAI(base_url=scripted + "/openai/v1", api_key="dummy", timeout=5, max_retries=1) as client:
        ids = set()
        for session, expected in [("one", "first"), ("two", "second")]:
            with qulight.span("answer", session_id=session, agent="qa-agent"):
                response = client.responses.create(model="synthetic-priced", input="test")
                assert response.output_text == expected
                ids.add(response.id)
        assert len(ids) == 2
    assert qulight.flush()
    qulight.shutdown()
    assert qulight.init("outcomes", env_file=".env")
    for name in ["recovered-turn","failed-turn"]:
        with qulight.span(name, session_id="outcomes") as parent:
            with qulight.span("lookup", kind="tool") as child:
                child.error("tool_failed")
            if name == "failed-turn":
                parent.error("unavailable")
    assert qulight.flush()
    qulight.shutdown()
    assert qulight.init("failure", env_file=".env")
    with OpenAI(base_url=failure + "/v1", api_key="dummy", timeout=5, max_retries=2) as client:
        try:
            client.responses.create(model="gpt-4o", input="test")
        except InternalServerError:
            pass
        else:
            raise AssertionError("expected HTTP 500")
    assert qulight.flush()
    qulight.shutdown()


def run(binary, root):
    env = {k:v for k,v in os.environ.items() if k.upper() in {"WINDIR","SYSTEMROOT","COMSPEC","PATH"}}
    env.update(HOME=str(root), USERPROFILE=str(root), LOCALAPPDATA=str(root), TEMP=str(root),
               TMP=str(root), TMPDIR=str(root), NO_PROXY="127.0.0.1", QULIGHT_EXIT_ON_STDIN_EOF="1",
               QULIGHT_HOOK_CONFIG=str(root/"hook.toml"), QULIGHT_CONFIG=str(root/"config.toml"))
    (root/"config.toml").write_text("# isolated\n")
    (root/"steps.json").write_text(json.dumps([{"fail":503},{"reply":"first"},{"reply":"second"}]))
    (root/"prices.json").write_text(json.dumps({"models":[{"id":"synthetic-priced",
        "provider":"aws.bedrock","host":"127.0.0.1","input":0.125,"output":0.5}]}))
    project = root/"app"
    project.mkdir()
    (project/"requirements.txt").write_text("openai\n")
    (project/"agent.py").write_bytes(Path(__file__).read_bytes())
    with socket.socket() as sock:
        sock.bind(("127.0.0.1",0))
        address = "127.0.0.1:" + str(sock.getsockname()[1])
    endpoint = "http://" + address
    (project/".env").write_text("QULIGHT_TRACE_ENDPOINT=" + endpoint + "\n")
    def cli(*args):
        return json.loads(subprocess.check_output([binary,*args,"--json"], cwd=root, env=env, timeout=30))

    @contextlib.contextmanager
    def start(*args):
        with subprocess.Popen([binary,*args],cwd=root,env=env,stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE,text=True) as child:
            try:
                yield child
            finally:
                if args[0] == "serve":
                    child.stdin.close()
                else:
                    child.terminate()
                try:
                    child.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    child.kill()

    with contextlib.ExitStack() as stack:
        server = stack.enter_context(start("serve","--data-dir",str(root/"data"),"--http-listen",
                                           address,"--grpc-listen","off","--updates","off",
                                           "--prices",str(root/"prices.json")))
        opener = build_opener(ProxyHandler({}))
        for _ in range(150):
            if server.poll() is not None:
                raise RuntimeError("Server exited")
            try:
                with opener.open(endpoint+"/health",timeout=1):
                    break
            except OSError:
                time.sleep(.05)
        else:
            raise RuntimeError("Server startup failed")
        urls = [stack.enter_context(start("fake-model",*args)).stdout.readline().strip()
                for args in [("--tool","search"),("--fail","500"),("--script","steps.json")]]
        assert all(url.startswith("http://127.0.0.1:") for url in urls)
        setup = cli("init","--dir","app","--service","probe","--install-python","--check")
        assert setup["check"]["stored"]
        failed_check = cli("init","--dir","app","--service","failure","--check")["check"]
        assert failed_check["stored"]
        status = cli("status","--project-dir","app")
        assert status["revision"] == status["cli_revision"] and not status["build_warning"]
        assert setup["steps"][0]["progress"]["packages"] == "not_required"
        subprocess.run([sys.executable,"-E","-s","-B","agent.py","--child",*urls],
                       env=env,cwd=project,timeout=320,check=True)
        def trace(service):
            rows = cli("traces","list","--project-dir","app","--service",service)["data"]
            assert len(rows)==1
            tid = rows[0]["trace_id"]
            return tid,cli("traces","show",tid,"--project-dir","app","--format","json")["spans"]
        tid, spans = trace("probe")
        result = cli("init","--dir","app","--service","probe","--after-check",setup["check"]["trace_id"],
                     "--verify-trace",tid,"--expect-tool","search","--expect-models","2","--expect-session")
        assert result["application"]["verified"],result["application"]
        coverage = result["application"]["coverage"]
        assert coverage["with_tokens"] == 2 and coverage["duplicates"] == 0
        assert coverage["with_cost"] == 0 and "--prices" in str(result["application"]["warnings"])
        def traces(service, *opts):
            return cli("traces","list","--project-dir","app","--service",service,*opts)["data"]
        row = traces("probe")[0]
        assert "prompt_preview" not in row and row["usage"]["total_tokens"] == 34
        assert row["cost_usd"] is None and row["pricing_incomplete"]
        for opts in [(), ("--preview","prompt")]:
            turns = {r["name"]:r for r in traces("outcomes", *opts)}
            assert turns["recovered-turn"]["recovered"] and turns["recovered-turn"]["error_count"] == 1, turns
            assert not turns["failed-turn"].get("recovered") and turns["failed-turn"]["error_count"] == 2
        session = cli("sessions", "show", "outcomes","--format","json","--project-dir","app")
        assert [r["name"] for r in session["traces"] if r.get("recovered")] == ["recovered-turn"]
        preview = traces("probe","--preview","prompt")[0]
        assert preview["prompt_preview"] == "Synthetic preview marker" and "qa-agent" in preview["agents"]
        paid = traces("priced")
        assert {s["session_id"] for s in paid} == {"one", "two"} and len(paid)==2
        assert all(s["usage"]["total_tokens"] == 17 and abs(s["cost_usd"]-0.000004)<1e-10 for s in paid), paid
        def human(*args):
            return subprocess.check_output([binary,*args,"--project-dir","app"], cwd=root, env=env, timeout=30).decode()
        assert "<$0.0001" in human("traces","list","--service","priced")
        assert len(spans)==4
        for s in spans:
            meta = s["metadata"]
            if s["kind"]=="llm":
                assert s["provider"]=="aws.bedrock" and s["cost_usd"] is None
                assert meta["server_address"]=="127.0.0.1"
                assert meta["attributes"]["qulight.client.sdk"] == "openai"
                assert meta["correlation"]["request_id"].startswith("resp_")
                assert meta["attributes"]["gen_ai.request.reasoning_effort"]=="low"
                assert meta["finish_reasons"] == ["completed"]
            elif s["kind"]=="tool":
                assert meta["attributes"]["cache.hit"]
            else:
                assert meta["agent"]["name"]=="qa-agent" and meta["attributes"]["http.route"]=="/chat"
        assert any(s["metadata"].get("attributes",{}).get("gen_ai.request.tool_choice")=="none" for s in spans)
        failed_id, failed = trace("failure")
        text = human("traces","show",failed_id)
        assert "HTTP 500" in text and "retries 2" in text and "InternalServerError" in text, text
        report = cli("init","--dir","app","--service","failure","--after-check",failed_check["trace_id"],
                     "--verify-trace",failed_id)["application"]
        assert report.get("coverage",{}).get("with_tokens") == 0 and report["warnings"],report
        assert len(failed)==1 and "missing_usage" in failed[0]["flags"]
        meta = failed[0]["metadata"]
        assert meta["attributes"]["qulight.error.summary"] == "HTTP 500 Internal Server Error"
        retries = [e for e in meta["events"] if e["name"] == "gen_ai.client.retry"]
        assert len(retries) == 2 and all(e["attributes"]["retry.delay_ms"] > 0 for e in retries)
        print("Verified local tools, streaming, turn structure, host override, usage and retry events.")


if __name__ == "__main__":
    if sys.prefix == sys.base_prefix or not __debug__:
        raise SystemExit("Use a venv without -O.")
    if sys.argv[1] == "--child":
        agent()
    else:
        with tempfile.TemporaryDirectory(prefix="qulight-setup-") as folder:
            run(Path(sys.argv[1]).resolve(),Path(folder))
