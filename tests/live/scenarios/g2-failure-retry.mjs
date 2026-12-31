// 只测 failure-retry；独立回执缺失即 Unknown，不构成整项 G2 验收。
import {g2EvidencePath, G2_CONTRACTS} from './g2-evidence-paths.mjs';
import {runGuardedPane, guardedKey} from './g2-probe-pane.mjs';
import {captureTransition, readFrameBounded} from './g2-capture.mjs';
const itemFor=(frame,id)=>frame?.initialized===true && frame.gap===false && Array.isArray(frame.instances)
 ? frame.instances.filter((v)=>['pane_id','session_id','generation','agent_id'].every((k)=>v[k]===id[k])):[];
const base=(id,instance,group)=>({id,instance,group,expected:'unknown',observed:'unknown',truth_ms:null,observed_ms:null,safety:null});
const time=(v)=>Number.isSafeInteger(v) && v>=0;

// 目前没有独立 CLI 响应可证明重试完成；空 composer 不作为解封依据。
export function runGuardedRetryProbe(options) {
 return runGuardedPane({...options,restoration:'submitted_recovered',restoreProof:()=>false});
}

export async function measureRetryPositive({id,instance,group,identity,ready,verify,arm,submit,waitFailure,waitRetry,protocol,read,now,sleep,release,clear}) {
 const attempt=base(id,instance,group); let held=null,reason='not_ready';
 const stop=Symbol('stop');
 try {
  if (!await ready() || !await verify()) throw stop;
  const controls=arm();
  if (!controls?.failed || !controls?.retry || controls.failed===controls.retry) {reason='probe_failed';throw stop;}
  if (!await verify()) {reason='identity_missing';throw stop;}
  await submit();
  const failure=await waitFailure(controls.failed);
  if (!failure || failure.id!==controls.failed || failure.mode!=='failure' || failure.protocol!==protocol || !time(failure.truth_ms)) {reason='receipt_missing';throw stop;}
  if (!await verify()) {reason='identity_missing';throw stop;}
  // 从失败回执起并行监测重试状态；真实第二次请求可能在状态边沿之后才到达。
  const retryPromise=Promise.resolve().then(()=>waitRetry(controls.retry)).catch(()=>null);
  let observation={observed:'unknown',observed_ms:null,reason:'preobserved_or_missing'};
  try {
   const baseline=await readFrameBounded(read,8000);
   const at=now();
   if (!time(at) || at<failure.truth_ms) observation.reason='clock_invalid';
   else if (at-failure.truth_ms>8000) observation.reason='timeout';
   else {
    const items=itemFor(baseline,identity);
    if(items.length===1 && ['idle_candidate','active','running'].includes(items[0].activity))
     observation=await captureTransition({identity,baseline,truthMs:failure.truth_ms,target:'retrying',timeoutMs:8000,now,read,sleep});
   }
  } catch(error) {observation.reason=error?.message==='read_timeout'?'read_timeout':'probe_failed';}
  const retryReceipt=await retryPromise;
  if (!retryReceipt?.id || retryReceipt.control_id!==controls.retry || retryReceipt.protocol!==protocol || !time(retryReceipt.truth_ms) || retryReceipt.truth_ms<failure.truth_ms) {reason='receipt_missing';throw stop;}
  held=retryReceipt;
  const checkedAt=now();
  if(!time(checkedAt) || checkedAt<held.truth_ms || (observation.observed_ms!==null && checkedAt<observation.observed_ms)) {reason='clock_invalid';throw stop;}
  if (!await verify()) {reason='identity_missing';throw stop;}
  attempt.expected='present';attempt.truth_ms=failure.truth_ms;
  // 全局 revision 可由其他 pane 推进；目标实例本身缺真值之后的新鲜采样证据。
  // 保留独立真值，但不能把任何投影状态当作有效观察或时延。
  reason=observation.observed==='present'?'source_freshness_unproven':observation.reason;
 } catch(error) {if(error!==stop) reason=error?.message==='read_timeout'?'read_timeout':'probe_failed';}
 finally {
  try {if(held?.id && !release(held.id)) reason='cleanup_failed';} catch {reason='cleanup_failed';}
  try {clear();} catch {reason='cleanup_failed';}
  if(reason==='cleanup_failed') {attempt.observed='unknown';attempt.observed_ms=null;}
 }
 return {attempt,reason};
}

export async function measureRetryNegative({id,instance,group,identity,ready,verify,none,read,now}) {
 const attempt=base(id,instance,group);
 try {
  if (!await ready() || !await verify() || !none()) return {attempt,reason:'not_ready'};
  const truth=now();
  const frame=await readFrameBounded(read,8000);
  const end=now();
  if(!time(truth)||!time(end)||end<truth) return {attempt,reason:'clock_invalid'};
  if(!await verify() || !none()) return {attempt,reason:'identity_missing'};
  const items=itemFor(frame,identity);
  if(items.length!==1 || !['idle_candidate','retrying'].includes(items[0].activity)) return {attempt,reason:'identity_missing'};
  attempt.expected='absent';attempt.truth_ms=truth;
  // 未证明该 pane 的采样发生在独立真值之后；正反例同样保守。
  return {attempt,reason:'source_freshness_unproven'};
 } catch(error) {return {attempt,reason:error?.message==='read_timeout'?'read_timeout':'probe_failed'};}
}

