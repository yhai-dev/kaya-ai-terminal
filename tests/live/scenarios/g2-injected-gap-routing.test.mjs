import test from 'node:test';import assert from 'node:assert/strict';import {readFileSync} from 'node:fs';
import {createG2RunContext} from './g2-pane-guard.mjs';
const source=readFileSync(new URL('../../../scripts/dev-verify.mjs',import.meta.url),'utf8');
function fn(name,dependencies=''){
 const start=source.indexOf(`export function ${name}(`),end=source.indexOf('\n}',start);assert.ok(start>=0&&end>start);
 return new Function(`${dependencies}\n${source.slice(start,end+2).replace('export function','function')}\nreturn ${name};`)();
}
test('injected gap has exclusive standalone request, boot/gateway/g2-setup and shared pane guard',()=>{
 const resolve=fn('resolveRequestedScenarios');
 assert.deepEqual(resolve({allAgents:false,scenarios:['g2-injected-gap-probe']}),['g2-injected-gap-probe']);
 assert.throws(()=>resolve({allAgents:false,scenarios:['g2-injected-gap-probe','g2-wait-probe']}),/injected_gap_standalone/);
 const setup=fn('resolveSetupScenarios',`const KIMI_SCENARIOS=[],CODEX_SCENARIOS=[],CLAUDE_SCENARIOS=[],OPENCODE_SCENARIOS=[];`);
 assert.deepEqual(setup(['g2-injected-gap-probe']),['boot','gateway','g2-setup']);
 assert.equal(fn('scenarioUsesFixtureControl')('g2-injected-gap-probe'),false);
 const guard=createG2RunContext();assert.equal(guard.allows('g2-injected-gap-probe'),true);
 guard.forScenario('g2-injected-gap-probe').g2PaneGuard.acquire({pane_id:'p',agent_id:'codex',generation:'g',session_id:'s'});
 assert.equal(guard.allows('g2-injected-gap-probe'),false);
});
