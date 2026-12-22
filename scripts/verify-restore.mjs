// Compare two stopped data directories. Node 22+, no dependencies.
// node scripts/verify-restore.mjs SOURCE RESTORED
// Run BEFORE starting the copy. Does not print filenames or file contents.
import {createReadStream} from 'node:fs';
import {lstat, readdir, realpath} from 'node:fs/promises';
import {createHash} from 'node:crypto';
import {join, relative, isAbsolute} from 'node:path';
import assert from 'node:assert/strict';

async function checksum(path) {
  const hash=createHash('sha256');
  for await (const buf of createReadStream(path)) hash.update(buf);
  return hash.digest('hex');
}

async function directory(root) {
  const files = new Map();
  async function visit(sub) {
    for(const entry of await readdir(join(root,sub),{withFileTypes:true})) {
      const name=join(sub,entry.name);
      if(entry.isDirectory()) await visit(name);
      else if(entry.isFile()) {
        const file=join(root,name);
        const before=await lstat(file,{bigint:true});
        const digest=await checksum(file);
        const after=await lstat(file,{bigint:true});
        assert.ok(before.mtimeNs===after.mtimeNs && before.size===after.size, 'A file changed while reading. Stop both servers.');
        files.set(name,{digest,dev:after.dev,ino:after.ino});
      } else throw Error('Unexpected link or special file. Use an isolated copy with regular files.');
    }
  }
  await visit('');
  assert.ok(files.has('catalog.db'),'No catalog.db. Select the complete server data folder.');
  return files;
}

async function verify() {
  const args=process.argv.slice(2);
  assert.equal(args.length,2,'Pass the source and restored data folders before starting either.');
  const [source,copy]=await Promise.all(args.map(p=>realpath(p)));
  const separate=(a,b)=>{const r=relative(a,b);return isAbsolute(r)||/^\.\.([/\\]|$)/.test(r);};
  assert.ok(separate(source,copy)&&separate(copy,source),'Use independent, non-nested data folders.');
  const a=await directory(source);
  const b=await directory(copy);
  let different=0,missing=0,shared=0;
  for(const [key,info] of a){
    const restored=b.get(key);
    if(!restored) {missing++;continue;}
    if(info.digest!==restored.digest) different++;
    if(info.ino && info.ino===restored.ino && info.dev===restored.dev) shared++;
  }
  const extra=b.size-a.size+missing;
  console.log({files:a.size,missing,extra,different,shared});
  if(missing||extra||different||shared)throw Error('Restore verification failed. Keep the source and retry with a fresh copy.');
  console.log('Local data files match. Check external configuration, remote objects and sample traces separately.');
}
verify().catch(e=>{console.error(e.code && e.path ? 'Cannot read backup files: '+e.code : e.message); process.exitCode=1;});
