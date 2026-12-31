import {test} from 'node:test';import assert from 'node:assert/strict';import {mkdtempSync,readFileSync,rmSync} from 'node:fs';import {join} from 'node:path';import {tmpdir} from 'node:os';import {createNativeSetupJournal} from './g2-native-journal.mjs';
test('阶段证据追加且闭集，不保存任意正文或覆盖已有文件',()=>{
 const dir=mkdtempSync(join(tmpdir(),'native-journal-')),path=join(dir,'e.jsonl');
 try {
  const j=createNativeSetupJournal(path,'abcdef123456');j.write({event:'install_request',agent:'kimi-code'});j.write({event:'declared',agent:'kimi-code',capability:'start',state:'unverified'});j.write({event:'launch_start'});j.write({event:'instance',agent:'kimi-code',index:1,native:'missing',source:'none',compatibility:'unknown',scope:'unknown'});j.write({event:'finish',instances:1,native_observed:0,native_stable:0,native_ready:0});
  assert.throws(()=>j.write({event:'install_complete',agent:'kimi-code',payload:'private'}),/invalid/);assert.throws(()=>j.write({event:'failure',reason:'secret'}),/invalid/);assert.throws(()=>createNativeSetupJournal(path,'abcdef123456'));
  const rows=readFileSync(path,'utf8').trim().split('\n').map(JSON.parse);assert.equal(rows.length,6);assert.ok(!JSON.stringify(rows).includes('private'));j.close();
 }finally{rmSync(dir,{recursive:true,force:true});}
});

test('阶段与失败上下文严格闭集，拒绝自由错误',()=>{
 const dir=mkdtempSync(join(tmpdir(),'native-journal-stage-')),path=join(dir,'e.jsonl');
 try {
  const j=createNativeSetupJournal(path,'abcdef123456');
  j.write({event:'stage',stage:'binding',agent:'codex'});
  j.write({event:'failure_context',stage:'binding',agent:'codex',kind:'timeout'});
  assert.throws(()=>j.write({event:'stage',stage:'secret',agent:'codex'}),/invalid/);
  assert.throws(()=>j.write({event:'failure_context',stage:'binding',agent:'codex',kind:'secret'}),/invalid/);
  assert.throws(()=>j.write({event:'failure_context',stage:'binding',agent:'codex',kind:'other',message:'secret'}),/invalid/);
  const raw=readFileSync(path,'utf8');assert.ok(!raw.includes('secret'));j.close();
 } finally {rmSync(dir,{recursive:true,force:true});}
});


test('安装拒因只接收闭集和有限条数，不接收路径或原始文本',()=>{
 const dir=mkdtempSync(join(tmpdir(),'native-journal-reject-')),path=join(dir,'e.jsonl');
 try {
  const j=createNativeSetupJournal(path,'abcdef123456');
  j.write({event:'install_rejection',agent:'kimi-code',phase:'preflight',reasons:['location_mismatch','channel_unavailable']});
  assert.throws(()=>j.write({event:'install_rejection',agent:'kimi-code',phase:'preflight',reasons:['/Users/private']}),/invalid/);
  assert.throws(()=>j.write({event:'install_rejection',agent:'kimi-code',phase:'preflight',reasons:['busy','busy']}),/invalid/);
  assert.throws(()=>j.write({event:'install_rejection',agent:'kimi-code',phase:'preflight',reasons:[]}),/invalid/);
  assert.ok(!readFileSync(path,'utf8').includes('/Users/private'));j.close();
 }finally{rmSync(dir,{recursive:true,force:true});}
});
