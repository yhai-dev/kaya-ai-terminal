import test from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {summarizeG2} from './g2-metrics.mjs';

// 加载实际账本逻辑，仅以受控内存文件代替同步文件系统，构造真实部分写、fsync 和 close 失败。
function memoryLedger(){
 const source=readFileSync(new URL('./g2-slow-ledger.mjs',import.meta.url),'utf8')
  .replace(/^import .*;\n/gm,'').replace(/export (const|function) /g,'$1 ');
 let bytes=Buffer.alloc(0),mode=null,stage=0,writes=0;
 const first=new Error('first IO failure'),later=new Error('later close failure');
 const fake={
  openSync:()=>1,
  writeSync:(_fd,buffer,offset,length)=>{writes++;if(mode==='partial'&&stage++>0)throw first;const n=mode==='partial'?Math.min(4,length):length;bytes=Buffer.concat([bytes,buffer.subarray(offset,offset+n)]);return n;},
  fsyncSync:()=>{if(mode==='fsync'||mode==='fsync-and-close')throw first;},
  closeSync:()=>{if(mode==='close')throw first;if(mode==='fsync-and-close')throw later;},
  constants:{O_WRONLY:1,O_CREAT:2,O_EXCL:4,O_APPEND:8},summarizeG2,
 };
 const api=Function(...Object.keys(fake),`${source}\nreturn {createSlowLedger,recoverSlowLedger};`)(...Object.values(fake));
 return {...api,fail:(value)=>{mode=value;stage=0;},reset:()=>{mode=null;},data:()=>bytes.toString(),writes:()=>writes,first};
}
const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
const hashes=['a'.repeat(64)];
const anchors=['kimi-code','codex','claude-code','opencode'].flatMap((agent_id,j)=>[0,1].map((i)=>({agent_id,identity_tag:(j*2+i+1).toString(16).padStart(64,'0')})));
for(const mode of ['partial','fsync','close','fsync-and-close'])test(`写入故障 ${mode} 使句柄终止，保留首个错误`,()=>{
 const mem=memoryLedger(),ledger=mem.createSlowLedger({path:'memory',groups:[group],contract_sha256:hashes,batch:{agent:'codex',index:1,size:5}});
 mem.fail(mode);
 assert.throws(()=>ledger.setup(anchors,1),(error)=>error===mem.first);
 const after=mem.data(),writes=mem.writes();mem.reset();
 for(const mutation of [()=>ledger.setup(anchors,1),()=>ledger.closed('invalid',2),()=>ledger.teardown(2),()=>ledger.start(null,'invalid'),()=>ledger.finish(null),()=>ledger.sampleClosed('invalid',2)]){
  assert.throws(mutation,(error)=>error===mem.first);
 }
 assert.equal(mem.data(),after);assert.equal(mem.writes(),writes);
 // 完整行即使已写出也不代表 fsync 成功；恢复只读取已存在的原始内容。
 const recovered=mem.recoverSlowLedger(after,[group],hashes);
 assert.equal(recovered.attempts.length,0);
});

test('started 已写入并 fsync 后 close 失败，重试不能复制同一登记',()=>{
 const mem=memoryLedger(),ledger=mem.createSlowLedger({path:'memory',groups:[group],contract_sha256:hashes,batch:{agent:'codex',index:1,size:5}});
 ledger.setup(anchors,1);anchors.forEach((a,i)=>ledger.closed(a.identity_tag,i+2));ledger.teardown(10);
 const attempt={id:'a',instance:'i',group,expected:'unknown',observed:'unknown',truth_ms:null,observed_ms:null,safety:null};
 mem.fail('close');assert.throws(()=>ledger.start(attempt,'menu_settlement_and_os_identity'),(error)=>error===mem.first);
 const raw=mem.data();mem.reset();assert.throws(()=>ledger.start(attempt,'menu_settlement_and_os_identity'),(error)=>error===mem.first);
 assert.equal(mem.data(),raw);
 const recovered=mem.recoverSlowLedger(raw,[group],hashes);
 assert.equal(recovered.attempts.length,1);assert.equal(recovered.unfinished,1);assert.equal(recovered.attempts[0].observed,'unknown');
});