import {randomBytes,createHash} from 'node:crypto';
import {join} from 'node:path';
import {readFileSync,writeFileSync,appendFileSync} from 'node:fs';
import {activePaneId,readOnly,running,ui} from '../webdriver-page.mjs';
import {chooseG2Candidate} from './g2-sample.mjs';
import {summarizeG2} from './g2-metrics.mjs';
import {discardOwnedControls} from './g2-control-scope.mjs';
const versions={'kimi-code':'2.8.1',codex:'0.172.0','claude-code':'2.1.319',opencode:'1.19.5'};
const protocols={'kimi-code':'chat_completions',codex:'responses','claude-code':'messages',opencode:'chat_completions'};

const clock=()=>Number(process.hrtime.bigint()/1_000_000n);
const reasons=new Set(['not_ready','receipt_missing','identity_missing','preobserved_or_missing','matched','invalid_baseline','clock_invalid','timeout','read_timeout','read_failed','gap_or_invalid','conflict','poll_limit','probe_failed','cleanup_failed','no_controlled_request','source_freshness_unproven']);
export function createRetryRecorder({path,groups,contracts}) {
 if(!Array.isArray(contracts)||!contracts.length||contracts.some((c)=>typeof c?.path!=='string'||!/^[a-f0-9]{64}$/.test(c.sha256)||createHash('sha256').update(readFileSync(c.path)).digest('hex')!==c.sha256)) throw new Error('g2_contract_invalid');
 summarizeG2({groups,attempts:[]});
 writeFileSync(path,`${JSON.stringify({type:'g2_failure_retry_attempts',contract_sha256:contracts.map((c)=>c.sha256),groups})}\n`,{flag:'wx',mode:0o600});
 const seen=new Set();
 return (row,truth_source)=>{
  if(!row||Object.keys(row).sort().join(',')!=='attempt,reason'||!reasons.has(row.reason)||!['failure_finish_and_retry_receipt','no_controlled_request'].includes(truth_source)||seen.has(row.attempt?.id)) throw new Error('g2_record_invalid');
  summarizeG2({groups,attempts:[row.attempt]});
  appendFileSync(path,`${JSON.stringify({...row,event_type:'failure-retry',truth_source})}\n`,{mode:0o600});seen.add(row.attempt.id);
 };
}

