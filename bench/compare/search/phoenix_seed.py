"""Send exactly one seed span to an isolated Phoenix 23.2 installation."""
import os
from urllib.request import Request, urlopen

from opentelemetry.proto.collector.trace.v1.trace_service_pb2 import ExportTraceServiceRequest

with open('/seed/corpus.tsv', encoding='ascii') as src:
    tid, ts, prompt = next(src).rstrip().split('\t')
request = ExportTraceServiceRequest()
resource = request.resource_spans.add()
resource.resource.attributes.add(key='openinference.project.name').value.string_value = 'default'
scope = resource.scope_spans.add()
scope.scope.name = 'manual'
span = scope.spans.add(trace_id=bytes.fromhex(tid), span_id=bytes.fromhex(tid[16:]),
                       name='chat', kind=3, start_time_unix_nano=int(ts)*1000000,
                       end_time_unix_nano=(int(ts)+50)*1000000)
for k,v in [('input.value',prompt), ('openinference.span.kind','LLM'), ('llm.model_name','synthetic')]:
    span.attributes.add(key=k).value.string_value = v
post = Request('http://127.0.0.1:6006/v1/traces', request.SerializeToString(), {
    'Content-Type': 'application/x-protobuf',
    'Authorization': 'Bearer ' + os.environ['PHOENIX_ADMIN_SECRET']})
with urlopen(post,timeout=30) as response:
    if response.status != 200:
        raise SystemExit('Phoenix rejected fixture')
