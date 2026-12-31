import {test} from 'node:test';
import assert from 'node:assert/strict';
import {measureRetryPositive,measureRetryNegative} from './g2-failure-retry.mjs';
const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'native-or-screen',scenario:'failure-retry',metric:'active',bucket:'supported'};
const identity={pane_id:'p',session_id:'s',generation:'7:9',agent_id:'codex'};
const frame=(rev,activity)=>({epoch:'e',revision:String(rev),gap:false,initialized:true,instances:[{...identity,activity,turn:'unknown'}]});
const common={id:'a1',instance:'i1',group,identity,ready:async()=>true,verify:async()=>true,arm:()=>({failed:'f',retry:'r'}),submit:async()=>{},waitFailure:async()=>({id:'f',protocol:'responses',mode:'failure',truth_ms:100}),waitRetry:async()=>({id:'h',control_id:'r',protocol:'responses',truth_ms:120}),protocol:'responses',read:async()=>frame(1,'idle_candidate'),now:()=>130,sleep:async()=>{},release:()=>true,clear:()=>{}};
test('独立失败和重试回执只建立真值，缺同实例来源新鲜度时观察为未知',async()=>{
 let n=0;const result=await measureRetryPositive({...common,read:async()=>++n===1?frame(1,'idle_candidate'):frame(2,'retrying')});
 assert.equal(result.attempt.expected,'present');assert.equal(result.attempt.truth_ms,100);assert.equal(result.attempt.observed,'unknown');assert.equal(result.attempt.observed_ms,null);assert.equal(result.attempt.safety,null);
});
test('缺失败回执、错重试票、或实例身份变化都不产生独立真值',async()=>{
 for(const patch of [{waitFailure:async()=>null}, {waitRetry:async()=>({id:'h',control_id:'wrong',protocol:'responses',truth_ms:120})}, {verify:async()=>false}]) {
  const result=await measureRetryPositive({...common,...patch});assert.equal(result.attempt.expected,'unknown'); assert.equal(result.attempt.observed,'unknown');
 }
});
test('回执前已观测 retrying 不能当作回执后的时延；清理失败明确计入未知',async()=>{
 const early=await measureRetryPositive({...common,read:async()=>frame(1,'retrying')});assert.equal(early.attempt.expected,'present');assert.equal(early.attempt.observed,'unknown');
 const dirty=await measureRetryPositive({...common,clear:()=>{throw new Error('private')}});assert.equal(dirty.reason,'cleanup_failed');assert.equal(dirty.attempt.observed,'unknown');
});
test('反例仅在精确实例就绪且没有控制票时建立独立真值',async()=>{
 const args={id:'a2',instance:'i2',group,identity,ready:async()=>true,verify:async()=>true,none:()=>true,read:async()=>frame(1,'idle_candidate'),now:()=>200};
 const good=await measureRetryNegative(args);assert.equal(good.attempt.expected,'absent');assert.equal(good.attempt.observed,'unknown');
 const falseAlarm=await measureRetryNegative({...args,read:async()=>frame(1,'retrying')});assert.equal(falseAlarm.attempt.observed,'unknown');
 const unsafe=await measureRetryNegative({...args,verify:async()=>false});assert.equal(unsafe.attempt.expected,'unknown');
});
test('failure-retry 场景接到八实例前置和 fixture 控制面',async()=>{
 const {ALL_SCENARIOS,resolveSetupScenarios}=await import('../../../scripts/dev-verify.mjs');
 const {SCENARIOS}=await import('./registry.mjs');
 assert.ok(ALL_SCENARIOS.includes('g2-failure-retry'));assert.ok(SCENARIOS.has('g2-failure-retry'));
 assert.deepEqual(resolveSetupScenarios(['g2-failure-retry']),['boot','gateway','g2-setup']);
});
test('冲突基线不能构成可比较的重试水位',async()=>{
 let n=0;const result=await measureRetryPositive({...common,read:async()=>++n===1?frame(1,'conflict'):frame(2,'retrying')});
 assert.equal(result.attempt.expected,'present');assert.equal(result.attempt.observed,'unknown');
});
test('逐条证据含固定事件及真值来源，拒绝重复编号',async()=>{
 const {mkdtempSync,readFileSync,rmSync,writeFileSync}=await import('node:fs');const {tmpdir}=await import('node:os');const {join}=await import('node:path');const {createHash}=await import('node:crypto');
 const {createRetryRecorder}=await import('./g2-failure-retry.mjs');const dir=mkdtempSync(join(tmpdir(),'g2-retry-'));const contract=join(dir,'contract');writeFileSync(contract,'frozen');
 try {const path=join(dir,'out');const record=createRetryRecorder({path,groups:[group],contracts:[{path:contract,sha256:createHash('sha256').update('frozen').digest('hex')}]});
  const row={attempt:{id:'a8',instance:'i8',group,expected:'absent',observed:'absent',truth_ms:10,observed_ms:12,safety:null},reason:'no_controlled_request'};
  record(row,'no_controlled_request');assert.throws(()=>record(row,'no_controlled_request'),/g2_record_invalid/);
  const saved=JSON.parse(readFileSync(path,'utf8').trim().split('\n')[1]);assert.equal(saved.event_type,'failure-retry');assert.equal(saved.truth_source,'no_controlled_request');
 } finally {rmSync(dir,{recursive:true,force:true});}
});
test('真实回环 503 与重试阻塞贯通到独立采样记录',async()=>{
 const {startFixture}=await import('../../../scripts/dev-verify-fixture.mjs');
 const fx=await startFixture({apiKey:'fixture-key'});const marker='g2-cccccccccccccccccccccccccccccccc';let pending;let reads=0;
 const post=()=>fetch(`${fx.origin}/v1/responses`,{method:'POST',headers:{'content-type':'application/json',authorization:'Bearer fixture-key'},body:JSON.stringify({model:'live-a',input:marker})});
 try {
  const result=await measureRetryPositive({...common,now:()=>Number(process.hrtime.bigint()/1_000_000n),
   arm:()=>({failed:fx.queueControl({protocol:'responses',mode:'failure',marker}),retry:fx.queueControl({protocol:'responses',mode:'hold',marker})}),
   submit:async()=>{assert.equal((await post()).status,503);pending=post();},
   waitFailure:async()=>fx.receipts()[0],
   waitRetry:async()=>{for(let n=0;n<100;n++){const held=fx.held()[0];if(held)return held;await new Promise((r)=>setTimeout(r,5));}throw new Error('timeout');},
   read:async()=>++reads===1?frame(1,'active'):frame(2,'retrying'),release:(id)=>fx.releaseHeld(id),clear:()=>fx.clearControls()});
  assert.equal(result.attempt.expected,'present');assert.equal(result.attempt.observed,'unknown');assert.equal((await pending).status,200);
 } finally {await fx.close();}
});
test('失败后的 retrying 边沿可早于真正重试请求，缺来源新鲜度仍为未知',async()=>{
 let finishRetry;const retry=new Promise((resolve)=>{finishRetry=resolve;});let n=0, ticks=0;
 const measured=measureRetryPositive({...common,now:()=>++ticks<=3?130:150,waitRetry:()=>retry,read:async()=>{if(++n===1)return frame(1,'active');finishRetry({id:'h',control_id:'r',protocol:'responses',truth_ms:140});return frame(2,'retrying');}});
 const result=await measured;assert.equal(result.attempt.truth_ms,100);assert.equal(result.attempt.observed_ms,null);assert.equal(result.attempt.observed,'unknown');
});
test('重试收据晚于当前采样时钟时不能伪造同钟证据',async()=>{
 const result=await measureRetryPositive({...common,waitRetry:async()=>({id:'h',control_id:'r',protocol:'responses',truth_ms:1000})});
 assert.equal(result.attempt.expected,'unknown');assert.equal(result.attempt.observed,'unknown');
});
test('其他 pane 推进全局水位不能证明目标 pane 源事件晚于失败回执',async()=>{
 let n=0;const result=await measureRetryPositive({...common,read:async()=>++n===1?frame(1,'active'):frame(2,'retrying')});
 assert.equal(result.attempt.expected,'present');assert.equal(result.attempt.observed,'unknown');assert.equal(result.reason,'source_freshness_unproven');
});
test('没有目标 pane 新鲜度证明时，反例画面也不得算有效观测',async()=>{
 const result=await measureRetryNegative({id:'a9',instance:'i9',group,identity,ready:async()=>true,verify:async()=>true,none:()=>true,read:async()=>frame(1,'idle_candidate'),now:()=>200});
 assert.equal(result.attempt.expected,'absent');assert.equal(result.attempt.observed,'unknown');assert.equal(result.reason,'source_freshness_unproven');
});

