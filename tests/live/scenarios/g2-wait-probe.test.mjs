import {test} from 'node:test';import assert from 'node:assert/strict';
import {measureWaitProbe} from './g2-wait-probe.mjs';
const receipt={id:'control-1',protocol:'chat_completions',mode:'tool',outcome:'sent',truth_ms:100};
const common={kind:'input',protocol:'chat_completions',ready:async()=>true,verify:async()=>true,arm:()=> 'control-1',draft:async()=>true,type:async()=>{},submit:async()=>{},waitReceipt:async()=>receipt,prompt:async()=>true,now:()=>120,clear:()=>{}};

test('问答窗口用现有三态布局给终端留足宽度，再恢复原模式', async () => {
 const {prepareWaitTerminalView}=await import('./g2-wait-probe.mjs');
 let active=1; const clicks=[];
 const controls={browser:{execute:async()=>active,$:(selector)=>({click:async()=>{
  const index=Number(/\((\d)\)$/.exec(selector)[1])-1;
  clicks.push(index);active=index;
 }})},waitForStep:async(check)=>{assert.equal(await check(),true);}};
 const restore=await prepareWaitTerminalView(controls);
 assert.equal(active,2);
 await restore();
 assert.deepEqual(clicks,[2,1]);
 active=2;
 await (await prepareWaitTerminalView(controls))();
 assert.deepEqual(clicks,[2,1]);
});
test('增高隔离窗口后读取实际高度，并按原矩形恢复',async()=>{
 const {prepareWaitWindow}=await import('./g2-wait-probe.mjs');
 const original={x:-42,y:30,width:1014,height:720};
 let rect={...original};const writes=[];
 const browser={getWindowRect:async()=>({...rect}),setWindowRect:async(x,y,width,height)=>{
  writes.push({x,y,width,height});rect={x,y,width,height:Math.min(height,890)};
 }};
 const layout=await prepareWaitWindow(browser);
 assert.deepEqual(layout.evidence,{before_height:720,probe_height:890});
 assert.deepEqual(writes,[{...original,height:960}]);
 await layout.restore();
 assert.deepEqual(rect,original);
 assert.deepEqual(writes.at(-1),original);
});
test('已有足够高度和不支持矩形命令的驱动沿用原布局',async()=>{
 const {prepareWaitWindow}=await import('./g2-wait-probe.mjs');
 for(const rect of [null,{x:10,y:20,width:1200,height:1010}]){
  const browser={getWindowRect:async()=>rect,setWindowRect:async()=>{assert.fail('unexpected resize');}};
  const layout=await prepareWaitWindow(browser);
  assert.deepEqual(layout.evidence,rect?{before_height:1010,probe_height:1010}:null);
  await layout.restore();
 }
});
test('矩形变更报告失败时仍复原本窗口，且不继续该次准备',async()=>{
 const {prepareWaitWindow}=await import('./g2-wait-probe.mjs');
 const original={x:10,y:20,width:1000,height:740};
 let rect=original;let writes=0;
 const browser={getWindowRect:async()=>rect,setWindowRect:async(x,y,width,height)=>{
  rect={x,y,width,height};if(++writes===1)throw Error('private webdriver detail');
 }};
 await assert.rejects(prepareWaitWindow(browser),{message:'g2_wait_window_unproven'});
 assert.equal(writes,2);
 assert.deepEqual(rect,original);
});
test('窗口恢复的回读发现尺寸不一致就明确失败',async()=>{
 const {prepareWaitWindow}=await import('./g2-wait-probe.mjs');
 let height=700;
 const browser={getWindowRect:async()=>({x:0,y:0,width:1000,height}),setWindowRect:async(_x,_y,_w,next)=>{
  height=next===700?701:next;
 }};
 const layout=await prepareWaitWindow(browser);
 await assert.rejects(layout.restore(),{message:'g2_wait_window_restore_unproven'});
});
test('原始 nonce 只记录提示形状，不声称独立提示真值',async()=>{
 const result=await measureWaitProbe(common);
 assert.equal(result.status,'prompt_read_only');assert.equal(result.prompt_truth_ms,null);assert.equal(result.prompt_shape_ms,120);
});

test('焦点变化之后再读观察检查点，取消结算不写入冻结真值',async()=>{
 const events=[];
 const result=await measureWaitProbe({...common,
  challenge:async (id,shape)=>{events.push(['focus',id,shape]);return {second_ms:150,restored_ms:160};},
  checkpoint:async (bound)=>{events.push(['read',bound]);return null;},
  cancel:async (id)=>{events.push(['cancel',id]);return {write_ms:170,response_ms:180};},
  clear:()=>events.push(['clear']),
 });
 assert.deepEqual(events,[['focus','control-1',120],['read',160],['cancel','control-1'],['clear']]);
 assert.deepEqual(result,{status:'focus_transition_observed',prompt_truth_ms:null,prompt_shape_ms:120,
  interaction:{second_ms:150,restored_ms:160},cancellation:{write_ms:170,response_ms:180}});
});

