// 只在单次隔离验收中走生产界面，不写配置、不伪造 observer 事件。
import {join} from 'node:path';
import {randomBytes} from 'node:crypto';
import {g2EvidencePath} from './g2-evidence-paths.mjs';
import {createNativeSetupJournal} from './g2-native-journal.mjs';
import {readFrameBounded} from './g2-capture.mjs';
import {ui,readOnly,running,paneCwd,openSettingsTab} from '../webdriver-page.mjs';
import {ensurePaidLogin,ensureFixtureProvider} from './runtime-field.mjs';
import {ensureKimiBinding} from './kimi.mjs';
import {ensureCodexBinding} from './codex.mjs';
import {ensureClaudeBinding} from './claude.mjs';
import {ensureOpencodeBinding} from './opencode.mjs';
import {runG2Setup} from './g2-setup.mjs';
const VERSIONS=Object.freeze({'kimi-code':'2.8.1',codex:'0.172.0','claude-code':'2.1.319',opencode:'1.19.5'});
const RELATIVE=Object.freeze({'kimi-code':['.kimi-code','config.toml'],codex:['.codex','hooks.json'],'claude-code':['.claude','settings.json'],opencode:['.config','opencode','plugins','kaya-observation.js']});
const ID=/^[A-Za-z0-9_.:-]{1,128}$/;
// 只返回闭集拒因，不返回版本、路径、目标、错误原文。
export function nativeSetupInstallDecision(v,home) {
 if(!v || typeof v!=='object' || Array.isArray(v))return {action:null,reasons:['snapshot_unavailable']};
 const reasons=[],agentKnown=Object.hasOwn(VERSIONS,v.agent),homeValid=typeof home==='string'&&home.startsWith('/');
 if(!agentKnown)reasons.push('agent_unknown');
 if(!homeValid)reasons.push('home_invalid');
 if(agentKnown&&v.version!==VERSIONS[v.agent])reasons.push('version_mismatch');
 if(agentKnown&&homeValid&&v.location!==join(home,...RELATIVE[v.agent]))reasons.push('location_mismatch');
 if(v.compatibility!=='experimental')reasons.push('compatibility_mismatch');
 if(v.channel!=='true')reasons.push('channel_unavailable');
 if(v.busy!=='false')reasons.push('busy');
 if(typeof v.target!=='string'||!ID.test(v.target))reasons.push('target_invalid');
 if(typeof v.revision!=='string'||!/^(0|[1-9]\d{0,19})$/.test(v.revision)||BigInt(v.revision)>18446744073709551615n)reasons.push('revision_invalid');
 if(v.state!=='not_enabled'&&v.state!=='installed')reasons.push('install_state_unsupported');
 if(v.state==='not_enabled') {
  if(v.button_present!==true)reasons.push('enable_button_missing');
  else if(v.enabled!==true)reasons.push('enable_disabled');
 }
 return {action:reasons.length?null:v.state==='installed'?'installed':'enable',reasons};
}
export function nativeSetupInstallVerdict(v,home) {return nativeSetupInstallDecision(v,home).action;}
export function nativeSetupInstanceVerdict(expected,rows) {
 if(!expected || !['pane_id','agent_id','generation','session_id'].every((k)=>typeof expected[k]==='string'&&ID.test(expected[k])) || !Array.isArray(rows))return null;
 const hits=rows.filter((r)=>r.pane===expected.pane_id);
 if(hits.length!==1 || hits[0].agent!==expected.agent_id || hits[0].generation!==expected.generation)return null;
 const row=hits[0];if(!['missing','awaiting_event','observed','stale','degraded','unbound'].includes(row.native))return null;
 if(row.native==='missing')return row.source==='none'?{native:'missing',source:'none',compatibility:'unknown',scope:'unknown'}:null;
 if(row.source!=='native_hook')return null;
 return {native:row.native,source:'native_hook',compatibility:['stable','checking','conflict'].includes(row.compatibility)?row.compatibility:'unknown',scope:['open','paused','needs_reconcile'].includes(row.scope)?row.scope:'unknown'};
}
export function sameNativeFeedIdentity(frame,expected) {
 if(!frame || frame.initialized!==true || frame.gap!==false || !Array.isArray(frame.instances) || !expected || !['pane_id','agent_id','generation','session_id'].every((k)=>typeof expected[k]==='string'&&ID.test(expected[k])))return false;
 const hits=frame.instances.filter((row)=>row.pane_id===expected.pane_id);
 return hits.length===1 && ['pane_id','agent_id','generation','session_id'].every((key)=>hits[0][key]===expected[key]);
}
const CAPABILITIES=['start','tools','permission_request','permission_resolution','input_request','interruption','turn_failure','turn_end','stop_candidate','background','heartbeat'];
const STATES=new Set(['unverified','unsupported','unknown','observed','degraded']);
function closedCapabilityMap(rows) {
 const result={};if(!Array.isArray(rows))return null;
 for(const row of rows) {const {name,state}=row;if(!CAPABILITIES.includes(name)||!STATES.has(state)||Object.hasOwn(result,name))return null;result[name]=state;}
 return CAPABILITIES.every((name)=>Object.hasOwn(result,name))?result:null;
}
export function nativeSetupErrorKind(error) {
 try {
  if(error && typeof error==='object' && error.name==='AbortError')return 'aborted';
  const message=typeof error==='string'?error:error instanceof Error?error.message:'';
  if(message==='read_timeout'||/^wait_for_timeout(?::[a-z0-9_-]{1,128})?$/.test(message))return 'timeout';
  if(error instanceof TypeError)return 'type_error';
 } catch { /* 原始异常形状不可读时只保留闭集 */ }
 return 'other';
}

