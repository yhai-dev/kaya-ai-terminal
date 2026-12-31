import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createG2PaneGuard } from './g2-pane-guard.mjs';
import {
  closeGuardedColdSample,
  measureColdNegative,
  measureColdPositive,
  runG2ColdStart,
  sealColdUncertainty,
} from './g2-cold-start.mjs';
const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
const frame=(instances)=>({epoch:'e',revision:'3',gap:false,initialized:true,instances});
const row={pane_id:'new',session_id:'s',generation:'1:2',agent_id:'codex',activity:'unknown'};
test('cold timing starts immediately before actual click after menu discovery and independently matches OS identity',async()=>{
 let t=10;
 const result=await measureColdPositive({id:'a1',instance:'i1',group,now:()=>t,discover:async()=>{t=100;return async()=>{t=110;};},pane:async()=> 'new',settlement:async()=>true,identity:async()=>({tab_id:'new',agent_id:'codex',generation:'1:2'}),read:async()=>{t=140;return frame([row]);},sleep:async()=>{}});
 assert.equal(result.attempt.truth_ms,100); assert.equal(result.attempt.observed_ms,140); assert.equal(result.attempt.observed,'present'); assert.equal(result.attempt.safety,null);
});
test('projection alone or a different process generation cannot prove cold discovery',async()=>{
 let t=0;
 const result=await measureColdPositive({id:'a2',instance:'i2',group,now:()=>t,discover:async()=>async()=>{},pane:async()=> 'new',settlement:async()=>true,identity:async()=>({tab_id:'new',agent_id:'codex',generation:'other'}),read:async()=>frame([row]),sleep:async()=>{t=15001;}});
 assert.equal(result.attempt.expected,'present'); assert.equal(result.attempt.observed,'unknown'); assert.equal(result.reason,'timeout');
});
test('missing OS identity keeps truth unknown, even if feed reports target',async()=>{
 let t=0;
 const result=await measureColdPositive({id:'a3',instance:'i3',group,now:()=>t,discover:async()=>async()=>{},pane:async()=> 'new',settlement:async()=>true,identity:async()=>null,read:async()=>frame([row]),sleep:async()=>{t=15001;}});
 assert.equal(result.attempt.expected,'unknown'); assert.equal(result.attempt.observed,'unknown');
});
test('negative checks actual other-agent identity on both sides of feed, and counts false discovery',async()=>{
 const actual={tab_id:'other-pane',agent_id:'kimi-code',generation:'4:5'};
 const other={pane_id:'other-pane',session_id:'s2',agent_id:'kimi-code',generation:'4:5',activity:'unknown'};
 let t=20;
 const args={id:'a4',instance:'i4',group,pane:'other-pane',identity:async()=>actual,read:async()=>{t=25;return frame([other]);},now:()=>t};
 const absent=await measureColdNegative(args);
 assert.equal(absent.attempt.expected,'absent'); assert.equal(absent.attempt.observed,'absent');
 const falsePositive=await measureColdNegative({...args,read:async()=>frame([other,{...row,pane_id:'other-pane'}])});
 assert.equal(falsePositive.attempt.observed,'present');
 const changed=await measureColdNegative({...args,identity:(()=>{let n=0;return async()=>++n===1?actual:{...actual,generation:'new'};})()});
 assert.equal(changed.attempt.expected,'unknown');
});

