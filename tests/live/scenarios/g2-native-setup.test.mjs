import {test} from 'node:test';import assert from 'node:assert/strict';
import {nativeSetupInstallVerdict,nativeSetupInstanceVerdict} from './g2-native-setup.mjs';
const home='/isolated/home';
const install={agent:'kimi-code',version:'2.8.1',location:`${home}/.kimi-code/config.toml`,compatibility:'experimental',state:'not_enabled',channel:'true',busy:'false',target:'target-1',revision:'0',button_present:true,enabled:true};
test('安装只接受隔离路径、精确版本、当前可启用目标，已安装可安全重试',()=>{
 assert.equal(nativeSetupInstallVerdict(install,home),'enable');
 assert.equal(nativeSetupInstallVerdict({...install,state:'installed',enabled:false},home),'installed');
 for(const bad of [{...install,location:'/Users/real/.kimi-code/config.toml'}, {...install,version:'2.4.1'}, {...install,compatibility:'historical_target'}, {...install,state:'conflict'}, {...install,channel:'false'}, {...install,target:''},{...install,enabled:false}]) assert.equal(nativeSetupInstallVerdict(bad,home),null);
});
test('原生计数只接受同 pane/generation 且真实 native observed，不由 screen 推导',()=>{
 const expected={pane_id:'pane',agent_id:'kimi-code',generation:'1:2',session_id:'session'};
 const row={pane:'pane',agent:'kimi-code',generation:'1:2',native:'observed',source:'native_hook',compatibility:'stable',scope:'needs_reconcile'};
 assert.deepEqual(nativeSetupInstanceVerdict(expected,[row]),{native:'observed',source:'native_hook',compatibility:'stable',scope:'needs_reconcile'});
 assert.deepEqual(nativeSetupInstanceVerdict(expected,[{...row,native:'missing',source:'none'}]),{native:'missing',source:'none',compatibility:'unknown',scope:'unknown'});
 assert.equal(nativeSetupInstanceVerdict(expected,[{...row,pane:'other'}]),null);
 assert.equal(nativeSetupInstanceVerdict(expected,[row,row]),null);
 assert.equal(nativeSetupInstanceVerdict(expected,[row,{...row,generation:'4:4'}]),null);
 assert.equal(nativeSetupInstanceVerdict(expected,[{...row,generation:'1:3'}]),null);
 assert.equal(nativeSetupInstanceVerdict(expected,[{...row,native:'screen'}]),null);
 assert.equal(nativeSetupInstanceVerdict(expected,[{...row,source:'screen'}]),null);
});

test('独立场景只以 boot/gateway 为前置并禁止与其他场景混排',async()=>{
 const {ALL_SCENARIOS,resolveSetupScenarios,resolveRequestedScenarios}=await import('../../../scripts/dev-verify.mjs');
 const {SCENARIOS}=await import('./registry.mjs');const {createG2RunContext}=await import('./g2-pane-guard.mjs');
 assert.ok(ALL_SCENARIOS.includes('g2-native-setup'));assert.ok(SCENARIOS.has('g2-native-setup'));
 assert.deepEqual(resolveSetupScenarios(['g2-native-setup']),['boot','gateway']);
 assert.throws(()=>resolveRequestedScenarios({allAgents:false,scenarios:['g2-native-setup','g2-setup']}),/native_setup_standalone/);
 const guard=createG2RunContext();assert.equal(guard.allows('g2-native-setup'),true);
 guard.forScenario('g2-native-setup').g2PaneGuard.acquire({pane_id:'p',agent_id:'codex',session_id:'s',generation:'1:2'});
 assert.equal(guard.allows('g2-native-setup'),false);
});
test('隔离身份不成立直接零 UI 动作',async()=>{
 const {runG2NativeSetup}=await import('./g2-native-setup.mjs');const {ui,running}=await import('../webdriver-page.mjs');
 const old=running.list;let calls=0;running.list=async()=>{calls++;return [];};
 try {const result=await runG2NativeSetup({runId:'abcdef123456',runHome:'/ordinary',g2PaneGuard:{counts:()=>({excluded:0})},nativeSetupScopeSafe:()=>false});assert.equal(result.reason,'isolation_unproven');assert.equal(calls,0);}
 finally{running.list=old;}
});

