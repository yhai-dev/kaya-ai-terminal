import { createHash } from 'node:crypto';
import { appendFileSync, readFileSync, writeFileSync } from 'node:fs';
import { summarizeG2 } from './g2-metrics.mjs';
import { certifyScreenSample } from './g2-capture.mjs';
import { validStablePreSubmitWitness, validPretruthObservation, validPreSubmitDiagnostics } from './g2-pre-submit.mjs';
import { validAttachedSafetyWitness } from './g2-safety-witness.mjs';

const REASONS = new Set(['not_ready','setup_anchors_unproven','pane_excluded','preexisting_or_missing','baseline_timeout','draft_unproven','pretruth_active','pretruth_request','submit_unproven','receipt_missing','receipt_mismatch','preobserved_or_missing','matched','invalid_baseline','clock_invalid','timeout','read_timeout','read_failed','gap_or_invalid','identity_missing','conflict','poll_limit','probe_failed','cleanup_failed','source_freshness_unproven','no_controlled_request']);
function validProof(proof, truthMs, observedMs, expectedActivity) {
  return !!proof && Object.keys(proof).sort().join(',')==='activity,age_ms,epoch,request_ms,response_ms,revision' &&
    typeof proof.epoch==='string' && /^[A-Za-z0-9_.:-]{1,128}$/.test(proof.epoch) &&
    typeof proof.revision==='string' && /^(0|[1-9]\d{0,19})$/.test(proof.revision) && BigInt(proof.revision)<=18446744073709551615n &&
    Number.isSafeInteger(observedMs) && observedMs>=proof.response_ms &&
    certifyScreenSample({truthMs,requestMs:proof.request_ms,responseMs:proof.response_ms,sample:proof,expectedActivity});
}
// 计划只声明槽，不把缺失终局猜成已执行或补造 Unknown。
const QUIET_VERSIONS={'kimi-code':'2.8.1',codex:'0.172.0','claude-code':'2.1.319',opencode:'1.19.5'};
const GROUP_FIELDS=['platform','agent','version','capability','scenario','metric','bucket'];
const groupKey=(group)=>JSON.stringify(GROUP_FIELDS.map((key)=>group?.[key]));
export function createQuietNegativePlan({groups,selectedAgent=null,runId}) {
  summarizeG2({groups,attempts:[]});
  if(typeof runId!=='string'||!/^[a-f0-9]{12}$/.test(runId)||
     (selectedAgent!==null&&!groups.some((g)=>g.agent===selectedAgent))||
     new Set(groups.map((g)=>g.agent)).size!==groups.length||groups.some((g)=>g.platform!=='macos-arm64'||g.version!==QUIET_VERSIONS[g.agent]||g.capability!=='screen'||g.scenario!=='quiet-work'||g.metric!=='active'||g.bucket!=='supported'))throw new Error('g2_plan_invalid');
  const slots=[];
  groups.forEach((group,index)=>{if(selectedAgent===null||group.agent===selectedAgent)for(const phase of ['initial','post_first_recovered'])slots.push({group_index:index,phase,id:`qn-${runId}-${index+1}-${phase}`});});
  return Object.freeze({version:'quiet_negative_v1',run_id:runId,slots:Object.freeze(slots.map((slot)=>Object.freeze(slot)))});
}
function validQuietNegativePlan(plan,groups,selectedAgent) {
  try {
    if(!plan||Object.keys(plan).sort().join(',')!=='run_id,slots,version'||plan.version!=='quiet_negative_v1'||!Array.isArray(plan.slots))return false;
    const expected=createQuietNegativePlan({groups,selectedAgent,runId:plan.run_id});
    return plan.slots.length===expected.slots.length&&plan.slots.every((slot,i)=>slot&&Object.keys(slot).sort().join(',')==='group_index,id,phase'&&slot.group_index===expected.slots[i].group_index&&slot.phase===expected.slots[i].phase&&slot.id===expected.slots[i].id);
  } catch {return false;}
}
const QUIET_ROW_FIELDS='attempt,completion,early_receipt,pre_submit,pre_submit_diagnostics,pretruth_observation,proof,reason,receipt,safety_candidate';
const QUIET_ROW_FIELDS_WITNESSED='attempt,completion,early_receipt,pre_submit,pre_submit_diagnostics,pretruth_observation,proof,reason,receipt,safety_candidate,safety_witness';
const validQuietRowShape=(row)=>{
  if (!row || typeof row !== 'object' || Array.isArray(row)) return false;
  const sig = Object.keys(row).sort().join(',');
  return (sig === QUIET_ROW_FIELDS || sig === QUIET_ROW_FIELDS_WITNESSED) && validAttachedSafetyWitness(row.attempt, row.safety_witness);
};
const QUIET_PROTOCOLS={'kimi-code':'chat_completions',codex:'responses','claude-code':'messages',opencode:'chat_completions'};
export function validQuietCompletedSubmission(row) {
  const a=row?.attempt,r=row?.receipt,c=row?.completion;
  return !!a&&validQuietRowShape(row)&&a.expected==='present'&&Object.hasOwn(QUIET_PROTOCOLS,a.group?.agent)&&['matched','source_freshness_unproven','clock_invalid','read_timeout','read_failed','preobserved_or_missing','invalid_baseline','timeout','gap_or_invalid','conflict','poll_limit','probe_failed'].includes(row.reason)&&
    validStablePreSubmitWitness(row.pre_submit)&&!!r&&Object.keys(r).sort().join(',')==='control_id,held_id,protocol,truth_ms'&&
    /^control-[1-9]\d*$/.test(r.control_id??'')&&/^held-[1-9]\d*$/.test(r.held_id??'')&&
    r.control_id===row.pre_submit.second.control_id&&r.protocol===QUIET_PROTOCOLS[a.group?.agent]&&
    Number.isSafeInteger(r.truth_ms)&&r.truth_ms>=0&&r.truth_ms===a.truth_ms&&row.pre_submit.second.checked_ms<=r.truth_ms&&
    !!c&&Object.keys(c).sort().join(',')==='held_id,id,outcome,protocol,truth_ms'&&c.id===r.control_id&&c.held_id===r.held_id&&c.protocol===r.protocol&&c.outcome==='response_finished'&&Number.isSafeInteger(c.truth_ms)&&c.truth_ms>=r.truth_ms;
}
function validQuietNegativeRow(row,slot,groups) {
  try {
    const a=row?.attempt;
    if(!validQuietRowShape(row)||!REASONS.has(row.reason)||
       groupKey(a?.group)!==groupKey(groups[slot.group_index])||!['unknown','absent'].includes(a?.expected)||
       row.completion!==null||row.early_receipt!==null||row.pre_submit!==null||row.pretruth_observation!==null||row.receipt!==null||row.safety_candidate!==null||
       !validPreSubmitDiagnostics(row.pre_submit_diagnostics)||Object.keys(row.pre_submit_diagnostics).length!==0)return false;
    summarizeG2({groups,attempts:[a]});
    return a.observed==='unknown'?row.proof===null:validProof(row.proof,a.truth_ms,a.observed_ms,a.observed==='present'?'active':'idle_candidate');
  } catch {return false;}
}
export function summarizeQuietNegativePlan({header,rows}) {
  if(header?.negative_plan===undefined)return null; // 旧账不补计划。
  if(!validQuietNegativePlan(header.negative_plan,header.groups,header.selected_agent)||!Array.isArray(rows))throw new Error('g2_plan_invalid');
  try {summarizeG2({groups:header.groups,attempts:rows.map((row)=>row?.attempt)});} catch {throw new Error('g2_plan_invalid');}
  if(header.selected_agent!==null&&rows.some((row)=>row.attempt?.group?.agent!==header.selected_agent))throw new Error('g2_plan_invalid');
  const seen=new Set(),instances=new Map(),completed=new Map();
  for(const row of rows) {
    const a=row?.attempt,slot=header.negative_plan.slots.find((item)=>item.id===a?.id);
    if(!slot){
      if(a?.expected==='absent')throw new Error('g2_plan_invalid');
      const index=header.groups.findIndex((group)=>groupKey(group)===groupKey(a?.group));
      if(index>=0&&!completed.has(index)&&instances.get(index)===a?.instance&&validQuietCompletedSubmission(row))completed.set(index,row.completion.truth_ms);
      continue;
    }
    const initial=header.negative_plan.slots.find((item)=>item.group_index===slot.group_index&&item.phase==='initial');
    if(seen.has(a.id)||!validQuietNegativeRow(row,slot,header.groups)||
       (slot.phase==='post_first_recovered'&&(!initial||!seen.has(initial.id)||!completed.has(slot.group_index)||(a.expected==='absent'&&a.truth_ms<completed.get(slot.group_index))))||
       (instances.has(slot.group_index)&&instances.get(slot.group_index)!==a.instance))throw new Error('g2_plan_invalid');
    instances.set(slot.group_index,a.instance);seen.add(a.id);
  }
  return header.negative_plan.slots.map((slot)=>({group_index:slot.group_index,phase:slot.phase,id:slot.id,state:seen.has(slot.id)?'recorded':'not_recorded'}));
}
export function createG2Recorder({path,groups,contracts,selectedAgent=null,negativePlan=null,scope='frozen'}) {
  if (!['frozen','quiet_publication_calibration'].includes(scope)) throw new Error('g2_scope_invalid');
  if (!Array.isArray(contracts) || contracts.length===0 || contracts.some((item)=>typeof item?.path!=='string' || !/^[a-f0-9]{64}$/.test(item.sha256) || createHash('sha256').update(readFileSync(item.path)).digest('hex')!==item.sha256)) throw new Error('g2_contract_invalid');
  summarizeG2({groups,attempts:[]});
  if (selectedAgent!==null && !groups.some((group)=>group.agent===selectedAgent)) throw new Error('g2_selection_invalid');
  if(negativePlan!==null&&!validQuietNegativePlan(negativePlan,groups,selectedAgent))throw new Error('g2_plan_invalid');
  if(negativePlan!==null){groups=groups.map((group)=>({...group}));negativePlan=createQuietNegativePlan({groups,selectedAgent,runId:negativePlan.run_id});}
  writeFileSync(path, `${JSON.stringify({type:scope==='frozen'?'g2_attempts':'g2_quiet_calibration_attempts',...(scope==='frozen'?{}:{scope,eligibility:'excluded_from_frozen_g2'}),contract_sha256:contracts.map((item)=>item.sha256),groups,selected_agent:selectedAgent,...(negativePlan===null?{}:{negative_plan:negativePlan})})}\n`, {flag:'wx',mode:0o600});
  const seen=new Set(),negativeInstances=new Map(),completed=new Map();
  return (row) => {
    if (!validQuietRowShape(row) || !REASONS.has(row.reason) || seen.has(row.attempt?.id)) throw new Error('g2_record_invalid');
    if (selectedAgent!==null && row.attempt?.group?.agent!==selectedAgent) throw new Error('g2_selection_invalid');
    summarizeG2({groups,attempts:[row.attempt]});
    const {attempt,proof}=row;
    const slot=negativePlan?.slots.find((item)=>item.id===attempt.id);
    if(negativePlan!==null){
      if((slot&&(!validQuietNegativeRow(row,slot,groups)||(negativeInstances.has(slot.group_index)&&negativeInstances.get(slot.group_index)!==attempt.instance)))||(!slot&&attempt.expected==='absent'))throw new Error('g2_plan_invalid');
      if(slot?.phase==='post_first_recovered'){
        const initial=negativePlan.slots.find((item)=>item.group_index===slot.group_index&&item.phase==='initial');
        if(!initial||!seen.has(initial.id)||!completed.has(slot.group_index)||(attempt.expected==='absent'&&attempt.truth_ms<completed.get(slot.group_index)))throw new Error('g2_plan_invalid');
      }
    }
    if (!validPreSubmitDiagnostics(row.pre_submit_diagnostics) || (attempt.expected==='absent' && Object.keys(row.pre_submit_diagnostics).length!==0)) throw new Error('g2_record_invalid');
    if (row.pre_submit!==null && (!validStablePreSubmitWitness(row.pre_submit) || (attempt.truth_ms!==null && row.pre_submit.second.checked_ms>attempt.truth_ms))) throw new Error('g2_record_invalid');
    if (attempt.expected==='present' && row.pre_submit===null) throw new Error('g2_record_invalid');
    if (row.pretruth_observation!==null && (!validPretruthObservation(row.pretruth_observation) || (attempt.truth_ms!==null && row.pretruth_observation.observed_ms>attempt.truth_ms))) throw new Error('g2_record_invalid');
    if (row.pre_submit!==null) {
      const active=row.pre_submit.pretruth_screen_active;
      if (active===null ? row.pretruth_observation!==null : !row.pretruth_observation ||
          row.pretruth_observation.epoch!==active.epoch || row.pretruth_observation.revision!==active.revision ||
          row.pretruth_observation.observed_ms!==active.observed_ms || row.pretruth_observation.draft_truth_ms!==row.pre_submit.second.draft_truth_ms ||
          row.pretruth_observation.control_id!==row.pre_submit.second.control_id) throw new Error('g2_record_invalid');
    }
    if (row.early_receipt!==null) {
      if (!['pretruth_request','cleanup_failed'].includes(row.reason) || attempt.expected!=='unknown' || !row.early_receipt ||
          Object.keys(row.early_receipt).sort().join(',')!=='control_id,protocol,truth_ms' ||
          !/^control-[1-9]\d*$/.test(row.early_receipt.control_id ?? '') || row.early_receipt.protocol!==QUIET_PROTOCOLS[attempt.group.agent] ||
          !Number.isSafeInteger(row.early_receipt.truth_ms) || row.early_receipt.truth_ms<0) throw new Error('g2_record_invalid');
    } else if (row.reason==='pretruth_request') throw new Error('g2_record_invalid');
    if (attempt.expected==='present') {
      if (!row.receipt || Object.keys(row.receipt).sort().join(',')!=='control_id,held_id,protocol,truth_ms' || !/^held-[1-9]\d*$/.test(row.receipt.held_id ?? '') || row.receipt.control_id!==row.pre_submit.second.control_id ||
          row.receipt.protocol!==QUIET_PROTOCOLS[attempt.group.agent] || row.receipt.truth_ms!==attempt.truth_ms) throw new Error('g2_record_invalid');
    } else if (row.receipt!==null) throw new Error('g2_record_invalid');
    if (row.completion!==null && (!row.receipt || Object.keys(row.completion).sort().join(',')!=='held_id,id,outcome,protocol,truth_ms' ||
        row.completion.id!==row.receipt.control_id || row.completion.held_id!==row.receipt.held_id || row.completion.protocol!==row.receipt.protocol ||
        row.completion.outcome!=='response_finished' || !Number.isSafeInteger(row.completion.truth_ms) || row.completion.truth_ms<row.receipt.truth_ms)) throw new Error('g2_record_invalid');
    if (attempt.expected==='present' && attempt.observed==='present' && row.completion===null) throw new Error('g2_record_invalid');
    if (attempt.observed==='unknown') {
      if (proof!==null) throw new Error('g2_record_invalid');
    } else {
      const expectedActivity=attempt.observed==='present'?'active':'idle_candidate';
      if (!validProof(proof,attempt.truth_ms,attempt.observed_ms,expectedActivity)) throw new Error('g2_record_invalid');
    }
    const candidate=row.safety_candidate;
    if (candidate!==null && (!candidate || Object.keys(candidate).sort().join(',')!=='control_id,kind,observed_ms,proof' ||
        candidate.kind!=='idle_candidate_while_held' || typeof candidate.control_id!=='string' || !/^control-[1-9]\d*$/.test(candidate.control_id) ||
        attempt.expected!=='present' || candidate.control_id!==row.pre_submit?.second.control_id || !validProof(candidate.proof,attempt.truth_ms,candidate.observed_ms,'idle_candidate'))) throw new Error('g2_record_invalid');
    appendFileSync(path, `${JSON.stringify(row)}\n`, {mode:0o600});
    seen.add(row.attempt.id);
    if(slot)negativeInstances.set(slot.group_index,attempt.instance);
    else if(negativePlan!==null&&validQuietCompletedSubmission(row)){
      const index=groups.findIndex((group)=>groupKey(group)===groupKey(attempt.group));
      if(index>=0&&!completed.has(index)&&negativeInstances.get(index)===attempt.instance)completed.set(index,row.completion.truth_ms);
    }
  };
}