test('click and process without launch settlement cannot establish truth',async()=>{
 let t=0;
 const result=await measureColdPositive({id:'a5',instance:'i5',group,now:()=>t,discover:async()=>async()=>{},pane:async()=> 'new',settlement:async()=>false,identity:async()=>({tab_id:'new',agent_id:'codex',generation:'1:2'}),read:async()=>frame([row]),sleep:async()=>{t=15001;}});
 assert.equal(result.attempt.expected,'unknown'); assert.equal(result.attempt.observed,'unknown');
});
test('already settled launch waits on the scoped feed and resamples OS on the candidate',async()=>{
 for(const finalIdentityMatches of [true,false]){
  let t=100,reads=0,identities=0,settlements=0;
  const result=await measureColdPositive({id:'a5-retry',instance:'i5',group,now:()=>t,
   discover:async()=>async()=>{},pane:async()=> 'new',settlement:async()=>{settlements++;return true;},
   identity:async()=>({tab_id:'new',agent_id:'codex',generation:++identities===1||finalIdentityMatches?'1:2':'other'}),
   read:async()=>frame(++reads===3?[row]:[]),sleep:async()=>{t+=100;},
  });
  assert.equal(reads,3);assert.equal(identities,2);assert.equal(settlements,1);
  assert.equal(result.attempt.truth_ms,100);
  assert.equal(result.attempt.observed,finalIdentityMatches?'present':'unknown');
  assert.equal(result.reason,finalIdentityMatches?'matched':'identity_missing');
 }
});
test('timeout diagnostic distinguishes launch settlement, missing feed row and weak frame anchor',async()=>{
 const states=[['launch_settlement_unproven',false,[]],['feed_pane_unseen',true,[]],['feed_anchor_unproven',true,[row]]];
 for(const [checkpoint,settled,instances] of states){
  let t=100;const diagnostics=[];
  const result=await measureColdPositive({id:'a5-trace',instance:'i5',group,now:()=>t,
   discover:async()=>async()=>{},pane:async()=> 'new',settlement:async()=>settled,
   identity:async()=>({tab_id:'new',agent_id:'codex',generation:'1:2'}),read:async()=>frame(instances),
   isObservedRow:()=>false,sleep:async()=>{t=15200;},onObservationTimeout:(reason)=>diagnostics.push(reason),
  });
  assert.equal(result.reason,'timeout');assert.equal(result.attempt.observed,'unknown');
  assert.deepEqual(diagnostics,[checkpoint]);
 }
});
test('cold sampler is selectable only after the eight-instance setup',async()=>{
 const {ALL_SCENARIOS,resolveSetupScenarios}=await import('../../../scripts/dev-verify.mjs');
 const {SCENARIOS}=await import('./registry.mjs');
 assert.ok(ALL_SCENARIOS.includes('g2-cold-start'));
 assert.ok(SCENARIOS.has('g2-cold-start'));
 assert.deepEqual(resolveSetupScenarios(['g2-cold-start']),['boot','gateway','g2-setup']);
});
test('hung feed read is retained as a timeout attempt with known independent truth',async()=>{
 const result=await measureColdPositive({id:'a6',instance:'i6',group,timeoutMs:20,now:()=>100,discover:async()=>async()=>{},pane:async()=> 'new',settlement:async()=>true,identity:async()=>({tab_id:'new',agent_id:'codex',generation:'1:2'}),read:async()=>new Promise(()=>{}),sleep:async()=>{}});
 assert.equal(result.attempt.expected,'present'); assert.equal(result.attempt.observed,'unknown'); assert.equal(result.reason,'read_timeout');
});
test('cold evidence includes explicit event and independent truth source per attempt',async()=>{
 const {mkdtempSync,readFileSync,rmSync,writeFileSync}=await import('node:fs');
 const {tmpdir}=await import('node:os'); const {join}=await import('node:path'); const {createHash}=await import('node:crypto');
 const {createColdRecorder}=await import('./g2-cold-start.mjs');
 const dir=mkdtempSync(join(tmpdir(),'g2-cold-')); const contract=join(dir,'contract'); writeFileSync(contract,'frozen');
 try {
  const output=join(dir,'rows.jsonl'); const record=createColdRecorder({path:output,groups:[group],contracts:[{path:contract,sha256:createHash('sha256').update('frozen').digest('hex')}]});
  record({attempt:{id:'a7',instance:'i7',group,expected:'absent',observed:'absent',truth_ms:10,observed_ms:12,safety:null},reason:'matched'},'other_agent_os_identity');
  const row=JSON.parse(readFileSync(output,'utf8').trim().split('\n')[1]);
  assert.equal(row.event_type,'cold-start'); assert.equal(row.truth_source,'other_agent_os_identity');
 } finally {rmSync(dir,{recursive:true,force:true});}
});
test('常驻八实例时没有冷档证据的启动样本明确排除在冻结 cold 桶之外',async()=>{
 const {mkdtempSync,readFileSync,rmSync,writeFileSync}=await import('node:fs');const {tmpdir}=await import('node:os');const {join}=await import('node:path');const {createHash}=await import('node:crypto');
 const {createColdRecorder}=await import('./g2-cold-start.mjs');const dir=mkdtempSync(join(tmpdir(),'g2-cold-'));const path=join(dir,'out'),contract=join(dir,'frozen');writeFileSync(contract,'contract');
 try {createColdRecorder({path,groups:[group],contracts:[{path:contract,sha256:createHash('sha256').update('contract').digest('hex')}]});const header=JSON.parse(readFileSync(path,'utf8').split('\n')[0]);assert.equal(header.scheduler,'unverified');assert.equal(header.eligibility,'excluded_from_frozen_cold');}
 finally {rmSync(dir,{recursive:true,force:true});}
});

