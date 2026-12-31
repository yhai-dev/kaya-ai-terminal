const time = (n) => Number.isSafeInteger(n) && n >= 0;
const focus = (frame, expected) => frame?.reason === 'matched_hidden_panel' && frame.focus === expected &&
  [frame.rows, frame.cols].every((n) => Number.isInteger(n) && n > 0 && n <= 65535);
export const FOCUS_FAILURES = Object.freeze(['initial_focus','scope','clock','down_write','up_write','second_focus','restored_focus','window']);

// Only attest observed transitions on the exact fixture panel. Clock values are
// Node-side bounds around settled writes and subsequent original-screen reads.
export async function verifyKimiFocusChallenge({initial,shapeMs,now,quiet,verify,send,readFocus,onFailure=()=>{}}) {
  const fail=(reason)=>{onFailure(reason);return null;};
  if (!time(shapeMs) || !focus(initial, 'first')) return fail('initial_focus');
  let previous = shapeMs;
  const observed = {};
  for (const [action, target, timestamp] of [['down','second','second_ms'],['up','first','restored_ms']]) {
    if (!quiet() || await verify() !== true || !quiet()) return fail('scope');
    const dispatch = now();
    if (!time(dispatch) || dispatch <= previous) return fail('clock');
    if (await send(action) !== true) return fail(action==='down'?'down_write':'up_write');
    const settled = now();
    if (!time(settled) || settled < dispatch) return fail('clock');
    if (!quiet() || await verify() !== true || !quiet()) return fail('scope');
    const frame = await readFocus(target);
    const read = now();
    if (!focus(frame,target) || frame.rows !== initial.rows || frame.cols !== initial.cols) return fail(target==='second'?'second_focus':'restored_focus');
    if (!time(read) || read <= settled) return fail('clock');
    if (!quiet() || await verify() !== true || !quiet()) return fail('scope');
    previous = observed[timestamp] = read;
  }
  return observed;
}

export async function cancelKimiWait({now,verify,open,send,receipt,confirm}) {
  if (await verify() !== true || open() !== true) return null;
  const dispatch = now();
  if (!time(dispatch) || await send() !== true) return null;
  const write_ms = now();
  if (!time(write_ms) || write_ms < dispatch) return null;
  const reply = await receipt();
  const observed = now();
  if (reply?.state !== 'received' || !time(reply.truth_ms) || !time(observed) ||
      reply.truth_ms <= write_ms || reply.truth_ms > observed || await confirm(reply.truth_ms) !== true) return null;
  return {write_ms,response_ms:reply.truth_ms};
}
