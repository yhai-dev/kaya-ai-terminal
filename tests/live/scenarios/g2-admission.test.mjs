import {test} from 'node:test';
import assert from 'node:assert/strict';
import {createG2RunContext} from './g2-pane-guard.mjs';
import {runGuardedFixtureProbe} from './g2-probe.mjs';
import {runGuardedInterruptProbe} from './g2-interrupt.mjs';
import {runGuardedWaitProbe} from './g2-wait-probe.mjs';
import {runGuardedRetryProbe} from './g2-failure-retry.mjs';
const original={pane_id:'pane-a',agent_id:'codex',session_id:'session-a',generation:'1:2'};
test('clean context admits g2-fixture-probe and g2-cold-start while rejecting unknown g2 scenarios',()=>{
 const context=createG2RunContext();
 assert.equal(context.allows('g2-fixture-probe'),true);
 assert.equal(context.allows('g2-cold-start'),true);
 assert.equal(context.allows('g2-unknown'),false);
});
test('guarded probes remain independently reachable while an uncertain pane stays sealed across generation',async()=>{
 const context=createG2RunContext();const guard=context.forScenario('g2-interrupt-probe').g2PaneGuard;
 const lease=guard.acquire(original);guard.exclude(lease,'restoration_unproven');
 for(const [id,run] of [['g2-fixture-probe',runGuardedFixtureProbe],['g2-interrupt-probe',runGuardedInterruptProbe],['g2-wait-probe',runGuardedWaitProbe],['g2-failure-retry',runGuardedRetryProbe]]) {
  assert.equal(context.allows(id),true,id);
  let writes=0;
  await assert.rejects(run({guard,identity:{...original,session_id:'new',generation:'9:9'},verify:async()=>true,ready:async()=>true,noRequests:async()=>true,run:async keys=>{await keys.beforeKey();writes++;}}));
  assert.equal(writes,0,id);
  const result=await run({guard,identity:{...original,pane_id:`${id}-fresh`},verify:async()=>true,ready:async()=>true,noRequests:async()=>true,run:async keys=>{await keys.beforeKey();writes++;return {status:'unproven'};}});
  assert.equal(writes,1,id);assert.equal(result.lease_released,false,id);
 }
 assert.equal(context.allows('g2-cold-start'),false);
 assert.equal(context.allows('g2-sample'),true);
 assert.equal(context.allows('g2-slow-start'),false);
});
