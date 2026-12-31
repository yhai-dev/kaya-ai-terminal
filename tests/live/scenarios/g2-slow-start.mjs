import {g2EvidencePath, G2_CONTRACTS} from './g2-evidence-paths.mjs';
import {measureColdPositive} from './g2-cold-start.mjs';
import {measureStrictSlowPositive,certifySlowDiscovery} from './g2-slow-proof.mjs';
import {measureColdShellNegative,certifyColdShellNegative} from './g2-cold-negative.mjs';
export {measureColdShellNegative as measureShellNegative} from './g2-cold-negative.mjs';
import {validateG2Setup,anchorG2Feed} from './g2-setup.mjs';
// G2 慢档发现：真实调度档位来自 isolated-only watcher 诊断，不使用配置覆盖。
const time=(v)=>Number.isSafeInteger(v)&&v>=0;
const seq=(v)=>typeof v==='string'&&/^(0|[1-9]\d{0,19})$/.test(v)&&BigInt(v)<=18446744073709551615n;
export function isIsolatedWatcherProof(v) {
 return !!v && ['slow','fast'].includes(v.mode) && typeof v.in_progress==='boolean' && Number.isSafeInteger(v.no_agent_rounds) && v.no_agent_rounds>=0 && v.no_agent_rounds<=4294967295 && (v.mode==='slow')===(v.no_agent_rounds>=30) && seq(v.scan_seq) && time(v.tick_age_ms) && v.tick_age_ms<=10000;
}
export function isSlowGearProof(v) {
 return !!v && v.mode==='slow' && v.in_progress===false && Number.isSafeInteger(v.no_agent_rounds) && v.no_agent_rounds>=30 && v.no_agent_rounds<=4294967295 && seq(v.scan_seq) && time(v.tick_age_ms) && v.tick_age_ms<=3000;
}
async function bounded(fn,ms=5000) {let timer;try{return await Promise.race([Promise.resolve().then(fn),new Promise((_,reject)=>{timer=setTimeout(()=>reject(new Error('read_timeout')),ms);})]);}finally{clearTimeout(timer);}}
export async function waitSlowGear({now,sleep,gear,shell,notBefore,timeoutMs=120000,maxPolls=600,signal}) {
 let start=now(),last=start;if(!time(start)||!time(notBefore)||!time(timeoutMs)||timeoutMs<1)return {ok:false,reason:'clock_invalid'};
 for(let i=0;i<maxPolls;i++) {
  if(signal?.aborted)return {ok:false,reason:'probe_failed'};
  const current=now();if(!time(current)||current<last)return {ok:false,reason:'clock_invalid'};last=current;
  if(current-start>timeoutMs)return {ok:false,reason:'timeout'};
  if(current>=notBefore) {
   try {
    const before=await bounded(shell), state=await bounded(gear), after=await bounded(shell), end=now();
    if(!time(end)||end<last)return {ok:false,reason:'clock_invalid'};last=end;
    if(end-start>timeoutMs)return {ok:false,reason:'timeout'};
    if(signal?.aborted)return {ok:false,reason:'probe_failed'};
    if(before?.session_id && before.session_id===after?.session_id && isSlowGearProof(state))return {ok:true,at_ms:end,session_id:before.session_id};
   } catch { /* 暂不可证，保持有界等待 */ }
  }
  await sleep();
 }
 return {ok:false,reason:'timeout'};
}
export async function retireExact({identity,check,activate,open,checkScope=async()=>false,confirm,cancel,gone,onFailure=()=>{}}) {
 let opened=false,stage='identity_before_open';
 const reject=()=>{onFailure(stage);return false;};
 try {
  if(!await check(identity))return reject();
  if(activate) {
   stage='activate';if(!await activate(identity))return reject();
   stage='identity_after_activate';if(!await check(identity))return reject();
  }
  stage='open';const context=await open(identity);opened=!!context;if(!opened)return reject();
  stage='identity_before_confirm';
  if(!await check(identity)||!await checkScope(identity,context)){opened=false;await cancel();return reject();}
  stage='confirm';opened=false;await confirm();
  stage='gone';return await gone(identity)===true||reject();
 } catch {if(opened)try{await cancel();}catch{}return reject();}
}
export async function retireGuarded({guard,identity,check,checkScope,...actions}) {
 const lease=guard?.acquire(identity);
 if(!lease){actions.onFailure?.('lease');return false;}
 const owns=()=>guard.owns(lease,identity);
 try {
  return await retireExact({...actions,identity,
   check:async(target)=>owns()&&await check(target)&&owns(),
   activate:actions.activate?(target)=>owns()?actions.activate(target):false:undefined,
   open:(target)=>owns()?actions.open(target,owns):null,
   checkScope:async(target,context)=>owns()&&await checkScope(target,context)&&owns(),
   confirm:()=>{if(!owns())throw new Error('scope_changed');return actions.confirm();},
  });
 } finally {
  // 已清退或结果未证的 pane 都不再复用，这里没有复原到同一实例。
  guard.exclude(lease,'scope_changed');
 }
}
// 在同一 WebView 文档内读/触发同一个应用确认。嵌入式 WebDriver 的
// isDisplayed 在 shell-pane modal 上返回 false，存在性和应用 ID 才是凭据。
export function closeDialogAction(expected,decision) {
 const dialogs=document.querySelectorAll('[data-testid="confirm-dialog"]');
 if(dialogs.length!==1)return decision===null?null:false;
 const dialog=dialogs[0],id=dialog.getAttribute('data-confirm-id');
 if(!dialog.isConnected||dialog.getAttribute('role')!=='alertdialog'||!/^[1-9]\d{0,14}$/.test(id??''))return decision===null?null:false;
 if(decision===null)return id;
 if(id!==expected||!['ok','cancel'].includes(decision))return false;
 const buttons=dialog.querySelectorAll(`[data-testid="confirm-dialog-${decision}"]`);
 const button=buttons[0];
 if(buttons.length!==1||button.tagName!=='BUTTON'||!button.isConnected||button.disabled)return false;
 button.click();
 return true;
}