test('焦点变化缺证时不尝试取消',async()=>{
 const result=await measureWaitProbe({...common,challenge:async()=>null,cancel:async()=>assert.fail('unexpected cancel')});
 assert.equal(result.status,'interaction_unproven');
 assert.equal(result.prompt_truth_ms,null);
});

test('停住的工具回复在写域取得后放行，整个时序在原域交还时封口',async()=>{
 const events=[];
 const result=await measureWaitProbe({...common,
  submit:async()=>events.push('submit'),
  releaseTool:async(id)=>{events.push(['release',id]);return {lease_ready_ms:85,tool_released_ms:90};},
  waitReceipt:async()=>{events.push('receipt');return receipt;},
  challenge:async()=>({second_ms:150,restored_ms:160}),
  cancel:async()=>({write_ms:170,response_ms:180}),
  finishTool:async()=>{events.push('finish');return 190;},clear:()=>events.push('clear'),
 });
 assert.deepEqual(events,['submit',['release','control-1'],'receipt','finish','clear']);
 assert.deepEqual(result.tool_window,{lease_ready_ms:85,tool_released_ms:90,tool_sent_ms:100,lease_finished_ms:190});
 assert.equal(result.prompt_truth_ms,null);
});

test('提前发送的回复和未封口的写域都不能形成完整工具窗口',async()=>{
 const active={releaseTool:async()=>({lease_ready_ms:85,tool_released_ms:90}),challenge:async()=>({second_ms:150,restored_ms:160})};
 for(const variant of [
  {waitReceipt:async()=>({...receipt,truth_ms:89}),finishTool:async()=>190,status:'receipt_unproven'},
  {finishTool:async()=>null,status:'tool_window_unproven'},
  {finishTool:async()=>159,status:'tool_window_unproven'},
  {releaseTool:async()=>null,finishTool:async()=>190,status:'tool_release_unproven'},
 ]){
  const result=await measureWaitProbe({...common,...active,...variant});
  assert.equal(result.status,variant.status);
  assert.equal(result.tool_window,undefined);
  assert.equal(result.prompt_truth_ms,null);
 }
});
test('未就绪或权限模式未证时不签票不输入',async()=>{
 let typed=0,armed=0;for(const patch of [{ready:async()=>false},{kind:'permission',permissionReady:async()=>false}]){
  const result=await measureWaitProbe({...common,...patch,arm:()=>{armed++;return 'control-1';},type:async()=>{typed++;}});assert.equal(result.status,'not_ready');
 }assert.equal(typed,0);assert.equal(armed,0);
});
test('没有 nonce 提示或精确身份变化时不产生形状事实',async()=>{
 for(const patch of [{prompt:async()=>false},{verify:(()=>{let n=0;return async()=>++n<4;})()}]){
  const result=await measureWaitProbe({...common,...patch});assert.equal(result.prompt_shape_ms,undefined);
 }
});
test('错误回执不能当作提示且清理仍执行',async()=>{
 let cleared=0;const result=await measureWaitProbe({...common,waitReceipt:async()=>({...receipt,id:'control-other'}),clear:()=>{cleared++;}});
 assert.equal(result.status,'receipt_unproven');assert.equal(cleared,1);
});
test('早期拒绝后清票失败必须覆盖原状态并停止',async()=>{
 const result=await measureWaitProbe({...common,waitReceipt:async()=>null,clear:()=>{throw new Error('private');}});
 assert.equal(result.status,'cleanup_failed');
});
test('提示先决场景要求八实例及 fixture 控制面',async()=>{
 const {ALL_SCENARIOS,resolveSetupScenarios}=await import('../../../scripts/dev-verify.mjs');const {SCENARIOS}=await import('./registry.mjs');
 assert.ok(ALL_SCENARIOS.includes('g2-wait-probe'));assert.ok(SCENARIOS.has('g2-wait-probe'));assert.deepEqual(resolveSetupScenarios(['g2-wait-probe']),['boot','gateway','g2-setup']);
});
test('提示探针实际取得 fixture 控制面',async()=>{
 const {scenarioUsesFixtureControl}=await import('../../../scripts/dev-verify.mjs');
 assert.equal(scenarioUsesFixtureControl('g2-wait-probe'),true);assert.equal(scenarioUsesFixtureControl('boot'),false);
});
test('形状证明后清理失败保留形状时点，不变成提示真值',async()=>{
 const result=await measureWaitProbe({...common,clear:()=>{throw new Error('private');}});
 assert.equal(result.status,'cleanup_failed');assert.equal(result.prompt_truth_ms,null);assert.equal(result.prompt_shape_ms,120);
 const {createG2PaneGuard}=await import('./g2-pane-guard.mjs');const {runGuardedWaitProbe}=await import('./g2-wait-probe.mjs');
 const guard=createG2PaneGuard(),identity={pane_id:'p',agent_id:'kimi-code',generation:'1:2',session_id:'s'};
 const guarded=await runGuardedWaitProbe({guard,identity,verify:async()=>true,ready:async()=>true,noRequests:async()=>true,run:async(keys)=>{await keys.beforeKey();return result;}});
 assert.equal(guarded.lease_released,false);assert.equal(guard.available('p'),false);
});

