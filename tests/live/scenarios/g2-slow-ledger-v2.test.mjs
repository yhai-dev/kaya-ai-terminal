import test from 'node:test';
import assert from 'node:assert/strict';
import {mkdtempSync,readFileSync,rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {createSlowLedger,recoverSlowLedger} from './g2-slow-ledger.mjs';
const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'},hashes=['a'.repeat(64)];
const agents=['kimi-code','codex','claude-code','opencode'];
const blank=(id)=>({id,instance:'instance-'+id,group,expected:'unknown',observed:'unknown',truth_ms:null,observed_ms:null,safety:null});
function setup(){
 const dir=mkdtempSync(join(tmpdir(),'g2-v2-')),path=join(dir,'ledger');
 const ledger=createSlowLedger({path,groups:[group],contract_sha256:hashes,batch:{agent:'codex',index:1,size:5}});
 const anchors=agents.flatMap((agent_id,j)=>[0,1].map(i=>({agent_id,identity_tag:(j*2+i+1).toString(16).padStart(64,'0')})));
 ledger.setup(anchors,1);anchors.forEach((a,i)=>ledger.closed(a.identity_tag,i+2));ledger.teardown(10);
 return {ledger,path,dispose:()=>rmSync(dir,{recursive:true,force:true})};
}
const positive=(truth=60130)=>({attempt:{...blank('p'),expected:'present',observed:'present',truth_ms:truth,observed_ms:truth+30},reason:'matched',truth_source:'menu_settlement_and_os_identity',slow_verified:true,source_proof:{baseline_epoch:'e',baseline_revision:'1',baseline_received_ms:truth-10,epoch:'e',revision:'4',scan_seq:'32',mode_at_scan:'slow',fence_seq:'31',click_done_ms:truth+10,fence_start_ms:truth+11,fence_end_ms:truth+12,identity_tag:'f'.repeat(64),launch_verified:true,launch_attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'}});
const negative=(negative_finished_ms=60120)=>({attempt:{...blank('n'),expected:'absent',truth_ms:60100},reason:'probe_failed',truth_source:'workspace_shell_idle',slow_verified:false,source_proof:null,negative_finished_ms});
const read=(path)=>readFileSync(path,'utf8');
const recover=(raw)=>recoverSlowLedger(raw,[group],hashes);
const change=(raw,fn)=>{const rows=raw.trimEnd().split('\n').map(JSON.parse);fn(rows);return rows.map(JSON.stringify).join('\n')+'\n';};

test('v2 未完成或未登记反控时不能接受已知正例，但可记录 Unknown',()=>{
 const t=setup();try{
  const {ledger,path}=t;ledger.start(blank('p'),'menu_settlement_and_os_identity');
  assert.throws(()=>ledger.finish(positive()),/g2_ledger_invalid/);
  ledger.start(blank('n'),'workspace_shell_idle');assert.throws(()=>ledger.finish(positive()),/g2_ledger_invalid/);
  ledger.finish(negative());ledger.finish(positive());
  const raw=read(path);assert.equal(JSON.parse(raw.split('\n')[0]).negative_evidence,'shell_source_v2');assert.equal(recover(raw).attempts.length,2);
  // 移除完整负例事件，复查无前置反控。
  assert.throws(()=>recover(change(raw,rows=>{for(let i=rows.length-1;i>=0;i--)if(rows[i].attempt?.id==='n')rows.splice(i,1);})),/g2_ledger_invalid/);
 }finally{t.dispose();}
});

test('v2 Unknown 反控也必须封存终结时钟，且先于正例点击（写入和恢复）',()=>{
 const t=setup();try{
  const {ledger,path}=t;ledger.start(blank('p'),'menu_settlement_and_os_identity');ledger.start(blank('n'),'workspace_shell_idle');
  for(const value of [undefined,null,0,60099,1.5,Number.MAX_SAFE_INTEGER+1])assert.throws(()=>ledger.finish({...negative(),negative_finished_ms:value}),/g2_ledger_invalid/);
  ledger.finish(negative(60120));assert.throws(()=>ledger.finish(positive(60119)),/g2_ledger_invalid/);ledger.finish(positive(60120));
  const raw=read(path);for(const value of [undefined,null,0,60099,1.5,60121])assert.throws(()=>recover(change(raw,rows=>{rows.find(x=>x.type==='finished'&&x.attempt.id==='n').negative_finished_ms=value;})),/g2_ledger_invalid/);
  assert.equal(recover(raw).attempts[0].observed,'present');
 }finally{t.dispose();}
});

test('v2 未开始反控可保留正例 Unknown，不虚构完成时间',()=>{
 const t=setup();try{t.ledger.start(blank('p'),'menu_settlement_and_os_identity');t.ledger.finish({attempt:blank('p'),reason:'gear_unproven',truth_source:'menu_settlement_and_os_identity',slow_verified:false,source_proof:null});assert.equal(recover(read(t.path)).attempts[0].observed,'unknown');}finally{t.dispose();}
});

test('v0/v1 按历史规则读取，无负例的旧正例不补造反控或终结时间',()=>{
 const t=setup();try{
  t.ledger.start(blank('p'),'menu_settlement_and_os_identity');t.ledger.start(blank('n'),'workspace_shell_idle');t.ledger.finish(negative());t.ledger.finish(positive());
  const raw=read(t.path);
  for(const version of [undefined,'shell_source_v1']){
   const historical=change(raw,rows=>{rows[0].negative_evidence=version;for(let i=rows.length-1;i>=0;i--)if(rows[i].attempt?.id==='n')rows.splice(i,1);});
   const result=recover(historical);assert.equal(result.attempts.length,1);assert.equal(result.attempts[0].observed,'present');assert.equal(result.attempts[0].safety,null);
  }
  assert.throws(()=>recover(change(raw,rows=>{rows[0].negative_evidence='shell_source_v3';})),/g2_ledger_invalid/);
  assert.throws(()=>recover(change(raw,rows=>{rows.find(x=>x.type==='finished'&&x.attempt.id==='p').negative_finished_ms=60120;})),/g2_ledger_invalid/);
 }finally{t.dispose();}
});