// 在同一个 DOM 任务内核对当前工作区和真实菜单，避免保留装载或换 tab 前的元素句柄。
export function coldLaunchMenuAction(tab,agent,action) {
 if(!['kimi-code','codex','claude-code','opencode'].includes(agent)||!['open','ready','launch'].includes(action))return false;
 const active=document.querySelectorAll('.tab-strip-tab--active');
 if(active.length!==1||active[0].getAttribute('data-tab-id')!==tab)return false;
 const actionable=(element)=>element?.tagName==='BUTTON'&&element.isConnected&&!element.disabled&&element.getAttribute('aria-disabled')!=='true'&&element.getClientRects().length>0;
 const toggles=document.querySelectorAll('[data-testid="tab-strip-new-menu"]');
 const toggle=toggles[0];
 if(toggles.length!==1||!actionable(toggle))return false;
 const expanded=toggle.getAttribute('aria-expanded');
 if(action==='open') {
  if(expanded==='false')toggle.click();
  return expanded==='false'||expanded==='true';
 }
 if(expanded!=='true')return false;
 const menus=document.querySelectorAll('.tab-strip-agent-menu[role="menu"]');
 if(menus.length!==1||!menus[0].isConnected)return false;
 const items=menus[0].querySelectorAll(`[data-testid="tab-strip-launch-${agent}"][role="menuitem"]`);
 if(items.length!==1||!actionable(items[0]))return false;
 if(action==='launch')items[0].click();
 return true;
}
// 仅本次新 pane 的启动票清理旁证；不参与冷档发现或账本。
const cleanupToken=(v)=>typeof v==='string'&&/^[A-Za-z0-9_.:-]{1,128}$/.test(v);
const cleanupAttempt=(v)=>typeof v==='string'&&/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(v);
const cleanupGeneration=(v)=>{if(typeof v!=='string'||!/^[1-9]\d{0,9}:[1-9]\d{0,19}$/.test(v))return false;const [pid,start]=v.split(':');return BigInt(pid)<=2147483647n&&BigInt(start)<=18446744073709551615n;};
const cleanupShape=(v)=>!!v&&typeof v==='object'&&!Array.isArray(v)&&Object.keys(v).sort().join(',')==='agent_id,attempt_id,generation,pane_id,session_id,writer'&&['pane_id','agent_id','session_id','writer'].every((k)=>cleanupToken(v[k]))&&cleanupGeneration(v.generation)&&cleanupAttempt(v.attempt_id);
export function cachedLaunchReceipt(read) {
 let pending=null;
 return ()=>pending??=(Promise.resolve().then(read).catch(()=>null));
}
export async function recoverLaunchCleanup({pane,agent,known,readIdentity,readReceipt,readBinding,expectedGeneration,expectedSession,timeoutMs=5000}) {
 const fail=(stage)=>({proof:null,stage});
 if(!cleanupToken(pane)||!['kimi-code','codex','claude-code','opencode'].includes(agent)||!(known instanceof Set)||known.has(pane))return fail('cleanup_scope_invalid');
 let os,receipt,binding;
 try {os=await bounded(()=>readIdentity(pane),timeoutMs);}catch{return fail('cleanup_os_unavailable');}
 if(os?.tab_id!==pane||os.agent_id!==agent||!cleanupGeneration(os.generation))return fail('cleanup_os_unavailable');
 if(expectedGeneration!=null&&os.generation!==expectedGeneration)return fail('cleanup_binding_mismatch');
 try {receipt=await bounded(readReceipt,timeoutMs);}catch{return fail('cleanup_receipt_unavailable');}
 if(!receipt)return fail('cleanup_receipt_unavailable');
 if(typeof receipt!=='object'||Array.isArray(receipt)||Object.keys(receipt).sort().join(',')!=='attempt_id'||!cleanupAttempt(receipt.attempt_id))return fail('cleanup_receipt_invalid');
 try {binding=await bounded(()=>readBinding(pane,agent,os.generation,receipt.attempt_id),timeoutMs);}catch{return fail('cleanup_binding_unavailable');}
 if(!binding)return fail('cleanup_binding_unavailable');
 if(!cleanupShape(binding)||binding.pane_id!==pane||binding.agent_id!==agent||binding.generation!==os.generation||binding.attempt_id!==receipt.attempt_id||
    (expectedSession!=null&&binding.session_id!==expectedSession))return fail('cleanup_binding_mismatch');
 return {proof:{identity:{pane_id:pane,agent_id:agent,generation:os.generation,session_id:binding.session_id},writer:binding.writer,attempt_id:receipt.attempt_id},stage:null};
}
export async function verifyLaunchCleanupBinding({proof,readBinding,timeoutMs=5000}) {
 const id=proof?.identity;
 if(!id||!['pane_id','agent_id','session_id'].every((k)=>cleanupToken(id[k]))||!cleanupGeneration(id.generation)||!cleanupToken(proof.writer)||!cleanupAttempt(proof.attempt_id))return false;
 try {
  const actual=await bounded(()=>readBinding(id.pane_id,id.agent_id,id.generation,proof.attempt_id),timeoutMs);
  return cleanupShape(actual)&&['pane_id','agent_id','generation','session_id'].every((k)=>actual[k]===id[k])&&actual.writer===proof.writer&&actual.attempt_id===proof.attempt_id;
 } catch {return false;}
}

export async function closeCertifiedSample({certification,current,close,onFailure=()=>{}}) {
 const fail=(stage)=>{try{onFailure(stage);}catch{}return false;};
 const original=certification?.identity;
 if(!original||!['pane_id','agent_id','generation','session_id'].every((k)=>typeof original[k]==='string'&&original[k]))return fail('cleanup_identity_unproven');
 let now;try {now=await current();}catch{return fail('cleanup_identity_recheck');}
 if(!now||!['pane_id','agent_id','generation','session_id'].every((k)=>now[k]===original[k]))return fail('cleanup_identity_recheck');
 try {return await close(original)===true||fail('cleanup_close_unproven');}catch{return fail('cleanup_close_unproven');}
}

export async function prepareIsolatedWorkspace({probe,prepare}) {
 const proof=await probe();
 return isIsolatedWatcherProof(proof)?await prepare():null;
}

export function newUniquePane(ids,known,active) {
 if(!Array.isArray(ids)||!(known instanceof Set))return null;
 const added=ids.filter((id)=>!known.has(id));
 return added.length===1&&added[0]===active?active:null;
}

