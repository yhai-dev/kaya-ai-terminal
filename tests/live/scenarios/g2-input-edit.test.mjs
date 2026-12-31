import { test } from 'node:test';
import assert from 'node:assert/strict';
import { measureInputEdit,runG2InputEdit } from './g2-input-edit.mjs';
const identity={pane_id:'pane',session_id:'session',generation:'1:2',agent_id:'codex'};
const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'screen',scenario:'input-edit',metric:'active',bucket:'supported'};
const marker='g2-0123456789abcdef0123456789abcdef';
const frame=(inputActivity='unknown')=>({epoch:'e',revision:'2',gap:false,initialized:true,instances:[{...identity,activity:inputActivity,activity_source:'screen',turn:'unknown'}]});
const common={id:'a-1',instance:'instance-1',group,identity,marker,ready:async()=>true,verify:async()=>true,acquire:async()=>true,authorize:async()=>true,markerPresent:async()=>true,type:async()=>{},backspace:async()=>{},read:async()=>frame(),sample:async()=>({input_state:'non_empty',activity:'active',marker:true,age_ms:1,epoch:'e',revision:'2'}),now:()=>110,sleep:async()=>{},timeoutMs:50};
const fresh=()=>({...common,now:(()=>{let n=0; return ()=>n++===0?100:110;})()});
test('独立未提交 marker 真值后仅接收同帧新鲜 non_empty，清理不提交',async()=>{
 let typed='',backspaces=0;
 const result=await measureInputEdit({...fresh(),type:async(text)=>{typed=text;},backspace:async()=>{backspaces++;}});
 assert.equal(typed,marker); assert.equal(backspaces,marker.length);
 assert.equal(result.attempt.expected,'present'); assert.equal(result.attempt.observed,'present');
 assert.equal(result.attempt.truth_ms,100); assert.equal(result.attempt.observed_ms,110); assert.equal(result.attempt.safety,null);
});
test('实例或 marker 未证明时不输入或不盲目清理，真值不伪造',async()=>{
 let typed=0,deleted=0;
 let result=await measureInputEdit({...fresh(),verify:async()=>false,type:async()=>{typed++;},backspace:async()=>{deleted++;}});
 assert.equal(typed,0); assert.equal(deleted,0); assert.equal(result.attempt.expected,'unknown');
 result=await measureInputEdit({...fresh(),markerPresent:async()=>false,type:async()=>{typed++;},backspace:async()=>{deleted++;}});
 assert.equal(typed,1); assert.equal(deleted,0); assert.equal(result.attempt.expected,'unknown'); assert.equal(result.reason,'cleanup_failed');
});
test('pane 写租约缺失时既不输入也不尝试清理',async()=>{
 let writes=0;
 const result=await measureInputEdit({...fresh(),acquire:async()=>false,type:async()=>{writes++;},backspace:async()=>{writes++;}});
 assert.equal(result.reason,'pane_excluded');assert.equal(writes,0);
});
test('缺少 run 级共享 guard 时场景拒绝桌面写入',async()=>{
 await assert.rejects(runG2InputEdit({}),/verify_g2_guard_missing/);
});
test('租约失效后不能输入或尝试清理键',async()=>{
 let writes=0;
 const result=await measureInputEdit({...fresh(),authorize:async()=>false,type:async()=>{writes++;},backspace:async()=>{writes++;}});
 assert.equal(result.reason,'cleanup_failed');assert.equal(writes,0);
});
test('同帧水位、源帧时序、隔离身份缺失时不能计为正例',async()=>{
 for (const sample of [null,{input_state:'non_empty',activity:'active',marker:true,age_ms:11,epoch:'e',revision:'2'}, {input_state:'non_empty',activity:'active',marker:true,age_ms:1,epoch:'e',revision:'3'}, {input_state:'unknown',activity:'unknown',marker:true,age_ms:1,epoch:'e',revision:'2'}]) {
   const result=await measureInputEdit({...fresh(),sample:async()=>sample,timeoutMs:0});
   assert.equal(result.attempt.observed,'unknown');
 }
 const other=frame();other.instances[0].session_id='other';
 const result=await measureInputEdit({...fresh(),read:async()=>other,timeoutMs:0});assert.equal(result.attempt.observed,'unknown');
});
test('草稿期出现 idle_candidate 保留候选与未知，不冒充已确认违规',async()=>{
 const result=await measureInputEdit({...fresh(),read:async()=>frame('idle_candidate'),sample:async()=>({input_state:'non_empty',activity:'idle_candidate',marker:true,age_ms:1,epoch:'e',revision:'2'})});
 assert.equal(result.reason,'idle_candidate_with_draft'); assert.equal(result.attempt.observed,'unknown'); assert.equal(result.attempt.safety,null);
});
test('无草稿负例不输入也不清理，必须证明空输入同帧与独立空框',async()=>{
 let writes=0;
 const result=await measureInputEdit({...fresh(),positive:false,type:async()=>{writes++;},backspace:async()=>{writes++;},sample:async()=>({input_state:'empty',age_ms:1,epoch:'e',revision:'2'})});
 assert.equal(writes,0); assert.equal(result.attempt.expected,'absent'); assert.equal(result.attempt.observed,'absent');
});

