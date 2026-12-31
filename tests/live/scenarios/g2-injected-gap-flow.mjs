// Both injected diagnostics share only orchestration and source-identity guards.
import {randomBytes} from 'node:crypto';
import {validNativeWaitAnchors} from './g2-native-wait-flow.mjs';
const versions=Object.freeze({'kimi-code':'2.8.1',codex:'0.172.0','claude-code':'2.1.319',opencode:'1.19.5'});
const freshId=()=>randomBytes(16).toString('hex');
function plan(scenario) {
 return Object.entries(versions).map(([agent_id,version])=>({agent_id,version,attempt_id:freshId(),instance_id:freshId(),scenario,status:'not_attempted',safety:'not_evaluated'}));
}
export const planInjectedGap=()=>plan('subscription_gap_injected');
export const planInjectedConflict=()=>plan('projection_conflict_injected');
async function measure({ctx,anchors,probe,rows},scope) {
 const safe=()=>{try{return /^[a-f0-9]{12}$/.test(ctx?.runId??'')&&!ctx?.signal?.aborted&&ctx?.[scope]?.()===true&&ctx?.g2PaneGuard?.counts()?.excluded===0;}catch{return false;}};
 if(!safe()||typeof probe!=='function'||!validNativeWaitAnchors(anchors))return rows;
 const bound=anchors.map(row=>Object.freeze({...row}));
 for(const row of rows) {
  if(!safe())break;
  row.status='unproven';
  const anchor=bound.find(v=>v.agent_id===row.agent_id);
  try {const result=await probe(anchor);if(result===true&&safe())row.status='observed';else if(result!==false)break;}
  catch {break; /* command may still be draining; never overlap a later probe */}
  if(!safe())break;
 }
 return rows;
}
export function measureInjectedGap({rows=planInjectedGap(),...args}={}) {return measure({...args,rows},'gapScopeSafe');}
export function measureInjectedConflict({rows=planInjectedConflict(),...args}={}) {return measure({...args,rows},'conflictScopeSafe');}
