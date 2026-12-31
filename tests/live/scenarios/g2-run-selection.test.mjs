import {test} from 'node:test';import assert from 'node:assert/strict';import {parseG2AgentSelection,scheduledForOtherAgent} from './g2-run-selection.mjs';
test('单品牌复测使用闭集选择，缺省仍覆盖全部且其他品牌明确未执行',()=>{
 assert.equal(parseG2AgentSelection({}),null);assert.equal(parseG2AgentSelection({KAYA_G2_AGENT:'codex'}),'codex');
 assert.deepEqual(scheduledForOtherAgent('codex','kimi-code',21),{agent_id:'kimi-code',reason:'not_scheduled_in_run',scheduled:21});
 assert.equal(scheduledForOtherAgent('codex','codex',21),null);assert.equal(scheduledForOtherAgent(null,'codex',21),null);
 for(const v of ['', 'Codex','codex,claude-code','private text'])assert.throws(()=>parseG2AgentSelection({KAYA_G2_AGENT:v}),/verify_g2_agent_invalid/);
});
