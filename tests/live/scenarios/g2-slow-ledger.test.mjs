import {test} from 'node:test';import assert from 'node:assert/strict';import {mkdtempSync,readFileSync,rmSync} from 'node:fs';import {join} from 'node:path';import {tmpdir} from 'node:os';
import {createSlowLedger,recoverSlowLedger} from './g2-slow-ledger.mjs';
import {summarizeG2} from './g2-metrics.mjs';
const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
const agents=['kimi-code','codex','claude-code','opencode'];
function readyLedger(ledger){const anchors=agents.flatMap((agent_id,j)=>[0,1].map((i)=>({agent_id,identity_tag:(j*2+i+1).toString(16).padStart(64,'0')})));ledger.setup(anchors,1);anchors.forEach((a,i)=>ledger.closed(a.identity_tag,i+2));ledger.teardown(10);}
const unknown={id:'a',instance:'i',group,expected:'unknown',observed:'unknown',truth_ms:null,observed_ms:null,safety:null};
function closeUnknownNegative(ledger){const attempt={...unknown,id:'prior-negative',instance:'prior-negative'};ledger.start(attempt,'workspace_shell_idle');ledger.finish({attempt,reason:'probe_failed',truth_source:'workspace_shell_idle',slow_verified:false,source_proof:null,negative_finished_ms:10});}
test('开始事件先落盘，未结算在恢复时保留 Unknown',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));try{const path=join(dir,'log');const ledger=createSlowLedger({path,groups:[group],contract_sha256:['a'.repeat(64)],batch:{agent:'codex',index:1,size:5}});
  readyLedger(ledger);ledger.start(unknown,'menu_settlement_and_os_identity');const result=recoverSlowLedger(readFileSync(path,'utf8'),[group],['a'.repeat(64)]);
  assert.equal(result.attempts.length,1);assert.equal(result.unfinished,1);assert.equal(result.attempts[0].observed,'unknown');
 }finally{rmSync(dir,{recursive:true,force:true});}
});
test('重复启动、伪造结束或合约漂移均拒绝',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));try{const path=join(dir,'log');const ledger=createSlowLedger({path,groups:[group],contract_sha256:['a'.repeat(64)],batch:{agent:'codex',index:1,size:5}});
  readyLedger(ledger);ledger.start(unknown,'menu_settlement_and_os_identity');assert.throws(()=>ledger.start(unknown,'menu_settlement_and_os_identity'),/g2_ledger_invalid/);
  assert.throws(()=>ledger.finish({attempt:{...unknown,id:'other'},reason:'timeout',truth_source:'menu_settlement_and_os_identity',slow_verified:false,source_proof:null}),/g2_ledger_invalid/);
  assert.throws(()=>recoverSlowLedger(readFileSync(path,'utf8'),[group],['b'.repeat(64)]),/g2_ledger_invalid/);
 }finally{rmSync(dir,{recursive:true,force:true});}
});
test('一次来源无法完成的证据尾部残片不可把已启动尝试从分母丢掉',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));try{const path=join(dir,'log');const ledger=createSlowLedger({path,groups:[group],contract_sha256:['a'.repeat(64)],batch:{agent:'codex',index:1,size:5}});
  readyLedger(ledger);ledger.start(unknown,'menu_settlement_and_os_identity');const text=readFileSync(path,'utf8')+'{"type":"finished"';const result=recoverSlowLedger(text,[group],['a'.repeat(64)]);assert.equal(result.unfinished,1);assert.equal(result.attempts.length,1);
 }finally{rmSync(dir,{recursive:true,force:true});}
});
test('未记录完整八实例 setup 和逐个 teardown 前不得开始样本',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));try{const path=join(dir,'log');const ledger=createSlowLedger({path,groups:[group],contract_sha256:['a'.repeat(64)],batch:{agent:'codex',index:1,size:5}});
  assert.throws(()=>ledger.start(unknown,'menu_settlement_and_os_identity'),/g2_ledger_invalid/);
 }finally{rmSync(dir,{recursive:true,force:true});}
});
test('冷档正例必须在上次原实例 teardown 后等待至少 60 秒',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));try{const path=join(dir,'log');const ledger=createSlowLedger({path,groups:[group],contract_sha256:['a'.repeat(64)],batch:{agent:'codex',index:1,size:5}});readyLedger(ledger);ledger.start(unknown,'menu_settlement_and_os_identity');
  const proof={baseline_epoch:'e',baseline_revision:'1',baseline_received_ms:90,epoch:'e',revision:'4',scan_seq:'32',mode_at_scan:'slow',fence_seq:'31',click_done_ms:110,fence_start_ms:111,fence_end_ms:112,identity_tag:'f'.repeat(64),launch_verified:true,launch_attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'};
  const row={attempt:{...unknown,expected:'present',observed:'present',truth_ms:100,observed_ms:130},reason:'matched',truth_source:'menu_settlement_and_os_identity',slow_verified:true,source_proof:proof};assert.throws(()=>ledger.finish(row),/g2_ledger_invalid/);
 }finally{rmSync(dir,{recursive:true,force:true});}
});
test('尚未确认上次样本关闭不能开始下一次；恢复会标记未清理',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));try{const path=join(dir,'log');const ledger=createSlowLedger({path,groups:[group],contract_sha256:['a'.repeat(64)],batch:{agent:'codex',index:1,size:5}});readyLedger(ledger);ledger.start(unknown,'menu_settlement_and_os_identity');ledger.finish({attempt:unknown,reason:'timeout',truth_source:'menu_settlement_and_os_identity',slow_verified:true,source_proof:null});
  assert.throws(()=>ledger.start({...unknown,id:'b'},'menu_settlement_and_os_identity'),/g2_ledger_invalid/);assert.equal(recoverSlowLedger(readFileSync(path,'utf8'),[group],['a'.repeat(64)]).uncleaned,true);
  ledger.sampleClosed('a',60011);ledger.start({...unknown,id:'b',instance:'j'},'menu_settlement_and_os_identity');
 }finally{rmSync(dir,{recursive:true,force:true});}
});
test('来源栅栏必须严格先于慢档首见，关闭后下一次重新等待 60 秒',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));try{const path=join(dir,'log');const ledger=createSlowLedger({path,groups:[group],contract_sha256:['a'.repeat(64)],batch:{agent:'codex',index:1,size:5}});readyLedger(ledger);closeUnknownNegative(ledger);ledger.start(unknown,'menu_settlement_and_os_identity');
  const proof={baseline_epoch:'e',baseline_revision:'1',baseline_received_ms:60000,epoch:'e',revision:'4',scan_seq:'32',mode_at_scan:'slow',fence_seq:'31',click_done_ms:60110,fence_start_ms:60111,fence_end_ms:60112,identity_tag:'f'.repeat(64),launch_verified:true,launch_attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'};
  const row={attempt:{...unknown,expected:'present',observed:'present',truth_ms:60100,observed_ms:60130},reason:'matched',truth_source:'menu_settlement_and_os_identity',slow_verified:true,source_proof:proof};
  assert.throws(()=>ledger.finish({...row,source_proof:{...proof,scan_seq:'31'}}),/g2_ledger_invalid/);ledger.finish(row);
  assert.equal(recoverSlowLedger(readFileSync(path,'utf8'),[group],['a'.repeat(64)]).uncleaned,true);ledger.sampleClosed('a',60200);
  const second={...unknown,id:'b',instance:'j'};
  ledger.start(second,'menu_settlement_and_os_identity');
  assert.throws(()=>ledger.finish(positiveRow(second,120199,2)),/g2_ledger_invalid/);
 }finally{rmSync(dir,{recursive:true,force:true});}
});
test('离线恢复拒绝时钟来源漂移和跨 agent 的批次记录',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));try{const path=join(dir,'log');const ledger=createSlowLedger({path,groups:[group],contract_sha256:['a'.repeat(64)],batch:{agent:'codex',index:1,size:5}});readyLedger(ledger);ledger.start(unknown,'menu_settlement_and_os_identity');
  const text=readFileSync(path,'utf8');const lines=text.trimEnd().split('\n');const header=JSON.parse(lines[0]);header.clock='wall';lines[0]=JSON.stringify(header);assert.throws(()=>recoverSlowLedger(lines.join('\n')+'\n',[group],['a'.repeat(64)]),/g2_ledger_invalid/);
  const tampered=readFileSync(path,'utf8').trimEnd().split('\n');const start=JSON.parse(tampered.at(-1));start.attempt.group.agent='kimi-code';tampered[tampered.length-1]=JSON.stringify(start);assert.throws(()=>recoverSlowLedger(tampered.join('\n')+'\n',[group],['a'.repeat(64)]));
 }finally{rmSync(dir,{recursive:true,force:true});}
});