export async function createWorkspaceShell({list,scope,active,open,waitNew,shell,cwd,target}) {
 try {
  const before=await list();
  if(!Array.isArray(before)||before.length===0||new Set(before).size!==before.length)return null;
  const known=new Set(before),tabs=new Set();
  for(const pane of before){const value=await scope(pane);if(!value || typeof value.tab_id!=="string" || !Array.isArray(value.pane_ids) || !value.pane_ids.includes(pane))return null;tabs.add(value.tab_id);}
  await open();
  const pane=await waitNew(known);const after=await list();
  if(!pane||!Array.isArray(after)||before.some((id)=>!after.includes(id))||newUniquePane(after,known,await active())!==pane)return null;
  const first=await scope(pane);
  if(!first||tabs.has(first.tab_id)||first.pane_ids?.length!==1||first.pane_ids[0]!==pane)return null;
  const a=await shell(pane);if(!a?.session_id||await cwd(pane)!==target)return null;
  const b=await shell(pane),latest=await scope(pane),now=await list();
  if(b?.session_id!==a.session_id||latest?.tab_id!==first.tab_id||latest.pane_ids?.length!==1||latest.pane_ids[0]!==pane||!Array.isArray(now)||before.some((id)=>!now.includes(id))||newUniquePane(now,known,await active())!==pane||await cwd(pane)!==target)return null;
  return pane;
 } catch{return null;}
}

export async function captureOriginals({agents,versions,cwd,identity,read,paneCwd,sessionReady,available,bound}) {
 try {
  if(!Array.isArray(agents)||agents.length!==8)return null;
  const entries=[];
  for(const a of agents) {
   if(a?.origin || typeof a.paneId!=='string' || typeof a.agentId!=='string' || !available(a.paneId))return null;
   const os=await identity(a.paneId);
   if(os?.tab_id!==a.paneId || os.agent_id!==a.agentId || typeof os.generation!=='string' || !os.generation)return null;
   entries.push({agentId:a.agentId,paneId:a.paneId,cwd:await paneCwd(a.paneId),ready:await sessionReady(a.paneId),generation:os.generation});
  }
  if(!validateG2Setup(entries,versions,cwd).ok || new Set(entries.map((e)=>e.generation)).size!==8)return null;
  const frame=await read();
  if(anchorG2Feed(entries,frame)?.anchored!==8)return null;
  const result=[];
  for(const entry of entries) {
   const row=frame.instances.find((v)=>v.pane_id===entry.paneId&&v.agent_id===entry.agentId&&v.generation===entry.generation);
   if(!row?.session_id)return null;
   const target={pane_id:entry.paneId,agent_id:entry.agentId,generation:entry.generation,session_id:row.session_id};
   if(!await bound(target)||!available(entry.paneId))return null;
   result.push(target);
  }
  return result;
 } catch {return null;}
}

export function retryableSlowSourceReason(reason) {
 return ['first_not_published','first_unanchored','pty_before_unavailable','pty_after_unavailable','process_before_unavailable','process_after_unavailable','tracker_unavailable','probe_unavailable'].includes(reason);
}

const LAUNCH_PREFLIGHT_REASONS=new Set(['launch_menu_scope_unproven','launch_item_unavailable','launch_pane_unproven']);
async function freshLaunchBaseline({read,shell,gear,notBefore,workspaceSession,now,sleep,signal}) {
 const start=now();
 if(!time(start))return {reason:'launch_clock_unproven'};
 const deadline=start+12000;
 let last=start;
 const withinBudget=(read)=>{
  const left=deadline-now();
  return left>0&&!signal?.aborted?bounded(read,Math.min(5000,left)).catch(()=>null):null;
 };
 for(let check=0;check<50;check++) {
  if(signal?.aborted)return {reason:'launch_aborted'};
  const begin=now();
  if(!time(begin)||begin<last)return {reason:'launch_clock_unproven'};
  if(begin>=deadline)break;
  const baseline=await withinBudget(read),baseline_received_ms=now();
  if(!time(baseline_received_ms)||baseline_received_ms<begin)return {reason:'launch_clock_unproven'};
  if(baseline?.gap!==false||baseline.initialized!==true||typeof baseline.epoch!=='string'||!seq(baseline.revision)||!Array.isArray(baseline.instances))return {reason:'launch_baseline_unproven'};
  const before=await withinBudget(shell);
  const after=await withinBudget(shell);
  if(!before?.session_id||!after?.session_id)return {reason:'launch_shell_unavailable'};
  if(before.session_id!==after.session_id||(workspaceSession&&workspaceSession!==before.session_id))return {reason:'launch_shell_changed'};
  const queryStart=now();
  const state=await withinBudget(gear),checked=now();
  if(signal?.aborted)return {reason:'launch_aborted'};
  if(!time(queryStart)||queryStart<baseline_received_ms||!time(checked)||checked<queryStart||checked<notBefore)return {reason:'launch_clock_unproven'};
  last=checked;
  if(checked>=deadline)break;
  if(!isIsolatedWatcherProof(state)||state.mode!=='slow')return {reason:'launch_gear_unproven'};
  if(isSlowGearProof(state)&&state.tick_age_ms+(checked-queryStart)<=3000)return {baseline,baseline_received_ms};
  // 等待同一慢档的下一次完成扫描；只能重读，不重开菜单或重放启动点击。
  await sleep();
 }
 return {reason:'launch_gear_stale'};
}

export async function measureSlowPositive({gear,shell,notBefore,workspaceSession,launchReceipt=async()=>false,sourceProof=async()=>null,onDiagnostic=()=>{},onTiming,...args}) {
 let slow_verified=false,postFence=null,frame=null,baseline=null,baseline_received_ms=null;
 let preflightFailure='launch_preflight_unproven';
 const original=args.discover, read=args.read;
 const result=await measureColdPositive({...args,onObservationTimeout:onDiagnostic,isObservedRow:(row)=>row.anchored===true,read:async()=>{frame=await read();return frame;},discover:async()=>{
  if(args.signal?.aborted)throw new Error('aborted');
  let click;
  try{click=await original();}catch(error){
   preflightFailure=LAUNCH_PREFLIGHT_REASONS.has(error?.message)?error.message:'launch_menu_unproven';
   throw error;
  }
  const preflight=await freshLaunchBaseline({read,gear,shell,notBefore,workspaceSession,now:args.now,sleep:args.sleep,signal:args.signal});
  if(preflight.reason){preflightFailure=preflight.reason;throw new Error('launch_preflight_unproven');}
  ({baseline,baseline_received_ms}=preflight);
  slow_verified=true;
  return async()=>{
   if(args.signal?.aborted)throw new Error('aborted');
   await click();const click_done_ms=args.now(),fence_start_ms=args.now();const fence=await bounded(gear);const fence_end_ms=args.now();
   if(!isIsolatedWatcherProof(fence)||![click_done_ms,fence_start_ms,fence_end_ms].every(time)||click_done_ms>fence_start_ms||fence_start_ms>fence_end_ms)throw new Error('gear_unproven');
   postFence={click_done_ms,fence_start_ms,fence_end_ms,fence_seq:fence.scan_seq};
  };
 }});
 if(!slow_verified){
  onDiagnostic(preflightFailure);
  result.reason=preflightFailure.startsWith('launch_gear_')?'gear_unproven':'probe_failed';
  return {...result,slow_verified,preflightFailure,certification:null};
 }
 if(result.attempt.observed!=='present'||!postFence)return {...result,slow_verified,certification:null};
 let identity=null;
 try {
  const os=await bounded(()=>args.identity(result.pane));
  const rows=frame?.instances?.filter((row)=>row.pane_id===result.pane&&row.agent_id===args.group.agent&&row.generation===os?.generation&&row.session_id);
  if(os?.tab_id===result.pane&&os.agent_id===args.group.agent&&rows?.length===1)identity={pane_id:result.pane,agent_id:args.group.agent,generation:os.generation,session_id:rows[0].session_id};
 } catch {}
 const strict=await measureStrictSlowPositive({sample:async()=>({result,identity,frame,baseline,baseline_received_ms,...postFence}),launchReceipt,sourceProof,now:args.now,onDiagnostic,onTiming});
 return {...strict.result,slow_verified,certification:strict.certification,verifiedLaunch:strict.verifiedLaunch};
}

