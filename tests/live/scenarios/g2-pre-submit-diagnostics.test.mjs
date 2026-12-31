import {test} from 'node:test';import assert from 'node:assert/strict';
import {preSubmitWitness,validPreSubmitDiagnostics} from './g2-pre-submit.mjs';
import {measurePositive} from './g2-sample.mjs';
const identity={pane_id:'p',session_id:'s',generation:'1:2',agent_id:'codex'};
const marker='g2-0123456789abcdef0123456789abcdef';
const frame={epoch:'e',revision:'4',gap:false,initialized:true,instances:[{...identity,activity:'unknown',activity_source:null}]};
const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'screen',scenario:'quiet-work',metric:'active',bucket:'supported'};
test('输入状态未知时保留同帧的闭集布局，不输出 marker 或自由文本',async()=>{
 const reasons=[];let time=110;
 const base={identity,marker,controlId:'control-1',draftTruthMs:100,now:()=>time++,readFeed:async()=>frame,markerPresent:async()=>true,pending:()=>true,requestsIdle:()=>true,verify:async()=>true,onReason:r=>reasons.push(r)};
 const checkpoint={epoch:'e',revision:'3',age_ms:1,input_state:'unknown',activity:'unknown',marker:true};
 assert.equal(await preSubmitWitness({...base,readComposite:async()=>({reason:'render_fingerprint_mismatch',checkpoint:null})}),null);
 assert.equal(await preSubmitWitness({...base,readComposite:async()=>({reason:'ready',layout:'recognized',checkpoint})}),null);
 assert.equal(await preSubmitWitness({...base,readComposite:async()=>({reason:'ready',checkpoint})}),null);
 assert.equal(await preSubmitWitness({...base,readComposite:async()=>({reason:'ready',layout:'private body',checkpoint})}),null);
 assert.equal(await preSubmitWitness({...base,readComposite:async()=>({reason:'ready',layout:'recognized',checkpoint:{...checkpoint,age_ms:60}})}),null);
 assert.deepEqual(reasons,['render_fingerprint_mismatch','ready','input_unknown_layout_recognized','ready','input_unknown_layout_missing','invalid_diagnostic','ready','stale_source']);
 assert.ok(!JSON.stringify(reasons).includes(marker));
});
test('未成真值的采样也保存每次固定拒因，拒绝自由文本和越界计数',async()=>{
 const result=await measurePositive({id:'a-1',instance:'i',group,identity,ready:async()=>true,verify:async()=>true,arm:()=> 'control-1',prepare:async(_id,record)=>{record('ready');record('input_unknown_layout_footer_missing');record('input_unknown_layout_private');return {status:'draft_unproven'};},earlyReceipt:()=>null,clear:()=>true,read:async()=>frame,now:()=>100});
 assert.deepEqual(result.pre_submit_diagnostics,{ready:1,input_unknown_layout_footer_missing:1});assert.equal(result.attempt.expected,'unknown');
 assert.equal(validPreSubmitDiagnostics({ready:1,input_unknown:1}),true);assert.equal(validPreSubmitDiagnostics({input_unknown_layout_private:1}),false);assert.equal(validPreSubmitDiagnostics({ready:129}),false);
});
