import test from 'node:test';
import assert from 'node:assert/strict';
import {measureWaitProbe} from './g2-wait-probe.mjs';
test('先按形状时间取 screen checkpoint，再只读 native 快照',async()=>{
 const calls=[];
 const sample={raw_wait:true,screen_waiting_input:'waiting_input',screen_capture_lower_bound_ms:121,observed_by_ms:122,epoch:'e',revision:'1'};
 const result=await measureWaitProbe({kind:'input',protocol:'chat_completions',ready:async()=>true,verify:async()=>true,arm:()=> 'control-1',type:async()=>{},draft:async()=>true,submit:async()=>{},
  waitReceipt:async()=>({id:'control-1',protocol:'chat_completions',mode:'tool',outcome:'sent',truth_ms:100}),prompt:async()=>true,
  checkpoint:async(shape)=>{calls.push(`checkpoint:${shape}`);return sample;},observePrompt:async()=>{calls.push('native');},
  now:()=>120,clear:()=>{}});
 assert.deepEqual(calls,['checkpoint:120','native']);assert.equal(result.status,'prompt_read_only');assert.equal(result.prompt_truth_ms,null);assert.equal(result.prompt_shape_ms,120);assert.deepEqual(result.screen_shape_checkpoint,sample);
});
