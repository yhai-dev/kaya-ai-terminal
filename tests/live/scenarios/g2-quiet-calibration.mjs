import {createHash,randomBytes} from 'node:crypto';
import {appendFileSync,readFileSync,writeFileSync} from 'node:fs';
import {readFrameBounded} from './g2-capture.mjs';
import {validQuietCalibration} from './g2-quiet-calibration-schema.mjs';
export {validQuietCalibration} from './g2-quiet-calibration-schema.mjs';

const SCOPE='post_observation_held_calibration';
const TOKEN=/^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,95}$/;
const AGENTS=new Set(['codex','kimi-code','claude-code','opencode']);
const PROTOCOLS={codex:'responses','kimi-code':'chat_completions','claude-code':'messages',opencode:'chat_completions'};
const IDENTITY_KEYS=['pane_id','agent_id','generation','session_id'];
const token=(value)=>typeof value==='string' && TOKEN.test(value);
const time=(value)=>Number.isSafeInteger(value) && value>=0;
const sameIdentity=(a,b)=>IDENTITY_KEYS.every((key)=>typeof a?.[key]==='string' && a[key].length>0 && a[key]===b?.[key]);

// 只在独立校准轮次的首个正例定稿后，从仍被 fixture 持有的请求采集发布区间。
export function createQuietCalibration({read,held,beginHeldScope,endHeldScope,now,record,onFailure=()=>{},timeoutMs=8000}) {
  if (![read,held,beginHeldScope,endHeldScope,now,record,onFailure].every((fn)=>typeof fn==='function') ||
      !Number.isSafeInteger(timeoutMs) || timeoutMs<1 || timeoutMs>8000) {
    throw new TypeError('calibration_invalid');
  }
  let attempted=false;
  return async ({attempt,receipt,reason,identity,owns,verify})=>{
    if (attempted || reason!=='matched' || attempt?.expected!=='present' || attempt?.observed!=='present' ||
        !token(attempt.id) || !token(attempt.instance) || !AGENTS.has(attempt.group?.agent) ||
        !time(attempt.truth_ms) || !time(attempt.observed_ms) || attempt.observed_ms<attempt.truth_ms ||
        !identity || !sameIdentity(identity,identity) || identity.agent_id!==attempt.group.agent ||
        typeof owns!=='function' || typeof verify!=='function' ||
        !receipt || Object.keys(receipt).sort().join(',')!=='control_id,held_id,protocol,truth_ms' ||
        receipt.protocol!==PROTOCOLS[attempt.group.agent] ||
        receipt?.truth_ms!==attempt.truth_ms || !/^control-[1-9]\d*$/.test(receipt?.control_id??'') ||
        !/^held-[1-9]\d*$/.test(receipt?.held_id??'')) {
      return false;
    }
    attempted=true;
    const base={scope:SCOPE,attempt_id:attempt.id,instance:attempt.instance,agent:attempt.group.agent};
    let outcome={...base,status:'missing',reason:'capture_unproven'};
    const fixed=Object.freeze({...identity});
    const saved=Object.freeze({...receipt});
    const ownsCurrent=()=>sameIdentity(identity,fixed) && owns(fixed,saved)===true;
    const stillHeld=()=>held(saved.control_id,saved.held_id,saved.protocol,saved.truth_ms)===true;
    const closeScope=(scope)=>{
      const result=endHeldScope(scope);
      if (result && typeof result.then==='function') {Promise.resolve(result).catch(()=>{});return null;}
      return result;
    };
    const capture=async()=>{
      let scope=null;
      try {
        const overallStart=now();
        const remaining=()=>{
          const current=now();
          if (!time(overallStart) || !time(current) || current<overallStart || current-overallStart>=timeoutMs) throw new Error('calibration_timeout');
          return timeoutMs-(current-overallStart);
        };
        if (!time(overallStart) || overallStart<attempt.observed_ms || !ownsCurrent() || !stillHeld() ||
            await readFrameBounded(()=>verify(fixed),remaining())!==true || !ownsCurrent() || !stillHeld()) return null;
        remaining();
        scope=beginHeldScope(saved.control_id,saved.held_id);
        if (!scope) return null;
        const started=now();
        if (!time(started) || started<overallStart) return null;
        const nonce=randomBytes(16).toString('hex');
        const value=await readFrameBounded(()=>read(fixed,nonce),remaining());
        const finished=now();
        if (!time(finished) || finished<started || finished-started>timeoutMs ||
            !value || typeof value!=='object' || Array.isArray(value) || Object.keys(value).sort().join(',')!=='interval,nonce' ||
            value.nonce!==nonce || !validQuietCalibration(value.interval) || finished-started<value.interval.interval_ms ||
            !ownsCurrent() || !stillHeld()) return null;
        const interval=structuredClone(value.interval);
        if (await readFrameBounded(()=>verify(fixed),remaining())!==true || !ownsCurrent() || !stillHeld()) return null;
        remaining();
        const ownedScope=scope;scope=null;
        const end=closeScope(ownedScope);
        const ended=now();
        if (!end || Object.keys(end).sort().join(',')!=='begin_ms,control_id,end_ms,held_id' ||
            end.control_id!==saved.control_id || end.held_id!==saved.held_id ||
            !time(end.begin_ms) || !time(end.end_ms) || attempt.observed_ms>end.begin_ms ||
            end.begin_ms>started || finished>end.end_ms || !time(ended) || end.end_ms>ended ||
            ended<overallStart || ended-overallStart>timeoutMs || !validQuietCalibration(interval)) return null;
        return {...base,status:'sealed',hold_begin_ms:end.begin_ms,begin_request_ms:started,end_response_ms:finished,hold_end_ms:end.end_ms,interval};
      } catch {return null;}
      finally {if (scope) {const ownedScope=scope;scope=null;try {closeScope(ownedScope);} catch {}}}
    };
    outcome=await capture() ?? outcome;
    // 校准结果落盘失败时仍要释放已经占用的 hold。
    try {
      record(outcome);
    } catch {
      try {onFailure();} catch {}
    }
    return true;
  };
}

