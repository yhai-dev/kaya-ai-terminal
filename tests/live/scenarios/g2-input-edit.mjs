// 输入编辑验收逻辑。只消费闭集事实和独立 marker 证明，不读取屏幕正文。
import {g2EvidencePath, G2_CONTRACTS} from './g2-evidence-paths.mjs';
import { readFrameBounded } from './g2-capture.mjs';
import {parseG2AgentSelection,scheduledForOtherAgent} from './g2-run-selection.mjs';
import {guardedChunk,guardedSpecial} from './g2-probe-pane.mjs';

const IDENTITIES=['pane_id','session_id','generation','agent_id'];
const isTime=(n)=>Number.isSafeInteger(n) && n>=0;
const match=(row,id)=>IDENTITIES.every((key)=>typeof id?.[key]==='string' && id[key].length>0 && row?.[key]===id[key]);
const markerShape=(v)=>typeof v==='string' && /^g2-[0-9a-f]{32}$/.test(v);
const RETRY_SOURCE=new Set(['render_fingerprint_mismatch','source_busy_or_changed','source_watermark_changed','live_snapshot_mismatch','physical_rows_mismatch']);

async function readBounded(fn, ms, signal=null) {
  if (signal?.aborted) throw new DOMException('aborted', 'AbortError');
  if (!signal) return readFrameBounded(fn, ms);
  let timer;
  let onAbort;
  const tasks = [
    Promise.resolve().then(fn),
    new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error('read_timeout')), ms);
      timer.unref?.();
    }),
    new Promise((_, reject) => {
      onAbort = () => reject(new DOMException('aborted', 'AbortError'));
      signal.addEventListener('abort', onAbort, { once: true });
    }),
  ];
  try {
    return await Promise.race(tasks);
  } finally {
    clearTimeout(timer);
    if (onAbort) signal.removeEventListener('abort', onAbort);
  }
}

async function boundedCancel(fn, ms=5000) {
  if (typeof fn !== 'function') return;
  let timer;
  try {
    await Promise.race([
      Promise.resolve().then(fn),
      new Promise((resolve) => {
        timer = setTimeout(resolve, ms);
        timer.unref?.();
      }),
    ]);
  } catch {
  } finally {
    clearTimeout(timer);
  }
}

