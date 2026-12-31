import {test} from 'node:test';import assert from 'node:assert/strict';
import {createG2PaneGuard} from './g2-pane-guard.mjs';import {guardedChunk,guardedKey} from './g2-probe-pane.mjs';
import {createQuietKeys} from './g2-sample.mjs';import {ui} from '../webdriver-page.mjs';
const identity={pane_id:'pane',agent_id:'codex',session_id:'session',generation:'1:2'};
test('quiet marker 与 Enter 在聚焦后复核原租约与身份，换代零派发',async()=>{
 for(const enter of [false,true]){
  const guard=createG2PaneGuard(),lease=guard.acquire(identity);let current=true,sent=0;const old=ui.browser;
  ui.browser={$:()=>({isDisplayed:async()=>true,click:async()=>{current=false;},execute:async()=>sent++}),performActions:async()=>sent++};
  const keys=createQuietKeys({guard,lease:()=>lease,identity,verify:async()=>current});
  try {await assert.rejects(enter?guardedKey(keys,'pane','\n'):guardedChunk(keys,'pane','g2-00000000000000000000000000000000'));assert.equal(sent,0);}
  finally {ui.browser=old;}
 }
});