export function createQuietCalibrationRecorder({path,contracts}) {
  if (typeof path!=='string' || !Array.isArray(contracts) || contracts.length===0 ||
      contracts.some((entry)=>typeof entry?.path!=='string' || !/^[a-f0-9]{64}$/.test(entry.sha256??'') ||
        createHash('sha256').update(readFileSync(entry.path)).digest('hex')!==entry.sha256)) {
    throw new Error('calibration_contract_invalid');
  }
  const header={type:'g2_quiet_publication_calibration',contract_sha256:contracts.map((entry)=>entry.sha256),scope:SCOPE};
  writeFileSync(path,`${JSON.stringify(header)}\n`,{flag:'wx',mode:0o600});
  let written=false;
  return (row)=>{
    if (written || !row || !token(row.attempt_id) || !token(row.instance) ||
        !AGENTS.has(row.agent) || row.scope!==SCOPE) {
      throw new Error('calibration_row_invalid');
    }
    const keys=Object.keys(row).sort().join(',');
    const missing=row.status==='missing' && keys==='agent,attempt_id,instance,reason,scope,status' &&
      row.reason==='capture_unproven';
    const oldSealed=keys==='agent,attempt_id,begin_request_ms,end_response_ms,instance,interval,scope,status';
    const heldSealed=keys==='agent,attempt_id,begin_request_ms,end_response_ms,hold_begin_ms,hold_end_ms,instance,interval,scope,status' &&
      time(row.hold_begin_ms) && time(row.hold_end_ms) && row.hold_begin_ms<=row.begin_request_ms &&
      row.end_response_ms<=row.hold_end_ms && row.hold_end_ms-row.begin_request_ms<=8000 &&
      row.end_response_ms-row.begin_request_ms>=row.interval?.interval_ms;
    const sealed=row.status==='sealed' && (oldSealed || heldSealed) &&
      time(row.begin_request_ms) && time(row.end_response_ms) && row.end_response_ms>=row.begin_request_ms &&
      validQuietCalibration(row.interval);
    if (!missing && !sealed) throw new Error('calibration_row_invalid');
    const data=`${JSON.stringify(row)}\n`;
    if (Buffer.byteLength(data)>8192) throw new Error('calibration_row_invalid');
    written=true;
    appendFileSync(path,data,{mode:0o600});
  };
}

export function createCalibrationController(calibrate) {
  if (calibrate!==null && typeof calibrate!=='function') throw new TypeError('calibration_invalid');
  let attempted=false;
  return Object.freeze({
    attempted:()=>attempted,
    async afterObservation(input) {
      if (attempted || input?.reason!=='matched' || input.attempt?.expected!=='present' || input.attempt?.observed!=='present') return;
      attempted=true;
      if (calibrate) await calibrate(input);
    },
  });
}