test('真实 UI 安装执行器复核隔离/目标，失败或 scope 漂移时零点击',async()=>{
 const {performNativeInstall}=await import('./g2-native-setup.mjs');const good=install, rec=()=>({agent:'kimi-code',install:'not_attempted',declared:null});
 let clicks=0,reads=0;const ops={scopeSafe:()=>true,beforeEnable:()=>{},read:async()=>{reads++;return good;},enable:async()=>clicks++,waitInstalled:async()=>{},declared:async()=>({start:'unverified'})};
 let result=await performNativeInstall(rec(),home,{...ops,scopeSafe:()=>false});assert.equal(result,'isolation_unproven');assert.equal(clicks,0);
 reads=0;result=await performNativeInstall(rec(),home,{...ops,read:async()=>++reads===1?good:{...good,target:'changed'}});assert.equal(result,'target_changed');assert.equal(clicks,0);
 reads=0;result=await performNativeInstall(rec(),home,{...ops,read:async()=>++reads<3?good:{...good,state:'installed',enabled:false}});assert.equal(result,null);assert.equal(clicks,1);
 reads=0;result=await performNativeInstall(rec(),home,{...ops,read:async()=>({...good,state:'installed',enabled:false})});assert.equal(result,null);assert.equal(clicks,1);
 await assert.rejects(performNativeInstall(rec(),home,{...ops,beforeEnable:()=>{throw new Error('journal failed');}}));assert.equal(clicks,1);
});

test('同 pane 的 feed 身份必须唯一且前后 session 不变',async()=>{
 const {sameNativeFeedIdentity}=await import('./g2-native-setup.mjs');
 const row={pane_id:'p',agent_id:'kimi-code',generation:'1:2',session_id:'s'},frame={initialized:true,gap:false,instances:[row]};
 assert.equal(sameNativeFeedIdentity(frame,row),true);
 for(const bad of [{...frame,gap:true},{...frame,initialized:false},{...frame,instances:[row,{...row,generation:'2:2'}]},{...frame,instances:[{...row,session_id:'other'}]},{...frame,instances:[]}])assert.equal(sameNativeFeedIdentity(bad,row),false);
});

test('provider 或绑定后留在设置页时先关闭，再继续下一家绑定',async()=>{
 const module=await import('./g2-native-setup.mjs');
 assert.equal(typeof module.prepareNativeSetup,'function');
 const stages=[],calls=[];let settingsOpen=false;
 const mark=(stage,agent)=>stages.push({stage,agent});
 const close=async()=>{calls.push('close');settingsOpen=false;};
 const bind=(agent)=>async()=>{calls.push(agent);if(settingsOpen)throw new Error('settings_still_open');settingsOpen=true;};
 await module.prepareNativeSetup(mark,{login:async()=>calls.push('login'),provider:async()=>{calls.push('provider');settingsOpen=true;},close,
  bindings:[['kimi-code',bind('kimi-code')],['codex',bind('codex')],['claude-code',bind('claude-code')],['opencode',bind('opencode')]],
  openAgents:async()=>{calls.push('open-agents');assert.equal(settingsOpen,false);}});
 assert.deepEqual(calls,['login','close','provider','close','kimi-code','close','codex','close','claude-code','close','opencode','close','open-agents']);
 assert.deepEqual(stages.filter(s=>s.stage==='binding').map(s=>s.agent),['kimi-code','codex','claude-code','opencode']);
});

test('阶段异常只归入固定类别，不输出原始错误',async()=>{
 const module=await import('./g2-native-setup.mjs');assert.equal(typeof module.nativeSetupErrorKind,'function');
 assert.equal(module.nativeSetupErrorKind(new Error('wait_for_timeout:settings-btn')),'timeout');
 assert.equal(module.nativeSetupErrorKind(Object.assign(new Error('secret body'),{name:'AbortError'})),'aborted');
 assert.equal(module.nativeSetupErrorKind(new TypeError('secret body')),'type_error');
 assert.equal(module.nativeSetupErrorKind(new Error('private token')),'other');
});

