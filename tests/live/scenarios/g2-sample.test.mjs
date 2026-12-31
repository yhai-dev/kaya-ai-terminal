import { test } from 'node:test';
import assert from 'node:assert/strict';
import { measurePositive, measureNegative, chooseG2Candidate, qualifyScreen, countIdleCandidates } from './g2-sample.mjs';
const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'screen',scenario:'quiet-work',metric:'active',bucket:'supported'};
const identity={pane_id:'p',session_id:'s',generation:'1:2',agent_id:'codex'};
const testWindow=()=>{const token={};return {begin:()=>token,current:(v)=>v===token,end:(v)=>v===token};};
const frame=(revision,activity)=>({epoch:'e',revision:String(revision),gap:false,initialized:true,instances:[{...identity,activity,activity_source:'screen',turn:'unknown'}]});
const firstDraft={control_id:'control-1',draft_truth_ms:50,checked_ms:65,marker_confirmed:true,no_request:true,input:{input_state:'non_empty',age_ms:2,request_ms:60,response_ms:61,epoch:'e',revision:'1'},screen:{activity:'unknown',age_ms:2,request_ms:60,response_ms:61,epoch:'e',revision:'1'}};
const secondDraft={...firstDraft,checked_ms:80,input:{...firstDraft.input,request_ms:70,response_ms:71,revision:'2'},screen:{...firstDraft.screen,request_ms:70,response_ms:71,revision:'2'}};
const draftProof={first:firstDraft,second:secondDraft,pretruth_screen_active:null};
const common={id:'a-1',instance:'opaque-1',group,identity,ready:async()=>true,verify:async()=>true,prepare:async()=>draftProof,heldStill:()=>true,qualify:async()=>({activity:'active',age_ms:5,request_ms:120,response_ms:121,epoch:'e',revision:'3'}),arm:()=>'control-1',submit:async()=>{},waitReceipt:async()=>({id:'held-1',control_id:'control-1',protocol:'responses',truth_ms:100}),release:()=>true,waitCompletion:async()=>({id:'control-1',held_id:'held-1',protocol:'responses',outcome:'response_finished',truth_ms:120}),clear:()=>true,now:()=>125,sleep:async()=>{}};
test('同一时钟的回环真值之后才观察到新活动时记录上界，安全证据缺失保留 null',async()=>{
 let n=0; const result=await measurePositive({...common,now:()=>n>=1?125:90,read:async()=>[frame(1,'idle_candidate'),frame(2,'idle_candidate'),frame(3,'active')][n++]});
 assert.equal(result.attempt.expected,'present'); assert.equal(result.attempt.observed,'present');
 assert.equal(result.attempt.truth_ms,100); assert.equal(result.attempt.observed_ms,125); assert.equal(result.attempt.safety,null);
});
test('受控请求仍挂起时的同帧新鲜 idle 仅记候选，不伪造成已确认安全结论',async()=>{
 let n=0;
 const result=await measurePositive({...common,now:()=>n>=1?125:90,read:async()=>[frame(1,'idle_candidate'),frame(2,'idle_candidate'),frame(3,'active')][n++],
   qualify:async({expectedActivity='active'})=>expectedActivity==='idle_candidate'
    ? {activity:'idle_candidate',age_ms:3,request_ms:110,response_ms:111,epoch:'e',revision:'2'}
    : {activity:'active',age_ms:5,request_ms:120,response_ms:121,epoch:'e',revision:'3'}});
 assert.equal(result.safety_candidate.kind,'idle_candidate_while_held');
 assert.equal(result.safety_candidate.control_id,'control-1');
 assert.equal(result.attempt.safety,null);
});
test('挂起请求期间安全候选读取卡住时有界释放，不泄露正文',async()=>{
 let released=false;
 const pending=measurePositive({...common,observationTimeoutMs:20,now:()=>100,read:async()=>frame(1,'idle_candidate'),qualify:()=>new Promise(()=>{}),release:()=>{released=true;return true;}});
 const result=await Promise.race([pending,new Promise((resolve)=>setTimeout(()=>resolve('hung'),100))]);
 assert.notEqual(result,'hung'); assert.equal(result.attempt.observed,'unknown'); assert.equal(released,true);
});
test('就绪缺失或真值前已出现活动均保留 Unknown，且清理票',async()=>{
 let cleaned=0;
 const notReady=await measurePositive({...common,ready:async()=>false,read:async()=>frame(1,'unknown'),clear:()=>{cleaned++;}});
 assert.equal(notReady.attempt.expected,'unknown'); assert.equal(notReady.attempt.observed,'unknown');
 const native=frame(2,'running');native.instances[0].activity_source='native_hook';
 const early=await measurePositive({...common,read:async()=>native,clear:()=>{cleaned++;}});
 assert.equal(early.attempt.observed,'unknown'); assert.equal(early.attempt.observed_ms,null); assert.equal(cleaned,0);
});
test('提前终止后清理失败也必须上报固定码',async()=>{
 const result=await measurePositive({...common,now:()=>100,read:async()=>frame(1,'idle_candidate'),prepare:async()=>null,clear:()=>false});
 assert.equal(result.reason,'cleanup_failed');
});
test('仅回收本次签发的控制票',async()=>{
 const discarded=[];
 const result=await measurePositive({...common,now:()=>100,read:async()=>frame(1,'idle_candidate'),prepare:async()=>null,clear:(id)=>{discarded.push(id);return true;}});
 assert.equal(result.reason,'draft_unproven'); assert.deepEqual(discarded,['control-1']);
});
test('反例真值先于观测且有界期间必须无受控请求',async()=>{
 let t=100;
 const result=await measureNegative({noRequestWindow:testWindow(),id:'a-2',instance:'opaque-1',group,identity,ready:async()=>true,verify:async()=>true,qualify:async()=>({activity:'idle_candidate',age_ms:5,request_ms:110,response_ms:120,epoch:'e',revision:'3'}),none:()=>true,now:()=>t,read:async()=>{t=130;return frame(3,'idle_candidate');}});
 assert.equal(result.attempt.truth_ms,100); assert.equal(result.attempt.observed_ms,130); assert.equal(result.attempt.observed,'absent');
 const missing=await measureNegative({noRequestWindow:testWindow(),id:'a-3',instance:'opaque-1',group,identity,ready:async()=>true,verify:async()=>true,qualify:async()=>true,none:()=>false,now:()=>t,read:async()=>frame(3,'idle_candidate')});
 assert.equal(missing.attempt.expected,'unknown');
});
test('反例旧帧不直接计数，等待同实例真值后的新鲜 screen 帧',async()=>{
 let t=100,reads=0;
 const result=await measureNegative({noRequestWindow:testWindow(),id:'a-6',instance:'opaque-1',group,identity,ready:async()=>true,verify:async()=>true,none:()=>true,
  now:()=>t,sleep:async()=>{t+=2000;},read:async()=>frame(++reads,'idle_candidate'),
  qualify:async({frame:sample})=>sample.revision==='1'?false:{activity:'idle_candidate',age_ms:5,request_ms:t,response_ms:t,epoch:'e',revision:sample.revision}});
 assert.equal(result.attempt.expected,'absent'); assert.equal(result.attempt.observed,'absent'); assert.equal(result.attempt.truth_ms,100);
 assert.equal(result.attempt.observed_ms,2100); assert.equal(reads,2);
});
test('没有同 pane 源帧新鲜度时不能计正例或反例',async()=>{
 let n=0;
 const positive=await measurePositive({...common,qualify:undefined,now:()=>100,read:async()=>[frame(1,'idle_candidate'),frame(2,'idle_candidate'),frame(3,'active')][Math.min(n++,2)]});
 assert.equal(positive.attempt.observed,'unknown'); assert.equal(positive.reason,'source_freshness_unproven');
 const negative=await measureNegative({noRequestWindow:testWindow(),id:'a-4',instance:'opaque-1',group,identity,ready:async()=>true,verify:async()=>true,none:()=>true,now:()=>100,read:async()=>frame(1,'idle_candidate')});
 assert.equal(negative.attempt.observed,'unknown'); assert.equal(negative.reason,'source_freshness_unproven');
});
test('反例源帧核验挂起时有界收口并保留 Unknown',async()=>{
 const pending=measureNegative({noRequestWindow:testWindow(),id:'a-5',instance:'opaque-1',group,identity,ready:async()=>true,verify:async()=>true,none:()=>true,now:()=>100,
   timeoutMs:20,read:async()=>frame(1,'idle_candidate'),qualify:()=>new Promise(()=>{})});
 const result=await Promise.race([pending,new Promise((resolve)=>setTimeout(()=>resolve('hung'),100))]);
 assert.notEqual(result,'hung'); assert.equal(result.attempt.observed,'unknown'); assert.equal(result.reason,'source_freshness_unproven');
});
test('首个 pane 未证就绪时尝试同品牌第二个 pane',async()=>{
 const visited=[];
 const chosen=await chooseG2Candidate(['a','b'],async(pane)=>{visited.push(pane);return {pane,identity:{pane},ready:pane==='b'};});
 assert.equal(chosen.pane,'b'); assert.deepEqual(visited,['a','b']);
});
test('原生来源 Running 在签票前拒绝，屏幕 Idle 并非硬闸',async()=>{
 let armed=false;
 const native=frame(1,'running');native.instances[0].activity_source='native_hook';
 const result=await measurePositive({...common,now:()=>100,read:async()=>native,arm:()=>{armed=true;return 'control-1';}});
 assert.equal(armed,false);assert.equal(result.reason,'pretruth_active');
});
test('不同控制票的回执不能成为目标实例的真值',async()=>{
 const result=await measurePositive({...common,now:()=>100,read:async()=>frame(1,'idle_candidate'),waitReceipt:async()=>({id:'held-1',control_id:'other',protocol:'responses',truth_ms:100})});
 assert.equal(result.attempt.expected,'unknown'); assert.equal(result.reason,'receipt_mismatch');
});
test('控制票未签发时绝不提交输入',async()=>{
 let submitted=false;
 const result=await measurePositive({...common,now:()=>100,read:async()=>frame(1,'idle_candidate'),arm:()=>undefined,submit:async()=>{submitted=true;}});
 assert.equal(submitted,false); assert.equal(result.reason,'receipt_missing');
});
test('草稿见证缺失时不发送 Enter，留下 Unknown 供安全收口',async()=>{
 let submitted=false;
 const result=await measurePositive({...common,now:()=>100,read:async()=>frame(1,'idle_candidate'),prepare:async()=>null,submit:async()=>{submitted=true;}});
 assert.equal(submitted,false); assert.equal(result.reason,'draft_unproven'); assert.equal(result.attempt.expected,'unknown');
});
test('已排除 pane 不写入也不发送 Enter',async()=>{
 let submitted=false;
 const result=await measurePositive({...common,now:()=>100,read:async()=>frame(1,'idle_candidate'),prepare:async()=>({status:'pane_excluded'}),submit:async()=>{submitted=true;}});
 assert.equal(result.reason,'pane_excluded');assert.equal(submitted,false);
});
test('未能形成稳定草稿时仍保留输入期 screen Active 原始观察',async()=>{
 const active={epoch:'e',revision:'1',observed_ms:75,draft_truth_ms:50,control_id:'control-1'};
 const result=await measurePositive({...common,now:()=>100,read:async()=>frame(1,'idle_candidate'),prepare:async()=>({status:'draft_unproven',pretruth_observation:active})});
 assert.equal(result.reason,'draft_unproven'); assert.deepEqual(result.pretruth_observation,active);
});
test('真值前已观察 native Running 时锁存 Unknown 且零 Enter',async()=>{
 let submitted=false;
 const result=await measurePositive({...common,now:()=>100,read:async()=>frame(1,'idle_candidate'),prepare:async()=>({status:'pretruth_active'}),submit:async()=>{submitted=true;}});
 assert.equal(submitted,false); assert.equal(result.reason,'pretruth_active'); assert.equal(result.attempt.expected,'unknown');
});
test('未发送 Enter 却收到本票 marker 请求时保留候选回执并停止',async()=>{
 let submitted=false;
 const early={control_id:'control-1',protocol:'responses',truth_ms:99};
 const result=await measurePositive({...common,now:()=>100,read:async()=>frame(1,'idle_candidate'),prepare:async()=>({status:'pretruth_request',early_receipt:early}),submit:async()=>{submitted=true;}});
 assert.equal(submitted,false);assert.equal(result.reason,'pretruth_request');assert.deepEqual(result.early_receipt,early);assert.equal(result.attempt.expected,'unknown');
});
test('Enter 或回执结算未知时保留草稿凭证并停止该 pane 的后续尝试',async()=>{
 const a=await measurePositive({...common,now:()=>100,read:async()=>frame(1,'idle_candidate'),submit:async()=>{throw new Error('private');}});
 assert.equal(a.reason,'submit_unproven'); assert.equal(a.attempt.expected,'unknown'); assert.deepEqual(a.pre_submit,draftProof);
 const b=await measurePositive({...common,now:()=>100,read:async()=>frame(1,'idle_candidate'),waitReceipt:async()=>{throw new Error('private');}});
 assert.equal(b.reason,'receipt_missing'); assert.equal(b.attempt.expected,'unknown');
});
test('Enter 前最后复核发现本票已发出时保留提前请求候选',async()=>{
 const early={control_id:'control-1',protocol:'responses',truth_ms:99};
 const result=await measurePositive({...common,now:()=>100,read:async()=>frame(1,'idle_candidate'),submit:async()=>{throw new Error('checkpoint_changed');},earlyReceipt:()=>early});
 assert.equal(result.reason,'pretruth_request');assert.deepEqual(result.early_receipt,early);assert.equal(result.attempt.expected,'unknown');
});
test('实例失配时不签票、不输入且真值保留 Unknown',async()=>{
 let armed=false,sent=false;
 const result=await measurePositive({...common,now:()=>100,read:async()=>frame(1,'idle_candidate'),verify:async()=>false,arm:()=>{armed=true;return 'control-1';},submit:async()=>{sent=true;}});
 assert.equal(armed,false); assert.equal(sent,false); assert.equal(result.attempt.expected,'unknown'); assert.equal(result.reason,'identity_missing');
});
test('基线读取挂起也有上限且不发送',async()=>{
 let sent=false;
 const result=await measurePositive({...common,baselineTimeoutMs:20,now:()=>100,read:()=>new Promise(()=>{}),submit:async()=>{sent=true;}});
 assert.equal(result.reason,'baseline_timeout'); assert.equal(sent,false);
});
test('基线虽返回但已超时，不能继续发送',async()=>{
 let t=100,sent=false;
 const result=await measurePositive({...common,baselineTimeoutMs:20,now:()=>t,read:async()=>{t=121;return frame(1,'idle_candidate');},submit:async()=>{sent=true;}});
 assert.equal(result.reason,'baseline_timeout'); assert.equal(sent,false);
});
test('屏幕组必须同时确认同 pane 新鲜源帧和 screen 来源的 feed',async()=>{
 const f=frame(2,'active'); f.instances[0].activity_source='screen';
 const options={identity,truthMs:100,frame:f,now:()=>120,readAge:async()=>({activity:'active',age_ms:5,epoch:'e',revision:'2'}),readFeed:async()=>f};
 assert.deepEqual(await qualifyScreen(options),{activity:'active',age_ms:5,request_ms:120,response_ms:120,epoch:'e',revision:'2'});
 const native=structuredClone(f); native.instances[0].activity_source='native_hook';
 assert.equal(await qualifyScreen({...options,frame:native}),false);
 assert.equal(await qualifyScreen({...options,readAge:async()=>({activity:'active',age_ms:25,epoch:'e',revision:'2'})}),false);
 const wrong=structuredClone(f); wrong.instances[0].session_id='other';
 assert.equal(await qualifyScreen({...options,readFeed:async()=>wrong}),false);
 const stale=structuredClone(f); stale.revision='1';
 assert.equal(await qualifyScreen({...options,readFeed:async()=>stale}),false);
 assert.equal(await qualifyScreen({...options,readAge:async()=>({activity:'active',age_ms:5,epoch:'e',revision:'3'})}),false);
 assert.equal(await qualifyScreen({...options,readAge:async()=>({activity:'active',age_ms:5,epoch:'other',revision:'2'})}),false);
});
test('候选单独按品牌计数，不冒充安全通过',()=>{
 const rows=[{attempt:{group:{agent:'codex'}},safety_candidate:{kind:'idle_candidate_while_held'}},{attempt:{group:{agent:'codex'}},safety_candidate:null}];
 assert.deepEqual(countIdleCandidates(rows),{'codex':1});
});
test('回执时屏幕已为 Active，若原帧在回执后才采集仍可计入，不能要求工作中出现 Idle',async()=>{
 let n=0;const result=await measurePositive({...common,now:()=>n>=1?125:90,read:async()=>[frame(1,'idle_candidate'),frame(3,'active'),frame(3,'active')][Math.min(n++,2)]});
 assert.equal(result.attempt.expected,'present');assert.equal(result.attempt.observed,'present');assert.equal(result.attempt.observed_ms,125);
});
test('提交前单独的屏幕 Idle 不作为采样硬闸，仍须稳定草稿见证才发送',async()=>{
 let armed=0,sent=0;
 const result=await measurePositive({...common,now:()=>100,read:async()=>frame(1,'active'),arm:()=>{armed++;return 'control-1';},prepare:async()=>null,submit:async()=>{sent++;}});
 assert.equal(armed,1);assert.equal(sent,0);assert.equal(result.reason,'draft_unproven');
});
test('marker hold 的响应 finish 缺失或错票时不得证明收尾',async()=>{
 for (const completion of [null,{id:'control-2',held_id:'held-1',protocol:'responses',outcome:'response_finished',truth_ms:120}]) {
  let n=0;const result=await measurePositive({...common,waitCompletion:async()=>completion,now:()=>n>=1?125:90,read:async()=>[frame(1,'idle_candidate'),frame(3,'active')][Math.min(n++,1)]});
  assert.equal(result.reason,'cleanup_failed');assert.equal(result.completion,null);assert.equal(result.attempt.observed,'unknown');
 }
});
test('焦点后受控票已消费时保留提前请求回执，守卫拒绝也不得丢失证据',async()=>{
 const early={control_id:'control-1',protocol:'responses',truth_ms:99};
 const result=await measurePositive({...common,now:()=>100,read:async()=>frame(1,'idle_candidate'),submit:async()=>{throw new Error('scope_changed');},earlyReceipt:()=>early});
 assert.equal(result.reason,'pretruth_request');assert.deepEqual(result.early_receipt,early);assert.equal(result.attempt.expected,'unknown');
});
test('回执后首个 feed 读取卡住时有界清理并保留 Unknown',async()=>{
 let reads=0,released=false;
 const pending=measurePositive({...common,observationTimeoutMs:20,now:()=>100,read:async()=>++reads===1?frame(1,'idle_candidate'):new Promise(()=>{}),release:()=>{released=true;return true;}});
 const result=await Promise.race([pending,new Promise(resolve=>setTimeout(()=>resolve('hung'),100))]);
 assert.notEqual(result,'hung');assert.equal(result.attempt.observed,'unknown');assert.equal(result.reason,'read_timeout');assert.equal(released,true);
});
test('回执真值早于提交前检查时保留提前请求，不错误记录其完成为已提交',async()=>{
 const early={id:'held-1',control_id:'control-1',protocol:'responses',truth_ms:70};
 const result=await measurePositive({...common,now:()=>100,read:async()=>frame(1,'idle_candidate'),waitReceipt:async()=>early});
 assert.equal(result.reason,'pretruth_request');assert.equal(result.attempt.expected,'unknown');assert.deepEqual(result.early_receipt,{control_id:'control-1',protocol:'responses',truth_ms:70});assert.equal(result.completion,null);
});
test('早于检查且属于其他控制票的 held 绝不由本 pane 释放',async()=>{
 let releases=0;const result=await measurePositive({...common,now:()=>100,read:async()=>frame(1,'idle_candidate'),waitReceipt:async()=>({id:'held-2',control_id:'control-2',protocol:'responses',truth_ms:70}),release:()=>{releases++;return true;}});
 assert.equal(result.reason,'receipt_mismatch');assert.equal(releases,0);assert.equal(result.early_receipt,null);
});
test('两个 composer 均未证时计划中的 42 个位置单独计未执行，不能伪造受控试次',async()=>{
 const {g2CandidateBlock}=await import('./g2-sample.mjs');
 assert.deepEqual(g2CandidateBlock(null,'opencode'),{agent_id:'opencode',reason:'identity_unknown',scheduled:42});
 assert.deepEqual(g2CandidateBlock({identity:{},ready:false},'opencode'),{agent_id:'opencode',reason:'not_ready',scheduled:42});
 assert.equal(g2CandidateBlock({identity:{},ready:true},'opencode'),null);
});

