"""What Qulight keeps when two different spans of one request share a trace and span id.

Usage: python same-id.py <path to the qulight binary>
Starts a temporary server on 127.0.0.1:14418, sends 3 spans with 2 distinct ids (the shape
of the repeats in results/ids.json), prints the stored trace, and removes everything.
"""
import json,os,subprocess,time,urllib.request,shutil,tempfile,sys
exe=os.path.abspath(sys.argv[1])
d=tempfile.mkdtemp(prefix="pldup-"); base="http://127.0.0.1:14418"
A=lambda **k:[{"key":x.replace("__","."),"value":{"intValue":str(v)} if isinstance(v,int) else {"stringValue":v}} for x,v in k.items()]
t="f948040d5490dbddbc6a1cb9c813e9d0"; w="5d1c6f72b78da8dd"; n="1111111111111111"
s0=int(time.time())*10**9-10**10
def sp(i,p,name,kind,a): return {"traceId":t,"spanId":i,"parentSpanId":p,"name":name,"kind":kind,"startTimeUnixNano":str(s0),"endTimeUnixNano":str(s0+6*10**9),"attributes":a}
spans=[sp(w,"","invoke_swarm",3,A(gen_ai__operation__name="invoke_swarm",gen_ai__provider__name="strands-agents",session__id="s1",only_first="yes")),
 sp(n,w,"execute_node",1,A(gen_ai__operation__name="execute_node",gen_ai__provider__name="strands-agents")),
 sp(w,n,"invoke_agent support_agent",1,A(gen_ai__operation__name="invoke_agent",gen_ai__provider__name="strands-agents",gen_ai__agent__name="support_agent",gen_ai__request__model="gpt-4o",session__id="s1",gen_ai__usage__input_tokens=11,gen_ai__usage__output_tokens=7,gen_ai__system_instructions='[{"type":"text","content":"be kind"}]',only_second="yes"))]
body={"resourceSpans":[{"resource":{"attributes":[]},"scopeSpans":[{"scope":{"name":"strands.telemetry.tracer"},"spans":spans}]}]}
p=subprocess.Popen([exe,"serve","--data-dir",d,"--http-listen","127.0.0.1:14418","--grpc-listen","off"],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
def get(u,b=None):
    r=urllib.request.Request(base+u,data=b and json.dumps(b).encode(),headers={"Content-Type":"application/json"}); return urllib.request.urlopen(r,timeout=20).read().decode()
try:
    for _ in range(60):
        try: get("/health"); break
        except Exception: time.sleep(.5)
    print("ingest answer:",get("/v1/traces",body))
    time.sleep(3)
    print(json.dumps(json.loads(get("/api/v1/traces/"+t)),indent=1))
    print("usage:",get("/api/v1/usage?from=2026-01-01&to=2026-12-31")[:700])
finally:
    p.kill(); p.wait(); shutil.rmtree(d,ignore_errors=True)