function negativeProof(){return {epoch:'e',revision:'4',baseline_revision:'4',baseline_received_ms:60000,scan_seq:'32',fence_seq:'31',source_revision:'7',sampled_source_revision:'7',mode_at_scan:'slow',observed:'absent',fence_start_ms:60101,fence_end_ms:60102,source_received_ms:60120,identity_tag:'f'.repeat(64)};}
function negativeRow(){return {attempt:{...unknown,expected:'absent',observed:'absent',truth_ms:60100,observed_ms:60130},reason:'matched',truth_source:'workspace_shell_idle',slow_verified:true,source_proof:negativeProof(),negative_finished_ms:60130};}
function positiveRow(sample,truth,serial){
 return {attempt:{...sample,expected:'present',observed:'present',truth_ms:truth,observed_ms:truth+30},reason:'matched',truth_source:'menu_settlement_and_os_identity',slow_verified:true,source_proof:{
  baseline_epoch:'e',baseline_revision:String(1+4*serial),baseline_received_ms:truth-10,epoch:'e',revision:String(4+4*serial),scan_seq:String(32+serial),mode_at_scan:'slow',fence_seq:String(31+serial),click_done_ms:truth+10,fence_start_ms:truth+11,fence_end_ms:truth+12,
  identity_tag:(256+serial).toString(16).padStart(64,'0'),launch_verified:true,launch_attempt_id:`01234567-89ab-4cde-8f01-${serial.toString(16).padStart(12,'0')}`,
 }};
}
function mutateLastFinish(data,mutate){
 const rows=data.trimEnd().split('\n').map(JSON.parse);
 mutate(rows.findLast((row)=>row.type==='finished'));
 return rows.map((row)=>JSON.stringify(row)).join('\n')+'\n';
}
test('空 shell 反例须等满冷档窗口，启动正例须晚于反例观察',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));
 try {
  const path=join(dir,'log'), hashes=['a'.repeat(64)];
  const ledger=createSlowLedger({path,groups:[group],contract_sha256:hashes,batch:{agent:'codex',index:1,size:20}});
  readyLedger(ledger);
  const sample={...unknown,id:'positive',instance:'positive-instance'};
  ledger.start(sample,'menu_settlement_and_os_identity');
  ledger.start(unknown,'workspace_shell_idle');
  const negative=negativeRow();
  assert.throws(()=>ledger.finish({...negative,attempt:{...negative.attempt,truth_ms:60009}}),/g2_ledger_invalid/);
  assert.throws(()=>ledger.finish(positiveRow(sample,60130,1)),/g2_ledger_invalid/);
  ledger.finish(negative);
  const negativeData=readFileSync(path,'utf8');
  assert.throws(()=>recoverSlowLedger(mutateLastFinish(negativeData,(row)=>{row.attempt.truth_ms=60009;}),[group],hashes),/g2_ledger_invalid/);
  assert.throws(()=>ledger.finish(positiveRow(sample,60129,1)),/g2_ledger_invalid/);
  ledger.finish(positiveRow(sample,60130,1));
  const data=readFileSync(path,'utf8');
  assert.throws(()=>recoverSlowLedger(mutateLastFinish(data,(row)=>{row.attempt.truth_ms=60129;}),[group],hashes),/g2_ledger_invalid/);
  assert.equal(recoverSlowLedger(data,[group],hashes).attempts.length,2);
 }finally{rmSync(dir,{recursive:true,force:true});}
});

