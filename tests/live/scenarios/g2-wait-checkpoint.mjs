// 仅解释 isolated 只读检查点；不给 native 来源套用屏幕年龄。
const time=(n)=>Number.isSafeInteger(n)&&n>=0;
export function interpretWaitCheckpoint({value,truthMs,requestStartMs,requestEndMs}) {
 if (!time(truthMs)||!time(requestStartMs)||!time(requestEndMs)||requestEndMs<requestStartMs||requestStartMs<truthMs||!value||value.raw_prompt!==true||!time(value.screen_age_ms)||value.screen_age_ms>30000||requestStartMs-value.screen_age_ms<=truthMs) return null;
 const state=value.screen_activity==='waiting'&&value.effective_activity==='waiting_input'&&value.effective_source==='screen'&&value.effective_health==='fresh'?'waiting_input':'unknown';
 return {raw_wait:true,screen_waiting_input:state,screen_capture_lower_bound_ms:requestStartMs-value.screen_age_ms,observed_by_ms:requestEndMs,epoch:value.epoch,revision:value.revision};
}
