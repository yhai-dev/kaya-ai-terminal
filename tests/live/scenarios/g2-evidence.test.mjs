import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { createHash } from 'node:crypto';
import { createG2Recorder } from './g2-evidence.mjs';
const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'screen',scenario:'quiet-work',metric:'active',bucket:'supported'};
const row={attempt:{id:'a-1',instance:'instance-1',group,expected:'unknown',observed:'unknown',truth_ms:null,observed_ms:null,safety:null},reason:'not_ready',completion:null,proof:null,safety_candidate:null,pre_submit:null,pre_submit_diagnostics:{},receipt:null,pretruth_observation:null,early_receipt:null};
const firstDraft={control_id:'control-1',draft_truth_ms:50,checked_ms:65,marker_confirmed:true,no_request:true,input:{input_state:'non_empty',age_ms:2,request_ms:60,response_ms:61,epoch:'e',revision:'1'},screen:{activity:'unknown',age_ms:2,request_ms:60,response_ms:61,epoch:'e',revision:'1'}};
const secondDraft={...firstDraft,checked_ms:80,input:{...firstDraft.input,request_ms:70,response_ms:71,revision:'2'},screen:{...firstDraft.screen,request_ms:70,response_ms:71,revision:'2'}};
const draft={first:firstDraft,second:secondDraft,pretruth_screen_active:null};
test('冻结文件哈希匹配后逐条落盘，仅允许无正文的合法记录',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-recorder-'));
 try {
  const contract=join(dir,'contract'); writeFileSync(contract,'frozen');
  const digest=createHash('sha256').update('frozen').digest('hex');
  const path=join(dir,'attempts.jsonl');
  const record=createG2Recorder({path,groups:[group],contracts:[{path:contract,sha256:digest}]});
  record(row);
  const lines=readFileSync(path,'utf8').trim().split('\n').map(JSON.parse);
  assert.equal(lines.length,2); assert.deepEqual(lines[1],row);
  const proven={attempt:{...row.attempt,id:'a-2',expected:'present',observed:'present',truth_ms:100,observed_ms:125},reason:'matched',completion:{id:'control-1',held_id:'held-1',protocol:'responses',outcome:'response_finished',truth_ms:130},proof:{activity:'active',age_ms:5,request_ms:120,response_ms:121,epoch:'e',revision:'3'},safety_candidate:{kind:'idle_candidate_while_held',control_id:'control-1',observed_ms:118,proof:{activity:'idle_candidate',age_ms:3,request_ms:110,response_ms:111,epoch:'e',revision:'2'}},pre_submit:draft,pre_submit_diagnostics:{},receipt:{control_id:'control-1',held_id:'held-1',protocol:'responses',truth_ms:100},pretruth_observation:null,early_receipt:null};
  record(proven);
  assert.throws(()=>record({...proven,attempt:{...proven.attempt,id:'a-3'},proof:{...proven.proof,age_ms:20}}),/record/);
  assert.throws(()=>record({...proven,attempt:{...proven.attempt,id:'a-4'},safety_candidate:{...proven.safety_candidate,proof:{...proven.safety_candidate.proof,age_ms:10}}}),/record/);
  assert.throws(()=>record({...proven,attempt:{...proven.attempt,id:'a-5'},pre_submit:null}),/record/);
  assert.throws(()=>record({...proven,attempt:{...proven.attempt,id:'a-6'},receipt:{...proven.receipt,control_id:'control-2'}}),/record/);
  record({...row,attempt:{...row.attempt,id:'a-7'},reason:'draft_unproven',pretruth_observation:{epoch:'e',revision:'1',observed_ms:75,draft_truth_ms:50,control_id:'control-1'}});
  record({...row,attempt:{...row.attempt,id:'a-8'},reason:'pretruth_request',early_receipt:{control_id:'control-2',protocol:'responses',truth_ms:90}});
  record({...row,attempt:{...row.attempt,id:'a-9'},reason:'cleanup_failed',early_receipt:{control_id:'control-2',protocol:'responses',truth_ms:90}});
  assert.throws(()=>record({...row,text:'private'}),/record/);
  assert.throws(()=>createG2Recorder({path:join(dir,'other'),groups:[group],contracts:[{path:contract,sha256:'0'.repeat(64)}]}),/contract/);
  assert.throws(()=>createG2Recorder({path,groups:[group],contracts:[{path:contract,sha256:digest}]}));
 } finally {rmSync(dir,{recursive:true,force:true});}
});
test('独立反例没有请求完成回执也可记录新鲜 idle 来源',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-negative-'));try{
  const contract=join(dir,'contract');writeFileSync(contract,'fixed');
  const record=createG2Recorder({path:join(dir,'rows'),groups:[group],contracts:[{path:contract,sha256:createHash('sha256').update('fixed').digest('hex')}]});
  record({...row,attempt:{...row.attempt,expected:'absent',observed:'absent',truth_ms:100,observed_ms:130},reason:'matched',proof:{activity:'idle_candidate',age_ms:2,request_ms:110,response_ms:120,epoch:'e',revision:'3'}});
 } finally {rmSync(dir,{recursive:true,force:true});}
});

