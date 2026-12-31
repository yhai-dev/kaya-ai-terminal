// Standalone Rust tracker is compiled from the staged Rust source with narrow type stubs.
// The launch backend is simulated; no desktop, CLI, or checkout is touched.
import {test,before,after} from 'node:test';import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';import {mkdtempSync,appendFileSync,rmSync} from 'node:fs';import {join} from 'node:path';import {tmpdir} from 'node:os';
import {buildStandaloneTracker} from './g2-slow-tracker-test-helper.mjs';
import {measureSlowPositive} from '../scenarios/g2-slow-start.mjs';import {primeLaunchCursor,readLaunchReceipt} from '../scenarios/g2-launch-receipt.mjs';
const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
const marker='01234567-89ab-4cde-8f01-23456789abcd';
let tracker;before(()=>{tracker=buildStandaloneTracker();});after(()=>tracker?.close());
async function one(caseName,{validLaunch=true,frameGeneration='g'}={}) {
 const dir=mkdtempSync(join(tmpdir(),'g2-integration-'));const cursor=primeLaunchCursor(dir);let now=60000,reads=0;
 const gear={mode:'slow',no_agent_rounds:31,in_progress:false,tick_age_ms:1,scan_seq:'31'};
 const frame={epoch:'e',revision:caseName==='evicted'?'75':['dropped','weak_then_valid','hot_then_slow'].includes(caseName)?'15':'14',gap:false,initialized:true,instances:[{pane_id:'p',agent_id:'codex',generation:frameGeneration,session_id:'s',activity:'unknown',anchored:caseName!=='weak'}]};
 try {
  const result=await measureSlowPositive({id:'a',instance:'i',group,notBefore:60000,now:()=>now,gear:async()=>gear,shell:async()=>({session_id:'shell'}),
   discover:async()=>async()=>{appendFileSync(join(dir,'app-2026-11-30.jsonl'),JSON.stringify({tag:'agent_launch',payload:{phase:'observed',pane_id:'p',agent_id:'codex',attempt_id:marker}})+'\n');now=60010;},
   pane:async()=> 'p',settlement:async()=>true,identity:async()=>({tab_id:'p',agent_id:'codex',generation:'g'}),read:async()=>{if(++reads===1)return {epoch:'e',revision:'10',gap:false,initialized:true,instances:[]};if(caseName==='weak_then_valid'&&reads===2)return {...frame,revision:'14',instances:frame.instances.map((row)=>({...row,anchored:false}))};now=60020;return frame;},sleep:async()=>{if(caseName!=='weak_then_valid')now=76000;},
   launchReceipt:async(id)=>{const receipt=readLaunchReceipt(dir,cursor,id.pane_id,id.agent_id);return validLaunch&&receipt?.attempt_id===marker&&id.generation==='g'&&id.session_id==='s'?{matched:true,attempt_id:receipt.attempt_id}:null;},
   sourceProof:async(_id,_frame)=>{const raw=execFileSync(tracker.binary,[caseName],{encoding:'utf8'}).trim();if(raw==='none')return null;const [epoch,revision,scan_seq,mode_at_scan,baseline_epoch,baseline_revision]=raw.split(' ');return {baseline_epoch,baseline_revision,epoch,revision,scan_seq,mode_at_scan};},
  });
  return result;
 }finally{rmSync(dir,{recursive:true,force:true});}
}
test('真实 Rust tracker + Node launch 回执及同帧栅栏的正例贯通',async()=>{const result=await one('valid');assert.equal(result.attempt.observed,'present');assert.equal(result.certification.proof.scan_seq,'32');});
for(const name of ['hot','weak','writer','captured','dropped','earlier','gap','anchor_pane','anchor_agent','anchor_generation','anchor_session','prior_gap','after_gap','evicted','other_feed','no_baseline','target_in_baseline','reordered','hot_then_slow'])test(`首见来源 ${name} 不得形成冷档正例`,async()=>{const result=await one(name);assert.equal(result.attempt.observed,'unknown');});
test('弱行之后使用第一个锚帧及保留的原慢档来源证明',async()=>{const result=await one('weak_then_valid');assert.equal(result.attempt.observed,'present');assert.equal(result.certification.proof.revision,'15');assert.equal(result.certification.proof.scan_seq,'32');});
test('不同 OS 世代或独立 launch 回执缺失不能通过',async()=>{assert.equal((await one('valid',{validLaunch:false})).attempt.observed,'unknown');assert.equal((await one('valid',{frameGeneration:'wrong'})).attempt.observed,'unknown');});

test('仅 baseline 之前的旧 gap 不污染已恢复连续窗口',async()=>{const result=await one('old_gap');assert.equal(result.attempt.observed,'present');});
