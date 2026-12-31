// Separate read-only shadow diagnostics after normal g2-setup prepared eight agents.
import {appendFileSync,writeFileSync} from 'node:fs';
import {randomBytes} from 'node:crypto';
import {g2EvidencePath} from './g2-evidence-paths.mjs';
import {readFrameBounded} from './g2-capture.mjs';
import {captureOriginals} from './g2-slow-start.mjs';
import {captureGapAnchors} from './g2-injected-gap-originals.mjs';
import {measureInjectedGap,planInjectedGap,measureInjectedConflict,planInjectedConflict} from './g2-injected-gap-flow.mjs';
import {paneCwd,readOnly,running} from '../webdriver-page.mjs';
const AGENTS=['kimi-code','codex','claude-code','opencode'];
const CASES=Object.freeze({
 gap:Object.freeze({scope:'injected_subscriber_gap_only',scopeKey:'gapScopeSafe',path:'injected-gap',type:'g2_injected_subscriber_gap',ledgerScope:'shadow_feed_only',plan:planInjectedGap,measure:measureInjectedGap,read:'injectedSubscriberGap'}),
 conflict:Object.freeze({scope:'injected_projection_conflict_only',scopeKey:'conflictScopeSafe',path:'injected-conflict',type:'g2_injected_projection_conflict',ledgerScope:'shadow_projection_only',plan:planInjectedConflict,measure:measureInjectedConflict,read:'injectedProjectionConflict'}),
});
async function runShadow(ctx,kind) {
 const config=CASES[kind];
 if(!config||!/^[a-f0-9]{12}$/.test(ctx?.runId??'')||ctx?.[config.scopeKey]?.()!==true||ctx.g2PaneGuard?.counts()?.excluded!==0)return {ok:false,scope:config?.scope??'shadow_only',reason:'isolation_unproven'};
 const records=config.plan();let path,reason='setup_unproven',journalReady=false;
 try {
  path=g2EvidencePath(ctx,`${config.path}-${randomBytes(8).toString('hex')}`);
  writeFileSync(path,JSON.stringify({type:config.type,scope:config.ledgerScope,run_id:ctx.runId})+'\n',{flag:'wx',mode:0o600});journalReady=true;
  const catalog=(await readFrameBounded(()=>readOnly.agentsList(),5000))?.agents??[];
  const versions=Object.fromEntries(AGENTS.map(id=>[id,catalog.find(a=>a.id===id&&a.installed===true)?.version]));
  const agents=(await readFrameBounded(()=>running.list(),5000)).filter(a=>AGENTS.includes(a.agentId)&&!a.origin);
  const anchors=await readFrameBounded(()=>captureGapAnchors({captureOriginals,agents,versions,cwd:`${ctx.runHome}/work`,
   identity:p=>readFrameBounded(()=>readOnly.agentRuntimeInstance(p),5000),
   read:()=>readFrameBounded(()=>readOnly.observationFeed(),5000),
   paneCwd:p=>readFrameBounded(()=>paneCwd(p),5000),
   sessionReady:p=>readFrameBounded(()=>readOnly.paneSessionReady(p),5000),
   available:p=>ctx.g2PaneGuard.available(p),
   boundWriter:a=>readFrameBounded(()=>readOnly.nativeWaitAnchor(a.pane_id,a.agent_id,a.generation,a.session_id),7000),
  }),90000);
  if(anchors&&ctx[config.scopeKey]()===true&&ctx.g2PaneGuard.counts().excluded===0){
   await config.measure({ctx,anchors,rows:records,probe:a=>readFrameBounded(()=>readOnly[config.read](a.pane_id,a.agent_id,a.generation,a.session_id,a.writer),10000)});
   reason='diagnostic_only';
  }
 } catch {reason=journalReady?'diagnostic_unproven':'journal_unavailable';}
 if(journalReady)try{for(const record of records)appendFileSync(path,JSON.stringify({event:'attempt',...record})+'\n',{mode:0o600});}catch{reason='journal_unavailable';}
 return {ok:false,scope:config.scope,reason,...(journalReady?{evidence_file:path}:{}),records};
}
export const runG2InjectedGapProbe=ctx=>runShadow(ctx,'gap');
export const runG2InjectedConflictProbe=ctx=>runShadow(ctx,'conflict');
