import { test } from 'node:test';
import assert from 'node:assert/strict';
import { captureTransition, certifyScreenSample } from './g2-capture.mjs';
const identity = {pane_id:'pane-a', session_id:'session-a', generation:'12:34', agent_id:'codex'};
const frame = (revision, activity, extra = {}) => ({epoch:'epoch-a', revision:String(revision), gap:false, initialized:true, instances:[{...identity, activity, turn:'unknown'}], ...extra});

test('只接受真值之后同一实例的新水位状态；延迟来自同一单调时钟', async () => {
  let t=100; const frames=[frame(1,'active'), frame(2,'active')];
  const result = await captureTransition({identity, baseline:frame(1,'unknown'), truthMs:100, target:'active', timeoutMs:1000,
    now:()=>t, read:async()=>frames.shift(), sleep:async()=>{t+=250;}});
  assert.deepEqual(result, {observed:'present', observed_ms:350, reason:'matched'});
});
test('实例替换、缺口或超时均不能伪造正向观测', async () => {
  for (const bad of [frame(2,'active',{gap:true}), {...frame(2,'active'),instances:[{...identity,session_id:'other',activity:'active'}]}]) {
    let t=100;
    const result = await captureTransition({identity, baseline:frame(1,'unknown'), truthMs:100, target:'active', timeoutMs:500,
      now:()=>t, read:async()=>bad, sleep:async()=>{t+=250;}});
    assert.equal(result.observed, 'unknown');
    assert.equal(result.observed_ms, null);
  }
});
test('采样时钟不推进也有轮数上限，不会无限轮询', async () => {
  let reads = 0;
  const result = await captureTransition({identity, baseline:frame(1,'unknown'), truthMs:100, target:'active', timeoutMs:500,
    now:()=>100, read:async()=>{ reads++; return frame(1,'unknown'); }, sleep:async()=>{}});
  assert.deepEqual(result, {observed:'unknown', observed_ms:null, reason:'poll_limit'});
  assert.equal(reads, 256);
});
test('观察读取挂起按超时保留 unknown', async () => {
  const result = await captureTransition({identity, baseline:frame(1,'unknown'), truthMs:100, target:'active', timeoutMs:20,
    now:()=>100, read:()=>new Promise(()=>{}), sleep:async()=>{}});
  assert.deepEqual(result, {observed:'unknown', observed_ms:null, reason:'read_timeout'});
});
test('多个活动闭集都可作为目标，但基线已活动时不捏造延迟', async () => {
  const targets=['active','running'];
  assert.equal((await captureTransition({identity, baseline:frame(1,'running'), truthMs:100, target:targets, timeoutMs:20,now:()=>100,read:async()=>frame(2,'active'),sleep:async()=>{}})).reason, 'invalid_baseline');
  assert.deepEqual(await captureTransition({identity,baseline:frame(1,'unknown'),truthMs:100,target:targets,timeoutMs:20,now:()=>100,read:async()=>frame(2,'running'),sleep:async()=>{}}), {observed:'present',observed_ms:100,reason:'matched'});
});
test('同 pane 的源帧年龄必须证明采样严格晚于真值毫秒，整体水位不能代替',()=>{
 assert.equal(certifyScreenSample({truthMs:100,requestMs:111,responseMs:112,sample:{activity:'active',age_ms:10}}),true);
 assert.equal(certifyScreenSample({truthMs:100,requestMs:110,responseMs:112,sample:{activity:'active',age_ms:10}}),false);
 assert.equal(certifyScreenSample({truthMs:100,requestMs:111,responseMs:112,sample:{activity:'unknown',age_ms:10}}),false);
 assert.equal(certifyScreenSample({truthMs:100,requestMs:111,responseMs:112,sample:{activity:'active',age_ms:null}}),false);
 assert.equal(certifyScreenSample({truthMs:100,requestMs:111,responseMs:112,sample:{activity:'idle_candidate',age_ms:10},expectedActivity:'idle_candidate'}),true);
});
test('pane 源帧证据缺失时不能仅凭 feed 水位计为正例',async()=>{
 let t=100;
 const result=await captureTransition({identity,baseline:frame(1,'unknown'),truthMs:100,target:'active',timeoutMs:500,
   now:()=>t,read:async()=>frame(2,'active'),sleep:async()=>{t+=250;},qualify:async()=>null});
 assert.equal(result.observed,'unknown'); assert.equal(result.observed_ms,null);
});
test('超出 u64 的伪造 revision 不能建立新水位',async()=>{
 const result=await captureTransition({identity,baseline:frame(1,'unknown'),truthMs:100,target:'active',timeoutMs:500,
  now:()=>100,read:async()=>frame('18446744073709551616','active'),sleep:async()=>{}});
 assert.equal(result.observed,'unknown');
});
test('安全候选核验后时钟回退不得形成正例',async()=>{
 let t=100;
 const result=await captureTransition({identity,baseline:frame(1,'unknown'),truthMs:100,target:'active',timeoutMs:500,
  now:()=>t,read:async()=>frame(2,'active'),sleep:async()=>{},onFrame:async()=>{t=120;},qualify:async()=>{t=110;return true;}});
 assert.equal(result.reason,'clock_invalid'); assert.equal(result.observed,'unknown');
});
