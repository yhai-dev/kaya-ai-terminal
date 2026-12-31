import {test} from 'node:test';
import assert from 'node:assert/strict';
import {preSubmitWitness,validPreSubmitWitness,validStablePreSubmitWitness,preSubmitStillCurrent} from './g2-pre-submit.mjs';
const identity={pane_id:'p',session_id:'s',generation:'1:2',agent_id:'codex'};
const frame={epoch:'e',revision:'8',gap:false,initialized:true,instances:[{...identity,activity:'unknown',activity_source:null}]};
const marker='g2-0123456789abcdef0123456789abcdef';
const make=(patch={})=>{let t=110;return {identity,marker,controlId:'control-1',draftTruthMs:100,now:()=>t++,readFeed:async()=>frame,readComposite:async()=>({reason:'ready',layout:'recognized',checkpoint:{epoch:'e',revision:'3',age_ms:2,input_state:'non_empty',activity:'unknown',marker:true}}),markerPresent:async()=>true,pending:()=>true,requestsIdle:()=>true,verify:async()=>true,...patch};};
test('one immutable composite frame yields honest shared timings and tolerates unrelated feed churn',async()=>{
 const p=await preSubmitWitness(make());assert.ok(p);assert.equal(validPreSubmitWitness(p),true);
 assert.equal(p.input.request_ms,p.screen.request_ms);assert.equal(p.input.response_ms,p.screen.response_ms);
 assert.equal(p.input.age_ms,p.screen.age_ms);assert.ok(!JSON.stringify(p).includes(marker));
 assert.equal(validPreSubmitWitness({...p,screen:{...p.screen,age_ms:p.screen.age_ms+1}}),false);
 const q=structuredClone(p);q.checked_ms+=20;q.input.request_ms+=20;q.input.response_ms+=20;q.screen.request_ms+=20;q.screen.response_ms+=20;q.input.revision='4';q.screen.revision='4';
 const stable={first:p,second:q,pretruth_screen_active:null};assert.equal(validStablePreSubmitWitness(stable),true);
 assert.equal(preSubmitStillCurrent(stable,frame,identity),true);
 q.input.age_ms=20;q.screen.age_ms=20;assert.equal(validStablePreSubmitWitness(stable),false);
});
test('native work, input Unknown, stale source, missing proof, actual request, and wrong scope cannot produce a submit witness',async()=>{
 for(const patch of [
 {readComposite:async()=>({reason:'ready',checkpoint:{epoch:'e',revision:'3',age_ms:2,input_state:'unknown',activity:'unknown',marker:true}})},
 {readComposite:async()=>({reason:'ready',checkpoint:{epoch:'e',revision:'3',age_ms:20,input_state:'non_empty',activity:'unknown',marker:true}})},
 {readComposite:async()=>({reason:'ready',layout:'private text',checkpoint:{epoch:'e',revision:'3',age_ms:2,input_state:'non_empty',activity:'unknown',marker:true}})},
 {readComposite:async()=>({reason:'ready',layout:'recognized',extra:'forbidden',checkpoint:{epoch:'e',revision:'3',age_ms:2,input_state:'non_empty',activity:'unknown',marker:true}})},
 {readComposite:async()=>({reason:'probe_unavailable',checkpoint:null})}, {pending:()=>false},{requestsIdle:()=>false},{verify:async()=>false},
 {readFeed:async()=>({...frame,instances:[{...identity,activity:'running',activity_source:'native_hook'}]})},
 {readFeed:async()=>({...frame,instances:[{...identity,session_id:'other',activity:'unknown'}]})},
 ]) assert.equal(await preSubmitWitness(make(patch)),null);
});
test('typing-induced Active is preserved while producing no stable proof',async()=>{
 let seen=null;const value=await preSubmitWitness(make({readComposite:async()=>({reason:'ready',checkpoint:{epoch:'e',revision:'3',age_ms:2,input_state:'non_empty',activity:'active',marker:true}}),onActive:event=>{seen=event;}}));
 assert.equal(value,null);assert.equal(seen.kind,'screen');assert.equal(seen.revision,'3');
});
