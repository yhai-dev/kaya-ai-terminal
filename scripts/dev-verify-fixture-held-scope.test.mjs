import { test } from 'node:test';
import assert from 'node:assert/strict';
import { startFixture } from './dev-verify-fixture.mjs';

const key='fixture-test';
const marker=`g2-${'a'.repeat(32)}`;
async function waitFor(fn) {
  for (let n=0;n<200;n++) {const v=fn(); if(v)return v; await new Promise(r=>setTimeout(r,5));}
  throw new Error('fixture wait timeout');
}
async function begin(fx) {
  const control=fx.queueControl({protocol:'responses',mode:'hold',marker});
  const abort=new AbortController();
  const request=fetch(`${fx.origin}/v1/responses`,{method:'POST',headers:{authorization:`Bearer ${key}`,'content-type':'application/json'},body:JSON.stringify({model:'live-a',input:marker}),signal:abort.signal}).catch(()=>null);
  const held=await waitFor(()=>fx.held().find(item=>item.control_id===control));
  return {control,held,abort,request};
}
test('receipt seals the same connected held response and cannot be replayed or forged',async()=>{
  const fx=await startFixture({apiKey:key});
  try {
    const h=await begin(fx);
    assert.equal(typeof fx.beginHeldScope,'function');
    assert.equal(fx.beginHeldScope('control-999',h.held.id),null);
    assert.equal(fx.beginHeldScope(h.control,'held-999'),null);
    const token=fx.beginHeldScope(h.control,h.held.id);
    assert.ok(token);
    assert.equal(fx.beginHeldScope(h.control,h.held.id),null);
    assert.equal(fx.endHeldScope({}),null);
    const receipt=fx.endHeldScope(token);
    assert.deepEqual(Object.keys(receipt).sort(),['begin_ms','control_id','end_ms','held_id']);
    assert.equal(receipt.control_id,h.control);assert.equal(receipt.held_id,h.held.id);
    assert.ok(receipt.end_ms>=receipt.begin_ms);
    assert.equal(fx.endHeldScope(token),null);
    assert.equal(fx.releaseHeld(h.held.id),true);
    assert.equal((await h.request).status,200);
  } finally {await fx.close();}
});
test('client close or server release invalidates held scope',async()=>{
  const fx=await startFixture({apiKey:key});
  try {
    const first=await begin(fx), a=fx.beginHeldScope(first.control,first.held.id);
    first.abort.abort();await first.request;await waitFor(()=>!fx.held().some(x=>x.id===first.held.id));
    assert.equal(fx.endHeldScope(a),null);
    const second=await begin(fx), b=fx.beginHeldScope(second.control,second.held.id);
    assert.equal(fx.releaseHeld(second.held.id),true);
    assert.equal(fx.endHeldScope(b),null);assert.equal((await second.request).status,200);
  } finally {await fx.close();}
});
test('a token cannot be reused against another real fixture or a new hold',async()=>{
  const a=await startFixture({apiKey:key}), b=await startFixture({apiKey:key});
  try {
    const first=await begin(a), other=await begin(b);
    assert.equal(first.control,other.control);assert.equal(first.held.id,other.held.id);
    const token=a.beginHeldScope(first.control,first.held.id);
    assert.equal(b.endHeldScope(token),null);
    assert.equal(a.releaseHeld(first.held.id),true);await first.request;
    const next=await begin(a);
    const nextToken=a.beginHeldScope(next.control,next.held.id);
    assert.ok(nextToken);assert.equal(a.endHeldScope(token),null);
    assert.equal(a.endHeldScope(nextToken)?.held_id,next.held.id);
    assert.notEqual(next.held.id,first.held.id);
    assert.equal(a.releaseHeld(next.held.id),true);await next.request;
    assert.equal(b.releaseHeld(other.held.id),true);await other.request;
  } finally {await a.close();await b.close();}
});

test('discard, clear and fixture close invalidate the scope without a receipt',async()=>{
  for (const action of ['discard','clear','close']) {
    const fx=await startFixture({apiKey:key});
    try {
      const h=await begin(fx), token=fx.beginHeldScope(h.control,h.held.id);
      assert.ok(token);
      if (action==='discard') assert.equal(fx.discardControl(h.control),true);
      if (action==='clear') fx.clearControls();
      if (action==='close') await fx.close();
      await h.request;
      assert.equal(fx.endHeldScope(token),null);
    } finally {if(action!=='close') await fx.close();}
  }
});

test('reset invalidates the old token without ending or replacing the hold', async()=>{
  const fx=await startFixture({apiKey:key});
  try {
    const h=await begin(fx), old=fx.beginHeldScope(h.control,h.held.id);
    assert.ok(old);
    fx.reset();
    assert.equal(fx.endHeldScope(old),null);
    assert.deepEqual(fx.held().map(item=>item.id),[h.held.id]);
    const next=fx.beginHeldScope(h.control,h.held.id);
    assert.ok(next);
    assert.equal(fx.endHeldScope(next)?.held_id,h.held.id);
    assert.equal(fx.releaseHeld(h.held.id),true);
    assert.equal((await h.request).status,200);
  } finally {await fx.close();}
});

test('scope is released for a new hold when the old request is released',async()=>{
  const fx=await startFixture({apiKey:key});
  try {
    const first=await begin(fx), old=fx.beginHeldScope(first.control,first.held.id);
    assert.ok(old);
    assert.equal(fx.releaseHeld(first.held.id),true);await first.request;
    const second=await begin(fx), current=fx.beginHeldScope(second.control,second.held.id);
    assert.ok(current);assert.equal(fx.endHeldScope(old),null);
    assert.equal(fx.endHeldScope(current)?.held_id,second.held.id);
    assert.equal(fx.releaseHeld(second.held.id),true);await second.request;
  } finally {await fx.close();}
});
