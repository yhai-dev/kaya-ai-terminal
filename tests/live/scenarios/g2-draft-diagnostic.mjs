// 一次真实未提交草稿的隔离诊断；不作为 G2 样本或通过结论。
import {g2EvidencePath, G2_CONTRACTS} from './g2-evidence-paths.mjs';
import {readFrameBounded} from './g2-capture.mjs';
import {createHash} from 'node:crypto';
import {appendFileSync,readFileSync,writeFileSync} from 'node:fs';
const safe=(fn)=>readFrameBounded(fn,5000);
const isTime=(v)=>Number.isSafeInteger(v)&&v>=0;
const same=(row,id)=>['pane_id','session_id','generation','agent_id'].every((k)=>typeof id?.[k]==='string'&&id[k].length>0&&row?.[k]===id[k]);
const cursor=(v)=>typeof v?.epoch==='string'&&/^[A-Za-z0-9_.:-]{1,128}$/.test(v.epoch)&&typeof v.revision==='string'&&/^(0|[1-9]\d{0,19})$/.test(v.revision)&&BigInt(v.revision)<=18446744073709551615n;
const VERSIONS={'kimi-code':'2.8.1',codex:'0.172.0','claude-code':'2.1.319',opencode:'1.19.5'};
const LAYOUTS=new Set(['agent_unsupported','cursor_outside','footer_missing','footer_restricted','footer_position','box_geometry','input_row_shape','input_text_unproven','rows_below_input','codex_footer_warning_row','codex_footer_extra_row','codex_footer_multiple_rows','codex_footer_two_warnings','codex_footer_warning_then_other','codex_footer_other_then_warning','codex_footer_two_other_rows','codex_footer_three_or_more','cursor_alignment','dialog_uncertain','busy','recognized']);
const OPENCODE_GEOMETRY=new Set(['gate_rejected','pty_before_unavailable','instance_before_unavailable','history_unavailable','grid_unavailable','instance_after_unavailable','pty_after_unavailable','history_changed','binding_changed','probe_unavailable','geometry_unknown','placeholder_shape','other_visible_text','bridge_unavailable']);
const STATUS=new Set(['not_ready','pane_excluded','marker_unproven','clock_invalid','no_composite_proof','frame_proven','probe_failed','geometry_unproven']);
const CLEANUP_REASONS=new Set(['not_attempted','verified','lease_lost','scope_changed','marker_unproven','backspace_failed','empty_unproven','fixture_busy','cleanup_probe_failed']);
const CHECKPOINT_REASONS=new Set(['ready','forbidden','pty_before_unavailable','process_before_unavailable','feed_gap_or_uninitialized','feed_row_missing_or_ambiguous','feed_anchor_mismatch','feed_capture_missing','feed_projection_missing','projection_conflict','registry_before_unavailable','screen_observation_missing','input_state_mismatch','history_unavailable','grid_unavailable','safety_capture_missing','watcher_capture_missing','capture_stamp_mismatch','resize_mismatch','render_fingerprint_mismatch','live_snapshot_mismatch','physical_rows_mismatch','marker_geometry_mismatch','dialog_uncertain','process_after_unavailable','pty_after_unavailable','registry_after_unavailable','history_after_unavailable','grid_after_unavailable','binding_or_registry_changed','screen_sample_rejected','source_busy_or_changed','source_gap','source_watermark_changed','source_pending_edge','probe_unavailable']);
const COLLECTOR_REASONS=new Set(['stale_source','feed_mismatch','identity_unproven','marker_unproven','clock_invalid','budget_expired','checkpoint_read_failed','feed_read_failed']);
function validCounts(value,allowed) {
 if(!value||typeof value!=='object'||Array.isArray(value))return false;
 let total=0;
 for(const [key,count] of Object.entries(value)) {if(!allowed.has(key)||!Number.isSafeInteger(count)||count<1||count>64)return false;total+=count;}
 return total<=64;
}