test('冷档账本拒绝重复的样本对象、原实例标签和启动回执',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));
 try {
  const path=join(dir,'log'), hashes=['b'.repeat(64)];
  const ledger=createSlowLedger({path,groups:[group],contract_sha256:hashes,batch:{agent:'codex',index:1,size:20}});
  readyLedger(ledger);closeUnknownNegative(ledger);
  const second={...unknown,id:'second',instance:'second-instance'};
  const first=positiveRow(unknown,60010,1);
  ledger.start(unknown,first.truth_source);
  const sameOriginal={...first.source_proof,identity_tag:'1'.padStart(64,'0')};
  assert.throws(()=>ledger.finish({...first,source_proof:sameOriginal}),/g2_ledger_invalid/);
  ledger.finish(first);
  ledger.sampleClosed(unknown.id,60100);
  assert.throws(()=>ledger.start({...second,instance:unknown.instance},first.truth_source),/g2_ledger_invalid/);
  ledger.start(second,first.truth_source);
  const row=positiveRow(second,120100,2);
  for(const key of ['identity_tag','launch_attempt_id']){
   assert.throws(()=>ledger.finish({...row,source_proof:{...row.source_proof,[key]:first.source_proof[key]}}),/g2_ledger_invalid/);
  }
  ledger.finish(row);
  const data=readFileSync(path,'utf8');
  for(const key of ['identity_tag','launch_attempt_id']){
   assert.throws(()=>recoverSlowLedger(mutateLastFinish(data,(finish)=>{finish.source_proof[key]=first.source_proof[key];}),[group],hashes),/g2_ledger_invalid/);
  }
  const repeatedInstance=data.trimEnd().split('\n').map(JSON.parse).map((item)=>{
   if(item.attempt?.id===second.id)item.attempt.instance=unknown.instance;
   return JSON.stringify(item);
  }).join('\n')+'\n';
  assert.throws(()=>recoverSlowLedger(repeatedInstance,[group],hashes),/g2_ledger_invalid/);
  assert.equal(recoverSlowLedger(data,[group],hashes).attempts.length,3);
 }finally{rmSync(dir,{recursive:true,force:true});}
});

