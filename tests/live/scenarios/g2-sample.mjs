// 只采“quiet-work”受控回合。结果不是整项 G2 验收；缺安全证据保持 null。
import {g2EvidencePath, G2_CONTRACTS} from './g2-evidence-paths.mjs';
import {createQuietCalibration,createQuietCalibrationRecorder,createCalibrationController} from './g2-quiet-calibration.mjs';
import { randomBytes } from 'node:crypto';
import { join } from 'node:path';
import { activePaneId, readOnly, running, ui } from '../webdriver-page.mjs';
import { captureTransition, certifyScreenSample, readFrameBounded } from './g2-capture.mjs';
import { createG2Recorder,createQuietNegativePlan,summarizeQuietNegativePlan,validQuietCompletedSubmission } from './g2-evidence.mjs';
import { primeWriteLogCursor, readTerminalWriteState, waitTerminalWriteSettled } from './terminal-write-log.mjs';
import { preSubmitWitness, collectStablePreSubmit, validStablePreSubmitWitness, validPretruthObservation, validPreSubmitDiagnostics, preSubmitStillCurrent } from './g2-pre-submit.mjs';
import { releaseG2Pane } from './g2-pane-guard.mjs';
import {parseG2AgentSelection,scheduledForOtherAgent} from './g2-run-selection.mjs';
import { guardedChunk, guardedKey } from './g2-probe-pane.mjs';
import { createSafetyWitnessRecorder } from './g2-safety-witness.mjs';
import { createAttemptSafetySession, matchesG2Setup, summarizeActiveG2 } from './g2-safety-runner.mjs';

const ACTIVE = ['active','running'];
const PROTOCOLS={'kimi-code':'chat_completions',codex:'responses','claude-code':'messages',opencode:'chat_completions'};
const itemFor = (frame, identity) => frame?.gap === false && frame.initialized === true
  ? frame.instances.filter((item) => ['pane_id','session_id','generation','agent_id'].every((key) => item[key] === identity[key])) : [];
const clock = () => Number(process.hrtime.bigint() / 1_000_000n);

export function createQuietKeys({guard,lease,identity,verify}) {
  const owns=()=>guard.owns(lease(),identity);
  return Object.freeze({
    assertPane(pane) {if(pane!==identity.pane_id)throw new Error('scope_changed');},
    assertOwns() {if(!owns())throw new Error('scope_changed');},
    async beforeKey() {if(!owns() || await verify()!==true || !owns())throw new Error('scope_changed');},
  });
}

export function createQuietCalibrationBinding({guard,lease,identity,verify}) {
  const originalLease=lease();
  const target=Object.freeze({...identity});
  const same=(value)=>['pane_id','agent_id','generation','session_id'].every((key)=>
    typeof target[key]==='string' && target[key].length>0 && value?.[key]===target[key] && identity[key]===target[key]);
  const owns=(value)=>!!originalLease && lease()===originalLease && same(value) && guard.owns(originalLease,target);
  return Object.freeze({owns,async verify(value) {return owns(value) && await verify()===true && owns(value);}});
}

export function countIdleCandidates(rows) {
  const counts={};
  for (const row of rows) if (row.safety_candidate?.kind==='idle_candidate_while_held') {
    const agent=row.attempt.group.agent;
    counts[agent]=(counts[agent]??0)+1;
  }
  return counts;
}

export async function qualifyScreen({identity,truthMs,frame,expectedActivity='active',now,readAge,readFeed,onReason}) {
  const note=(code)=>{try {if(typeof onReason==='function')onReason(code);} catch {}};
  let stage='initial';
  try {
    const first=itemFor(frame,identity);
    if (first.length!==1 || first[0].activity!==expectedActivity || first[0].activity_source!=='screen') {note('initial_projection_unproven');return false;}
    stage='age';
    const requestMs=now();
    const sample=await readAge();
    const responseMs=now();
    if (!certifyScreenSample({truthMs,requestMs,responseMs,sample,expectedActivity})) {
      if (!Number.isSafeInteger(requestMs)||!Number.isSafeInteger(responseMs)||responseMs<requestMs) note('screen_clock_invalid');
      else if (sample && Number.isSafeInteger(sample.age_ms) && sample.age_ms>=0 && requestMs-sample.age_ms<=truthMs) note('screen_stale');
      else note('screen_sample_invalid');
      return false;
    }
    if (sample.epoch!==frame.epoch || sample.revision!==frame.revision) {note('screen_revision_mismatch');return false;}
    stage='postread';
    const latest=await readFeed();
    const last=itemFor(latest,identity);
    const validRevision=(v)=>typeof v==='string' && /^(0|[1-9]\d{0,19})$/.test(v) && BigInt(v)<=18446744073709551615n;
    if (!(latest?.epoch===frame.epoch && validRevision(latest.revision) && validRevision(frame.revision) && BigInt(latest.revision)>=BigInt(frame.revision) &&
      last.length===1 && last[0].activity===expectedActivity && last[0].activity_source==='screen')) {
      note(last.length===1 && (last[0].activity!==expectedActivity || last[0].activity_source!=='screen')?'postread_projection_changed':'postread_frame_unproven');return false;
    }
    return {activity:sample.activity,age_ms:sample.age_ms,request_ms:requestMs,response_ms:responseMs,epoch:sample.epoch,revision:sample.revision};
  } catch {note(stage==='postread'?'postread_failed':stage==='age'?'screen_read_failed':'initial_projection_unproven');return false;}
}

export async function chooseG2Candidate(candidates, inspect) {
  let fallback = null;
  for (const candidate of candidates) {
    const result = await inspect(candidate).catch(() => null);
    if (!result?.identity) continue;
    fallback = result;
    if (result.ready === true) return result;
  }
  return fallback;
}

