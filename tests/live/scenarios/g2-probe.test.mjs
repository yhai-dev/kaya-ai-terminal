import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createG2PaneGuard } from './g2-pane-guard.mjs';
import { probeOne, runG2FixtureProbe, runGuardedFixtureProbe } from './g2-probe.mjs';

const identity = { pane_id: 'pane-probe', agent_id: 'codex', session_id: 'session-p1', generation: '10:20' };

test('未得到当前 composer 证据时绝不触发输入或 fixture 控制', async () => {
  const calls=[];
  const out=await probeOne({ready:async()=>false, arm:()=>calls.push('arm'), send:async()=>calls.push('send'), waitHeld:async()=>null, release:()=>true, clear:()=>{}});
  assert.deepEqual(out,{status:'not_ready'});
  assert.deepEqual(calls,[]);
});
test('受控请求经释放和清票收尾，失败不泄露自由文本', async () => {
  const calls=[];
  const common={ready:async()=>true, arm:()=>calls.push('arm'), send:async()=>calls.push('send'), waitHeld:async()=>({id:'h'}), release:(id)=>{calls.push(id); return true;}, clear:()=>calls.push('clear')};
  assert.deepEqual(await probeOne(common),{status:'held'});
  assert.deepEqual(calls,['arm','send','h','clear']);
  assert.deepEqual(await probeOne({...common, send:async()=>{throw new Error('private text');}}),{status:'failed'});
});

test('g2-fixture-probe 缺守卫时 fail-closed 拒绝运行', async () => {
  await assert.rejects(runG2FixtureProbe({}), /verify_g2_guard_missing/);
});

test('runGuardedFixtureProbe 仅在完成释放、回执与恢复双复核后才释放租约，未证恢复或失败均永久封存', async () => {
  // 1) Clean release on proven submitted_recovered
  const guardOk = createG2PaneGuard();
  const order = [];
  const okRes = await runGuardedFixtureProbe({
    guard: guardOk,
    identity,
    verify: async () => true,
    ready: async () => true,
    noRequests: async () => true,
    run: async (keys) => probeOne({
      ready: async () => true,
      verify: async () => true,
      arm: () => { order.push('arm'); return 'control-1'; },
      send: async () => { await keys.beforeKey(); order.push('send'); },
      waitHeld: async (cid) => { order.push(`held:${cid}`); return { id: 'h-1', control_id: cid }; },
      release: (hid) => { order.push(`release:${hid}`); return true; },
      waitCompletion: async (cid, hid) => { order.push(`complete:${cid}:${hid}`); return { id: cid, held_id: hid, outcome: 'response_finished' }; },
      clear: (cid) => { order.push(`clear:${cid}`); return true; },
      recovered: async () => { order.push('recovered'); return true; },
    }),
  });
  assert.equal(okRes.had_lease, true);
  assert.equal(okRes.lease_released, true);
  assert.deepEqual(okRes.result, { status: 'held', completion_proven: true });
  assert.deepEqual(order, ['arm', 'send', 'held:control-1', 'release:h-1', 'complete:control-1:h-1', 'clear:control-1', 'recovered']);
  assert.equal(guardOk.available(identity.pane_id), true);
  assert.equal(guardOk.counts().excluded, 0);

  // 2) Missing completion receipt seals pane permanently
  const guardUnproven = createG2PaneGuard();
  const unprovenRes = await runGuardedFixtureProbe({
    guard: guardUnproven,
    identity,
    verify: async () => true,
    ready: async () => true,
    noRequests: async () => true,
    run: async (keys) => probeOne({
      ready: async () => true,
      verify: async () => true,
      arm: () => 'control-2',
      send: async () => { await keys.beforeKey(); },
      waitHeld: async (cid) => ({ id: 'h-2', control_id: cid }),
      release: () => true,
      waitCompletion: async () => null,
      clear: () => true,
      recovered: async () => true,
    }),
  });
  assert.equal(unprovenRes.had_lease, true);
  assert.equal(unprovenRes.lease_released, false);
  assert.equal(unprovenRes.result.completion_proven, false);
  assert.equal(guardUnproven.available(identity.pane_id), false);
  assert.equal(guardUnproven.counts().excluded, 1);

  // 3) Sealed pane cannot be written even across generation
  let writes = 0;
  await assert.rejects(runGuardedFixtureProbe({
    guard: guardUnproven,
    identity: { ...identity, session_id: 'session-new', generation: '99:99' },
    verify: async () => true,
    ready: async () => true,
    noRequests: async () => true,
    run: async (keys) => {
      await keys.beforeKey();
      writes += 1;
    },
  }), /pane_excluded/);
  assert.equal(writes, 0);

  // 4) Failed send after acquiring lease seals pane permanently
  const guardFail = createG2PaneGuard();
  const failRes = await runGuardedFixtureProbe({
    guard: guardFail,
    identity,
    verify: async () => true,
    ready: async () => true,
    noRequests: async () => true,
    run: async (keys) => probeOne({
      ready: async () => true,
      verify: async () => true,
      arm: () => 'control-3',
      send: async () => { await keys.beforeKey(); throw new Error('send_broken'); },
      waitHeld: async () => null,
      release: () => true,
      waitCompletion: async () => null,
      clear: () => true,
      recovered: async () => true,
    }),
  });
  assert.equal(failRes.had_lease, true);
  assert.equal(failRes.lease_released, false);
  assert.equal(failRes.result.status, 'failed');
  assert.equal(guardFail.available(identity.pane_id), false);
  assert.equal(guardFail.counts().excluded, 1);
});

test('L315: probeOne 要求完成回执精确匹配 id / held_id / response_finished，拒绝伪真值或错票', async () => {
  const invalidReceipts = [
    ['wrong id', { id: 'other-control', held_id: 'h-1', outcome: 'response_finished' }],
    ['wrong held_id', { id: 'control-1', held_id: 'h-other', outcome: 'response_finished' }],
    ['non-response_finished outcome', { id: 'control-1', held_id: 'h-1', outcome: 'failed' }],
    ['bare boolean true', true],
    ['bare string', 'ok'],
    ['empty object', {}],
  ];
  for (const [label, receipt] of invalidReceipts) {
    const res = await probeOne({
      ready: async () => true,
      verify: async () => true,
      arm: () => 'control-1',
      send: async () => {},
      waitHeld: async (cid) => ({ id: 'h-1', control_id: cid }),
      release: () => true,
      waitCompletion: async () => receipt,
      recovered: async () => true,
      clear: () => true,
    });
    assert.deepEqual(res, { status: 'held', completion_proven: false }, `${label} 不得证明完成`);

    const guard = createG2PaneGuard();
    const guarded = await runGuardedFixtureProbe({
      guard,
      identity,
      verify: async () => true,
      ready: async () => true,
      noRequests: async () => true,
      run: async (keys) => probeOne({
        ready: async () => true,
        verify: async () => true,
        arm: () => 'control-1',
        send: async () => { await keys.beforeKey(); },
        waitHeld: async (cid) => ({ id: 'h-1', control_id: cid }),
        release: () => true,
        waitCompletion: async () => receipt,
        recovered: async () => true,
        clear: () => true,
      }),
    });
    assert.equal(guarded.lease_released, false, `${label} 不得释放租约`);
    assert.equal(guard.available(identity.pane_id), false, `${label} 必须永久封存 pane`);
  }
});
