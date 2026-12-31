import test from 'node:test';import assert from 'node:assert/strict';import {readFileSync} from 'node:fs';import {createG2RunContext} from './g2-pane-guard.mjs';
const source=readFileSync(new URL('../../../scripts/dev-verify.mjs',import.meta.url),'utf8');
function fn(name,dependencies=''){const a=source.indexOf(`export function ${name}(`),b=source.indexOf('\n}',a);assert.ok(a>=0&&b>a);return new Function(`${dependencies}\n${source.slice(a,b+2).replace('export function','function')}\nreturn ${name};`)();}
test('conflict run is independent, standalone, uses existing g2 setup and shared guard',()=>{
 const id='g2-injected-conflict-probe',resolve=fn('resolveRequestedScenarios');
 assert.deepEqual(resolve({allAgents:false,scenarios:[id]}),[id]);
 assert.throws(()=>resolve({allAgents:false,scenarios:[id,'g2-injected-gap-probe']}),/standalone/);
 assert.deepEqual(fn('resolveSetupScenarios',`const KIMI_SCENARIOS=[],CODEX_SCENARIOS=[],CLAUDE_SCENARIOS=[],OPENCODE_SCENARIOS=[];`)([id]),['boot','gateway','g2-setup']);
 assert.equal(fn('scenarioUsesFixtureControl')(id),false);
 const guard=createG2RunContext();assert.equal(guard.allows(id),true);
 guard.forScenario(id).g2PaneGuard.acquire({pane_id:'p',agent_id:'codex',generation:'g',session_id:'s'});assert.equal(guard.allows(id),false);
});