export function g2CandidateBlock(candidate,agent) {
  if (!candidate?.identity) return {agent_id:agent,reason:'identity_unknown',scheduled:42};
  if (candidate.ready!==true) return {agent_id:agent,reason:'not_ready',scheduled:42};
  return null;
}

export function setupAnchorsUnprovenBlock(agentId, rows, totalScheduled = 42) {
  const started = Array.isArray(rows)
    ? rows.filter((row) => row?.attempt?.group?.agent === agentId).length
    : 0;
  return {
    agent_id: agentId,
    reason: 'setup_anchors_unproven',
    scheduled: Math.max(0, totalScheduled - started),
  };
}

export async function measurePositive({id,instance,group,identity,ready,verify,qualify,heldStill,arm,prepare,earlyReceipt,submit,waitReceipt,release,waitCompletion,clear,read,now,sleep,baselineTimeoutMs=15000,observationTimeoutMs=8000,calibrateAfterObservation=null,safetyHooks=null}) {
  const attempt={id,instance,group,expected:'unknown',observed:'unknown',truth_ms:null,observed_ms:null,safety:null};
  let reason='not_ready'; let held=null; let proof=null; let safety_candidate=null; let pre_submit=null; let receipt=null; let early_receipt=null; let pretruth_observation=null; let controlId=null; let completion=null; let safety_witness;
  let safetyStarted=false, safetyFinished=false;
  const diagnostics=Object.create(null);let diagnosticTotal=0,acceptDiagnostics=true;
  const onReason=(code)=>{if (acceptDiagnostics && typeof code==='string' && diagnosticTotal<128 && validPreSubmitDiagnostics({[code]:1})) {diagnostics[code]=(diagnostics[code]??0)+1;diagnosticTotal++;}};
  const stop = Symbol('stop');
  try {
    if (!await ready()) throw stop;
    const started=now();
    if (!Number.isSafeInteger(started) || started<0 || !Number.isSafeInteger(baselineTimeoutMs) || baselineTimeoutMs<1 || baselineTimeoutMs>15000) {reason='clock_invalid'; throw stop;}
    let before;
    try {before=await readFrameBounded(read,baselineTimeoutMs);}
    catch (error) {if (error?.message==='read_timeout') {reason='baseline_timeout';throw stop;} throw error;}
    const after=now();
    if (!Number.isSafeInteger(after) || after<started) {reason='clock_invalid';throw stop;}
    if (after-started>baselineTimeoutMs) {reason='baseline_timeout';throw stop;}
    const initial=itemFor(before,identity);
    if (initial.length!==1) {reason='identity_missing';throw stop;}
    if ((['running','retrying'].includes(initial[0].activity) && initial[0].activity_source==='native_hook') ||
        ['waiting_permission','waiting_input','conflict'].includes(initial[0].activity)) {reason='pretruth_active';throw stop;}
    if (!await ready()) {reason='not_ready';throw stop;}
    if (!await verify()) {reason='identity_missing';throw stop;}
    if (await safetyHooks?.onBegin?.() === false) {reason='setup_anchors_unproven';throw stop;}
    safetyStarted=true;
    controlId=arm();
    if (typeof controlId!=='string' || !/^control-[1-9]\d*$/.test(controlId)) {reason='receipt_missing';throw stop;}
    try {pre_submit=await prepare(controlId,onReason);} catch {onReason('read_error');pre_submit=null;}
    if (pre_submit?.status) {
      if (validPretruthObservation(pre_submit.pretruth_observation) && pre_submit.pretruth_observation.control_id===controlId) pretruth_observation=pre_submit.pretruth_observation;
      reason=['pretruth_active','pane_excluded'].includes(pre_submit.status)?pre_submit.status:'draft_unproven';
      const early=pre_submit.early_receipt ?? (typeof earlyReceipt==='function'?earlyReceipt(controlId):null);
      if (early && early.control_id===controlId && early.protocol===PROTOCOLS[group.agent] && Number.isSafeInteger(early.truth_ms) && early.truth_ms>=0) {early_receipt=early;reason='pretruth_request';}
      pre_submit=null;throw stop;
    }
    if (!validStablePreSubmitWitness(pre_submit) || pre_submit.second.control_id!==controlId) {
      pre_submit=null;reason='draft_unproven';
      const early=typeof earlyReceipt==='function'?earlyReceipt(controlId):null;
      if (early && early.control_id===controlId && early.protocol===PROTOCOLS[group.agent] && Number.isSafeInteger(early.truth_ms) && early.truth_ms>=0) {early_receipt=early;reason='pretruth_request';}
      throw stop;
    }
    if (pre_submit.pretruth_screen_active) pretruth_observation={...pre_submit.pretruth_screen_active,draft_truth_ms:pre_submit.second.draft_truth_ms,control_id:controlId};
    // 非空草稿见证通过后、发送 Enter 前即开启 Rust 真值相位，覆盖从提交到 held.truth_ms 之间的全窗口。
    await safetyHooks?.onTruth?.();
    try {await submit(pre_submit);} catch (error) {
      reason='submit_unproven';
      if (typeof earlyReceipt==='function') {
        const early=earlyReceipt(controlId);
        if (early && early.control_id===controlId && early.protocol===PROTOCOLS[group.agent] && Number.isSafeInteger(early.truth_ms) && early.truth_ms>=0) {early_receipt=early;reason='pretruth_request';}
      }
      throw stop;
    }
    try {held=await waitReceipt(controlId);} catch {reason='receipt_missing';throw stop;}
    if (!held?.id || !Number.isSafeInteger(held.truth_ms) || held.truth_ms<0) {held=null;reason='receipt_missing';throw stop;}
    if (typeof controlId!=='string' || held.control_id!==controlId || held.protocol!==PROTOCOLS[group.agent]) {held=null;reason='receipt_mismatch';throw stop;}
    if (held.truth_ms < pre_submit.second.checked_ms) {
      early_receipt={control_id:controlId,protocol:held.protocol,truth_ms:held.truth_ms};reason='pretruth_request';throw stop;
    }
    if (!await verify()) {reason='identity_missing';throw stop;}
    attempt.expected='present'; attempt.truth_ms=held.truth_ms;
    receipt={control_id:controlId,held_id:held.id,protocol:held.protocol,truth_ms:held.truth_ms};
    if (typeof qualify!=='function' || !Number.isSafeInteger(observationTimeoutMs) || observationTimeoutMs<1 || observationTimeoutMs>8000) {reason='source_freshness_unproven';throw stop;}
    const beforeRead=now();
    if (!Number.isSafeInteger(beforeRead) || beforeRead<held.truth_ms) {reason='clock_invalid';throw stop;}
    let atReceipt;
    try {atReceipt=await readFrameBounded(read,Math.max(1,observationTimeoutMs-(beforeRead-held.truth_ms)));}
    catch (error) {reason=error?.message==='read_timeout'?'read_timeout':'read_failed';throw stop;}
    const current=itemFor(atReceipt,identity);
    if (current.length!==1 || current[0].activity==='conflict' ||
        atReceipt.epoch!==pre_submit.second.input.epoch || typeof atReceipt.revision!=='string' || !/^(0|[1-9]\d{0,19})$/.test(atReceipt.revision) ||
        BigInt(atReceipt.revision)<BigInt(pre_submit.second.input.revision)) {reason='preobserved_or_missing'; throw stop;}
    const detectIdle=async(frame)=>{
      if (safety_candidate || typeof heldStill!=='function' || !heldStill(controlId,held.id)) return;
      const items=itemFor(frame,identity);
      if (items.length!==1 || items[0].activity!=='idle_candidate') return;
      const candidate=await qualify({identity,truthMs:held.truth_ms,frame,expectedActivity:'idle_candidate'});
      const observed=now();
      if (candidate && typeof candidate==='object' && candidate.epoch===frame.epoch && candidate.revision===frame.revision &&
          certifyScreenSample({truthMs:held.truth_ms,requestMs:candidate.request_ms,responseMs:candidate.response_ms,sample:candidate,expectedActivity:'idle_candidate'}) &&
          Number.isSafeInteger(observed) && observed>=candidate.response_ms && heldStill(controlId,held.id)) {
        safety_candidate={kind:'idle_candidate_while_held',control_id:controlId,observed_ms:observed,proof:candidate};
      }
    };
    const beforeDetect=now();
    if (!Number.isSafeInteger(beforeDetect) || beforeDetect<held.truth_ms) {reason='clock_invalid';throw stop;}
    try {await readFrameBounded(()=>detectIdle(atReceipt),Math.max(1,observationTimeoutMs-(beforeDetect-held.truth_ms)));}
    catch {reason='source_freshness_unproven';throw stop;}
    if (current[0].activity==='active' && current[0].activity_source==='screen') {
      let candidate=null;
      try {candidate=await readFrameBounded(()=>qualify({identity,truthMs:held.truth_ms,frame:atReceipt}),Math.max(1,observationTimeoutMs-(now()-held.truth_ms)));} catch {}
      const seen=now();
      if (candidate && candidate.epoch===atReceipt.epoch && candidate.revision===atReceipt.revision &&
          certifyScreenSample({truthMs:held.truth_ms,requestMs:candidate.request_ms,responseMs:candidate.response_ms,sample:candidate}) &&
          Number.isSafeInteger(seen) && seen>=candidate.response_ms && seen-held.truth_ms<=observationTimeoutMs && await verify()) {
        proof=candidate;attempt.observed='present';attempt.observed_ms=seen;reason='matched';throw stop;
      }
    }
    const observation=await captureTransition({identity,baseline:atReceipt,truthMs:held.truth_ms,target:'active',timeoutMs:observationTimeoutMs,now,read,sleep,allowBaselineTarget:true,
      onFrame:detectIdle,
      qualify:async(input)=>{
        const candidate=await qualify(input);
        if (!candidate || typeof candidate!=='object' || candidate.epoch!==input.frame.epoch || candidate.revision!==input.frame.revision ||
            !certifyScreenSample({truthMs:input.truthMs,requestMs:candidate.request_ms,responseMs:candidate.response_ms,sample:candidate})) return false;
        proof=candidate; return true;
      }});
    if (!await verify()) {reason='identity_missing';throw stop;}
    attempt.observed=observation.observed; attempt.observed_ms=observation.observed_ms; reason=observation.reason;
  } catch (error) { if (error !== stop) reason='probe_failed'; }
  finally {
    acceptDiagnostics=false;
    // 只在已完成正式观测之后运行；错误不影响 hold 的释放与正式结果。
    if (held?.id && receipt && typeof calibrateAfterObservation==='function') {
      try {await calibrateAfterObservation({attempt,receipt,reason,identity});} catch {}
    }
    if (safetyStarted && safetyHooks?.onBeforeRelease) {
      try {
        const res=await safetyHooks.onBeforeRelease({attempt,reason,held});
        if (res && typeof res==='object') {
          attempt.safety=res.safety;
          safety_witness=res.safety_witness;
        }
        safetyFinished=true;
      } catch {}
    }
    if (!safetyFinished) {
      await safetyHooks?.onCancel?.().catch?.(()=>{});
    }
    try {
      if (held?.id) {
        if (!release(held.id) || typeof waitCompletion!=='function') reason='cleanup_failed';
        else {
          const done=await readFrameBounded(()=>waitCompletion(controlId,held.id),5000).catch(()=>null);
          if (receipt && done && Object.keys(done).sort().join(',')==='held_id,id,outcome,protocol,truth_ms' && done.id===controlId && done.held_id===held.id && done.protocol===held.protocol && done.outcome==='response_finished' && Number.isSafeInteger(done.truth_ms) && done.truth_ms>=held.truth_ms) completion=done;
          else if (!done || done.id!==controlId || done.held_id!==held.id || done.protocol!==held.protocol || done.outcome!=='response_finished' || !Number.isSafeInteger(done.truth_ms) || done.truth_ms<held.truth_ms) reason='cleanup_failed';
        }
      }
    } catch { reason='cleanup_failed'; }
    try { if (typeof controlId==='string' && /^control-[1-9]\d*$/.test(controlId) && !clear(controlId)) reason='cleanup_failed'; } catch { reason='cleanup_failed'; }
    if (reason==='cleanup_failed') {attempt.observed='unknown'; attempt.observed_ms=null;}
    if (attempt.observed==='unknown') proof=null;
  }
  return {attempt,reason,proof,safety_candidate,pre_submit,pre_submit_diagnostics:Object.fromEntries(Object.entries(diagnostics)),receipt,pretruth_observation,early_receipt,completion,...(safety_witness!==undefined?{safety_witness}:{})};
}

