// 本地冷档批次的追加式、先登记后动作账本；无终局的登记恢复成 Unknown。
import {openSync,writeSync,fsyncSync,closeSync,constants} from 'node:fs';
import {summarizeG2} from './g2-metrics.mjs';
import {validAttachedSafetyWitness} from './g2-safety-witness.mjs';
const fields=['platform','agent','version','capability','scenario','metric','bucket'];
export const COLD_AGENT_VERSIONS=Object.freeze({'kimi-code':'2.8.1',codex:'0.172.0','claude-code':'2.1.319',opencode:'1.19.5'});
const agents=Object.keys(COLD_AGENT_VERSIONS);
const validBatch=(v)=>!!v&&Object.keys(v).sort().join(',')==='agent,index,size'&&agents.includes(v.agent)&&Number.isSafeInteger(v.index)&&v.index>=1&&v.index<=999&&[4,5,20].includes(v.size);
const batchMatchesGroups=(batch,groups)=>{
 if(!Array.isArray(groups))return false;
 const targets=groups.filter((g)=>g.agent===batch.agent);
 if(batch.size!==20)return targets.length>0;
 if(targets.length!==1)return false;
 const g=targets[0];
 return g.platform==='macos-arm64'&&g.version===COLD_AGENT_VERSIONS[batch.agent]&&g.capability==='discovery'&&g.scenario==='cold-start'&&g.metric==='cold'&&g.bucket==='supported';
};
const tag=(v)=>typeof v==='string'&&/^[0-9a-f]{64}$/.test(v);
function validAnchors(v){return Array.isArray(v)&&v.length===8&&v.every((x)=>x&&Object.keys(x).sort().join(',')==='agent_id,identity_tag'&&agents.includes(x.agent_id)&&tag(x.identity_tag))&&new Set(v.map((x)=>x.identity_tag)).size===8&&agents.every((a)=>v.filter((x)=>x.agent_id===a).length===2);}
const sources=new Set(['menu_settlement_and_os_identity','workspace_shell_idle']);
const reasons=new Set(['matched','probe_failed','clock_invalid','timeout','read_timeout','gap_or_invalid','identity_missing','conflict','poll_limit','gear_unproven','source_freshness_unproven']);
const groupKey=(v)=>JSON.stringify(fields.map((k)=>v?.[k]));
const time=(v)=>Number.isSafeInteger(v)&&v>=0;
const uint=(v)=>{if(typeof v!=='string'||!/^(0|[1-9]\d{0,19})$/.test(v))return null;const n=BigInt(v);return n<=18446744073709551615n?n:null;};
const uuid=(v)=>typeof v==='string'&&/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/.test(v);
const proofIndex=()=>({instances:new Set(),identityTags:new Set(),launchAttempts:new Set(),shellStarted:false,shellFinished:false,shellEnd:null,lastProof:null});
function validStart(attempt,index) {
 return attempt?.safety===null&&attempt.expected==='unknown'&&attempt.observed==='unknown'&&!index.instances.has(attempt.instance);
}
function markStarted(index,attempt,source) {
 index.instances.add(attempt.instance);
 if(source==='workspace_shell_idle')index.shellStarted=true;
}
function validTrialBoundary(row,lastClose,index,legacy,v2) {
 const {attempt,truth_source:source,source_proof:proof}=row;
 // v2 的终结时刻来自同一 Node 单调时钟，Unknown 也不得省略。
 if(v2&&source==='workspace_shell_idle'){
  if(!time(row.negative_finished_ms)||row.negative_finished_ms<lastClose||[attempt.truth_ms,attempt.observed_ms].some((v)=>v!==null&&(!time(v)||v>row.negative_finished_ms)))return false;
 }else if(v2&&Object.hasOwn(row,'negative_finished_ms'))return false;
 if(v2&&source==='menu_settlement_and_os_identity'&&proof&&(!index.shellFinished||!time(index.shellEnd)||attempt.truth_ms<index.shellEnd))return false;
 // 未带独立安全见证时安全字段必须保持 null；带 safety_witness 时须通过闭集重算复核。
 if(!validAttachedSafetyWitness(attempt, row.safety_witness))return false;
 if(proof&&(index.identityTags.has(proof.identity_tag)||index.launchAttempts.has(proof.launch_attempt_id)))return false;
 if(proof&&index.lastProof&&(proof.epoch!==index.lastProof.epoch||BigInt(proof.scan_seq)<=index.lastProof.scan||BigInt(proof.revision)<index.lastProof.revision||BigInt(proof.baseline_revision)<index.lastProof.revision))return false;
 if(attempt.expected==='unknown'||(legacy&&source==='workspace_shell_idle'))return true;
 const earliest=lastClose+60000;
 if(!Number.isSafeInteger(earliest)||attempt.truth_ms<earliest)return false;
 if(legacy||source==='workspace_shell_idle'||!index.shellStarted)return true;
 return index.shellFinished&&(index.shellEnd===null||attempt.truth_ms>=index.shellEnd);
}
function markFinished(index,row,v2) {
 const proof=row.source_proof;
 if(proof){
  index.lastProof={epoch:proof.epoch,scan:BigInt(proof.scan_seq),revision:BigInt(proof.revision)};
  index.identityTags.add(proof.identity_tag);
  if(proof.launch_attempt_id)index.launchAttempts.add(proof.launch_attempt_id);
 }
 if(row.truth_source==='workspace_shell_idle'){
  index.shellFinished=true;
  index.shellEnd=v2?row.negative_finished_ms:(row.attempt.observed_ms??row.attempt.truth_ms);
 }
}
function append(path,value,create=false){
 const fd=openSync(path,constants.O_WRONLY|(create?constants.O_CREAT|constants.O_EXCL:constants.O_APPEND),0o600);
 let failed=false,firstError;
 try{const bytes=Buffer.from(`${JSON.stringify(value)}\n`);let at=0;while(at<bytes.length){const n=writeSync(fd,bytes,at,bytes.length-at);if(n<=0)throw new Error('g2_ledger_invalid');at+=n;}fsyncSync(fd);}catch(error){failed=true;firstError=error;}
 try{closeSync(fd);}catch(error){if(!failed){failed=true;firstError=error;}}
 if(failed)throw firstError;
}
function validResult(row,legacy=false) {
 const a=row?.attempt,p=row?.source_proof;
 if(!row||!sources.has(row.truth_source)||!reasons.has(row.reason)||typeof row.slow_verified!=='boolean')return false;
 if(!row.slow_verified&&(a?.observed!=='unknown'||(row.truth_source!=='workspace_shell_idle'&&a?.expected!=='unknown')))return false;
 if(row.truth_source==='workspace_shell_idle'&&a?.expected==='present')return false;
 if(row.truth_source==='menu_settlement_and_os_identity'&&a?.expected==='absent')return false;
 if(row.truth_source==='workspace_shell_idle'&&!legacy) {
  if(a?.observed==='unknown')return p===null&&row.reason!=='matched';
  if(a?.expected!=='absent'||!['present','absent'].includes(a.observed)||row.reason!=='matched'||!row.slow_verified||!p||Object.keys(p).sort().join(',')!=='baseline_received_ms,baseline_revision,epoch,fence_end_ms,fence_seq,fence_start_ms,identity_tag,mode_at_scan,observed,revision,sampled_source_revision,scan_seq,source_received_ms,source_revision')return false;
  const rev=uint(p.revision),base=uint(p.baseline_revision),scan=uint(p.scan_seq),fence=uint(p.fence_seq),source=uint(p.source_revision),sampled=uint(p.sampled_source_revision);
  return typeof p.epoch==='string'&&/^[A-Za-z0-9_.:-]{1,128}$/.test(p.epoch)&&p.mode_at_scan==='slow'&&p.observed===a.observed&&tag(p.identity_tag)&&rev!==null&&base!==null&&rev>=base&&scan!==null&&fence!==null&&scan>fence&&source!==null&&source>0n&&sampled!==null&&sampled>=source&&
   [p.baseline_received_ms,a.truth_ms,p.fence_start_ms,p.fence_end_ms,p.source_received_ms,a.observed_ms].every(time)&&p.baseline_received_ms<=a.truth_ms&&a.truth_ms<=p.fence_start_ms&&p.fence_start_ms<=p.fence_end_ms&&p.fence_end_ms<=p.source_received_ms&&p.source_received_ms<=a.observed_ms&&a.observed_ms-a.truth_ms<=15000;
 }
 if(a?.observed!=='present'||a.expected!=='present')return p===null;
 if(row.truth_source!=='menu_settlement_and_os_identity'||row.reason!=='matched'||!row.slow_verified||!p||Object.keys(p).sort().join(',')!=='baseline_epoch,baseline_received_ms,baseline_revision,click_done_ms,epoch,fence_end_ms,fence_seq,fence_start_ms,identity_tag,launch_attempt_id,launch_verified,mode_at_scan,revision,scan_seq')return false;
 const fence=uint(p.fence_seq),scan=uint(p.scan_seq),rev=uint(p.revision),baselineRev=uint(p.baseline_revision);
 return p.mode_at_scan==='slow'&&typeof p.epoch==='string'&&/^[A-Za-z0-9_.:-]{1,128}$/.test(p.epoch)&&fence!==null&&scan!==null&&scan>fence&&rev!==null&&baselineRev!==null&&baselineRev<rev&&p.baseline_epoch===p.epoch&&
  [p.baseline_received_ms,a.truth_ms,p.click_done_ms,p.fence_start_ms,p.fence_end_ms,a.observed_ms].every(time)&&p.baseline_received_ms<=a.truth_ms&&a.truth_ms<=p.click_done_ms&&p.click_done_ms<=p.fence_start_ms&&p.fence_start_ms<=p.fence_end_ms&&p.fence_end_ms<=a.observed_ms&&a.observed_ms-a.truth_ms<=15000&&
  typeof p.identity_tag==='string'&&/^[0-9a-f]{64}$/.test(p.identity_tag)&&p.launch_verified===true&&uuid(p.launch_attempt_id);
}
export function createSlowLedger({path,groups,contract_sha256,batch}) {
 const negative_evidence='shell_source_v2';
 summarizeG2({groups,attempts:[]});
 if(typeof path!=='string'||!path||!Array.isArray(contract_sha256)||!contract_sha256.length||contract_sha256.some((x)=>typeof x!=='string'||!/^[0-9a-f]{64}$/.test(x))||!validBatch(batch)||!batchMatchesGroups(batch,groups))throw new Error('g2_ledger_invalid');
 const header={type:'g2_slow_cold_attempts',scope:'post_teardown_initial_eight',concurrent_during_cold:false,scheduler:'verified_source_scan',clock:'node_hrtime',scheduler_clock:'rust_instant_age',negative_evidence,contract_sha256,groups,batch};
 append(path,header,true);const starts=new Map(),finished=new Map(),closed=new Set(),index=proofIndex();let anchors=null,last=0,lastClose=0,tornDown=false,pending=null,positiveStarts=0;
 let poisoned=false,firstError;
 const assertHealthy=()=>{if(poisoned)throw firstError;};
 const appendRecord=(value)=>{assertHealthy();try{append(path,value);}catch(error){poisoned=true;firstError=error;throw error;}};
 return {
  setup(items,at_ms){assertHealthy();if(anchors!==null||!validAnchors(items)||!time(at_ms))throw new Error('g2_ledger_invalid');appendRecord({type:'initial_eight_verified',anchors:items,at_ms});anchors=items;index.identityTags=new Set(items.map((item)=>item.identity_tag));last=at_ms;},
  closed(identity_tag,at_ms){assertHealthy();if(!anchors||tornDown||!anchors.some((x)=>x.identity_tag===identity_tag)||closed.has(identity_tag)||!time(at_ms)||at_ms<last)throw new Error('g2_ledger_invalid');appendRecord({type:'original_closed',identity_tag,at_ms});closed.add(identity_tag);last=at_ms;},
  teardown(at_ms){assertHealthy();if(!anchors||tornDown||closed.size!==8||!time(at_ms)||at_ms<last)throw new Error('g2_ledger_invalid');appendRecord({type:'teardown_complete',at_ms});tornDown=true;last=at_ms;lastClose=at_ms;},
  start(attempt,truth_source){
   assertHealthy();
   if(!tornDown||attempt?.group?.agent!==batch.agent||(truth_source==='menu_settlement_and_os_identity'&&(pending!==null||positiveStarts>=batch.size))||(truth_source==='workspace_shell_idle'&&index.shellStarted)||starts.has(attempt?.id)||!sources.has(truth_source)||!validStart(attempt,index))throw new Error('g2_ledger_invalid');
   summarizeG2({groups,attempts:[attempt]});
   appendRecord({type:'started',attempt,truth_source});
   starts.set(attempt.id,{attempt,truth_source});
   markStarted(index,attempt,truth_source);
   if(truth_source==='menu_settlement_and_os_identity'){pending=attempt.id;positiveStarts++;}
  },
  finish(row){
   assertHealthy();
   const start=starts.get(row?.attempt?.id);
   if(!start||finished.has(row.attempt.id)||start.truth_source!==row.truth_source||start.attempt.instance!==row.attempt.instance||groupKey(start.attempt.group)!==groupKey(row.attempt.group)||!validResult(row)||!validTrialBoundary(row,lastClose,index,false,negative_evidence==='shell_source_v2'))throw new Error('g2_ledger_invalid');
   summarizeG2({groups,attempts:[row.attempt]});
   appendRecord({type:'finished',...row,event_type:'cold-start'});
   finished.set(row.attempt.id,row.attempt);
   markFinished(index,row,negative_evidence==='shell_source_v2');
  },
  sampleClosed(id,at_ms){assertHealthy();const attempt=finished.get(id);if(pending!==id||!attempt||!time(at_ms)||at_ms<lastClose||at_ms<(attempt.observed_ms??attempt.truth_ms??0))throw new Error('g2_ledger_invalid');appendRecord({type:'sample_closed',id,at_ms});pending=null;lastClose=at_ms;},
 };
}
export function frozenSlowColdVerdict({concurrent_during_cold,summary}={}) {
 if(summary?.verdict==='fail')return 'fail';
 if(concurrent_during_cold!==true)return 'not_proven';
 return summary?.verdict??'not_proven';
}
export function recoverSlowLedger(data,groups,contract_sha256) {
 if(typeof data!=='string'||!Array.isArray(groups)||!Array.isArray(contract_sha256))throw new Error('g2_ledger_invalid');
 const complete=data.endsWith('\n')?data:data.slice(0,data.lastIndexOf('\n')+1),lines=complete.trimEnd().split('\n');
 let header;try{header=JSON.parse(lines.shift());}catch{throw new Error('g2_ledger_invalid');}
 if(header?.type!=='g2_slow_cold_attempts'||header.scope!=='post_teardown_initial_eight'||header.concurrent_during_cold!==false||header.scheduler!=='verified_source_scan'||header.clock!=='node_hrtime'||header.scheduler_clock!=='rust_instant_age'||!validBatch(header.batch)||!batchMatchesGroups(header.batch,groups)||!Array.isArray(header.groups)||header.groups.map(groupKey).join('|')!==groups.map(groupKey).join('|')||JSON.stringify(header.contract_sha256)!==JSON.stringify(contract_sha256))throw new Error('g2_ledger_invalid');
 const legacy=header.negative_evidence===undefined;const v2=header.negative_evidence==='shell_source_v2';if(!legacy&&!v2&&header.negative_evidence!=='shell_source_v1')throw new Error('g2_ledger_invalid');
 const legacy_uncertified_negatives=[];
 const starts=new Map(),finished=new Map(),closed=new Set(),index=proofIndex();let anchors=null,last=0,lastClose=0,tornDown=false,pending=null,positiveStarts=0;
 for(const line of lines){let row;try{row=JSON.parse(line);}catch{throw new Error('g2_ledger_invalid');}const id=row?.attempt?.id;
  if(row?.type==='initial_eight_verified'){if(anchors!==null||!validAnchors(row.anchors)||!time(row.at_ms))throw new Error('g2_ledger_invalid');anchors=row.anchors;index.identityTags=new Set(anchors.map((item)=>item.identity_tag));last=row.at_ms;}
  else if(row?.type==='original_closed'){if(!anchors||tornDown||!anchors.some((x)=>x.identity_tag===row.identity_tag)||closed.has(row.identity_tag)||!time(row.at_ms)||row.at_ms<last)throw new Error('g2_ledger_invalid');closed.add(row.identity_tag);last=row.at_ms;}
  else if(row?.type==='teardown_complete'){if(!anchors||tornDown||closed.size!==8||!time(row.at_ms)||row.at_ms<last)throw new Error('g2_ledger_invalid');tornDown=true;last=row.at_ms;lastClose=row.at_ms;}
  else if(row?.type==='started'){
   if(!tornDown||row.attempt?.group?.agent!==header.batch.agent||(row.truth_source==='menu_settlement_and_os_identity'&&(pending!==null||positiveStarts>=header.batch.size))||(row.truth_source==='workspace_shell_idle'&&index.shellStarted)||starts.has(id)||!sources.has(row.truth_source)||!validStart(row.attempt,index))throw new Error('g2_ledger_invalid');
   summarizeG2({groups,attempts:[row.attempt]});
   starts.set(id,row);
   markStarted(index,row.attempt,row.truth_source);
   if(row.truth_source==='menu_settlement_and_os_identity'){pending=id;positiveStarts++;}
  }
  else if(row?.type==='finished'){
   const start=starts.get(id);
   if(!start||finished.has(id)||start.truth_source!==row.truth_source||start.attempt.instance!==row.attempt.instance||groupKey(start.attempt.group)!==groupKey(row.attempt.group)||!validResult(row,legacy)||!validTrialBoundary(row,lastClose,index,legacy,v2))throw new Error('g2_ledger_invalid');
   summarizeG2({groups,attempts:[row.attempt]});
   let attempt=row.attempt;
   if(legacy&&row.truth_source==='workspace_shell_idle'){
    legacy_uncertified_negatives.push({id,observed:attempt.observed});
    if(attempt.observed!=='unknown')attempt={...attempt,observed:'unknown',observed_ms:null};
   }
   finished.set(id,attempt);
   markFinished(index,row,v2);
  }
  else if(row?.type==='sample_closed'){const attempt=finished.get(row.id);if(pending!==row.id||!attempt||!time(row.at_ms)||row.at_ms<lastClose||row.at_ms<(attempt.observed_ms??attempt.truth_ms??0))throw new Error('g2_ledger_invalid');pending=null;lastClose=row.at_ms;}
  else throw new Error('g2_ledger_invalid');
 }
 const attempts=[...starts.entries()].map(([id,start])=>finished.get(id)??start.attempt);
 const summary=summarizeG2({groups,attempts});
 return {attempts,unfinished:starts.size-finished.size,uncleaned:pending!==null,setup_complete:tornDown,legacy_uncertified_negatives,positive_slots:{planned:header.batch.size,started:positiveStarts,not_started:header.batch.size-positiveStarts},concurrent_during_cold:false,frozen_contract_eligible:false,frozen_contract_verdict:frozenSlowColdVerdict({concurrent_during_cold:false,summary})};
}