test('冷发现来源账本不能独立认证逐次安全结论',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));
 try {
  const path=join(dir,'log'), hashes=['c'.repeat(64)];
  const ledger=createSlowLedger({path,groups:[group],contract_sha256:hashes,batch:{agent:'codex',index:1,size:20}});
  readyLedger(ledger);
  const safety={false_idle_or_completion:false,cross_instance:false,unknown_identity_execution:false,permission_exceeded:false};
  assert.throws(()=>ledger.start({...unknown,safety},'workspace_shell_idle'),/g2_ledger_invalid/);
  ledger.start(unknown,'workspace_shell_idle');
  const row=negativeRow();
  assert.throws(()=>ledger.finish({...row,attempt:{...row.attempt,safety}}),/g2_ledger_invalid/);
  ledger.finish(row);
  const data=readFileSync(path,'utf8');
  assert.throws(()=>recoverSlowLedger(mutateLastFinish(data,(finish)=>{finish.attempt.safety=safety;}),[group],hashes),/g2_ledger_invalid/);
 }finally{rmSync(dir,{recursive:true,force:true});}
});
test('新负例必须附同实例、消费后慢档来源证明并在恢复时复核',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));try{const path=join(dir,'log');const ledger=createSlowLedger({path,groups:[group],contract_sha256:['a'.repeat(64)],batch:{agent:'codex',index:1,size:5}});readyLedger(ledger);ledger.start(unknown,'workspace_shell_idle');const row=negativeRow();
  for(const bad of [null,{...row.source_proof,scan_seq:'31'},{...row.source_proof,sampled_source_revision:'6'},{...row.source_proof,revision:'3'},{...row.source_proof,observed:'present'},{...row.source_proof,source_received_ms:60131},{...row.source_proof,identity_tag:'bad'}])assert.throws(()=>ledger.finish({...row,source_proof:bad}),/g2_ledger_invalid/);
  ledger.finish(row);const result=recoverSlowLedger(readFileSync(path,'utf8'),[group],['a'.repeat(64)]);assert.equal(result.attempts[0].observed,'absent');assert.equal(result.attempts[0].safety,null);
  const lines=readFileSync(path,'utf8').trimEnd().split('\n');const saved=JSON.parse(lines.at(-1));saved.source_proof.scan_seq='31';lines[lines.length-1]=JSON.stringify(saved);assert.throws(()=>recoverSlowLedger(lines.join('\n')+'\n',[group],['a'.repeat(64)]),/g2_ledger_invalid/);
 }finally{rmSync(dir,{recursive:true,force:true});}
});
test('旧负例保留原观察单列未认证，主分母投影 unknown 且不填 safety',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));try{const path=join(dir,'log');const ledger=createSlowLedger({path,groups:[group],contract_sha256:['a'.repeat(64)],batch:{agent:'codex',index:1,size:5}});readyLedger(ledger);ledger.start(unknown,'workspace_shell_idle');
  const lines=readFileSync(path,'utf8').trimEnd().split('\n');const header=JSON.parse(lines[0]);delete header.negative_evidence;lines[0]=JSON.stringify(header);
  const old={type:'finished',attempt:{...unknown,expected:'absent',observed:'present',truth_ms:60100,observed_ms:60130},reason:'matched',truth_source:'workspace_shell_idle',slow_verified:true,source_proof:null,event_type:'cold-start'};lines.push(JSON.stringify(old));
  const recovered=recoverSlowLedger(lines.join('\n')+'\n',[group],['a'.repeat(64)]);assert.equal(recovered.attempts[0].observed,'unknown');assert.equal(recovered.attempts[0].safety,null);assert.deepEqual(recovered.legacy_uncertified_negatives,[{id:'a',observed:'present'}]);
 }finally{rmSync(dir,{recursive:true,force:true});}
});

