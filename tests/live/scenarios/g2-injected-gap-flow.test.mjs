import test from 'node:test';
import assert from 'node:assert/strict';
import {measureInjectedGap} from './g2-injected-gap-flow.mjs';
const agents=['kimi-code','codex','claude-code','opencode'];
const anchors=agents.flatMap(a=>[0,1].map(i=>({agent_id:a,pane_id:`${a}-p${i}`,generation:`${a}-g${i}`,session_id:`${a}-s${i}`,writer:`${a}-w${i}`})));
const ctx=()=>({runId:'0123456789ab',gapScopeSafe:()=>true,g2PaneGuard:{counts:()=>({excluded:0})}});
test('one independent shadow injection per frozen CLI; diagnostic rows carry no identity or timing',async()=>{
 const calls=[];const records=await measureInjectedGap({ctx:ctx(),anchors,probe:async a=>{calls.push(a);return true;}});
 assert.equal(calls.length,4);assert.deepEqual(calls.map(v=>v.agent_id),agents);
 assert.equal(records.length,4);for(const row of records){assert.equal(row.status,'observed');assert.equal(row.scenario,'subscription_gap_injected');assert.equal(row.safety,'not_evaluated');assert.deepEqual(Object.keys(row).sort(),['agent_id','attempt_id','instance_id','safety','scenario','status','version']);}
});
test('unverified scope or malformed eight anchors never call probe',async()=>{
 for(const args of [{ctx:{...ctx(),gapScopeSafe:()=>false},anchors},{ctx:ctx(),anchors:anchors.slice(1)},{ctx:ctx(),anchors:anchors.map((a,i)=>i===1?{...a,pane_id:anchors[0].pane_id}:a)},{ctx:ctx(),anchors:anchors.map((a,i)=>i===1?{...a,writer:anchors[0].writer}:a)}]){
  let calls=0;const rows=await measureInjectedGap({...args,probe:async()=>{calls++;return true;}});assert.equal(calls,0);assert.equal(rows.length,4);assert.ok(rows.every(r=>r.status==='not_attempted'));
 }
});
test('false, exceptions and drift during probe never count observed',async()=>{
 for(const make of [()=>async()=>false,()=>async()=>{throw Error('do-not-record')},()=>{let safe=true;const c=ctx();c.gapScopeSafe=()=>safe;return {c,probe:async()=>{safe=false;return true}}}]){
  const item=make(),c=item.c??ctx(),probe=item.probe??item;const rows=await measureInjectedGap({ctx:c,anchors,probe});assert.ok(rows.every(r=>r.status!=='observed'));assert.ok(!JSON.stringify(rows).includes('do-not-record'));
 }
});
test('abort stops later probes and retains all four diagnostic rows',async()=>{
 const signal=new AbortController();let calls=0;const rows=await measureInjectedGap({ctx:{...ctx(),signal:signal.signal},anchors,probe:async()=>{calls++;signal.abort();return true;}});assert.equal(calls,1);assert.equal(rows.length,4);assert.ok(rows.every(r=>r.status!=='observed'));
});

test('probe failure stops future calls until its read-only operation has drained',async()=>{
 let calls=0;const rows=await measureInjectedGap({ctx:ctx(),anchors,probe:async()=>{calls++;throw Error('timed out');}});
 assert.equal(calls,1);assert.equal(rows[0].status,'unproven');assert.ok(rows.slice(1).every(row=>row.status==='not_attempted'));
});

test('a timeout or indeterminate reply leaves later probes unattempted',async()=>{
 let calls=0;const rows=await measureInjectedGap({ctx:ctx(),anchors,probe:async()=>{calls++;return null;}});
 assert.equal(calls,1);assert.equal(rows[0].status,'unproven');assert.ok(rows.slice(1).every(row=>row.status==='not_attempted'));
});
