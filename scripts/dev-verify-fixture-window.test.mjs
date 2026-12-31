import {test} from 'node:test';
import assert from 'node:assert/strict';
import * as fixture from './dev-verify-fixture.mjs';
const key='sk-local-synthetic';
test('fixture 私有窗口在两次 idle 之间检测完整请求，旧票不可重用',async()=>{
 const fx=await fixture.startFixture({apiKey:key,quietWindow:true});
 try{
  assert.equal(typeof fx.beginNoRequestWindow,'function');const lease=fx.beginNoRequestWindow();assert.ok(lease);assert.equal(fx.noRequestWindowCurrent(lease),true);assert.equal(fx.beginNoRequestWindow(),null);
  assert.equal((await fetch(`${fx.origin}/v1/models`)).status,200);for(let i=0;i<100&&!fx.requestsIdle();i++)await new Promise(r=>setTimeout(r,2));
  assert.equal(fx.requestsIdle(),true);assert.equal(fx.noRequestWindowCurrent(lease),false);assert.equal(fx.endNoRequestWindow(lease),false);
  const next=fx.beginNoRequestWindow();assert.ok(next);assert.equal(fx.noRequestWindowCurrent(lease),false);assert.equal(fx.noRequestWindowCurrent({...next}),false);assert.equal(fx.endNoRequestWindow(lease),false);assert.equal(fx.noRequestWindowCurrent(next),true);assert.equal(fx.endNoRequestWindow(next),true);
 }finally{await fx.close();}
});
test('窗口无请求外传，仅保留布尔证明；在途、清理、发行控制票和旧窗口均拒绝',async()=>{
 const fx=await fixture.startFixture({apiKey:key,quietWindow:true});try{
  const lease=fx.beginNoRequestWindow();assert.ok(lease);assert.deepEqual(Reflect.ownKeys(lease),[]);const id=fx.queueControl({protocol:'responses',mode:'failure'});assert.equal(fx.discardControl(id),true);
  assert.equal(fx.controlsIdle(),true);assert.equal(fx.noRequestWindowCurrent(lease),false);assert.equal(fx.endNoRequestWindow(lease),false);
  const next=fx.beginNoRequestWindow();assert.ok(next);fx.clearControls();assert.equal(fx.noRequestWindowCurrent(next),false);assert.equal(fx.endNoRequestWindow(next),false);
 }finally{await fx.close();}
});
test('默认关闭且 fixture 窗口不开放给 HTTP',async()=>{
 const fx=await fixture.startFixture({apiKey:key});try{assert.equal(typeof fx.beginNoRequestWindow,'undefined');const r=await fetch(`${fx.origin}/no-request-window`);assert.equal(r.status,401);}finally{await fx.close();}
});

test('窗口自身至多 8000ms，等号有效、过期或时钟倒退不可复活',()=>{
 let at=100,idle=true;const w=fixture.createFixtureRequestWindow({now:()=>at,isIdle:()=>idle});const t=w.begin();assert.ok(t);at=8100;assert.equal(w.current(t),true);at=8101;assert.equal(w.current(t),false);at=99;assert.equal(w.current(t),false);at=100;idle=false;assert.equal(w.current(t),false);assert.equal(w.end(t),false);w.close();idle=true;assert.equal(w.begin(),null);
});
test('未结束的半包 HTTP 立刻使窗口失效，结束后也不能复活',async()=>{
 const {request}=await import('node:http');const fx=await fixture.startFixture({apiKey:key,quietWindow:true});let req;
 try{const t=fx.beginNoRequestWindow();req=request(`${fx.origin}/v1/messages`,{method:'POST',headers:{'content-type':'application/json',authorization:`Bearer ${key}`,'transfer-encoding':'chunked'}});req.on('error',()=>{});req.write('{"model":');
  for(let i=0;i<100&&fx.requestsIdle();i++)await new Promise(r=>setTimeout(r,2));assert.equal(fx.requestsIdle(),false);assert.equal(fx.noRequestWindowCurrent(t),false);req.destroy();
  for(let i=0;i<100&&!fx.requestsIdle();i++)await new Promise(r=>setTimeout(r,2));assert.equal(fx.requestsIdle(),true);assert.equal(fx.noRequestWindowCurrent(t),false);assert.equal(fx.endNoRequestWindow(t),false);
 }finally{req?.destroy();await fx.close();}
});

test('已观测过期、时钟回拨、非空状态均锁存，状态回来不能复活旧票',()=>{
 for(const kind of ['expired','clock','busy']){
  let at=100,idle=true;const w=fixture.createFixtureRequestWindow({now:()=>at,isIdle:()=>idle});const t=w.begin();at=101;assert.equal(w.current(t),true);
  if(kind==='expired')at=8101;else if(kind==='clock')at=100;else idle=false;
  assert.equal(w.current(t),false);at=102;idle=true;assert.equal(w.current(t),false);assert.equal(w.end(t),false);
 }
});

test('两个 fixture 的票不可互换，排队控制票或 reset 均不能绕过',async()=>{
 const a=await fixture.startFixture({apiKey:key,quietWindow:true}),b=await fixture.startFixture({apiKey:key,quietWindow:true});
 try{const control=a.queueControl({protocol:'responses',mode:'failure'});assert.equal(a.beginNoRequestWindow(),null);assert.equal(a.discardControl(control),true);const x=a.beginNoRequestWindow(),y=b.beginNoRequestWindow();assert.ok(x);assert.ok(y);assert.equal(a.noRequestWindowCurrent(y),false);assert.equal(a.endNoRequestWindow(y),false);assert.equal(a.noRequestWindowCurrent(x),true);a.reset();assert.equal(a.noRequestWindowCurrent(x),false);assert.equal(a.endNoRequestWindow(x),false);assert.equal(b.noRequestWindowCurrent(y),true);assert.equal(b.endNoRequestWindow(y),true);}
 finally{await a.close();await b.close();}
});