test('超时阶段只细分未见 pane、唯一行绑定不符、多行歧义及未锚，保持结果和原 matcher',async()=>{
 const cases=[
  ['feed_pane_unseen',[]],
  ['feed_binding_unproven',[{...row,agent_id:'kimi-code'}]],
  ['feed_binding_unproven',[{...row,generation:'other'}]],
  ['feed_binding_unproven',[{...row,session_id:null}]],
  ['feed_pane_ambiguous',[{...row,agent_id:'kimi-code'},{...row,generation:'other'}]],
  ['feed_anchor_unproven',[row]],
 ];
 for(const [want,instances] of cases){
  let t=100,reads=0;const codes=[];
  const out=await measureColdPositive({id:'a',instance:'i',group,now:()=>t,discover:async()=>async()=>{},pane:async()=> 'new',settlement:async()=>true,identity:async()=>({tab_id:'new',agent_id:'codex',generation:'1:2'}),read:async()=>{reads++;return frame(instances);},isObservedRow:()=>false,sleep:async()=>{t=15200;},onObservationTimeout:x=>codes.push(x)});
  assert.equal(reads,1);assert.equal(out.reason,'timeout');assert.equal(out.attempt.expected,'present');assert.equal(out.attempt.observed,'unknown');assert.equal(out.attempt.safety,null);assert.deepEqual(codes,[want]);
 }
});

test('先弱精确行后无目标仍保留最高确证阶段，绝不降低为未见 pane',async()=>{
 let t=100,n=0;const codes=[];
 const out=await measureColdPositive({id:'a',instance:'i',group,now:()=>t,discover:async()=>async()=>{},pane:async()=> 'new',settlement:async()=>true,identity:async()=>({tab_id:'new',agent_id:'codex',generation:'1:2'}),read:async()=>frame(++n===1?[row]:[]),isObservedRow:()=>false,sleep:async()=>{t=n===1?200:15200;},onObservationTimeout:x=>codes.push(x)});
 assert.equal(out.reason,'timeout');assert.equal(n,2);assert.deepEqual(codes,['feed_anchor_unproven']);
});