test('采样前草稿消失不能按仍在编辑计量，清理不得盲发',async()=>{
 let checks=0,writes=0;
 const result=await measureInputEdit({...fresh(),markerPresent:async()=>++checks===1,backspace:async()=>{writes++;}});
 assert.equal(result.attempt.observed,'unknown'); assert.equal(result.reason,'cleanup_failed'); assert.equal(writes,0);
});

test('延迟上界取身份与 marker 复验完成时刻',async()=>{
 let clock=100,checks=0,times=0;
 const result=await measureInputEdit({...fresh(),now:()=>{if(++times===2) clock=110;return clock;},markerPresent:async()=>true,
   verify:async()=>{checks++; if(checks===3) clock=140;return true;},
   sample:async()=>{clock=110;return {input_state:'non_empty',activity:'active',marker:true,age_ms:1,epoch:'e',revision:'2'};}});
 assert.equal(result.attempt.observed,'present'); assert.equal(result.attempt.observed_ms,140);
});

test('每个有效结果携带无正文同帧时序证明，候选单独保留',async()=>{
 const result=await measureInputEdit({...fresh()});
 assert.deepEqual(result.proof,{input_state:'non_empty',age_ms:1,epoch:'e',revision:'2',request_ms:110,response_ms:110,activity:'active',marker:true});
 assert.equal(result.candidate,null); assert.ok(!JSON.stringify(result).includes(marker));
 const candidate=await measureInputEdit({...fresh(),read:async()=>frame('idle_candidate'),sample:async()=>({input_state:'non_empty',activity:'idle_candidate',marker:true,age_ms:1,epoch:'e',revision:'2'})});
 assert.equal(candidate.proof,null); assert.equal(candidate.candidate.kind,'idle_candidate_with_draft');
 assert.equal(candidate.candidate.proof.input_state,'non_empty');
 assert.ok(!JSON.stringify(candidate).includes(marker));
});

test('闭集外采样内容不得进入候选或记录',async()=>{
 const result=await measureInputEdit({...fresh(),read:async()=>frame('idle_candidate'),sample:async()=>({input_state:'private text',activity:'unknown',marker:true,age_ms:1,epoch:'e',revision:'2'})});
 assert.equal(result.candidate,null); assert.ok(!JSON.stringify(result).includes('private text'));
});

test('证据写入失败立即收口，不能伪装成 setup 未就绪',async()=>{
 const {writeInputEditRow}=await import('./g2-input-edit.mjs'); const rows=[];
 assert.throws(()=>writeInputEditRow(()=>{throw new Error('sensitive');},rows,{}),/g2_input_edit_evidence_failed/);
 assert.deepEqual(rows,[]);
});

test('只有屏幕来源 idle_candidate 才保留画面候选，原生来源不混同',async()=>{
 const native=frame('idle_candidate'); native.instances[0].activity_source='native_hook';
 const result=await measureInputEdit({...fresh(),read:async()=>native});
 assert.equal(result.candidate,null); assert.notEqual(result.reason,'idle_candidate_with_draft');
});

test('几何未证明的 OpenCode 不得发送合成草稿',async()=>{
 let writes=0;
 const other={...identity,agent_id:'opencode'};
 const result=await measureInputEdit({...fresh(),group:{...group,agent:'opencode',version:'1.19.5'},identity:other,type:async()=>{writes++;},backspace:async()=>{writes++;}});
 assert.equal(writes,0); assert.equal(result.attempt.expected,'unknown');
});

test('同实例 feed 冲突或等待状态不计输入正例',async()=>{
 for (const state of ['conflict','waiting_permission','waiting_input']) {
  const result=await measureInputEdit({...fresh(),read:async()=>frame(state)});
  assert.equal(result.attempt.observed,'unknown'); assert.equal(result.proof,null);
 }
});

