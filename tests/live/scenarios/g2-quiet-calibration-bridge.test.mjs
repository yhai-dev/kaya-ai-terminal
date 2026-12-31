import test from 'node:test';import assert from 'node:assert/strict';import {readFileSync} from 'node:fs';import {validQuietCalibration} from './g2-quiet-calibration-schema.mjs';
import {createPage} from '../webdriver-page.mjs';
test('只读校准桥拒绝任意参数与非闭集回执',async()=>{
 const source=readFileSync(new URL('./verify-scope.mjs',import.meta.url),'utf8').replace(/^import .*;\n/gm,'');globalThis.window={};let value=null;const calls=[];
 const read=new Function('invoke','validQuietCalibration',`${source}\nreturn window.__verifyReadOnly;`)(async(name,args)=>{calls.push({name,args});return value;},validQuietCalibration);
 try {const req={operation:'g2_quiet_publication_calibration',pane_id:'p',agent:'codex',generation:'1:2',session_id:'s'};assert.deepEqual(await read(req),{ok:true,value:null});assert.equal(calls[0].name,'verify_g2_quiet_publication_calibration');
 for(const change of [{writer:'secret'},{extra:'text'},{agent:'other'},{generation:''},{marker:'secret'},{field:'x'}])assert.deepEqual(await read({...req,...change}),{ok:false,code:'read_only_rejected'});
 value={secret:'private'};assert.equal((await read(req)).ok,false);
 value={version:'quiet_feed_calibration_v1',interval_ms:1250,baseline_state:'present',baseline_activity:'running',baseline_turn:'running',frames:0,row_counts:[0,0,0,0],activity_counts:[0,0,0,0,0,0,0,0],turn_counts:[0,0,0,0,0,0,0],edge_counts:[0,0,0,0,0,0,0],native_edges:0};assert.deepEqual(await read(req),{ok:true,value});
 }finally{delete globalThis.window;}
});

test('一次性随机值只用于校准，回执必须由原 IPC 返回', async () => {
  const source = readFileSync(new URL('./verify-scope.mjs', import.meta.url), 'utf8').replace(/^import .*;\n/gm, '');
  globalThis.window = {};
  const calls = [];
  let reply = null;
  const read = new Function('invoke', 'validQuietCalibration', `${source}\nreturn window.__verifyReadOnly;`)(
    async (name, args) => { calls.push({ name, args }); return reply; }, validQuietCalibration,
  );
  const nonce = 'a'.repeat(32);
  const req = { operation: 'g2_quiet_publication_calibration', pane_id: 'p', agent: 'codex', generation: '1:2', session_id: 's', calibration_nonce: nonce };
  const interval = { version: 'quiet_feed_calibration_v1', interval_ms: 1250, baseline_state: 'present',
    baseline_activity: 'running', baseline_turn: 'unknown', frames: 0, row_counts: [0, 0, 0, 0],
    activity_counts: Array(8).fill(0), turn_counts: Array(7).fill(0), edge_counts: Array(7).fill(0), native_edges: 0 };
  try {
    for (const invalid of ['f'.repeat(31), 'A'.repeat(32), `${nonce}\n`, null]) {
      assert.deepEqual(await read({ ...req, calibration_nonce: invalid }), { ok: false, code: 'read_only_rejected' });
    }
    assert.deepEqual(await read({ operation: 'gateway_status', calibration_nonce: nonce }), { ok: false, code: 'read_only_rejected' });
    assert.deepEqual(calls, []);
    assert.deepEqual(await read(req), { ok: true, value: null });
    assert.deepEqual(calls[0], { name: 'verify_g2_quiet_publication_calibration',
      args: { tabId: 'p', agentId: 'codex', expectedGeneration: '1:2', expectedSession: 's', nonce } });
    for (const invalid of [interval, { nonce: 'e'.repeat(32), interval }, { nonce, interval, extra: true }, { nonce, interval: { ...interval, private: true } }]) {
      reply = invalid;
      assert.deepEqual(await read(req), { ok: false, code: 'read_only_failed' });
    }
    reply = { nonce, interval };
    assert.deepEqual(await read(req), { ok: true, value: reply });
    const page = await createPage({ browser: { executeAsync: (_script, request) => read(request) } });
    assert.deepEqual(await page.readOnly.g2QuietPublicationCalibration('p', 'codex', '1:2', 's', nonce), reply);
    reply = interval;
    assert.deepEqual(await page.readOnly.g2QuietPublicationCalibration('p', 'codex', '1:2', 's'), interval);
  } finally { delete globalThis.window; }
});
