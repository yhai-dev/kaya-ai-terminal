import {test} from 'node:test';import assert from 'node:assert/strict';import {createQuietCalibration,validQuietCalibration} from './g2-quiet-calibration.mjs';
const sample=()=>({version:'quiet_feed_calibration_v1',interval_ms:1250,baseline_state:'present',baseline_activity:'running',baseline_turn:'running',frames:2,row_counts:[0,0,0,2],activity_counts:[1,1,0,0,0,0,0,0],turn_counts:[0,2,0,0,0,0,0],edge_counts:[0,0,1,0,0,0,0],native_edges:0});
const attempt={id:'a-1',instance:'i-1',group:{agent:'codex'},expected:'present',observed:'present',truth_ms:100,observed_ms:120,safety:null};
const receipt={control_id:'control-1',held_id:'held-1',truth_ms:100};
function harness(){return composedHarness();}
test('strict schema is content free, consistent and bounded',()=>{assert.equal(validQuietCalibration(sample()),true);for(const patch of [{private:'secret'},{row_counts:[0,0,0,1]},{activity_counts:[0,0,0,0,0,0,0,0]},{native_edges:2},{interval_ms:1249},{interval_ms:2001},{baseline_activity:'bad'},{edge_counts:[10000,0,0,0,0,0,0]}])assert.equal(validQuietCalibration({...sample(),...patch}),false);});
test('starts once after official observation and leaves its sample unchanged',async()=>{const h=harness(),before=structuredClone(attempt),c=createQuietCalibration(h.args);assert.equal(await c(h.input),true);assert.deepEqual(attempt,before);assert.equal(h.seen[0].status,'sealed');assert.equal('safety'in h.seen[0],false);assert.equal(await c(h.input),false);assert.equal(h.seen.length,1);});
test('unmatched attempt never calls bridge or consumes one-shot',async()=>{const h=harness(),c=createQuietCalibration(h.args);assert.equal(await c({...h.input,reason:'timeout'}),false);assert.equal(h.seen.length,0);assert.equal(await c(h.input),true);});
test('hold loss, invalid response, timeout and write failure never change attempt',async()=>{for(const mode of ['lost','invalid','timeout','record']){const h=harness(),before=structuredClone(attempt);if(mode==='lost')h.args.read=async(_,nonce)=>{h.lose();return {nonce,interval:sample()}};if(mode==='invalid')h.args.read=async(_,nonce)=>({nonce,interval:{...sample(),data:'no'}});if(mode==='timeout'){h.args.read=()=>new Promise(()=>{});h.args.timeoutMs=5;h.setTimes([120,1390]);}if(mode==='record')h.args.record=()=>{throw Error('disk')};const c=createQuietCalibration(h.args);assert.equal(await c(h.input),true);assert.deepEqual(attempt,before);if(mode!=='record')assert.equal(h.seen[0].status,'missing');}});
test('cannot begin before observation clock',async()=>{const h=harness();h.args.now=()=>119;const c=createQuietCalibration(h.args);await c(h.input);assert.equal(h.seen[0].status,'missing');});

test('sidecar exclusive writer records only a single validated diagnostic row',async()=>{
 const {mkdtempSync,writeFileSync,readFileSync,statSync,rmSync}=await import('node:fs');const {join}=await import('node:path');const {tmpdir}=await import('node:os');const {createHash}=await import('node:crypto');const {createQuietCalibrationRecorder}=await import('./g2-quiet-calibration.mjs');
 const dir=mkdtempSync(join(tmpdir(),'g2cal-'));try{const source=join(dir,'c'),path=join(dir,'record');writeFileSync(source,'frozen');const sha256=createHash('sha256').update('frozen').digest('hex');const opts={path,contracts:[{path:source,sha256}]};const record=createQuietCalibrationRecorder(opts);const row={scope:'post_observation_held_calibration',attempt_id:'a-1',instance:'i-1',agent:'codex',status:'sealed',begin_request_ms:120,end_response_ms:200,interval:sample()};record(row);assert.equal(statSync(path).mode&0o777,0o600);assert.equal(readFileSync(path,'utf8').trim().split('\n').length,2);assert.throws(()=>record(row));assert.throws(()=>createQuietCalibrationRecorder(opts));}finally{rmSync(dir,{recursive:true,force:true});}
});