export function createDraftDiagnosticRecorder({path,contracts}) {
 if(!Array.isArray(contracts)||!contracts.length||contracts.some((c)=>typeof c?.path!=='string'||!/^[a-f0-9]{64}$/.test(c.sha256)||createHash('sha256').update(readFileSync(c.path)).digest('hex')!==c.sha256))throw new Error('g2_contract_invalid');
 writeFileSync(path,`${JSON.stringify({type:'g2_draft_diagnostic',contract_sha256:contracts.map((c)=>c.sha256),scope:'diagnostic_only'})}\n`,{flag:'wx',mode:0o600});
 const seen=new Set();
 return (row)=>{
  const fields=Object.keys(row??{}).filter((key)=>key!=='opencode_geometry').sort().join(',');
  if(!row||fields!=='activity,agent_id,attempted,checkpoint_reason,checkpoint_reason_counts,cleanup,cleanup_reason,collector_counts,input_state,lease_released,proof,ready_checkpoints,status,truth_ms,version'||
     !Object.hasOwn(VERSIONS,row.agent_id)||row.version!==VERSIONS[row.agent_id]||seen.has(row.agent_id)||typeof row.attempted!=='boolean'||!STATUS.has(row.status)||
     !['not_needed','verified','unproven'].includes(row.cleanup)||!CLEANUP_REASONS.has(row.cleanup_reason)||typeof row.lease_released!=='boolean'||!(row.truth_ms===null||isTime(row.truth_ms))||
     !(row.checkpoint_reason===null||row.checkpoint_reason==='bridge_unavailable'||CHECKPOINT_REASONS.has(row.checkpoint_reason))||
     !validCounts(row.checkpoint_reason_counts,new Set([...CHECKPOINT_REASONS,'bridge_unavailable']))||!validCounts(row.collector_counts,COLLECTOR_REASONS)||
     (row.checkpoint_reason!==null&&!Object.hasOwn(row.checkpoint_reason_counts,row.checkpoint_reason)))throw new Error('g2_record_invalid');
  if(Object.hasOwn(row,'opencode_geometry')&&(row.agent_id!=='opencode'||row.attempted||!Array.isArray(row.opencode_geometry)||row.opencode_geometry.length>2||row.opencode_geometry.some((code)=>!OPENCODE_GEOMETRY.has(code))))throw new Error('g2_record_invalid');
  if(!Array.isArray(row.ready_checkpoints)||row.ready_checkpoints.length>64||row.ready_checkpoints.length>(row.checkpoint_reason_counts.ready??0))throw new Error('g2_record_invalid');
  for(const p of row.ready_checkpoints) if(!p||!['activity,age_ms,epoch,input_state,request_ms,response_ms,revision','activity,age_ms,epoch,input_state,layout,request_ms,response_ms,revision'].includes(Object.keys(p).sort().join(','))||
     (Object.hasOwn(p,'layout')&&!LAYOUTS.has(p.layout))||!cursor(p)||
      !['empty','non_empty','unknown'].includes(p.input_state)||!['active','idle_candidate','waiting','unknown'].includes(p.activity)||
      !isTime(p.age_ms)||p.age_ms>30000||!isTime(p.request_ms)||!isTime(p.response_ms)||p.response_ms<p.request_ms||!isTime(row.truth_ms)||p.request_ms-p.age_ms<=row.truth_ms)throw new Error('g2_record_invalid');
  if ((row.cleanup==='not_needed' && row.cleanup_reason!=='not_attempted') || (row.cleanup==='verified' && row.cleanup_reason!=='verified') || (row.cleanup==='unproven' && ['not_attempted','verified'].includes(row.cleanup_reason))) throw new Error('g2_record_invalid');
  if(row.lease_released && (!row.attempted || row.cleanup!=='verified'))throw new Error('g2_record_invalid');
  if(row.status==='frame_proven') {
   const p=row.proof;
   if(!row.attempted||row.checkpoint_reason!=='ready'||!p||Object.keys(p).sort().join(',')!=='age_ms,epoch,observed_ms,request_ms,response_ms,revision'||!cursor(p)||!isTime(p.age_ms)||p.age_ms>30000||
      !isTime(p.request_ms)||!isTime(p.response_ms)||!isTime(p.observed_ms)||p.response_ms<p.request_ms||p.observed_ms<p.response_ms||!isTime(row.truth_ms)||p.request_ms-p.age_ms<=row.truth_ms||
      !['empty','non_empty','unknown'].includes(row.input_state)||!['active','idle_candidate','waiting','unknown'].includes(row.activity)||
      !row.ready_checkpoints.some((x)=>x.epoch===p.epoch&&x.revision===p.revision&&x.age_ms===p.age_ms&&x.request_ms===p.request_ms&&x.response_ms===p.response_ms&&x.input_state===row.input_state&&x.activity===row.activity))throw new Error('g2_record_invalid');
  } else if(row.proof!==null||row.input_state!==null||row.activity!==null)throw new Error('g2_record_invalid');
  appendFileSync(path,`${JSON.stringify(row)}\n`,{mode:0o600});seen.add(row.agent_id);
 };
}

