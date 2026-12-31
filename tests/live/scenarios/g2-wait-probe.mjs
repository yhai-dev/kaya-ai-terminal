// 独立提示真值先决探针，不计算 G2 观察延迟，不以投影证明提示。
import {runGuardedPane, guardedChunk, guardedKey} from './g2-probe-pane.mjs';
import {readFrameBounded} from './g2-capture.mjs';
import {interpretWaitCheckpoint} from './g2-wait-checkpoint.mjs';
import {matchesNativeWaitAnchor} from './g2-native-wait-flow.mjs';
import {g2EvidencePath, G2_CONTRACTS} from './g2-evidence-paths.mjs';
import {FOCUS_FAILURES, verifyKimiFocusChallenge, cancelKimiWait} from './g2-kimi-wait-interaction.mjs';
const safe=(fn)=>readFrameBounded(fn,5000);
const time=(n)=>Number.isSafeInteger(n)&&n>=0;
const SCHEMA_REASONS=new Set(['definitions_missing','definitions_duplicate','schema_invalid','schema_budget','schema_or_parameter_invalid','parameter_mismatch','schema_type_unsupported','keyword_schema','keyword_defs','keyword_ref','keyword_any_of','keyword_pattern','keyword_other']);
const PROMPT_REJECTIONS=new Set(['gate_rejected','probe_unavailable','binding_changed','nonce_missing','nonce_ambiguous','heading_missing','heading_ambiguous','composer_in_view','command_unproven','option_missing','option_ambiguous','focus_unproven','caret_unproven','hidden_panel_unproven','hidden_header_unproven','hidden_options_unproven','hidden_help_unproven','hidden_boundary_unproven','hidden_bottom_missing','hidden_bottom_shape_unproven','hidden_trailing_visible','help_unproven']);
const validGeometry=(value)=>value&&Object.keys(value).sort().join(',')==='cols,rows'&&[value.cols,value.rows].every(n=>Number.isInteger(n)&&n>0&&n<=65535);
// 仅采样原始提示形状；未证明 CLI 交互活性，必须封存。
export function runGuardedWaitProbe(options) {
 return runGuardedPane({...options,restoration:'cancelled_recovered',restoreProof:()=>false});
}

