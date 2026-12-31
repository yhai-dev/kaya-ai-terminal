// 冷启动发现的独立采样：只报告本组，绝不当作完整 G2 验收。
import {g2EvidencePath, G2_CONTRACTS} from './g2-evidence-paths.mjs';
import { createHash } from 'node:crypto';
import { appendFileSync, readFileSync, writeFileSync } from 'node:fs';
import { activePaneId, readOnly, running, ui } from '../webdriver-page.mjs';
import { prepareWorkspaceTab } from './runtime-field.mjs';
import { summarizeG2 } from './g2-metrics.mjs';
import { guardedScopeChecks, releaseG2Pane } from './g2-pane-guard.mjs';

const versions={'kimi-code':'2.8.1',codex:'0.172.0','claude-code':'2.1.319',opencode:'1.19.5'};

const clock=()=>Number(process.hrtime.bigint()/1_000_000n);
const validTime=(n)=>Number.isSafeInteger(n) && n>=0;
const validIdentity=(v,pane)=>v?.tab_id===pane && typeof v.agent_id==='string' && typeof v.generation==='string' && v.generation.length>0;
const frameValid=(v)=>v?.gap===false && v.initialized===true && typeof v.epoch==='string' && v.epoch.length>0 && typeof v.revision==='string' && /^(0|[1-9]\d{0,19})$/.test(v.revision) && Array.isArray(v.instances);
const base=(id,instance,group)=>({id,instance,group,expected:'unknown',observed:'unknown',truth_ms:null,observed_ms:null,safety:null});
const same=(a,b)=>a?.tab_id===b?.tab_id && a?.agent_id===b?.agent_id && a?.generation===b?.generation;
const INCOMPLETE_OBSERVATION=[
  'launch_click_unproven','launch_pane_unproven','launch_identity_unproven','launch_settlement_unproven',
  'feed_snapshot_unproven','feed_target_unproven','feed_anchor_unproven','feed_identity_recheck_unproven',
];
async function bounded(fn,ms) {
  let timer;
  try { return await Promise.race([Promise.resolve().then(fn),new Promise((_,reject)=>{timer=setTimeout(()=>reject(new Error('read_timeout')),Math.max(1,ms));})]); }
  finally {clearTimeout(timer);}
}

