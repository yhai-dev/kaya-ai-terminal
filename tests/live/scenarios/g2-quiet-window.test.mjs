import test from 'node:test';
import assert from 'node:assert/strict';
import {measureNegative} from './g2-sample.mjs';
import {createFixtureRequestWindow} from '../../../scripts/dev-verify-fixture.mjs';
const group={platform:'macos-arm64',agent:'claude-code',version:'2.1.319',capability:'screen',scenario:'quiet-work',metric:'active',bucket:'supported'},identity={pane_id:'p',session_id:'s',generation:'1:2',agent_id:'claude-code'};
const frame={epoch:'e',revision:'3',gap:false,initialized:true,instances:[{...identity,activity:'idle_candidate',activity_source:'screen'}]};
function setup(){let t=100,calls=0,qualified=0;const w=createFixtureRequestWindow({now:()=>t,isIdle:()=>true});const noRequestWindow={begin:w.begin,current:w.current,end:w.end};
 const args={id:'a',instance:'i',group,identity,noRequestWindow,now:()=>t,timeoutMs:8000,ready:async()=>true,none:()=>true,verify:async()=>{calls++;return true;},read:async()=>{t=110;return frame;},qualify:async()=>{qualified++;return {activity:'idle_candidate',age_ms:1,request_ms:108,response_ms:110,epoch:'e',revision:'3'};},sleep:async()=>{t=8101;}};
 return {w,args,info:()=>({t,calls,qualified})};
}
test('缺窗口时必须 Unknown；独立真实窗口可证明本 fixture 未发生请求',async()=>{
 const missing=setup();delete missing.args.noRequestWindow;const bad=await measureNegative(missing.args);assert.equal(bad.attempt.observed,'unknown');assert.equal(bad.proof,null);
 const f=setup();const good=await measureNegative(f.args);assert.equal(good.attempt.observed,'absent');assert.equal(good.attempt.observed_ms,110);assert.equal(good.attempt.safety,null);
});
test('两次 idle 之间完整发生请求或控制票，窗口失效且不能误标身份丢失',async()=>{
 const f=setup(),events=[];f.args.onDiagnostic=x=>events.push(x);f.args.read=async()=>{f.w.noteActivity();return frame;};
 const out=await measureNegative(f.args);assert.equal(out.attempt.expected,'absent');assert.equal(out.attempt.observed,'unknown');assert.equal(out.proof,null);assert.equal(out.reason,'source_freshness_unproven');assert.equal(f.info().qualified,0);assert.deepEqual(events,[{window_unproven:1}]);
});
test('后验 verify 期间请求完整结束也不能认证成功',async()=>{
 const f=setup(),events=[];let n=0;f.args.onDiagnostic=x=>events.push(x);f.args.verify=async()=>{if(++n===3)f.w.noteActivity();return true;};
 const out=await measureNegative(f.args);assert.equal(out.attempt.observed,'unknown');assert.equal(out.reason,'source_freshness_unproven');assert.deepEqual(events,[{window_unproven:1}]);
});
test('后验 idle 变动不是身份丢失，窗口清理失败不得提交证明',async()=>{
 const f=setup(),events=[];let n=0;f.args.onDiagnostic=x=>events.push(x);f.args.none=()=>++n<3;const out=await measureNegative(f.args);assert.equal(out.reason,'source_freshness_unproven');assert.equal(out.attempt.observed,'unknown');assert.deepEqual(events,[{requests_changed:1}]);
 const broken=setup();broken.args.noRequestWindow.end=()=>false;const closed=await measureNegative(broken.args);assert.equal(closed.attempt.observed,'unknown');assert.equal(closed.proof,null);
});

test('实际 fixture 模型端点完整往返虽回到 idle，仍使正在测量的窗口 Unknown',async()=>{
 const {startFixture}=await import('../../../scripts/dev-verify-fixture.mjs');const fx=await startFixture({apiKey:'synthetic-key',quietWindow:true});
 try{const f=setup(),events=[];f.args.noRequestWindow={begin:()=>fx.beginNoRequestWindow(),current:t=>fx.noRequestWindowCurrent(t),end:t=>fx.endNoRequestWindow(t)};f.args.onDiagnostic=x=>events.push(x);
  f.args.read=async()=>{await fetch(`${fx.origin}/v1/models`);for(let i=0;i<100&&!fx.requestsIdle();i++)await new Promise(r=>setTimeout(r,2));assert.equal(fx.requestsIdle(),true);return frame;};
  const out=await measureNegative(f.args);assert.equal(out.attempt.observed,'unknown');assert.equal(out.reason,'source_freshness_unproven');assert.deepEqual(events,[{window_unproven:1}]);
  const again=fx.beginNoRequestWindow();assert.ok(again);assert.equal(fx.endNoRequestWindow(again),true);
 }finally{await fx.close();}
});

test('最后窗口检查和关闭之间同步发生新活动仍不得认证',async()=>{
 const f=setup(),now=f.args.now;let ticks=0;f.args.now=()=>{const at=now();if(++ticks===9)f.w.noteActivity();return at;};
 const out=await measureNegative(f.args);assert.equal(out.attempt.expected,'absent');assert.equal(out.attempt.observed,'unknown');assert.equal(out.proof,null);
});