export async function measureWaitProbe({kind,protocol,ready,verify,permissionReady=async()=>false,arm,type,draft,submit,releaseTool,waitReceipt,prompt,promptReason,promptGeometry,checkpoint,observePrompt,challenge,cancel,finishTool,now,clear}) {
 let result={status:'not_ready',prompt_truth_ms:null},armed=false,shapeMs=null,screenCheckpoint=null,schemaDialect=null,focusedByHiddenPanel=false;
 let interaction=null,cancellation=null,toolWindow=null;
 const record=(status,shape)=>({status,prompt_truth_ms:null,...(screenCheckpoint?{screen_shape_checkpoint:screenCheckpoint}:{}),...(schemaDialect?{schema_dialect:schemaDialect}:{}),...(shape!==null?{prompt_shape_ms:shape}:{}),...(shape!==null&&focusedByHiddenPanel?{prompt_focus:'hidden_panel'}:{}),...(interaction?{interaction}:{}),...(cancellation?{cancellation}:{}),...(toolWindow?{tool_window:toolWindow}:{})});
 let toolRelease=null,toolSent=null;
 async function probe() {
  if (!['input','permission'].includes(kind)||!await safe(ready)||!await safe(verify)||(kind==='permission'&&!await safe(permissionReady)))return result;
  armed=true;const id=arm();
  if(typeof id!=='string'||!/^control-[1-9]\d*$/.test(id))return {status:'receipt_unproven',prompt_truth_ms:null};
  await type();
  if(!await safe(verify)||!await safe(draft)||!await safe(verify))return {status:'draft_unproven',prompt_truth_ms:null};
  await submit();
  if (releaseTool) {
   toolRelease=await releaseTool(id);
   if (!toolRelease || !time(toolRelease.lease_ready_ms) || !time(toolRelease.tool_released_ms) ||
       toolRelease.tool_released_ms<toolRelease.lease_ready_ms) return {status:'tool_release_unproven',prompt_truth_ms:null};
  }
  const receipt=await waitReceipt(id);
  if(receipt==null)return {status:'receipt_missing',prompt_truth_ms:null};
  if(receipt?.id!==id||receipt.protocol!==protocol||receipt.mode!=='tool'||!time(receipt.truth_ms))return {status:'receipt_unproven',prompt_truth_ms:null};
  if(receipt.outcome==='schema_rejected')return {status:'receipt_schema_rejected',prompt_truth_ms:null,...(SCHEMA_REASONS.has(receipt.schema_reason)?{schema_reason:receipt.schema_reason}:{})};
  if(receipt.outcome!=='sent'||(toolRelease&&receipt.truth_ms<toolRelease.tool_released_ms))return {status:'receipt_unproven',prompt_truth_ms:null};
  if (toolRelease) toolSent=receipt.truth_ms;
  if(kind==='input'&&protocol==='chat_completions'&&receipt.schema_dialect==='draft7_root')schemaDialect='draft7_root';
  if(!await safe(verify))return record('prompt_unproven',null);
  const matched=await safe(prompt);
  const geometry=promptGeometry?.();
  const geometryEvidence=validGeometry(geometry)?{prompt_geometry:geometry}:{};
  if(!matched) {
   const reason=promptReason?.();
   const failure=record('prompt_unproven',null);
   return {...failure,...geometryEvidence,...(PROMPT_REJECTIONS.has(reason)?{prompt_reason:reason}:{})};
  }
  const shape=now();
  if(!time(shape)||shape<receipt.truth_ms)return record('clock_invalid',null);
  shapeMs=shape;
  focusedByHiddenPanel=kind==='input'&&protocol==='chat_completions'&&promptReason?.()==='matched_hidden_panel';
  if (typeof challenge==='function' && kind==='input' && protocol==='chat_completions') {
   let failure;
   interaction=await challenge(id,shape,(reason)=>{if(FOCUS_FAILURES.includes(reason))failure=reason;});
   if (!interaction) return {...record('interaction_unproven',shape),...geometryEvidence,...(failure?{interaction_failure:failure}:{})};
  }
  if(typeof checkpoint==='function') {
   // 观察检查点必须晚于本次已确认的形态或交互上界。
   try { screenCheckpoint=await checkpoint(interaction?.restored_ms ?? shape); } catch { screenCheckpoint=null; }
  }
  if(typeof observePrompt==='function')try {await safe(observePrompt);} catch { /* 未证只作诊断 */ }
  if (interaction && typeof cancel==='function') cancellation=await cancel(id);
  return {...record(interaction?'focus_transition_observed':'prompt_read_only',shape),...geometryEvidence};
 }
 try {result=await probe();} catch {result=record('probe_failed',shapeMs);}
 finally {
  if (armed && finishTool) {
   const ended=await Promise.resolve().then(()=>finishTool()).catch(()=>null);
   if (toolSent!==null) {
    const last=Math.max(toolSent,shapeMs??0,screenCheckpoint?.observed_by_ms??0,interaction?.restored_ms??0,cancellation?.response_ms??0);
    if (!time(ended)||ended<last) result=record('tool_window_unproven',shapeMs);
    else {
     toolWindow={lease_ready_ms:toolRelease.lease_ready_ms,tool_released_ms:toolRelease.tool_released_ms,tool_sent_ms:toolSent,lease_finished_ms:ended};
     result={...result,tool_window:toolWindow};
    }
   }
  }
  if(armed)try{clear();}catch{result=record('cleanup_failed',shapeMs);}
 }
 return result;
}