function assertActive(signal) {
 if(signal?.aborted)throw new DOMException('aborted','AbortError');
}

// 所有 UI 导航均串行完成；超时中止不会让另一笔未结算点击并发执行。
export async function prepareNativeSetup(mark,ops) {
 const step=async(stage,agent,action)=>{assertActive(ops.signal);mark(stage,agent);assertActive(ops.signal);await action();};
 await step('login','all',ops.login);
 await step('settings_close_before_provider','all',ops.close);
 await step('fixture_provider','all',ops.provider);
 await step('settings_close_after_provider','all',ops.close);
 for(const [agent,bind] of ops.bindings) {
  await step('binding',agent,bind);
  await step('binding_settings_close',agent,ops.close);
 }
 await step('settings_agents_open','all',ops.openAgents);
}

async function capabilityMap(element) {
 const rows=await element.execute((root)=>Array.from(root.querySelectorAll('[data-capability]'),(row)=>({name:row.getAttribute('data-capability'),state:row.getAttribute('data-capability-state')})));
 return closedCapabilityMap(rows);
}
async function openAgent(agent,signal,mark) {
 mark('agent_card',agent);await ui.clickTestId(`agent-card-${agent}`,{signal});
 mark('agent_check',agent);const check=await ui.waitTestId(`agent-observation-check-${agent}`,{signal,timeout:15000});await check.click();
 mark('agent_panel',agent);const panel=await ui.waitTestId(`agent-observation-${agent}`,{signal,timeout:15000});
 await ui.waitForStep(async()=>await panel.getAttribute('data-busy')==='false' && await panel.getAttribute('data-install-state') ? true:null,{signal,timeout:30000,code:'g2-native-inspect'});
 mark('agent_details',agent);const details=await ui.waitTestId(`agent-observation-details-${agent}`,{signal});if(await details.getAttribute('open')===null)await (await details.$('summary')).click();
 return panel;
}
async function installSnapshot(agent,panel) {
 return panel.execute((root,agentId)=>{
  const state=root.getAttribute('data-install-state');
  const button=root.querySelector(`[data-testid="agent-observation-enable-${agentId}"]`);
  const location=root.querySelector(`[data-testid="agent-observation-config-${agentId}"]`);
  return {agent:agentId,version:root.getAttribute('data-current-version'),location:location?.textContent?.trim()??null,compatibility:root.getAttribute('data-compatibility'),state,channel:root.getAttribute('data-channel-available'),busy:root.getAttribute('data-busy'),target:root.getAttribute('data-target-id'),revision:root.getAttribute('data-install-revision'),button_present:!!button,enabled:state==='not_enabled' && !!button && !button.disabled};
 },agent);
}
const sameInstall=(a,b)=>['agent','version','location','compatibility','state','channel','busy','target','revision','button_present','enabled'].every((key)=>a[key]===b[key]);
export async function performNativeInstall(record,home,ops) {
 assertActive(ops.signal);ops.mark?.('install_preflight',record.agent);if(ops.scopeSafe()!==true)return 'isolation_unproven';
 ops.mark?.('install_initial_read',record.agent);const before=await ops.read(),decision=nativeSetupInstallDecision(before,home),action=decision.action;
 if(!action){record.install='unproven';record.install_rejections=decision.reasons;ops.onReject?.('preflight',decision.reasons);return 'install_preflight';}
 if(action==='enable') {
  ops.mark?.('install_target_recheck',record.agent);if(ops.scopeSafe()!==true || !sameInstall(before,await ops.read()))return 'target_changed';
  if(typeof ops.beforeEnable!=='function')return 'journal_unavailable';
  ops.beforeEnable();record.install='enable_started';ops.mark?.('install_enable',record.agent);assertActive(ops.signal);await ops.enable();ops.mark?.('install_wait',record.agent);await ops.waitInstalled();
 }
 ops.mark?.('install_readback',record.agent);const after=await ops.read();
 const scopeValid=ops.scopeSafe()===true,afterDecision=nativeSetupInstallDecision(after,home);
 if(!scopeValid || before.target!==after?.target || afterDecision.action!=='installed') {
  const reasons=[...(!scopeValid?['scope_unproven']:[]),...(before.target!==after?.target?['target_changed']:[]),...(after?.state!=='installed'?['not_installed']:[]),...afterDecision.reasons];
  record.install_rejections=[...new Set(reasons)];ops.onReject?.('readback',record.install_rejections);return 'install_unproven';
 }
 record.install=action==='installed'?'already_installed':'installed';
 ops.mark?.('install_capability',record.agent);record.declared=await ops.declared();
 return record.declared ? null : 'capabilities_unproven';
}
async function collectInstanceRows(panel) {
 const raw=await panel.execute((root)=>Array.from(root.querySelectorAll('[data-testid^="agent-observation-instance-"]'),(el)=>({
  pane:el.getAttribute('data-testid')?.slice('agent-observation-instance-'.length),agent:el.getAttribute('data-agent'),generation:el.getAttribute('data-generation'),native:el.getAttribute('data-native-health'),source:el.getAttribute('data-native-source'),compatibility:el.getAttribute('data-runtime-compatibility'),scope:el.getAttribute('data-automation-scope'),capabilities:Array.from(el.querySelectorAll('[data-capability]'),(row)=>({name:row.getAttribute('data-capability'),state:row.getAttribute('data-capability-state')}))
 })));
 if(!Array.isArray(raw))return [];
 return raw.map((row)=>({...row,capabilities:row.native==='missing'?null:closedCapabilityMap(row.capabilities)}));
}
export async function runG2NativeSetup(ctx) {
 if(!ctx || typeof ctx.nativeSetupScopeSafe!=='function' || !ctx.g2PaneGuard || ctx.nativeSetupScopeSafe()!==true || !/^[a-f0-9]{12}$/.test(ctx.runId??'') || typeof ctx.runHome!=='string')return {ok:false,scope:'native_setup_only',reason:'isolation_unproven',agents:[]};
 const agents=Object.keys(VERSIONS),records=agents.map((agent)=>({agent,version:VERSIONS[agent],install:'not_attempted',declared:null,instances:[]}));
 let evidence_file;
 let journal;try {evidence_file=g2EvidencePath(ctx,`native-setup-${randomBytes(8).toString('hex')}`);journal=createNativeSetupJournal(evidence_file,ctx.runId);}catch{return {ok:false,scope:'native_setup_only',reason:'journal_unavailable',agents:records};}
 let stage='start',stageAgent='all';
 const mark=(next,agent='all')=>{stage=next;stageAgent=agent;journal.write({event:'stage',stage,agent});};
 const fail=(reason,error)=>{const kind=error===undefined?'none':nativeSetupErrorKind(error);try{journal.write({event:'failure_context',stage,agent:stageAgent,kind});journal.write({event:'failure',reason});}catch{}return {ok:false,scope:'native_setup_only',reason,stage,stage_agent:stageAgent,failure_kind:kind,evidence_file,agents:records};};
 const deadline=AbortSignal.timeout(2_400_000);ctx={...ctx,signal:ctx.signal?AbortSignal.any([ctx.signal,deadline]):deadline};
 try {
  mark('running_precheck');
  if(ctx.g2PaneGuard.counts().excluded!==0 || (await readFrameBounded(()=>running.list(),5000)).some((r)=>agents.includes(r.agentId)&&!r.origin))return fail('existing_instance');
  mark('version_check');
  let versionsReady;try {versionsReady=await ui.waitForStep(async()=>{
   const catalog=(await readFrameBounded(()=>readOnly.agentsList(),5000).catch(()=>null))?.agents??[];
   return agents.every((id)=>catalog.some((a)=>a.id===id&&a.installed===true&&a.version===VERSIONS[id]))?true:null;
  },{signal:ctx.signal,timeout:60000,interval:500,code:'g2-native-versions'});}catch(error){return fail('version_unproven',error);}
  if(!versionsReady)return fail('version_unproven');
  await prepareNativeSetup(mark,{
   signal:ctx.signal,login:()=>ensurePaidLogin(ctx),provider:()=>ensureFixtureProvider(ctx),close:()=>ui.closeSettings(),
   bindings:[['kimi-code',()=>ensureKimiBinding(ctx)],['codex',()=>ensureCodexBinding(ctx)],['claude-code',()=>ensureClaudeBinding(ctx)],['opencode',()=>ensureOpencodeBinding(ctx)]],
   openAgents:()=>openSettingsTab('agents',{signal:ctx.signal}),
  });
  for(const record of records) {
   if(ctx.nativeSetupScopeSafe()!==true)return fail('isolation_unproven');
   const panel=await openAgent(record.agent,ctx.signal,mark);
   const error=await performNativeInstall(record,ctx.runHome,{
    mark,signal:ctx.signal,scopeSafe:ctx.nativeSetupScopeSafe,read:()=>installSnapshot(record.agent,panel),onReject:(phase,reasons)=>journal.write({event:'install_rejection',agent:record.agent,phase,reasons}),beforeEnable:()=>journal.write({event:'install_request',agent:record.agent}),
    enable:async()=>{const button=await ui.waitTestId(`agent-observation-enable-${record.agent}`,{signal:ctx.signal});assertActive(ctx.signal);await button.click();},
    waitInstalled:()=>ui.waitForStep(async()=>await panel.getAttribute('data-busy')==='false' && await panel.getAttribute('data-install-state')==='installed' ? true:null,{signal:ctx.signal,timeout:30000,code:'g2-native-install'}),
    declared:()=>capabilityMap(ui.byTestId(`agent-observation-install-capabilities-${record.agent}`)),
   });
   if(error)return fail(error);
   journal.write({event:'install_complete',agent:record.agent});
   for(const [capability,state] of Object.entries(record.declared))journal.write({event:'declared',agent:record.agent,capability,state});
   mark('agent_back',record.agent);await ui.clickTestId('settings-detail-back',{signal:ctx.signal});
  }
  mark('running_recheck');
  if(ctx.nativeSetupScopeSafe()!==true || (await readFrameBounded(()=>running.list(),5000)).some((r)=>agents.includes(r.agentId)&&!r.origin))return fail('existing_instance');
  mark('launch');journal.write({event:'launch_start'});
  const setup=await runG2Setup(ctx);
  if(!setup.ok)return fail('launch_unproven');
  mark('identity_feed');
  const runningNow=(await readFrameBounded(()=>running.list(),5000)).filter((r)=>agents.includes(r.agentId)&&!r.origin),frame=await readOnly.observationFeed();
  if(!frame?.initialized||frame.gap||!Array.isArray(frame.instances)||runningNow.length!==8)return fail('identity_unproven');
  const nativeWaitAnchors=[];
  mark('readiness_settings');await ui.closeSettings();await openSettingsTab('agents',{signal:ctx.signal});
  for(const record of records) {
   const selected=runningNow.filter((v)=>v.agentId===record.agent);
   if(selected.length!==2)return fail('identity_unproven');
   mark('readiness_agent',record.agent);const panel=await openAgent(record.agent,ctx.signal,mark);
   mark('readiness_rows',record.agent);const rows=await collectInstanceRows(panel);
   for(const entry of selected) {
    mark('readiness_instance',record.agent);const first=await readOnly.agentRuntimeInstance(entry.paneId),feedBefore=await readOnly.observationFeed();
    const hits=frame.instances.filter((x)=>x.pane_id===entry.paneId&&x.agent_id===record.agent&&x.generation===first?.generation&&typeof x.session_id==='string'&&x.session_id.length);
    if(hits.length!==1 || first?.tab_id!==entry.paneId || first.agent_id!==record.agent || await paneCwd(entry.paneId)!==join(ctx.runHome,'work') || !await readOnly.paneSessionReady(entry.paneId))return fail('identity_unproven');
    const latestRows=await collectInstanceRows(panel),feedAfter=await readOnly.observationFeed(),last=await readOnly.agentRuntimeInstance(entry.paneId);
    if(JSON.stringify(latestRows)!==JSON.stringify(rows))return fail('identity_unproven');
    if(!sameNativeFeedIdentity(frame,hits[0])||!sameNativeFeedIdentity(feedBefore,hits[0])||!sameNativeFeedIdentity(feedAfter,hits[0])||last?.tab_id!==entry.paneId||last.generation!==first.generation||last.agent_id!==record.agent)return fail('identity_unproven');
    if(typeof ctx.captureNativeSetupAnchors==='function') {
     const identity=Object.fromEntries(['pane_id','agent_id','generation','session_id'].map(k=>[k,hits[0][k]]));
     const writer=await readOnly.nativeWaitAnchor(identity.pane_id,identity.agent_id,identity.generation,identity.session_id);
     if(typeof writer!=='string'||!ID.test(writer))return fail('identity_unproven');
     nativeWaitAnchors.push(Object.freeze({...identity,writer}));
    }
    const verdict=nativeSetupInstanceVerdict(hits[0],rows);
    const matched=rows.filter((r)=>r.pane===entry.paneId&&r.agent===record.agent&&r.generation===first.generation);
    record.instances.push({instance:`${record.agent}-${record.instances.length+1}`,native:verdict?.native??'unknown',source:verdict?.source??'unknown',compatibility:verdict?.compatibility??'unknown',scope:verdict?.scope??'unknown',capabilities:verdict && matched.length===1 && verdict.native!=='missing'?matched[0].capabilities:null});
    const current=record.instances.at(-1);journal.write({event:'instance',agent:record.agent,index:record.instances.length,native:current.native,source:current.source,compatibility:current.compatibility,scope:current.scope});
    if(current.capabilities)for(const [capability,state] of Object.entries(current.capabilities))journal.write({event:'native_capability',agent:record.agent,index:record.instances.length,capability,state});
   }
   mark('readiness_back',record.agent);await ui.clickTestId('settings-detail-back',{signal:ctx.signal});
  }
  const counts={instances:records.reduce((n,r)=>n+r.instances.length,0),native_observed:records.flatMap((r)=>r.instances).filter((i)=>i.native==='observed').length,native_stable:records.flatMap((r)=>r.instances).filter((i)=>i.native==='observed'&&i.compatibility==='stable').length,native_ready:records.flatMap((r)=>r.instances).filter((i)=>i.native==='observed'&&i.compatibility==='stable'&&i.scope==='open').length};
  if(typeof ctx.captureNativeSetupAnchors==='function') {
   if(counts.instances!==8||nativeWaitAnchors.length!==8)return fail('identity_unproven');
   const finalFrame=await readOnly.observationFeed();
   for(const id of nativeWaitAnchors) {
    if(!sameNativeFeedIdentity(finalFrame,id)||await readOnly.nativeWaitAnchor(id.pane_id,id.agent_id,id.generation,id.session_id)!==id.writer)return fail('identity_unproven');
   }
   if(ctx.captureNativeSetupAnchors(Object.freeze(nativeWaitAnchors))!==true)return fail('identity_unproven');
  }
  mark('finish');journal.write({event:'finish',...counts});
  return {ok:counts.instances===8&&counts.native_ready===8,setup_ok:counts.instances===8,scope:'native_setup_only',evidence_file,counts,agents:records};
 } catch (error) {return fail('setup_failed',error);}
 finally {try{journal.close();}catch{return {ok:false,scope:'native_setup_only',reason:'journal_close_failed',evidence_file,agents:records};}}
}
