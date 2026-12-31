// 单独组合先真实安装并固定八身份，再在同一 run 发起现有 wait 探针。
const agents=['kimi-code','codex','claude-code','opencode'];
const id=v=>typeof v==='string'&&/^[A-Za-z0-9_.:-]{1,128}$/.test(v);
const keys=['pane_id','agent_id','generation','session_id','writer'];
export function validNativeWaitAnchors(rows) {
 return Array.isArray(rows)&&rows.length===8&&rows.every(r=>r&&Object.keys(r).sort().join(',')==='agent_id,generation,pane_id,session_id,writer'&&keys.every(k=>id(r[k]))&&agents.includes(r.agent_id))
  &&agents.every(a=>rows.filter(r=>r.agent_id===a).length===2)
  &&['pane_id','session_id','writer'].every(k=>new Set(rows.map(r=>r[k])).size===8);
}
export function matchesNativeWaitAnchor(expected,identity,writer) {
 return !!expected&&!!identity&&['pane_id','agent_id','generation','session_id'].every(k=>id(identity[k])&&expected[k]===identity[k])&&id(writer)&&expected.writer===writer;
}
export async function runNativeWaitFlow(ctx,{setup,wait,beforeWait,record}) {
 let anchors=null,stage='preflight';
 const mark=(v)=>{stage=v;record(v);};
 const result=(reason,extra={})=>({ok:false,scope:'native_wait_diagnostic_only',reason,stage,...extra});
 try {
  mark('preflight');
  if(ctx?.signal?.aborted||typeof ctx?.nativeSetupScopeSafe!=='function'||ctx.nativeSetupScopeSafe()!==true||!ctx.g2PaneGuard||ctx.g2PaneGuard.counts().excluded!==0||!ctx.fixtureControl||typeof ctx.captureNativeWaitRead!=='function')return result('isolation_unproven');
  mark('native_setup');
  const prepared=await setup({...ctx,captureNativeSetupAnchors:(v)=>{if(anchors||!validNativeWaitAnchors(v))return false;anchors=Object.freeze(v.map(r=>Object.freeze({...r})));return true;}});
  if(ctx.signal?.aborted||prepared?.setup_ok!==true||prepared.scope!=='native_setup_only'||!anchors||!validNativeWaitAnchors(anchors)||ctx.nativeSetupScopeSafe()!==true||ctx.g2PaneGuard.counts().excluded!==0)return result('setup_unproven',{setup_evidence_file:prepared?.evidence_file??null});
  mark('wait_prepare');
  await beforeWait();
  if(ctx.signal?.aborted||ctx.nativeSetupScopeSafe()!==true||ctx.g2PaneGuard.counts().excluded!==0)return result('isolation_unproven');
  mark('wait');
  const observed=await wait({...ctx,nativeWaitAnchors:anchors.filter(a=>a.agent_id==='kimi-code')});
  mark('finish');
  return result('diagnostic_only',{setup_evidence_file:prepared.evidence_file,wait_evidence_file:observed?.evidence_file??null});
 } catch {return result('operation_unproven');}
}
