import {test} from 'node:test';
import assert from 'node:assert/strict';
import {createG2PaneGuard,createG2RunContext,releaseG2Pane,guardedScopeChecks} from './g2-pane-guard.mjs';
const original={pane_id:'pane-a',agent_id:'codex',session_id:'session-a',generation:'1:2'};
const clean=()=>({...original,empty:true});
test('不确定后封存租约，同场景旧票和跨场景换代都不得续写或解封',async()=>{
 const guard=createG2PaneGuard();const lease=guard.acquire(original);
 assert.ok(lease);assert.equal(guard.available('pane-a'),false);
 assert.equal(guard.owns(lease,original),true);
 assert.equal(guard.owns(lease,{...original,generation:'1:3'}),false);
 assert.equal(guard.owns({},original),false);
 assert.equal(guard.acquire({...original,generation:'1:3',session_id:'session-b'}),null);
 assert.deepEqual(guard.counts(),{excluded:1,reasons:{write_unverified:1}});
 guard.exclude(lease,'draft_unproven');
 assert.deepEqual(guard.counts(),{excluded:1,reasons:{draft_unproven:1}});
 assert.equal(guard.owns(lease,original),false);
 assert.equal(await guard.release(lease,{restoration:'marker_erased',verifyRestoration:async()=>true,observe:async()=>clean(),noRequests:async()=>true}),false);
 assert.equal(guard.acquire({...original,session_id:'other',generation:'9:9'}),null);
 assert.equal(guard.exclude(lease,'cleanup_failed'),false);
 assert.deepEqual(guard.counts(),{excluded:1,reasons:{draft_unproven:1}});
 assert.equal(guard.exclude(lease,'private text'),false);
});
test('仅靠空 composer 或无请求不能释放，缺少可验证的清理/提交结果保持排除',async()=>{
 const guard=createG2PaneGuard();const lease=guard.acquire(original);
 assert.equal(await guard.release(lease,{restoration:'unknown',observe:async()=>clean(),noRequests:async()=>true}),false);
 assert.equal(await guard.release(lease,{restoration:'marker_erased',observe:async()=>clean(),noRequests:async()=>true}),false);
 assert.equal(guard.available('pane-a'),false);
 assert.equal(guard.owns(lease,original),false);
});
test('原 session、进程、空输入与无在途请求双侧复核且有确证收尾才释放',async()=>{
 const guard=createG2PaneGuard();const lease=guard.acquire(original);let observations=0,checks=0;
 assert.equal(await guard.release(lease,{restoration:'marker_erased',verifyRestoration:async()=>true,observe:async()=>{observations++;return clean();},noRequests:async()=>{checks++;return true;}}),true);
 assert.equal(observations,2);assert.equal(checks,2);assert.equal(guard.available('pane-a'),true);
});
test('新实例、未空输入、请求复现、异常或伪造租约均不能解封',async()=>{
 for(const mode of ['new-session','not-empty','pending','exception','forged']) {
  const guard=createG2PaneGuard();const lease=guard.acquire(original);let calls=0;
  const result=await guard.release(mode==='forged'?{}:lease,{restoration:'submitted_recovered',verifyRestoration:async()=>true,
   observe:async()=>{if(mode==='exception')throw Error('private');return mode==='new-session'?{...clean(),session_id:'other'}:mode==='not-empty'?{...clean(),empty:false}:clean();},
   noRequests:async()=>{calls++;return mode!=='pending'||calls===1;}});
  assert.equal(result,false,mode);assert.equal(guard.available('pane-a'),false,mode);
 }
});
test('同一 run 的不同 G2 场景共享排除事实',()=>{
 const run=createG2RunContext();
 assert.equal(run.allows('g2-slow-start'),true);
 assert.equal(run.allows('g2-cold-start'),true);
 assert.equal(run.allows('g2-fixture-probe'),true);
 const a=run.forScenario('g2-sample');const b=run.forScenario('g2-interrupt-probe');
 a.g2PaneGuard.acquire(original);
 assert.equal(b.g2PaneGuard.available('pane-a'),false);
 assert.deepEqual(run.forScenario('boot'),{});
 assert.equal(run.allows('g2-setup'),false);
 assert.equal(run.allows('g2-fixture-probe'),true);
 assert.equal(run.allows('g2-input-edit'),true);
 assert.equal(run.allows('g2-draft-diagnostic'),true);
 assert.equal(run.allows('g2-interrupt-probe'),true);
 assert.equal(run.allows('g2-wait-probe'),true);
 assert.equal(run.allows('g2-failure-retry'),true);
 assert.equal(run.allows('g2-cold-start'),false);
 assert.equal(run.allows('g2-slow-start'),false);
 assert.equal(run.allows('launch-requests'),false);
 assert.equal(run.allows('g2-unregistered-scenario'),false);
});
test('场景释放必须有独立恢复证明，不能用空输入替代',async()=>{
 const guard=createG2PaneGuard(),lease=guard.acquire(original);
 assert.equal(await releaseG2Pane({guard,lease,identity:original,restoration:'submitted_recovered',restoreProof:async()=>false,verify:async()=>true,ready:async()=>true,noRequests:async()=>true}),false);
 assert.equal(guard.available('pane-a'),false);
 assert.equal(guard.owns(lease,original),false);
});
test('恢复时提交的身份已换代也要封存原租约',async()=>{
 const guard=createG2PaneGuard(),lease=guard.acquire(original);
 assert.equal(await releaseG2Pane({guard,lease,identity:{...original,generation:'9:9'},restoration:'marker_erased',restoreProof:async()=>true,verify:async()=>true,ready:async()=>true,noRequests:async()=>true}),false);
 assert.equal(guard.owns(lease,original),false);assert.equal(guard.available('pane-a'),false);
});
test('释放复核途中出现不确定事实，必须封存而不能迟到解封',async()=>{
 const guard=createG2PaneGuard(),lease=guard.acquire(original);let resume;
 const wait=new Promise((resolve)=>{resume=resolve;});
 const releasing=guard.release(lease,{restoration:'marker_erased',verifyRestoration:async()=>true,observe:async()=>{await wait;return clean();},noRequests:async()=>true});
 await new Promise((resolve)=>setImmediate(resolve));
 assert.equal(guard.exclude(lease,'identity_missing'),true);resume();
 assert.equal(await releasing,false);assert.equal(guard.available('pane-a'),false);assert.equal(guard.owns(lease,original),false);
});
test('释放期间禁止写权限但允许独立只读身份复核',async()=>{
 const guard=createG2PaneGuard(),lease=guard.acquire(original);
 const checks=guardedScopeChecks({guard,lease:()=>lease,identity:original,probe:async()=>true});
 assert.equal(await checks.write(),true);
 const released=await releaseG2Pane({guard,lease,identity:original,restoration:'marker_erased',restoreProof:async()=>true,
  verify:checks.read,ready:async()=>true,noRequests:async()=>true});
 assert.equal(released,true);
});
test('pane_closed 复核必须通过双侧验证才释放，失败则封存',async()=>{
 const guard=createG2PaneGuard(),lease=guard.acquire(original);
 assert.equal(await releaseG2Pane({guard,lease,identity:original,restoration:'pane_closed',restoreProof:async()=>true,
  verify:async()=>true,ready:async()=>true,noRequests:async()=>true}),true);
 assert.equal(guard.available('pane-a'),true);
 const lease2=guard.acquire(original);
 assert.equal(await releaseG2Pane({guard,lease:lease2,identity:original,restoration:'pane_closed',restoreProof:async()=>false,
  verify:async()=>true,ready:async()=>true,noRequests:async()=>true}),false);
 assert.equal(guard.available('pane-a'),false);
});
test('quarantine 封存全部既有租约并立即阻断后续 available/acquire/owns/release/allows',async()=>{
 const run=createG2RunContext();
 const guard=run.forScenario('g2-input-edit').g2PaneGuard;
 const second={pane_id:'pane-b',agent_id:'kimi-code',session_id:'session-b',generation:'2:3'};
 const leaseA=guard.acquire(original);
 const leaseB=guard.acquire(second);
 assert.ok(leaseA);assert.ok(leaseB);
 assert.equal(guard.owns(leaseA,original),true);
 assert.equal(guard.available('pane-c'),true);
 assert.equal(run.allows('g2-input-edit'),true);
 assert.equal(run.quarantine('cleanup_unconfirmed'),true);
 assert.equal(guard.owns(leaseA,original),false);
 assert.equal(guard.owns(leaseB,second),false);
 assert.equal(guard.available('pane-a'),false);
 assert.equal(guard.available('pane-c'),false);
 assert.equal(guard.acquire({pane_id:'pane-c',agent_id:'codex',session_id:'session-c',generation:'3:4'}),null);
 assert.equal(await guard.release(leaseA,{restoration:'marker_erased',verifyRestoration:async()=>true,observe:async()=>clean(),noRequests:async()=>true}),false);
 assert.equal(run.allows('g2-input-edit'),false);
 assert.equal(run.allows('g2-sample'),false);
 assert.equal(run.allows('boot'),false);
 assert.deepEqual(run.counts(),{excluded:2,reasons:{cleanup_unconfirmed:2},quarantined:true});
});
test('无既有租约时 quarantine 仍永久隔离 run 且拒绝自由文本原因',()=>{
 const run=createG2RunContext();
 const guard=run.forScenario('g2-sample').g2PaneGuard;
 assert.equal(run.allows('g2-sample'),true);
 assert.equal(guard.quarantine('private text'),true);
 assert.equal(guard.available('pane-a'),false);
 assert.equal(guard.acquire(original),null);
 assert.equal(run.allows('g2-sample'),false);
 assert.equal(run.allows('g2-input-edit'),false);
 assert.equal(run.allows('boot'),false);
 assert.deepEqual(run.counts(),{excluded:0,reasons:{},quarantined:true});
});
test('释放复核在途时触发 quarantine 不得迟到解封',async()=>{
 const guard=createG2PaneGuard(),lease=guard.acquire(original);let resume;
 const wait=new Promise((resolve)=>{resume=resolve;});
 const releasing=guard.release(lease,{restoration:'marker_erased',verifyRestoration:async()=>true,observe:async()=>{await wait;return clean();},noRequests:async()=>true});
 await new Promise((resolve)=>setImmediate(resolve));
 assert.equal(guard.quarantine('cleanup_unconfirmed'),true);
 resume();
 assert.equal(await releasing,false);
 assert.equal(guard.available('pane-a'),false);
 assert.equal(guard.owns(lease,original),false);
 assert.deepEqual(guard.counts(),{excluded:1,reasons:{cleanup_unconfirmed:1},quarantined:true});
});