test('完成回执必须和原请求的 held id 精确一致',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-completion-'));try {
  const contract=join(dir,'contract');writeFileSync(contract,'fixed');
  const record=createG2Recorder({path:join(dir,'rows'),groups:[group],contracts:[{path:contract,sha256:createHash('sha256').update('fixed').digest('hex')}]});
  assert.throws(()=>record({...row,attempt:{...row.attempt,expected:'present',truth_ms:100},reason:'cleanup_failed',pre_submit:draft,pre_submit_diagnostics:{},receipt:{control_id:'control-1',held_id:'held-1',protocol:'responses',truth_ms:100},completion:{id:'control-1',held_id:'held-2',protocol:'responses',outcome:'response_finished',truth_ms:120}}),/record/);
 } finally {rmSync(dir,{recursive:true,force:true});}
});
test('原始证据首行记录闭集选择，单品牌中断后仍可区分未执行组',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-selection-'));try {
  const contract=join(dir,'c');writeFileSync(contract,'x');const contracts=[{path:contract,sha256:createHash('sha256').update('x').digest('hex')}];
  for(const selectedAgent of [null,'codex']) {
   const path=join(dir,selectedAgent??'all');const record=createG2Recorder({path,groups:[group],contracts,selectedAgent});
   assert.equal(JSON.parse(readFileSync(path,'utf8').split('\n')[0]).selected_agent,selectedAgent);
   if(selectedAgent) assert.throws(()=>record({...row,attempt:{...row.attempt,group:{...group,agent:'kimi-code'}}}),/g2_selection_invalid/);
  }
  assert.throws(()=>createG2Recorder({path:join(dir,'bad'),groups:[group],contracts,selectedAgent:'private text'}),/invalid/);
 } finally {rmSync(dir,{recursive:true,force:true});}
});
test('采样拒因只记录有界闭集计数，反例不得包含草稿诊断',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-diag-'));try {
  const contract=join(dir,'c');writeFileSync(contract,'x');const contracts=[{path:contract,sha256:createHash('sha256').update('x').digest('hex')}];
  const record=createG2Recorder({path:join(dir,'rows'),groups:[group],contracts});
  assert.throws(()=>record({...row,pre_submit_diagnostics:{'private text':1}}),/invalid/);
  assert.throws(()=>record({...row,pre_submit_diagnostics:{ready:129}}),/invalid/);
  assert.throws(()=>record({...row,attempt:{...row.attempt,expected:'absent',truth_ms:100},pre_submit_diagnostics:{ready:1}}),/invalid/);
  record({...row,pre_submit_diagnostics:{ready:1,input_unknown:2}});
  assert.ok(!readFileSync(join(dir,'rows'),'utf8').includes('private text'));
 } finally {rmSync(dir,{recursive:true,force:true});}
});