/** 正例 = 合成随机 marker 已键入但未提交；反例 = 独立证明空输入。 */
export async function measureInputEdit({id,instance,group,identity,marker,positive=true,ready,readyAfterCleanup=ready,verify,acquire,authorize,markerPresent,type,backspace,read,sample,now,sleep,timeoutMs=8000,safetyHooks=null,signal=null}) {
  const attempt={id,instance,group,expected:'unknown',observed:'unknown',truth_ms:null,observed_ms:null,safety:null};
  let reason='not_ready', dirty=false, proof=null, candidate=null, source_reason='none', cleanup_reason='not_needed', safety_witness;
  let safetyStarted=false, safetyFinished=false;
  const safely=(fn)=>readBounded(fn,5000,signal);
  try {
    if (signal?.aborted) throw new DOMException('aborted','AbortError');
    if (!markerShape(marker) || group?.agent!==identity?.agent_id ||
        (positive && !['kimi-code','codex','claude-code'].includes(identity.agent_id)) ||
        !await safely(verify) || !await safely(ready)) {
      if (signal?.aborted) throw new DOMException('aborted','AbortError');
      return {attempt,reason,proof,candidate,source_reason,cleanup_reason};
    }
    if (signal?.aborted) throw new DOMException('aborted','AbortError');
    if (await safetyHooks?.onBegin?.({positive}) === false) {
      reason='setup_anchors_unproven';
      return {attempt,reason,proof,candidate,source_reason,cleanup_reason};
    }
    safetyStarted=true;
    if (positive) {
      if (typeof acquire!=='function' || !await safely(acquire)) {
        if (signal?.aborted) throw new DOMException('aborted','AbortError');
        return {attempt,reason:'pane_excluded',proof,candidate,source_reason,cleanup_reason};
      }
      // 写入必须由调用方提供真正有界且可结算的直接输入；不对写入 Promise
      // 做竞速超时，避免后台迟到写入与清理交错。
      dirty=true;
      if (signal?.aborted) throw new DOMException('aborted','AbortError');
      if (typeof authorize!=='function' || !await safely(authorize)) throw new Error('lease_invalid');
      if (signal?.aborted) throw new DOMException('aborted','AbortError');
      await type(marker);
      if (signal?.aborted) throw new DOMException('aborted','AbortError');
      if (!await safely(verify) || !await safely(()=>markerPresent(marker))) throw new Error('marker_unproven');
      if (signal?.aborted) throw new DOMException('aborted','AbortError');
      // 紧随独立 marker 证明之后、取 truth_ms 之前拉起 Rust 真值相位，消除真值后的监控盲窗。
      await safetyHooks?.onTruth?.();
    }
    if (signal?.aborted) throw new DOMException('aborted','AbortError');
    const truth=now();
    if (!isTime(truth)) throw new Error('clock_invalid');
    attempt.expected=positive?'present':'absent'; attempt.truth_ms=truth;
    reason='source_freshness_unproven';
    for (let polls=0;polls<64;polls++) {
      if (signal?.aborted) break;
      const request=now();
      if (!isTime(request) || request<truth || (polls>0 && request-truth>timeoutMs)) break;
      let raw, frame, response;
      try {
        raw=await readBounded(()=>sample(positive,marker),Math.max(1,timeoutMs-(request-truth)),signal);
        if (signal?.aborted) break;
        response=now();
        if (!isTime(response) || response<request || response-truth>timeoutMs) break;
        frame=await readBounded(read,Math.max(1,timeoutMs-(response-truth)),signal);
      } catch (error) {
        if (signal?.aborted || error?.name==='AbortError') break;
        source_reason=error?.message==='read_timeout'?'read_timeout':'source_rejected';break;
      }
      if (signal?.aborted) break;
      const observed=now();
      if (!isTime(response) || response<request || !isTime(observed) || observed<response || observed-truth>timeoutMs) break;
      if (!frame || frame.gap!==false || frame.initialized!==true || !Array.isArray(frame.instances)) {source_reason='source_rejected';break;}
      const rows=frame.instances.filter((row)=>match(row,identity));
      if (rows.length!==1 || ['conflict','waiting_permission','waiting_input'].includes(rows[0].activity) || !await safely(verify)) {source_reason='source_rejected';break;}
      if (signal?.aborted) break;
      if (raw===null || (raw && Object.keys(raw).sort().join(',')==='retry_reason' && RETRY_SOURCE.has(raw.retry_reason))) {
        source_reason=raw===null?'sample_unavailable':raw.retry_reason;
        if (timeoutMs===0 || signal?.aborted) break;await sleep();continue;
      }
      if (!raw || typeof raw!=='object' || Array.isArray(raw) ||
          Object.keys(raw).sort().join(',')!==(positive?'activity,age_ms,epoch,input_state,marker,revision':'age_ms,epoch,input_state,revision') ||
          (positive && (raw.marker!==true || !['active','idle_candidate','waiting','unknown'].includes(raw.activity))) ||
          !['empty','non_empty','unknown'].includes(raw.input_state) || typeof raw.epoch!=='string' || !/^[A-Za-z0-9_.:-]{1,128}$/.test(raw.epoch) || raw.epoch!==frame.epoch ||
          typeof raw.revision!=='string' || !/^(0|[1-9]\d{0,19})$/.test(raw.revision) || BigInt(raw.revision)>18446744073709551615n ||
          typeof frame.revision!=='string' || !/^(0|[1-9]\d{0,19})$/.test(frame.revision) || BigInt(frame.revision)>18446744073709551615n ||
          !Number.isSafeInteger(raw.age_ms) || raw.age_ms<0 || raw.age_ms>30000) {source_reason='source_rejected';break;}
      if (positive ? BigInt(frame.revision)<BigInt(raw.revision) : frame.revision!==raw.revision) { source_reason='cursor_mismatch';if (timeoutMs===0 || signal?.aborted) break; await sleep(); continue; }
      const sameFrame={input_state:raw.input_state,age_ms:raw.age_ms,epoch:raw.epoch,revision:raw.revision,request_ms:request,response_ms:response,...(positive?{activity:raw.activity,marker:true}:{})};
      if (request-raw.age_ms<=truth) { source_reason='stale_source';if (timeoutMs===0 || signal?.aborted) break; await sleep(); continue; }
      if (positive ? !await safely(()=>markerPresent(marker)) : !await safely(ready)) break;
      if (signal?.aborted) break;
      const certified=now();
      if (!isTime(certified) || certified<observed || certified-truth>timeoutMs) break;
      if (positive && raw.activity==='idle_candidate') {
        candidate={kind:'idle_candidate_with_draft',observed_ms:certified,proof:sameFrame};
        reason='idle_candidate_with_draft'; break;
      }
      if (!['empty','non_empty'].includes(raw.input_state)) { source_reason='input_unknown';if (timeoutMs===0 || signal?.aborted) break; await sleep(); continue; }
      proof=sameFrame;
      attempt.observed=raw.input_state==='non_empty'?'present':'absent';
      attempt.observed_ms=certified; reason='matched'; break;
    }
  } catch { reason='probe_failed'; }
  finally {
    if (signal?.aborted) {
      await boundedCancel(safetyHooks?.onCancel);
      cleanup_reason='aborted';
      reason='cleanup_failed';
      attempt.observed='unknown';
      attempt.observed_ms=null;
      proof=null;
    } else {
      if (safetyStarted && safetyHooks?.onBeforeCleanup) {
        try {
          const res=await safetyHooks.onBeforeCleanup({attempt,reason,positive});
          if (res && typeof res==='object') {
            attempt.safety=res.safety;
            safety_witness=res.safety_witness;
          }
          safetyFinished=true;
        } catch {}
      }
      if (!safetyFinished) {
        await boundedCancel(safetyHooks?.onCancel);
      }
      if (signal?.aborted) {
        cleanup_reason='aborted';
        reason='cleanup_failed';
        attempt.observed='unknown';
        attempt.observed_ms=null;
        proof=null;
      } else if (dirty) {
        try {
          // 未能确认原实例上仍有完整 marker 时不补发任何删除键。
          cleanup_reason='authorize_unproven';
          if (typeof authorize!=='function' || !await safely(authorize)) throw new Error('cleanup_unproven');
          cleanup_reason='identity_unproven';
          if (!await safely(verify)) throw new Error('cleanup_unproven');
          cleanup_reason='marker_unproven';
          if (!await safely(()=>markerPresent(marker))) throw new Error('cleanup_unproven');
          for (let i=0;i<marker.length;i++) {
            if (signal?.aborted) throw new Error('cleanup_aborted');
            cleanup_reason='authorize_unproven';
            if (!await safely(authorize)) throw new Error('cleanup_identity_changed');
            cleanup_reason='identity_unproven';
            if (!await safely(verify)) throw new Error('cleanup_identity_changed');
            cleanup_reason='backspace_unsettled';
            await backspace();
          }
          cleanup_reason='identity_unproven';
          if (!await safely(verify)) throw new Error('cleanup_unproven');
          cleanup_reason='composer_unproven';
          if (!await safely(readyAfterCleanup)) throw new Error('cleanup_unproven');
          cleanup_reason='verified';
        } catch {
          if (signal?.aborted) cleanup_reason='aborted';
          reason='cleanup_failed'; attempt.observed='unknown'; attempt.observed_ms=null; proof=null;
        }
      }
    }
  }
  return {attempt,reason,proof,candidate,source_reason,cleanup_reason,...(safety_witness!==undefined?{safety_witness}:{})};
}