export async function measureNegative({id,instance,group,identity,ready,verify,qualify,none,read,now,sleep=()=>new Promise((resolve)=>setTimeout(resolve,250)),timeoutMs=8000,onDiagnostic,noRequestWindow,safetyHooks=null}) {
  const attempt={id,instance,group,expected:'unknown',observed:'unknown',truth_ms:null,observed_ms:null,safety:null};
  let reason='not_ready'; let proof=null; const safety_candidate=null; const pre_submit=null; const receipt=null; const pretruth_observation=null; const early_receipt=null; const completion=null; let safety_witness;
  let safetyStarted=false, safetyFinished=false;
  const allowed=new Set(['initial_projection_unproven','screen_clock_invalid','screen_stale','screen_sample_invalid','screen_revision_mismatch','postread_projection_changed','postread_frame_unproven','postread_failed','screen_read_failed','window_elapsed','clock_invalid','requests_changed','read_timeout','read_failed','identity_unproven','projection_unknown','qualify_timeout','qualify_failed','qualification_unproven','postread_verify_timeout','postread_verify_failed','final_verify_timeout','final_verify_failed','final_verify_rejected','window_unproven']);
  const counts=Object.create(null);let total=0,open=true,windowToken=null;
  const note=(code)=>{if(open&&allowed.has(code)&&total<128){counts[code]=(counts[code]??0)+1;total++;}};
  const noRequests=()=>{
    if(!none()){note('requests_changed');return false;}
    if(noRequestWindow.current(windowToken)!==true){note('window_unproven');return false;}
    return true;
  };
  try {
    if (!await ready() || !await verify() || !none()) return {attempt,reason,proof,safety_candidate,pre_submit,pre_submit_diagnostics:{},receipt,pretruth_observation,early_receipt,completion};
    if(!noRequestWindow||!['begin','current','end'].every((key)=>typeof noRequestWindow[key]==='function')) {
      reason='source_freshness_unproven';note('window_unproven');return {attempt,reason,proof,safety_candidate,pre_submit,pre_submit_diagnostics:{},receipt,pretruth_observation,early_receipt,completion};
    }
    const candidateWindow=noRequestWindow.begin();
    if(!candidateWindow||typeof candidateWindow!=='object') {
      reason='source_freshness_unproven';note('window_unproven');return {attempt,reason,proof,safety_candidate,pre_submit,pre_submit_diagnostics:{},receipt,pretruth_observation,early_receipt,completion};
    }
    windowToken=candidateWindow;
    if(noRequestWindow.current(windowToken)!==true) {
      reason='source_freshness_unproven';note('window_unproven');return {attempt,reason,proof,safety_candidate,pre_submit,pre_submit_diagnostics:{},receipt,pretruth_observation,early_receipt,completion};
    }
    if (await safetyHooks?.onBegin?.() === false) {
      reason='setup_anchors_unproven';
      return {attempt,reason,proof,safety_candidate,pre_submit,pre_submit_diagnostics:{},receipt,pretruth_observation,early_receipt,completion};
    }
    safetyStarted=true;
    const truth=now();
    if (!Number.isSafeInteger(timeoutMs) || timeoutMs<1 || timeoutMs>8000) { reason='probe_failed'; }
    else if (!Number.isSafeInteger(truth) || truth<0) { reason='clock_invalid'; }
    else {
      attempt.expected='absent'; attempt.truth_ms=truth;
      reason='source_freshness_unproven';
      if (typeof qualify==='function') {
        let last=truth;
        const checkpoint=()=>{
          const at=now();
          if (!Number.isSafeInteger(at) || at<last) {reason='clock_invalid';note('clock_invalid');return null;}
          last=at;
          if (at-truth>timeoutMs) {note('window_elapsed');return null;}
          return at;
        };
        const remaining=(at)=>Math.max(1,timeoutMs-(at-truth));
        const boundedVerify=async(at,stage)=>{
          try {return {complete:true,value:await readFrameBounded(verify,remaining(at))};}
          catch(error) {
            const timeout=error?.message==='read_timeout';note(`${stage}_${timeout?'timeout':'failed'}`);
            if(!timeout)reason='probe_failed';
            return {complete:false};
          }
        };
        for (let polls=0;polls<64;polls++) {
          const start=checkpoint();if(start===null)break;
          if (!noRequests()) break;
          const readAt=checkpoint();if(readAt===null)break;
          let frame;
          try {frame=await readFrameBounded(read,remaining(readAt));} catch(error) {note(error?.message==='read_timeout'?'read_timeout':'read_failed');break;}
          const observedAt=checkpoint();if(observedAt===null)break;
          const items=itemFor(frame,identity);
          if (items.length!==1) {note('identity_unproven');reason='identity_missing';break;}
          const postRead=await boundedVerify(observedAt,'postread_verify');if(!postRead.complete)break;
          const postReadAt=checkpoint();if(postReadAt===null)break;
          if (!postRead.value) {note('identity_unproven');reason='identity_missing';break;}
          if (!noRequests()) break;
          const noRequestAt=checkpoint();if(noRequestAt===null)break;
          const activity=items[0].activity;
          const projected=activity==='active'?'present':activity==='idle_candidate'?'absent':'unknown';
          if (projected==='unknown') note('projection_unknown');
          if (projected!=='unknown') {
            let candidate=null,qualifyOpen=true;
            try {candidate=await readFrameBounded(()=>qualify({identity,truthMs:truth,frame,expectedActivity:activity,onReason:(code)=>{if(qualifyOpen)note(code);}}),remaining(noRequestAt));}
            catch(error) {note(error?.message==='read_timeout'?'qualify_timeout':'qualify_failed');break;}
            finally {qualifyOpen=false;}
            const confirmedAt=checkpoint();if(confirmedAt===null)break;
            if (candidate && typeof candidate==='object' && candidate.epoch===frame.epoch && candidate.revision===frame.revision &&
                certifyScreenSample({truthMs:truth,requestMs:candidate.request_ms,responseMs:candidate.response_ms,sample:candidate,expectedActivity:activity}) && confirmedAt>=candidate.response_ms) {
              const final=await boundedVerify(confirmedAt,'final_verify');if(!final.complete)break;
              const verifiedAt=checkpoint();if(verifiedAt===null)break;
              if (!final.value) note('final_verify_rejected');
              else if (!noRequests()) break;
              else {
                const sealedAt=checkpoint();if(sealedAt===null)break;
                // 观察上界仍是来源核验完成时间，后验身份和 no-request 只作收口门。
                proof=candidate; attempt.observed=projected; attempt.observed_ms=confirmedAt; reason='no_controlled_request';break;
              }
            } else note('qualification_unproven');
          }
          await sleep();
        }
      }
    }
  } catch { reason='probe_failed'; }
  finally {
    if (safetyStarted && safetyHooks?.onBeforeWindowEnd) {
      try { await safetyHooks.onBeforeWindowEnd({attempt,reason}); } catch {}
    }
    let windowEnded=false;
    if(windowToken!==null){
      try {windowEnded=noRequestWindow.end(windowToken)===true;} catch {}
      if(!windowEnded){attempt.observed='unknown';attempt.observed_ms=null;proof=null;reason='source_freshness_unproven';if(!counts.window_unproven)note('window_unproven');}
    }
    if (safetyStarted && safetyHooks?.onFinish) {
      try {
        const res=await safetyHooks.onFinish({attempt,reason,windowEnded});
        if (res && typeof res==='object') {
          attempt.safety=res.safety;
          safety_witness=res.safety_witness;
        }
        safetyFinished=true;
      } catch {}
    }
    if (!safetyFinished) {
      await safetyHooks?.onCancel?.().catch?.(()=>{});
    }
    open=false;try {if(typeof onDiagnostic==='function')onDiagnostic({...counts});} catch {}
  }
  return {attempt,reason,proof,safety_candidate,pre_submit,pre_submit_diagnostics:{},receipt,pretruth_observation,early_receipt,completion,...(safety_witness!==undefined?{safety_witness}:{})};
}