test('pane guard wait: response_unproven remains excluded despite empty composer',async()=>{
 const {createG2PaneGuard}=await import('./g2-pane-guard.mjs');const {runGuardedWaitProbe}=await import('./g2-wait-probe.mjs');
 const identity={pane_id:'pane',agent_id:'kimi-code',session_id:'session',generation:'1:2'};const guard=createG2PaneGuard();
 const result=await runGuardedWaitProbe({guard,identity,verify:async()=>true,ready:async()=>true,noRequests:async()=>true,
  run:async(keys)=>{await keys.beforeKey();await keys.beforeKey();return {status:'response_unproven',prompt_truth_ms:120};}});
 assert.equal(result.lease_released,false);assert.equal(guard.available('pane'),false);
 await assert.rejects(runGuardedWaitProbe({guard,identity,verify:async()=>true,ready:async()=>true,noRequests:async()=>true,run:async(keys)=>keys.beforeKey()}));
});
test('pane guard wait: stale lease or identity cannot dispatch Escape',async()=>{
 const {createG2PaneGuard}=await import('./g2-pane-guard.mjs');const {runGuardedWaitProbe}=await import('./g2-wait-probe.mjs');
 const identity={pane_id:'pane',agent_id:'kimi-code',session_id:'session',generation:'1:2'};const guard=createG2PaneGuard();let valid=true,keys=0;
 await assert.rejects(runGuardedWaitProbe({guard,identity,verify:async()=>valid,ready:async()=>true,noRequests:async()=>true,
  run:async(write)=>{await write.beforeKey();keys++;valid=false;await write.beforeKey();keys++;}}));
 assert.equal(keys,1);assert.equal(guard.available('pane'),false);
});

test('pane guard wait: failed acquisition leaves own control cleanup scoped',async()=>{
 const {discardOwnedControls}=await import('./g2-control-scope.mjs');const removed=[];
 const result=await measureWaitProbe({...common,type:async()=>{throw new Error('stale');},clear:()=>discardOwnedControls({discardControl:(id)=>{removed.push(id);return true;}},['control-1'])});
 assert.equal(result.status,'probe_failed');assert.deepEqual(removed,['control-1']);
});
test('pane guard wait: changed session metadata fails old lease before Escape',async()=>{
 const {createG2PaneGuard}=await import('./g2-pane-guard.mjs');const {runGuardedWaitProbe}=await import('./g2-wait-probe.mjs');
 const identity={pane_id:'pane',agent_id:'kimi-code',session_id:'session',generation:'1:2'};const observed={...identity};const guard=createG2PaneGuard();let writes=0;
 await assert.rejects(runGuardedWaitProbe({guard,identity,verify:async()=>observed.session_id===identity.session_id,ready:async()=>true,noRequests:async()=>true,
  run:async(keys)=>{await keys.beforeKey();writes++;observed.session_id='new-session';await keys.beforeKey();writes++;}}));
 assert.equal(writes,1);assert.equal(guard.available('pane'),false);
});

test('fresh screen checkpoint does not claim cancellation or release the pane',async()=>{
 const sample={raw_wait:true,screen_waiting_input:'waiting_input',screen_capture_lower_bound_ms:122,observed_by_ms:130,epoch:'e',revision:'7'};
 const result=await measureWaitProbe({...common,checkpoint:async(truth)=>{assert.equal(truth,120);return sample;}});
 assert.equal(result.status,'prompt_read_only');assert.deepEqual(result.screen_shape_checkpoint,sample);assert.equal(result.screen_checkpoint,undefined);
 const {createG2PaneGuard}=await import('./g2-pane-guard.mjs');const {runGuardedWaitProbe}=await import('./g2-wait-probe.mjs');
 const guard=createG2PaneGuard(),identity={pane_id:'p',agent_id:'kimi-code',generation:'1:2',session_id:'s'};
 const guarded=await runGuardedWaitProbe({guard,identity,verify:async()=>true,ready:async()=>true,noRequests:async()=>true,run:async(keys)=>{await keys.beforeKey();return result;}});
 assert.equal(guarded.lease_released,false);assert.equal(guard.available('p'),false);
});