test('目标源首帧晚于请求但早于 truth 时有界等待，之后新鲜同帧可完成',async()=>{
 let clock=100, calls=0;
 const result=await measureInputEdit({...fresh(),now:()=>clock,sleep:async()=>{clock+=10;},
  sample:async()=>{calls++;return {input_state:'non_empty',activity:'active',marker:true,age_ms:calls===1?1:0,epoch:'e',revision:String(calls+1)};},
  read:async()=>({...frame(),revision:String(calls+1)}),timeoutMs:50});
 assert.equal(calls,2);assert.equal(result.attempt.expected,'present');assert.equal(result.attempt.observed,'present');
 assert.equal(result.proof.request_ms,110);assert.equal(result.attempt.observed_ms,110);
});
test('源帧持续早于真值，超时后仍是 Unknown',async()=>{
 let clock=100,calls=0;
 const result=await measureInputEdit({...fresh(),now:()=>clock,sleep:async()=>{clock+=10;},
  sample:async()=>{calls++;return {input_state:'non_empty',activity:'active',marker:true,age_ms:clock-100,epoch:'e',revision:String(calls+1)};},
  read:async()=>({...frame(),revision:String(calls+1)}),timeoutMs:20});
 assert.ok(calls>1);assert.equal(result.attempt.observed,'unknown');assert.equal(result.reason,'source_freshness_unproven');
});
test('正例可在其他 pane 推进全局水位时使用同一不可变 marker 帧',async()=>{
 const result=await measureInputEdit({...fresh(),sample:async()=>({input_state:'non_empty',activity:'active',marker:true,age_ms:1,epoch:'e',revision:'2'}),read:async()=>({...frame(),revision:'3'})});
 assert.equal(result.attempt.observed,'present');assert.equal(result.proof.revision,'2');
});
test('目标源帧旧于真值或全局帧先落后时有界重试，而非虚构或立即结束',async()=>{
 let clock=100,calls=0;const result=await measureInputEdit({...fresh(),now:()=>clock,sleep:async()=>{clock+=10;},
 sample:async()=>{calls++;return {input_state:'non_empty',activity:'active',marker:true,age_ms:calls===1?1:0,epoch:'e',revision:'3'};},
 read:async()=>({...frame(),revision:calls===1?'2':'4'}),timeoutMs:50});
 assert.equal(calls,2);assert.equal(result.attempt.observed,'present');assert.equal(result.proof.revision,'3');
});
test('input edit 写入与逐个退格在聚焦后校验原租约且跨 pane 零写',async()=>{
 const {createInputEditWrites}=await import('./g2-input-edit.mjs');const {createQuietKeys}=await import('./g2-sample.mjs');const {createG2PaneGuard}=await import('./g2-pane-guard.mjs');const {ui}=await import('../webdriver-page.mjs');
 for(const type of ['type','backspace','other']) {
  const guard=createG2PaneGuard(),lease=guard.acquire(identity);let valid=true,writes=0;const old=ui.browser;
  ui.browser={$:()=>({isDisplayed:async()=>true,click:async()=>{valid=false;},execute:async()=>writes++}),performActions:async()=>writes++};
  const keys=createQuietKeys({guard,lease:()=>lease,identity,verify:async()=>valid});
  const input=createInputEditWrites({keys,pane:type==='other'?'other':identity.pane_id,settled:async fn=>fn()});
  try {await assert.rejects(type==='backspace'?input.backspace():input.type(marker));assert.equal(writes,0,type);}
  finally {ui.browser=old;}
 }
});
test('空输入反例遇到不同时的全局水位会有界等待同帧，不把错帧当作证据',async()=>{
 let clock=100,calls=0;
 const result=await measureInputEdit({...fresh(),positive:false,now:()=>clock,sleep:async()=>{clock+=10;},
  sample:async()=>{calls++;return {input_state:'empty',age_ms:0,epoch:'e',revision:String(calls+1)};},
  read:async()=>({...frame(),revision:calls===1?'3':String(calls+1)}),timeoutMs:50});
 assert.equal(calls,2);assert.equal(result.attempt.observed,'absent');assert.equal(result.proof.revision,'3');
});
test('正例来源暂不可用或可恢复采样短码时有界重试，不扩大截止时间',async()=>{
 for(const first of [null,{retry_reason:'render_fingerprint_mismatch'},{retry_reason:'source_busy_or_changed'}]) {
  let clock=100,calls=0;
  const result=await measureInputEdit({...fresh(),now:()=>clock,sleep:async()=>{clock+=10;},sample:async()=>++calls===1?first:{input_state:'non_empty',activity:'active',marker:true,age_ms:0,epoch:'e',revision:'2'},timeoutMs:50});
  assert.equal(calls,2);assert.equal(result.attempt.observed,'present');assert.equal(result.source_reason,first?.retry_reason??'sample_unavailable');
 }
});
test('反例来源持续为空时有界退出并记录固定原因，来源异常不得继续采样',async()=>{
 let clock=100,calls=0;
 const negative=await measureInputEdit({...fresh(),positive:false,now:()=>clock,sleep:async()=>{clock+=10;},sample:async()=>{calls++;return null;},timeoutMs:20});
 assert.ok(calls>1);assert.equal(negative.attempt.observed,'unknown');assert.equal(negative.source_reason,'sample_unavailable');
 calls=0;const fatal=await measureInputEdit({...fresh(),sample:async()=>{calls++;throw new Error('sensitive');}});
 assert.equal(calls,1);assert.equal(fatal.attempt.observed,'unknown');assert.equal(fatal.source_reason,'source_rejected');
});
test('重试票期间若 feed gap 或实例身份不明，立刻停止且不重试',async()=>{
 for(const bad of [{...frame(),gap:true},{...frame(),instances:[]}]) {
  let calls=0,clock=100;const result=await measureInputEdit({...fresh(),now:()=>clock,sleep:async()=>{clock+=10;},read:async()=>bad,sample:async()=>{calls++;return null;},timeoutMs:50});
  assert.equal(calls,1);assert.equal(result.attempt.observed,'unknown');assert.equal(result.source_reason,'source_rejected');
 }
});
test('来源读取卡住时遵守本次剩余观测预算，保留 Unknown 且执行已证清理',async()=>{
 let deleted=0;const pending=measureInputEdit({...fresh(),timeoutMs:20,now:()=>100,sample:()=>new Promise(()=>{}),backspace:async()=>{deleted++;}});
 const result=await Promise.race([pending,new Promise(resolve=>setTimeout(()=>resolve('hung'),120))]);
 assert.notEqual(result,'hung');assert.equal(result.attempt.observed,'unknown');assert.equal(result.source_reason,'read_timeout');assert.equal(deleted,marker.length);
});
test('清理失败记录固定阶段短码且不泄露异常文本或补写按键',async()=>{
 let keys=0;
 const markerMissing=await measureInputEdit({...fresh(),markerPresent:async()=>false,backspace:async()=>{keys++;}});
 assert.equal(markerMissing.cleanup_reason,'marker_unproven');assert.equal(keys,0);
 const unsettled=await measureInputEdit({...fresh(),backspace:async()=>{keys++;throw new Error('private text');}});
 assert.equal(unsettled.cleanup_reason,'backspace_unsettled');assert.equal(unsettled.reason,'cleanup_failed');assert.equal(keys,1);assert.ok(!JSON.stringify(unsettled).includes('private text'));
 let readyCalls=0;
 const notEmpty=await measureInputEdit({...fresh(),ready:async()=>++readyCalls===1});
 assert.equal(notEmpty.cleanup_reason,'composer_unproven');assert.equal(notEmpty.reason,'cleanup_failed');
});
test('signal 中止时跳过 onBeforeCleanup 与退格循环，调用 onCancel 并干净结算',async()=>{
 // 1) 轮询阻塞期间收到 abort：立即中断，不调 onBeforeCleanup，零退格，调 onCancel。
 const controller=new AbortController();
 let typed=0,backspaces=0,beforeCleanup=0,cancelled=0;
 const pending=measureInputEdit({
  ...fresh(),
  timeoutMs:5000,
  signal:controller.signal,
  type:async()=>{typed++;},
  backspace:async()=>{backspaces++;},
  sample:()=>new Promise(()=>{}),
  safetyHooks:{
   onBegin:async()=>{},
   onTruth:async()=>{},
   onBeforeCleanup:async()=>{beforeCleanup++;return {safety:null};},
   onCancel:async()=>{cancelled++;},
  },
 });
 await new Promise((resolve)=>setTimeout(resolve,15));
 controller.abort(new DOMException('aborted','AbortError'));
 const result=await Promise.race([pending,new Promise((resolve)=>setTimeout(()=>resolve('hung'),500))]);
 assert.notEqual(result,'hung');
 assert.equal(typed,1);
 assert.equal(backspaces,0);
 assert.equal(beforeCleanup,0);
 assert.equal(cancelled,1);
 assert.equal(result.cleanup_reason,'aborted');
 assert.equal(result.reason,'cleanup_failed');
 assert.equal(result.attempt.observed,'unknown');
 assert.equal(result.attempt.observed_ms,null);
 assert.equal(result.proof,null);

 // 2) 预先已 aborted 的 signal：零写入、零退格、不调 onBeforeCleanup、调用 onCancel。
 const preAborted=new AbortController();
 preAborted.abort();
 let preTyped=0,preBackspaces=0,preBefore=0,preCancel=0;
 const preResult=await measureInputEdit({
  ...fresh(),
  signal:preAborted.signal,
  type:async()=>{preTyped++;},
  backspace:async()=>{preBackspaces++;},
  safetyHooks:{
   onBegin:async()=>{},
   onBeforeCleanup:async()=>{preBefore++;},
   onCancel:async()=>{preCancel++;},
  },
 });
 assert.equal(preTyped,0);
 assert.equal(preBackspaces,0);
 assert.equal(preBefore,0);
 assert.equal(preCancel,1);
 assert.equal(preResult.cleanup_reason,'aborted');
 assert.equal(preResult.reason,'cleanup_failed');
 assert.equal(preResult.attempt.observed,'unknown');
 assert.equal(preResult.proof,null);

 // 3) 清理退格途中收到 abort：立即停止后续退格并标记 aborted。
 const midCleanup=new AbortController();
 let midBackspaces=0;
 const midResult=await measureInputEdit({
  ...fresh(),
  signal:midCleanup.signal,
  backspace:async()=>{
   midBackspaces++;
   if (midBackspaces===2) midCleanup.abort();
  },
 });
 assert.equal(midBackspaces,2);
 assert.equal(midResult.cleanup_reason,'aborted');
 assert.equal(midResult.reason,'cleanup_failed');
 assert.equal(midResult.attempt.observed,'unknown');
 assert.equal(midResult.proof,null);
});
test('signal 未中止的普通超时仍执行 onBeforeCleanup 与完整退格清理',async()=>{
 const controller=new AbortController();
 let backspaces=0,beforeCleanup=0,cancelled=0;
 const result=await measureInputEdit({
  ...fresh(),
  signal:controller.signal,
  timeoutMs:20,
  now:()=>100,
  sample:()=>new Promise(()=>{}),
  backspace:async()=>{backspaces++;},
  safetyHooks:{
   onBegin:async()=>{},
   onTruth:async()=>{},
   onBeforeCleanup:async()=>{beforeCleanup++;return {safety:null};},
   onCancel:async()=>{cancelled++;},
  },
 });
 assert.equal(beforeCleanup,1);
 assert.equal(cancelled,0);
 assert.equal(backspaces,marker.length);
 assert.equal(result.cleanup_reason,'verified');
 assert.equal(result.attempt.observed,'unknown');
});
test('输入编辑记录器接受中止清理的 cleanup_reason=aborted 闭集项',async()=>{
 const {mkdtempSync,writeFileSync,rmSync}=await import('node:fs');
 const {tmpdir}=await import('node:os');
 const {join}=await import('node:path');
 const {createHash}=await import('node:crypto');
 const {createInputEditRecorder}=await import('./g2-input-edit-evidence.mjs');
 const dir=mkdtempSync(join(tmpdir(),'g2-input-abort-'));
 const contract=join(dir,'contract');
 writeFileSync(contract,'frozen');
 const sha=createHash('sha256').update('frozen').digest('hex');
 try {
  const record=createInputEditRecorder({path:join(dir,'out'),groups:[group],contracts:[{path:contract,sha256:sha}]});
  record({
   attempt:{id:'a-abort',instance:'instance-1',group,expected:'present',observed:'unknown',truth_ms:100,observed_ms:null,safety:null},
   reason:'cleanup_failed',
   cleanup_reason:'aborted',
   source_reason:'none',
   proof:null,
   candidate:null,
  });
 } finally {rmSync(dir,{recursive:true,force:true});}
});

test('setup 锚未证保留 input-edit 尝试并且不领租约或写入',async()=>{
 let leases=0,writes=0;
 const result=await measureInputEdit({...fresh(),acquire:async()=>{leases++;return true;},
   type:async()=>{writes++;},backspace:async()=>{writes++;},safetyHooks:{onBegin:async()=>false}});
 assert.equal(result.reason,'setup_anchors_unproven');
 assert.equal(result.cleanup_reason,'not_needed');
 assert.equal(result.attempt.id,'a-1');
 assert.equal(result.attempt.observed,'unknown');
 assert.equal(leases,0);
 assert.equal(writes,0);
});
