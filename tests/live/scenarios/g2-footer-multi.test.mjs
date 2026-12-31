import {test} from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import {preSubmitWitness,validPreSubmitDiagnostics} from './g2-pre-submit.mjs';
import {measurePositive} from './g2-sample.mjs';
const identity={pane_id:'p',session_id:'s',generation:'1:2',agent_id:'codex'};
const marker='g2-0123456789abcdef0123456789abcdef';
const frame={epoch:'e',revision:'4',gap:false,initialized:true,instances:[{...identity,activity:'unknown',activity_source:null}]};
const variants=['codex_footer_two_warnings','codex_footer_warning_then_other','codex_footer_other_then_warning','codex_footer_two_other_rows','codex_footer_three_or_more'];
async function sample(layout,patch={}, record=()=>{}) {
 const reasons=[];let time=110;
 const value={epoch:'e',revision:'3',age_ms:1,input_state:'unknown',activity:'unknown',marker:true,...patch};
 const witness=await preSubmitWitness({identity,marker,controlId:'control-1',draftTruthMs:100,now:()=>time++,readFeed:async()=>frame,markerPresent:async()=>true,pending:()=>true,requestsIdle:()=>true,verify:async()=>true,onReason:r=>{reasons.push(r);record(r);},readComposite:async()=>({reason:'ready',layout,checkpoint:value})});
 return {witness,reasons};
}
test('未知状态在每个闭集布局下仍拒绝提交，记录其真实类别一次',async()=>{
 for(const code of variants) {
  const {witness,reasons}=await sample(code);
  assert.equal(witness,null);
  assert.deepEqual(reasons,['ready',`input_unknown_layout_${code}`]);
  assert.equal(validPreSubmitDiagnostics({[`input_unknown_layout_${code}`]:1}),true);
 }
 assert.equal(validPreSubmitDiagnostics({input_unknown_layout_codex_footer_multiple_rows:1}),true);
});
test('任意文字、旧帧和 active 不产出多行分类',async()=>{
 assert.deepEqual((await sample('private text')).reasons,['invalid_diagnostic']);
 assert.deepEqual((await sample(variants[0],{age_ms:15})).reasons,['ready','stale_source']);
 assert.deepEqual((await sample(variants[0],{activity:'active'})).reasons,['ready','sample_screen_active']);
 assert.equal(validPreSubmitDiagnostics({'input_unknown_layout_secret':1}),false);
});

test('真实计数器对两种同帧分类分别计数且拒绝未知值，不提交',async()=>{
 let submits=0;
 const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'screen',scenario:'quiet-work',metric:'active',bucket:'supported'};
 const result=await measurePositive({id:'a-1',instance:'i',group,identity,ready:async()=>true,verify:async()=>true,arm:()=> 'control-1',
  prepare:async(_id,record)=>{await sample(variants[1],{},record);await sample(variants[3],{},record);await sample(variants[1],{},record);record('private text');return {status:'draft_unproven'};},
  earlyReceipt:()=>null,clear:()=>true,submit:()=>{submits++;},read:async()=>frame,now:()=>100});
 assert.deepEqual(result.pre_submit_diagnostics,{ready:3,input_unknown_layout_codex_footer_warning_then_other:2,input_unknown_layout_codex_footer_two_other_rows:1});
 assert.equal(result.reason,'draft_unproven');assert.equal(result.attempt.expected,'unknown');assert.equal(submits,0);
});

test('真实只读桥只放行固定多行码，拒绝任意正文与错误臂',async()=>{
 const source=readFileSync(new URL('./verify-scope.mjs',import.meta.url),'utf8').replace(/^import .*;\n/gm,'');
 globalThis.window={};
 const checkpoint={epoch:'e',revision:'3',age_ms:2,input_state:'unknown',activity:'unknown',marker:true};
 let reply={reason:'ready',checkpoint};
 const bridge=new Function('invoke',`${source}\nreturn window.__verifyReadOnly;`)(async()=>reply);
 const request={operation:'draft_checkpoint_diagnostic',pane_id:'p',agent:'codex',generation:'1:2',session_id:'s',marker};
 try {
  for(const layout of variants){reply={reason:'ready',checkpoint,layout};assert.deepEqual(await bridge(request),{ok:true,value:reply});}
  reply={reason:'ready',checkpoint,layout:'private body'};assert.notEqual((await bridge(request)).ok,true);
  reply={reason:'screen_sample_rejected',checkpoint:null,layout:variants[0]};assert.notEqual((await bridge(request)).ok,true);
 } finally {delete globalThis.window;}
});