test('existing Escape and response callbacks cannot turn read-only prompt into cancellation',async()=>{
 const calls=[];let cleans=0;
 const result=await measureWaitProbe({...common,beginResponse:()=>calls.push('begin'),escape:async()=>calls.push('escape'),waitResponse:async()=>calls.push('response'),responseCurrent:()=>calls.push('current'),clear:()=>cleans++});
 assert.equal(result.status,'prompt_read_only');assert.equal(result.response_truth_ms,undefined);assert.equal(result.escape_settled_ms,undefined);assert.deepEqual(calls,[]);assert.equal(cleans,1);
 const {createG2PaneGuard}=await import('./g2-pane-guard.mjs');const {runGuardedWaitProbe}=await import('./g2-wait-probe.mjs');
 const identity={pane_id:'p',agent_id:'kimi-code',session_id:'s',generation:'1:2'},guard=createG2PaneGuard();
 const guarded=await runGuardedWaitProbe({guard,identity,verify:async()=>true,ready:async()=>true,noRequests:async()=>true,run:async(keys)=>{await keys.beforeKey();return result;}});
 assert.equal(guarded.lease_released,false);
});
test('伪造完成状态不能解除 pane 封存',async()=>{
 const {createG2PaneGuard}=await import('./g2-pane-guard.mjs');const {runGuardedWaitProbe}=await import('./g2-wait-probe.mjs');
 const identity={pane_id:'p',agent_id:'kimi-code',session_id:'s',generation:'1:2'},guard=createG2PaneGuard();
 const guarded=await runGuardedWaitProbe({guard,identity,verify:async()=>true,ready:async()=>true,noRequests:async()=>true,run:async(keys)=>{await keys.beforeKey();return {status:'cancel_response_confirmed'};}});
 assert.equal(guarded.lease_released,false);
});

test('same-ticket schema rejection and missing receipt are separately recorded without touching prompt',async()=>{
 let prompts=0;
 const rejected=await measureWaitProbe({...common,waitReceipt:async()=>({...receipt,outcome:'schema_rejected'}),prompt:async()=>{prompts++;return true;}});
 assert.equal(rejected.status,'receipt_schema_rejected');assert.equal(rejected.prompt_truth_ms,null);
 const missing=await measureWaitProbe({...common,waitReceipt:async()=>null,prompt:async()=>{prompts++;return true;}});
 assert.equal(missing.status,'receipt_missing');assert.equal(missing.prompt_truth_ms,null);assert.equal(prompts,0);
 const wrong=await measureWaitProbe({...common,waitReceipt:async()=>({...receipt,id:'control-2',outcome:'schema_rejected'})});
 assert.equal(wrong.status,'receipt_unproven');
});
test('schema 拒因仅接收闭集，不接收原始关键字或请求内容',async()=>{
 let prompts=0;
 for(const [reason,expected] of [['keyword_schema','keyword_schema'],['definitions_duplicate','definitions_duplicate'],['private_schema_name',undefined],['toString',undefined]]) {
  const result=await measureWaitProbe({...common,waitReceipt:async()=>({...receipt,outcome:'schema_rejected',schema_reason:reason}),prompt:async()=>{prompts++;return true;}});
  assert.equal(result.status,'receipt_schema_rejected');assert.equal(result.schema_reason,expected);assert.ok(!JSON.stringify(result).includes('private_schema_name'));
 }
 assert.equal(prompts,0);
});
test('同票成功 metadata 原样保留，不把它当提示或取消成功',async()=>{
 const sent={...receipt,schema_dialect:'draft7_root'};
 const noPrompt=await measureWaitProbe({...common,waitReceipt:async()=>sent,prompt:async()=>false});
 assert.equal(noPrompt.status,'prompt_unproven');assert.equal(noPrompt.prompt_truth_ms,null);assert.equal(noPrompt.schema_dialect,'draft7_root');
 const noResponse=await measureWaitProbe({...common,waitReceipt:async()=>sent});
 assert.equal(noResponse.status,'prompt_read_only');assert.equal(noResponse.schema_dialect,'draft7_root');
 const cleanup=await measureWaitProbe({...common,waitReceipt:async()=>sent,clear:()=>{throw Error('secret');}});
 assert.equal(cleanup.status,'cleanup_failed');assert.equal(cleanup.schema_dialect,'draft7_root');
 for(const bad of [{...sent,id:'control-2'},{...sent,protocol:'responses'},{...sent,outcome:'schema_rejected'},{...sent,schema_dialect:'private-value'}]) {
  const result=await measureWaitProbe({...common,waitReceipt:async()=>bad});
  assert.equal(Object.hasOwn(result,'schema_dialect'),false);assert.ok(!JSON.stringify(result).includes('private-value'));
 }
});
test('真实同票已送工具但提示缺证时只记闭集诊断', async () => {
  const measure = (reason) => measureWaitProbe({
    ...common, prompt: async () => false, promptReason: () => reason,
  });
  const denied = await measure('caret_unproven');
  assert.equal(denied.status, 'prompt_unproven');
  assert.equal(denied.prompt_reason, 'caret_unproven');
  const scrubbed = await measure('arbitrary raw output');
  assert.equal(scrubbed.prompt_reason, undefined);
});
test('闭集终端几何只记录该帧尺寸，不补造提示真值', async()=>{
 const waiting=await measureWaitProbe({...common,prompt:async()=>false,promptReason:()=> 'hidden_bottom_missing',promptGeometry:()=>({rows:24,cols:96})});
 assert.equal(waiting.prompt_truth_ms,null);
 assert.equal(waiting.prompt_reason,'hidden_bottom_missing');
 assert.deepEqual(waiting.prompt_geometry,{rows:24,cols:96});
 const invalid=await measureWaitProbe({...common,promptGeometry:()=>({rows:65536,cols:24,text:'private'})});
 assert.equal(invalid.prompt_geometry,undefined);
});