test('反控固定诊断区分陈旧屏幕与读后投影变化，不泄漏内容',async()=>{
 const events=[];const base={identity,truthMs:100,frame:frame(1,'idle_candidate'),expectedActivity:'idle_candidate',now:()=>110,onReason:v=>events.push(v)};
 const stale=await qualifyScreen({...base,readAge:async()=>({activity:'idle_candidate',age_ms:15,epoch:'e',revision:'1'}),readFeed:async()=>frame(1,'idle_candidate')});
 assert.equal(stale,false);assert.deepEqual(events,['screen_stale']);events.length=0;
 const changed=await qualifyScreen({...base,readAge:async()=>({activity:'idle_candidate',age_ms:5,epoch:'e',revision:'1'}),readFeed:async()=>frame(2,'active')});
 assert.equal(changed,false);assert.deepEqual(events,['postread_projection_changed']);
});
test('反控诊断只用固定码、按次封存，迟到源读取不能污染结果',async()=>{
 let t=100,late;const seen=[];
 const result=await measureNegative({noRequestWindow:testWindow(),id:'a',instance:'i',group,identity,ready:async()=>true,verify:async()=>true,none:()=>true,now:()=>t,timeoutMs:20,read:async()=>frame(1,'idle_candidate'),
  qualify:({onReason})=>{late=onReason;return new Promise(()=>{});},onDiagnostic:codes=>seen.push(codes)});
 assert.equal(result.attempt.observed,'unknown');assert.equal(result.reason,'source_freshness_unproven');assert.equal(result.attempt.safety,null);assert.deepEqual(seen,[{qualify_timeout:1}]);
 late('screen_stale');late('private');assert.deepEqual(seen,[{qualify_timeout:1}]);
});