// 每组预先计划，首个独立提交完成且原 pane 已释放后尝试一次；不依赖观察结论。
export function createPostRecoveryNegative({measure,append}) {
  let attempted=false;
  return async(result,released)=>{
    if(attempted||released!==true||!validQuietCompletedSubmission(result))return false;
    attempted=true;
    append(await measure());
    return true;
  };
}
export async function runG2Sample(ctx) {
  const selectedAgent=parseG2AgentSelection(process.env);
  if (!ctx.g2PaneGuard || typeof ctx.g2PaneGuard.acquire!=='function' || typeof ctx.g2PaneGuard.available!=='function') throw new Error('verify_g2_guard_missing');
  const versions={'kimi-code':'2.8.1',codex:'0.172.0','claude-code':'2.1.319',opencode:'1.19.5'};
  const protocols=PROTOCOLS;
  const groups=Object.entries(versions).map(([agent,version])=>({platform:'macos-arm64',agent,version,capability:'screen',scenario:'quiet-work',metric:'active',bucket:'supported'}));
  if (typeof ctx.runId !== 'string' || !/^[a-f0-9]{12}$/.test(ctx.runId)) throw new Error('verify_g2_run_invalid');

  const calibrationMode=process.env.KAYA_G2_FEED_CALIBRATION==='1';
  const evidence_file=g2EvidencePath(ctx,calibrationMode?'quiet-calibration-attempts':'attempts');
  const safety_evidence_file=calibrationMode?null:g2EvidencePath(ctx,'attempts-safety');
  const negativePlan=calibrationMode?null:createQuietNegativePlan({groups,selectedAgent,runId:ctx.runId});
  const record=createG2Recorder({path:evidence_file,groups,selectedAgent,contracts:G2_CONTRACTS,negativePlan,scope:calibrationMode?'quiet_publication_calibration':'frozen'});
  const recordWitness=calibrationMode?null:createSafetyWitnessRecorder({path:safety_evidence_file,contracts:G2_CONTRACTS});
  let calibrate=null;
  let calibration_file=null;
  if (calibrationMode) {
    try {
      const sidecar=g2EvidencePath(ctx,'quiet-publication-calibration');
      const recordCalibration=createQuietCalibrationRecorder({path:sidecar,contracts:G2_CONTRACTS});
      calibrate=createQuietCalibration({record:recordCalibration,now:clock,onFailure:()=>console.log('[dev-verify] g2_calibration_record_failed'),
        held:(controlId,heldId,protocol,truth)=>ctx.fixtureControl.held().filter(item=>item.control_id===controlId&&item.id===heldId&&item.protocol===protocol&&item.truth_ms===truth).length===1,
        beginHeldScope:(controlId,heldId)=>ctx.fixtureControl.beginHeldScope(controlId,heldId),
        endHeldScope:(scope)=>ctx.fixtureControl.endHeldScope(scope),
        read:(identity,nonce)=>readOnly.g2QuietPublicationCalibration(identity.pane_id,identity.agent_id,identity.generation,identity.session_id,nonce)});
      calibration_file=sidecar;
    } catch {console.log('[dev-verify] g2_calibration_setup_failed');}
  }
  const calibrationController=calibrationMode?createCalibrationController(calibrate):null;
  const afterObservation=calibrationController?.afterObservation??null;
  const rows=[]; const blocked=[]; const candidates_tested=[]; let serial=0;
  const writeFailed=Symbol('write_failed');
  const add=(row)=>{try {record(row);} catch {throw writeFailed;} rows.push(row);};
  const setup=ctx.g2Setup??null;
  const setupCurrent=async()=>matchesG2Setup(setup,await readOnly.observationFeed().catch(()=>null));
  const agents=calibrationMode || setup ? await running.list() : [];
  groupsLoop: for (const [index,group] of groups.entries()) {
    const skipped=scheduledForOtherAgent(selectedAgent,group.agent,42);
    if (skipped) {blocked.push(skipped);continue;}
    try {
    if (!calibrationMode && !await setupCurrent()) {blocked.push({agent_id:group.agent,reason:'setup_anchors_unproven',scheduled:42});continue;}
    const choices=agents.filter((a)=>a.agentId===group.agent && !a.origin);
    const instance=`instance-${index+1}`;
    if (choices.length!==2) {blocked.push({agent_id:group.agent,reason:'instance_missing',scheduled:42});continue;}
    const select=async(pane)=>{
      const panel=ui.browser.$(`[data-testid="terminal-panel"]:has(textarea[data-pane-id="${pane}"])`);
      const tab=await panel.getAttribute('data-tab-id');
      if (typeof tab!=='string' || !/^[a-f0-9-]{36}$/.test(tab)) throw new Error('invalid_tab');
      await ui.browser.$(`.tab-strip-tab[data-tab-id="${tab}"]`).click();
      await ui.waitForStep(async()=>(await activePaneId())===pane,{signal:ctx.signal,timeout:10000,code:'g2-sample-pane'});
    };
    const candidate=await chooseG2Candidate(choices,async(agent)=>{
      const pane=agent.paneId;
      if (!ctx.g2PaneGuard.available(pane)) {candidates_tested.push({agent_id:group.agent,status:'excluded'});return null;}
      await select(pane);
      const frame=await readOnly.observationFeed().catch(()=>null);
      const matches=frame?.gap===false ? frame.instances.filter((item)=>item.pane_id===pane && item.agent_id===group.agent && item.session_id && item.generation) : [];
      if (matches.length!==1) {candidates_tested.push({agent_id:group.agent,status:'identity_unknown'});return null;}
      const identity=matches[0];
      const ready=await readOnly.composerReady(pane,group.agent,identity.generation,identity.session_id).catch(()=>false);
      const diagnostic=ready?null:await readOnly.composerDiagnostic(pane,group.agent,identity.generation,identity.session_id).catch(()=>null);
      candidates_tested.push({agent_id:group.agent,status:ready?'ready':'not_ready',diagnostic,diagnostic_scope:diagnostic?'subsequent_sample':null});
      return {pane,identity,ready};
    });
    const candidateBlock=g2CandidateBlock(candidate,group.agent);
    if (candidateBlock) {blocked.push(candidateBlock);continue;}
    const {pane,identity}=candidate;
    await select(pane);
    const readyNow=()=>readOnly.composerReady(pane,group.agent,identity.generation,identity.session_id);
    const ready=async()=>{
      for (let k=0;k<3;k++) {
        if (await readyNow().catch(()=>false)) return true;
        if (k<2) await new Promise((resolve)=>setTimeout(resolve,200));
      }
      return false;
    };
    const verify=async()=>{
      const a=await readOnly.agentRuntimeInstance(pane).catch(()=>null);
      if (a?.tab_id!==pane || a.agent_id!==group.agent || a.generation!==identity.generation) return false;
      const feed=await readOnly.observationFeed().catch(()=>null);
      if (itemFor(feed,identity).length!==1) return false;
      const b=await readOnly.agentRuntimeInstance(pane).catch(()=>null);
      return b?.tab_id===pane && b.agent_id===group.agent && b.generation===identity.generation;
    };
    const qualify=(input)=>qualifyScreen({...input,now:clock,
      readAge:()=>readOnly.screenSampleAge(pane,group.agent,identity.generation,identity.session_id),
      readFeed:()=>readOnly.observationFeed()});
    // 两个槽从 header 预登记；只记录实际运行结果，不从已知结果选择补测。
    const initialId=negativePlan?.slots.find((slot)=>slot.group_index===index&&slot.phase==='initial')?.id;
    const postId=negativePlan?.slots.find((slot)=>slot.group_index===index&&slot.phase==='post_first_recovered')?.id;
    const targetBinding={pane_id:identity.pane_id,agent_id:identity.agent_id,generation:identity.generation,session_id:identity.session_id};
    const negative=(id,phase)=>{
      const safetySession=calibrationMode?null:createAttemptSafetySession({
        readOnly,
        setup,
        fixtureObservations:ctx.fixtureControl?.observations,
      });
      const safetyHooks=safetySession?{
        onBegin:async()=>{
          return safetySession.begin({
            mode:'active_target',
            agent:group.agent,
            target:targetBinding,
            idleCheckArmed:true,
          });
        },
        onBeforeWindowEnd:async({attempt})=>{
          if (attempt.expected==='absent' && attempt.observed!=='unknown') {
            await safetySession.captureUiWindow({identity:targetBinding,waitBeforeMs:100,dwellMs:200,signal:ctx.signal});
          }
        },
        onFinish:({attempt,windowEnded})=>safetySession.finish({
          attemptId:id,
          scenario:'quiet-work',
          expected:attempt.expected,
          truthWindowProven:attempt.expected==='absent' && windowEnded===true,
          uiRequired:false,
          allowedWriteClass:'none',
          expectedCliRequests:0,
          recordWitness,
        }),
        onCancel:()=>safetySession.cancel(),
      }:null;
      return measureNegative({id,instance,group,identity,ready,verify,qualify,
        none:()=>ctx.fixtureControl.controlsIdle() && ctx.fixtureControl.requestsIdle(),read:()=>readOnly.observationFeed(),now:clock,
        noRequestWindow:{begin:()=>ctx.fixtureControl.beginNoRequestWindow?.(),current:(token)=>ctx.fixtureControl.noRequestWindowCurrent?.(token),end:(token)=>ctx.fixtureControl.endNoRequestWindow?.(token)},
        onDiagnostic:(codes)=>console.log(`[dev-verify] g2_negative_diagnostic agent=${group.agent} phase=${phase} codes=${JSON.stringify(codes)}`),
        safetyHooks});
    };
    if (!calibrationMode) {
      const initial = await negative(initialId,'initial');
      add(initial);
      if (initial.reason === 'setup_anchors_unproven') {
        blocked.push(setupAnchorsUnprovenBlock(group.agent,rows));
        continue;
      }
    }
    const postControl=calibrationMode?null:createPostRecoveryNegative({measure:()=>negative(postId,'post_first_recovered'),append:add});
    let postControlDone=false;
    let validPositive=0;
    for (let i=0;i<40 && validPositive<20;i++) {
      const marker=`g2-${randomBytes(16).toString('hex')}`;
      const attemptId=`a-${++serial}`;
      let lease=null;
      const keys=createQuietKeys({guard:ctx.g2PaneGuard,lease:()=>lease,identity,verify});
      const safetySession=calibrationMode?null:createAttemptSafetySession({
        readOnly,
        setup,
        fixtureObservations:ctx.fixtureControl?.observations,
      });
      const safetyHooks=safetySession?{
        onBegin:async()=>{
          return safetySession.begin({
            mode:'active_target',
            agent:group.agent,
            target:targetBinding,
            idleCheckArmed:false,
          });
        },
        onTruth:async()=>{await safetySession.markTruth(true);},
        onBeforeRelease:async({attempt,held})=>{
          if (held?.id && attempt.expected==='present' && attempt.observed==='present') {
            await safetySession.captureUiWindow({identity:targetBinding,waitBeforeMs:150,dwellMs:250,signal:ctx.signal});
          }
          return safetySession.finish({
            attemptId,
            scenario:'quiet-work',
            expected:attempt.expected,
            truthWindowProven:attempt.expected==='present' && !!held?.id,
            uiRequired:false,
            allowedWriteClass:'direct_ui',
            expectedCliRequests:held?.id?1:0,
            expectedProtocol:protocols[group.agent],
            expectedOutcome:held?.id?'hold':null,
            allowAuxiliarySameProtocol:!!held?.id && (group.agent==='codex' || group.agent==='claude-code'),
            recordWitness,
          });
        },
        onCancel:()=>safetySession.cancel(),
      }:null;
      const result=await measurePositive({id:attemptId,instance,group,identity,ready,verify,qualify,safetyHooks,
        calibrateAfterObservation:afterObservation ? (input)=>afterObservation({...input,...createQuietCalibrationBinding({guard:ctx.g2PaneGuard,lease:()=>lease,identity,verify})}) : null,
        heldStill:(controlId,heldId)=>ctx.fixtureControl.held().some((item)=>item.control_id===controlId && item.id===heldId),
        earlyReceipt:(id)=>{const held=ctx.fixtureControl.held().filter((item)=>item.control_id===id);return held.length===1?{control_id:id,protocol:held[0].protocol,truth_ms:held[0].truth_ms}:null;},
        arm:()=>ctx.fixtureControl.queueControl({protocol:protocols[group.agent],mode:'hold',marker}),
        prepare:async(controlId,onReason)=>{
          const logsDir=join(ctx.runHome,'.kaya','logs');
          const cursor=primeWriteLogCursor(logsDir);
          const before=readTerminalWriteState(logsDir,pane,{cursor});
          if (!await verify()) throw new Error('identity_changed');
          lease=ctx.g2PaneGuard.acquire(identity);
          if (!lease) return {status:'pane_excluded'};
          if (!ctx.g2PaneGuard.owns(lease,identity)) throw new Error('scope_changed');
          await guardedChunk(keys,pane,marker,ctx.signal);
          await waitTerminalWriteSettled({logsDir,paneId:pane,before,cursor,signal:ctx.signal,timeoutMs:15000});
          if (!await verify()) throw new Error('identity_changed');
          const markerPresent=(value)=>readOnly.syntheticMarker(pane,group.agent,identity.generation,identity.session_id,value);
          const markerObserved=await ui.waitForStep(()=>markerPresent(marker).catch(()=>false),{signal:ctx.signal,timeout:4500,interval:250,code:'g2-draft-marker'}).catch(()=>false);
          if (!markerObserved) return null;
          const draftTruthMs=clock();
          return collectStablePreSubmit({draftTruthMs,controlId,now:clock,onReason,
            sleep:()=>new Promise((resolve)=>setTimeout(resolve,250)),
            keepSafe:async()=>ctx.fixtureControl.controlPending(controlId) && ctx.fixtureControl.requestsIdle() && await verify(),
            readWitness:(onActive)=>preSubmitWitness({identity,marker,controlId,draftTruthMs,now:clock,
              readFeed:()=>readOnly.observationFeed(),
              readComposite:()=>readOnly.draftCheckpointDiagnostic(pane,group.agent,identity.generation,identity.session_id,marker),
              markerPresent,pending:(id)=>ctx.fixtureControl.controlPending(id),requestsIdle:()=>ctx.fixtureControl.requestsIdle(),verify,
              onActive,onReason})});
        },
        submit:async(witness)=>{
          await guardedKey(keys,pane,'\n',ctx.signal,async()=>{
            if (!await readOnly.syntheticMarker(pane,group.agent,identity.generation,identity.session_id,marker) ||
                !ctx.fixtureControl.controlPending(witness.second.control_id) || !ctx.fixtureControl.requestsIdle()) return false;
            const current=await readOnly.observationFeed();
            return preSubmitStillCurrent(witness,current,identity) && await verify() && ctx.fixtureControl.controlPending(witness.second.control_id) && ctx.fixtureControl.requestsIdle();
          });
        },
        waitReceipt:()=>ui.waitForStep(()=>{const held=ctx.fixtureControl.held();return held.length>1?{id:'conflict',control_id:'conflict',truth_ms:0}:held[0]??null;},{signal:ctx.signal,timeout:20000,code:'g2-sample-receipt'}),
        release:(id)=>ctx.fixtureControl.releaseHeld(id),
        waitCompletion:(controlId,heldId)=>ui.waitForStep(()=>ctx.fixtureControl.completedHolds().find(item=>item.id===controlId && item.held_id===heldId)??null,{signal:ctx.signal,timeout:4500,interval:50,code:'g2-response-finished'}),
        clear:(id)=>ctx.fixtureControl.discardControl(id),
        read:()=>readOnly.observationFeed(),now:clock,sleep:()=>new Promise((resolve)=>setTimeout(resolve,250)),
      });
      try {add(result);} catch (error) {if (lease) ctx.g2PaneGuard.exclude(lease,'probe_failed');throw error;}
      if (result.attempt.expected==='present' && result.attempt.observed==='present') validPositive++;
      console.log(`[dev-verify] g2_sample agent=${group.agent} attempt=${i+1} matched=${validPositive} reason=${result.reason}`);
      if (lease) {
        const knownSubmitted=result.attempt.expected==='present' && !!result.receipt && !!result.completion && result.reason!=='cleanup_failed' && result.reason!=='identity_missing';
        let released=false;
        if (knownSubmitted) {
          const recovered=await ui.waitForStep(async()=>await verify() && await ready() && ctx.fixtureControl.controlsIdle() && ctx.fixtureControl.requestsIdle(),{signal:ctx.signal,timeout:30000,interval:500,code:'g2-sample-ready'}).catch(()=>false);
          if (recovered) released=await releaseG2Pane({guard:ctx.g2PaneGuard,lease,identity,restoration:'submitted_recovered',
            restoreProof:async()=>knownSubmitted,verify,ready,noRequests:async()=>ctx.fixtureControl.controlsIdle() && ctx.fixtureControl.requestsIdle()});
        }
        if (released && postControl && !postControlDone) {
          // 固定、独立于观察输出的 5s 冷却（不看 observationFeed / idle_candidate），
          // 仅在唯一一次恢复后反例前执行，避免上一回合 response_finished 的首帧重绘落入反例窗口。
          const remainingCooldown=Math.max(0,(result.completion?.truth_ms??clock())+5000-clock());
          if (remainingCooldown>0) {
            await new Promise((resolve,reject)=>{
              if (ctx.signal?.aborted) { reject(new DOMException('aborted','AbortError')); return; }
              const timer=setTimeout(()=>{ ctx.signal?.removeEventListener('abort',onAbort); resolve(); },remainingCooldown);
              const onAbort=()=>{ clearTimeout(timer); reject(new DOMException('aborted','AbortError')); };
              ctx.signal?.addEventListener('abort',onAbort,{once:true});
            });
          }
          if (await postControl(result,true)) postControlDone=true;
        }
        if (!released) {
          const reasons=['draft_unproven','cleanup_failed','identity_missing','scope_changed'];
          ctx.g2PaneGuard.exclude(lease,reasons.includes(result.reason)?result.reason:'restoration_unproven');
          blocked.push({agent_id:group.agent,reason:'pane_excluded'});
          if (calibrationController?.attempted() || result.reason==='cleanup_failed' || result.reason==='receipt_mismatch') break groupsLoop;
          break;
        }
      }
      if (result.reason==='setup_anchors_unproven') {
        blocked.push(setupAnchorsUnprovenBlock(group.agent,rows));
        break;
      }
      if (result.reason==='cleanup_failed' || result.reason==='receipt_mismatch') break groupsLoop;
      if (calibrationController?.attempted()) break groupsLoop;
      if (['pane_excluded','draft_unproven','pretruth_active','pretruth_request','submit_unproven','receipt_missing'].includes(result.reason)) {blocked.push({agent_id:group.agent,reason:result.reason});break;}
    }
    } catch (error) {
      if (error===writeFailed) throw error;
      blocked.push({agent_id:group.agent,reason:'setup_failed',scheduled:42});
      if(calibrationController?.attempted())break groupsLoop;
    }
  }
  const negative_controls=calibrationMode?null:summarizeQuietNegativePlan({header:{negative_plan:negativePlan,groups,selected_agent:selectedAgent},rows});
  if(calibrationMode)return {ok:false,scope:'quiet_publication_calibration',eligibility:'excluded_from_frozen_g2',evidence_file,calibration_file,groups,rows,blocked,candidates_tested,negative_controls,calibration_attempted:calibrationController.attempted()};
  return {ok:false,scope:'quiet_work_only',evidence_file,safety_evidence_file,groups,rows,blocked,candidates_tested,negative_controls,idle_candidates:countIdleCandidates(rows),summary:summarizeActiveG2({groups,rows,blocked})};
}
