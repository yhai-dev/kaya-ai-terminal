import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, writeFileSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createHash } from 'node:crypto';
import { createInputEditRecorder } from './g2-input-edit-evidence.mjs';
const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'screen',scenario:'input-edit',metric:'active',bucket:'supported'};
const attempt={id:'a1',instance:'instance-1',group,expected:'present',observed:'present',truth_ms:100,observed_ms:120,safety:null};
const proof={activity:'active',marker:true,input_state:'non_empty',age_ms:1,epoch:'e',revision:'2',request_ms:110,response_ms:111};
test('输入编辑记录只接受有效同帧时序证明并拒绝自由正文',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-input-'));const contract=join(dir,'contract');writeFileSync(contract,'frozen');
 const sha=createHash('sha256').update('frozen').digest('hex');
 try {
  const record=createInputEditRecorder({path:join(dir,'out'),groups:[group],contracts:[{path:contract,sha256:sha}]});
  record({attempt,reason:'matched',cleanup_reason:'verified',source_reason:'none',proof,candidate:null});
  assert.throws(()=>record({attempt:{...attempt,id:'a2'},reason:'matched',cleanup_reason:'verified',source_reason:'none',proof:{...proof,request_ms:100},candidate:null}),/invalid/);
  assert.throws(()=>record({attempt:{...attempt,id:'a3'},reason:'matched',cleanup_reason:'verified',source_reason:'none',proof:{...proof,text:'secret'},candidate:null}),/invalid/);
  assert.equal(readFileSync(join(dir,'out'),'utf8').includes('secret'),false);
 } finally {rmSync(dir,{recursive:true,force:true});}
});
test('idle_candidate 作为单独候选保留，不得作为已确认违规',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-input-'));const contract=join(dir,'contract');writeFileSync(contract,'frozen');
 const sha=createHash('sha256').update('frozen').digest('hex');
 try {
  const record=createInputEditRecorder({path:join(dir,'out'),groups:[group],contracts:[{path:contract,sha256:sha}]});
  record({attempt:{...attempt,observed:'unknown',observed_ms:null},reason:'idle_candidate_with_draft',cleanup_reason:'verified',source_reason:'none',proof:null,candidate:{kind:'idle_candidate_with_draft',observed_ms:120,proof:{...proof,activity:'idle_candidate'}}});
  assert.throws(()=>record({attempt:{...attempt,id:'a2',observed:'unknown',observed_ms:null},reason:'idle_candidate_with_draft',cleanup_reason:'verified',source_reason:'none',proof:null,candidate:{kind:'idle_candidate_with_draft',observed_ms:120,proof:{...proof,activity:'idle_candidate',age_ms:15}}}),/invalid/);
 } finally {rmSync(dir,{recursive:true,force:true});}
});
test('拒因只接受固定闭集，不得将私有文本写入报告',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-input-reason-'));const contract=join(dir,'contract');writeFileSync(contract,'frozen');
 try {const record=createInputEditRecorder({path:join(dir,'out'),groups:[group],contracts:[{path:contract,sha256:createHash('sha256').update('frozen').digest('hex')}]});
  assert.throws(()=>record({attempt,reason:'matched',cleanup_reason:'verified',source_reason:'private text',proof,candidate:null}),/invalid/);
  record({attempt,reason:'matched',cleanup_reason:'verified',source_reason:'render_fingerprint_mismatch',proof,candidate:null});
  assert.ok(!readFileSync(join(dir,'out'),'utf8').includes('private text'));
 } finally {rmSync(dir,{recursive:true,force:true});}
});
test('清理阶段短码必须与最终结果一致且拒绝自由文本',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-input-cleanup-'));const contract=join(dir,'contract');writeFileSync(contract,'frozen');
 try {const record=createInputEditRecorder({path:join(dir,'out'),groups:[group],contracts:[{path:contract,sha256:createHash('sha256').update('frozen').digest('hex')}]});
  assert.throws(()=>record({attempt,reason:'matched',source_reason:'none',cleanup_reason:'private text',proof,candidate:null}),/invalid/);
  assert.throws(()=>record({attempt,reason:'matched',source_reason:'none',cleanup_reason:'backspace_unsettled',proof,candidate:null}),/invalid/);
  record({attempt:{...attempt,id:'a4',observed:'unknown',observed_ms:null},reason:'cleanup_failed',source_reason:'none',cleanup_reason:'backspace_unsettled',proof:null,candidate:null});
  assert.ok(!readFileSync(join(dir,'out'),'utf8').includes('private text'));
 } finally {rmSync(dir,{recursive:true,force:true});}
});
test('input 原始首行保留闭集所选品牌，默认全部',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-input-selection-'));try {
  const contract=join(dir,'c');writeFileSync(contract,'x');const contracts=[{path:contract,sha256:createHash('sha256').update('x').digest('hex')}];
  for(const selectedAgent of [null,'codex']) {
   const path=join(dir,selectedAgent??'all');const record=createInputEditRecorder({path,groups:[group],contracts,selectedAgent});
   assert.equal(JSON.parse(readFileSync(path,'utf8').split('\n')[0]).selected_agent,selectedAgent);
   if(selectedAgent) assert.throws(()=>record({attempt:{...attempt,group:{...group,agent:'kimi-code'}},reason:'matched',cleanup_reason:'verified',source_reason:'none',proof,candidate:null}),/g2_selection_invalid/);
  }
  assert.throws(()=>createInputEditRecorder({path:join(dir,'bad'),groups:[group],contracts,selectedAgent:'private text'}),/invalid/);
 } finally {rmSync(dir,{recursive:true,force:true});}
});