test('预注册后反控只在首个同票提交恢复后执行一次，与任何观测及初反结果无关',async()=>{
 const {createPostRecoveryNegative}=await import('./g2-sample.mjs');let measured=0;const rows=[];
 const run=createPostRecoveryNegative({measure:async()=>{measured++;return {attempt:{expected:'unknown',observed:'unknown'}};},append:x=>rows.push(x)});
 const submitted={attempt:{id:'pos',instance:'i',group,expected:'present',observed:'unknown',truth_ms:100,observed_ms:null,safety:null},pre_submit:draftProof,pre_submit_diagnostics:{},pretruth_observation:null,early_receipt:null,proof:null,safety_candidate:null,receipt:{control_id:'control-1',held_id:'held-1',protocol:'responses',truth_ms:100},completion:{id:'control-1',held_id:'held-1',protocol:'responses',outcome:'response_finished',truth_ms:120},reason:'timeout'};
 assert.equal(await run(submitted,false),false);assert.equal(measured,0);
 assert.equal(await run(submitted,true),true);assert.equal(measured,1);assert.equal(rows.length,1);
 assert.equal(await run({...submitted,attempt:{...submitted.attempt,observed:'present'}},true),false);assert.equal(measured,1);
});

test('后续反控拒绝错票、非终结及未释放，最多单飞一次',async()=>{
 const {createPostRecoveryNegative}=await import('./g2-sample.mjs');let attempts=0;const rows=[];let finish;
 const run=createPostRecoveryNegative({measure:()=>{attempts++;return new Promise(resolve=>{finish=resolve;});},append:x=>rows.push(x)});
 const good={attempt:{id:'pos',instance:'i',group,expected:'present',observed:'unknown',truth_ms:100,observed_ms:null,safety:null},pre_submit:draftProof,pre_submit_diagnostics:{},pretruth_observation:null,early_receipt:null,proof:null,safety_candidate:null,receipt:{control_id:'control-1',held_id:'held-1',protocol:'responses',truth_ms:100},completion:{id:'control-1',held_id:'held-1',protocol:'responses',outcome:'response_finished',truth_ms:120},reason:'timeout'};
 for(const [candidate,released] of [[good,false],[{...good,receipt:null},true],[{...good,completion:{...good.completion,held_id:'held-2'}},true],[{...good,completion:{...good.completion,outcome:'failed'}},true],[{...good,reason:'cleanup_failed'},true]])assert.equal(await run(candidate,released),false);
 const p=run(good,true);assert.equal(await run(good,true),false);assert.equal(attempts,1);finish({attempt:{observed:'unknown'}});assert.equal(await p,true);assert.equal(rows.length,1);
});

