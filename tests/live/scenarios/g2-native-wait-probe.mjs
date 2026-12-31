import {appendFileSync,writeFileSync} from 'node:fs';
import {randomBytes} from 'node:crypto';
import {g2EvidencePath} from './g2-evidence-paths.mjs';
import {readOnly,ui} from '../webdriver-page.mjs';
import {runG2NativeSetup,sameNativeFeedIdentity} from './g2-native-setup.mjs';
import {runG2WaitProbe} from './g2-wait-probe.mjs';
import {runNativeWaitFlow} from './g2-native-wait-flow.mjs';
import {readFrameBounded} from './g2-capture.mjs';
const validSummary=v=>v&&Object.keys(v).sort().join(',')==='activity,capability,input,native'
 &&['missing','unknown','awaiting_event','observed','stale','degraded','unbound'].includes(v.native)
 &&['unknown','running','waiting_permission','waiting_input','retrying','idle'].includes(v.activity)
 &&['none','pending','unknown'].includes(v.input)
 &&['unknown','unverified','observed','degraded','unsupported'].includes(v.capability);
const cursor=v=>v&&typeof v.epoch==='string'&&/^[A-Za-z0-9_.:-]{1,128}$/.test(v.epoch)&&typeof v.revision==='string'&&/^(0|[1-9]\d{0,19})$/.test(v.revision)&&BigInt(v.revision)<=18446744073709551615n;

export async function runG2NativeWaitProbe(ctx) {
 if(!/^[a-f0-9]{12}$/.test(ctx?.runId??''))return {ok:false,scope:'native_wait_diagnostic_only',reason:'isolation_unproven',stage:'preflight'};
 let path;
 try{path=g2EvidencePath(ctx,`native-wait-${randomBytes(8).toString('hex')}`);writeFileSync(path,JSON.stringify({type:'g2_native_wait_diagnostic',scope:'diagnostic_only',run_id:ctx.runId})+'\n',{flag:'wx',mode:0o600});}
 catch{return {ok:false,scope:'native_wait_diagnostic_only',reason:'journal_unavailable',stage:'preflight'};}
 const record=(stage)=>appendFileSync(path,JSON.stringify({event:'stage',stage})+'\n',{mode:0o600});
 const captureNativeWaitRead=async(phase,identity,verify)=>{
  if(!['before','prompt','after'].includes(phase))return false;
  try {
   appendFileSync(path,JSON.stringify({event:'native_snapshot_start',phase})+'\n',{mode:0o600});
   if(ctx.nativeSetupScopeSafe()!==true||await readFrameBounded(verify,5000)!==true)return false;
   const frame=await readFrameBounded(()=>readOnly.observationFeed(),5000);
   if(!cursor(frame)||!sameNativeFeedIdentity(frame,identity))return false;
   const value=await readFrameBounded(()=>readOnly.nativeWaitSnapshot(identity.pane_id,identity.agent_id,identity.generation,identity.session_id),5000);
   const after=await readFrameBounded(()=>readOnly.observationFeed(),5000);
   if(!validSummary(value)||!cursor(after)||!sameNativeFeedIdentity(after,identity)||frame.epoch!==after.epoch||BigInt(after.revision)<BigInt(frame.revision)||ctx.nativeSetupScopeSafe()!==true||await readFrameBounded(verify,5000)!==true)return false;
   appendFileSync(path,JSON.stringify({event:'native_snapshot',phase,...value,correlation:'instance_only'})+'\n',{mode:0o600});
   return true;
  }catch{return false;}
 };
 const result=await runNativeWaitFlow({...ctx,captureNativeWaitRead},{setup:runG2NativeSetup,wait:runG2WaitProbe,beforeWait:()=>ui.closeSettings(),record});
 try{appendFileSync(path,JSON.stringify({event:'result',reason:result.reason,stage:result.stage})+'\n',{mode:0o600});}catch{return {ok:false,scope:'native_wait_diagnostic_only',reason:'journal_unavailable',stage:result.stage,evidence_file:path};}
 return {...result,evidence_file:path};
}
