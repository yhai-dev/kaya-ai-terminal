import {test} from 'node:test';
import assert from 'node:assert/strict';
import {guardedExitInPage, waitForOwnedShutdown} from './dev-verify-shutdown.mjs';
import {createServer} from 'node:net';

test('页面须逐字校验本 run；拒绝时不调用退出命令',async()=>{
  const calls=[];
  globalThis.window={__recordVerifyAction:async scope=>({ok:scope.run_id==='abc123def456'}),__TAURI_INTERNALS__:{invoke:(cmd)=>calls.push(cmd)}};
  try {
    const invoke=async run=>new Promise(resolve=>guardedExitInPage(run,resolve));
    assert.deepEqual(await invoke('fff123def456'),{ok:false});
    await new Promise(resolve=>setTimeout(resolve,5));
    assert.deepEqual(calls,[]);
    assert.deepEqual(await invoke('abc123def456'),{ok:true});
    await new Promise(resolve=>setTimeout(resolve,5));
    assert.deepEqual(calls,['app_exit_after_merge']);
  } finally {delete globalThis.window;}
});

test('先等待两个真实 TCP 监听消失且 owner 已退出，不能仅凭成功回执',async()=>{
  const listen=async()=>{const s=createServer();await new Promise(resolve=>s.listen(0,'127.0.0.1',resolve));return s};
  const wd=await listen(), gw=await listen();
  const ports=[wd.address().port,gw.address().port]; let alive=true;
  let settled=false;
  const result=waitForOwnedShutdown({webdriverPort:ports[0],gatewayPort:ports[1],ownerPid:123,timeoutMs:1000,ownerAlive:()=>alive}).then(()=>{settled=true});
  try {
    await new Promise(resolve=>setTimeout(resolve,25)); assert.equal(settled,false);
    await new Promise(resolve=>wd.close(resolve));
    await new Promise(resolve=>setTimeout(resolve,25)); assert.equal(settled,false);
    await new Promise(resolve=>gw.close(resolve));
    await new Promise(resolve=>setTimeout(resolve,25)); assert.equal(settled,false);
    alive=false; await result; assert.equal(settled,true);
  } finally {if(wd.listening)await new Promise(resolve=>wd.close(resolve));if(gw.listening)await new Promise(resolve=>gw.close(resolve));}
});

test('timeout 无论何种监听或 owner 未完成均拒绝',async()=>{
 const s=createServer();await new Promise(resolve=>s.listen(0,'127.0.0.1',resolve));
 try {await assert.rejects(waitForOwnedShutdown({webdriverPort:s.address().port,gatewayPort:s.address().port,ownerPid:123,timeoutMs:30,ownerAlive:()=>true}),/shutdown_unproven/);}
 finally {await new Promise(resolve=>s.close(resolve));}
});

test('隔离合成进程的两个监听及真实 owner 退出后才完成',async()=>{
 const {spawn}=await import('node:child_process');
 const {mkdtemp,mkdir,writeFile,rm}=await import('node:fs/promises');
 const {tmpdir}=await import('node:os');
 const {join}=await import('node:path');
 const {requestDesktopShutdown}=await import('./dev-verify-shutdown.mjs');
 const home=await mkdtemp(join(tmpdir(),'kaya-shutdown-test-'));
 const child=spawn(process.execPath,['-e',`const net=require('node:net'); const a=net.createServer(),b=net.createServer(); a.listen(0,'127.0.0.1',()=>b.listen(0,'127.0.0.1',()=>process.send({pid:process.pid,wd:a.address().port,gw:b.address().port})));`],{stdio:['ignore','ignore','ignore','ipc']});
 const exit=new Promise(resolve=>child.once('exit',resolve));
 try {
  const info=await new Promise((resolve,reject)=>{child.once('message',resolve);child.once('error',reject)});
  await mkdir(join(home,'.kaya','gateway'),{recursive:true});
  await writeFile(join(home,'.kaya','gateway','owner.json'),JSON.stringify({pid:info.pid,port:info.gw}));
  let detached=false;
  globalThis.window={__recordVerifyAction:async s=>({ok:s.run_id==='abc123def456'}),__TAURI_INTERNALS__:{invoke:()=>child.kill('SIGTERM')}};
  const wd={port:info.wd,proxyPort:1,token:'synthetic',forwarder:{attachSession:async()=>{},detachSession:()=>{detached=true}}};
  const createSession=async()=>({sessionId:'synthetic',executeAsync:(fn,id)=>new Promise(resolve=>fn(id,resolve))});
  await requestDesktopShutdown({profile:{id:'abc123def456',home},wd,createSession,timeoutMs:2000});
  await exit; assert.equal(detached,true);
 } finally {delete globalThis.window;if(child.exitCode===null&&child.signalCode===null)child.kill('SIGKILL');await exit;await rm(home,{recursive:true,force:true});}
});

test('停止 CLI 等待 shutdown 完成，关闭失败仍停止且报错',async()=>{
 const {stopDesktopAfterShutdown}=await import('./dev-verify-shutdown.mjs');
 let finish; const gate=new Promise(resolve=>{finish=resolve});
 const controller=new AbortController(); let settled=false;
 const stop=stopDesktopAfterShutdown(()=>gate,controller,Promise.resolve(0)).then(()=>{settled=true});
 await new Promise(resolve=>setTimeout(resolve,10));
 assert.equal(controller.signal.aborted,false);assert.equal(settled,false);
 finish();await stop;assert.equal(controller.signal.aborted,true);
 const controller2=new AbortController();
 await assert.rejects(stopDesktopAfterShutdown(async()=>{throw new Error('shutdown_unproven')},controller2,Promise.resolve(0)),/shutdown_unproven/);
 assert.equal(controller2.signal.aborted,true);
 const controller3=new AbortController();
 await assert.rejects(stopDesktopAfterShutdown(async()=>{},controller3,Promise.resolve({error:new Error('cleanup failed')})),/cleanup failed/);
});

test('退出后本 run 网关 owner 换代时不能声称收敛',async()=>{
 await assert.rejects(waitForOwnedShutdown({webdriverPort:1,gatewayPort:2,ownerPid:123,timeoutMs:100,ownerAlive:()=>false,ownerState:()=>({pid:124,port:2})}),/shutdown_owner_changed/);
});