test('pane guard retry: composerReady without verified CLI restoration keeps pane sealed',async()=>{
 const {createG2PaneGuard}=await import('./g2-pane-guard.mjs');const {runGuardedRetryProbe}=await import('./g2-failure-retry.mjs');
 const guard=createG2PaneGuard();let writes=0;
 const value=await runGuardedRetryProbe({guard,identity,verify:async()=>true,ready:async()=>true,noRequests:async()=>true,
  run:async(keys)=>{await keys.beforeKey();writes++;return {attempt:{expected:'present'},reason:'source_freshness_unproven'};}});
 assert.equal(writes,1);assert.equal(value.lease_released,false);assert.equal(guard.available('p'),false);
 await assert.rejects(runGuardedRetryProbe({guard,identity,verify:async()=>true,ready:async()=>true,noRequests:async()=>true,run:async(keys)=>keys.beforeKey()}));
});
test('pane guard retry: stale session or wrong agent forbids subsequent key',async()=>{
 const {createG2PaneGuard}=await import('./g2-pane-guard.mjs');const {runGuardedRetryProbe}=await import('./g2-failure-retry.mjs');
 const guard=createG2PaneGuard();let valid=true,writes=0;
 await assert.rejects(runGuardedRetryProbe({guard,identity,verify:async()=>valid,ready:async()=>true,noRequests:async()=>true,
  run:async(keys)=>{await keys.beforeKey();writes++;valid=false;await keys.beforeKey();writes++;}}));
 assert.equal(writes,1);assert.equal(guard.available('p'),false);
});