import {randomBytes,createHash} from 'node:crypto';
import {join} from 'node:path';
import {readFileSync,writeFileSync,appendFileSync} from 'node:fs';
import {activePaneId,beginKimiWaitLease,finishKimiWaitLease,readOnly,running,ui,verifyKimiWaitKey} from '../webdriver-page.mjs';
import {chooseG2Candidate} from './g2-sample.mjs';
import {discardOwnedControls} from './g2-control-scope.mjs';
import {primeWriteLogCursor,readTerminalWriteState,waitTerminalWriteSettled} from './terminal-write-log.mjs';
const clock=()=>Number(process.hrtime.bigint()/1_000_000n);
const same=(frame,id)=>frame?.gap===false&&frame.initialized===true&&Array.isArray(frame.instances)&&frame.instances.filter((row)=>['pane_id','session_id','generation','agent_id'].every((k)=>row[k]===id[k])).length===1;
const versions={'kimi-code':'2.8.1',codex:'0.172.0','claude-code':'2.1.319',opencode:'1.19.5'};
const statuses=new Set(['not_ready','receipt_unproven','receipt_missing','receipt_schema_rejected','draft_unproven','prompt_unproven','prompt_read_only','interaction_unproven','focus_transition_observed','clock_invalid','probe_failed','cleanup_failed','permission_mode_unproven','prompt_shape_unproven','not_run_after_failure','tool_release_unproven','tool_window_unproven']);
const visibleShapeStatuses=['prompt_read_only','interaction_unproven','focus_transition_observed'];
const WAIT_ROW_KEYS=new Set(['agent_id','version','scenario','status','prompt_truth_ms','prompt_shape_ms','prompt_focus','prompt_reason','prompt_geometry','schema_reason','schema_dialect','screen_shape_checkpoint','interaction','interaction_failure','cancellation','tool_window']);
function validInteraction(row) {
 const {status,interaction,cancellation,prompt_shape_ms:shape}=row;
 const isInteractionStatus=status==='focus_transition_observed'||status==='interaction_unproven';
 if (!isInteractionStatus && interaction===undefined && cancellation===undefined) return true;
 if (row.agent_id!=='kimi-code'||row.scenario!=='input-wait'||!time(shape)) return false;
 if (interaction===undefined) return status==='interaction_unproven'&&cancellation===undefined;
 if (!interaction || Object.keys(interaction).sort().join(',')!=='restored_ms,second_ms'||
     !time(interaction.second_ms)||!time(interaction.restored_ms)||interaction.second_ms<=shape||interaction.restored_ms<=interaction.second_ms||
     !['focus_transition_observed','probe_failed','cleanup_failed','tool_window_unproven'].includes(status)) return false;
 return cancellation===undefined||(cancellation&&Object.keys(cancellation).sort().join(',')==='response_ms,write_ms'&&
   time(cancellation.write_ms)&&time(cancellation.response_ms)&&cancellation.write_ms>=interaction.restored_ms&&cancellation.response_ms>cancellation.write_ms);
}
function validToolWindow(row) {
 const window=row.tool_window;
 if (window===undefined) return true;
 if (!window||row.agent_id!=='kimi-code'||row.scenario!=='input-wait'||row.status==='tool_window_unproven'||
     Object.keys(window).sort().join(',')!=='lease_finished_ms,lease_ready_ms,tool_released_ms,tool_sent_ms') return false;
 const bounds=[window.lease_ready_ms,window.tool_released_ms,window.tool_sent_ms,window.lease_finished_ms];
 const last=Math.max(row.prompt_shape_ms??0,row.interaction?.restored_ms??0,row.cancellation?.response_ms??0,row.screen_shape_checkpoint?.observed_by_ms??0);
 return bounds.every((value,i)=>time(value)&&(i===0||value>=bounds[i-1]))&&
   (row.prompt_shape_ms===undefined||row.prompt_shape_ms>=window.tool_sent_ms)&&window.lease_finished_ms>=last;
}
function validShapeCheckpoint(v,shape) {
 if(!v||Object.keys(v).sort().join(',')!=='epoch,observed_by_ms,raw_wait,revision,screen_capture_lower_bound_ms,screen_waiting_input'||v.raw_wait!==true||!['waiting_input','unknown'].includes(v.screen_waiting_input)||!time(shape)||!time(v.screen_capture_lower_bound_ms)||v.screen_capture_lower_bound_ms<=shape||!time(v.observed_by_ms)||v.observed_by_ms<v.screen_capture_lower_bound_ms||typeof v.epoch!=='string'||!/^[A-Za-z0-9_.:-]{1,128}$/.test(v.epoch)||typeof v.revision!=='string'||!/^(0|[1-9]\d{0,19})$/.test(v.revision))return false;
 return BigInt(v.revision)<=18446744073709551615n;
}
export function createWaitRecorder(path) {
 if(G2_CONTRACTS.some(({path:contract,sha256})=>createHash('sha256').update(readFileSync(contract)).digest('hex')!==sha256))throw new Error('g2_contract_invalid');
 writeFileSync(path,`${JSON.stringify({type:'g2_wait_prompt_probe',contract_sha256:G2_CONTRACTS.map(({sha256})=>sha256),scope:'truth_prerequisite_only'})}\n`,{flag:'wx',mode:0o600});
 return (row)=>{
  if(!row||Object.keys(row).some(k=>!WAIT_ROW_KEYS.has(k))||!statuses.has(row.status)||!Object.hasOwn(versions,row.agent_id)||!['input-wait','permission-wait'].includes(row.scenario)||row.version!==versions[row.agent_id]||row.prompt_truth_ms!==null||
     (row.schema_reason!==undefined&&(row.status!=='receipt_schema_rejected'||!SCHEMA_REASONS.has(row.schema_reason)))||
     (row.prompt_reason!==undefined&&(row.status!=='prompt_unproven'||!PROMPT_REJECTIONS.has(row.prompt_reason)))||
     (row.prompt_geometry!==undefined&&(![...visibleShapeStatuses,'prompt_unproven'].includes(row.status)||!validGeometry(row.prompt_geometry)))||
     (row.prompt_focus!==undefined&&(row.prompt_focus!=='hidden_panel'||row.agent_id!=='kimi-code'||row.scenario!=='input-wait'||!time(row.prompt_shape_ms)))||
     (row.prompt_shape_ms!==undefined&&(!time(row.prompt_shape_ms)||![...visibleShapeStatuses,'probe_failed','cleanup_failed','tool_window_unproven'].includes(row.status)))||
     (visibleShapeStatuses.includes(row.status)&&!time(row.prompt_shape_ms))||!validInteraction(row)||!validToolWindow(row)||
     (row.interaction_failure!==undefined&&(row.status!=='interaction_unproven'||!FOCUS_FAILURES.includes(row.interaction_failure)))||
     (row.screen_shape_checkpoint!==undefined&&!validShapeCheckpoint(row.screen_shape_checkpoint,row.interaction?.restored_ms ?? row.prompt_shape_ms))||
     (row.schema_dialect!==undefined&&(row.schema_dialect!=='draft7_root'||row.agent_id!=='kimi-code'||row.scenario!=='input-wait'||![...visibleShapeStatuses,'prompt_unproven','clock_invalid','probe_failed','cleanup_failed','tool_window_unproven'].includes(row.status))))throw new Error('g2_record_invalid');
  appendFileSync(path,`${JSON.stringify(row)}\n`,{mode:0o600});
 };
}

