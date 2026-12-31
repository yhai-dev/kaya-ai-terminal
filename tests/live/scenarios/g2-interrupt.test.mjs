import assert from "node:assert/strict";
import { test } from "node:test";
import { measureInterruptProbe } from "./g2-interrupt.mjs";

function setup(overrides = {}) {
  let keys = 0;
  const released = [];
  const run = () => measureInterruptProbe({
    protocol: "responses",
    ready: async () => true,
    verify: async () => true,
    arm: () => "control-1",
    submit: async () => {},
    waitHeld: async () => ({ id: "held-1", control_id: "control-1", protocol: "responses", truth_ms: 10 }),
    stillHeld: () => true,
    interrupt: async () => { keys++; return 25; },
    waitClosed: async () => ({ id: "control-1", held_id: "held-1", protocol: "responses", mode: "hold", outcome: "client_closed", truth_ms: 30 }),
    recovered: async () => true,
    now: () => 20,
    release: (id) => { released.push(id); return true; },
    clear: () => {},
    ...overrides,
  });
  return { run, keys: () => keys, released };
}

test("interrupt truth needs a same-ticket close before release and a recovered original composer", async () => {
  let tick = 10;
  const scenario = setup({ now: () => (tick += 10) });
  assert.deepEqual(await scenario.run(), { status: "proof_ready", truth_ms: 30 });
  assert.equal(scenario.keys(), 1);
  assert.deepEqual(scenario.released, []);
});

test("identity loss between the held receipt and Ctrl+C never sends the interrupt", async () => {
  let reads = 0;
  const scenario = setup({ verify: async () => ++reads === 1 });
  assert.deepEqual(await scenario.run(), { status: "scope_changed", truth_ms: null });
  assert.equal(scenario.keys(), 0);
  assert.deepEqual(scenario.released, ["held-1"]);
});

test("a close from a different control never becomes interruption truth", async () => {
  const scenario = setup({
    waitClosed: async () => ({ id: "control-2", held_id: "held-1", protocol: "responses", mode: "hold", outcome: "client_closed", truth_ms: 30 }),
  });
  assert.deepEqual(await scenario.run(), { status: "abort_unconfirmed", truth_ms: null });
  assert.deepEqual(scenario.released, ["held-1"]);
});

test("a peer close while resolving terminal scope, before actual key dispatch, is not interruption truth", async () => {
  let tick = 10;
  const scenario = setup({
    interrupt: async () => 35,
    now: () => (tick += 20),
    waitClosed: async () => ({ id: "control-1", held_id: "held-1", protocol: "responses", mode: "hold", outcome: "client_closed", truth_ms: 32 }),
  });
  assert.deepEqual(await scenario.run(), { status: "abort_unconfirmed", truth_ms: null });
});

test('pane guard interrupt: matching independent close permits release, exclusion stops keys', async () => {
  const {createG2PaneGuard}=await import('./g2-pane-guard.mjs');
  const {runGuardedInterruptProbe}=await import('./g2-interrupt.mjs');
  const identity={pane_id:'pane',agent_id:'codex',session_id:'session',generation:'1:2'};
  const guard=createG2PaneGuard(); let writes=0;
  const options={guard,identity,verify:async()=>true,ready:async()=>true,noRequests:async()=>true};
  const outcome=await runGuardedInterruptProbe({...options,run:async(keys)=>{await keys.beforeKey();assert.equal(keys.owns(),true);writes++;return {status:'proof_ready',truth_ms:120};}});
  assert.equal(outcome.lease_released,true); assert.equal(guard.available('pane'),true); assert.equal(writes,1);
  const old=guard.acquire(identity); guard.exclude(old,'scope_changed');
  await assert.rejects(runGuardedInterruptProbe({...options,run:async(keys)=>{await keys.beforeKey();writes++;return {status:'proof_ready',truth_ms:120};}}));
  assert.equal(writes,1);assert.equal(guard.available('pane'),false);
});

test('pane guard interrupt: identity changes between keys permanently excludes old scope', async()=>{
  const {createG2PaneGuard}=await import('./g2-pane-guard.mjs');
  const {runGuardedInterruptProbe}=await import('./g2-interrupt.mjs');
  const identity={pane_id:'pane',agent_id:'codex',session_id:'session',generation:'1:2'};
  const guard=createG2PaneGuard(); let current=true,writes=0;
  await assert.rejects(runGuardedInterruptProbe({guard,identity,verify:async()=>current,ready:async()=>true,noRequests:async()=>true,
    run:async(keys)=>{await keys.beforeKey();writes++;current=false;await keys.beforeKey();writes++;}}));
  assert.equal(writes,1);assert.equal(guard.available('pane'),false);
});

test('pane guard interrupt: own ticket cleanup does not discard another control',async()=>{
 const removed=[];let tick=10;
 const scenario=setup({verify:(()=>{let n=0;return async()=>++n===1;})(),now:()=>tick+=10,clear:(id)=>{removed.push(id);return true;}});
 await scenario.run();assert.deepEqual(removed,['control-1']);
});
test('pane guard interrupt: changed session after focus rejects the actual Enter',async()=>{
 const {createG2PaneGuard}=await import('./g2-pane-guard.mjs');const {runGuardedInterruptProbe}=await import('./g2-interrupt.mjs');
 const {guardedKey}=await import('./g2-probe-pane.mjs');const {ui}=await import('../webdriver-page.mjs');
 const identity={pane_id:'pane',agent_id:'codex',session_id:'session',generation:'1:2'};const guard=createG2PaneGuard();let valid=true,sent=0,clicks=0;const old=ui.browser;
 ui.browser={$:()=>({isDisplayed:async()=>true,click:async()=>{if(++clicks===2)valid=false;},execute:async()=>{sent++;}}),performActions:async()=>{sent++;}};
 try {await assert.rejects(runGuardedInterruptProbe({guard,identity,verify:async()=>valid,ready:async()=>true,noRequests:async()=>true,
  run:async(keys)=>{await guardedKey(keys,'pane','a');await guardedKey(keys,'pane','\n');return {status:'proof_ready',truth_ms:120};}}));
  assert.equal(sent,1);assert.equal(guard.available('pane'),false);
 } finally {ui.browser=old;}
});

test('pane guard interrupt: original token never authorizes another pane',async()=>{
 const {createG2PaneGuard}=await import('./g2-pane-guard.mjs');const {runGuardedInterruptProbe}=await import('./g2-interrupt.mjs');
 const {guardedKey}=await import('./g2-probe-pane.mjs');const {ui}=await import('../webdriver-page.mjs');
 const identity={pane_id:'pane',agent_id:'codex',session_id:'session',generation:'1:2'};const guard=createG2PaneGuard();let writes=0;const old=ui.browser;
 ui.browser={$:()=>({isDisplayed:async()=>true,click:async()=>{},execute:async()=>{writes++;}}),performActions:async()=>{writes++;}};
 try {await assert.rejects(runGuardedInterruptProbe({guard,identity,verify:async()=>true,ready:async()=>true,noRequests:async()=>true,
  run:async(keys)=>{await guardedKey(keys,'pane','a');await guardedKey(keys,'other','\n');}}));
  assert.equal(writes,1);assert.equal(guard.available('pane'),false);
 } finally {ui.browser=old;}
});
