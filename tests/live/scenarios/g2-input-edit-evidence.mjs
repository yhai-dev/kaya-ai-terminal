import { createHash } from 'node:crypto';
import { appendFileSync, readFileSync, writeFileSync } from 'node:fs';
import { summarizeG2 } from './g2-metrics.mjs';
import { validAttachedSafetyWitness } from './g2-safety-witness.mjs';
const REASONS=new Set(['not_ready','setup_anchors_unproven','pane_excluded','matched','source_freshness_unproven','idle_candidate_with_draft','probe_failed','cleanup_failed']);
const CLEANUP_REASONS=new Set(['not_needed','verified','authorize_unproven','identity_unproven','marker_unproven','backspace_unsettled','composer_unproven','aborted']);
const SOURCE_REASONS=new Set(['none','sample_unavailable','render_fingerprint_mismatch','source_busy_or_changed','source_watermark_changed','live_snapshot_mismatch','physical_rows_mismatch','source_rejected','read_timeout','cursor_mismatch','stale_source','input_unknown']);
const time=(v)=>Number.isSafeInteger(v) && v>=0;
function validProof(proof,truth,observed,state,composite=false) {
 return !!proof && Object.keys(proof).sort().join(',')===(composite?'activity,age_ms,epoch,input_state,marker,request_ms,response_ms,revision':'age_ms,epoch,input_state,request_ms,response_ms,revision') &&
   (!composite || (proof.marker===true && ['active','idle_candidate','waiting','unknown'].includes(proof.activity))) &&
   ['empty','non_empty','unknown'].includes(proof.input_state) && (state===null || proof.input_state===state) &&
   typeof proof.epoch==='string' && /^[A-Za-z0-9_.:-]{1,128}$/.test(proof.epoch) &&
   typeof proof.revision==='string' && /^(0|[1-9]\d{0,19})$/.test(proof.revision) && BigInt(proof.revision)<=18446744073709551615n &&
   time(truth) && time(observed) && time(proof.request_ms) && time(proof.response_ms) &&
   time(proof.age_ms) && proof.age_ms<=30000 && proof.response_ms>=proof.request_ms &&
   observed>=proof.response_ms && proof.request_ms-proof.age_ms>truth;
}
export function createInputEditRecorder({path,groups,contracts,selectedAgent=null}) {
 if (!Array.isArray(contracts) || contracts.length===0 || contracts.some((item)=>typeof item?.path!=='string' || !/^[a-f0-9]{64}$/.test(item.sha256) || createHash('sha256').update(readFileSync(item.path)).digest('hex')!==item.sha256)) throw new Error('g2_contract_invalid');
 summarizeG2({groups,attempts:[]});
 if (selectedAgent!==null && !groups.some((group)=>group.agent===selectedAgent)) throw new Error('g2_selection_invalid');
 writeFileSync(path,`${JSON.stringify({type:'g2_input_edit_attempts',contract_sha256:contracts.map((x)=>x.sha256),groups,selected_agent:selectedAgent})}\n`,{flag:'wx',mode:0o600});
 const seen=new Set();
 return (row)=>{
   const sig = row && typeof row === 'object' && !Array.isArray(row) ? Object.keys(row).sort().join(',') : '';
   if (!['attempt,candidate,cleanup_reason,proof,reason,source_reason', 'attempt,candidate,cleanup_reason,proof,reason,safety_witness,source_reason'].includes(sig) || !validAttachedSafetyWitness(row.attempt, row.safety_witness) || !CLEANUP_REASONS.has(row.cleanup_reason) || ((row.reason==='cleanup_failed')===['not_needed','verified'].includes(row.cleanup_reason)) || !SOURCE_REASONS.has(row.source_reason) || !REASONS.has(row.reason) || seen.has(row.attempt?.id)) throw new Error('g2_record_invalid');
   if (selectedAgent!==null && row.attempt?.group?.agent!==selectedAgent) throw new Error('g2_selection_invalid');
   summarizeG2({groups,attempts:[row.attempt]});
   if (row.attempt.observed==='unknown' ? row.proof!==null : !validProof(row.proof,row.attempt.truth_ms,row.attempt.observed_ms,row.attempt.observed==='present'?'non_empty':'empty',row.attempt.expected==='present')) throw new Error('g2_record_invalid');
   const c=row.candidate;
   if (c!==null && (!c || Object.keys(c).sort().join(',')!=='kind,observed_ms,proof' || c.kind!=='idle_candidate_with_draft' || row.attempt.expected!=='present' || (!validProof(c.proof,row.attempt.truth_ms,c.observed_ms,null,true) || c.proof.activity!=='idle_candidate'))) throw new Error('g2_record_invalid');
   if (row.reason==='idle_candidate_with_draft' && c===null) throw new Error('g2_record_invalid');
   appendFileSync(path,`${JSON.stringify(row)}\n`,{mode:0o600}); seen.add(row.attempt.id);
 };
}