export async function prepareWaitTerminalView(controls, signal) {
 const read=()=>controls.browser.execute(()=>{
  const buttons=Array.from(document.querySelectorAll('.workspace-views button'));
  if(buttons.length!==3)return null;
  const pressed=buttons.map(button=>button.getAttribute('aria-pressed'));
  const selected=pressed.indexOf('true');
  return selected!==-1 && pressed.lastIndexOf('true')===selected && pressed.every(value=>value==='true'||value==='false')?selected:null;
 });
 const previous=await read();
 if(![0,1,2].includes(previous))throw new Error('g2_wait_layout_unproven');
 const select=async(index)=>{
  if(await read()!==index)await controls.browser.$(`.workspace-views button:nth-child(${index+1})`).click();
  await controls.waitForStep(async()=>await read()===index,{signal,timeout:5000,code:'g2-wait-layout'});
 };
 // 固定三态按钮的第三项是终端布局。Kimi 会按宽度截断问答帮助行。
 try {await select(2);} catch(error) {await select(previous).catch(()=>{});throw error;}
 return ()=>select(previous);
}

// Window Rect 的回读只验证本次隔离窗口的实际尺寸。终端网格另由 Rust 同帧返回。
function validRect(rect) {
 return !!rect&&[rect.x,rect.y,rect.width,rect.height].every(Number.isSafeInteger)&&rect.width>0&&rect.height>0;
}
export async function prepareWaitWindow(browser) {
 const original=await Promise.resolve().then(()=>browser.getWindowRect()).catch(()=>null);
 if(!validRect(original)||typeof browser.setWindowRect!=='function')return {evidence:null,restore:async()=>{}};
 const sameRect=(current)=>validRect(current)&&['x','y','width','height'].every(key=>current[key]===original[key]);
 const restore=async()=>{
  await browser.setWindowRect(original.x,original.y,original.width,original.height);
  if(!sameRect(await browser.getWindowRect()))throw new Error('g2_wait_window_restore_unproven');
 };
 const targetHeight=960;
 if(original.height>=targetHeight)return {evidence:{before_height:original.height,probe_height:original.height},restore:async()=>{}};
 try {
  await browser.setWindowRect(original.x,original.y,original.width,targetHeight);
  const observed=await browser.getWindowRect();
  if(!validRect(observed)||observed.width!==original.width||observed.height<original.height)throw new Error('g2_wait_window_unproven');
  return {evidence:{before_height:original.height,probe_height:observed.height},restore};
 } catch {
  await restore().catch(()=>{throw new Error('g2_wait_window_restore_unproven');});
  throw new Error('g2_wait_window_unproven');
 }
}