export async function measureColdPositive({id,instance,group,discover,pane,settlement,identity,read,now,sleep,isObservedRow=()=>true,timeoutMs=15000,onObservationTimeout=()=>{}}) {
  const attempt=base(id,instance,group);
  let started=null, settled=false, target=null, os=null, reason='probe_failed', last=null;
  let reached=0, paneSeen=false, paneAmbiguous=false;
  const advance=(checkpoint)=>{reached=Math.max(reached,checkpoint);};
  try {
    // 元素发现完成之后才起表；点击前采样是启动到发现的保守上界。
    const click=await discover();
    started=now(); last=started;
    if (!validTime(started)) return {attempt,reason:'clock_invalid'};
    await click(); settled=true;advance(1);
    for (let i=0;i<256;i++) {
      const t=now();
      if (!validTime(t) || t<last) {reason='clock_invalid';break;}
      last=t;
      if (t-started>timeoutMs) {reason='timeout';break;}
      target ||= await bounded(pane,timeoutMs-(t-started));
      if (target&&!os) {
        advance(2);
        const sampled=await bounded(()=>identity(target),timeoutMs-(t-started)).catch((error)=>{if (error?.message==='read_timeout') throw error;return null;});
        if (validIdentity(sampled,target) && sampled.agent_id===group.agent) {
          advance(3);
          if(await bounded(()=>settlement(target),timeoutMs-(t-started))) {
            os=sampled;
            attempt.expected='present'; attempt.truth_ms=started;
          }
        }
      }
      if(os) {
        advance(4);
        const feed=await bounded(read,timeoutMs-(t-started));
        const observedAt=now();
        if (!validTime(observedAt) || observedAt<last) {reason='clock_invalid';break;}
        last=observedAt;
        if (observedAt-started>timeoutMs) {reason='timeout';break;}
        if (!frameValid(feed)) {reason='gap_or_invalid';break;}
        advance(5);
        const hits=[];let paneRows=0;
        for(const x of feed.instances) {
          if(x.pane_id!==target)continue;
          paneRows++;
          if(x.agent_id===group.agent && x.generation===os.generation && typeof x.session_id==='string' && x.session_id.length>0)hits.push(x);
        }
        if(paneRows>0)paneSeen=true;
        if(paneRows>1)paneAmbiguous=true;
        if(hits.length>1 || hits.some((x)=>x.activity==='conflict')) {reason='conflict';break;}
        if(hits.length===1)advance(6);
        if(hits.length===1 && isObservedRow(hits[0])) {
          advance(7);
          const confirmed=await bounded(()=>identity(target),timeoutMs-(observedAt-started)).catch((error)=>{if (error?.message==='read_timeout') throw error;return null;});
          if (!same(os,confirmed)) {reason='identity_missing';break;}
          const end=now();
          if (!validTime(end) || end<last) {reason='clock_invalid';break;}
          if (end-started>timeoutMs) {reason='timeout';break;}
          attempt.observed='present'; attempt.observed_ms=end; reason='matched';break;
        }
      }
      await sleep();
    }
    if (reason==='probe_failed' && settled) reason='poll_limit';
  } catch (error) { reason=error?.message==='read_timeout'?'read_timeout':'probe_failed'; }
  if(['timeout','read_timeout','poll_limit'].includes(reason)) {
    const checkpoint=INCOMPLETE_OBSERVATION[reached];
    onObservationTimeout(checkpoint==='feed_target_unproven' ? (paneAmbiguous?'feed_pane_ambiguous':paneSeen?'feed_binding_unproven':'feed_pane_unseen') : checkpoint);
  }
  return {attempt,reason,pane:target,clicked:settled,launchGeneration:os?.generation??null};
}

export async function measureColdNegative({id,instance,group,pane,identity,read,now}) {
  const attempt=base(id,instance,group);
  try {
    const before=await identity(pane);
    if (!validIdentity(before,pane) || before.agent_id===group.agent) return {attempt,reason:'identity_missing'};
    const truth=now();
    const feed=await read();
    const after=await identity(pane);
    const end=now();
    if (!validTime(truth) || !validTime(end) || end<truth) return {attempt,reason:'clock_invalid'};
    if (!same(before,after)) return {attempt,reason:'identity_missing'};
    if (!frameValid(feed)) return {attempt,reason:'gap_or_invalid'};
    const actual=feed.instances.filter((x)=>x.pane_id===pane && x.agent_id===before.agent_id && x.generation===before.generation && typeof x.session_id==='string' && x.session_id.length>0);
    if (actual.length!==1 || actual[0].activity==='conflict') return {attempt,reason:'identity_missing'};
    attempt.expected='absent'; attempt.truth_ms=truth;
    attempt.observed=feed.instances.some((x)=>x.pane_id===pane && x.agent_id===group.agent)?'present':'absent';
    attempt.observed_ms=end;
    return {attempt,reason:'matched'};
  } catch {return {attempt,reason:'probe_failed'};}
}

