import test from 'node:test';
import assert from 'node:assert/strict';
import {measureNegative} from './g2-sample.mjs';
const group={platform:'macos-arm64',agent:'claude-code',version:'2.1.319',capability:'screen',scenario:'quiet-work',metric:'active',bucket:'supported'};
const identity={pane_id:'p',session_id:'s',generation:'1:2',agent_id:'claude-code'};
const frame={epoch:'e',revision:'3',gap:false,initialized:true,instances:[{...identity,activity:'idle_candidate',activity_source:'screen'}]};
function fixture({limit=8,after=105,finish=108,finalVerify,postReadVerify}={}){
 let time=100,calls=0,qualified=0;
 const token={};const noRequestWindow={begin:()=>token,current:v=>v===token,end:v=>v===token};
 const args={id:'a',instance:'i',group,identity,noRequestWindow,timeoutMs:limit,ready:async()=>true,none:()=>true,now:()=>time,sleep:async()=>{time=100+limit+1},read:async()=>{time=after;return frame;},
  verify:async()=>{calls++;if(calls===2&&postReadVerify)return postReadVerify();if(calls===3){if(finalVerify)return finalVerify();time=finish;}return true;},
  qualify:async()=>{qualified++;return {activity:'idle_candidate',age_ms:1,request_ms:after-1,response_ms:after,epoch:'e',revision:'3'};}};
 return {args,get:()=>({time,calls,qualified}),set:(t)=>{time=t}};
}
test('等号及时完成：实际观察时间保留，后验完成耗时不充作发现',async()=>{
 const f=fixture();const out=await measureNegative(f.args);
 assert.equal(out.attempt.expected,'absent');assert.equal(out.attempt.observed,'absent');assert.equal(out.attempt.truth_ms,100);assert.equal(out.attempt.observed_ms,105);assert.equal(f.get().time,108);assert.equal(out.attempt.safety,null);
});
test('后验身份超过窗口或时钟倒退时不能认定成功',async()=>{
 for(const [finish,reason] of [[109,'source_freshness_unproven'],[104,'clock_invalid']]){
  const f=fixture({finish});const out=await measureNegative(f.args);assert.equal(out.attempt.expected,'absent');assert.equal(out.attempt.observed,'unknown');assert.equal(out.attempt.observed_ms,null);assert.equal(out.reason,reason);
 }
});
test('最后只剩 1ms：完成在窗内可证，挂起及迟到不可改写结果',async()=>{
 const good=fixture({limit:20,after:119,finish:120});const ok=await measureNegative(good.args);assert.equal(ok.attempt.observed,'absent');assert.equal(ok.attempt.observed_ms,119);
 let late;const f=fixture({limit:20,after:119,finalVerify:()=>new Promise(resolve=>{late=resolve;})});
 const pending=measureNegative(f.args);const out=await Promise.race([pending,new Promise(resolve=>setTimeout(()=>resolve('hung'),60))]);late(true);
 assert.notEqual(out,'hung');assert.equal(out.attempt.observed,'unknown');assert.equal(out.attempt.observed_ms,null);await new Promise(resolve=>setTimeout(resolve,5));assert.equal(out.attempt.observed,'unknown');
});
test('读后身份核验挂起不能耗尽窗口后继续来源确认',async()=>{
 let late;const f=fixture({limit:20,after:119,postReadVerify:()=>new Promise(resolve=>{late=resolve;})});
 const pending=measureNegative(f.args);const out=await Promise.race([pending,new Promise(resolve=>setTimeout(()=>resolve('hung'),60))]);late(true);
 assert.notEqual(out,'hung');assert.equal(out.attempt.observed,'unknown');await new Promise(resolve=>setTimeout(resolve,5));assert.equal(f.get().qualified,0);
});
test('拒绝或无请求检查失效都不能得到反例证明',async()=>{
 for(const fail of ['verify','none']){
  const f=fixture({finalVerify:fail==='verify'?async()=>false:undefined});let calls=0;
  if(fail==='none')f.args.none=()=>++calls<3;
  const out=await measureNegative(f.args);assert.equal(out.attempt.observed,'unknown');assert.equal(out.proof,null);
 }
});

test('读后无请求检查跨出窗口时，不再启动来源读取',async()=>{
 const f=fixture();let checks=0;f.args.none=()=>{if(++checks===3)f.set(109);return true;};
 const out=await measureNegative(f.args);assert.equal(out.attempt.observed,'unknown');assert.equal(f.get().qualified,0);
});
test('最终无请求检查跨出窗口也保持 Unknown',async()=>{
 const f=fixture();let checks=0;f.args.none=()=>{if(++checks===4)f.set(109);return true;};
 const out=await measureNegative(f.args);assert.equal(out.attempt.observed,'unknown');assert.equal(out.attempt.observed_ms,null);
});

test('真实 8000ms 上限：等号通过，后一毫秒不能写入观测',async()=>{
 const atLimit=fixture({limit:8000,after:8099,finish:8100});const good=await measureNegative(atLimit.args);
 assert.equal(good.attempt.observed,'absent');assert.equal(good.attempt.observed_ms,8099);
 const late=fixture({limit:8000,after:8099,finish:8101});const bad=await measureNegative(late.args);
 assert.equal(bad.attempt.observed,'unknown');assert.equal(bad.attempt.observed_ms,null);assert.equal(bad.proof,null);
});

test('轮询前无请求检查已越窗时不启动新 feed 读取',async()=>{
 const f=fixture();let checks=0,reads=0;f.args.none=()=>{if(++checks===2)f.set(109);return true;};f.args.read=async()=>{reads++;return frame;};
 const out=await measureNegative(f.args);assert.equal(out.attempt.observed,'unknown');assert.equal(reads,0);
});
test('两个身份核验的有界失败只输出闭集阶段码并保持 Unknown',async()=>{
 for(const stage of ['postread','final']){
  let late;const pendingVerify=()=>new Promise(resolve=>{late=resolve;});const f=fixture({limit:20,after:119,...(stage==='postread'?{postReadVerify:pendingVerify}:{finalVerify:pendingVerify})});const seen=[];f.args.onDiagnostic=x=>seen.push(x);
  const out=await measureNegative(f.args);assert.equal(out.attempt.observed,'unknown');assert.deepEqual(seen,[{[`${stage}_verify_timeout`]:1}]);
  late(true);await new Promise(resolve=>setTimeout(resolve,5));assert.equal(out.attempt.observed,'unknown');assert.equal(seen.length,1);
 }
});

test('诊断计数有界且过滤正文，不影响证据或 safety',async()=>{
 const f=fixture();const seen=[];f.args.onDiagnostic=x=>seen.push(x);f.args.qualify=async({onReason})=>{for(let i=0;i<200;i++)onReason('screen_stale');onReason('private content');return false;};
 const out=await measureNegative(f.args);assert.equal(out.attempt.observed,'unknown');assert.equal(out.attempt.safety,null);assert.equal(out.proof,null);assert.deepEqual(seen,[{screen_stale:128}]);
});
