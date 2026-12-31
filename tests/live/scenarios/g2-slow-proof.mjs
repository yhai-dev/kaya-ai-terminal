// Rust 只认证同一不可变 feed 首帧的源扫描；时间与严格后序关系在 Node 复核。
const token=(v)=>typeof v==='string'&&/^[A-Za-z0-9_.:-]{1,128}$/.test(v);
const uint=(v)=>{if(typeof v!=='string'||!/^(0|[1-9]\d{0,19})$/.test(v))return null;const n=BigInt(v);return n<=18446744073709551615n?n:null;};
const ms=(v)=>Number.isSafeInteger(v)&&v>=0;
const uuid=(v)=>typeof v==='string'&&/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(v);
export function certifySlowDiscovery({identity,frame,baseline,baseline_received_ms,fence_seq,proof,click_start_ms,click_done_ms,fence_start_ms,fence_end_ms,observed_ms}) {
 const fence=uint(fence_seq),scan=uint(proof?.scan_seq),rev=uint(frame?.revision),baselineRev=uint(baseline?.revision);
 if(!['pane_id','agent_id','generation','session_id'].every((key)=>token(identity?.[key]))||
    ![baseline_received_ms,click_start_ms,click_done_ms,fence_start_ms,fence_end_ms,observed_ms].every(ms)||
    !(baseline_received_ms<=click_start_ms&&click_start_ms<=click_done_ms&&click_done_ms<=fence_start_ms&&fence_start_ms<=fence_end_ms&&fence_end_ms<=observed_ms)||
    fence===null||scan===null||scan<=fence||rev===null||baselineRev===null||baselineRev>=rev||!proof||Object.keys(proof).sort().join(',')!=='baseline_epoch,baseline_revision,epoch,mode_at_scan,revision,scan_seq'||proof.mode_at_scan!=='slow'||
    frame?.gap!==false||frame.initialized!==true||!token(frame.epoch)||!Array.isArray(frame.instances)||
    baseline?.gap!==false||baseline.initialized!==true||!Array.isArray(baseline.instances)||baseline.epoch!==frame.epoch||baseline.instances.some((row)=>row?.pane_id===identity.pane_id)||
    proof.epoch!==frame.epoch||proof.revision!==frame.revision||proof.baseline_epoch!==baseline.epoch||proof.baseline_revision!==baseline.revision)return false;
 const paneRows=frame.instances.filter((row)=>row?.pane_id===identity.pane_id);
 return paneRows.length===1 && paneRows[0]?.anchored===true && ['pane_id','agent_id','generation','session_id'].every((k)=>paneRows[0]?.[k]===identity[k]);
}