test('pane guard retry: a foreign held receipt is not released and only owned controls are cleaned',async()=>{
 const released=[],cleared=[];
 const result=await measureRetryPositive({...common,waitRetry:async()=>({id:'foreign-held',control_id:'foreign-control',protocol:'responses',truth_ms:120}),
   release:(id)=>{released.push(id);return true;},clear:()=>{cleared.push('f','r');}});
 assert.equal(result.reason,'receipt_missing');assert.deepEqual(released,[]);assert.deepEqual(cleared,['f','r']);
});
test('pane guard retry: identity change after overlay focus blocks actual next key',async()=>{
 const {createG2PaneGuard}=await import('./g2-pane-guard.mjs');const {runGuardedRetryProbe}=await import('./g2-failure-retry.mjs');
 const {guardedKey}=await import('./g2-probe-pane.mjs');const {ui}=await import('../webdriver-page.mjs');
 const guard=createG2PaneGuard();let scope=true,dispatch=0,clicks=0;const old=ui.browser;
 ui.browser={$:()=>({isDisplayed:async()=>true,click:async()=>{if(++clicks===2)scope=false;},execute:async()=>{dispatch++;}}),performActions:async()=>{dispatch++;}};
 try {await assert.rejects(runGuardedRetryProbe({guard,identity,verify:async()=>scope,ready:async()=>true,noRequests:async()=>true,
   run:async(keys)=>{await guardedKey(keys,'p','a');await guardedKey(keys,'p','b');}}));
  assert.equal(dispatch,1);assert.equal(guard.available('p'),false);
 } finally {ui.browser=old;}
});

test('pane guard retry: changed generation metadata fails old lease',async()=>{
 const {createG2PaneGuard}=await import('./g2-pane-guard.mjs');const {runGuardedRetryProbe}=await import('./g2-failure-retry.mjs');
 const observed={...identity};const guard=createG2PaneGuard();let writes=0;
 await assert.rejects(runGuardedRetryProbe({guard,identity,verify:async()=>observed.generation===identity.generation,ready:async()=>true,noRequests:async()=>true,
  run:async(keys)=>{await keys.beforeKey();writes++;observed.generation='9:10';await keys.beforeKey();writes++;}}));
 assert.equal(writes,1);assert.equal(guard.available('p'),false);
});