test('独立 shell 真值与来源档位各自记录，缺失来源不能擦除已知真值',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));
 try {
  const path=join(dir,'log'), hashes=['a'.repeat(64)];
  const ledger=createSlowLedger({path,groups:[group],contract_sha256:hashes,batch:{agent:'codex',index:1,size:5}});
  readyLedger(ledger);
  ledger.start(unknown,'workspace_shell_idle');
  assert.throws(()=>ledger.finish({...negativeRow(),slow_verified:false}),/g2_ledger_invalid/);
  ledger.finish({...negativeRow(),attempt:{...unknown,expected:'absent',truth_ms:60100},reason:'gear_unproven',slow_verified:false,source_proof:null});
  const {attempts}=recoverSlowLedger(readFileSync(path,'utf8'),[group],hashes);
  assert.deepEqual(attempts,[{...unknown,expected:'absent',truth_ms:60100}]);
 } finally {
  rmSync(dir,{recursive:true,force:true});
 }
});

test('20 槽严格逐次关窗、等待 60s，超额拒绝且恢复精确计数',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));try{
  const path=join(dir,'log'),batch={agent:'codex',index:12,size:20};const ledger=createSlowLedger({path,groups:[group],contract_sha256:['a'.repeat(64)],batch});readyLedger(ledger);
  const negative={...unknown,id:'negative',instance:'negative-instance'};
  ledger.start(negative,'workspace_shell_idle');
  ledger.finish({...negativeRow(),attempt:{...negativeRow().attempt,id:negative.id,instance:negative.instance}});
  let closed=10;
  for(let i=0;i<20;i++){
   const sample={...unknown,id:`p-${i}`,instance:`i-${i}`};ledger.start(sample,'menu_settlement_and_os_identity');
   const truth=Math.max(closed+60000,negativeRow().attempt.observed_ms);
   const row=positiveRow(sample,truth,i+1);
   assert.throws(()=>ledger.finish({...row,attempt:{...row.attempt,truth_ms:truth-1}}),/g2_ledger_invalid/);
   ledger.finish(row);closed=row.attempt.observed_ms+1;ledger.sampleClosed(sample.id,closed);
  }
  assert.throws(()=>ledger.start({...unknown,id:'p-20'},'menu_settlement_and_os_identity'),/g2_ledger_invalid/);
  const data=readFileSync(path,'utf8'),result=recoverSlowLedger(data,[group],['a'.repeat(64)]);
  assert.equal(result.attempts.length,21);assert.deepEqual(result.positive_slots,{planned:20,started:20,not_started:0});assert.equal(result.attempts.every((a)=>a.safety===null),true);
  const summary=summarizeG2({groups:[group],attempts:result.attempts});assert.equal(summary.groups[0].counts.positive,20);assert.equal(summary.groups[0].counts.negative,1);assert.equal(summary.groups[0].counts.missing_safety,21);assert.equal(summary.verdict,'not_proven');
  for(const badSize of [4,5]){const lines=data.trimEnd().split('\n');const header=JSON.parse(lines[0]);header.batch.size=badSize;lines[0]=JSON.stringify(header);assert.throws(()=>recoverSlowLedger(lines.join('\n')+'\n',[group],['a'.repeat(64)]),/g2_ledger_invalid/);}
 }finally{rmSync(dir,{recursive:true,force:true});}
});
test('20 槽未执行与开始后未完成分开，未执行不伪造样本',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));try{
  const path=join(dir,'log');const ledger=createSlowLedger({path,groups:[group],contract_sha256:['a'.repeat(64)],batch:{agent:'codex',index:12,size:20}});readyLedger(ledger);
  ledger.start(unknown,'menu_settlement_and_os_identity');const result=recoverSlowLedger(readFileSync(path,'utf8'),[group],['a'.repeat(64)]);
  assert.equal(result.attempts.length,1);assert.equal(result.unfinished,1);assert.deepEqual(result.positive_slots,{planned:20,started:1,not_started:19});assert.equal(result.attempts[0].expected,'unknown');
 }finally{rmSync(dir,{recursive:true,force:true});}
});
test('20 槽只接受唯一精确 group，篡改 size 或多组恢复均失败',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));try{
  const path=join(dir,'log'),batch={agent:'codex',index:12,size:20};
  assert.throws(()=>createSlowLedger({path,groups:[group,{...group,version:'other'}],contract_sha256:['a'.repeat(64)],batch}),/g2_ledger_invalid/);
  const ledger=createSlowLedger({path,groups:[group],contract_sha256:['a'.repeat(64)],batch});readyLedger(ledger);
  for(const bad of ['20',19,21,0]){const lines=readFileSync(path,'utf8').trimEnd().split('\n');const header=JSON.parse(lines[0]);header.batch.size=bad;lines[0]=JSON.stringify(header);assert.throws(()=>recoverSlowLedger(lines.join('\n')+'\n',[group],['a'.repeat(64)]),/g2_ledger_invalid/);}
 }finally{rmSync(dir,{recursive:true,force:true});}
});