export async function measureDraftDiagnostic({identity,marker,ready,verify,acquire,authorize,markerPresent,type,backspace,noRequests,checkpoint,read,now,sleep,timeoutMs=8000}) {
 let status='not_ready',checkpoint_reason=null,input_state=null,activity=null,proof=null,truth_ms=null,cleanup='not_needed',cleanup_reason='not_attempted',dirty=false;
 const checkpoint_reason_counts={},collector_counts={},ready_checkpoints=[];
 const bump=(map,key)=>{map[key]=(map[key]??0)+1;};
 const stop=Symbol('stop');
 try {
  if (typeof marker!=='string'||!/^g2-[a-f0-9]{32}$/.test(marker)||!['kimi-code','codex','claude-code'].includes(identity?.agent_id)||
      !await safe(ready)||!await safe(verify)||!noRequests()) throw stop;
  if (typeof acquire!=='function'||!await safe(acquire)) {status='pane_excluded';throw stop;}
  dirty=true;
  if (typeof authorize!=='function'||!await safe(authorize)) throw new Error('lease_invalid');
  await type(marker);
  if (!await safe(verify)||!await safe(()=>markerPresent(marker))) {status='marker_unproven';throw stop;}
  truth_ms=now();
  if (!isTime(truth_ms)) {status='clock_invalid';truth_ms=null;throw stop;}
  status='no_composite_proof';
  for(let i=0;i<64;i++) {
   const request=now();
   if(!isTime(request)||request<truth_ms) {bump(collector_counts,'clock_invalid');break;}
   if(request-truth_ms>timeoutMs) {bump(collector_counts,'budget_expired');break;}
   let raw,value,frame,response,observed;
   try {raw=await readFrameBounded(checkpoint,Math.max(1,timeoutMs-(request-truth_ms)));response=now();} catch {checkpoint_reason='bridge_unavailable';bump(checkpoint_reason_counts,checkpoint_reason);bump(collector_counts,'checkpoint_read_failed');break;}
   if(!raw||typeof raw!=='object'||!CHECKPOINT_REASONS.has(raw.reason)||!Object.hasOwn(raw,'checkpoint')||
      (raw.reason==='ready'?!raw.checkpoint:raw.checkpoint!==null)){checkpoint_reason='bridge_unavailable';bump(checkpoint_reason_counts,checkpoint_reason);bump(collector_counts,'checkpoint_read_failed');break;}
   checkpoint_reason=raw.reason;bump(checkpoint_reason_counts,checkpoint_reason);value=raw.checkpoint;
   if (!isTime(response)||response<request) {bump(collector_counts,'clock_invalid');break;}
   if (response-truth_ms>timeoutMs) {bump(collector_counts,'budget_expired');break;}
   if(!value){await sleep();continue;}
   if(!cursor(value)||value.marker!==true||!['empty','non_empty','unknown'].includes(value.input_state)||!['active','idle_candidate','waiting','unknown'].includes(value.activity)||
      !Number.isSafeInteger(value.age_ms)||value.age_ms<0||value.age_ms>30000) {bump(collector_counts,'checkpoint_read_failed');break;}
   if(request-value.age_ms<=truth_ms) {bump(collector_counts,'stale_source');await sleep();continue;}
   ready_checkpoints.push({epoch:value.epoch,revision:value.revision,age_ms:value.age_ms,request_ms:request,response_ms:response,input_state:value.input_state,activity:value.activity,
     ...(LAYOUTS.has(raw.layout)?{layout:raw.layout}:{})});
   try {frame=await readFrameBounded(read,Math.max(1,timeoutMs-(response-truth_ms)));observed=now();} catch {bump(collector_counts,'feed_read_failed');break;}
   if (!isTime(observed)||observed<response) {bump(collector_counts,'clock_invalid');break;}
   if (observed-truth_ms>timeoutMs) {bump(collector_counts,'budget_expired');break;}
   if(frame?.epoch!==value.epoch||frame?.revision!==value.revision||frame?.gap!==false||frame.initialized!==true||!Array.isArray(frame.instances)) {bump(collector_counts,'feed_mismatch');await sleep();continue;}
   if(frame.instances.filter((row)=>same(row,identity)).length!==1||!await safe(verify)) {bump(collector_counts,'identity_unproven');break;}
   if(!await safe(()=>markerPresent(marker))) {bump(collector_counts,'marker_unproven');break;}
   const certified=now();
   if(!isTime(certified)||certified<observed) {bump(collector_counts,'clock_invalid');break;}
   if(certified-truth_ms>timeoutMs) {bump(collector_counts,'budget_expired');break;}
   status='frame_proven';input_state=value.input_state;activity=value.activity;
   proof={epoch:value.epoch,revision:value.revision,age_ms:value.age_ms,request_ms:request,response_ms:response,observed_ms:certified};break;
  }
 } catch(error) {if(error!==stop)status='probe_failed';}
 finally {
  if(dirty) {
   cleanup='unproven';
   try {
    cleanup_reason='lease_lost';if (!await safe(authorize)) throw new Error('cleanup_stop');
    cleanup_reason='scope_changed';if (!await safe(verify)) throw new Error('cleanup_stop');
    cleanup_reason='marker_unproven';if (!await safe(()=>markerPresent(marker))) throw new Error('cleanup_stop');
    for(let i=0;i<marker.length;i++) {
     cleanup_reason='lease_lost';if(!await safe(authorize))throw new Error('cleanup_stop');
     cleanup_reason='scope_changed';if(!await safe(verify))throw new Error('cleanup_stop');
     cleanup_reason='backspace_failed';await backspace();
    }
    cleanup_reason='lease_lost';if(!await safe(authorize))throw new Error('cleanup_stop');
    cleanup_reason='scope_changed';if(!await safe(verify))throw new Error('cleanup_stop');
    cleanup_reason='empty_unproven';if(!await safe(ready))throw new Error('cleanup_stop');
    cleanup_reason='fixture_busy';if(!noRequests())throw new Error('cleanup_stop');
    cleanup='verified';cleanup_reason='verified';
   } catch (error) {if(error?.message!=='cleanup_stop'&&cleanup_reason!=='backspace_failed')cleanup_reason='cleanup_probe_failed';}
  }
 }
 return {status,checkpoint_reason,checkpoint_reason_counts,collector_counts,ready_checkpoints,input_state,activity,truth_ms,proof,cleanup,cleanup_reason};
}