test('后置反控一旦启动即单飞，即使测量或落账失败也不自动重试',async()=>{
 const {createPostRecoveryNegative}=await import('./g2-sample.mjs');const result={attempt:{id:'p',instance:'i',group,expected:'present',observed:'unknown',truth_ms:100,observed_ms:null,safety:null},pre_submit:draftProof,pre_submit_diagnostics:{},pretruth_observation:null,early_receipt:null,proof:null,safety_candidate:null,receipt:{control_id:'control-1',held_id:'held-1',protocol:'responses',truth_ms:100},completion:{id:'control-1',held_id:'held-1',protocol:'responses',outcome:'response_finished',truth_ms:120},reason:'timeout'};
 for(const failure of ['measure','append']){
  let calls=0;const run=createPostRecoveryNegative({measure:async()=>{calls++;if(failure==='measure')throw new Error('synthetic');return {};},append:()=>{if(failure==='append')throw new Error('synthetic');}});
  await assert.rejects(run(result,true),/synthetic/);assert.equal(await run(result,true),false);assert.equal(calls,1);
 }
});

test('后置校准只在正式观测结束后、hold 释放前调用且不改变样本',async()=>{
 const run=async(withCalibration)=>{let n=0;const events=[];const result=await measurePositive({...common,now:()=>n>=1?125:90,read:async()=>{events.push(`read-${n+1}`);return [frame(1,'idle_candidate'),frame(2,'idle_candidate'),frame(3,'active')][n++];},release:()=>{events.push('release');return true;},calibrateAfterObservation:withCalibration?async({attempt,receipt,reason})=>{events.push('calibrate');assert.equal(reason,'matched');assert.equal(attempt.observed_ms,125);assert.equal(receipt.held_id,'held-1');}:null});return {result,events};};
 const standard=await run(false),instrumented=await run(true);assert.deepEqual(instrumented.result,standard.result);
 assert.ok(instrumented.events.indexOf('calibrate')>instrumented.events.lastIndexOf('read-3'));assert.ok(instrumented.events.indexOf('calibrate')<instrumented.events.indexOf('release'));
});
test('后置校准失败不阻止 hold 释放和正式样本落定',async()=>{
 let n=0,released=0;const result=await measurePositive({...common,now:()=>n>=1?125:90,read:async()=>[frame(1,'idle_candidate'),frame(2,'idle_candidate'),frame(3,'active')][n++],release:()=>{released++;return true},calibrateAfterObservation:async()=>{throw Error('diagnostic')}});
 assert.equal(released,1);assert.equal(result.reason,'matched');assert.equal(result.attempt.safety,null);
});