// 每条原始样本携带固定事件与独立真值来源；不接收终端或模型正文。
export function createColdRecorder({path,groups,contracts}) {
  if (!Array.isArray(contracts) || !contracts.length || contracts.some((c)=>typeof c?.path!=='string' || !/^[a-f0-9]{64}$/.test(c.sha256) || createHash('sha256').update(readFileSync(c.path)).digest('hex')!==c.sha256)) throw new Error('g2_contract_invalid');
  summarizeG2({groups,attempts:[]});
  writeFileSync(path,`${JSON.stringify({type:'g2_launch_discovery_attempts',scheduler:'unverified',eligibility:'excluded_from_frozen_cold',contract_sha256:contracts.map((c)=>c.sha256),groups})}\n`,{flag:'wx',mode:0o600});
  const seen=new Set();
  const reasons=new Set(['matched','probe_failed','clock_invalid','timeout','read_timeout','gap_or_invalid','identity_missing','conflict','poll_limit']);
  return (row,truth_source)=>{
    if (!row || Object.keys(row).sort().join(',')!=='attempt,reason' || !reasons.has(row.reason) || !['menu_settlement_and_os_identity','other_agent_os_identity'].includes(truth_source) || seen.has(row.attempt?.id)) throw new Error('g2_record_invalid');
    summarizeG2({groups,attempts:[row.attempt]});
    appendFileSync(path,`${JSON.stringify({...row,event_type:'cold-start',truth_source})}\n`,{mode:0o600});
    seen.add(row.attempt.id);
  };
}

const GUARD_TOKEN=/^[A-Za-z0-9_.:-]{1,128}$/;
const GUARD_IDENTITY_KEYS=['pane_id','agent_id','session_id','generation'];
const validGuardToken=(value)=>typeof value==='string' && GUARD_TOKEN.test(value);
const validGuardIdentity=(identity)=>!!identity && GUARD_IDENTITY_KEYS.every((key)=>validGuardToken(identity[key]));

function assertColdGuard(guard) {
  if (!guard || typeof guard.available!=='function' || typeof guard.acquire!=='function' ||
      typeof guard.owns!=='function' || typeof guard.exclude!=='function' ||
      typeof guard.release!=='function' || typeof guard.counts!=='function') {
    throw new Error('verify_g2_guard_missing');
  }
}

function uniqueNewPane(ids,known,active) {
  if (!Array.isArray(ids) || !(known instanceof Set)) return null;
  const added=ids.filter((id)=>!known.has(id));
  return added.length===1 && added[0]===active ? active : null;
}

function closeDialogDomAction(expected,decision) {
  const dialogs=document.querySelectorAll('[data-testid="confirm-dialog"]');
  if (dialogs.length!==1) return decision===null ? null : false;
  const dialog=dialogs[0];
  const id=dialog.getAttribute('data-confirm-id');
  if (!dialog.isConnected || dialog.getAttribute('role')!=='alertdialog' || !/^[1-9]\d{0,14}$/.test(id ?? '')) {
    return decision===null ? null : false;
  }
  if (decision===null) return id;
  if (id!==expected || !['ok','cancel'].includes(decision)) return false;
  const buttons=dialog.querySelectorAll(`[data-testid="confirm-dialog-${decision}"]`);
  const button=buttons[0];
  if (buttons.length!==1 || button.tagName!=='BUTTON' || !button.isConnected || button.disabled) return false;
  button.click();
  return true;
}

function launchMenuDomAction(tab,agent,action) {
  if (!['kimi-code','codex','claude-code','opencode'].includes(agent) || !['open','ready','launch'].includes(action)) return false;
  const active=document.querySelectorAll('.tab-strip-tab--active');
  if (active.length!==1 || active[0].getAttribute('data-tab-id')!==tab) return false;
  const actionable=(el)=>el?.tagName==='BUTTON' && el.isConnected && !el.disabled && el.getAttribute('aria-disabled')!=='true' && el.getClientRects().length>0;
  const toggles=document.querySelectorAll('[data-testid="tab-strip-new-menu"]');
  const toggle=toggles[0];
  if (toggles.length!==1 || !actionable(toggle)) return false;
  const expanded=toggle.getAttribute('aria-expanded');
  if (action==='open') {
    if (expanded==='false') toggle.click();
    return expanded==='false' || expanded==='true';
  }
  if (expanded!=='true') return false;
  const menus=document.querySelectorAll('.tab-strip-agent-menu[role="menu"]');
  if (menus.length!==1 || !menus[0].isConnected) return false;
  const items=menus[0].querySelectorAll(`[data-testid="tab-strip-launch-${agent}"][role="menuitem"]`);
  if (items.length!==1 || !actionable(items[0])) return false;
  if (action==='launch') items[0].click();
  return true;
}

