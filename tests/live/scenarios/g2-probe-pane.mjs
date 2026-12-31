// G2 写入前固定原实例并在每个按键前重新验证；不保存正文。
import {ui} from '../webdriver-page.mjs';
import {releaseG2Pane} from './g2-pane-guard.mjs';

export async function runGuardedPane({guard,identity,verify,ready,noRequests,run,restoration,restoreProof}) {
  if (!guard || typeof guard.acquire!=='function' || typeof guard.available!=='function' || typeof guard.owns!=='function' || typeof guard.exclude!=='function' ||
      typeof verify!=='function' || typeof ready!=='function' || typeof noRequests!=='function' || typeof run!=='function') throw new Error('verify_g2_guard_missing');
  const original=Object.freeze(Object.fromEntries(['pane_id','agent_id','session_id','generation'].map((key)=>[key,identity?.[key]])));
  let lease=null, result, released=false;
  const owns=()=>!!lease && guard.owns(lease,original);
  const keys=Object.freeze({
    owns,
    assertOwns() {if (!owns()) throw new Error('scope_changed');},
    assertPane(pane) {if (pane!==original.pane_id) throw new Error('scope_changed');},
    async beforeKey() {
      if (!lease) {
        if (!guard.available(original.pane_id) || !await verify()) throw new Error('pane_excluded');
        lease=guard.acquire(original);
        if (!lease) throw new Error('pane_excluded');
      }
      if (!owns() || !await verify() || !owns()) throw new Error('scope_changed');
    },
  });
  try {
    result=await run(keys);
    if (lease && typeof restoreProof==='function' && await restoreProof(result)===true) {
      released=await releaseG2Pane({guard,lease,identity:original,restoration,
        restoreProof:async()=>await restoreProof(result)===true,verify,ready,noRequests});
    }
    return {result,lease_released:released,had_lease:!!lease};
  } finally {
    if (lease && !released) guard.exclude(lease,'restoration_unproven');
  }
}

async function focusedOverlay(pane,signal) {
  if (signal?.aborted) throw new DOMException('aborted','AbortError');
  const overlay=await ui.browser.$(`textarea.terminal-overlay[data-pane-id="${pane}"]`);
  if (!await ui.visible(overlay)) throw new Error('verify_terminal_overlay');
  await overlay.click();
  return overlay;
}

// 焦点操作与所有 await 完成后再复核当前 token 和原始 OS/PTY 身份，随后直接派发键。
export async function guardedChunk(keys,pane,text,signal) {
  if (typeof text!=='string' || !/^[\x20-\x7e]{1,256}$/.test(text)) throw new Error('verify_terminal_chunk_invalid');
  keys.assertPane(pane);
  const overlay=await focusedOverlay(pane,signal);
  await keys.beforeKey(); keys.assertPane(pane); keys.assertOwns();
  if (signal?.aborted) throw new DOMException('aborted','AbortError');
  await overlay.execute((element,value)=>element.dispatchEvent(new InputEvent('beforeinput',{inputType:'insertText',data:value,bubbles:true,cancelable:true})),text);
}
export async function guardedKey(keys,pane,ch,signal,beforeDispatch=async()=>true) {
  keys.assertPane(pane);
  const overlay=await focusedOverlay(pane,signal);
  await keys.beforeKey();
  if (!await beforeDispatch()) throw new Error('scope_changed');
  keys.assertPane(pane); keys.assertOwns();
  if (signal?.aborted) throw new DOMException('aborted','AbortError');
  if (ch==='\n') {
    await ui.browser.performActions([{type:'key',id:'keyboard',actions:[{type:'keyDown',value:'\uE007'},{type:'keyUp',value:'\uE007'}]}]);
  } else {
    if (typeof ch!=='string' || !/^[\x20-\x7e]$/.test(ch)) throw new Error('verify_terminal_key_invalid');
    await overlay.execute((element,value)=>{
      element.dispatchEvent(new KeyboardEvent('keydown',{key:value,bubbles:true,cancelable:true}));
      element.dispatchEvent(new InputEvent('beforeinput',{inputType:'insertText',data:value,bubbles:true,cancelable:true}));
      element.dispatchEvent(new KeyboardEvent('keyup',{key:value,bubbles:true,cancelable:true}));
    },ch);
  }
}
export async function guardedSpecial(keys,pane,actions,signal,beforeDispatch=async()=>true) {
  keys.assertPane(pane);
  await focusedOverlay(pane,signal);
  await keys.beforeKey();
  if (!await beforeDispatch()) throw new Error('scope_changed');
  keys.assertPane(pane); keys.assertOwns();
  if (signal?.aborted) throw new DOMException('aborted','AbortError');
  await ui.browser.performActions([{type:'key',id:'keyboard',actions}]);
}
