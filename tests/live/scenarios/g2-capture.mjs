// Capture only one independently established positive transition. The caller must
// establish truth on the same monotonic clock and record safety evidence separately.
const TARGETS = new Set(['active', 'running', 'waiting_permission', 'waiting_input', 'retrying', 'idle_candidate']);
const unknown = (reason) => ({observed: 'unknown', observed_ms: null, reason});
const revision = (v) => {
  if (typeof v !== 'string' || !/^(0|[1-9]\d{0,19})$/.test(v)) return null;
  const value=BigInt(v);
  return value<=18446744073709551615n ? value : null;
};
const matches = (entry, identity) => ['pane_id', 'session_id', 'generation', 'agent_id'].every((key) => typeof identity[key] === 'string' && identity[key].length > 0 && entry?.[key] === identity[key]);
export function certifyScreenSample({truthMs,requestMs,responseMs,sample,expectedActivity='active'}) {
  return Number.isSafeInteger(truthMs) && truthMs >= 0 && Number.isSafeInteger(requestMs) && Number.isSafeInteger(responseMs) &&
    ['active','idle_candidate'].includes(expectedActivity) && responseMs >= requestMs && sample?.activity === expectedActivity && Number.isSafeInteger(sample.age_ms) && sample.age_ms >= 0 &&
    requestMs - sample.age_ms > truthMs;
}
export async function readFrameBounded(read, timeoutMs) {
  let timer;
  try {
    return await Promise.race([Promise.resolve().then(read), new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error('read_timeout')), timeoutMs);
    })]);
  } finally { clearTimeout(timer); }
}

export async function captureTransition({identity, baseline, truthMs, target, timeoutMs, now, read, sleep, qualify, onFrame, allowBaselineTarget=false}) {
  const startRev = revision(baseline?.revision);
  const targets = Array.isArray(target) ? target : [target];
  if (targets.length === 0 || targets.some((value) => !TARGETS.has(value)) || startRev === null || typeof baseline?.epoch !== 'string' || !baseline.epoch || baseline.gap !== false || baseline.initialized !== true ||
      !Number.isSafeInteger(truthMs) || truthMs < 0 || !Number.isSafeInteger(timeoutMs) || timeoutMs <= 0 ||
      !identity || !Array.isArray(baseline.instances) || baseline.instances.filter((item) => matches(item, identity)).length !== 1 ||
      (targets.includes(baseline.instances.find((item) => matches(item, identity)).activity) && (!allowBaselineTarget || typeof qualify!=='function'))) return unknown('invalid_baseline');
  let lastMs = truthMs;
  let unconfirmed = false;
  for (let polls = 0; polls < 256; polls++) {
    const current = now();
    if (!Number.isSafeInteger(current) || current < lastMs) return unknown('clock_invalid');
    lastMs = current;
    if (current - truthMs > timeoutMs) return unknown(unconfirmed ? 'source_freshness_unproven' : 'timeout');
    let frame;
    try { frame = await readFrameBounded(read, Math.max(1, timeoutMs - (current - truthMs))); }
    catch (error) { return unknown(error?.message === 'read_timeout' ? 'read_timeout' : 'read_failed'); }
    const after = now();
    if (!Number.isSafeInteger(after) || after < lastMs) return unknown('clock_invalid');
    lastMs = after;
    if (after - truthMs > timeoutMs) return unknown(unconfirmed ? 'source_freshness_unproven' : 'timeout');
    if (!frame || frame.gap !== false || frame.epoch !== baseline.epoch || frame.initialized !== true || revision(frame.revision) === null || !Array.isArray(frame.instances)) return unknown('gap_or_invalid');
    const relevant = frame.instances.filter((item) => matches(item, identity));
    if (relevant.length !== 1) return unknown('identity_missing');
    if (relevant[0].activity === 'conflict') return unknown('conflict');
    if (onFrame) {
      try {await readFrameBounded(() => onFrame(frame),Math.max(1,timeoutMs-(after-truthMs)));} catch {return unknown('source_freshness_unproven');}
      const afterFrame=now();
      if (!Number.isSafeInteger(afterFrame) || afterFrame<after) return unknown('clock_invalid');
      lastMs=afterFrame;
      if (afterFrame-truthMs>timeoutMs) return unknown('timeout');
    }
    if (revision(frame.revision) > startRev && targets.includes(relevant[0].activity)) {
      if (!qualify) return {observed: 'present', observed_ms: after, reason: 'matched'};
      let accepted=false;
      try {accepted=await readFrameBounded(() => qualify({identity, truthMs, frame}),Math.max(1,timeoutMs-(lastMs-truthMs)));}
      catch {return unknown('source_freshness_unproven');}
      const verifiedAt=now();
      if (!Number.isSafeInteger(verifiedAt) || verifiedAt<lastMs) return unknown('clock_invalid');
      lastMs=verifiedAt;
      if (verifiedAt-truthMs>timeoutMs) return unknown('source_freshness_unproven');
      if (accepted===true) return {observed:'present',observed_ms:verifiedAt,reason:'matched'};
      unconfirmed=true;
    }
    await sleep();
  }
  return unknown(unconfirmed ? 'source_freshness_unproven' : 'poll_limit');
}