// 启动或清理出现不确定事实时，强制向共享 g2PaneGuard 写入永久排除，阻断同 run 后续场景。
export function sealColdUncertainty({guard,pane,reason='cleanup_failed'}) {
  assertColdGuard(guard);
  if (!validGuardToken(pane)) return false;
  if (!guard.available(pane)) return true;
  const lease=guard.acquire({pane_id:pane,agent_id:'unknown',session_id:'unproven',generation:'unproven'});
  if (!lease) return true;
  if (!guard.exclude(lease,reason)) guard.exclude(lease,'cleanup_failed');
  return true;
}

// 冷启动临时样本 pane 的受守关闭：必须绑定四元组身份并校验不在既有 pane 集内，
// 持租约在打开确认框与点击确认前双侧复核，仅在证实关闭且工作区完好无在途请求后释放租约，否则永久封存。
export async function closeGuardedColdSample({
  guard,
  identity,
  priorKnown,
  verifyIdentity,
  activate,
  openClose,
  checkScope=async()=>true,
  confirmClose,
  cancelClose=async()=>{},
  verifyGone,
  workspaceReady=async()=>true,
  noRequests=async()=>true,
  onFailure=()=>{},
}) {
  assertColdGuard(guard);
  if (typeof verifyIdentity!=='function' || typeof openClose!=='function' ||
      typeof confirmClose!=='function' || typeof verifyGone!=='function' ||
      typeof workspaceReady!=='function' || typeof noRequests!=='function') {
    throw new Error('verify_g2_guard_missing');
  }
  if (!validGuardIdentity(identity)) {
    onFailure('identity_missing');
    return {closed:false,lease_released:false,had_lease:false,reason:'identity_missing'};
  }
  const original=Object.freeze(Object.fromEntries(GUARD_IDENTITY_KEYS.map((key)=>[key,identity[key]])));
  if (!(priorKnown instanceof Set) || priorKnown.has(original.pane_id)) {
    onFailure('cleanup_scope_invalid');
    return {closed:false,lease_released:false,had_lease:false,reason:'cleanup_scope_invalid'};
  }
  if (!guard.available(original.pane_id)) {
    onFailure('pane_excluded');
    return {closed:false,lease_released:false,had_lease:false,reason:'pane_excluded'};
  }
  const lease=guard.acquire(original);
  if (!lease) {
    onFailure('pane_excluded');
    return {closed:false,lease_released:false,had_lease:false,reason:'pane_excluded'};
  }
  const checks=guardedScopeChecks({guard,lease:()=>lease,identity:original,probe:()=>verifyIdentity(original)});
  let opened=false, openCtx=null, closed=false, released=false, failReason='cleanup_failed';
  try {
    if (!await checks.write()) {
      failReason='scope_changed';
      onFailure('identity_before_open');
      return {closed:false,lease_released:false,had_lease:true,reason:failReason};
    }
    if (typeof activate==='function') {
      if (!guard.owns(lease,original) || await activate(original)!==true || !await checks.write()) {
        failReason='scope_changed';
        onFailure('activate');
        return {closed:false,lease_released:false,had_lease:true,reason:failReason};
      }
    }
    openCtx=guard.owns(lease,original) ? await openClose(original,()=>guard.owns(lease,original)) : null;
    if (!openCtx) {
      failReason='cleanup_failed';
      onFailure('open');
      return {closed:false,lease_released:false,had_lease:true,reason:failReason};
    }
    opened=true;
    if (!await checks.write() || await checkScope(original,openCtx)!==true || !guard.owns(lease,original)) {
      opened=false;
      try { await cancelClose(openCtx); } catch {}
      failReason='scope_changed';
      onFailure('identity_before_confirm');
      return {closed:false,lease_released:false,had_lease:true,reason:failReason};
    }
    opened=false;
    await confirmClose(openCtx);
    if (await verifyGone(original)!==true) {
      failReason='cleanup_failed';
      onFailure('gone');
      return {closed:false,lease_released:false,had_lease:true,reason:failReason};
    }
    closed=true;
    released=await releaseG2Pane({
      guard,
      lease,
      identity:original,
      restoration:'pane_closed',
      restoreProof:async()=>closed && await verifyGone(original)===true,
      verify:async()=>await verifyGone(original)===true,
      ready:async()=>await workspaceReady()===true,
      noRequests,
    });
    if (!released) {
      failReason='restoration_unproven';
      onFailure('release');
    }
    return {closed:closed && released,lease_released:released,had_lease:true,reason:released ? null : failReason};
  } catch {
    if (opened) { try { await cancelClose(openCtx); } catch {} }
    onFailure(failReason);
    return {closed:false,lease_released:false,had_lease:true,reason:failReason};
  } finally {
    if (!released) guard.exclude(lease,failReason);
  }
}