test('提示的隐藏光标证据只在独立提示成立后保留', async () => {
  const provided = { ...common, promptReason: () => 'matched_hidden_panel' };
  const proved = await measureWaitProbe(provided);
  assert.equal(proved.prompt_focus, 'hidden_panel');
  assert.equal(proved.status, 'prompt_read_only');
  assert.equal(proved.prompt_truth_ms, null);
  assert.equal(proved.prompt_shape_ms, 120);
  const mismatch = await measureWaitProbe({ ...provided, prompt: async () => false });
  assert.equal(mismatch.prompt_focus, undefined);
});
test('隐藏面板的同源观测只标形状，不写入正式 prompt 真值字段',async()=>{
 const sample={raw_wait:true,screen_waiting_input:'waiting_input',screen_capture_lower_bound_ms:122,observed_by_ms:130,epoch:'e',revision:'7'};
 const result=await measureWaitProbe({...common,promptReason:()=> 'matched_hidden_panel',checkpoint:async()=>sample});
 assert.equal(result.status,'prompt_read_only');assert.equal(result.prompt_truth_ms,null);assert.equal(result.prompt_shape_ms,120);
 assert.deepEqual(result.screen_shape_checkpoint,sample);assert.equal(result.screen_checkpoint,undefined);
});
test('只读 recorder 拒绝旧取消状态、正式真值与自由字段，并接受闭集形状',async()=>{
 const {mkdtempSync,readFileSync,rmSync}=await import('node:fs');const {tmpdir}=await import('node:os');const {join}=await import('node:path');
 const {createWaitRecorder}=await import('./g2-wait-probe.mjs');const dir=mkdtempSync(join(tmpdir(),'kaya-wait-shape-'));
 try {
  const path=join(dir,'rows.jsonl'),record=createWaitRecorder(path);
  const base={agent_id:'kimi-code',version:'2.8.1',scenario:'input-wait',status:'prompt_read_only',prompt_truth_ms:null,prompt_shape_ms:120};
  record(base);record({...base,prompt_focus:'hidden_panel',screen_shape_checkpoint:{raw_wait:true,screen_waiting_input:'waiting_input',screen_capture_lower_bound_ms:121,observed_by_ms:122,epoch:'e',revision:'1'}});
  for(const bad of [{...base,status:'cancel_response_confirmed'},{...base,prompt_truth_ms:120},{...base,private_field:'secret'},{...base,screen_shape_checkpoint:{raw_wait:true,screen_waiting_input:'waiting_input',screen_capture_lower_bound_ms:119,observed_by_ms:122,epoch:'e',revision:'1'}}])assert.throws(()=>record(bad),/g2_record_invalid/);
  const text=readFileSync(path,'utf8');assert.equal(text.trim().split('\n').length,3);assert.ok(!text.includes('secret'));
 }finally{rmSync(dir,{recursive:true,force:true});}
});
