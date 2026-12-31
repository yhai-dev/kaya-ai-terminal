import { createConnection } from 'node:net';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

// 经 WebDriver 序列化到页面执行，不能引用模块闭包。scope 成功意味着
// isolated-test 身份闸通过，且 run_id 与进程实际 manifest 逐字相等。
export function guardedExitInPage(runId, done) {
  if (typeof runId !== 'string' || !/^[0-9a-f]{12}$/.test(runId) ||
      typeof window.__recordVerifyAction !== 'function' ||
      typeof window.__TAURI_INTERNALS__?.invoke !== 'function') return done({ok:false});
  Promise.resolve(window.__recordVerifyAction({run_id:runId,scenario_id:'cleanup',revision:Number.MAX_SAFE_INTEGER,action_seq:1}))
    .then((result) => {
      if (result?.ok !== true) return done({ok:false});
      // 先交付 W3C 回执，随后退出；回执不是退出证明，Node 侧仍核端口与 owner。
      setTimeout(() => { void Promise.resolve(window.__TAURI_INTERNALS__.invoke('app_exit_after_merge')).catch(() => {}); }, 0);
      done({ok:true});
    }).catch(() => done({ok:false}));
}

export function portReleased(port) {
  return new Promise((resolve) => {
    const socket=createConnection({host:'127.0.0.1',port});
    const finish=(value)=>{socket.destroy();resolve(value)};
    socket.once('connect',()=>finish(false));
    socket.once('error',(error)=>finish(error.code==='ECONNREFUSED'));
    socket.setTimeout(250,()=>finish(false));
  });
}
function isAlive(pid) {
  try {process.kill(pid,0);return true;} catch(error) {if(error.code==='ESRCH')return false;return true;}
}
export async function waitForOwnedShutdown({webdriverPort,gatewayPort,ownerPid,timeoutMs=10000,ownerAlive=isAlive,ownerState=()=>null}) {
  if (![webdriverPort,gatewayPort].every(p=>Number.isInteger(p)&&p>0&&p<=65535) || !Number.isSafeInteger(ownerPid) || ownerPid<=1) throw new Error('shutdown_unproven');
  const deadline=performance.now()+timeoutMs;
  for (;;) {
    const [webdriver,gateway]=await Promise.all([portReleased(webdriverPort),portReleased(gatewayPort)]);
    const owner=ownerState();
    if (owner && (owner.pid!==ownerPid || owner.port!==gatewayPort)) throw new Error('shutdown_owner_changed');
    if (webdriver && gateway && !ownerAlive(ownerPid)) return;
    if (performance.now()>=deadline) throw new Error('shutdown_unproven');
    await new Promise(resolve=>setTimeout(resolve,Math.min(50,Math.max(0,deadline-performance.now()))));
  }
}

export function readGatewayOwner(home, {allowMissing=false}={}) {
  let data;
  try { data=JSON.parse(readFileSync(join(home,'.kaya','gateway','owner.json'),'utf8')); }
  catch (error) {if(allowMissing && error?.code==='ENOENT') return null; throw new Error('shutdown_owner_unavailable');}
  if (!Number.isSafeInteger(data?.pid) || data.pid<=1 || !Number.isInteger(data?.port) || data.port<1 || data.port>65535) throw new Error('shutdown_owner_unavailable');
  return {pid:data.pid,port:data.port};
}

export async function requestDesktopShutdown({profile,wd,createSession,timeoutMs=10000}) {
  const owner=readGatewayOwner(profile.home);
  const browser=await createSession({port:wd.proxyPort,token:wd.token,wdioOptions:{connectionRetryTimeout:15000}});
  try {
    await wd.forwarder.attachSession({upstreamPort:wd.port,sessionId:browser.sessionId});
    const result=await browser.executeAsync(guardedExitInPage,profile.id);
    if (result?.ok!==true) throw new Error('shutdown_identity_rejected');
    await waitForOwnedShutdown({webdriverPort:wd.port,gatewayPort:owner.port,ownerPid:owner.pid,timeoutMs,ownerState:()=>readGatewayOwner(profile.home,{allowMissing:true})});
  } finally {
    try {wd.forwarder.detachSession();} catch {}
  }
}

export async function stopDesktopAfterShutdown(shutdown,controller,runSettled) {
  let failure;
  try {await shutdown();} catch(error) {failure=error;}
  controller.abort();
  try {
    const result=await runSettled;
    if(result?.error && result.error!==controller.signal.reason) failure ??=result.error;
  } catch(error) {failure ??= error;}
  if(failure)throw failure;
}
