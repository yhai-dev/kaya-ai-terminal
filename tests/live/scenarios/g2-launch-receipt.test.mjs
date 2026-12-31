import {test} from 'node:test';import assert from 'node:assert/strict';import {mkdtempSync,writeFileSync,appendFileSync,rmSync,renameSync} from 'node:fs';import {tmpdir} from 'node:os';import {join} from 'node:path';
import {primeLaunchCursor,readLaunchReceipt} from './g2-launch-receipt.mjs';
test('只读取游标后的精确 pane/agent observed 回执，不回显其他日志字段',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-launch-')),path=join(dir,'app-2026-11-30.jsonl'),id='01234567-89ab-4cde-8f01-23456789abcd';
 try {writeFileSync(path,`${JSON.stringify({tag:'agent_launch',payload:{phase:'observed',pane_id:'p',agent_id:'codex',attempt_id:id}})}\n`);const cursor=primeLaunchCursor(dir);
  assert.equal(readLaunchReceipt(dir,cursor,'p','codex'),null);
  appendFileSync(path,`${JSON.stringify({tag:'agent_launch',payload:{phase:'observed',pane_id:'other',agent_id:'codex',attempt_id:id}})}\n`);
  appendFileSync(path,`${JSON.stringify({tag:'agent_launch',payload:{phase:'observed',pane_id:'p',agent_id:'codex',attempt_id:id}})}\n`);
  assert.deepEqual(readLaunchReceipt(dir,cursor,'p','codex'),{attempt_id:id});
 }finally{rmSync(dir,{recursive:true,force:true});}
});
test('日志替换或截断时不接受重写出来的启动回执',()=>{
 const dir=mkdtempSync(join(tmpdir(),'g2-launch-')),path=join(dir,'app-2026-11-30.jsonl'),id='01234567-89ab-4cde-8f01-23456789abcd';
 try {writeFileSync(path,'baseline\n');const cursor=primeLaunchCursor(dir);renameSync(path,`${path}.old`);writeFileSync(path,`${JSON.stringify({tag:'agent_launch',payload:{phase:'observed',pane_id:'p',agent_id:'codex',attempt_id:id}})}\n`);
  assert.throws(()=>readLaunchReceipt(dir,cursor,'p','codex'),/launch_cursor_invalid/);
 }finally{rmSync(dir,{recursive:true,force:true});}
});