test('provider 完成时已中止则不再关闭或绑定',async()=>{
 const {prepareNativeSetup}=await import('./g2-native-setup.mjs');const controller=new AbortController(),calls=[];
 await assert.rejects(prepareNativeSetup(()=>{}, {signal:controller.signal,login:async()=>calls.push('login'),close:async()=>calls.push('close'),
  provider:async()=>{calls.push('provider');controller.abort();},bindings:[['codex',async()=>calls.push('bind')]],openAgents:async()=>calls.push('open')}),{name:'AbortError'});
 assert.deepEqual(calls,['login','close','provider']);
});
test('记录安装意图后若被中止不得发起点击',async()=>{
 const {performNativeInstall}=await import('./g2-native-setup.mjs');const controller=new AbortController();let clicks=0;
 await assert.rejects(performNativeInstall({agent:'kimi-code',install:'not_attempted',declared:null},home,{
  signal:controller.signal,scopeSafe:()=>true,read:async()=>install,beforeEnable:()=>controller.abort(),
  enable:async()=>{clicks++;},waitInstalled:async()=>{},declared:async()=>({start:'unverified'}),
 }),{name:'AbortError'});assert.equal(clicks,0);
});

test('绑定失败保留精确闭集阶段且不进入后续家',async()=>{
 const {prepareNativeSetup,nativeSetupErrorKind}=await import('./g2-native-setup.mjs');let last=null,calls=[];
 await assert.rejects(prepareNativeSetup((stage,agent)=>{last={stage,agent};},{login:async()=>{},provider:async()=>{},close:async()=>{},
  bindings:[['kimi-code',async()=>calls.push('kimi')],['codex',async()=>{throw new Error('private body');}],['claude-code',async()=>calls.push('claude')]],openAgents:async()=>calls.push('open')}));
 assert.deepEqual(last,{stage:'binding',agent:'codex'});assert.deepEqual(calls,['kimi']);
 const hostile=Object.defineProperty({},'name',{get(){throw new Error('private');}});
 assert.equal(nativeSetupErrorKind(hostile),'other');
});

test('安装阶段码按 UI 操作顺序落在明确步骤',async()=>{
 const {performNativeInstall}=await import('./g2-native-setup.mjs');const stages=[];let reads=0;
 const result=await performNativeInstall({agent:'kimi-code',install:'not_attempted',declared:null},home,{
  mark:(stage,agent)=>stages.push([stage,agent]),scopeSafe:()=>true,read:async()=>++reads<3?install:{...install,state:'installed',enabled:false},
  beforeEnable:()=>{},enable:async()=>{},waitInstalled:async()=>{},declared:async()=>({start:'unverified'}),
 });
 assert.equal(result,null);assert.deepEqual(stages.map(([stage])=>stage),['install_preflight','install_initial_read','install_target_recheck','install_enable','install_wait','install_readback','install_capability']);
});

test('真实运行入口将读取异常写成闭集阶段而不保留错误正文',async()=>{
 const {runG2NativeSetup}=await import('./g2-native-setup.mjs');const {running}=await import('../webdriver-page.mjs');const {readFileSync,mkdtempSync,rmSync}=await import('node:fs');const {tmpdir}=await import('node:os');const {join}=await import('node:path');
 const g2EvidenceDir=mkdtempSync(join(tmpdir(),'kaya-g2-native-'));
 const old=running.list;running.list=async()=>{throw new TypeError('private payload');};let output;
 try {
  output=await runG2NativeSetup({runId:'abcdef123456',runHome:'/isolated/home',g2EvidenceDir,g2PaneGuard:{counts:()=>({excluded:0})},nativeSetupScopeSafe:()=>true});
  assert.equal(output.reason,'setup_failed');assert.equal(output.stage,'running_precheck');assert.equal(output.stage_agent,'all');assert.equal(output.failure_kind,'type_error');
  const raw=readFileSync(output.evidence_file,'utf8');assert.ok(!raw.includes('private payload'));
  assert.ok(raw.includes('"event":"failure_context","stage":"running_precheck","agent":"all","kind":"type_error"'));
 }finally{running.list=old;rmSync(g2EvidenceDir,{recursive:true,force:true});}
});
test('版本检测超时归于 version_check，不把外部错误正文带入证据',async()=>{
 const {runG2NativeSetup}=await import('./g2-native-setup.mjs');const {running,ui}=await import('../webdriver-page.mjs');const {readFileSync,mkdtempSync,rmSync}=await import('node:fs');const {tmpdir}=await import('node:os');const {join}=await import('node:path');
 const g2EvidenceDir=mkdtempSync(join(tmpdir(),'kaya-g2-native-'));
 const oldList=running.list,oldWait=ui.waitForStep;running.list=async()=>[];ui.waitForStep=async()=>{throw new Error('wait_for_timeout:g2-native-versions');};let output;
 try {
  output=await runG2NativeSetup({runId:'abcdef123456',runHome:'/isolated/home',g2EvidenceDir,g2PaneGuard:{counts:()=>({excluded:0})},nativeSetupScopeSafe:()=>true});
  assert.equal(output.reason,'version_unproven');assert.equal(output.stage,'version_check');assert.equal(output.failure_kind,'timeout');
  assert.ok(!readFileSync(output.evidence_file,'utf8').includes('wait_for_timeout'));
 }finally{running.list=oldList;ui.waitForStep=oldWait;rmSync(g2EvidenceDir,{recursive:true,force:true});}
});