test('新增 pane 数量诊断不改变唯一精确 hit 与重复精确 hit 的原判决',async()=>{
 for(const [instances,want] of [[[row,{...row,agent_id:'kimi-code'}],'matched'],[[row,{...row}],'conflict']]){
  const codes=[];let reads=0;
  const out=await measureColdPositive({id:'a',instance:'i',group,now:()=>100,discover:async()=>async()=>{},pane:async()=> 'new',settlement:async()=>true,identity:async()=>({tab_id:'new',agent_id:'codex',generation:'1:2'}),read:async()=>{reads++;return frame(instances);},sleep:async()=>{},onObservationTimeout:x=>codes.push(x)});
  assert.equal(reads,1);assert.equal(out.reason,want);assert.deepEqual(codes,[]);assert.equal(out.attempt.observed,want==='matched'?'present':'unknown');
 }
});

test('历史读帧中的绑定线索累计，歧义优先；窗口外帧不算已见',async()=>{
 const wrong={...row,generation:'other'},ambiguous=[wrong,{...row,session_id:null}];
 for(const [snapshots,want] of [[[[],[wrong]],'feed_binding_unproven'],[[[wrong],[]],'feed_binding_unproven'],[[[wrong],ambiguous],'feed_pane_ambiguous']]){
  let t=100,n=0;const codes=[];
  const out=await measureColdPositive({id:'a',instance:'i',group,now:()=>t,discover:async()=>async()=>{},pane:async()=> 'new',settlement:async()=>true,identity:async()=>({tab_id:'new',agent_id:'codex',generation:'1:2'}),read:async()=>frame(snapshots[n++]),sleep:async()=>{t=n===1?200:15200;},onObservationTimeout:x=>codes.push(x)});
  assert.equal(out.reason,'timeout');assert.equal(n,2);assert.deepEqual(codes,[want]);
 }
 let t=100;const codes=[];
 const out=await measureColdPositive({id:'a',instance:'i',group,now:()=>t,discover:async()=>async()=>{},pane:async()=> 'new',settlement:async()=>true,identity:async()=>({tab_id:'new',agent_id:'codex',generation:'1:2'}),read:async()=>{t=15200;return frame([row]);},sleep:async()=>{},onObservationTimeout:x=>codes.push(x)});
 assert.equal(out.reason,'timeout');assert.deepEqual(codes,['feed_snapshot_unproven']);assert.equal(out.attempt.observed,'unknown');
});

test('runG2ColdStart 缺守卫 fail-closed，已有排除 pane 时零动作拒绝',async()=>{
 await assert.rejects(runG2ColdStart({runId:'abcdef012345'}),/verify_g2_guard_missing/);
 const guard=createG2PaneGuard();
 const lease=guard.acquire({pane_id:'pane-orig',agent_id:'codex',session_id:'s1',generation:'1:2'});
 guard.exclude(lease,'restoration_unproven');
 const res=await runG2ColdStart({runId:'abcdef012345',g2PaneGuard:guard});
 assert.equal(res.ok,false);
 assert.deepEqual(res.rows,[]);
 assert.deepEqual(res.blocked,[{reason:'pane_excluded'}]);
});

