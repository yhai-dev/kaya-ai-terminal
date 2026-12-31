// 仅证明合成 marker 是未提交草稿且同帧未报告 screen Active；不推断物理空闲。
import {readFrameBounded} from './g2-capture.mjs';
const LAYOUTS=new Set(['agent_unsupported','cursor_outside','footer_missing','footer_restricted','footer_position','box_geometry','input_row_shape','input_text_unproven','rows_below_input','codex_footer_warning_row','codex_footer_extra_row','codex_footer_multiple_rows','codex_footer_two_warnings','codex_footer_warning_then_other','codex_footer_other_then_warning','codex_footer_two_other_rows','codex_footer_three_or_more','cursor_alignment','dialog_uncertain','busy','recognized']);
const DRAFT_CODES=new Set(['ready','forbidden','pty_before_unavailable','process_before_unavailable','feed_gap_or_uninitialized','feed_row_missing_or_ambiguous','feed_anchor_mismatch','feed_capture_missing','feed_projection_missing','projection_conflict','registry_before_unavailable','screen_observation_missing','input_state_mismatch','history_unavailable','grid_unavailable','safety_capture_missing','watcher_capture_missing','capture_stamp_mismatch','resize_mismatch','render_fingerprint_mismatch','live_snapshot_mismatch','physical_rows_mismatch','marker_geometry_mismatch','dialog_uncertain','process_after_unavailable','pty_after_unavailable','registry_after_unavailable','history_after_unavailable','grid_after_unavailable','binding_or_registry_changed','screen_sample_rejected','source_busy_or_changed','source_gap','source_watermark_changed','source_pending_edge','probe_unavailable']);
const UNKNOWN_LAYOUT_CODES=[...LAYOUTS,'missing'].map((layout)=>`input_unknown_layout_${layout}`);
const PRE_SUBMIT_CODES=new Set([...DRAFT_CODES,...UNKNOWN_LAYOUT_CODES,'invalid_request','fixture_unproven','identity_unproven','marker_unproven','feed_invalid','feed_screen_active','feed_native_active','feed_blocked','invalid_diagnostic','invalid_sample','stale_source','sample_screen_active','input_unknown','input_empty','sample_blocked','source_cursor_mismatch','invalid_proof','read_error','read_timeout','guard_unproven','deadline_reached']);
export function validPreSubmitDiagnostics(value) {
  if (!value || typeof value!=='object' || Array.isArray(value)) return false;
  const entries=Object.entries(value);return entries.length<=PRE_SUBMIT_CODES.size && entries.every(([key,n])=>PRE_SUBMIT_CODES.has(key) && Number.isSafeInteger(n) && n>0 && n<=128) && entries.reduce((total,[,n])=>total+n,0)<=128;
}
const isTime=(v)=>Number.isSafeInteger(v) && v>=0;
const identityMatch=(a,b)=>['pane_id','session_id','generation','agent_id'].every((k)=>typeof b?.[k]==='string' && b[k].length>0 && a?.[k]===b[k]);
const validCursor=(v)=>typeof v?.epoch==='string' && /^[A-Za-z0-9_.:-]{1,128}$/.test(v.epoch) && typeof v.revision==='string' && /^(0|[1-9]\d{0,19})$/.test(v.revision) && BigInt(v.revision)<=18446744073709551615n;

export function validPretruthObservation(value) {
  return !!value && Object.keys(value).sort().join(',')==='control_id,draft_truth_ms,epoch,observed_ms,revision' &&
    /^control-[1-9]\d*$/.test(value.control_id ?? '') && validCursor(value) && isTime(value.draft_truth_ms) &&
    isTime(value.observed_ms) && value.observed_ms>=value.draft_truth_ms;
}

export function validPreSubmitWitness(proof) {
  if (!proof || Object.keys(proof).sort().join(',')!=='checked_ms,control_id,draft_truth_ms,input,marker_confirmed,no_request,screen' ||
      !/^control-[1-9]\d*$/.test(proof.control_id ?? '') || !isTime(proof.draft_truth_ms) || !isTime(proof.checked_ms) ||
      proof.marker_confirmed!==true || proof.no_request!==true) return false;
  const {input,screen}=proof;
  if (!input || Object.keys(input).sort().join(',')!=='age_ms,epoch,input_state,request_ms,response_ms,revision' ||
      !screen || Object.keys(screen).sort().join(',')!=='activity,age_ms,epoch,request_ms,response_ms,revision' ||
      input.input_state!=='non_empty' || !['idle_candidate','unknown'].includes(screen.activity) || !validCursor(input) || !validCursor(screen) ||
      input.epoch!==screen.epoch || input.revision!==screen.revision) return false;
  for (const sample of [input,screen]) if (!isTime(sample.age_ms) || sample.age_ms>30000 || !isTime(sample.request_ms) || !isTime(sample.response_ms) ||
      sample.response_ms<sample.request_ms || sample.request_ms-sample.age_ms<=proof.draft_truth_ms) return false;
  return screen.request_ms===input.request_ms && screen.response_ms===input.response_ms && screen.age_ms===input.age_ms && proof.checked_ms>=screen.response_ms;
}