test('两反控预注册且原样落账，未记录独立列出，错误 group/正例/重复拒绝',async()=>{
 const {createQuietNegativePlan,summarizeQuietNegativePlan}=await import('./g2-evidence.mjs');
 const dir=mkdtempSync(join(tmpdir(),'g2-plan-'));try{
  const contract=join(dir,'c');writeFileSync(contract,'x');const contracts=[{path:contract,sha256:createHash('sha256').update('x').digest('hex')}];
  const plan=createQuietNegativePlan({groups:[group],selectedAgent:'codex',runId:'0123456789ab'});
  const path=join(dir,'ledger'),record=createG2Recorder({path,groups:[group],contracts,selectedAgent:'codex',negativePlan:plan});
  let lines=readFileSync(path,'utf8').trimEnd().split('\n').map(JSON.parse);assert.deepEqual(lines[0].negative_plan,plan);
  assert.deepEqual(summarizeQuietNegativePlan({header:lines[0],rows:[]}).map(x=>x.state),['not_recorded','not_recorded']);
  const unknown={...row,attempt:{...row.attempt,id:plan.slots[0].id,expected:'unknown',observed:'unknown',truth_ms:null,observed_ms:null,safety:null},reason:'source_freshness_unproven',proof:null,receipt:null,completion:null,pre_submit:null,pretruth_observation:null,early_receipt:null,safety_candidate:null,pre_submit_diagnostics:{}};
  assert.throws(()=>record({...unknown,attempt:{...unknown.attempt,expected:'present',truth_ms:100}}),/invalid/);
  assert.throws(()=>record({...unknown,attempt:{...unknown.attempt,group:{...group,version:'wrong'}}}),/invalid|group/);
  record(unknown);assert.throws(()=>record(unknown),/invalid/);
  lines=readFileSync(path,'utf8').trimEnd().split('\n').map(JSON.parse);
  assert.deepEqual(summarizeQuietNegativePlan({header:lines[0],rows:lines.slice(1)}).map(x=>x.state),['recorded','not_recorded']);
  assert.equal(lines[1].attempt.observed,'unknown');assert.equal(lines[1].attempt.safety,null);
 }finally{rmSync(dir,{recursive:true,force:true});}
});

test('离线反控计划拒绝错位、换实例和伪造有效 proof，旧账无计划不补写',async()=>{
 const {createQuietNegativePlan,summarizeQuietNegativePlan}=await import('./g2-evidence.mjs');
 const plan=createQuietNegativePlan({groups:[group],selectedAgent:'codex',runId:'0123456789ab'}),header={negative_plan:plan,groups:[group],selected_agent:'codex'};
 const negative=(i,instance='i')=>({...row,attempt:{...row.attempt,id:plan.slots[i].id,instance,group,expected:'unknown',observed:'unknown',truth_ms:null,observed_ms:null,safety:null},reason:'source_freshness_unproven'});
 assert.equal(summarizeQuietNegativePlan({header:{groups:[group]},rows:[]}),null);
 assert.throws(()=>summarizeQuietNegativePlan({header,rows:[negative(1)]}),/invalid/);
 assert.throws(()=>summarizeQuietNegativePlan({header,rows:[negative(0),negative(1,'different')]}),/invalid/);
 const bogus={...negative(0),attempt:{...negative(0).attempt,expected:'absent',observed:'absent',truth_ms:100,observed_ms:110},proof:null};
 assert.throws(()=>summarizeQuietNegativePlan({header,rows:[bogus]}),/invalid/);
 const tampered={...header,negative_plan:{...plan,slots:[...plan.slots].reverse()}};
 assert.throws(()=>summarizeQuietNegativePlan({header:tampered,rows:[]}),/invalid/);
});

test('后置反控须位于同组同实例真实完成的受控提交之后，不能只凭计划伪造顺序',async()=>{
 const {createQuietNegativePlan,summarizeQuietNegativePlan}=await import('./g2-evidence.mjs');
 const plan=createQuietNegativePlan({groups:[group],selectedAgent:'codex',runId:'0123456789ab'}),header={negative_plan:plan,groups:[group],selected_agent:'codex'};
 const negative=(i)=>({...row,attempt:{...row.attempt,id:plan.slots[i].id,instance:'same',expected:'unknown',observed:'unknown',truth_ms:null,observed_ms:null,safety:null},reason:'source_freshness_unproven'});
 assert.throws(()=>summarizeQuietNegativePlan({header,rows:[negative(0),negative(1)]}),/invalid/);
 const submitted={...row,attempt:{...row.attempt,id:'positive',instance:'same',expected:'present',truth_ms:100},reason:'timeout',pre_submit:draft,receipt:{control_id:'control-1',held_id:'held-1',protocol:'responses',truth_ms:100},completion:{id:'control-1',held_id:'held-1',protocol:'responses',outcome:'response_finished',truth_ms:120}};
 assert.deepEqual(summarizeQuietNegativePlan({header,rows:[negative(0),submitted,negative(1)]}).map(x=>x.state),['recorded','recorded']);
 assert.throws(()=>summarizeQuietNegativePlan({header,rows:[negative(0),{...submitted,completion:{...submitted.completion,held_id:'held-2'}},negative(1)]}),/invalid/);
});