import {createHash,createHmac,randomBytes} from 'node:crypto';
import {primeLaunchCursor,readLaunchReceipt} from './g2-launch-receipt.mjs';
import {readFileSync} from 'node:fs';
import {COLD_AGENT_VERSIONS as versions,createSlowLedger,frozenSlowColdVerdict} from './g2-slow-ledger.mjs';
export {recoverSlowLedger,frozenSlowColdVerdict} from './g2-slow-ledger.mjs';
import {join} from 'node:path';
import {activePaneId,paneCwd,readOnly,running,ui} from '../webdriver-page.mjs';
import {summarizeG2} from './g2-metrics.mjs';
import {createSafetyWitnessRecorder,validAttachedSafetyWitness} from './g2-safety-witness.mjs';
import {createAttemptSafetySession} from './g2-safety-runner.mjs';
export function parseColdBatch(env) {
 const agent=env?.KAYA_G2_COLD_AGENT,index=env?.KAYA_G2_COLD_BATCH,size=env?.KAYA_G2_COLD_SIZE??'5';
 if(!Object.hasOwn(versions,agent)||typeof index!=='string'||!/^[1-9]\d{0,2}$/.test(index)||!['4','5','20'].includes(size))throw new Error('g2_batch_invalid');
 return {agent,index:Number(index),size:Number(size)};
}
// 20 槽预留每槽最多 7 分钟及 40 分钟初始化；单次测量与冷却上限不变。
export function coldBatchTimeoutMs(batch) {
 if(![4,5,20].includes(batch?.size))throw new Error('g2_batch_invalid');
 return batch.size===20?10_800_000:1_200_000;
}

