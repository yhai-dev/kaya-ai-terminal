import {test} from 'node:test';
import assert from 'node:assert/strict';
import {preSubmitWitness,validPreSubmitWitness,validStablePreSubmitWitness,preSubmitStillCurrent,collectStablePreSubmit} from './g2-pre-submit.mjs';
const identity={pane_id:'p',session_id:'s',generation:'1:2',agent_id:'codex'};
const frame={epoch:'e',revision:'3',gap:false,initialized:true,instances:[{...identity,activity:'unknown',activity_source:null}]};
const make=(patch={})=>{let t=110;return {identity,marker:'g2-0123456789abcdef0123456789abcdef',controlId:'control-1',draftTruthMs:100,
 now:()=>t++,readFeed:async()=>frame,readComposite:async()=>({reason:'ready',checkpoint:{input_state:'non_empty',activity:'unknown',marker:true,age_ms:2,epoch:'e',revision:'3'}}),markerPresent:async()=>true,pending:()=>true,requestsIdle:()=>true,verify:async()=>true,...patch};};
test('同一新鲜 feed 行证明未提交 marker、输入非空且未报告 Active，保留证明但不声称物理空闲',async()=>{
 const proof=await preSubmitWitness(make());
 assert.equal(proof.screen.activity,'unknown');assert.equal(proof.input.input_state,'non_empty');assert.equal(proof.control_id,'control-1');
 assert.ok(!JSON.stringify(proof).includes('0123456789abcdef'));
 assert.equal(validPreSubmitWitness(proof),true);
 assert.equal(validPreSubmitWitness({...proof,no_request:false}),false);
 assert.equal(validPreSubmitWitness({...proof,screen:{...proof.screen,revision:'4'}}),false);
});
test('Active、票已消费、marker 缺失、帧换代或旧样本都零提交凭证',async()=>{
 for(const patch of [
  {readComposite:async()=>({reason:'ready',checkpoint:{input_state:'non_empty',activity:'active',marker:true,age_ms:2,epoch:'e',revision:'3'}})},
  {pending:()=>false},{markerPresent:async()=>false},
  {readComposite:async()=>({reason:'ready',checkpoint:{input_state:'unknown',activity:'unknown',marker:true,age_ms:2,epoch:'e',revision:'3'}})},
  {readComposite:async()=>({reason:'ready',checkpoint:{input_state:'non_empty',activity:'unknown',marker:true,age_ms:20,epoch:'e',revision:'3'}})},
  {readComposite:async()=>({reason:'ready',checkpoint:{input_state:'non_empty',activity:'unknown',marker:true,age_ms:30001,epoch:'e',revision:'3'}})},
 ]) assert.equal(await preSubmitWitness(make(patch)),null);
});
test('检查期间看到同帧 screen Active 时显式锁存，后续不得当成未观察过',async()=>{
 let seen=null;
 const result=await preSubmitWitness(make({readComposite:async()=>({reason:'ready',checkpoint:{input_state:'non_empty',activity:'active',marker:true,age_ms:2,epoch:'e',revision:'3'}}),onActive:(event)=>{seen=event;}}));
 assert.equal(result,null); assert.equal(seen.kind,'screen'); assert.equal(seen.epoch,'e'); assert.equal(seen.revision,'3');
});
test('同实例原生 running 也是提交前已观察活动，不能作为新任务起点',async()=>{
 const native=structuredClone(frame);native.instances[0].activity='running';native.instances[0].activity_source='native_hook';
 let seen=null;
 const result=await preSubmitWitness(make({readFeed:async()=>native,onActive:(event)=>{seen=event;}}));
 assert.equal(result,null); assert.equal(seen.kind,'native');
});
test('稳定草稿要求两次不同新鲜水位并保留更早的输入活跃观察',async()=>{
 const first=await preSubmitWitness(make());
 const second=structuredClone(first); second.checked_ms+=20; second.input.request_ms+=20; second.input.response_ms+=20; second.screen.request_ms+=20; second.screen.response_ms+=20; second.input.revision='4';second.screen.revision='4';
 const stable={first,second,pretruth_screen_active:{epoch:'e',revision:'2',observed_ms:105}};
 assert.equal(validStablePreSubmitWitness(stable),true);
 assert.equal(validStablePreSubmitWitness({...stable,second:first}),false);
 assert.equal(validStablePreSubmitWitness({...stable,pretruth_screen_active:{epoch:'e',revision:'5',observed_ms:140}}),false);
 const current=structuredClone(frame); current.revision='4';
 assert.equal(preSubmitStillCurrent(stable,current,identity),true);
 const running=structuredClone(current);running.instances[0].activity='running';running.instances[0].activity_source='native_hook';
 assert.equal(preSubmitStillCurrent(stable,running,identity),false);
 current.revision='5'; assert.equal(preSubmitStillCurrent(stable,current,identity),true);
});
test('输入期 screen Active 留在同次见证，之后两帧稳定草稿才允许继续',async()=>{
 let t=100,calls=0;
 const first=await preSubmitWitness(make());
 const second=structuredClone(first);second.checked_ms+=20;second.input.request_ms+=20;second.input.response_ms+=20;second.screen.request_ms+=20;second.screen.response_ms+=20;second.input.revision='4';second.screen.revision='4';
 const value=await collectStablePreSubmit({draftTruthMs:100,controlId:'control-1',now:()=>t,sleep:async()=>{t+=10;},keepSafe:async()=>true,
  readWitness:async(onActive)=>{calls++;if(calls===1){t=105;onActive({kind:'screen',epoch:'e',revision:'2',observed_ms:105});return null;}if(calls===2){t=115;return first;}t=135;return second;}});
 assert.equal(value.pretruth_screen_active.revision,'2');assert.equal(value.first.input.revision,'3');assert.equal(value.second.input.revision,'4');
});
test('输入期 native Running 立即终止且保留已观察 screen 活跃',async()=>{
 let t=100,calls=0;
 const value=await collectStablePreSubmit({draftTruthMs:100,controlId:'control-1',now:()=>t,sleep:async()=>{t+=10;},keepSafe:async()=>true,
  readWitness:async(onActive)=>{calls++;t+=5;onActive({kind:calls===1?'screen':'native',epoch:'e',revision:calls===1?'2':'3',observed_ms:t});return null;}});
 assert.equal(value.status,'pretruth_active');assert.equal(value.pretruth_observation.revision,'2');assert.equal(calls,2);
});
