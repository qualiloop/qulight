// Standalone synthetic OTLP experiment. Node 22+, no packages or external traffic.
// node scripts/experiment-attributes.mjs path/to/qulight
import assert from 'node:assert/strict';
import {spawn, execFileSync} from 'node:child_process';
import {mkdtempSync, writeFileSync, rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join, resolve} from 'node:path';
import {createServer} from 'node:net';
import {once} from 'node:events';
import {setTimeout as wait} from 'node:timers/promises';

const attr = (key, stringValue) => ({key, value: {stringValue}});
const marker = 'synthetic-private-value';
const start = Date.now();
function batch(service, spans) {
  return {resourceSpans: [{resource: {attributes: [attr('service.name', service)]}, scopeSpans: [{spans}]}]};
}
const input = batch('synthetic', Array.from({length: 32}, (_, i) => ({
  traceId: (i+1).toString(16).padStart(32,'0'), spanId: '0000000000000001',
  kind: 3, name: marker, startTimeUnixNano: String(start-5)+'000000', endTimeUnixNano: String(start)+'000000',
  status: {code: 2, message: marker},
  attributes: [attr('request.id', 'ref-'+(i%16)), attr('gen_ai.operation.name','chat'),
    attr('gen_ai.request.model','gpt-4o-mini'), attr('input.value', marker),
    {key:'nested', value:{arrayValue:{values:[{stringValue:marker}]}}}],
  events: [{name:marker, attributes:[attr('secret',marker)]}]
})));
input.resourceSpans[0].resource.attributes.push(attr('sensitive',marker));

// This prototype accepts only this synthetic JSON trace schema. Build a new
// message rather than walking and modifying arbitrary data in place.
function structural(x) {
  assert.deepEqual(Object.keys(x),['resourceSpans']);
  const out=[];
  for(const r of x.resourceSpans) for(const scope of r.scopeSpans) for(const s of scope.spans) {
    assert.match(s.traceId,/^[a-f0-9]{32}$/);
    assert.match(s.spanId,/^[a-f0-9]{16}$/);
    assert.match(s.startTimeUnixNano,/^[0-9]{19}$/);
    assert.match(s.endTimeUnixNano,/^[0-9]{19}$/);
    assert.ok([0,1,2].includes(s.status.code));
    out.push({traceId:s.traceId, spanId:s.spanId, name:'operation', status:{code:s.status.code},
      startTimeUnixNano:s.startTimeUnixNano, endTimeUnixNano:s.endTimeUnixNano});
  }
  return batch('structural',out);
}
const clean=structural(input);
assert.throws(()=>structural({resourceLogs:[]}));
assert.throws(()=>structural({resourceMetrics:[]}));
assert.ok(!JSON.stringify(clean).includes(marker));
assert.ok(!JSON.stringify(clean).includes('ref-'));
const bin=resolve(process.argv[2]);
const tmp=mkdtempSync(join(tmpdir(),'ql-experiment-'));
try {
  for(const [service,payload] of [['synthetic',input],['structural',clean]]) {
    const listener=createServer().listen(0,'127.0.0.1');
    await once(listener,'listening');
    const addr='127.0.0.1:'+listener.address().port;
    await new Promise(r=>listener.close(r));
    const url='http://'+addr;
    const env={...Object.fromEntries(Object.entries(process.env).filter(([k])=>/^(PATH|SYSTEMROOT|WINDIR|TEMP|TMP)$/i.test(k))),
      HOME:tmp,USERPROFILE:tmp,QULIGHT_CONFIG:join(tmp,'test.toml'),QULIGHT_HOOK_CONFIG:join(tmp,'hook.toml'),
      QULIGHT_ENDPOINT:url,NO_PROXY:'127.0.0.1',QULIGHT_EXIT_ON_STDIN_EOF:'1'};
    writeFileSync(env.QULIGHT_CONFIG,'# test only\n');
    const child=spawn(bin,['serve','--http-listen',addr,'--grpc-listen','off','--data-dir',join(tmp,service),'--updates','off'],{cwd:tmp,env,windowsHide:true,stdio:['pipe','ignore','ignore']});
    const exited=once(child,'exit');
    try {
      for(let i=0;i<100;i++){
        assert.equal(child.exitCode,null);
        try {if((await fetch(url+'/health')).ok)break;}catch{}
        await wait(50);
      }
      const post=await fetch(url+'/v1/traces',{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify(payload)});
      assert.equal(post.status,200);
      const run=(...args)=>execFileSync(bin,args,{cwd:tmp,env,encoding:'utf8',timeout:20000});
      const exported=run('export','--service',service,'--format','jsonl');
      const rows=exported.trim().split('\n').map(line=>JSON.parse(line));
      assert.equal(rows.length,32);
      assert.equal(exported.includes(marker),service==='synthetic');
      assert.ok(rows.every(r=>r.status==='error' && r.duration_ms===5));
      const index=new Map();
      const field = row=>row.metadata?.attributes?.['request.id'];
      for (const row of rows) {
        const id=field(row);
        if (typeof id!=='string') continue;
        if (!index.has(id)) index.set(id,new Set());
        index.get(id).add(row.trace_id);
      }
      const hits = rows.filter(r=>field(r)==='ref-7').map(r=>r.trace_id);
      assert.deepEqual([...(index.get('ref-7') || [])],hits);
      assert.equal(hits.length,service==='synthetic'?2:0);
      const q=JSON.parse(run('traces','list','--q','ref-7','--json'));
      assert.equal(q.data.length,0);
      console.log({service,rows:rows.length,attributeHits:hits.length,keys:index.size,contentHits:q.data.length,markerInExport:exported.includes(marker)});
    } finally {
      child.stdin.end();
      const timer=setTimeout(()=>child.kill(),4000);
      await exited;
      clearTimeout(timer);
    }
  }
} finally {rmSync(tmp,{recursive:true,force:true,maxRetries:4});}