const clock=()=>Number(process.hrtime.bigint()/1_000_000n);
const reasons=new Set(['matched','probe_failed','clock_invalid','timeout','read_timeout','gap_or_invalid','identity_missing','conflict','poll_limit','gear_unproven','source_freshness_unproven']);
export function createSlowRecorder({path,groups,contracts,batch={agent:groups?.[0]?.agent,index:1,size:5},now=clock}) {
 if(!Array.isArray(contracts)||!contracts.length||contracts.some((c)=>typeof c?.path!=='string'||!/^[a-f0-9]{64}$/.test(c.sha256)||createHash('sha256').update(readFileSync(c.path)).digest('hex')!==c.sha256))throw new Error('g2_contract_invalid');
 summarizeG2({groups,attempts:[]});
 const ledger=createSlowLedger({path,groups,contract_sha256:contracts.map((c)=>c.sha256),batch});
 const seen=new Set(),salt=randomBytes(32);
 const identityTag=(value)=>createHmac('sha256',salt).update(JSON.stringify(value)).digest('hex');
 const record=(row,truth_source,slow_verified,certification=null)=>{
  const rowSig = row && typeof row === 'object' && !Array.isArray(row) ? Object.keys(row).sort().join(',') : '';
  if(!['attempt,reason','attempt,reason,safety_witness'].includes(rowSig)||!validAttachedSafetyWitness(row.attempt,row.safety_witness)||!reasons.has(row.reason)||!['menu_settlement_and_os_identity','workspace_shell_idle'].includes(truth_source)||typeof slow_verified!=='boolean'||(truth_source==='workspace_shell_idle'&&row.attempt?.expected==='present')||(truth_source==='menu_settlement_and_os_identity'&&row.attempt?.expected==='absent')||(truth_source==='workspace_shell_idle'&&row.attempt?.observed!=='unknown'&&(!certification||!certifyColdShellNegative(certification)||certification.identity?.agent_id!==row.attempt.group?.agent||certification.truth_ms!==row.attempt.truth_ms||certification.observed_ms!==row.attempt.observed_ms||certification.proof.observed!==row.attempt.observed))||(truth_source==='menu_settlement_and_os_identity'&&row.attempt?.observed==='present'&&(!certification||certification.identity?.agent_id!==row.attempt.group?.agent||certification.launch_verified!==true||typeof certification.launch_attempt_id!=='string'||!/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(certification.launch_attempt_id)||certification.click_start_ms!==row.attempt.truth_ms||certification.observed_ms!==row.attempt.observed_ms||!certifySlowDiscovery(certification)))||(!slow_verified&&(row.attempt?.observed!=='unknown'||(truth_source!=='workspace_shell_idle'&&row.attempt?.expected!=='unknown')))||seen.has(row.attempt?.id))throw new Error('g2_record_invalid');
  summarizeG2({groups,attempts:[row.attempt]});
  const source_proof=certification && truth_source==='workspace_shell_idle' && row.attempt.observed!=='unknown' ? {
   epoch:certification.proof.epoch,revision:certification.proof.revision,baseline_revision:certification.proof.baseline_revision,
   baseline_received_ms:certification.baseline_received_ms,scan_seq:certification.proof.scan_seq,fence_seq:certification.fence_seq,
   source_revision:certification.proof.source_revision,sampled_source_revision:certification.proof.sampled_source_revision,
   mode_at_scan:certification.proof.mode_at_scan,observed:certification.proof.observed,
   fence_start_ms:certification.fence_start_ms,fence_end_ms:certification.fence_end_ms,source_received_ms:certification.source_received_ms,
   identity_tag:identityTag(certification.identity),
  } : certification && row.attempt.observed==='present' ? {
   baseline_epoch:certification.proof.baseline_epoch,baseline_revision:certification.proof.baseline_revision,baseline_received_ms:certification.baseline_received_ms,epoch:certification.proof.epoch,revision:certification.proof.revision,scan_seq:certification.proof.scan_seq,mode_at_scan:'slow',fence_seq:certification.fence_seq,
   click_done_ms:certification.click_done_ms,fence_start_ms:certification.fence_start_ms,fence_end_ms:certification.fence_end_ms,
   identity_tag:identityTag(certification.identity),launch_verified:true,launch_attempt_id:certification.launch_attempt_id,
  }:null;
  const terminal=truth_source==='workspace_shell_idle'?{negative_finished_ms:now()}:{};
  ledger.finish({...row,truth_source,slow_verified,source_proof,...terminal});seen.add(row.attempt.id);
 };
 record.setup=(originals,at_ms)=>ledger.setup(originals.map((id)=>({agent_id:id.agent_id,identity_tag:identityTag(id)})),at_ms);
 record.closed=(original,at_ms)=>ledger.closed(identityTag(original),at_ms);
 record.teardown=(at_ms)=>ledger.teardown(at_ms);
 record.sampleClosed=(id,at_ms)=>ledger.sampleClosed(id,at_ms);
 record.begin=({id,instance,group},source)=>ledger.start(unknownAttempt(id,instance,group),source);
 return record;
}
function unknownAttempt(id,instance,group){return {id,instance,group,expected:'unknown',observed:'unknown',truth_ms:null,observed_ms:null,safety:null};}
async function panelFor(pane) {
 if(typeof pane!=='string'||!/^[A-Za-z0-9_.:-]{1,128}$/.test(pane))throw new Error('pane_mismatch');
 const scope=await readOnly.paneTabScope(pane);
 if(!scope || !Array.isArray(scope.pane_ids) || scope.pane_ids.length!==1 || scope.pane_ids[0]!==pane)throw new Error('pane_mismatch');
 const panel=ui.browser.$(`[data-testid="terminal-panel"]:has(textarea[data-pane-id="${pane}"])`);
 const tab=await panel.getAttribute('data-tab-id');
 if(typeof tab!=='string'||!/^[a-f0-9-]{36}$/.test(tab)||scope.tab_id!==tab||(await panel.$$('textarea[data-pane-id]')).length!==1) throw new Error('pane_mismatch');
 return {panel,tab};
}
// 这些码仅在 Rust 对真实 PTY writer/进程起始时间前后都复验成功后返回。
// 冷档清退从未向这些隔离实例派发键，不以 composer 布局作为关窗条件。
const boundResults=new Set(['ready','idle_mismatch','input_anchor_missing','input_cursor_after_anchor','input_unknown','input_nonempty','dialog_present','waiting_unknown','busy_unknown']);
const retryBindings=new Set(['pty_before_unavailable','instance_before_unavailable','history_unavailable','grid_unavailable','instance_after_unavailable','pty_after_unavailable','history_changed','probe_unavailable']);
export async function verifyOriginalBinding({sample,extra,now,sleep,signal,timeoutMs=5000,maxPolls=8}) {
 const start=now();let reason='probe_unavailable';
 for(let i=0;i<maxPolls;i++) {
  if(signal?.aborted||now()-start>=timeoutMs)break;
  const result=await bounded(sample,Math.max(1,timeoutMs-(now()-start))).catch((error)=>
   error?.message==='read_only_failed'&&error?.probeStage==='webdriver_return'?'probe_unavailable':null);
  if(signal?.aborted||now()-start>timeoutMs)break;
  if(boundResults.has(result)) {
   if(extra!==undefined) {
    if(typeof extra!=='function'||signal?.aborted||now()-start>=timeoutMs)return {ok:false,reason:'launch_binding_changed'};
    const same=await bounded(extra,Math.max(1,timeoutMs-(now()-start))).catch(()=>false);
    if(same!==true||signal?.aborted||now()-start>timeoutMs)return {ok:false,reason:'launch_binding_changed'};
   }
   return {ok:true,reason:result};
  }
  if(!retryBindings.has(result))return {ok:false,reason:['gate_rejected','binding_changed'].includes(result)?result:'probe_unavailable'};
  reason=result;
  await sleep();
 }
 return {ok:false,reason};
}
const sampleBinding=(id)=>readOnly.composerDiagnostic(id.pane_id,id.agent_id,id.generation,id.session_id);
async function exactAgent(id) {
 return boundResults.has(await sampleBinding(id).catch(()=>null));
}
async function closeExact(ctx,id,onFailure,extra) {
 let panel,confirmId;
 let openStage='open_target',bindingReason=null;
 const check=async(target)=>{
  const result=await verifyOriginalBinding({sample:()=>sampleBinding(target),extra:extra?()=>extra(target):undefined,now:clock,
   sleep:()=>new Promise((resolve)=>setTimeout(resolve,100)),signal:ctx.signal});
  bindingReason=result.ok?null:result.reason;
  return result.ok;
 };
 return retireGuarded({guard:ctx.g2PaneGuard,identity:id,check,
  onFailure:(stage)=>onFailure?.(stage==='open'?openStage:stage,bindingReason),
  // TabStrip 只让激活/悬停的 tab 关闭按钮接收鼠标事件。
  activate:async()=>{await selectWorkspace(ctx,id.pane_id);return await activePaneId()===id.pane_id;},
  open:async(_target,owns)=>{
   openStage='open_preexisting_dialog';
   if(await ui.visible(ui.browser.$('[data-testid="confirm-dialog"]')))return null;
   openStage='open_target';
   const found=await panelFor(id.pane_id);
   if(!(await readOnly.paneIds()).some((pane)=>pane!==id.pane_id)||await activePaneId()!==id.pane_id||ctx.signal?.aborted||!owns())return null;
   panel=found.panel;
   openStage='open_dispatch';
   // 用精确 DOM 按钮触发正常确认流程，避免滚动/hover 将点击落到相邻 tab。
   const clicked=await ui.browser.$(`[data-tab-close="${found.tab}"]`).execute((button,tab)=>{
    const active=button.closest('.tab-strip-tab--active');
    if(button.tagName!=='BUTTON'||button.getAttribute('data-tab-close')!==tab||active?.getAttribute('data-tab-id')!==tab||document.querySelector('[data-testid="confirm-dialog"]'))return false;
    button.click();
    return true;
   },found.tab);
   if(clicked!==true)return null;
   openStage='open_confirm_dialog';
   confirmId=await ui.waitForStep(()=>ui.browser.execute(closeDialogAction,null,null),{signal:ctx.signal,timeout:10000,code:'g2-close-dialog-id'});
   return {tab:found.tab};
  },
  checkScope:async(target,opened)=>{
   const first=await panelFor(target.pane_id);if(first.tab!==opened.tab||!await check(target)||ctx.signal?.aborted)return false;
   const latest=await panelFor(target.pane_id);if(latest.tab!==opened.tab||await ui.browser.execute(closeDialogAction,null,null)!==confirmId)return false;
   if(extra&&(ctx.signal?.aborted||!await extra(target)||ctx.signal?.aborted)){bindingReason='launch_binding_changed';return false;}
   return true;
  },
  cancel:()=>ui.browser.execute(closeDialogAction,confirmId,'cancel'),
  confirm:async()=>{if(ctx.signal?.aborted||await ui.browser.execute(closeDialogAction,confirmId,'ok')!==true)throw new Error('scope_changed');},
  gone:()=>ui.waitForStep(async()=>!(await panel.isExisting()) && await readOnly.paneTabScope(id.pane_id)===null,{signal:ctx.signal,timeout:15000,code:'g2-slow-closed'}).then(()=>true),
 });
}
async function selectWorkspace(ctx,pane) {
 const {tab}=await panelFor(pane);await ui.browser.$(`.tab-strip-tab[data-tab-id="${tab}"]`).click();
 await ui.waitForStep(async()=>await activePaneId()===pane,{signal:ctx.signal,timeout:10000,code:'g2-slow-workspace'});
}
async function knownPanes() {
 const ids=await readOnly.paneIds();
 if(!Array.isArray(ids))throw new Error('pane_mismatch');
 return new Set(ids);
}