test('安装拒因闭集逐项独立且不会包含字段原文',async()=>{
 const {nativeSetupInstallDecision}=await import('./g2-native-setup.mjs');
 const cases=[
  [{...install,agent:'private-agent'},'agent_unknown'],
  [{...install,version:'private-version'},'version_mismatch'],
  [{...install,location:'/private/secret/config'},'location_mismatch'],
  [{...install,compatibility:'historical_target'},'compatibility_mismatch'],
  [{...install,channel:'false'},'channel_unavailable'],
  [{...install,busy:'true'},'busy'],
  [{...install,target:''},'target_invalid'],
  [{...install,revision:'not-u64'},'revision_invalid'],
  [{...install,revision:'18446744073709551616'},'revision_invalid'],
  [{...install,state:'conflict'},'install_state_unsupported'],
  [{...install,button_present:false,enabled:false},'enable_button_missing'],
  [{...install,button_present:true,enabled:false},'enable_disabled'],
 ];
 for(const [snapshot,reason] of cases){const decision=nativeSetupInstallDecision(snapshot,home);assert.equal(decision.action,null);assert.ok(decision.reasons.includes(reason),reason);assert.ok(!JSON.stringify(decision).includes('private'));}
 const multiple=nativeSetupInstallDecision({...install,version:null,location:null,channel:'false',busy:'true'},home);
 assert.deepEqual(multiple.reasons,['version_mismatch','location_mismatch','channel_unavailable','busy']);
 assert.deepEqual(nativeSetupInstallDecision(install,home),{action:'enable',reasons:[]});
 assert.deepEqual(nativeSetupInstallDecision({...install,state:'installed',button_present:false,enabled:false},home),{action:'installed',reasons:[]});
});

test('拒绝只记录闭集标签且从不点击安装',async()=>{
 const {performNativeInstall}=await import('./g2-native-setup.mjs');const record={agent:'kimi-code',install:'not_attempted',declared:null};let clicked=0,logged;
 const result=await performNativeInstall(record,home,{scopeSafe:()=>true,read:async()=>({...install,location:'/Users/private/config',channel:'false'}),
  onReject:(phase,reasons)=>{logged={phase,reasons};},beforeEnable:()=>{},enable:async()=>clicked++,waitInstalled:async()=>{},declared:async()=>null});
 assert.equal(result,'install_preflight');assert.equal(clicked,0);assert.deepEqual(logged,{phase:'preflight',reasons:['location_mismatch','channel_unavailable']});assert.deepEqual(record.install_rejections,logged.reasons);
 assert.ok(!JSON.stringify({record,logged}).includes('/Users/private'));
});

test('安装后的范围或目标换代分别留闭集拒因，不把原始字段写出',async()=>{
 const {performNativeInstall}=await import('./g2-native-setup.mjs');let reads=0,checks=0,logged;
 const record={agent:'kimi-code',install:'not_attempted',declared:null};
 const result=await performNativeInstall(record,home,{scopeSafe:()=>++checks<3,read:async()=>++reads<3?install:{...install,state:'installed',enabled:false,target:'other-target'},
  onReject:(phase,reasons)=>{logged={phase,reasons};},beforeEnable:()=>{},enable:async()=>{},waitInstalled:async()=>{},declared:async()=>null});
 assert.equal(result,'install_unproven');assert.deepEqual(logged,{phase:'readback',reasons:['scope_unproven','target_changed']});
 assert.ok(!JSON.stringify({record,logged}).includes('other-target'));
});