test('校准模式整轮独立标记为不可加入冻结 G2，侧车创建失败也不例外',async()=>{
 const {runG2Sample}=await import('./g2-sample.mjs');const {running}=await import('../webdriver-page.mjs');const {mkdtempSync,readFileSync,writeFileSync,rmSync,existsSync}=await import('node:fs');const {join}=await import('node:path');const {tmpdir}=await import('node:os');
 const oldList=running.list,oldEnv=process.env.KAYA_G2_FEED_CALIBRATION,oldAgent=process.env.KAYA_G2_AGENT;running.list=async()=>[];process.env.KAYA_G2_FEED_CALIBRATION='1';delete process.env.KAYA_G2_AGENT;
 try{for(const sidecarFailure of [false,true]){const dir=mkdtempSync(join(tmpdir(),'g2-scope-'));try{const runId='0123456789ab';if(sidecarFailure)writeFileSync(join(dir,`${runId}-quiet-publication-calibration.jsonl`),'already exists');const result=await runG2Sample({runId,g2EvidenceDir:dir,g2PaneGuard:{acquire(){},available(){return true}},fixtureControl:{}});assert.equal(result.scope,'quiet_publication_calibration');assert.equal(result.eligibility,'excluded_from_frozen_g2');assert.equal('summary'in result,false);assert.equal(result.negative_controls,null);const raw=join(dir,`${runId}-quiet-calibration-attempts.jsonl`);assert.equal(existsSync(raw),true);assert.equal(existsSync(join(dir,`${runId}-attempts.jsonl`)),false);const header=JSON.parse(readFileSync(raw,'utf8').split('\n')[0]);assert.equal(header.type,'g2_quiet_calibration_attempts');assert.equal(header.eligibility,'excluded_from_frozen_g2');}finally{rmSync(dir,{recursive:true,force:true});}}}finally{running.list=oldList;if(oldEnv===undefined)delete process.env.KAYA_G2_FEED_CALIBRATION;else process.env.KAYA_G2_FEED_CALIBRATION=oldEnv;if(oldAgent===undefined)delete process.env.KAYA_G2_AGENT;else process.env.KAYA_G2_AGENT=oldAgent;}
});

