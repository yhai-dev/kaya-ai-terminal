// 只保留闭集状态；没有事件、call ID 或时延证明。
const set=(v,allowed,fallback='unknown')=>allowed.includes(v)?v:fallback;
export function summarizeNativeWait(rows,identity) {
 if(!Array.isArray(rows)||rows.length>128||!identity)return null;
 const matches=rows.filter(r=>r?.tab_id===identity.pane_id);
 if(matches.length!==1||matches[0].agent_id!==identity.agent_id||matches[0].generation!==identity.generation)return null;
 const n=matches[0].native_observation;
 if(n===undefined||n===null)return {native:'missing',activity:'unknown',input:'unknown',capability:'unknown'};
 if(typeof n!=='object'||Array.isArray(n)||n.source!=='native_hook'||!Array.isArray(n.pending_requests)||n.pending_requests.length>128)return null;
 const input=n.pending_requests.filter(p=>p?.kind==='input');
 const known=input.every(p=>['reported_pending','confirmed_pending','resolved'].includes(p?.state));
 const state=!known?'unknown':input.some(p=>p.state==='reported_pending'||p.state==='confirmed_pending')?'pending':'none';
 return {native:set(n.observation_health,['awaiting_event','observed','stale','degraded','unbound']),
  activity:set(n.activity,['unknown','running','waiting_permission','waiting_input','retrying','idle']),
  input:state,capability:set(matches[0].capability_evidence?.input_request?.state,['unverified','observed','degraded','unsupported'])};
}
