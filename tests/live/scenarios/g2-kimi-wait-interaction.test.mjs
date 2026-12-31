import {test} from 'node:test';
import assert from 'node:assert/strict';
import {verifyKimiFocusChallenge, cancelKimiWait} from './g2-kimi-wait-interaction.mjs';

const panel = {reason:'matched_hidden_panel',rows:41,cols:96,focus:'first'};
const harness = () => {
 let at=121; const keys=[];
 const args={initial:panel,shapeMs:120,now:()=>at++,quiet:()=>true,verify:async()=>true,
  send:async (key)=>{keys.push(key);return true;},readFocus:async (focus)=>({...panel,focus})};
 return {args,keys};
};

test('完整面板与原写域上依次结算下移和移回', async()=>{
 const {args,keys}=harness();
 const result=await verifyKimiFocusChallenge(args);
 assert.deepEqual(keys,['down','up']);
 assert.ok(result.second_ms>120 && result.restored_ms>result.second_ms);
});

test('写结算、面板尺寸、身份或 fixture 窗口任一缺失不继续发键', async()=>{
 for(const variant of ['wrong_initial','write','resized','identity','busy','clock']){
  const {args,keys}=harness();
  if(variant==='wrong_initial') args.initial={...panel,focus:'second'};
  if(variant==='write') args.send=async (key)=>{keys.push(key);return null;};
  if(variant==='resized') args.readFocus=async (focus)=>({...panel,cols:97,focus});
  if(variant==='identity') args.verify=async()=>keys.length===0;
  if(variant==='busy') args.quiet=()=>keys.length===0;
  if(variant==='clock') args.now=()=>120;
  assert.equal(await verifyKimiFocusChallenge(args),null,variant);
  assert.deepEqual(keys, ['wrong_initial','clock'].includes(variant)?[]:['down'], variant);
 }
});

test('取消回执必须在本次写结算之后，且原身份仍在', async()=>{
 for(const [state,replyMs,expect] of [['received',124,true],['received',122,false],['invalid',124,false]]){
  let at=121;
  const times=await cancelKimiWait({now:()=>at++,verify:async()=>true,open:()=>true,send:async()=>true,
   receipt:async()=>{at=125;return {state,truth_ms:replyMs};},confirm:async()=>true});
  assert.equal(times!==null,expect);
  if (times) assert.deepEqual(times,{write_ms:122,response_ms:124});
 }
});

test('结算封口期间失效的取消回执保留未证', async()=>{
 let at=121;
 const result=await cancelKimiWait({now:()=>at++,verify:async()=>true,open:()=>true,send:async()=>true,
  receipt:async()=>{at=125;return {state:'received',truth_ms:124};},confirm:async(ms)=>{assert.equal(ms,124);return false;}});
 assert.equal(result,null);
});