async function panelFor(pane) {
  if (!validGuardToken(pane)) throw new Error('pane_mismatch');
  const scope=await readOnly.paneTabScope(pane);
  if (!scope || !Array.isArray(scope.pane_ids) || scope.pane_ids.length!==1 || scope.pane_ids[0]!==pane) throw new Error('pane_mismatch');
  const panel=ui.browser.$(`[data-testid="terminal-panel"]:has(textarea[data-pane-id="${pane}"])`);
  const tab=await panel.getAttribute('data-tab-id');
  if (typeof tab!=='string' || !/^[a-f0-9-]{36}$/.test(tab) || scope.tab_id!==tab || (await panel.$$('textarea[data-pane-id]')).length!==1) {
    throw new Error('pane_mismatch');
  }
  return {panel,tab};
}

async function selectPane(pane,ctx,code) {
  const {tab}=await panelFor(pane);
  await ui.browser.$(`.tab-strip-tab[data-tab-id="${tab}"]`).click();
  await ui.waitForStep(async()=>await activePaneId()===pane,{signal:ctx.signal,timeout:10000,code});
  return tab;
}

async function identifyColdSample(pane,agent,expectedGeneration) {
  if (!validGuardToken(pane)) return null;
  const os=await readOnly.agentRuntimeInstance(pane).catch(()=>null);
  if (os?.tab_id!==pane || os.agent_id!==agent || typeof os.generation!=='string' || !os.generation) return null;
  if (expectedGeneration && os.generation!==expectedGeneration) return null;
  const frame=await readOnly.observationFeed().catch(()=>null);
  const hits=frame?.gap===false && frame.initialized===true && Array.isArray(frame.instances)
    ? frame.instances.filter((item)=>
      item.pane_id===pane && item.agent_id===agent && item.generation===os.generation &&
      typeof item.session_id==='string' && item.session_id.length>0)
    : [];
  if (hits.length!==1) return null;
  const identity={pane_id:pane,agent_id:agent,generation:os.generation,session_id:hits[0].session_id};
  return validGuardIdentity(identity) ? identity : null;
}