export async function runG2WaitProbe(ctx) {
 if(!ctx.g2PaneGuard || typeof ctx.g2PaneGuard.available!=='function')throw new Error('verify_g2_guard_missing');
 if(typeof ctx.runId!=='string'||!/^[a-f0-9]{12}$/.test(ctx.runId))throw new Error('verify_g2_run_invalid');
 const deadline=AbortSignal.timeout(900000);ctx={...ctx,signal:ctx.signal?AbortSignal.any([ctx.signal,deadline]):deadline};
 const evidence_file=g2EvidencePath(ctx,'wait-probe'),record=createWaitRecorder(evidence_file),records=[];
 const add=(agent_id,scenario,result)=>{const row={agent_id,version:versions[agent_id],scenario,...result};record(row);records.push(row);};
 // 本机没有经过独立证实的 Always Ask 档位证据；绝不触发权限命令。
 for(const agent of Object.keys(versions))add(agent,'permission-wait',{status:'permission_mode_unproven',prompt_truth_ms:null});
 const catalog=(await readOnly.agentsList().catch(()=>null))?.agents??[];
 const candidates=(await running.list().catch(()=>[])).filter((a)=>a.agentId==='kimi-code'&&!a.origin);
 let result={status:'not_ready',prompt_truth_ms:null};
 let restoreView,windowLayout,windowRestored=null,layoutRestored=null;
 let stage='instances';
 try {
  if(candidates.length!==2 || !catalog.some((x)=>x.id==='kimi-code'&&x.version===versions['kimi-code']&&x.installed===true))throw new Error('not_ready');
  stage='terminal_layout';
  restoreView=await prepareWaitTerminalView(ui,ctx.signal);
  stage='terminal_window';
  windowLayout=await prepareWaitWindow(ui.browser);
  stage='composer';
  const select=async(pane)=>{const panel=ui.browser.$(`[data-testid="terminal-panel"]:has(textarea[data-pane-id="${pane}"])`);const tab=await panel.getAttribute('data-tab-id');if(typeof tab!=='string'||!/^[a-f0-9-]{36}$/.test(tab))throw new Error('invalid_tab');await ui.browser.$(`.tab-strip-tab[data-tab-id="${tab}"]`).click();await ui.waitForStep(async()=>await activePaneId()===pane,{signal:ctx.signal,timeout:10000,code:'g2-wait-pane'});};
  const candidate=await chooseG2Candidate(candidates,async(a)=>{if(!ctx.g2PaneGuard.available(a.paneId))return null;
   const expected=ctx.nativeWaitAnchors?.find(v=>v.pane_id===a.paneId);if(ctx.nativeWaitAnchors&&!expected)return null;
   await select(a.paneId);const os=await readOnly.agentRuntimeInstance(a.paneId);const frame=await readOnly.observationFeed();const hits=frame?.gap===false&&frame.initialized===true?frame.instances.filter((v)=>v.pane_id===a.paneId&&v.agent_id==='kimi-code'&&v.generation===os?.generation&&v.session_id):[];if(hits.length!==1||os?.agent_id!=='kimi-code'||os.tab_id!==a.paneId)return null;const identity=hits[0];
   if(expected&&!matchesNativeWaitAnchor(expected,identity,await readOnly.nativeWaitAnchor(a.paneId,'kimi-code',identity.generation,identity.session_id)))return null;
   const ready=await readOnly.composerReady(a.paneId,'kimi-code',identity.generation,identity.session_id).catch(()=>false);return {pane:a.paneId,identity,ready,expected};});
  if(!candidate?.ready)throw new Error('not_ready');
  const pane=candidate.pane;const identity=Object.freeze(Object.fromEntries(['pane_id','agent_id','session_id','generation'].map((key)=>[key,candidate.identity[key]])));await select(pane);
  const matches=(v)=>v?.tab_id===pane&&v.agent_id==='kimi-code'&&v.generation===identity.generation;
  const readWriter=()=>readOnly.nativeWaitAnchor(pane,'kimi-code',identity.generation,identity.session_id).catch(()=>null);
  const writer=ctx.kimiWaitChallenge===true?await readWriter():candidate.expected?.writer;
  if (ctx.kimiWaitChallenge===true && !writer) throw new Error('not_ready');
  const verify=async()=>(!candidate.expected||typeof ctx.nativeSetupScopeSafe==='function'&&ctx.nativeSetupScopeSafe()===true)&&await activePaneId()===pane&&matches(await readOnly.agentRuntimeInstance(pane).catch(()=>null))&&same(await readOnly.observationFeed().catch(()=>null),identity)&&(!writer||await readWriter()===writer)&&matches(await readOnly.agentRuntimeInstance(pane).catch(()=>null))&&await activePaneId()===pane;
  const ready=async()=>ctx.fixtureControl.controlsIdle()&&ctx.fixtureControl.requestsIdle()&&await readOnly.composerReady(pane,'kimi-code',identity.generation,identity.session_id);
  const marker=`g2-${randomBytes(16).toString('hex')}`,nonce=`g2w-${marker.slice(3,19)}`;
  let lastPromptReason=null,lastPromptGeometry=null,initialPrompt=null;
  const readPrompt=()=>readOnly.waitPromptGeometry(pane,'kimi-code',identity.generation,identity.session_id,'input',nonce).catch(()=>null);
  const prompt=async()=>{
   const frame=await readPrompt();
   const reason=frame?.reason;
   const matched=reason==='matched'||reason==='matched_hidden_panel';
   if(matched)initialPrompt=frame;
   if(matched||PROMPT_REJECTIONS.has(reason)){
    lastPromptReason=reason;
    lastPromptGeometry=validGeometry({rows:frame.rows,cols:frame.cols})?{rows:frame.rows,cols:frame.cols}:null;
   }
   return matched;
  };
  const logsDir=join(ctx.runHome,'.kaya','logs');
  const settled=async(write)=>{const cursor=primeWriteLogCursor(logsDir),before=readTerminalWriteState(logsDir,pane,{cursor});await write();await waitTerminalWriteSettled({logsDir,paneId:pane,before,cursor,signal:ctx.signal,timeoutMs:15000});};
  let control=null;
  if(typeof ctx.captureNativeWaitRead==='function')await ctx.captureNativeWaitRead('before',identity,verify);
  stage='prompt';
  const noRequests=()=>ctx.fixtureControl.controlsIdle()&&ctx.fixtureControl.requestsIdle();
  const run=async(keys)=>{
   let lease=null;
   const parked=(id)=>{
    const held=ctx.fixtureControl.held();
    const request=held.length===1?held[0]:null;
    return request?.control_id===id&&request.protocol==='chat_completions'&&
      /^held-[1-9]\d*$/.test(request.id)&&time(request.truth_ms)?request:null;
   };
   const releaseTool=async(id)=>{
    if (id!==control) return null;
    const held=await ui.waitForStep(()=>parked(id),{signal:ctx.signal,timeout:18000,code:'g2-wait-tool-parked'}).catch(()=>null);
    if (!held) return null;
    await keys.beforeKey();
    keys.assertOwns();
    if (ctx.signal.aborted) return null;
    const token=await beginKimiWaitLease(identity,writer,nonce);
    if (typeof token!=='string'||!/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(token)) return null;
    lease=token;
    const lease_ready_ms=clock();
    const current=parked(id);
    if (ctx.signal.aborted||!keys.owns()||current?.id!==held.id||current.truth_ms!==held.truth_ms||lease_ready_ms<held.truth_ms) return null;
    const tool_released_ms=clock();
    return ctx.fixtureControl.releaseHeld(held.id)===true?{lease_ready_ms,tool_released_ms}:null;
   };
   const finishTool=async()=>lease&&await finishKimiWaitLease(lease)===true?clock():null;
   const send=async(action,quiet)=>{
    await keys.beforeKey();
    keys.assertOwns();
    if (!lease||ctx.signal.aborted||!quiet()) return false;
    return verifyKimiWaitKey(identity,writer,nonce,action,lease);
   };
   const challenge=async(id,shapeMs,note)=>{
    if (id!==control) {note('scope');return null;}
    const ticket=ctx.fixtureControl.beginNoRequestWindow();
    if (!ticket) {note('window');return null;}
    const quiet=()=>!ctx.signal.aborted&&ctx.fixtureControl.noRequestWindowCurrent(ticket)===true;
    let response,ended;
    try {
     response=await verifyKimiFocusChallenge({initial:initialPrompt,shapeMs,now:clock,verify,quiet,onFailure:note,send:(action)=>send(action,quiet),
      readFocus:(focus)=>ui.waitForStep(async()=>{
       if (!quiet()) return null;
       const frame=await readPrompt();
       return frame?.reason==='matched_hidden_panel'&&frame.focus===focus?frame:null;
      },{signal:ctx.signal,timeout:4000,interval:250,code:'g2-wait-focus'}).catch(()=>null)});
    } finally {ended=ctx.fixtureControl.endNoRequestWindow(ticket);}
    if (ended!==true) {note('window');return null;}
    return response;
   };
   const cancel=(id)=>cancelKimiWait({now:clock,verify,
    open:()=>id===control&&ctx.fixtureControl.beginCancellationWindow(id),
    send:()=>send('cancel',()=>noRequests()&&ctx.fixtureControl.cancellationResponse(id).state==='pending'),
    receipt:()=>ui.waitForStep(()=>{
     const value=ctx.fixtureControl.cancellationResponse(id);
     return value.state==='received'||value.state==='invalid'?value:null;
    },{signal:ctx.signal,timeout:6000,interval:100,code:'g2-wait-cancel'}).catch(()=>null),
    confirm:async(truthMs)=>{
     const current=()=>{const value=ctx.fixtureControl.cancellationResponse(id);return value.state==='received'&&value.truth_ms===truthMs;};
     if (!await ui.waitForStep(()=>noRequests(),{signal:ctx.signal,timeout:3000,interval:100,code:'g2-wait-cancel-idle'}).catch(()=>false) || !current()) return false;
     const ticket=ctx.fixtureControl.beginNoRequestWindow();
     if (!ticket) return false;
     let confirmed=false,ended;
     try { confirmed=await safe(verify)===true&&current(); }
     finally { ended=ctx.fixtureControl.endNoRequestWindow(ticket); }
     return confirmed&&ended===true;
    },
   });
   return measureWaitProbe({kind:'input',protocol:'chat_completions',ready,verify,
   arm:()=>{if(!ctx.fixtureControl.controlsIdle()||!ctx.fixtureControl.requestsIdle())throw new Error('fixture_busy');return control=ctx.fixtureControl.queueControl({protocol:'chat_completions',mode:'tool',toolCase:'input-wait',toolName:'AskUserQuestion',marker,...(ctx.kimiWaitChallenge===true?{deferTool:true}:{})});},
   type:()=>settled(()=>guardedChunk(keys,pane,marker,ctx.signal)),
   draft:async()=>ctx.fixtureControl.controlPending(control)&&ctx.fixtureControl.requestsIdle()&&await readOnly.syntheticMarker(pane,'kimi-code',identity.generation,identity.session_id,marker),
   submit:async()=>{if(!ctx.fixtureControl.controlPending(control)||!ctx.fixtureControl.requestsIdle()||!await verify()||!await readOnly.syntheticMarker(pane,'kimi-code',identity.generation,identity.session_id,marker))throw new Error('scope_changed');await settled(()=>guardedKey(keys,pane,'\n',ctx.signal,async()=>ctx.fixtureControl.controlPending(control)&&ctx.fixtureControl.requestsIdle()&&await readOnly.syntheticMarker(pane,'kimi-code',identity.generation,identity.session_id,marker)&&await verify()&&ctx.fixtureControl.controlPending(control)&&ctx.fixtureControl.requestsIdle()));},
   waitReceipt:(id)=>ui.waitForStep(()=>ctx.fixtureControl.receipts().find((r)=>r.id===id)??null,{signal:ctx.signal,timeout:20000,code:'g2-wait-receipt'}).catch(()=>null),
   prompt:()=>ui.waitForStep(prompt,{signal:ctx.signal,timeout:4000,interval:250,code:'g2-wait-prompt'}).catch(()=>false),
   promptReason:()=>lastPromptReason,
   promptGeometry:()=>lastPromptGeometry,
   ...(ctx.kimiWaitChallenge===true?{releaseTool,challenge,cancel,finishTool}:{}),
   checkpoint:(truthMs)=>ui.waitForStep(async()=>{
    if(!await verify()) return null;
    const requestStartMs=clock();
    const value=await readOnly.waitCheckpoint(pane,'kimi-code',identity.generation,identity.session_id,nonce).catch(()=>null);
    const requestEndMs=clock();
    return interpretWaitCheckpoint({value,truthMs,requestStartMs,requestEndMs});
   },{signal:ctx.signal,timeout:5000,interval:250,code:'g2-wait-checkpoint'}).catch(()=>null),
   observePrompt:typeof ctx.captureNativeWaitRead==='function'?()=>ctx.captureNativeWaitRead('prompt',identity,verify):undefined,
   now:clock,clear:()=>discardOwnedControls(ctx.fixtureControl,control?[control]:[]),
   });
  };
  const guarded=await runGuardedWaitProbe({guard:ctx.g2PaneGuard,identity,verify,ready,noRequests,run});
  result=guarded.result;
  if(typeof ctx.captureNativeWaitRead==='function')await ctx.captureNativeWaitRead('after',identity,verify);
 } catch(error) {
  if(stage==='terminal_window'&&error?.message==='g2_wait_window_restore_unproven')windowRestored=false;
 } finally {
  if(windowLayout?.evidence)try{await windowLayout.restore();windowRestored=true;}catch{windowRestored=false;}
  if(restoreView)try{await restoreView();layoutRestored=true;}catch{layoutRestored=false;}
 }
 add('kimi-code','input-wait',result);
 for(const agent of ['codex','claude-code','opencode'])add(agent,'input-wait',{status:'prompt_shape_unproven',prompt_truth_ms:null});
 return {ok:false,scope:'wait_prompt_truth_only',evidence_file,records,stage,layout_restored:layoutRestored,window_layout:windowLayout?.evidence??null,window_restored:windowRestored};
}