export function validStablePreSubmitWitness(value) {
  if (!value || Object.keys(value).sort().join(',')!=='first,pretruth_screen_active,second' ||
      !validPreSubmitWitness(value.first) || !validPreSubmitWitness(value.second)) return false;
  const {first,second,pretruth_screen_active:active}=value;
  if (first.control_id!==second.control_id || first.draft_truth_ms!==second.draft_truth_ms ||
      first.input.epoch!==second.input.epoch || BigInt(second.input.revision)<=BigInt(first.input.revision) ||
      second.input.request_ms-second.input.age_ms<=first.checked_ms || second.checked_ms<=first.checked_ms) return false;
  if (active===null) return true;
  return !!active && Object.keys(active).sort().join(',')==='epoch,observed_ms,revision' && validCursor(active) &&
    active.epoch===first.input.epoch && BigInt(active.revision)<BigInt(first.input.revision) &&
    isTime(active.observed_ms) && active.observed_ms>=first.draft_truth_ms && active.observed_ms<=first.input.request_ms;
}

export function preSubmitStillCurrent(proof,frame,identity) {
  if (!validStablePreSubmitWitness(proof) || !validCursor(frame) || frame.gap!==false || frame.initialized!==true ||
      frame.epoch!==proof.second.input.epoch || BigInt(frame.revision)<BigInt(proof.second.input.revision) || !Array.isArray(frame.instances)) return false;
  const rows=frame.instances.filter((row)=>identityMatch(row,identity));
  if (rows.length!==1) return false;
  const row=rows[0];
  return !((row.activity==='active' && row.activity_source==='screen') ||
    (['running','retrying'].includes(row.activity) && row.activity_source==='native_hook') ||
    ['waiting_permission','waiting_input','conflict'].includes(row.activity));
}

// 在同一次尝试中保留输入期屏幕活跃，再等待两个更新的稳定草稿检查点。
export async function collectStablePreSubmit({draftTruthMs,controlId,now,readWitness,keepSafe,sleep,onReason,timeoutMs=15000}) {
  let first=null,screenActive=null,nativeActive=false,acceptEvents=true;
  const observation=()=>screenActive?{...screenActive,draft_truth_ms:draftTruthMs,control_id:controlId}:null;
  const failed=(status='draft_unproven')=>({status,pretruth_observation:observation()});
  if (!isTime(draftTruthMs) || !/^control-[1-9]\d*$/.test(controlId ?? '') || !isTime(timeoutMs) || timeoutMs<1 || timeoutMs>15000) return failed();
  const onActive=(event)=>{
    if (!acceptEvents) return;
    if (event?.kind==='native') {nativeActive=true;return;}
    if (event?.kind!=='screen' || !validCursor(event) || !isTime(event.observed_ms) || event.observed_ms<draftTruthMs) {nativeActive=true;return;}
    screenActive={epoch:event.epoch,revision:event.revision,observed_ms:event.observed_ms};first=null;
  };
  try {
    for(let i=0;i<64;i++) {
      const start=now();
      if (!isTime(start) || start<draftTruthMs || start-draftTruthMs>timeoutMs) {onReason?.('deadline_reached');break;}
      let witness;
      try {witness=await readFrameBounded(()=>readWitness(onActive),Math.max(1,timeoutMs-(start-draftTruthMs)));} catch (error) {onReason?.(error?.message==='read_timeout'?'read_timeout':'read_error');break;}
      const end=now();
      if (!isTime(end) || end<start || end-draftTruthMs>timeoutMs) {onReason?.('deadline_reached');break;}
      if (nativeActive) return failed('pretruth_active');
      if (witness) {
        if (!validPreSubmitWitness(witness) || witness.control_id!==controlId || witness.draft_truth_ms!==draftTruthMs || witness.checked_ms>end) {onReason?.('invalid_proof');break;}
        if (first) {
          const stable={first,second:witness,pretruth_screen_active:screenActive};
          if (validStablePreSubmitWitness(stable)) {
            const safe=await readFrameBounded(keepSafe,Math.max(1,timeoutMs-(end-draftTruthMs))).catch(()=>false);
            if (safe===true) return stable;
            onReason?.('guard_unproven');break;
          }
        }
        first=witness;
      }
      if (!await readFrameBounded(keepSafe,Math.max(1,timeoutMs-(end-draftTruthMs))).catch(()=>false)) {onReason?.('guard_unproven');break;}
      await sleep();
    }
    return failed();
  } finally {acceptEvents=false;}
}