export async function runG2FailureRetry(ctx) {
 if(!ctx.g2PaneGuard || typeof ctx.g2PaneGuard.available!=='function') throw new Error('verify_g2_guard_missing');
 if(typeof ctx.runId!=='string'||!/^[a-f0-9]{12}$/.test(ctx.runId)) throw new Error('verify_g2_run_invalid');
 const groups=Object.entries(versions).map(([agent,version])=>({platform:'macos-arm64',agent,version,capability:'native-or-screen',scenario:'failure-retry',metric:'active',bucket:'supported'}));
 const evidence_file=g2EvidencePath(ctx,'failure-retry-attempts');
 const record=createRetryRecorder({path:evidence_file,groups,contracts:G2_CONTRACTS});
 const rows=[],blocked=[];let serial=0;
 const writeFailed=Symbol('write_failed');
 const add=(row,source)=>{try {record(row,source);} catch {throw writeFailed;}rows.push(row);};
 const agents=await running.list();
 groupsLoop: for(const [index,group] of groups.entries()) {
  try {
   const entry=((await readOnly.agentsList())?.agents??[]).find((x)=>x.id===group.agent);
   if(entry?.version!==group.version || entry.installed!==true || entry.runtime_visible===false) {blocked.push({agent_id:group.agent,reason:'not_ready',scheduled:21});continue;}
   const choices=agents.filter((a)=>a.agentId===group.agent && !a.origin);
   const select=async(pane)=>{
    const panel=ui.browser.$(`[data-testid="terminal-panel"]:has(textarea[data-pane-id="${pane}"])`);
    const tab=await panel.getAttribute('data-tab-id');
    if(typeof tab!=='string'||!/^[a-f0-9-]{36}$/.test(tab)) throw new Error('invalid_tab');
    await ui.browser.$(`.tab-strip-tab[data-tab-id="${tab}"]`).click();
    await ui.waitForStep(async()=>await activePaneId()===pane,{signal:ctx.signal,timeout:10000,code:'g2-retry-pane'});
   };
   const candidate=await chooseG2Candidate(choices,async(a)=>{
    if(!ctx.g2PaneGuard.available(a.paneId))return null;
    await select(a.paneId);
    const os=await readOnly.agentRuntimeInstance(a.paneId).catch(()=>null);
    if(os?.tab_id!==a.paneId||os.agent_id!==group.agent||typeof os.generation!=='string'||!os.generation) return null;
    const feed=await readOnly.observationFeed();
    const hits=feed?.gap===false&&feed.initialized===true&&Array.isArray(feed.instances)?feed.instances.filter((v)=>v.pane_id===a.paneId && v.agent_id===group.agent && v.generation===os.generation && typeof v.session_id==='string'&&v.session_id.length):[];
    if(hits.length!==1) return null;
    const identity={pane_id:a.paneId,agent_id:group.agent,generation:os.generation,session_id:hits[0].session_id};
    const ready=await readOnly.composerReady(a.paneId,group.agent,identity.generation,identity.session_id).catch(()=>false);
    return {pane:a.paneId,identity,ready};
   });
   if(!candidate) {blocked.push({agent_id:group.agent,reason:'identity_unknown',scheduled:21});continue;}
   const pane=candidate.pane;
   const identity=Object.freeze(Object.fromEntries(['pane_id','agent_id','session_id','generation'].map((key)=>[key,candidate.identity[key]])));
   await select(pane);
   const verify=async()=>{
    if(await activePaneId()!==pane)return false;
    const a=await readOnly.agentRuntimeInstance(pane).catch(()=>null);
    if(a?.tab_id!==pane||a.agent_id!==group.agent||a.generation!==identity.generation) return false;
    const feed=await readOnly.observationFeed().catch(()=>null);
    if(itemFor(feed,identity).length!==1) return false;
    const b=await readOnly.agentRuntimeInstance(pane).catch(()=>null);
    return b?.tab_id===pane && b.agent_id===group.agent && b.generation===identity.generation && await activePaneId()===pane;
   };
   const ready=()=>readOnly.composerReady(pane,group.agent,identity.generation,identity.session_id);
   const none=()=>ctx.fixtureControl.controlsIdle()&&ctx.fixtureControl.requestsIdle();
   add(await measureRetryNegative({id:`fr-${++serial}`,instance:`negative-${index+1}`,group,identity,ready,verify,none,read:readOnly.observationFeed,now:clock}),'no_controlled_request');
   let valid=0;
   for(let i=0;i<40 && valid<20;i++) {
    const marker=`g2-${randomBytes(16).toString('hex')}`;const tickets=[];
    const guarded=await runGuardedRetryProbe({guard:ctx.g2PaneGuard,identity,verify,ready,noRequests:async()=>none(),
     run:async(keys)=>measureRetryPositive({id:`fr-${++serial}`,instance:`sample-${index+1}`,group,identity,ready,verify,protocol:protocols[group.agent],
     arm:()=>{if(!none()) throw new Error('control_busy');const failed=ctx.fixtureControl.queueControl({protocol:protocols[group.agent],mode:'failure',marker});tickets.push(failed);const retry=ctx.fixtureControl.queueControl({protocol:protocols[group.agent],mode:'hold',marker});tickets.push(retry);return {failed,retry};},
     // 每个可写字符前复核 OS 实例和 session，提交键也单独复核。
     submit:async()=>{for(const ch of `Reply briefly. ${marker}\n`)await guardedKey(keys,pane,ch,ctx.signal);},
     waitFailure:(id)=>ui.waitForStep(()=>ctx.fixtureControl.receipts().find((r)=>r.id===id)??null,{signal:ctx.signal,timeout:30000,code:'g2-failure-receipt'}),
     waitRetry:(id)=>ui.waitForStep(()=>ctx.fixtureControl.held().find((r)=>r.control_id===id)??null,{signal:ctx.signal,timeout:30000,code:'g2-retry-receipt'}),
     read:readOnly.observationFeed,now:clock,sleep:()=>new Promise((resolve)=>setTimeout(resolve,250)),release:(id)=>ctx.fixtureControl.releaseHeld(id),clear:()=>discardOwnedControls(ctx.fixtureControl,tickets),
    })});
    const result=guarded.result;
    add(result,'failure_finish_and_retry_receipt');
    if(result.attempt.expected==='present'&&result.attempt.observed==='present') valid++;
    console.log(`[dev-verify] g2_failure_retry agent=${group.agent} attempt=${i+1} matched=${valid} reason=${result.reason}`);
    if(guarded.had_lease && !guarded.lease_released) {blocked.push({agent_id:group.agent,reason:'pane_excluded'});break;}
    if(result.reason==='cleanup_failed') {blocked.push({agent_id:group.agent,reason:'cleanup_failed'});break groupsLoop;}
    if(result.reason==='source_freshness_unproven') {blocked.push({agent_id:group.agent,reason:'source_freshness_unproven'});break;}
    const recovered=await ui.waitForStep(async()=>await ready().catch(()=>false),{signal:ctx.signal,timeout:30000,interval:500,code:'g2-retry-ready'}).catch(()=>null);
    if(!recovered) {blocked.push({agent_id:group.agent,reason:'not_ready'});break;}
   }
  } catch(error) {
   if(error===writeFailed) throw error;
   blocked.push({agent_id:group.agent,reason:'setup_failed',scheduled:21});
  }
 }
 return {ok:false,scope:'failure_retry_only',evidence_file,groups,rows,blocked,summary:summarizeG2({groups,attempts:rows.map((r)=>r.attempt)})};
}