test('timer callback 延迟时仍按绝对时差拒绝，不伪造及时完成',async()=>{const h=harness();h.setTimes([140,2141]);const c=createQuietCalibration(h.args);await c(h.input);assert.equal(h.seen[0].status,'missing');});
test('校准侧车不可用时首个已观测正例仍锁存停止条件，且不改变样本',async()=>{const {createCalibrationController}=await import('./g2-quiet-calibration.mjs');const before=structuredClone(attempt);const c=createCalibrationController(null);await c.afterObservation({attempt,receipt,reason:'timeout'});assert.equal(c.attempted(),false);await c.afterObservation({attempt,receipt,reason:'matched'});assert.equal(c.attempted(),true);await c.afterObservation({attempt,receipt,reason:'matched'});assert.deepEqual(attempt,before);});

const boundIdentity={pane_id:'pane-1',agent_id:'codex',session_id:'session-1',generation:'generation-1'};
const boundReceipt={control_id:'control-1',held_id:'held-1',protocol:'responses',truth_ms:100};
function composedHarness(){
 const seen=[],calls=[];let current=120,start=140,finish=1390,live=true,owned=true,valid=true;
 const scope={};
 const args={now:()=>current,timeoutMs:2000,record:(row)=>seen.push(row),
  held:(control,held,protocol,truth)=>live&&control==='control-1'&&held==='held-1'&&protocol==='responses'&&truth===100,
  beginHeldScope:(control,held)=>{calls.push(['begin',control,held]);current=start;return scope;},
  endHeldScope:(token)=>{calls.push(['end',token===scope]);current=Math.max(current,1400);return {control_id:'control-1',held_id:'held-1',begin_ms:130,end_ms:1400};},
  read:async(identity,nonce)=>{calls.push(['read',identity,nonce]);current=finish;return {nonce,interval:sample()};}};
 const input={attempt,receipt:boundReceipt,reason:'matched',identity:{...boundIdentity},owns:()=>owned,verify:async()=>valid};
 return {args,input,seen,calls,lose:()=>{live=false},unown:()=>{owned=false},invalidate:()=>{valid=false},setTimes:([a,b])=>{start=a;finish=b},advance:(at)=>{current=at}};
}
test('持有范围包住同票同 pane nonce 实际调用，侧车只保留固定界限',async()=>{
 const h=composedHarness(),before=structuredClone(attempt);const c=createQuietCalibration(h.args);
 assert.equal(await c(h.input),true);assert.deepEqual(attempt,before);assert.equal(h.seen[0].status,'sealed');
 assert.deepEqual(h.calls.map(x=>x[0]),['begin','read','end']);assert.match(h.calls[1][2],/^[0-9a-f]{32}$/);
 assert.equal(h.calls[1][1].pane_id,'pane-1');assert.equal(h.seen[0].hold_begin_ms,130);assert.equal(h.seen[0].begin_request_ms,140);
 assert.equal(h.seen[0].end_response_ms,1390);assert.equal(h.seen[0].hold_end_ms,1400);
 assert.equal(JSON.stringify(h.seen).includes(h.calls[1][2]),false);assert.equal('safety'in h.seen[0],false);
 assert.equal(await c(h.input),false);assert.equal(h.calls.filter(x=>x[0]==='read').length,1);
});
test('scope 换代、错票、过快回包和退出未封口均不能封存，已开票始终结束',async()=>{
 for(const mode of ['own_before','verify_before','nonce','identity','own_after','verify_after','lost','read_throw','fast','end_mismatch','end_clock','end_throw','timeout']) {
  const h=composedHarness();let reads=0,ends=0;const originalRead=h.args.read,originalEnd=h.args.endHeldScope;
  h.args.read=async(...args)=>{reads++;if(mode==='read_throw')throw Error('secret');if(mode==='timeout')return new Promise(()=>{});const value=await originalRead(...args);
   if(mode==='nonce')value.nonce='0'.repeat(32);if(mode==='identity')h.input.identity.pane_id='other';
   if(mode==='own_after')h.unown();if(mode==='verify_after')h.invalidate();if(mode==='lost')h.lose();return value;};
  h.args.endHeldScope=(token)=>{ends++;if(mode==='end_throw')throw Error('secret');const value=originalEnd(token);if(mode==='end_mismatch')value.held_id='held-2';if(mode==='end_clock')value.end_ms=1389;return value;};
  if(mode==='own_before')h.unown();if(mode==='verify_before')h.invalidate();if(mode==='fast')h.setTimes([140,200]);
  if(mode==='timeout'){h.args.timeoutMs=5;h.setTimes([120,1390]);}
  const c=createQuietCalibration(h.args);assert.equal(await c(h.input),true,mode);assert.equal(h.seen[0].status,'missing',mode);
  assert.equal(ends,mode==='own_before'||mode==='verify_before'?0:1,mode);assert.ok(reads<=1,mode);
 }
});
test('前后身份复验均受整次校准总时限约束',async()=>{
 for(const phase of ['before','after']){const h=composedHarness();let checks=0;
  h.input.verify=async()=>{checks++;if((phase==='before'&&checks===1)||(phase==='after'&&checks===2))h.advance(2120);return true;};
  const c=createQuietCalibration(h.args);await c(h.input);assert.equal(h.seen[0].status,'missing');
  assert.equal(h.calls.filter(x=>x[0]==='read').length,phase==='before'?0:1);
  assert.equal(h.calls.filter(x=>x[0]==='end').length,phase==='before'?0:1);
 }
});
test('侧车校验新旧两种 sealed 形状但拒绝跨界与扩展正文',async()=>{
 const {mkdtempSync,writeFileSync,rmSync}=await import('node:fs');const {join}=await import('node:path');const {tmpdir}=await import('node:os');const {createHash}=await import('node:crypto');const {createQuietCalibrationRecorder}=await import('./g2-quiet-calibration.mjs');
 const dir=mkdtempSync(join(tmpdir(),'g2cal-scope-'));try{const source=join(dir,'contract');writeFileSync(source,'frozen');const sha256=createHash('sha256').update('frozen').digest('hex');let n=0;
  const record=()=>createQuietCalibrationRecorder({path:join(dir,`row-${n++}`),contracts:[{path:source,sha256}]});
  const row={scope:'post_observation_held_calibration',attempt_id:'a-1',instance:'i-1',agent:'codex',status:'sealed',hold_begin_ms:130,begin_request_ms:140,end_response_ms:1390,hold_end_ms:1400,interval:sample()};
  assert.doesNotThrow(()=>record()(row));for(const patch of [{hold_begin_ms:141},{hold_end_ms:1389},{end_response_ms:1000},{nonce:'secret'},{hold_begin_ms:undefined}])assert.throws(()=>record()({...row,...patch}));
 }finally{rmSync(dir,{recursive:true,force:true});}
});