export async function preSubmitWitness({identity,marker,controlId,draftTruthMs,now,readFeed,readComposite,markerPresent,pending,requestsIdle,verify,onActive,onReason}) {
  const fail=(code)=>{onReason?.(code);return null;};
  if (!/^g2-[a-f0-9]{32}$/.test(marker ?? '') || !/^control-[1-9]\d*$/.test(controlId ?? '') || !isTime(draftTruthMs)) return fail('invalid_request');
  const bounded=(fn)=>readFrameBounded(fn,5000);
  const inspect=(frame)=>{
    if (!validCursor(frame) || frame.gap!==false || frame.initialized!==true || !Array.isArray(frame.instances)) {onReason?.('feed_invalid');return false;}
    const rows=frame.instances.filter((r)=>identityMatch(r,identity));if(rows.length!==1){onReason?.('identity_unproven');return false;}
    const row=rows[0];
    if ((row.activity==='active' && row.activity_source==='screen') || (['running','retrying'].includes(row.activity) && row.activity_source==='native_hook')) {
      onReason?.(row.activity_source==='screen'?'feed_screen_active':'feed_native_active');onActive?.({kind:row.activity_source==='screen'?'screen':'native',epoch:frame.epoch,revision:frame.revision,observed_ms:now()});return false;
    }
    if (['waiting_permission','waiting_input','conflict'].includes(row.activity)) {onReason?.('feed_blocked');return false;}return true;
  };
  try {
    if (!pending(controlId) || !requestsIdle()) return fail('fixture_unproven');
    if (!await bounded(verify)) return fail('identity_unproven');
    if (!await bounded(()=>markerPresent(marker))) return fail('marker_unproven');
    const frame=await bounded(readFeed);if(!inspect(frame))return null;
    const request=now();const result=await bounded(readComposite);const response=now();
    if (!isTime(request) || !isTime(response) || response<request || !result || !['checkpoint,reason','checkpoint,layout,reason'].includes(Object.keys(result).sort().join(',')) || (Object.hasOwn(result,'layout') && !LAYOUTS.has(result.layout)) || !DRAFT_CODES.has(result.reason) || (result.reason==='ready'?!result.checkpoint:result.checkpoint!==null || Object.hasOwn(result,'layout'))) return fail('invalid_diagnostic');
    onReason?.(result.reason);
    if (result.reason!=='ready') return null;
    const sample=result.checkpoint;
    if (!sample || Object.keys(sample).sort().join(',')!=='activity,age_ms,epoch,input_state,marker,revision' || !validCursor(sample) || !isTime(sample.age_ms) || sample.age_ms>30000 || sample.marker!==true || sample.epoch!==frame.epoch) return fail('invalid_sample');
    if (request-sample.age_ms<=draftTruthMs) return fail('stale_source');
    if(sample.activity==='active'){onReason?.('sample_screen_active');onActive?.({kind:'screen',epoch:sample.epoch,revision:sample.revision,observed_ms:response});return null;}
    if(sample.input_state==='unknown') {
      const layout=Object.hasOwn(result,'layout')?result.layout:'missing';
      return fail(`input_unknown_layout_${layout}`);
    }
    if(sample.input_state==='empty') return fail('input_empty');
    if(sample.input_state!=='non_empty' || !['idle_candidate','unknown'].includes(sample.activity))return fail('sample_blocked');
    const after=await bounded(readFeed);
    if (!inspect(after)) return null;
    if (after.epoch!==sample.epoch || BigInt(after.revision)<BigInt(sample.revision)) return fail('source_cursor_mismatch');
    if (!await bounded(()=>markerPresent(marker))) return fail('marker_unproven');
    if (!await bounded(verify)) return fail('identity_unproven');
    if (!pending(controlId) || !requestsIdle()) return fail('fixture_unproven');
    const checked=now();
    const proof={control_id:controlId,draft_truth_ms:draftTruthMs,checked_ms:checked,marker_confirmed:true,no_request:true,
      input:{input_state:sample.input_state,age_ms:sample.age_ms,request_ms:request,response_ms:response,epoch:sample.epoch,revision:sample.revision},
      screen:{activity:sample.activity,age_ms:sample.age_ms,request_ms:request,response_ms:response,epoch:sample.epoch,revision:sample.revision}};
    return validPreSubmitWitness(proof)?proof:fail('invalid_proof');
  } catch {return fail('read_error');}
}