import {readFrameBounded} from './g2-capture.mjs';
const SOURCE_REASONS=new Set(['first_not_published','candidate_unstaged','candidate_unavailable','candidate_raw_unavailable','candidate_identity_unavailable','candidate_capture_unavailable','candidate_screen_unavailable','candidate_registry_unavailable','candidate_pty_unavailable','candidate_pty_state_unavailable','candidate_pty_session_missing','candidate_pty_session_ambiguous','candidate_pty_session_dead','candidate_pty_store_unavailable','candidate_pty_store_different','candidate_pty_writer_changed','candidate_pty_session_empty','candidate_mismatch','first_gap','first_ambiguous','first_unanchored','not_slow','first_epoch_mismatch','first_revision_mismatch','history_missing','history_invalid','baseline_missing','baseline_invalid','baseline_contains_pane','baseline_order','history_gap','identity_mismatch','pty_before_unavailable','process_before_unavailable','pty_after_unavailable','process_after_unavailable','binding_changed','gate_rejected','bad_revision','tracker_unavailable','probe_unavailable']);
export async function measureStrictSlowPositive({sample,launchReceipt,sourceProof,now,onDiagnostic=()=>{},onTiming}) {
 const captured=await sample();
 const result={...captured.result,attempt:{...captured.result.attempt}};
 if(result.attempt.expected!=='present'||result.attempt.observed!=='present')return {result,certification:null};
 let failure='probe_unavailable',stage='launch',verifiedLaunch=null;
 const timed=typeof onTiming==='function';
 const clock=()=>{try{const n=now();return ms(n)?n:null;}catch{return null;}};
 const truth=result.attempt.truth_ms,candidate=result.attempt.observed_ms;
 let launchStart=timed?clock():null,launchEnd=null;
 const emit=(phase,end,verifiedEnd)=>{
  if(!timed)return;
  try {
   const chain=phase==='launch_error'?[truth,candidate,launchStart,end]:phase==='source_error'?[truth,candidate,launchStart,launchEnd,end]:[truth,candidate,launchStart,launchEnd,end,verifiedEnd];
   if(chain.some((n,i)=>!ms(n)||(i>0&&n<chain[i-1]))){onTiming({phase:'clock_invalid'});return;}
   onTiming({phase,launch_verified:verifiedLaunch!==null,candidate_upper_ms:candidate-truth,candidate_to_launch_ms:launchStart-candidate,
    launch_ms:(phase==='launch_error'?end:launchEnd)-launchStart,source_ms:phase==='launch_error'?null:end-launchEnd,
    verify_ms:phase==='complete'?verifiedEnd-end:null,official_total_ms:phase==='complete'?end-truth:null});
  }catch { /* 诊断不改变测量 */ }
 };
 try {
  const launch=await readFrameBounded(()=>launchReceipt(captured.identity),5000);
  if(launch?.matched===true && Object.keys(launch).sort().join(',')==='attempt_id,matched' && uuid(launch.attempt_id) &&
     ['pane_id','agent_id','generation','session_id'].every((key)=>token(captured.identity?.[key]))) {
   verifiedLaunch={identity:{...captured.identity},attempt_id:launch.attempt_id};
  }
  stage='source';
  if(timed)launchEnd=clock();
  const source=await readFrameBounded(()=>sourceProof(captured.identity,captured.frame,captured.baseline),5000);
  const wrapped=source && typeof source==='object' && Object.hasOwn(source,'reason');
  const shape=wrapped && Object.keys(source).sort().join(',')==='proof,reason';
  const proof=wrapped ? (shape && source.reason==='matched' ? source.proof : null) : source;
  const observed_ms=now();
  const inputs={identity:captured.identity,frame:captured.frame,baseline:captured.baseline,baseline_received_ms:captured.baseline_received_ms,proof,fence_seq:captured.fence_seq,
   click_start_ms:result.attempt.truth_ms,click_done_ms:captured.click_done_ms,
   fence_start_ms:captured.fence_start_ms,fence_end_ms:captured.fence_end_ms,observed_ms};
  if(verifiedLaunch&&observed_ms-result.attempt.truth_ms<=15000&&certifySlowDiscovery(inputs)){
   if(timed)emit('complete',observed_ms,clock());
   result.attempt.observed_ms=observed_ms;
   return {result,certification:{...inputs,launch_verified:true,launch_attempt_id:verifiedLaunch.attempt_id},verifiedLaunch};
  }
  if (!verifiedLaunch) failure='launch_receipt_unproven';
  else if (!ms(observed_ms)||!ms(result.attempt.truth_ms)||observed_ms<result.attempt.truth_ms) failure='clock_invalid';
  else if (wrapped && (!shape || (source.reason!=='matched' && !SOURCE_REASONS.has(source.reason)) || (source.reason!=='matched' && source.proof!==null))) failure='source_invalid_diagnostic';
  else if (wrapped && source.reason!=='matched') failure=`source_${source.reason}`;
  else if (!proof) failure='source_unavailable';
  else if (uint(captured.fence_seq)===null || uint(proof.scan_seq)===null || uint(proof.scan_seq)<=uint(captured.fence_seq)) failure='scan_fence_unproven';
  else if (observed_ms-result.attempt.truth_ms>15000 && certifySlowDiscovery(inputs)) failure='latency_exceeded';
  else failure='certificate_rejected';
  if(timed)emit('complete',observed_ms,clock());
 } catch { failure=stage==='launch'?'launch_probe_unavailable':'source_probe_unavailable';if(timed)emit(stage==='launch'?'launch_error':'source_error',clock(),null); }
 try { onDiagnostic(failure); } catch { /* 诊断不改变测量结果 */ }
 result.attempt.observed='unknown';result.attempt.observed_ms=null;result.reason='source_freshness_unproven';
 return {result,certification:null,verifiedLaunch};
}