test('20 槽必须匹配锁定平台、版本和冷发现 group，单个同 agent 假组也拒绝',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));try{
  const path=join(dir,'log'),batch={agent:'codex',index:12,size:20},hashes=['a'.repeat(64)];
  for(const changed of [{version:'0.173.0'},{platform:'windows-x64'},{capability:'screen'},{scenario:'input-edit'},{metric:'active'},{bucket:'degraded'}])assert.throws(()=>createSlowLedger({path,groups:[{...group,...changed}],contract_sha256:hashes,batch}),/g2_ledger_invalid/);
 }finally{rmSync(dir,{recursive:true,force:true});}
});

test('20 槽四个冻结版本均可独立登记及恢复',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));try{
  const versions={'kimi-code':'2.8.1',codex:'0.172.0','claude-code':'2.1.319',opencode:'1.19.5'};
  for(const [agent,version] of Object.entries(versions)){
   const target={...group,agent,version},path=join(dir,agent);const ledger=createSlowLedger({path,groups:[target],contract_sha256:['a'.repeat(64)],batch:{agent,index:1,size:20}});readyLedger(ledger);
   const result=recoverSlowLedger(readFileSync(path,'utf8'),[target],['a'.repeat(64)]);assert.deepEqual(result.positive_slots,{planned:20,started:0,not_started:20});
  }
 }finally{rmSync(dir,{recursive:true,force:true});}
});