test('实际调用绑定原 lease 和完整目标，复验中换 lease 时失败',async()=>{
 const {createQuietCalibrationBinding}=await import('./g2-sample.mjs');
 const original={},replacement={};let active=original,verifyChange=false;
 const guard={owns:(lease,id)=>lease===active&&id.pane_id==='pane-1'&&id.session_id==='session-1'};
 const binding=createQuietCalibrationBinding({identity:{...boundIdentity},guard,lease:()=>active,verify:async()=>{if(verifyChange)active=replacement;return true;}});
 assert.equal(binding.owns(boundIdentity),true);assert.equal(binding.owns({...boundIdentity,session_id:'other'}),false);
 assert.equal(await binding.verify(boundIdentity),true);verifyChange=true;assert.equal(await binding.verify(boundIdentity),false);
 assert.equal(binding.owns(boundIdentity),false);
});

test('异常异步结束器不等待也不重试，不能封存',async()=>{
 const h=composedHarness();let ended=0;h.args.endHeldScope=()=>{ended++;return new Promise(()=>{});};
 const c=createQuietCalibration(h.args);assert.equal(await c(h.input),true);assert.equal(ended,1);assert.equal(h.seen[0].status,'missing');
});

test('实际 measurePositive 同票提交后才校准，释放前完成一次范围封口',async()=>{
 const {measurePositive,createQuietCalibrationBinding}=await import('./g2-sample.mjs');
 const h=composedHarness();h.advance(125);const order=[];let reads=0;
 for(const name of ['beginHeldScope','read','endHeldScope']){const fn=h.args[name];h.args[name]=(...args)=>{order.push(name);return fn(...args);};}
 const calibrate=createQuietCalibration(h.args),lease={};
 const binding=createQuietCalibrationBinding({guard:{owns:(candidate,id)=>candidate===lease&&id.pane_id===boundIdentity.pane_id},lease:()=>lease,identity:boundIdentity,verify:async()=>true});
 const first={control_id:'control-1',draft_truth_ms:50,checked_ms:65,marker_confirmed:true,no_request:true,input:{input_state:'non_empty',age_ms:2,request_ms:60,response_ms:61,epoch:'e',revision:'1'},screen:{activity:'unknown',age_ms:2,request_ms:60,response_ms:61,epoch:'e',revision:'1'}};
 const second={...first,checked_ms:80,input:{...first.input,request_ms:70,response_ms:71,revision:'2'},screen:{...first.screen,request_ms:70,response_ms:71,revision:'2'}};
 const frame=(revision,activity)=>({epoch:'e',revision:String(revision),gap:false,initialized:true,instances:[{...boundIdentity,activity,activity_source:'screen'}]});
 const run=await measurePositive({id:'a-1',instance:'i-1',group:{agent:'codex'},identity:boundIdentity,ready:async()=>true,verify:async()=>true,
  qualify:async()=>({activity:'active',age_ms:5,request_ms:120,response_ms:121,epoch:'e',revision:'3'}),heldStill:()=>true,
  arm:()=>boundReceipt.control_id,prepare:async()=>({first,second,pretruth_screen_active:null}),submit:async()=>{order.push('submit')},
  waitReceipt:async()=>({id:'held-1',control_id:'control-1',protocol:'responses',truth_ms:100}),
  calibrateAfterObservation:(input)=>calibrate({...input,...binding}),release:()=>{order.push('release');return true;},
  waitCompletion:async()=>({id:'control-1',held_id:'held-1',protocol:'responses',outcome:'response_finished',truth_ms:1400}),
  clear:()=>{order.push('clear');return true;},now:()=>reads>=1?125:90,read:async()=>[frame(1,'idle_candidate'),frame(3,'active')][Math.min(reads++,1)],sleep:async()=>{}});
 assert.equal(run.reason,'matched');assert.equal(run.attempt.safety,null);assert.equal(h.seen[0].status,'sealed');
 assert.deepEqual(order,['submit','beginHeldScope','read','endHeldScope','release','clear']);
});

test('控制票、协议或真值不匹配时不采集也不打开持有范围',async()=>{
 for(const patch of [{control_id:'control-2'},{held_id:'held-2'},{protocol:'messages'},{truth_ms:101},{extra:'secret'}]){
  const h=composedHarness(),c=createQuietCalibration(h.args);
  assert.equal(await c({...h.input,receipt:{...boundReceipt,...patch}}),patch.control_id||patch.held_id?true:false);
  assert.equal(h.calls.length,0);if(h.seen.length)assert.equal(h.seen[0].status,'missing');
 }
});
test('采集超时后迟到回包不能重写结果或启动第二次读取',async()=>{
 const h=composedHarness();h.args.timeoutMs=5;h.setTimes([120,1390]);let finish;
 h.args.read=(_,nonce)=>new Promise((resolve)=>{finish=()=>resolve({nonce,interval:sample()});});
 const c=createQuietCalibration(h.args);assert.equal(await c(h.input),true);assert.equal(h.seen[0].status,'missing');
 finish();await Promise.resolve();assert.equal(h.seen.length,1);assert.equal(h.seen[0].status,'missing');assert.equal(await c(h.input),false);
 assert.equal(h.calls.filter(x=>x[0]==='end').length,1);
});
