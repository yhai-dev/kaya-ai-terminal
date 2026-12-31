import {test} from 'node:test';import assert from 'node:assert/strict';
import {discardOwnedControls} from './g2-control-scope.mjs';
import {startFixture} from '../../../scripts/dev-verify-fixture.mjs';
test('仅清理本次拥有的票，保留其他请求票',async()=>{
 const fx=await startFixture({apiKey:'fixture-key'});
 try {const mine=fx.queueControl({protocol:'responses',mode:'hold'}),other=fx.queueControl({protocol:'responses',mode:'hold'});
  discardOwnedControls(fx,[mine]);assert.equal(fx.controlPending(mine),false);assert.equal(fx.controlPending(other),true);assert.throws(()=>discardOwnedControls(fx,['invalid']),/control_cleanup_failed/);
 }finally{fx.clearControls();await fx.close();}
});