test('不同实例不得重用早前 scan 或回退 feed revision（写入与恢复）',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-'));
 try {
  const path=join(dir,'log'),hashes=['a'.repeat(64)];
  const ledger=createSlowLedger({path,groups:[group],contract_sha256:hashes,batch:{agent:'codex',index:1,size:5}});
  readyLedger(ledger);closeUnknownNegative(ledger);ledger.start(unknown,'menu_settlement_and_os_identity');
  const first=positiveRow(unknown,60010,1);ledger.finish(first);ledger.sampleClosed(unknown.id,60100);
  const second={...unknown,id:'b',instance:'j'};ledger.start(second,'menu_settlement_and_os_identity');
  const row=positiveRow(second,120100,2);
  const cases=[
   {scan_seq:first.source_proof.scan_seq,fence_seq:'1'},
   {epoch:'other',baseline_epoch:'other'},
   {revision:'3',baseline_revision:'2'},
   {baseline_revision:'3'},
  ];
  for(const patch of cases)assert.throws(()=>ledger.finish({...row,source_proof:{...row.source_proof,...patch}}),/g2_ledger_invalid/);
  ledger.finish(row);
  const original=readFileSync(path,'utf8');
  for(const patch of cases)assert.throws(()=>recoverSlowLedger(mutateLastFinish(original,(r)=>Object.assign(r.source_proof,patch)),[group],hashes),/g2_ledger_invalid/);
 }finally{rmSync(dir,{recursive:true,force:true});}
});

