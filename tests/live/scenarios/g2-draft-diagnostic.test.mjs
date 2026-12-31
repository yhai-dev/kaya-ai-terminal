import {test} from 'node:test';
import assert from 'node:assert/strict';
import {measureDraftDiagnostic,createDraftDiagnosticRecorder,runG2DraftDiagnostic} from './g2-draft-diagnostic.mjs';
import {mkdtempSync,writeFileSync,readFileSync,rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {createHash} from 'node:crypto';
const identity={pane_id:'p',session_id:'s',generation:'1:2',agent_id:'codex'};
const marker='g2-0123456789abcdef0123456789abcdef';
const frame={epoch:'e',revision:'2',gap:false,initialized:true,instances:[{...identity,activity:'unknown'}]};
const make=(patch={})=>{let t=100;let erased=0;return {identity,marker,ready:async()=>true,verify:async()=>true,acquire:async()=>true,authorize:async()=>true,markerPresent:async()=>true,type:async()=>{},backspace:async()=>{erased++;},noRequests:()=>true,
 checkpoint:async()=>({reason:'ready',checkpoint:{epoch:'e',revision:'2',age_ms:1,input_state:'unknown',activity:'unknown',marker:true}}),read:async()=>frame,now:()=>t,sleep:async()=>{t+=10;},timeoutMs:40,getErased:()=>erased,...patch};};
test('精确新鲜复合帧的生产 Unknown 与无证明区分，清理只删确定 marker',async()=>{
 const c=make();let n=0;c.now=()=>n++===0?100:110;
 const result=await measureDraftDiagnostic(c);
 assert.equal(result.status,'frame_proven');assert.equal(result.input_state,'unknown');assert.equal(result.cleanup,'verified');assert.equal(c.getErased(),marker.length);
});
test('诊断 proof 上界包含后续实例及 marker 复核',async()=>{
 let t=110,clockCalls=0,checks=0;
 const result=await measureDraftDiagnostic(make({now:()=>++clockCalls===1?100:t,verify:async()=>{if(++checks===3)t=140;return true;}}));
 assert.equal(result.status,'frame_proven');assert.equal(result.proof.observed_ms,140);
});
test('同帧布局仅保留闭集来源诊断',async()=>{
 let n=0;
 const c=make();
 const result=await measureDraftDiagnostic(make({
   now:()=>n++===0?100:110,
   checkpoint:async()=>({...await c.checkpoint(),layout:'footer_missing'}),
 }));
 assert.equal(result.status,'frame_proven');
 assert.equal(result.ready_checkpoints[0].layout,'footer_missing');
});
test('没有复合帧是独立 no_composite_proof，不能伪造 Unknown 帧',async()=>{
 const result=await measureDraftDiagnostic(make({checkpoint:async()=>({reason:'feed_capture_missing',checkpoint:null})}));
 assert.equal(result.status,'no_composite_proof');assert.equal(result.input_state,null);assert.equal(result.proof,null);
 assert.equal(result.checkpoint_reason,'feed_capture_missing');
 assert.ok(result.checkpoint_reason_counts.feed_capture_missing>=1);
});
test('同次多个 ready 里旧源帧与后续新鲜帧分别计数',async()=>{
 const result=await measureDraftDiagnostic(make());
 assert.equal(result.status,'frame_proven');assert.equal(result.checkpoint_reason_counts.ready,2);assert.equal(result.collector_counts.stale_source,1);
});
test('同次 ready 已证明帧时，即使后续 feed 换水位也保留其 input_state',async()=>{
 let n=0,t=110;
 const result=await measureDraftDiagnostic(make({timeoutMs:40,now:()=>n++===0?100:t,sleep:async()=>{t=150;},read:async()=>({...frame,revision:'3'})}));
 assert.equal(result.status,'no_composite_proof');assert.equal(result.collector_counts.feed_mismatch,1);
 assert.equal(result.ready_checkpoints.length,1);assert.equal(result.ready_checkpoints[0].input_state,'unknown');
});
test('复合帧后原实例复核失败单列采集原因，不误报生产 Unknown',async()=>{
 let checks=0,n=0;
 const result=await measureDraftDiagnostic(make({now:()=>n++===0?100:110,verify:async()=>++checks!==3}));
 assert.equal(result.status,'no_composite_proof');assert.equal(result.input_state,null);assert.equal(result.collector_counts.identity_unproven,1);
});
test('同次 checkpoint 已返回后 feed 失败，保留原 reason 并单列读取失败',async()=>{
 let n=0;
 const result=await measureDraftDiagnostic(make({now:()=>n++===0?100:110,read:async()=>{throw new Error('private');}}));
 assert.equal(result.checkpoint_reason,'ready');assert.equal(result.checkpoint_reason_counts.ready,1);assert.equal(result.collector_counts.feed_read_failed,1);
});
test('超出观察预算与时钟倒退分开计数',async()=>{
 let n=0;
 const result=await measureDraftDiagnostic(make({timeoutMs:40,now:()=>[100,110,120,150][Math.min(n++,3)]}));
 assert.equal(result.collector_counts.budget_expired,1);assert.equal(result.collector_counts.clock_invalid,undefined);
});
test('租约不可用零输入；marker 未证则不盲目删除',async()=>{
 let writes=0;
 const excluded=await measureDraftDiagnostic(make({acquire:async()=>false,type:async()=>{writes++;}}));
 assert.equal(excluded.status,'pane_excluded');assert.equal(writes,0);
 const uncertain=make({markerPresent:async()=>false,type:async()=>{writes++;}});
 const result=await measureDraftDiagnostic(uncertain);
 assert.equal(result.cleanup,'unproven');assert.equal(result.cleanup_reason,'marker_unproven');assert.equal(uncertain.getErased(),0);
});
test('缺少 run 级共享 guard 时场景在任何桌面动作前拒绝',async()=>{
 await assert.rejects(runG2DraftDiagnostic({}),/verify_g2_guard_missing/);
});
test('诊断记录区分证明的 Unknown 与无证明，严格拒绝正文和旧帧',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-draft-'));
 try {
  const contract=join(dir,'contract');writeFileSync(contract,'frozen');const hash=createHash('sha256').update('frozen').digest('hex');
  const path=join(dir,'out');const record=createDraftDiagnosticRecorder({path,contracts:[{path:contract,sha256:hash}]});
  const row={agent_id:'codex',version:'0.172.0',attempted:true,status:'frame_proven',checkpoint_reason:'ready',checkpoint_reason_counts:{ready:2},collector_counts:{stale_source:1},ready_checkpoints:[{epoch:'e',revision:'2',age_ms:1,request_ms:110,response_ms:110,input_state:'unknown',activity:'unknown'}],input_state:'unknown',activity:'unknown',truth_ms:100,proof:{epoch:'e',revision:'2',age_ms:1,request_ms:110,response_ms:110,observed_ms:111},cleanup:'verified',cleanup_reason:'verified',lease_released:true};
  record(row);assert.deepEqual(JSON.parse(readFileSync(path,'utf8').trim().split('\n')[1]),row);
  assert.throws(()=>record({...row,agent_id:'kimi-code',version:'2.8.1',proof:{...row.proof,age_ms:10}}),/record/);
  assert.throws(()=>record({...row,agent_id:'claude-code',version:'2.1.319',marker:'private'}),/record/);
  assert.throws(()=>record({...row,agent_id:'opencode',version:'1.19.5',cleanup:'unproven',lease_released:true}),/record/);
  assert.throws(()=>record({...row,agent_id:'kimi-code',version:'2.8.1',ready_checkpoints:[{...row.ready_checkpoints[0],age_ms:10}]}),/record/);
 } finally {rmSync(dir,{recursive:true,force:true});}
});
