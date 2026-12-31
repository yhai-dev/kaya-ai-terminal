import test from 'node:test';
import assert from 'node:assert/strict';
import {ALL_SCENARIOS,resolveRequestedScenarios,resolveSetupScenarios,scenarioUsesFixtureControl} from '../../../scripts/dev-verify.mjs';
import {SCENARIOS} from './registry.mjs';
import {createG2RunContext} from './g2-pane-guard.mjs';
test('native wait 是单独入口，仅 boot/gateway 前置并接 fixture 与共享 guard',()=>{
 const id='g2-native-wait-probe';
 assert.ok(ALL_SCENARIOS.includes(id));assert.ok(SCENARIOS.has(id));
 assert.deepEqual(resolveSetupScenarios([id]),['boot','gateway']);assert.equal(scenarioUsesFixtureControl(id),true);
 assert.throws(()=>resolveRequestedScenarios({allAgents:false,scenarios:[id,'g2-wait-probe']}),/native_wait_standalone/);
 const run=createG2RunContext();assert.equal(run.allows(id),true);run.forScenario(id).g2PaneGuard.acquire({pane_id:'p',agent_id:'kimi-code',generation:'g',session_id:'s'});assert.equal(run.allows(id),false);
});
test('既有 native setup standalone 不变',()=>{
 assert.deepEqual(resolveSetupScenarios(['g2-native-setup']),['boot','gateway']);
 assert.throws(()=>resolveRequestedScenarios({allAgents:false,scenarios:['g2-native-setup','g2-setup']}),/native_setup_standalone/);
});