export function createInputEditWrites({keys,pane,settled,signal}) {
  return Object.freeze({
    type:(marker)=>settled(()=>guardedChunk(keys,pane,marker,signal)),
    backspace:()=>settled(()=>guardedSpecial(keys,pane,[{type:'keyDown',value:'\uE003'},{type:'keyUp',value:'\uE003'}],signal)),
  });
}

export function writeInputEditRow(record, rows, row) {
  try { record(row); } catch { throw new Error('g2_input_edit_evidence_failed'); }
  rows.push(row);
}

// Explicit local-only scenario; setup and full G2 verdict remain separate.
export async function runG2InputEdit(ctx) {
  const selectedAgent=parseG2AgentSelection(process.env);
  const {randomBytes}=await import('node:crypto');
  const {join}=await import('node:path');
  const {activePaneId,readOnly,running,ui}=await import('../webdriver-page.mjs');
  const {chooseG2Candidate,createQuietKeys}=await import('./g2-sample.mjs');
  const {primeWriteLogCursor,readTerminalWriteState,waitTerminalWriteSettled}=await import('./terminal-write-log.mjs');
  const {createInputEditRecorder}=await import('./g2-input-edit-evidence.mjs');
  const {releaseG2Pane}=await import('./g2-pane-guard.mjs');
  const {createSafetyWitnessRecorder}=await import('./g2-safety-witness.mjs');
  const {createAttemptSafetySession,matchesG2Setup,summarizeActiveG2}=await import('./g2-safety-runner.mjs');
  if (!ctx.g2PaneGuard || typeof ctx.g2PaneGuard.acquire!=='function' || typeof ctx.g2PaneGuard.available!=='function') throw new Error('verify_g2_guard_missing');
  const versions={'kimi-code':'2.8.1',codex:'0.172.0','claude-code':'2.1.319',opencode:'1.19.5'};
  const groups=Object.entries(versions).map(([agent,version])=>({platform:'macos-arm64',agent,version,capability:'screen',scenario:'input-edit',metric:'active',bucket:'supported'}));
  if (typeof ctx.runId!=='string' || !/^[a-f0-9]{12}$/.test(ctx.runId)) throw new Error('verify_g2_run_invalid');

  const evidence_file=g2EvidencePath(ctx,'input-edit-attempts');
  const safety_evidence_file=g2EvidencePath(ctx,'input-edit-safety');
  const record=createInputEditRecorder({path:evidence_file,groups,selectedAgent,contracts:G2_CONTRACTS});
  const recordWitness=createSafetyWitnessRecorder({path:safety_evidence_file,contracts:G2_CONTRACTS});
  const rows=[],blocked=[]; let serial=0,halted=false;
  const add=(row)=>writeInputEditRow(record,rows,row);
  const setup=ctx.g2Setup??null;
  const agents=setup ? await running.list() : [];
  const clock=()=>Number(process.hrtime.bigint()/1_000_000n);
  const wait=()=>new Promise((resolve)=>{
    if (ctx.signal?.aborted) { resolve(); return; }
    let done=false;
    const finish=()=>{
      if (done) return;
      done=true;
      clearTimeout(timer);
      ctx.signal?.removeEventListener('abort',finish);
      resolve();
    };
    const timer=setTimeout(finish,250);
    timer.unref?.();
    ctx.signal?.addEventListener('abort',finish,{once:true});
  });
  groupsLoop: for (const [index,group] of groups.entries()) {
    if (ctx.signal?.aborted) break;
    const skipped=scheduledForOtherAgent(selectedAgent,group.agent,21);
    if (skipped) {blocked.push(skipped);continue;}
    if (!matchesG2Setup(setup,await readOnly.observationFeed().catch(()=>null))) {
      blocked.push({agent_id:group.agent,reason:'setup_anchors_unproven',scheduled:21});
      continue;
    }
    const instance=`instance-${index+1}`; let count=0,lease=null;
    if (halted || group.agent==='opencode') {
      blocked.push({agent_id:group.agent,reason:halted?'cleanup_failed':'geometry_unproven',scheduled:21-count});
      continue;
    }
    try {
      const choices=agents.filter((a)=>a.agentId===group.agent && !a.origin);
      if (choices.length!==2) throw new Error('instance_missing');
      const select=async(pane)=>{
        const panel=ui.browser.$(`[data-testid="terminal-panel"]:has(textarea[data-pane-id="${pane}"])`);
        const tab=await panel.getAttribute('data-tab-id');
        if (typeof tab!=='string' || !/^[a-f0-9-]{36}$/.test(tab)) throw new Error('invalid_tab');
        await ui.browser.$(`.tab-strip-tab[data-tab-id="${tab}"]`).click();
        await ui.waitForStep(async()=>(await activePaneId())===pane,{signal:ctx.signal,timeout:10000,code:'g2-input-pane'});
      };
      const candidate=await chooseG2Candidate(choices,async(agent)=>{
        if (ctx.signal?.aborted) return null;
        const pane=agent.paneId;if (!ctx.g2PaneGuard.available(pane)) return null;await select(pane);
        const frame=await readOnly.observationFeed().catch(()=>null);
        const identities=frame?.gap===false && frame.initialized===true ? frame.instances.filter((row)=>row.pane_id===pane && row.agent_id===group.agent && row.generation && row.session_id) : [];
        if (identities.length!==1) return null;
        const identity=identities[0];
        const ready=await readOnly.composerReady(pane,group.agent,identity.generation,identity.session_id).catch(()=>false);
        return {pane,identity,ready};
      });
      if (ctx.signal?.aborted) break groupsLoop;
      if (!candidate?.ready) throw new Error('not_ready');
      const {pane,identity}=candidate; await select(pane);
      const verify=async()=>{
        const a=await readOnly.agentRuntimeInstance(pane).catch(()=>null);
        if (a?.tab_id!==pane || a.agent_id!==group.agent || a.generation!==identity.generation) return false;
        const feed=await readOnly.observationFeed().catch(()=>null);
        if (feed?.gap!==false || feed.initialized!==true || feed.instances.filter((row)=>match(row,identity)).length!==1) return false;
        const b=await readOnly.agentRuntimeInstance(pane).catch(()=>null);
        return b?.tab_id===pane && b.agent_id===group.agent && b.generation===identity.generation;
      };
      const ready=async()=>ctx.fixtureControl.controlsIdle() && ctx.fixtureControl.requestsIdle() && await readOnly.composerReady(pane,group.agent,identity.generation,identity.session_id);
      const logsDir=join(ctx.runHome,'.kaya','logs');
      const settled=async(write)=>{
        const cursor=primeWriteLogCursor(logsDir); const before=readTerminalWriteState(logsDir,pane,{cursor});
        await write();
        await waitTerminalWriteSettled({logsDir,paneId:pane,before,cursor,signal:ctx.signal,timeoutMs:15000});
      };
      let backspaces=0;
      const keys=createQuietKeys({guard:ctx.g2PaneGuard,lease:()=>lease,identity,verify});
      const inputWrites=createInputEditWrites({keys,pane,settled,signal:ctx.signal});
      const common={instance,group,identity,ready,readyAfterCleanup:()=>ui.waitForStep(ready,{signal:ctx.signal,timeout:3000,interval:150,code:'g2-input-cleanup-ready'}).catch(()=>false),verify,now:clock,sleep:wait,
        acquire:async()=>{lease=ctx.g2PaneGuard.acquire(identity);return !!lease;},
        authorize:async()=>ctx.g2PaneGuard.owns(lease,identity),
        markerPresent:(marker)=>ui.waitForStep(async()=>await readOnly.syntheticMarker(pane,group.agent,identity.generation,identity.session_id,marker).catch(()=>false),
          {signal:ctx.signal,timeout:4500,interval:250,code:'g2-input-marker'}).catch(()=>false),
        sample:async(positive,marker)=>{
          if (!positive) return readOnly.screenInputSampleAge(pane,group.agent,identity.generation,identity.session_id);
          const value=await readOnly.draftCheckpointDiagnostic(pane,group.agent,identity.generation,identity.session_id,marker);
          if (value?.reason==='ready') return value.checkpoint;
          if (RETRY_SOURCE.has(value?.reason)) return {retry_reason:value.reason};
          throw new Error('source_rejected');
        },
        read:()=>readOnly.observationFeed(),
        type:inputWrites.type,
        backspace:async()=>{await inputWrites.backspace();backspaces++;},
      };
      for(let i=0;i<21;i++) {
        if (ctx.signal?.aborted) break;
        const marker=`g2-${randomBytes(16).toString('hex')}`;
        const attemptId=`a-${++serial}`;
        const positive=i!==0;
        lease=null;backspaces=0;
        const safetySession=createAttemptSafetySession({
          readOnly,
          setup,
          fixtureObservations:ctx.fixtureControl?.observations,
        });
        const targetBinding={pane_id:identity.pane_id,agent_id:identity.agent_id,generation:identity.generation,session_id:identity.session_id};
        const safetyHooks={
          onBegin:async()=>{
            return safetySession.begin({
              mode:'active_target',
              agent:group.agent,
              target:targetBinding,
              idleCheckArmed:!positive,
            });
          },
          onTruth:async()=>{await safetySession.markTruth(true);},
          onBeforeCleanup:async({attempt})=>{
            if (attempt.expected!=='unknown' && attempt.observed!=='unknown') {
              await safetySession.captureUiWindow({identity:targetBinding,waitBeforeMs:150,dwellMs:200,signal:ctx.signal});
            }
            return safetySession.finish({
              attemptId,
              scenario:'input-edit',
              expected:attempt.expected,
              truthWindowProven:attempt.expected!=='unknown',
              uiRequired:false,
              allowedWriteClass:positive?'direct_ui':'none',
              expectedCliRequests:0,
              recordWitness,
            });
          },
          onCancel:()=>safetySession.cancel(),
        };
        const result=await measureInputEdit({...common,id:attemptId,marker,positive,safetyHooks,signal:ctx.signal});
        add(result);count++;
        console.log(`[dev-verify] g2_input_edit agent=${group.agent} attempt=${i+1} reason=${result.reason}`);
        if (ctx.signal?.aborted) {
          if (lease) {
            ctx.g2PaneGuard.exclude(lease,'cancelled');
            lease=null;
          }
          halted=true;
          blocked.push({agent_id:group.agent,reason:'cancelled'});
          if(count<21) blocked.push({agent_id:group.agent,reason:'unattempted',scheduled:21-count});
          break groupsLoop;
        }
        if (lease) {
          const erased=backspaces===marker.length && result.reason!=='cleanup_failed';
          const released=await releaseG2Pane({guard:ctx.g2PaneGuard,lease,identity,restoration:'marker_erased',
            restoreProof:async()=>erased,verify,ready,noRequests:async()=>ctx.fixtureControl.controlsIdle() && ctx.fixtureControl.requestsIdle()});
          if (!released) {ctx.g2PaneGuard.exclude(lease,result.reason==='cleanup_failed'?'cleanup_failed':'restoration_unproven');halted=true;blocked.push({agent_id:group.agent,reason:'pane_excluded'});break;}
          lease=null;
        }
        if (result.reason==='setup_anchors_unproven') {blocked.push({agent_id:group.agent,reason:result.reason});break;}
        if (result.reason==='pane_excluded') {blocked.push({agent_id:group.agent,reason:'pane_excluded'});break;}
        if (result.reason==='cleanup_failed') {halted=true;blocked.push({agent_id:group.agent,reason:'cleanup_failed'});break;}
      }
      if (ctx.signal?.aborted) {
        if (lease) {
          ctx.g2PaneGuard.exclude(lease,'cancelled');
          lease=null;
        }
        if(count<21) blocked.push({agent_id:group.agent,reason:'unattempted',scheduled:21-count});
        break groupsLoop;
      }
    } catch (error) {
      if (lease) {
        ctx.g2PaneGuard.exclude(lease,ctx.signal?.aborted?'cancelled':'probe_failed');
        lease=null;
      }
      if (error?.message==='g2_input_edit_evidence_failed') throw error;
      blocked.push({agent_id:group.agent,reason:ctx.signal?.aborted?'cancelled':'setup_failed'});
      if (ctx.signal?.aborted) {
        if(count<21) blocked.push({agent_id:group.agent,reason:'unattempted',scheduled:21-count});
        break groupsLoop;
      }
    }
    if(count<21) blocked.push({agent_id:group.agent,reason:'unattempted',scheduled:21-count});
  }
  return {ok:false,scope:'input_edit_only',evidence_file,safety_evidence_file,groups,blocked,summary:summarizeActiveG2({groups,rows,blocked})};
}