test('closeGuardedColdSample 绑定四元组租约、拒关既有 pane，且仅在双复核关闭与工作区就绪后释放租约',async()=>{
 const sample={pane_id:'pane-new',agent_id:'codex',session_id:'sess-new',generation:'7:8'};
 const priorKnown=new Set(['pane-orig','pane-workspace']);

 // 1) Never closes a known/original/workspace pane
 {
  const guard=createG2PaneGuard();
  let opened=0;
  const res=await closeGuardedColdSample({
   guard,
   identity:{...sample,pane_id:'pane-orig'},
   priorKnown,
   verifyIdentity:async()=>true,
   openClose:async()=>{opened++;return {confirmId:'1'};},
   confirmClose:async()=>{opened++;},
   verifyGone:async()=>true,
  });
  assert.equal(res.closed,false);
  assert.equal(res.reason,'cleanup_scope_invalid');
  assert.equal(res.had_lease,false);
  assert.equal(opened,0);
 }

 // 2) Clean close with double-verified disappearance releases lease cleanly
 {
  const guard=createG2PaneGuard();
  let gone=false,verifyGoneCalls=0,workspaceCalls=0,noReqCalls=0;
  const res=await closeGuardedColdSample({
   guard,
   identity:sample,
   priorKnown,
   verifyIdentity:async()=>!gone,
   activate:async()=>true,
   openClose:async(_id,owns)=>{assert.equal(owns(),true);return {tab:'tab-1',confirmId:'42'};},
   checkScope:async()=>true,
   confirmClose:async()=>{gone=true;},
   verifyGone:async()=>{verifyGoneCalls++;return gone;},
   workspaceReady:async()=>{workspaceCalls++;return true;},
   noRequests:async()=>{noReqCalls++;return true;},
  });
  assert.deepEqual(res,{closed:true,lease_released:true,had_lease:true,reason:null});
  assert.ok(verifyGoneCalls>=3);
  assert.equal(workspaceCalls,2);
  assert.equal(noReqCalls,2);
  assert.equal(guard.available(sample.pane_id),true);
  assert.equal(guard.counts().excluded,0);
 }

 // 3) Scope drift before confirm cancels dialog, never confirms, and permanently seals pane
 {
  const guard=createG2PaneGuard();
  let checkCount=0,cancelled=0,confirmed=0;
  const res=await closeGuardedColdSample({
   guard,
   identity:sample,
   priorKnown,
   verifyIdentity:async()=>++checkCount===1,
   openClose:async()=>({tab:'tab-1',confirmId:'43'}),
   confirmClose:async()=>{confirmed++;},
   cancelClose:async()=>{cancelled++;},
   verifyGone:async()=>false,
  });
  assert.equal(res.closed,false);
  assert.equal(res.lease_released,false);
  assert.equal(res.reason,'scope_changed');
  assert.equal(cancelled,1);
  assert.equal(confirmed,0);
  assert.equal(guard.available(sample.pane_id),false);
  assert.deepEqual(guard.counts(),{excluded:1,reasons:{scope_changed:1}});
 }

 // 4) Close failure or unproven gone permanently seals pane with cleanup_failed
 {
  const guard=createG2PaneGuard();
  const res=await closeGuardedColdSample({
   guard,
   identity:sample,
   priorKnown,
   verifyIdentity:async()=>true,
   openClose:async()=>({tab:'tab-1',confirmId:'44'}),
   confirmClose:async()=>{},
   verifyGone:async()=>false,
  });
  assert.equal(res.closed,false);
  assert.equal(res.lease_released,false);
  assert.equal(res.reason,'cleanup_failed');
  assert.equal(guard.available(sample.pane_id),false);
  assert.deepEqual(guard.counts(),{excluded:1,reasons:{cleanup_failed:1}});
 }

 // 5) Unproven release (second noRequests check fails) permanently seals pane
 {
  const guard=createG2PaneGuard();
  let reqCalls=0;
  const res=await closeGuardedColdSample({
   guard,
   identity:sample,
   priorKnown,
   verifyIdentity:async()=>true,
   openClose:async()=>({tab:'tab-1',confirmId:'45'}),
   confirmClose:async()=>{},
   verifyGone:async()=>true,
   workspaceReady:async()=>true,
   noRequests:async()=>++reqCalls===1,
  });
  assert.equal(res.closed,false);
  assert.equal(res.lease_released,false);
  assert.equal(res.reason,'restoration_unproven');
  assert.equal(guard.available(sample.pane_id),false);
  assert.equal(guard.counts().excluded,1);
 }
});

test('sealColdUncertainty 在启动或清理未证时永久封存守卫',()=>{
 const guard=createG2PaneGuard();
 assert.equal(sealColdUncertainty({guard,pane:'pane-workspace',reason:'cleanup_failed'}),true);
 assert.equal(guard.available('pane-workspace'),false);
 assert.deepEqual(guard.counts(),{excluded:1,reasons:{cleanup_failed:1}});
});
