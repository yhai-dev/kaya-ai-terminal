import test from 'node:test';import assert from 'node:assert/strict';
import {measureInjectedConflict,measureInjectedGap} from './g2-injected-gap-flow.mjs';
const ids=['kimi-code','codex','claude-code','opencode'];
const anchors=ids.flatMap(a=>[0,1].map(i=>({pane_id:`${a}-${i}`,agent_id:a,generation:`${a}-g${i}`,session_id:`${a}-s${i}`,writer:`${a}-w${i}`})));
const ctx=()=>({runId:'0123456789ab',conflictScopeSafe:()=>true,g2PaneGuard:{counts:()=>({excluded:0})}});
test('separate conflict run records one shadow diagnostic per version without invoking gap',async()=>{
 let conflictCalls=0,gapCalls=0;const rows=await measureInjectedConflict({ctx:ctx(),anchors,probe:async()=>{conflictCalls++;return true;}});
 assert.equal(conflictCalls,4);assert.equal(gapCalls,0);assert.deepEqual(rows.map(r=>r.agent_id),ids);
 assert.ok(rows.every(r=>r.scenario==='projection_conflict_injected'&&r.status==='observed'&&r.safety==='not_evaluated'));
 const unrelated=await measureInjectedGap({ctx:ctx(),anchors,probe:async()=>{gapCalls++;return true;}});assert.equal(gapCalls,0);assert.ok(unrelated.every(r=>r.status==='not_attempted'));
});
test('untrusted or malformed anchor and scope never invoke projection probe',async()=>{
 for(const opts of [{ctx:{...ctx(),conflictScopeSafe:()=>false},anchors},{ctx:ctx(),anchors:anchors.slice(1)},{ctx:ctx(),anchors:anchors.map((x,i)=>i===1?{...x,writer:anchors[0].writer}:x)}]){
  let calls=0;const rows=await measureInjectedConflict({...opts,probe:async()=>{calls++;return true;}});assert.equal(calls,0);assert.equal(rows.length,4);assert.ok(rows.every(r=>r.status==='not_attempted'));
 }
});
test('missing result, timeout or exception cannot count pass or continue into next probe',async()=>{
 for(const probe of [async()=>null,async()=>{throw Error('private')}]){let calls=0;const rows=await measureInjectedConflict({ctx:ctx(),anchors,probe:async(...a)=>{calls++;return probe(...a);}});assert.equal(calls,1);assert.equal(rows[0].status,'unproven');assert.ok(rows.slice(1).every(r=>r.status==='not_attempted'));assert.ok(!JSON.stringify(rows).includes('private'));}
});