test('选中组仅预排两槽，录制端逐条强制先初反、同票完成、同实例后反',async()=>{
 const {createQuietNegativePlan,summarizeQuietNegativePlan}=await import('./g2-evidence.mjs');const agents=['kimi-code','codex','claude-code','opencode'];
 const versions={'kimi-code':'2.8.1',codex:'0.172.0','claude-code':'2.1.319',opencode:'1.19.5'};const groups=agents.map(agent=>({...group,agent,version:versions[agent]}));const plan=createQuietNegativePlan({groups,selectedAgent:'codex',runId:'0123456789ab'});
 assert.deepEqual(plan.slots.map(x=>[x.group_index,x.phase]),[[1,'initial'],[1,'post_first_recovered']]);assert.equal(Object.isFrozen(plan.slots[0]),true);
 const dir=mkdtempSync(join(tmpdir(),'g2-plan-'));try{
  const contract=join(dir,'c');writeFileSync(contract,'x');const contracts=[{path:contract,sha256:createHash('sha256').update('x').digest('hex')}];const path=join(dir,'ledger');const record=createG2Recorder({path,groups,contracts,selectedAgent:'codex',negativePlan:plan});
  const negative=(i,instance='same')=>({...row,attempt:{...row.attempt,id:plan.slots[i].id,instance,expected:'unknown',observed:'unknown',truth_ms:null,observed_ms:null,safety:null},reason:'source_freshness_unproven'});
  assert.throws(()=>record(negative(1)),/invalid/);record(negative(0));assert.throws(()=>record(negative(1)),/invalid/);
  const submission={...row,attempt:{...row.attempt,id:'positive',instance:'same',expected:'present',truth_ms:100},reason:'timeout',pre_submit:draft,receipt:{control_id:'control-1',held_id:'held-1',protocol:'responses',truth_ms:100},completion:{id:'control-1',held_id:'held-1',protocol:'responses',outcome:'response_finished',truth_ms:120}};
  record(submission);assert.throws(()=>record(negative(1,'changed')),/invalid/);record(negative(1));
  const lines=readFileSync(path,'utf8').trimEnd().split('\n').map(JSON.parse);assert.deepEqual(summarizeQuietNegativePlan({header:lines[0],rows:lines.slice(1)}).map(x=>x.state),['recorded','recorded']);
 }finally{rmSync(dir,{recursive:true,force:true});}
});

test('计划冻结精确 quiet 分组，离线完成票不得接收未知协议或不合法行',async()=>{
 const {createQuietNegativePlan,validQuietCompletedSubmission}=await import('./g2-evidence.mjs');
 for(const patch of [{version:'wrong'},{scenario:'other'},{capability:'discovery'},{platform:'other'},{bucket:'degraded'}])assert.throws(()=>createQuietNegativePlan({groups:[{...group,...patch}],selectedAgent:'codex',runId:'0123456789ab'}),/invalid/);
 const submitted={...row,attempt:{...row.attempt,id:'positive',instance:'same',expected:'present',truth_ms:100},reason:'timeout',pre_submit:draft,receipt:{control_id:'control-1',held_id:'held-1',protocol:'responses',truth_ms:100},completion:{id:'control-1',held_id:'held-1',protocol:'responses',outcome:'response_finished',truth_ms:120}};
 assert.equal(validQuietCompletedSubmission(submitted),true);
 assert.equal(validQuietCompletedSubmission({...submitted,reason:'private text'}),false);
 assert.equal(validQuietCompletedSubmission({...submitted,attempt:{...submitted.attempt,group:{...group,agent:'bad'}},receipt:{...submitted.receipt,protocol:undefined},completion:{...submitted.completion,protocol:undefined}}),false);
});