async function closeSamplePaneGuarded({ctx,identity,priorKnown,workspace,baselineObsCount}) {
  let targetPanel=null;
  const verifyIdentity=async(target)=>{
    try {
      await panelFor(target.pane_id);
      const os=await readOnly.agentRuntimeInstance(target.pane_id).catch(()=>null);
      if (os?.tab_id!==target.pane_id || os.agent_id!==target.agent_id || os.generation!==target.generation) return false;
      const frame=await readOnly.observationFeed().catch(()=>null);
      const hits=frame?.gap===false && frame.initialized===true && Array.isArray(frame.instances)
        ? frame.instances.filter((item)=>
          item.pane_id===target.pane_id && item.agent_id===target.agent_id &&
          item.generation===target.generation && item.session_id===target.session_id)
        : [];
      return hits.length===1;
    } catch { return false; }
  };
  const verifyGone=async(target)=>{
    const goneDom=targetPanel ? !(await targetPanel.isExisting().catch(()=>true)) : true;
    const scope=await readOnly.paneTabScope(target.pane_id).catch(()=>'unavailable');
    const ids=await readOnly.paneIds().catch(()=>null);
    const os=await readOnly.agentRuntimeInstance(target.pane_id).catch(()=>null);
    return goneDom && scope===null && Array.isArray(ids) && !ids.includes(target.pane_id) && os===null;
  };
  const workspaceReady=async()=>{
    try {
      await panelFor(workspace);
      return await readOnly.paneSessionReady(workspace).catch(()=>false)===true;
    } catch { return false; }
  };
  const noRequests=async()=>{
    if (ctx.fixtureControl) return ctx.fixtureControl.controlsIdle() && ctx.fixtureControl.requestsIdle();
    if (typeof ctx.fixtureObservations==='function') {
      const list=ctx.fixtureObservations();
      return Array.isArray(list) && list.length===baselineObsCount;
    }
    return true;
  };
  return closeGuardedColdSample({
    guard:ctx.g2PaneGuard,
    identity,
    priorKnown,
    verifyIdentity,
    activate:async(target)=>{
      await selectPane(target.pane_id,ctx,'g2-cold-close-pane');
      return await activePaneId()===target.pane_id;
    },
    openClose:async(target,owns)=>{
      if (await ui.visible(ui.browser.$('[data-testid="confirm-dialog"]'))) return null;
      const found=await panelFor(target.pane_id);
      const allIds=await readOnly.paneIds().catch(()=>[]);
      if (!Array.isArray(allIds) || !allIds.some((pane)=>pane!==target.pane_id) || await activePaneId()!==target.pane_id || ctx.signal?.aborted || !owns()) return null;
      targetPanel=found.panel;
      const clicked=await ui.browser.$(`[data-tab-close="${found.tab}"]`).execute((button,tab)=>{
        const active=button.closest('.tab-strip-tab--active');
        if (button.tagName!=='BUTTON' || button.getAttribute('data-tab-close')!==tab || active?.getAttribute('data-tab-id')!==tab || document.querySelector('[data-testid="confirm-dialog"]')) return false;
        button.click();
        return true;
      },found.tab);
      if (clicked!==true) return null;
      const confirmId=await ui.waitForStep(()=>ui.browser.execute(closeDialogDomAction,null,null),{signal:ctx.signal,timeout:10000,code:'g2-cold-close-dialog'});
      return confirmId ? {tab:found.tab,confirmId} : null;
    },
    checkScope:async(target,openCtx)=>{
      const first=await panelFor(target.pane_id);
      if (first.tab!==openCtx.tab || ctx.signal?.aborted) return false;
      return await ui.browser.execute(closeDialogDomAction,null,null)===openCtx.confirmId;
    },
    confirmClose:async(openCtx)=>{
      if (ctx.signal?.aborted || await ui.browser.execute(closeDialogDomAction,openCtx.confirmId,'ok')!==true) {
        throw new Error('scope_changed');
      }
      await ui.waitForStep(async()=>await verifyGone(identity) ? true : null,{signal:ctx.signal,timeout:15000,code:'g2-cold-close'});
    },
    cancelClose:async(openCtx)=>{
      if (openCtx?.confirmId) await ui.browser.execute(closeDialogDomAction,openCtx.confirmId,'cancel');
    },
    verifyGone,
    workspaceReady,
    noRequests,
  });
}

