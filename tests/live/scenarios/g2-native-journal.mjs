// 仅无正文阶段证据；任一写入失败须在后续 UI 写入前停下。
import {closeSync,fsyncSync,openSync,writeSync} from 'node:fs';
const AGENTS=new Set(['kimi-code','codex','claude-code','opencode']);
const CAPS=new Set(['start','tools','permission_request','permission_resolution','input_request','interruption','turn_failure','turn_end','stop_candidate','background','heartbeat']);
const STATES=new Set(['unverified','unsupported','unknown','observed','degraded']);
const HEALTH=new Set(['missing','unknown','awaiting_event','observed','stale','degraded','unbound']);
const COMPAT=new Set(['stable','checking','conflict','unknown']);
const SCOPES=new Set(['open','paused','needs_reconcile','unknown']);
const STAGES=new Set(['start','running_precheck','version_check','login','settings_close_before_provider','fixture_provider','settings_close_after_provider','binding','binding_settings_close','settings_agents_open','agent_card','agent_check','agent_panel','agent_details','install_preflight','install_initial_read','install_target_recheck','install_enable','install_wait','install_readback','install_capability','agent_back','running_recheck','launch','identity_feed','readiness_settings','readiness_agent','readiness_rows','readiness_instance','readiness_back','finish']);
const KINDS=new Set(['none','timeout','aborted','type_error','other']);
const INSTALL_REJECTIONS=new Set(['snapshot_unavailable','agent_unknown','home_invalid','version_mismatch','location_mismatch','compatibility_mismatch','channel_unavailable','busy','target_invalid','revision_invalid','install_state_unsupported','enable_button_missing','enable_disabled','scope_unproven','target_changed','not_installed']);
export function createNativeSetupJournal(path,runId) {
 if(typeof path!=='string'||!path.endsWith('.jsonl')||!/^[a-f0-9]{12}$/.test(runId??''))throw new Error('native_journal_invalid');
 const fd=openSync(path,'wx',0o600);let closed=false;
 const append=(value)=>{const bytes=Buffer.from(`${JSON.stringify(value)}\n`);let offset=0;while(offset<bytes.length){const n=writeSync(fd,bytes,offset,bytes.length-offset);if(n<=0)throw new Error('native_journal_write_failed');offset+=n;}fsyncSync(fd);};
 try{append({type:'g2_native_setup',scope:'setup_only',run_id:runId});}catch(error){closeSync(fd);throw error;}
 return Object.freeze({
  close(){if(!closed){closed=true;closeSync(fd);}},
  write(row) {
   if(!row||typeof row!=='object'||Array.isArray(row)||!['stage','failure_context','install_rejection','install_request','install_complete','declared','native_capability','launch_start','instance','finish','failure'].includes(row.event))throw new Error('native_journal_invalid');
   const keys=Object.keys(row).sort().join(',');
   const good=row.event==='stage'?keys==='agent,event,stage'&&(row.agent==='all'||AGENTS.has(row.agent))&&STAGES.has(row.stage)
    :row.event==='failure_context'?keys==='agent,event,kind,stage'&&(row.agent==='all'||AGENTS.has(row.agent))&&STAGES.has(row.stage)&&KINDS.has(row.kind)
    :row.event==='install_rejection'?keys==='agent,event,phase,reasons'&&AGENTS.has(row.agent)&&['preflight','readback'].includes(row.phase)&&Array.isArray(row.reasons)&&row.reasons.length>0&&row.reasons.length<=INSTALL_REJECTIONS.size&&new Set(row.reasons).size===row.reasons.length&&row.reasons.every((reason)=>INSTALL_REJECTIONS.has(reason))
    :(row.event==='install_request'||row.event==='install_complete')?keys==='agent,event'&&AGENTS.has(row.agent)
    :row.event==='declared'?keys==='agent,capability,event,state'&&AGENTS.has(row.agent)&&CAPS.has(row.capability)&&STATES.has(row.state)
    :row.event==='native_capability'?keys==='agent,capability,event,index,state'&&AGENTS.has(row.agent)&&[1,2].includes(row.index)&&CAPS.has(row.capability)&&STATES.has(row.state)
    :row.event==='instance'?keys==='agent,compatibility,event,index,native,scope,source'&&AGENTS.has(row.agent)&&[1,2].includes(row.index)&&HEALTH.has(row.native)&&COMPAT.has(row.compatibility)&&SCOPES.has(row.scope)&&['native_hook','none','unknown'].includes(row.source)
    :row.event==='launch_start'?keys==='event'
    :row.event==='finish'?keys==='event,instances,native_observed,native_ready,native_stable'&&[row.instances,row.native_observed,row.native_stable,row.native_ready].every((v)=>Number.isInteger(v)&&v>=0&&v<=8)
    :keys==='event,reason'&&['isolation_unproven','existing_instance','version_unproven','install_preflight','target_changed','install_unproven','capabilities_unproven','launch_unproven','identity_unproven','journal_unavailable','setup_failed'].includes(row.reason);
   if(!good)throw new Error('native_journal_invalid');
   if(closed)throw new Error('native_journal_closed');
   append(row);
  }
 });
}
