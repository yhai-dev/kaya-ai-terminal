import test from 'node:test';
import assert from 'node:assert/strict';
import {runNativeWaitFlow,validNativeWaitAnchors,matchesNativeWaitAnchor} from './g2-native-wait-flow.mjs';
import {summarizeNativeWait} from './g2-native-wait-summary.mjs';
const agents=['kimi-code','codex','claude-code','opencode'];
const anchors=agents.flatMap((agent_id,i)=>[1,2].map(n=>({agent_id,pane_id:`p${i}${n}`,session_id:`s${i}${n}`,generation:`g${i}${n}`,writer:`w${i}${n}`})));
const base=()=>({nativeSetupScopeSafe:()=>true,g2PaneGuard:{counts:()=>({excluded:0})},fixtureControl:{},captureNativeWaitRead:async()=>true});
test('同一运行完成八锚后才进入 Kimi wait，setup ok 不是等待通过',async()=>{
 const calls=[],ctx=base();
 const result=await runNativeWaitFlow(ctx,{record:s=>calls.push(s),beforeWait:async()=>calls.push('closed'),setup:async(c)=>{assert.equal(c.captureNativeSetupAnchors(anchors),true);return {setup_ok:true,ok:false,scope:'native_setup_only',evidence_file:'setup'};},wait:async(c)=>{assert.equal(c.g2PaneGuard,ctx.g2PaneGuard);assert.equal(c.nativeWaitAnchors.length,2);assert.ok(c.nativeWaitAnchors.every(v=>v.agent_id==='kimi-code'));return {ok:false,evidence_file:'wait'};}});
 assert.deepEqual(calls,['preflight','native_setup','wait_prepare','closed','wait','finish']);assert.equal(result.ok,false);assert.equal(result.reason,'diagnostic_only');
});
test('缺锚、重复 writer、错误范围与封存都不能写 wait',async()=>{
 for(const bad of [anchors.slice(1),anchors.map((x,i)=>i===1?{...x,writer:anchors[0].writer}:x),anchors.map((x,i)=>i===0?{...x,agent_id:'other'}:x)])assert.equal(validNativeWaitAnchors(bad),false);
 for(const scenario of ['missing','unsafe','excluded','bad_setup']){
  let waited=0;const ctx=base();if(scenario==='unsafe')ctx.nativeSetupScopeSafe=()=>false;if(scenario==='excluded')ctx.g2PaneGuard.counts=()=>({excluded:1});
  const r=await runNativeWaitFlow(ctx,{record:()=>{},beforeWait:async()=>{},setup:async(c)=>{if(scenario!=='missing')c.captureNativeSetupAnchors(anchors);return {setup_ok:scenario!=='bad_setup',scope:'native_setup_only'};},wait:async()=>{waited++;}});
  assert.equal(waited,0);assert.equal(r.ok,false);
 }
});
test('重复 snapshot、错实例、屏幕来源和自由字段不得形成 native 事实',()=>{
 const identity=anchors[0],row={tab_id:identity.pane_id,agent_id:identity.agent_id,generation:identity.generation,native_observation:{source:'native_hook',observation_health:'observed',activity:'running',pending_requests:[{kind:'input',state:'reported_pending'}]},capability_evidence:{input_request:{state:'observed'}}};
 assert.deepEqual(summarizeNativeWait([row],identity),{native:'observed',activity:'running',input:'pending',capability:'observed'});
 assert.equal(summarizeNativeWait([row,row],identity),null);
 assert.equal(summarizeNativeWait([{...row,generation:'other'}],identity),null);
 assert.equal(summarizeNativeWait([{...row,native_observation:{...row.native_observation,source:'screen'}}],identity),null);
 assert.deepEqual(summarizeNativeWait([{...row,native_observation:undefined}],identity),{native:'missing',activity:'unknown',input:'unknown',capability:'unknown'});
 const shape=(pending,cap={})=>summarizeNativeWait([{...row,native_observation:{...row.native_observation,pending_requests:pending},capability_evidence:cap}],identity);
 assert.equal(shape([{kind:'input',state:'resolved',native_request_id:'ignored'}]).input,'none');
 assert.equal(shape([{kind:'input',state:'resolved'},{kind:'input',state:'confirmed_pending'}]).input,'pending');
 assert.equal(shape([{kind:'input',state:'unknown'}]).input,'unknown');
 assert.equal(shape([],{}).capability,'unknown');
});
test('选中项必须同 pane、session、generation 和 writer',()=>{
 const a=anchors[0];assert.equal(matchesNativeWaitAnchor(a,a,a.writer),true);
 for(const key of ['pane_id','agent_id','generation','session_id'])assert.equal(matchesNativeWaitAnchor(a,{...a,[key]:'other'},a.writer),false);
 assert.equal(matchesNativeWaitAnchor(a,a,'other'),false);
});
