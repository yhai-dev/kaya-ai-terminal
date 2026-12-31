import {test} from 'node:test';import assert from 'node:assert/strict';
import {certifySlowDiscovery} from './g2-slow-proof.mjs';
const identity={pane_id:'p',agent_id:'codex',generation:'g',session_id:'s'};
const frame={epoch:'e',revision:'14',gap:false,initialized:true,instances:[{...identity,anchored:true}]};
const baseline={epoch:'e',revision:'10',gap:false,initialized:true,instances:[]};
const data={identity,frame,baseline,baseline_received_ms:99,fence_seq:'31',proof:{baseline_epoch:'e',baseline_revision:'10',epoch:'e',revision:'14',scan_seq:'32',mode_at_scan:'slow'},click_start_ms:100,click_done_ms:110,fence_start_ms:111,fence_end_ms:112,observed_ms:130};
test('点击结算后的扫描栅栏、慢档来源和同一不可变 feed 首帧才能认证',()=>{
 assert.equal(certifySlowDiscovery(data),true);
 for(const patch of [{frame:{...frame,instances:[{...identity,anchored:false}]}},{fence_seq:'32'},{proof:{...data.proof,mode_at_scan:'fast'}},{proof:{...data.proof,revision:'15'}},{frame:{...frame,gap:true}},{frame:{...frame,instances:[]}},{frame:{...frame,instances:[identity,identity]}},{click_done_ms:99},{observed_ms:111}])assert.equal(certifySlowDiscovery({...data,...patch}),false);
});
test('十进制 scan 序号严格有界，不信任 Number 舍入',()=>{
 for(const bad of ['01','-1','18446744073709551616','1.0',1,null])assert.equal(certifySlowDiscovery({...data,proof:{...data.proof,scan_seq:bad}}),false);
});
test('同 pane 出现另一个世代或 agent 时拒绝归因',()=>{
 assert.equal(certifySlowDiscovery({...data,frame:{...frame,instances:[identity,{...identity,generation:'other'}]}}),false);
});
test('点击后栅栏、独立 launch 回执或实际来源 proof 缺任一时保持 Unknown',async()=>{
 const {measureStrictSlowPositive}=await import('./g2-slow-proof.mjs');
 const base={attempt:{id:'a',instance:'i',group:{},expected:'present',observed:'present',truth_ms:100,observed_ms:120,safety:null},reason:'matched',pane:'p'};
 const calls={frame,identity,baseline,baseline_received_ms:99,click_done_ms:110,fence_start_ms:111,fence_end_ms:112,fence_seq:'31'};
 const good=await measureStrictSlowPositive({sample:async()=>({result:base,...calls}),launchReceipt:async()=>({matched:true,attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'}),sourceProof:async()=>data.proof,now:()=>130});
 assert.equal(good.result.attempt.observed,'present');assert.equal(good.result.attempt.observed_ms,130);
 for(const patch of [{launchReceipt:async()=>false},{sourceProof:async()=>({...data.proof,scan_seq:'31'})},{sourceProof:async()=>null}]){
  const result=await measureStrictSlowPositive({sample:async()=>({result:base,...calls}),launchReceipt:async()=>({matched:true,attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'}),sourceProof:async()=>data.proof,now:()=>130,...patch});
  assert.equal(result.result.attempt.expected,'present');assert.equal(result.result.attempt.observed,'unknown');assert.equal(result.result.reason,'source_freshness_unproven');
 }
});
test('只有布尔值不够：launch 旁证必须保留有效的本次 attempt id',async()=>{
 const {measureStrictSlowPositive}=await import('./g2-slow-proof.mjs');
 const base={attempt:{id:'a',instance:'i',group:{},expected:'present',observed:'present',truth_ms:100,observed_ms:120,safety:null},reason:'matched',pane:'p'};
 const result=await measureStrictSlowPositive({sample:async()=>({result:base,frame,identity,baseline,baseline_received_ms:99,click_done_ms:110,fence_start_ms:111,fence_end_ms:112,fence_seq:'31'}),launchReceipt:async()=>true,sourceProof:async()=>data.proof,now:()=>130});
 assert.equal(result.result.attempt.observed,'unknown');
});
test('没有点击前已发布的无目标 pane 基线，不能证明首帧前连续性',()=>{
 assert.equal(certifySlowDiscovery({...data,baseline:null}),false);
});
test('基线必须在点击前被接收、无目标且与证明同 epoch/revision',()=>{
 for(const patch of [{baseline_received_ms:101},{baseline:{...baseline,gap:true}},{baseline:{...baseline,instances:[identity]}},{proof:{...data.proof,baseline_revision:'9'}},{baseline:{...baseline,revision:'14'}}])assert.equal(certifySlowDiscovery({...data,...patch}),false);
});

test('慢档证明拒因固定闭集且不改变原尝试或披露输入内容',async()=>{
 const {measureStrictSlowPositive}=await import('./g2-slow-proof.mjs');
 const base={attempt:{id:'a',instance:'i',group:{},expected:'present',observed:'present',truth_ms:100,observed_ms:120,safety:null},reason:'matched',pane:'p'};
 const captured={result:base,frame,identity,baseline,baseline_received_ms:99,click_done_ms:110,fence_start_ms:111,fence_end_ms:112,fence_seq:'31'};
 const receipt=async()=>({matched:true,attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'});
 for(const [source,launch,now,want] of [
  [async()=>({reason:'candidate_unstaged',proof:null}),receipt,()=>16000,'source_candidate_unstaged'],
  [async()=>({reason:'bogus secret',proof:null}),receipt,()=>130,'source_invalid_diagnostic'],
  [async()=>data.proof,async()=>null,()=>130,'launch_receipt_unproven'],
  [async()=>({...data.proof,scan_seq:'31'}),receipt,()=>130,'scan_fence_unproven'],
  [async()=>data.proof,receipt,()=>15101,'latency_exceeded'],
 ]) {
  const events=[];
  const out=await measureStrictSlowPositive({sample:async()=>captured,launchReceipt:launch,sourceProof:source,now,onDiagnostic:(v)=>events.push(v)});
  assert.equal(out.result.reason,'source_freshness_unproven');assert.equal(out.result.attempt.observed,'unknown');
  assert.deepEqual(events,[want]);
 }
});

test('冷档帧未证时保留已核验的同一启动票，供精确收尾',async()=>{
 const {measureStrictSlowPositive}=await import('./g2-slow-proof.mjs');
 const original={attempt:{id:'a',instance:'i',group:{},expected:'present',observed:'present',truth_ms:100,observed_ms:120,safety:null},reason:'matched',pane:'p'};
 const attempt_id='01234567-89ab-4cde-8f01-23456789abcd';
 const result=await measureStrictSlowPositive({sample:async()=>({result:original,identity,frame,baseline}),
  launchReceipt:async()=>({matched:true,attempt_id}),sourceProof:async()=>{throw new Error('source failed');},now:()=>130});
 assert.equal(result.result.attempt.observed,'unknown');
 assert.deepEqual(result.verifiedLaunch,{identity,attempt_id});
});

test('诊断 DTO 的 matched 携带同一原证明，保留原成功时延和返回值',async()=>{
 const {measureStrictSlowPositive}=await import('./g2-slow-proof.mjs');
 const base={attempt:{id:'a',instance:'i',group:{},expected:'present',observed:'present',truth_ms:100,observed_ms:120,safety:null},reason:'matched',pane:'p'};
 const captured={result:base,frame,identity,baseline,baseline_received_ms:99,click_done_ms:110,fence_start_ms:111,fence_end_ms:112,fence_seq:'31'};const events=[];
 const out=await measureStrictSlowPositive({sample:async()=>captured,launchReceipt:async()=>({matched:true,attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'}),sourceProof:async()=>({reason:'matched',proof:data.proof}),now:()=>130,onDiagnostic:(v)=>events.push(v)});
 assert.equal(out.result.reason,'matched');assert.equal(out.result.attempt.observed,'present');assert.equal(out.result.attempt.observed_ms,130);assert.deepEqual(out.certification.proof,data.proof);assert.deepEqual(events,[]);
});

test('冷档候选细分原因只作诊断，原尝试仍为 Unknown',async()=>{
 const {measureStrictSlowPositive}=await import('./g2-slow-proof.mjs');
 const base={attempt:{id:'a',instance:'i',group:{},expected:'present',observed:'present',truth_ms:100,observed_ms:120,safety:null},reason:'matched',pane:'p'};
 const captured={result:base,frame,identity,baseline,baseline_received_ms:99,click_done_ms:110,fence_start_ms:111,fence_end_ms:112,fence_seq:'31'};
 for(const reason of ['candidate_raw_unavailable','candidate_identity_unavailable','candidate_capture_unavailable','candidate_screen_unavailable','candidate_registry_unavailable','candidate_pty_unavailable','candidate_pty_state_unavailable','candidate_pty_session_missing','candidate_pty_session_ambiguous','candidate_pty_session_dead','candidate_pty_store_unavailable','candidate_pty_store_different','candidate_pty_writer_changed','candidate_pty_session_empty']){
  const events=[];const out=await measureStrictSlowPositive({sample:async()=>captured,launchReceipt:async()=>({matched:true,attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'}),sourceProof:async()=>({reason,proof:null}),now:()=>130,onDiagnostic:x=>events.push(x)});
  assert.equal(out.result.reason,'source_freshness_unproven');assert.equal(out.result.attempt.observed,'unknown');assert.equal(out.result.attempt.observed_ms,null);assert.equal(out.result.attempt.safety,null);assert.deepEqual(events,[`source_${reason}`]);
 }
});

test('冷档计时诊断分解既有候选上界、launch、source 与复验，不增加外部读取',async()=>{
 const {measureStrictSlowPositive}=await import('./g2-slow-proof.mjs');let launchCalls=0,sourceCalls=0;const times=[125,135,150,152],events=[];
 const original={attempt:{id:'a',instance:'i',group:{},expected:'present',observed:'present',truth_ms:100,observed_ms:120,safety:null},reason:'matched',pane:'p'};
 const captured={result:original,frame,identity,baseline,baseline_received_ms:99,click_done_ms:110,fence_start_ms:111,fence_end_ms:112,fence_seq:'31'};
 const out=await measureStrictSlowPositive({sample:async()=>captured,launchReceipt:async()=>{launchCalls++;return {matched:true,attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'};},sourceProof:async()=>{sourceCalls++;return {reason:'matched',proof:data.proof};},now:()=>times.shift(),onTiming:x=>events.push(x)});
 assert.deepEqual(events,[{phase:'complete',launch_verified:true,candidate_upper_ms:20,candidate_to_launch_ms:5,launch_ms:10,source_ms:15,verify_ms:2,official_total_ms:50}]);assert.equal(launchCalls,1);assert.equal(sourceCalls,1);assert.equal(out.result.attempt.observed,'present');assert.equal(out.result.attempt.observed_ms,150);assert.equal(original.attempt.observed_ms,120);
});
test('阶段计时异常或时钟回退只产生闭集诊断，不改变正式测量',async()=>{
 const {measureStrictSlowPositive}=await import('./g2-slow-proof.mjs');const original={attempt:{id:'a',instance:'i',group:{},expected:'present',observed:'present',truth_ms:100,observed_ms:120,safety:null},reason:'matched',pane:'p'};
 const captured={result:original,frame,identity,baseline,baseline_received_ms:99,click_done_ms:110,fence_start_ms:111,fence_end_ms:112,fence_seq:'31'},receipt=async()=>({matched:true,attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'});
 let times=[125,110,150,151],events=[];const good=await measureStrictSlowPositive({sample:async()=>captured,launchReceipt:receipt,sourceProof:async()=>data.proof,now:()=>times.shift(),onTiming:x=>events.push(x)});
 assert.deepEqual(events,[{phase:'clock_invalid'}]);assert.equal(good.result.attempt.observed,'present');assert.equal(good.result.attempt.observed_ms,150);
 times=[125,135,140];events=[];const bad=await measureStrictSlowPositive({sample:async()=>captured,launchReceipt:receipt,sourceProof:async()=>{throw new Error('private content');},now:()=>times.shift(),onTiming:x=>events.push(x)});
 assert.equal(bad.result.attempt.observed,'unknown');assert.equal(bad.result.reason,'source_freshness_unproven');assert.deepEqual(events,[{phase:'source_error',launch_verified:true,candidate_upper_ms:20,candidate_to_launch_ms:5,launch_ms:10,source_ms:5,verify_ms:null,official_total_ms:null}]);assert.ok(!JSON.stringify(events).includes('private'));
});
test('未启用阶段诊断时不增加时钟采样次数，异常回调不影响证据',async()=>{
 const {measureStrictSlowPositive}=await import('./g2-slow-proof.mjs');const original={attempt:{id:'a',instance:'i',group:{},expected:'present',observed:'present',truth_ms:100,observed_ms:120,safety:null},reason:'matched',pane:'p'},captured={result:original,frame,identity,baseline,baseline_received_ms:99,click_done_ms:110,fence_start_ms:111,fence_end_ms:112,fence_seq:'31'};
 let calls=0;const out=await measureStrictSlowPositive({sample:async()=>captured,launchReceipt:async()=>({matched:true,attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'}),sourceProof:async()=>data.proof,now:()=>{calls++;return 150;}});assert.equal(out.result.attempt.observed,'present');assert.equal(calls,1);
 const done=await measureStrictSlowPositive({sample:async()=>captured,launchReceipt:async()=>({matched:true,attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'}),sourceProof:async()=>data.proof,now:()=>150,onTiming:()=>{throw new Error('private');}});assert.equal(done.result.attempt.observed,'present');
});

test('launch 异常只给固定阶段和已耗时，不重试 source 或泄漏原错误',async()=>{
 const {measureStrictSlowPositive}=await import('./g2-slow-proof.mjs');const original={attempt:{id:'a',instance:'i',group:{},expected:'present',observed:'present',truth_ms:100,observed_ms:120,safety:null},reason:'matched',pane:'p'},captured={result:original,frame,identity,baseline,baseline_received_ms:99,click_done_ms:110,fence_start_ms:111,fence_end_ms:112,fence_seq:'31'};
 let sourceCalls=0,times=[125,130],events=[];const out=await measureStrictSlowPositive({sample:async()=>captured,launchReceipt:async()=>{throw new Error('private data');},sourceProof:async()=>{sourceCalls++;return data.proof;},now:()=>times.shift(),onTiming:x=>events.push(x)});
 assert.equal(out.result.reason,'source_freshness_unproven');assert.equal(out.result.attempt.observed,'unknown');assert.equal(sourceCalls,0);
 assert.deepEqual(events,[{phase:'launch_error',launch_verified:false,candidate_upper_ms:20,candidate_to_launch_ms:5,launch_ms:5,source_ms:null,verify_ms:null,official_total_ms:null}]);assert.ok(!JSON.stringify(events).includes('private'));
});
test('诊断本地复验延时跨 15s 不改正式观测的等号边界',async()=>{
 const {measureStrictSlowPositive}=await import('./g2-slow-proof.mjs');const original={attempt:{id:'a',instance:'i',group:{},expected:'present',observed:'present',truth_ms:100,observed_ms:120,safety:null},reason:'matched',pane:'p'},captured={result:original,frame,identity,baseline,baseline_received_ms:99,click_done_ms:110,fence_start_ms:111,fence_end_ms:112,fence_seq:'31'};
 let times=[125,135,15100,15200],events=[];const out=await measureStrictSlowPositive({sample:async()=>captured,launchReceipt:async()=>({matched:true,attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'}),sourceProof:async()=>data.proof,now:()=>times.shift(),onTiming:x=>events.push(x)});
 assert.equal(out.result.attempt.observed,'present');assert.equal(out.result.attempt.observed_ms,15100);assert.equal(events[0].official_total_ms,15000);assert.equal(events[0].verify_ms,100);
});

test('诊断开启时超过 15s 仍严格 Unknown，耗时不回填账本',async()=>{
 const {measureStrictSlowPositive}=await import('./g2-slow-proof.mjs');const original={attempt:{id:'a',instance:'i',group:{},expected:'present',observed:'present',truth_ms:100,observed_ms:120,safety:null},reason:'matched',pane:'p'},captured={result:original,frame,identity,baseline,baseline_received_ms:99,click_done_ms:110,fence_start_ms:111,fence_end_ms:112,fence_seq:'31'};
 let times=[125,135,15101,15102],events=[],reasons=[];const out=await measureStrictSlowPositive({sample:async()=>captured,launchReceipt:async()=>({matched:true,attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'}),sourceProof:async()=>data.proof,now:()=>times.shift(),onTiming:x=>events.push(x),onDiagnostic:x=>reasons.push(x)});
 assert.equal(out.result.attempt.observed,'unknown');assert.equal(out.result.attempt.observed_ms,null);assert.equal(out.certification,null);assert.deepEqual(reasons,['latency_exceeded']);assert.equal(events[0].official_total_ms,15001);
});