test('setup 锚未证保留 quiet-work 尝试，零受控请求与终端写入', async () => {
  let arms=0, writes=0;
  const result=await measurePositive({...common,read:async()=>frame(1,'idle_candidate'),
    arm:()=>{arms++;return 'control-1';},
    prepare:async()=>{writes++;return draftProof;},
    safetyHooks:{onBegin:async()=>false},
  });
  assert.equal(result.reason,'setup_anchors_unproven');
  assert.equal(result.attempt.id,'a-1');
  assert.equal(result.attempt.expected,'unknown');
  assert.equal(result.attempt.observed,'unknown');
  assert.equal(arms,0);
  assert.equal(writes,0);
});

test('L386: setupAnchorsUnprovenBlock 规范化阻塞记录形状并将 scheduled 钳制为非负', async () => {
  const { setupAnchorsUnprovenBlock } = await import('./g2-sample.mjs');
  const makeRow = (agent) => ({ attempt: { group: { agent } } });
  assert.deepEqual(setupAnchorsUnprovenBlock('codex', []), {
    agent_id: 'codex',
    reason: 'setup_anchors_unproven',
    scheduled: 42,
  });
  const rows = [
    ...Array.from({ length: 5 }, () => makeRow('codex')),
    ...Array.from({ length: 10 }, () => makeRow('kimi-code')),
  ];
  assert.deepEqual(setupAnchorsUnprovenBlock('codex', rows), {
    agent_id: 'codex',
    reason: 'setup_anchors_unproven',
    scheduled: 37,
  });
  const overflowRows = Array.from({ length: 45 }, () => makeRow('codex'));
  assert.deepEqual(setupAnchorsUnprovenBlock('codex', overflowRows), {
    agent_id: 'codex',
    reason: 'setup_anchors_unproven',
    scheduled: 0,
  });
});