test('后置反控的真实 Active 反例作为假阳性计数，不因初反 Unknown 而删除',async()=>{
 const {createQuietNegativePlan,summarizeQuietNegativePlan}=await import('./g2-evidence.mjs');const {summarizeG2}=await import('./g2-metrics.mjs');
 const plan=createQuietNegativePlan({groups:[group],selectedAgent:'codex',runId:'0123456789ab'});const header={negative_plan:plan,groups:[group],selected_agent:'codex'};
 const initial={...row,attempt:{...row.attempt,id:plan.slots[0].id,instance:'same'},reason:'source_freshness_unproven'};
 const submitted={...row,attempt:{...row.attempt,id:'positive',instance:'same',expected:'present',truth_ms:100},reason:'timeout',pre_submit:draft,receipt:{control_id:'control-1',held_id:'held-1',protocol:'responses',truth_ms:100},completion:{id:'control-1',held_id:'held-1',protocol:'responses',outcome:'response_finished',truth_ms:120}};
 const post={...row,attempt:{...row.attempt,id:plan.slots[1].id,instance:'same',expected:'absent',observed:'present',truth_ms:1000,observed_ms:1020},reason:'no_controlled_request',proof:{activity:'active',age_ms:1,request_ms:1010,response_ms:1011,epoch:'e',revision:'3'}};
 const rows=[initial,submitted,post];assert.deepEqual(summarizeQuietNegativePlan({header,rows}).map(x=>x.state),['recorded','recorded']);
 const g=summarizeG2({groups:[group],attempts:rows.map(x=>x.attempt)}).groups[0];assert.equal(g.counts.false_positive,1);assert.equal(g.counts.total,3);assert.equal(g.verdict,'fail');
});

test('离线恢复不接受未计划的反控或其他组选入行，避免逃出两个槽',async()=>{
 const {createQuietNegativePlan,summarizeQuietNegativePlan}=await import('./g2-evidence.mjs');const plan=createQuietNegativePlan({groups:[group],selectedAgent:'codex',runId:'0123456789ab'}),header={negative_plan:plan,groups:[group],selected_agent:'codex'};
 const extra={...row,attempt:{...row.attempt,id:'unplanned',expected:'absent',truth_ms:100},reason:'source_freshness_unproven'};
 assert.throws(()=>summarizeQuietNegativePlan({header,rows:[extra]}),/invalid/);
});

test('后置已知反控真值不得早于原票完成，同毫秒允许但顺序仍须先完成',async()=>{
 const {createQuietNegativePlan,summarizeQuietNegativePlan}=await import('./g2-evidence.mjs');const plan=createQuietNegativePlan({groups:[group],selectedAgent:'codex',runId:'0123456789ab'}),header={negative_plan:plan,groups:[group],selected_agent:'codex'};
 const initial={...row,attempt:{...row.attempt,id:plan.slots[0].id,instance:'same'}};
 const submission={...row,attempt:{...row.attempt,id:'positive',instance:'same',expected:'present',truth_ms:100},reason:'timeout',pre_submit:draft,receipt:{control_id:'control-1',held_id:'held-1',protocol:'responses',truth_ms:100},completion:{id:'control-1',held_id:'held-1',protocol:'responses',outcome:'response_finished',truth_ms:120}};
 const post=(truth)=>({...row,attempt:{...row.attempt,id:plan.slots[1].id,instance:'same',expected:'absent',truth_ms:truth},reason:'source_freshness_unproven'});
 assert.throws(()=>summarizeQuietNegativePlan({header,rows:[initial,submission,post(119)]}),/invalid/);
 assert.equal(summarizeQuietNegativePlan({header,rows:[initial,submission,post(120)]})[1].state,'recorded');
});

test('校准运行即使没有侧车也在原始账本表明不属于冻结 G2',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-cal-'));try{const contract=join(dir,'c'),path=join(dir,'record');writeFileSync(contract,'frozen');const digest=createHash('sha256').update('frozen').digest('hex');const record=createG2Recorder({path,groups:[group],contracts:[{path:contract,sha256:digest}],scope:'quiet_publication_calibration'});record(row);const [header]=readFileSync(path,'utf8').trim().split('\n').map(JSON.parse);assert.equal(header.type,'g2_quiet_calibration_attempts');assert.equal(header.scope,'quiet_publication_calibration');assert.equal(header.eligibility,'excluded_from_frozen_g2');}finally{rmSync(dir,{recursive:true,force:true});}
});
