// 同一 Node 单调时钟：baseline → 独立 shell truth → watcher fence → 真实来源帧。
const token=(v)=>typeof v==='string'&&/^[A-Za-z0-9_.:-]{1,128}$/.test(v);
const uint=(v)=>{if(typeof v!=='string'||!/^(0|[1-9]\d{0,19})$/.test(v))return null;const n=BigInt(v);return n<=18446744073709551615n?n:null;};
const ms=(v)=>Number.isSafeInteger(v)&&v>=0;
const generation=(v)=>{if(typeof v!=='string'||!/^[1-9]\d*:[1-9]\d*$/.test(v))return false;const [p,s]=v.split(':');return uint(p)!==null&&uint(s)!==null&&BigInt(p)<=2147483647n;};
const shape=(o,keys)=>!!o&&typeof o==='object'&&!Array.isArray(o)&&Object.keys(o).sort().join(',')===keys;
const validTruth=(v,session)=>shape(v,'generation,session_id')&&v.session_id===session&&generation(v.generation);
const validBaseline=(v)=>!!v&&v.gap===false&&v.initialized===true&&token(v.epoch)&&uint(v.revision)!==null&&Array.isArray(v.instances);
const validGear=(v)=>!!v&&v.mode==='slow'&&typeof v.in_progress==='boolean'&&Number.isSafeInteger(v.no_agent_rounds)&&v.no_agent_rounds>=30&&v.no_agent_rounds<=4294967295&&uint(v.scan_seq)!==null&&ms(v.tick_age_ms)&&v.tick_age_ms<=10000;
const proofKeys='baseline_revision,epoch,fence_seq,mode_at_scan,observed,revision,sampled_source_revision,scan_seq,source_revision';
function validProof(p,baseline,fence){
 if(!shape(p,proofKeys)||p.epoch!==baseline.epoch||p.baseline_revision!==baseline.revision||p.fence_seq!==fence||p.mode_at_scan!=='slow'||!['absent','present'].includes(p.observed))return false;
 const rev=uint(p.revision),base=uint(baseline.revision),scan=uint(p.scan_seq),f=uint(fence),source=uint(p.source_revision),sampled=uint(p.sampled_source_revision);
 return rev!==null&&base!==null&&rev>=base&&scan!==null&&f!==null&&scan>f&&source!==null&&source>0n&&sampled!==null&&sampled>=source;
}
export function certifyColdShellNegative(c){
 const id=c?.identity,t=c?.truth_after;
 return !!c&&['pane_id','agent_id','session_id'].every((k)=>token(id?.[k]))&&generation(id.generation)&&validTruth(t,id.session_id)&&t.generation===id.generation&&
  validBaseline(c.baseline)&&validProof(c.proof,c.baseline,c.fence_seq)&&
  [c.baseline_received_ms,c.truth_ms,c.fence_start_ms,c.fence_end_ms,c.source_received_ms,c.observed_ms].every(ms)&&
  c.baseline_received_ms<=c.truth_ms&&c.truth_ms<=c.fence_start_ms&&c.fence_start_ms<=c.fence_end_ms&&c.fence_end_ms<=c.source_received_ms&&c.source_received_ms<=c.observed_ms&&c.observed_ms-c.truth_ms<=15000;
}
async function bounded(fn,limit){let timer;try{return await Promise.race([Promise.resolve().then(fn),new Promise((_,reject)=>{timer=setTimeout(()=>reject(new Error('read_timeout')),Math.max(1,limit));})]);}finally{clearTimeout(timer);}}
export async function measureColdShellNegative({id,instance,group,pane,read,shell,truth,gear,sourceProof,now,sleep,timeoutMs=15000,maxPolls=64,signal}){
 const attempt={id,instance,group,expected:'unknown',observed:'unknown',truth_ms:null,observed_ms:null,safety:null};
 let last=-1;
 const mark=()=>{const t=now();if(!ms(t)||t<last)throw new Error('clock_invalid');last=t;return t;};
 const result=(reason)=>({attempt,reason,certification:null});
 try {
  if(signal?.aborted)return result('probe_failed');
  if(!ms(timeoutMs)||timeoutMs<1||timeoutMs>15000||!Number.isSafeInteger(maxPolls)||maxPolls<1||maxPolls>128)return result('probe_failed');
  const baseline=await bounded(read,5000),baseline_received_ms=mark();
  if(signal?.aborted)return result('probe_failed');
  if(!validBaseline(baseline))return result('gap_or_invalid');
  const shellState=await bounded(shell,5000);
  if(signal?.aborted)return result('probe_failed');
  if(!token(shellState?.session_id)||!token(pane)||!token(group?.agent))return result('identity_missing');
  const first=await bounded(()=>truth(pane,shellState.session_id),5000),truth_ms=mark();
  if(signal?.aborted)return result('probe_failed');
  if(!validTruth(first,shellState.session_id))return result('identity_missing');
  attempt.expected='absent';attempt.truth_ms=truth_ms;
  const identity={pane_id:pane,agent_id:group.agent,session_id:first.session_id,generation:first.generation};
  const fence_start_ms=mark(),fence=await bounded(gear,Math.min(5000,timeoutMs)),fence_end_ms=mark();
  if(signal?.aborted||!validGear(fence))return result('gear_unproven');
  if(fence_end_ms-truth_ms>timeoutMs)return result('timeout');
  for(let i=0;i<maxPolls;i++){
   if(signal?.aborted)return result('probe_failed');
   const now_ms=mark(),remaining=timeoutMs-(now_ms-truth_ms);
   if(remaining<=0)return result('timeout');
   const proof=await bounded(()=>sourceProof(pane,group.agent,first.generation,first.session_id,baseline.epoch,baseline.revision,fence.scan_seq),Math.min(5000,remaining));
   const source_received_ms=mark();if(signal?.aborted)return result('probe_failed');if(source_received_ms-truth_ms>timeoutMs)return result('timeout');
   if(proof===null){await bounded(sleep,Math.max(1,timeoutMs-(source_received_ms-truth_ms)));continue;}
   if(!validProof(proof,baseline,fence.scan_seq))return result('source_freshness_unproven');
   const after=await bounded(()=>truth(pane,first.session_id),Math.max(1,timeoutMs-(source_received_ms-truth_ms))),observed_ms=mark();
   if(signal?.aborted)return result('probe_failed');
   const certification={identity,truth_after:after,baseline,baseline_received_ms,truth_ms,fence_seq:fence.scan_seq,fence_start_ms,fence_end_ms,source_received_ms,observed_ms,proof};
   if(observed_ms-truth_ms>timeoutMs||!certifyColdShellNegative(certification))return result('source_freshness_unproven');
   attempt.observed=proof.observed;attempt.observed_ms=observed_ms;
   return {attempt,reason:'matched',certification};
  }
  return result('poll_limit');
 }catch(error){return result(error?.message==='clock_invalid'?'clock_invalid':error?.message==='read_timeout'?'read_timeout':'probe_failed');}
}