export async function runG2DraftDiagnostic(ctx) {
 const {randomBytes}=await import('node:crypto');
 const {join}=await import('node:path');
 const {activePaneId,readOnly,running,terminalInputChunk,ui}=await import('../webdriver-page.mjs');
 const {chooseG2Candidate}=await import('./g2-sample.mjs');
 const {releaseG2Pane,guardedScopeChecks}=await import('./g2-pane-guard.mjs');
 const {primeWriteLogCursor,readTerminalWriteState,waitTerminalWriteSettled}=await import('./terminal-write-log.mjs');
 if(!ctx.g2PaneGuard||typeof ctx.g2PaneGuard.acquire!=='function'||!ctx.fixtureControl||typeof ctx.runId!=='string'||!/^[a-f0-9]{12}$/.test(ctx.runId))throw new Error('verify_g2_guard_missing');

 const evidence_file=g2EvidencePath(ctx,'draft-diagnostic');
 const record=createDraftDiagnosticRecorder({path:evidence_file,contracts:G2_CONTRACTS});
 const agents=await running.list();const catalog=(await readOnly.agentsList())?.agents??[];const records=[];
 const clock=()=>Number(process.hrtime.bigint()/1_000_000n);
 for(const [agent,version] of Object.entries(VERSIONS)) {
  let lease=null,identity=null,attempted=false,backspaces=0,lease_released=false;
  let result={status:'not_ready',checkpoint_reason:null,checkpoint_reason_counts:{},collector_counts:{},ready_checkpoints:[],input_state:null,activity:null,truth_ms:null,proof:null,cleanup:'not_needed',cleanup_reason:'not_attempted'};
  try {
   if(agent==='opencode') {
    result.status='geometry_unproven';
    result.opencode_geometry=[];
    const choices=agents.filter((entry)=>entry.agentId===agent&&!entry.origin);
    if(choices.length===2&&catalog.some((entry)=>entry.id===agent&&entry.version===version&&entry.installed===true)) {
     for(const entry of choices) {
      const os=await readOnly.agentRuntimeInstance(entry.paneId).catch(()=>null);
      const frame=await readOnly.observationFeed().catch(()=>null);
      const rows=frame?.gap===false&&frame.initialized===true&&Array.isArray(frame.instances)?frame.instances.filter((row)=>row.pane_id===entry.paneId&&row.agent_id===agent&&row.generation===os?.generation&&row.session_id):[];
      if(os?.tab_id!==entry.paneId||os.agent_id!==agent||rows.length!==1)continue;
      const identity=rows[0];
      const code=await readOnly.opencodeComposerGeometry(identity.pane_id,identity.generation,identity.session_id).catch(()=>null);
      result.opencode_geometry.push(OPENCODE_GEOMETRY.has(code)?code:'bridge_unavailable');
     }
    }
   }
   else {
    const choices=agents.filter((entry)=>entry.agentId===agent&&!entry.origin);
    if(choices.length===2 && catalog.some((entry)=>entry.id===agent&&entry.version===version&&entry.installed===true)) {
     const select=async(pane)=>{
      const panel=ui.browser.$(`[data-testid="terminal-panel"]:has(textarea[data-pane-id="${pane}"])`);
      const tab=await panel.getAttribute('data-tab-id');
      if(typeof tab!=='string'||!/^[a-f0-9-]{36}$/.test(tab))throw new Error('invalid_tab');
      await ui.browser.$(`.tab-strip-tab[data-tab-id="${tab}"]`).click();
      await ui.waitForStep(async()=>(await activePaneId())===pane,{signal:ctx.signal,timeout:10000,code:'g2-draft-pane'});
     };
     const candidate=await chooseG2Candidate(choices,async(entry)=>{
      const pane=entry.paneId;if(!ctx.g2PaneGuard.available(pane))return null;
      await select(pane);
      const os=await readOnly.agentRuntimeInstance(pane).catch(()=>null),frame=await readOnly.observationFeed().catch(()=>null);
      const rows=frame?.gap===false&&frame.initialized===true&&Array.isArray(frame.instances)?frame.instances.filter((row)=>row.pane_id===pane&&row.agent_id===agent&&row.generation===os?.generation&&row.session_id):[];
      if(os?.tab_id!==pane||os.agent_id!==agent||rows.length!==1)return null;
      const identity=rows[0];const ready=await readOnly.composerReady(pane,agent,identity.generation,identity.session_id).catch(()=>false);
      return {pane,identity,ready};
     });
     if(candidate?.ready) {
      const pane=candidate.pane;identity=candidate.identity;await select(pane);
      const scopeProbe=async()=>{
       const a=await readOnly.agentRuntimeInstance(pane).catch(()=>null);
       if(a?.tab_id!==pane||a.agent_id!==agent||a.generation!==identity.generation)return false;
       const f=await readOnly.observationFeed().catch(()=>null);
       if(f?.gap!==false||f.initialized!==true||!Array.isArray(f.instances)||f.instances.filter((row)=>same(row,identity)).length!==1)return false;
       const b=await readOnly.agentRuntimeInstance(pane).catch(()=>null);
       return b?.tab_id===pane&&b.agent_id===agent&&b.generation===identity.generation;
      };
      const checks=guardedScopeChecks({guard:ctx.g2PaneGuard,lease:()=>lease,identity,probe:scopeProbe});
      const verify=()=>checks.write();
      // 未取得租约前的只读实例复核，不允许写入。
      const initialVerify=async()=>{
       return lease?checks.write():checks.read();
      };
      const noRequests=()=>ctx.fixtureControl.controlsIdle()&&ctx.fixtureControl.requestsIdle();
      const ready=async()=>noRequests()&&await readOnly.composerReady(pane,agent,identity.generation,identity.session_id).catch(()=>false);
      const marker=`g2-${randomBytes(16).toString('hex')}`;
      const logsDir=join(ctx.runHome,'.kaya','logs');
      const settled=async(send)=>{const cursor=primeWriteLogCursor(logsDir),before=readTerminalWriteState(logsDir,pane,{cursor});await send();await waitTerminalWriteSettled({logsDir,paneId:pane,before,cursor,signal:ctx.signal,timeoutMs:15000});};
      result=await measureDraftDiagnostic({identity,marker,ready,verify:initialVerify,
       acquire:async()=>{lease=ctx.g2PaneGuard.acquire(identity);return !!lease;},authorize:async()=>ctx.g2PaneGuard.owns(lease,identity),
       markerPresent:(value)=>readOnly.syntheticMarker(pane,agent,identity.generation,identity.session_id,value),
       type:async(value)=>settled(async()=>{if(!ctx.g2PaneGuard.owns(lease,identity)||!await verify())throw new Error('scope_changed');attempted=true;await terminalInputChunk(pane,value,{signal:ctx.signal});}),
       backspace:async()=>{await settled(async()=>{if(!ctx.g2PaneGuard.owns(lease,identity)||!await verify())throw new Error('scope_changed');await ui.browser.performActions([{type:'key',id:'keyboard',actions:[{type:'keyDown',value:'\uE003'},{type:'keyUp',value:'\uE003'}]}]);});backspaces++;},
       noRequests,checkpoint:()=>readOnly.draftCheckpointDiagnostic(pane,agent,identity.generation,identity.session_id,marker),read:()=>readOnly.observationFeed(),
       now:clock,sleep:()=>new Promise((resolve)=>setTimeout(resolve,250)),timeoutMs:8000});
      if(lease) {
       const erased=result.cleanup==='verified'&&backspaces===marker.length;
       lease_released=await releaseG2Pane({guard:ctx.g2PaneGuard,lease,identity,restoration:'marker_erased',restoreProof:async()=>erased,verify:checks.read,ready,noRequests:async()=>noRequests()});
       if(!lease_released)ctx.g2PaneGuard.exclude(lease,result.cleanup==='unproven'?'cleanup_failed':'restoration_unproven');
      }
     }
    }
   }
  } catch {if(lease)ctx.g2PaneGuard.exclude(lease,'probe_failed');result={status:'probe_failed',checkpoint_reason:null,checkpoint_reason_counts:{},collector_counts:{},ready_checkpoints:[],input_state:null,activity:null,truth_ms:null,proof:null,cleanup:lease?'unproven':'not_needed',cleanup_reason:lease?'cleanup_probe_failed':'not_attempted'};}
  const row={agent_id:agent,version,attempted,...result,lease_released};record(row);records.push(row);
  console.log(`[dev-verify] g2_draft_diagnostic agent=${agent} status=${result.status} cleanup=${result.cleanup} lease_released=${lease_released}`);
 }
 return {ok:false,scope:'draft_diagnostic_only',evidence_file,records};
}