export async function runG2ColdStart(ctx) {
  if (typeof ctx?.runId!=='string' || !/^[a-f0-9]{12}$/.test(ctx.runId)) throw new Error('verify_g2_run_invalid');
  assertColdGuard(ctx.g2PaneGuard);
  const groups=Object.entries(versions).map(([agent,version])=>({platform:'macos-arm64',agent,version,capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'}));
  if (ctx.g2PaneGuard.counts().excluded!==0) {
    return {ok:false,scope:'launch_discovery_scheduler_unverified',eligibility:'excluded_from_frozen_cold',groups,rows:[],blocked:[{reason:'pane_excluded'}],diagnostic_summary:summarizeG2({groups,attempts:[]})};
  }
  const evidence_file=g2EvidencePath(ctx,'cold-attempts');
  const record=createColdRecorder({path:evidence_file,groups,contracts:G2_CONTRACTS});
  const rows=[], blocked=[]; let serial=0;
  const add=({attempt,reason},truthSource)=>{const row={attempt,reason};record(row,truthSource);rows.push(row);};
  const original=await running.list();
  const initialIds=await readOnly.paneIds().catch(()=>null);
  if (!Array.isArray(initialIds) || original.some((a)=>Object.hasOwn(versions,a.agentId) && !a.origin && !ctx.g2PaneGuard.available(a.paneId))) {
    return {ok:false,scope:'launch_discovery_scheduler_unverified',eligibility:'excluded_from_frozen_cold',evidence_file,groups,rows,blocked:[{reason:'pane_excluded'}],diagnostic_summary:summarizeG2({groups,attempts:[]})};
  }
  const known=new Set(initialIds);
  for (const a of original) if (validGuardToken(a.paneId)) known.add(a.paneId);
  const workspace=await prepareWorkspaceTab({...ctx,workspaceCwd:`${ctx.runHome}/work`});
  known.add(workspace);
  groupsLoop: for (const [index,group] of groups.entries()) {
    if (ctx.g2PaneGuard.counts().excluded!==0 || !ctx.g2PaneGuard.available(workspace)) {
      blocked.push({agent_id:group.agent,reason:'pane_excluded'});
      break groupsLoop;
    }
    const catalog=(await readOnly.agentsList())?.agents ?? [];
    const entry=catalog.find((a)=>a.id===group.agent);
    if (entry?.version!==group.version || entry.installed!==true || entry.runtime_visible===false) {blocked.push({agent_id:group.agent,reason:'not_ready',scheduled:21});continue;}
    const other=original.find((a)=>a.agentId!==group.agent && Object.hasOwn(versions,a.agentId) && !a.origin && ctx.g2PaneGuard.available(a.paneId));
    if (other && ctx.g2PaneGuard.counts().excluded===0) add(await measureColdNegative({id:`c-${++serial}`,instance:`negative-${index+1}`,group,pane:other.paneId,identity:readOnly.agentRuntimeInstance,read:readOnly.observationFeed,now:clock}),'other_agent_os_identity');
    else add({attempt:base(`c-${++serial}`,`negative-${index+1}`,group),reason:'identity_missing'},'other_agent_os_identity');
    let valid=0;
    for (let i=0;i<40 && valid<20;i++) {
      if (ctx.g2PaneGuard.counts().excluded!==0 || !ctx.g2PaneGuard.available(workspace)) {
        blocked.push({agent_id:group.agent,reason:'pane_excluded'});
        break groupsLoop;
      }
      // 回到共同项目 shell，避免继承上一次新建 pane 的目录。
      let workspaceTab;
      try {
        workspaceTab=await selectPane(workspace,ctx,'g2-cold-workspace');
      } catch {
        blocked.push({agent_id:group.agent,reason:'setup_failed'});
        break groupsLoop;
      }
      const priorKnown=new Set(known);
      const currentIds=await readOnly.paneIds().catch(()=>null);
      if (!Array.isArray(currentIds) || currentIds.some((pane)=>!priorKnown.has(pane))) {
        sealColdUncertainty({guard:ctx.g2PaneGuard,pane:workspace,reason:'scope_changed'});
        blocked.push({agent_id:group.agent,reason:'setup_failed'});
        break groupsLoop;
      }
      const baselineObsCount=typeof ctx.fixtureObservations==='function' ? (ctx.fixtureObservations()?.length ?? 0) : 0;
      const result=await measureColdPositive({id:`c-${++serial}`,instance:`cold-${index+1}-${i+1}`,group,now:clock,
        discover:async()=>{
          if (ctx.g2PaneGuard.counts().excluded!==0 || await activePaneId()!==workspace) throw new Error('scope_changed');
          const {tab}=await panelFor(workspace);
          if (tab!==workspaceTab || await ui.browser.execute(launchMenuDomAction,tab,group.agent,'open')!==true) throw new Error('launch_menu_scope_unproven');
          const ready=await ui.waitForStep(()=>ui.browser.execute(launchMenuDomAction,tab,group.agent,'ready'),{signal:ctx.signal,timeout:60000,code:'g2-cold-launch-item'}).catch(()=>false);
          if (ready!==true) throw new Error('launch_item_unavailable');
          return async()=>{
            if (ctx.signal?.aborted || ctx.g2PaneGuard.counts().excluded!==0 || await ui.browser.execute(launchMenuDomAction,tab,group.agent,'launch')!==true) {
              throw new Error('launch_click_scope_changed');
            }
          };
        },
        pane:async()=>uniqueNewPane(await readOnly.paneIds().catch(()=>[]),priorKnown,await activePaneId().catch(()=>null)),
        settlement:async(p)=>{const el=ui.browser.$(`[data-testid="terminal-panel"]:has(textarea[data-pane-id="${p}"]) [data-testid="agent-launch-phase"]`);return await ui.visible(el) && await el.getAttribute('data-phase')==='observed';},
        identity:readOnly.agentRuntimeInstance,read:readOnly.observationFeed,
        sleep:()=>new Promise((resolve)=>setTimeout(resolve,250))});
      add(result,'menu_settlement_and_os_identity');
      if (result.attempt.expected==='present' && result.attempt.observed==='present') valid++;
      console.log(`[dev-verify] g2_cold agent=${group.agent} attempt=${i+1} matched=${valid} reason=${result.reason}`);
      const postIds=await readOnly.paneIds().catch(()=>null);
      const addedPanes=Array.isArray(postIds) ? postIds.filter((pane)=>!priorKnown.has(pane)) : null;
      if (!result.clicked && Array.isArray(addedPanes) && addedPanes.length===0 && !result.pane) {
        blocked.push({agent_id:group.agent,reason:'launch_failed'});
        break groupsLoop;
      }
      // 点击可能已成功但回执丢失；不确定时封存守卫并停止，避免关闭错误的用户 pane。
      const candidatePane=result.pane && !priorKnown.has(result.pane)
        ? result.pane
        : (Array.isArray(addedPanes) && addedPanes.length===1 ? addedPanes[0] : null);
      if (!candidatePane || priorKnown.has(candidatePane)) {
        sealColdUncertainty({guard:ctx.g2PaneGuard,pane:workspace,reason:'cleanup_failed'});
        blocked.push({agent_id:group.agent,reason:'cleanup_failed'});
        break groupsLoop;
      }
      known.add(candidatePane);
      const identity=await ui.waitForStep(
        ()=>identifyColdSample(candidatePane,group.agent,result.launchGeneration),
        {signal:ctx.signal,timeout:15000,interval:250,code:'g2-cold-sample-identity'},
      ).catch(()=>null);
      if (!identity) {
        sealColdUncertainty({guard:ctx.g2PaneGuard,pane:candidatePane,reason:'identity_missing'});
        blocked.push({agent_id:group.agent,reason:'cleanup_failed'});
        break groupsLoop;
      }
      const cleanup=await closeSamplePaneGuarded({ctx,identity,priorKnown,workspace,baselineObsCount}).catch(()=>{
        sealColdUncertainty({guard:ctx.g2PaneGuard,pane:candidatePane,reason:'cleanup_failed'});
        return {closed:false,lease_released:false};
      });
      if (!cleanup.closed || !cleanup.lease_released) {
        blocked.push({agent_id:group.agent,reason:'cleanup_failed'});
        break groupsLoop;
      }
    }
  }
  return {ok:false,scope:'launch_discovery_scheduler_unverified',eligibility:'excluded_from_frozen_cold',evidence_file,groups,rows,blocked,diagnostic_summary:summarizeG2({groups,attempts:rows.map((r)=>r.attempt)})};
}