async function identifySample(pane,agent) {
 const os=await readOnly.agentRuntimeInstance(pane).catch(()=>null);
 if(os?.tab_id!==pane||os.agent_id!==agent||!os.generation)return null;
 const frame=await readOnly.observationFeed().catch(()=>null);
 const entries=frame?.gap===false&&frame?.initialized===true&&Array.isArray(frame.instances)?frame.instances.filter((x)=>x.pane_id===pane&&x.agent_id===agent&&x.generation===os.generation&&typeof x.session_id==='string'&&x.session_id):[];
 if(entries.length!==1)return null;
 return {pane_id:pane,agent_id:agent,generation:os.generation,session_id:entries[0].session_id};
}
export async function runG2SlowStart(ctx) {
 if(typeof ctx.runId!=='string'||!/^[a-f0-9]{12}$/.test(ctx.runId))throw new Error('verify_g2_run_invalid');
 if(!ctx.g2PaneGuard)throw new Error('verify_g2_guard_missing');
 const batch=parseColdBatch(process.env);
 const deadline=AbortSignal.timeout(coldBatchTimeoutMs(batch));
 ctx={...ctx,signal:ctx.signal?AbortSignal.any([ctx.signal,deadline]):deadline};
 const groups=Object.entries(versions).map(([agent,version])=>({platform:'macos-arm64',agent,version,capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'}));
 const evidence_file=g2EvidencePath(ctx,'slow-cold-attempts');
 const safety_evidence_file=g2EvidencePath(ctx,'slow-cold-safety');
 const record=createSlowRecorder({path:evidence_file,groups,batch,contracts:G2_CONTRACTS});
 const recordWitness=createSafetyWitnessRecorder({path:safety_evidence_file,contracts:G2_CONTRACTS});
 const rows=[],blocked=[];let serial=0,positiveStarted=0;
 const positiveSlots=()=>({planned:batch.size,started:positiveStarted,not_started:batch.size-positiveStarted});
 const postTeardownResult=(fields)=>{
  const summary=fields.summary??summarizeG2({groups,attempts:rows.map((r)=>r.attempt)});
  return {
   ok:false,
   scope:'post_teardown_cold_only',
   concurrent_during_cold:false,
   frozen_contract_eligible:false,
   frozen_contract_reason:'original_eight_exited_before_cold',
   frozen_contract_verdict:frozenSlowColdVerdict({concurrent_during_cold:false,summary}),
   ...fields,
   summary,
  };
 };
 const add=(result,source,verified)=>{const row={attempt:result.attempt,reason:result.reason,...(result.safety_witness!==undefined?{safety_witness:result.safety_witness}:{})};record(row,source,verified,result.certification??null);rows.push(row);};
 // 应用必须先经 isolated 身份闸返回真实 watcher 快照，才允许任何 UI 写入或关闭。
 const workspace=await prepareIsolatedWorkspace({
  probe:()=>ui.waitForStep(async()=>{const v=await readOnly.watcherGear().catch(()=>null);return isIsolatedWatcherProof(v)?v:null;},{signal:ctx.signal,timeout:15000,interval:500,code:'g2-slow-isolated'}).catch(()=>null),
  prepare:()=>createWorkspaceShell({
   list:readOnly.paneIds,scope:readOnly.paneTabScope,active:activePaneId,
   open:()=>ui.clickTestId('tab-strip-new',{signal:ctx.signal,timeout:30000}),
   waitNew:(known)=>ui.waitForStep(async()=>newUniquePane(await readOnly.paneIds(),known,await activePaneId()),{signal:ctx.signal,timeout:30000,code:'g2-slow-new-shell'}),
   shell:(pane)=>ui.waitForStep(()=>readOnly.workspaceShellIdle(pane).catch(()=>null),{signal:ctx.signal,timeout:30000,code:'g2-slow-shell-idle'}),
   cwd:(pane)=>ui.waitForStep(async()=>await paneCwd(pane)===`${ctx.runHome}/work`?`${ctx.runHome}/work`:null,{signal:ctx.signal,timeout:30000,code:'g2-slow-shell-cwd'}),
   target:`${ctx.runHome}/work`,
  }),
 });
 if(!workspace)return postTeardownResult({evidence_file,groups,rows,positive_slots:positiveSlots(),blocked:[{reason:'isolated_identity_unproven'}],summary:summarizeG2({groups,attempts:[]})});
 // 重新独立核验冻结的八实例；不满足即零关闭。
 const catalog=(await readOnly.agentsList())?.agents??[];
 const actualVersions=Object.fromEntries(Object.keys(versions).map((id)=>[id,catalog.find((a)=>a.id===id)?.version]));
 const agents=(await running.list()).filter((a)=>Object.hasOwn(versions,a.agentId)&&!a.origin);
 const available=(pane)=>ctx.g2PaneGuard.available(pane);
 const originals=await ui.waitForStep(()=>captureOriginals({agents,versions:actualVersions,cwd:`${ctx.runHome}/work`,identity:readOnly.agentRuntimeInstance,read:readOnly.observationFeed,paneCwd,sessionReady:readOnly.paneSessionReady,available,bound:exactAgent}),{signal:ctx.signal,timeout:120000,interval:1000,code:'g2-slow-originals'}).catch(()=>null);
 if(!originals) return postTeardownResult({evidence_file,groups,rows,positive_slots:positiveSlots(),blocked:[{reason:'original_identity_unproven'}],summary:summarizeG2({groups,attempts:[]})});
 const shell=()=>readOnly.workspaceShellIdle(workspace);
 if(!(await shell().catch(()=>null))||!originals.every((id)=>available(id.pane_id))) return postTeardownResult({evidence_file,groups,rows,positive_slots:positiveSlots(),blocked:[{reason:'workspace_unproven'}],summary:summarizeG2({groups,attempts:[]})});
 record.setup(originals,clock());
 for(const original of originals) {
  let close_stage=null,close_detail=null;
  if(!await closeExact(ctx,original,(stage,detail)=>{close_stage=stage;close_detail=detail;})) return postTeardownResult({evidence_file,groups,rows,positive_slots:positiveSlots(),blocked:[{agent_id:original.agent_id,reason:'original_close_unproven',close_stage,close_detail}],summary:summarizeG2({groups,attempts:[]})});
  record.closed(original,clock());
 }
 record.teardown(clock());
 let notBefore=clock()+60000;
 const sleep=()=>new Promise((resolve)=>setTimeout(resolve,500));
 const known=await knownPanes();
 for(const entry of originals)known.add(entry.pane_id);
 groupsLoop:for(const [index,group] of groups.entries()) {
  if(group.agent!==batch.agent)continue;
  let valid=0,negativeRecorded=false;
  for(let i=0;i<batch.size;i++) {
   const attemptId='sc-'+ctx.runId+'-'+(++serial),instance='cold-'+ctx.runId+'-'+(index+1)+'-'+(i+1);
   record.begin({id:attemptId,instance,group},'menu_settlement_and_os_identity');
   positiveStarted++;
   const slow=await waitSlowGear({now:clock,sleep,gear:readOnly.watcherGear,shell,notBefore,timeoutMs:150000,signal:ctx.signal});
   if(!slow.ok){add({attempt:unknownAttempt(attemptId,instance,group),reason:'gear_unproven'},'menu_settlement_and_os_identity',false);blocked.push({agent_id:group.agent,reason:'gear_unproven'});break groupsLoop;}
   if(!negativeRecorded) {
    const negativeId='sc-'+ctx.runId+'-'+(++serial),negativeInstance='negative-'+ctx.runId+'-'+(index+1);
    record.begin({id:negativeId,instance:negativeInstance,group},'workspace_shell_idle');
    const negSafety=createAttemptSafetySession({readOnly,fixtureObservations:ctx.fixtureObservations});
    let negative;
    try {
     await negSafety.begin({mode:'cold_negative',agent:group.agent,target:null,expectedAll:[],idleCheckArmed:true});
     negative=await measureColdShellNegative({id:negativeId,instance:negativeInstance,group,pane:workspace,shell,read:readOnly.slowObservationFeed,truth:readOnly.coldShellTruth,gear:readOnly.watcherGear,sourceProof:readOnly.coldNegativeProof,now:clock,sleep,signal:ctx.signal});
     const finishedNeg=await negSafety.finish({
      attemptId:negativeId,
      scenario:'cold-start',
      expected:negative.attempt.expected,
      truthWindowProven:negative.attempt.expected==='absent' && negative.certification!==null,
      uiRequired:false,
      allowedWriteClass:'none',
      expectedCliRequests:0,
      recordWitness,
     });
     negative.attempt.safety=finishedNeg.safety;
     negative.safety_witness=finishedNeg.safety_witness;
    } finally {
     await negSafety.cancel();
    }
    const gear=await readOnly.watcherGear().catch(()=>null);
    const stillSlow=isSlowGearProof(gear);
    add(negative,'workspace_shell_idle',stillSlow||negative.certification!==null);
    if(!stillSlow) {
     add({attempt:unknownAttempt(attemptId,instance,group),reason:'gear_unproven'},'menu_settlement_and_os_identity',false);
     blocked.push({agent_id:group.agent,reason:'gear_unproven'});
     break groupsLoop;
    }
    negativeRecorded=true;
   }
   await selectWorkspace(ctx,workspace);
   const logCursor=primeLaunchCursor(join(ctx.runHome,'.kaya','logs'));
   // 此游标仅为该次新 pane 查找一次票；严格来源和清理共享同一结果。
   let launchPane=null;
   const getLaunchReceipt=cachedLaunchReceipt(()=>launchPane?ui.waitForStep(()=>readLaunchReceipt(join(ctx.runHome,'.kaya','logs'),logCursor,launchPane,group.agent),{signal:ctx.signal,timeout:4000,interval:100,code:'g2-slow-launch-receipt'}).catch(()=>null):null);
   const launchReceipt=async(id)=>{
    if(!id||id.agent_id!==group.agent||!cleanupToken(id.pane_id))return null;
    if(!launchPane)launchPane=id.pane_id;
    if(launchPane!==id.pane_id)return null;
    const receipt=await getLaunchReceipt();
    return receipt&&await readOnly.launchReceipt(id.pane_id,id.agent_id,id.generation,id.session_id,receipt.attempt_id)?{matched:true,attempt_id:receipt.attempt_id}:null;
   };
   const posSafety=createAttemptSafetySession({readOnly,fixtureObservations:ctx.fixtureObservations});
   let result;
   try {
    await posSafety.begin({mode:'cold_positive',agent:group.agent,target:null,expectedAll:[],idleCheckArmed:true});
    result=await measureSlowPositive({id:attemptId,instance,group,notBefore,workspaceSession:slow.session_id,now:clock,gear:readOnly.watcherGear,shell,signal:ctx.signal,
     discover:async()=>{
      const {tab}=await panelFor(workspace);
      if(ctx.signal?.aborted||await activePaneId()!==workspace||await ui.browser.execute(coldLaunchMenuAction,tab,group.agent,'open')!==true)throw new Error('launch_menu_scope_unproven');
      const ready=await ui.waitForStep(()=>ui.browser.execute(coldLaunchMenuAction,tab,group.agent,'ready'),{signal:ctx.signal,timeout:60000,code:'g2-cold-launch-item'}).catch(()=>false);
      if(ready!==true)throw new Error('launch_item_unavailable');
      const current=await readOnly.paneIds();
      if(!Array.isArray(current)||current.some((pane)=>!known.has(pane)))throw new Error('launch_pane_unproven');
      return async()=>{
       if(ctx.signal?.aborted||await ui.browser.execute(coldLaunchMenuAction,tab,group.agent,'launch')!==true) {
        console.log(`[dev-verify] g2_slow_diagnostic agent=${group.agent} reason=launch_click_scope_changed`);
        throw new Error('launch_click_scope_changed');
       }
      };
     },
     pane:async()=>newUniquePane(await readOnly.paneIds(),known,await activePaneId()),
     settlement:async(p)=>{const el=ui.browser.$(`[data-testid="terminal-panel"]:has(textarea[data-pane-id="${p}"]) [data-testid="agent-launch-phase"]`);return await ui.visible(el)&&await el.getAttribute('data-phase')==='observed';},
     identity:readOnly.agentRuntimeInstance,read:readOnly.slowObservationFeed,sleep,
     launchReceipt,
     // 同一不可变首帧的结构性拒因不会因重试而修复。
     sourceProof:async(id,frame,baseline)=>{
      let last=null;
      const found=await ui.waitForStep(async()=>{
       last=await readOnly.slowDiscoveryDiagnostic(id.pane_id,id.agent_id,id.generation,id.session_id,frame.epoch,frame.revision,baseline.epoch,baseline.revision).catch(()=>null);
       return last&&!retryableSlowSourceReason(last.reason)?last:null;
      },{signal:ctx.signal,timeout:4000,interval:100,code:'g2-slow-source-proof'}).catch(()=>null);
      return found??last;
     },
     onDiagnostic:(reason)=>console.log(`[dev-verify] g2_slow_diagnostic agent=${group.agent} reason=${reason}`),
     onTiming:(timing)=>console.log(`[dev-verify] g2_slow_timing agent=${group.agent} attempt=${i+1} timing=${JSON.stringify(timing)}`),
    });
    const discovered=result.certification?.identity??result.verifiedLaunch?.identity??null;
    const finishedPos=await posSafety.finish({
     attemptId,
     scenario:'cold-start',
     expected:result.attempt.expected,
     truthWindowProven:result.attempt.expected==='present' && result.slow_verified===true,
     uiRequired:false,
     allowedWriteClass:'agent_launch',
     expectedCliRequests:0,
     discoveredTarget:discovered?{pane_id:discovered.pane_id,agent_id:discovered.agent_id,generation:discovered.generation,session_id:discovered.session_id}:null,
     recordWitness,
    });
    result.attempt.safety=finishedPos.safety;
    result.safety_witness=finishedPos.safety_witness;
   } finally {
    await posSafety.cancel();
   }
   add(result,'menu_settlement_and_os_identity',result.slow_verified);
   if(result.attempt.expected==='present'&&result.attempt.observed==='present')valid++;
   console.log(`[dev-verify] g2_slow_cold agent=${group.agent} attempt=${i+1} matched=${valid} reason=${result.reason}`);
   if(!result.slow_verified){blocked.push({agent_id:group.agent,reason:result.reason,detail:result.preflightFailure});break groupsLoop;}
   if(!result.clicked||!result.pane||known.has(result.pane)){blocked.push({agent_id:group.agent,reason:'sample_identity_unproven'});break groupsLoop;}
   const priorKnown=new Set(known);known.add(result.pane);
   let close_stage=null,close_detail=null;
   const failed=(stage,detail=null)=>{if(close_stage===null){close_stage=stage;close_detail=detail;}};
   let cleanup=result.certification,current,extra;
   if(cleanup) {
    // 已匹配来源的既有路径保持原样。
    current=()=>ui.waitForStep(()=>identifySample(result.pane,group.agent),{signal:ctx.signal,timeout:30000,interval:500,code:'g2-slow-sample-identity'}).catch(()=>null);
   } else {
    if(!launchPane)launchPane=result.pane;
    if(launchPane!==result.pane){blocked.push({agent_id:group.agent,reason:'sample_close_unproven',close_stage:'cleanup_scope_invalid',close_detail:null});break groupsLoop;}
    const readBinding=(...args)=>typeof readOnly.launchCleanupBinding==='function'?readOnly.launchCleanupBinding(...args):null;
    const recovered=await recoverLaunchCleanup({pane:result.pane,agent:group.agent,known:priorKnown,
     expectedGeneration:result.launchGeneration??result.verifiedLaunch?.identity.generation,
     expectedSession:result.verifiedLaunch?.identity.session_id,
     readIdentity:readOnly.agentRuntimeInstance,readReceipt:getLaunchReceipt,readBinding});
    if(!recovered.proof){blocked.push({agent_id:group.agent,reason:'sample_close_unproven',close_stage:recovered.stage,close_detail:null});break groupsLoop;}
    cleanup=recovered.proof;
    extra=()=>verifyLaunchCleanupBinding({proof:cleanup,readBinding});
    current=async()=>await extra()?cleanup.identity:null;
   }
   const closed=await closeCertifiedSample({certification:cleanup,current,onFailure:failed,
    close:async(sample)=>{
     const ready=!!await ui.waitForStep(()=>exactAgent(sample),{signal:ctx.signal,timeout:30000,interval:500,code:'g2-slow-sample-ready'}).catch(()=>false);
     if(!ready){failed('cleanup_sample_binding');return false;}
     return await closeExact(ctx,sample,failed,extra);
    },
   });
   if(!closed){blocked.push({agent_id:group.agent,reason:'sample_close_unproven',close_stage:close_stage??'cleanup_close_unproven',close_detail});break groupsLoop;}
   const closedAt=clock();record.sampleClosed(result.attempt.id,closedAt);notBefore=closedAt+60000;
  }
 }
 return postTeardownResult({batch,evidence_file,safety_evidence_file,groups,rows,positive_slots:positiveSlots(),blocked,summary:summarizeG2({groups,attempts:rows.map((r)=>r.attempt)})});
}