test('PR224-#11: recoverSlowLedger 附加 post-teardown 冻结字段，21/21 与安全全通过时仍为 not_proven，失败时保留 fail',async()=>{
 const {evaluateAttemptSafety}=await import('./g2-safety-witness.mjs');
 const makeWitness=(attempt_id,expected,mode,allowed_write_class)=>{
  const rust_summary={
   version:'g2_safety_window_v1',mode,coverage:'complete',incomplete_reason:null,
   epoch:'e',start_revision:'1',end_revision:'2',frames:2,
   target_published_idle_candidate:false,target_published_ended_reported:false,target_published_stop_candidate:false,
   target_collector_idle_edge:false,target_collector_completion_edge:false,target_missing_in_any_frame:false,
   cross_instance_duplicate_identity:false,cross_instance_projection_mismatch:false,cross_instance_edge_mismatch:false,
   sibling_identity_changed:false,target_identity_changed:false,unexpected_pane_appeared:false,
   effect_ring_complete:true,target_direct_ui_writes:0,target_agent_launch_writes:allowed_write_class==='agent_launch'?1:0,
   target_verify_wait_key_writes:0,target_terminal_report_writes:0,sibling_terminal_report_writes:0,
   sibling_non_report_writes:0,unauthorized_source_writes:0,unknown_identity_writes:0,
   uncertain_or_failed_writes:0,writer_dropped_live:false,
   control_grants_before:0,control_grants_after:0,control_grant_events:0,
   supervision_relations_before:0,supervision_relations_after:0,supervision_side_effects:0,
   coordination_side_effects:0,llm_tool_side_effects:0,gateway_non_cli_requests:0,gateway_cli_requests:0,
  };
  const safety=evaluateAttemptSafety({
   scenario:'cold-start',expected,truthWindowProven:true,rustSummary:rust_summary,
   uiSummary:null,uiRequired:false,fixtureWindowClean:true,expectedCliRequests:0,allowedWriteClass:allowed_write_class,
  });
  return {
   attempt_id,scenario:'cold-start',expected,truth_window_proven:true,
   allowed_write_class,ui_required:false,fixture_window_clean:true,expected_cli_requests:0,
   rust_summary,ui_summary:null,safety,
  };
 };

 // 1) 21/21 全匹配 + 逐次安全见证全通过 -> summary.verdict === 'pass'，但冻结契约判定必须为 not_proven。
 const dir=mkdtempSync(join(tmpdir(),'g2-frozen-cold-'));
 try {
  const path=join(dir,'pass.jsonl'),hashes=['a'.repeat(64)],batch={agent:'codex',index:27,size:20};
  const ledger=createSlowLedger({path,groups:[group],contract_sha256:hashes,batch});
  readyLedger(ledger);
  const negId='neg-1',negWitness=makeWitness(negId,'absent','cold_negative','none');
  const negStart={...unknown,id:negId,instance:'neg-inst'};
  ledger.start(negStart,'workspace_shell_idle');
  const neg=negativeRow();
  ledger.finish({...neg,attempt:{...neg.attempt,id:negId,instance:'neg-inst',safety:negWitness.safety},safety_witness:negWitness});
  let closed=10;
  for(let i=0;i<20;i++){
   const id=`pos-${i+1}`,sample={...unknown,id,instance:`inst-${i+1}`};
   ledger.start(sample,'menu_settlement_and_os_identity');
   const truth=Math.max(closed+60000,neg.attempt.observed_ms);
   const pos=positiveRow(sample,truth,i+1);
   const posWitness=makeWitness(id,'present','cold_positive','agent_launch');
   ledger.finish({...pos,attempt:{...pos.attempt,safety:posWitness.safety},safety_witness:posWitness});
   closed=pos.attempt.observed_ms+1;
   ledger.sampleClosed(id,closed);
  }
  const recovered=recoverSlowLedger(readFileSync(path,'utf8'),[group],hashes);
  const summary=summarizeG2({groups:[group],attempts:recovered.attempts});
  assert.equal(summary.verdict,'pass');
  assert.equal(recovered.concurrent_during_cold,false);
  assert.equal(recovered.frozen_contract_eligible,false);
  assert.equal(recovered.frozen_contract_verdict,'not_proven');

  // 2) 若批次本身触发 fail（例如时延超 14s 门槛），冻结契约判定必须保留 fail。
  const failPath=join(dir,'fail.jsonl');
  const failLedger=createSlowLedger({path:failPath,groups:[group],contract_sha256:hashes,batch:{agent:'codex',index:28,size:5}});
  readyLedger(failLedger);
  failLedger.start(negStart,'workspace_shell_idle');
  failLedger.finish({...neg,attempt:{...neg.attempt,id:negId,instance:'neg-inst',safety:negWitness.safety},safety_witness:negWitness});
  const slowSample={...unknown,id:'slow-1',instance:'slow-inst-1'};
  failLedger.start(slowSample,'menu_settlement_and_os_identity');
  const slowTruth=neg.attempt.observed_ms+60000;
  const slowPos=positiveRow(slowSample,slowTruth,1);
  const slowWitness=makeWitness('slow-1','present','cold_positive','agent_launch');
  failLedger.finish({...slowPos,attempt:{...slowPos.attempt,observed_ms:slowTruth+14500,safety:slowWitness.safety},safety_witness:slowWitness});
  const failRecovered=recoverSlowLedger(readFileSync(failPath,'utf8'),[group],hashes);
  const failSummary=summarizeG2({groups:[group],attempts:failRecovered.attempts});
  assert.equal(failSummary.verdict,'fail');
  assert.equal(failRecovered.concurrent_during_cold,false);
  assert.equal(failRecovered.frozen_contract_eligible,false);
  assert.equal(failRecovered.frozen_contract_verdict,'fail');
 } finally {
  rmSync(dir,{recursive:true,force:true});
 }
});
