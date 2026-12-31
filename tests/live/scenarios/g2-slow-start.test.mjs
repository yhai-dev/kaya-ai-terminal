import {test} from 'node:test';import assert from 'node:assert/strict';
import {isSlowGearProof,waitSlowGear,retireExact,measureShellNegative} from './g2-slow-start.mjs';
import {createG2PaneGuard} from './g2-pane-guard.mjs';
const id={pane_id:'p',session_id:'s',generation:'1:2',agent_id:'codex'};
const proof={mode:'slow',no_agent_rounds:31,in_progress:false,tick_age_ms:200,scan_seq:'31'};
const fakeOriginals=['kimi-code','codex','claude-code','opencode'].flatMap((agent_id)=>[0,1].map((i)=>({pane_id:agent_id+'-'+i,agent_id,generation:'g'+i,session_id:'s'+i})));
function readyRecord(record){record.setup(fakeOriginals,1);fakeOriginals.forEach((id,i)=>record.closed(id,i+2));record.teardown(10);}
test('仅最新且扫描未在途的真实慢档快照可证冷档',()=>{
 assert.equal(isSlowGearProof(proof),true);
 for(const x of [null,{...proof,mode:'fast'},{...proof,in_progress:true},{...proof,tick_age_ms:3001},{...proof,no_agent_rounds:29}])assert.equal(isSlowGearProof(x),false);
});
test('关原实例后须至少等待 60 秒且确认 workspace 空闲与慢档',async()=>{
 let now=0,probes=0;const result=await waitSlowGear({now:()=>now,sleep:async()=>{now+=10000;},gear:async()=>{probes++;return proof;},shell:async()=>({session_id:'s'}),notBefore:60000,timeoutMs:90000});
 assert.equal(result.ok,true);assert.equal(result.at_ms,60000);assert.ok(probes>0);
 const bad=await waitSlowGear({now:()=>100000,sleep:async()=>{},gear:async()=>proof,shell:async()=>null,notBefore:60000,timeoutMs:2,maxPolls:2});assert.equal(bad.ok,false);
});
test('关闭前及确认前均复核同一精确实例，换代时取消确认',async()=>{
 let verified=0,confirm=0,cancel=0;
 const ok=await retireExact({identity:id,check:async()=>++verified===1,open:async()=>true,confirm:async()=>{confirm++;},cancel:async()=>{cancel++;},gone:async()=>true});
 assert.equal(ok,false);assert.equal(confirm,0);assert.equal(cancel,1);
});
test('慢档清退不能获取此前封存 pane 的关窗租约',async()=>{
 const {retireGuarded}=await import('./g2-slow-start.mjs');
 const guard=createG2PaneGuard(),lease=guard.acquire(id);
 guard.exclude(lease,'restoration_unproven');
 let opens=0,confirms=0;
 const result=await retireGuarded({guard,identity:id,check:async()=>true,
  open:async()=>{opens++;return true;},checkScope:async()=>true,
  confirm:async()=>{confirms++;},cancel:async()=>{},gone:async()=>true});
 assert.equal(result,false);assert.equal(opens,0);assert.equal(confirms,0);
});
test('先激活精确目标再打开关闭按钮，激活后换代不会打开对话框',async()=>{
 const {retireGuarded}=await import('./g2-slow-start.mjs');
 const events=[];let reads=0;
 const ok=await retireGuarded({guard:createG2PaneGuard(),identity:id,
  check:async()=>{events.push('bind');return ++reads===1;},
  activate:async()=>{events.push('activate');return true;},
  open:async()=>{events.push('open');return true;},checkScope:async()=>true,
  confirm:async()=>{events.push('confirm');},cancel:async()=>{},gone:async()=>true});
 assert.equal(ok,false);assert.deepEqual(events,['bind','activate','bind']);
});
test('关闭确认以同一个应用对话框为凭据，换新对话框时不点击',async()=>{
 const {closeDialogAction}=await import('./g2-slow-start.mjs');
 const previous=globalThis.document;let id='4';const clicks=[];
 const button={tagName:'BUTTON',isConnected:true,disabled:false,click:()=>clicks.push('ok')};
 globalThis.document={querySelectorAll:()=>[{
  isConnected:true,getAttribute:(key)=>key==='role'?'alertdialog':id,
  querySelectorAll:(selector)=>selector.includes('confirm-dialog-ok')?[button]:[],
 }]};
 try {
  assert.equal(closeDialogAction(null,null),'4');
  id='5';assert.equal(closeDialogAction('4','ok'),false);assert.deepEqual(clicks,[]);
  assert.equal(closeDialogAction('5','ok'),true);assert.deepEqual(clicks,['ok']);
 } finally {if(previous===undefined)delete globalThis.document;else globalThis.document=previous;}
});
test('关窗的只读绑定可等待原实例恢复，身份换代不重试',async()=>{
 const {verifyOriginalBinding}=await import('./g2-slow-start.mjs');
 let reads=0,clock=0;
 const timing={now:()=>clock,sleep:async()=>{clock+=100;},timeoutMs:500,maxPolls:4};
 const recovered=await verifyOriginalBinding({...timing,sample:async()=>++reads===1?'instance_before_unavailable':'ready'});
 assert.deepEqual(recovered,{ok:true,reason:'ready'});assert.equal(reads,2);
 reads=0;
 const changed=await verifyOriginalBinding({...timing,sample:async()=>++reads===1?'binding_changed':'ready'});
 assert.deepEqual(changed,{ok:false,reason:'binding_changed'});assert.equal(reads,1);
});
test('关窗绑定读回的传输失败可复验，闸拒绝和未知错误立即停止',async()=>{
 const {verifyOriginalBinding}=await import('./g2-slow-start.mjs');
 let reads=0,clock=0;
 const timing={now:()=>clock,sleep:async()=>{clock+=100;},timeoutMs:500,maxPolls:4};
 const transport=new Error('read_only_failed');transport.probeStage='webdriver_return';
 const recovered=await verifyOriginalBinding({...timing,sample:async()=>{
  if(++reads===1)throw transport;
  return 'ready';
 }});
 assert.deepEqual(recovered,{ok:true,reason:'ready'});assert.equal(reads,2);
 for(const failure of ['gate_rejected','binding_changed',null,new Error('read_only_failed')]) {
  reads=0;
  const denied=await verifyOriginalBinding({...timing,sample:async()=>{
   if(++reads>1)return 'ready';
   if(failure instanceof Error)throw failure;
   return failure;
  }});
  assert.deepEqual(denied,{ok:false,reason:failure==='gate_rejected'||failure==='binding_changed'?failure:'probe_unavailable'});
  assert.equal(reads,1);
 }
});
test('确认前失去关窗租约时只取消原对话框，已清退 pane 也不能再写',async()=>{
 const {retireGuarded}=await import('./g2-slow-start.mjs');
 const guard=createG2PaneGuard();let confirm=0,cancel=0;
 const args={guard,identity:id,check:async()=>true,open:async()=>true,checkScope:async()=>true,
  confirm:async()=>{confirm++;},cancel:async()=>{cancel++;},gone:async()=>true};
 const result=await retireGuarded({...args,checkScope:async()=>{assert.equal(guard.available(id.pane_id),false);return false;}});
 assert.equal(result,false);assert.equal(confirm,0);assert.equal(cancel,1);
 const closedGuard=createG2PaneGuard();
 assert.equal(await retireGuarded({...args,guard:closedGuard}),true);assert.equal(confirm,1);
 assert.equal(guard.available(id.pane_id),false);
 assert.equal(closedGuard.available(id.pane_id),false);
});
test('缺少独立进程 truth 和扫描证明时旧投影反例保持未知',async()=>{
 const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
 const result=await measureShellNegative({id:'n1',instance:'i1',group,pane:'shell',shell:async()=>({session_id:'session'}),read:async()=>({epoch:'e',revision:'5',initialized:true,gap:false,instances:[]}),now:()=>100});
 assert.equal(result.attempt.observed,'unknown');assert.equal(result.certification,null);
});
test('菜单已发现后复核档位，未证慢档不点击、不伪造启动真值',async()=>{
 const {measureSlowPositive}=await import('./g2-slow-start.mjs');let clicks=0;let t=100;
 const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
 const args={id:'a',instance:'i',group,notBefore:0,now:()=>t,discover:async()=>async()=>{clicks++;},gear:async()=>({...proof,mode:'fast'}),shell:async()=>({session_id:'shell-s'}),pane:async()=>null,settlement:async()=>true,identity:async()=>null,read:async()=>null,sleep:async()=>{t=20000;}};
 const result=await measureSlowPositive(args);assert.equal(clicks,0);assert.equal(result.attempt.expected,'unknown');assert.equal(result.slow_verified,false);
});
test('慢档启动菜单在已展开时保持展开，且点击前同任务复核目标 tab 和按钮',async()=>{
 const {coldLaunchMenuAction}=await import('./g2-slow-start.mjs');
 let active='workspace',expanded=true,toggles=0,clicks=0;const previous=globalThis.document;
 const button={tagName:'BUTTON',isConnected:true,disabled:false,getAttribute:(key)=>key==='aria-expanded'?String(expanded):null,getClientRects:()=>[{}],click:()=>{toggles++;expanded=!expanded;}};
 const item={tagName:'BUTTON',isConnected:true,disabled:false,getAttribute:()=>null,getClientRects:()=>[{}],click:()=>{clicks++;}};
 const menu={isConnected:true,querySelectorAll:(selector)=>selector.includes('kimi-code')?[item]:[]};
 globalThis.document={querySelectorAll:(selector)=>{
  if(selector==='.tab-strip-tab--active')return [{getAttribute:()=>active}];
  if(selector.includes('tab-strip-new-menu'))return [button];
  if(selector.includes('role="menu"'))return expanded?[menu]:[];
  return [];
 }};
 try {
  assert.equal(coldLaunchMenuAction('workspace','kimi-code','open'),true);assert.equal(toggles,0);
  expanded=false;assert.equal(coldLaunchMenuAction('workspace','kimi-code','open'),true);assert.equal(toggles,1);
  assert.equal(coldLaunchMenuAction('workspace','kimi-code','ready'),true);assert.equal(clicks,0);
  active='next';assert.equal(coldLaunchMenuAction('workspace','kimi-code','launch'),false);assert.equal(clicks,0);
  active='workspace';assert.equal(coldLaunchMenuAction('workspace','codex','launch'),false);assert.equal(clicks,0);
  assert.equal(coldLaunchMenuAction('workspace','kimi-code','launch'),true);assert.equal(clicks,1);
 }finally{if(previous===undefined)delete globalThis.document;else globalThis.document=previous;}
});
test('点击前的慢档回执过期时只重读证明，更新同一 shell 与基线后点击一次',async()=>{
 const {measureSlowPositive}=await import('./g2-slow-start.mjs');
 const group={platform:'macos-arm64',agent:'kimi-code',version:'2.8.1',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
 let now=60000,gearReads=0,baselineReads=0,discoveries=0,clicks=0;
 const result=await measureSlowPositive({id:'sample',instance:'instance',group,notBefore:60000,workspaceSession:'owned-shell',now:()=>now,
  discover:async()=>{discoveries++;return async()=>{clicks++;};},gear:async()=>{now+=40;return ++gearReads===1?{...proof,tick_age_ms:2980}:proof;},
  read:async()=>({epoch:'e',revision:String(++baselineReads),gap:false,initialized:true,instances:[]}),shell:async()=>({session_id:'owned-shell'}),
  pane:async()=>null,settlement:async()=>false,identity:async()=>null,sleep:async()=>{now+=1000;},
 });
 assert.equal(discoveries,1);assert.equal(clicks,1);assert.equal(result.slow_verified,true);assert.equal(baselineReads,2);
});
test('菜单未取到和点击前 shell 换代分开诊断，均不发启动点击',async()=>{
 const {measureSlowPositive}=await import('./g2-slow-start.mjs');
 const group={platform:'macos-arm64',agent:'kimi-code',version:'2.8.1',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
 let clicks=0;const diagnostics=[];
 const args={id:'sample',instance:'instance',group,notBefore:0,workspaceSession:'owned-shell',now:()=>60000,
  read:async()=>({epoch:'e',revision:'1',gap:false,initialized:true,instances:[]}),shell:async()=>({session_id:'other-shell'}),gear:async()=>proof,
  pane:async()=>null,settlement:async()=>false,identity:async()=>null,sleep:async()=>{},onDiagnostic:(reason)=>diagnostics.push(reason),
 };
 const absent=await measureSlowPositive({...args,discover:async()=>{throw Error('launch_item_unavailable');}});
 assert.equal(absent.slow_verified,false);assert.equal(absent.attempt.expected,'unknown');
 const moved=await measureSlowPositive({...args,discover:async()=>async()=>{clicks++;}});
 assert.equal(moved.slow_verified,false);assert.equal(clicks,0);
 assert.deepEqual(diagnostics,['launch_item_unavailable','launch_shell_changed']);
});
test('只接受四个锁定版本的八个独立同项目 OS 实例和 session',async()=>{
 const {captureOriginals}=await import('./g2-slow-start.mjs');
 const versions={'kimi-code':'2.8.1',codex:'0.172.0','claude-code':'2.1.319',opencode:'1.19.5'};
 const agents=Object.keys(versions).flatMap((agentId)=>[0,1].map((i)=>({agentId,paneId:`${agentId}-${i}`})));
 const identity=async(p)=>({tab_id:p,agent_id:agents.find((a)=>a.paneId===p)?.agentId,generation:`os-${p}`});
 const feed={gap:false,initialized:true,instances:agents.map((a)=>({pane_id:a.paneId,agent_id:a.agentId,generation:`os-${a.paneId}`,session_id:`s-${a.paneId}`}))};
 const args={agents,versions,cwd:'/run/work',identity,read:async()=>feed,paneCwd:async()=>'/run/work',sessionReady:async()=>true,available:()=>true,bound:async()=>true};
 assert.equal((await captureOriginals(args)).length,8);
 assert.equal(await captureOriginals({...args,versions:{...versions,codex:'0.173.0'}}),null);
 assert.equal(await captureOriginals({...args,identity:async(p)=>({...await identity(p),generation:'same'})}),null);
 assert.equal(await captureOriginals({...args,read:async()=>({...feed,gap:true})}),null);
 assert.equal(await captureOriginals({...args,available:(pane)=>pane!=='opencode-1'}),null);
 assert.equal(await captureOriginals({...args,bound:async(id)=>id.pane_id!=='opencode-1'}),null);
});
test('慢档场景单独注册且必须先完成八实例冻结 setup',async()=>{
 const {ALL_SCENARIOS,resolveSetupScenarios}=await import('../../../scripts/dev-verify.mjs');const {SCENARIOS}=await import('./registry.mjs');
 assert.ok(ALL_SCENARIOS.includes('g2-slow-start'));assert.ok(SCENARIOS.has('g2-slow-start'));assert.deepEqual(resolveSetupScenarios(['g2-slow-start']),['boot','gateway','g2-setup']);
});
test('冷档证据记录要求逐次调度证明，未证明不能写入有效样本',async()=>{
 const {mkdtempSync,writeFileSync,readFileSync,rmSync}=await import('node:fs');const {join}=await import('node:path');const {tmpdir}=await import('node:os');const {createHash}=await import('node:crypto');const {createSlowRecorder}=await import('./g2-slow-start.mjs');
 const dir=mkdtempSync(join(tmpdir(),'g2-slow-')),contract=join(dir,'c'),path=join(dir,'out');writeFileSync(contract,'frozen');
 const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
 const row={attempt:{id:'a',instance:'i',group,expected:'present',observed:'present',truth_ms:60100,observed_ms:60200,safety:null},reason:'matched'};
 try{const record=createSlowRecorder({path,groups:[group],contracts:[{path:contract,sha256:createHash('sha256').update('frozen').digest('hex')}]});
  readyRecord(record);record.begin({id:'a',instance:'i',group},'menu_settlement_and_os_identity');
  assert.throws(()=>record(row,'menu_settlement_and_os_identity',false),/g2_record_invalid/);
  assert.throws(()=>record(row,'menu_settlement_and_os_identity',true),/g2_record_invalid/);
  row.attempt.observed='unknown';row.attempt.observed_ms=null;row.reason='source_freshness_unproven';record(row,'menu_settlement_and_os_identity',true);const saved=JSON.parse(readFileSync(path,'utf8').trim().split('\n').at(-1));assert.equal(saved.slow_verified,true);
 }finally{rmSync(dir,{recursive:true,force:true});}
});
test('确认点击发生异常时不得重放或误取消其他对话框',async()=>{
 let cancel=0,confirm=0;const ok=await retireExact({identity:id,check:async()=>true,open:async()=>true,checkScope:async()=>true,confirm:async()=>{confirm++;throw new Error('ambiguous');},cancel:async()=>{cancel++;},gone:async()=>false});
 assert.equal(ok,false);assert.equal(confirm,1);assert.equal(cancel,0);
});
test('慢档二次复核完成后点击，新 pane 的匹配 OS 世代才算发现',async()=>{
 const {measureSlowPositive}=await import('./g2-slow-start.mjs');let t=60000,clicks=0,reads=0;
 const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
 const result=await measureSlowPositive({id:'s1',instance:'i1',group,notBefore:60000,now:()=>t,discover:async()=>async()=>{clicks++;t=60100;},gear:async()=>proof,shell:async()=>({session_id:'shell'}),pane:async()=> 'new',settlement:async()=>true,identity:async()=>({tab_id:'new',agent_id:'codex',generation:'1:2'}),read:async()=>{if(++reads===1)return {epoch:'e',revision:'1',gap:false,initialized:true,instances:[]};t=60200;return {epoch:'e',revision:'4',gap:false,initialized:true,instances:[{pane_id:'new',agent_id:'codex',generation:'1:2',session_id:'new-s',activity:'unknown',anchored:true}]};},sleep:async()=>{}});
 assert.equal(clicks,1);assert.equal(result.slow_verified,true);assert.equal(result.attempt.truth_ms,60000);assert.equal(result.attempt.observed_ms,null);assert.equal(result.attempt.observed,'unknown');assert.equal(result.reason,'source_freshness_unproven');
});
test('隔离 watcher 运行身份未证时不得开始建 shell 或关闭原实例',async()=>{
 const {isIsolatedWatcherProof}=await import('./g2-slow-start.mjs');
 assert.equal(isIsolatedWatcherProof(null),false);assert.equal(isIsolatedWatcherProof({...proof,tick_age_ms:10001}),false);assert.equal(isIsolatedWatcherProof({...proof,mode:'fast',no_agent_rounds:29}),true);
});
test('隔离证明缺失时初始化零 UI 写入',async()=>{
 const {prepareIsolatedWorkspace}=await import('./g2-slow-start.mjs');let writes=0;
 const result=await prepareIsolatedWorkspace({probe:async()=>null,prepare:async()=>{writes++;return 'workspace';}});
 assert.equal(result,null);assert.equal(writes,0);
});
test('上游取消后慢档等待不再发起读取或启动',async()=>{
 const controller=new AbortController();controller.abort();let reads=0;
 const result=await waitSlowGear({now:()=>0,sleep:async()=>{},gear:async()=>{reads++;return proof;},shell:async()=>{reads++;return {session_id:'s'};},notBefore:0,signal:controller.signal});
 assert.equal(result.ok,false);assert.equal(reads,0);
});
test('慢档证明期间收到取消时绝不点击启动项',async()=>{
 const {measureSlowPositive}=await import('./g2-slow-start.mjs');const controller=new AbortController();let clicks=0;
 const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
 const result=await measureSlowPositive({id:'a',instance:'i',group,signal:controller.signal,notBefore:0,now:()=>100,discover:async()=>async()=>{clicks++;},gear:async()=>{controller.abort();return proof;},shell:async()=>({session_id:'s'}),pane:async()=>null,settlement:async()=>true,identity:async()=>null,read:async()=>null,sleep:async()=>{}});
 assert.equal(result.attempt.expected,'unknown');assert.equal(clicks,0);
});
test('启动只归因于唯一新增且当前激活的 pane',async()=>{
 const {newUniquePane}=await import('./g2-slow-start.mjs');const known=new Set(['old','shell']);
 assert.equal(newUniquePane(['old','shell','new'],known,'new'),'new');
 assert.equal(newUniquePane(['old','shell','new','other'],known,'new'),null);
 assert.equal(newUniquePane(['old','shell','new'],known,'old'),null);
});
test('确认对话框出现后被拆分，必须取消且不关闭整 tab',async()=>{
 let confirm=0,cancel=0;
 const ok=await retireExact({identity:id,check:async()=>true,open:async()=>({tab:'original'}),checkScope:async(_id,context)=>context.tab==='original'&&false,confirm:async()=>{confirm++;},cancel:async()=>{cancel++;},gone:async()=>true});
 assert.equal(ok,false);assert.equal(confirm,0);assert.equal(cancel,1);
});
test('新 workspace 必须是完整 pane 差集中唯一激活的新 tab 和同 session idle shell',async()=>{
 const {createWorkspaceShell}=await import('./g2-slow-start.mjs');let opened=false,writes=0;
 const before=['old1','old2'];const after=['old1','old2','new'];
 const args={list:async()=>opened?after:before,scope:async(p)=>p==='new'?{tab_id:'new-tab',pane_ids:['new']}:{tab_id:`tab-${p}`,pane_ids:[p]},active:async()=>opened?'new':'old1',open:async()=>{opened=true;},waitNew:async()=> 'new',shell:async()=>({session_id:'shell-session'}),cwd:async()=>'/run/work',target:'/run/work',input:async()=>{writes++;}};
 assert.equal(await createWorkspaceShell(args),'new');assert.equal(writes,0);
 opened=false;assert.equal(await createWorkspaceShell({...args,active:async()=> 'old1'}),null);assert.equal(writes,0);
 opened=false;assert.equal(await createWorkspaceShell({...args,cwd:async()=>'/wrong'}),null);assert.equal(writes,0);
 opened=false;assert.equal(await createWorkspaceShell({...args,scope:async(p)=>p==='new'?{tab_id:'tab-old1',pane_ids:['new']}:{tab_id:`tab-${p}`,pane_ids:[p]}}),null);
});
test('慢档诊断缺少真实扫描序号时不能用于 post-click 栅栏',()=>{
 assert.equal(isSlowGearProof({...proof,scan_seq:undefined}),false);
});
test('严格来源、点击后扫描栅栏及原 launch 回执都匹配时才输出冷档时延',async()=>{
 const {measureSlowPositive}=await import('./g2-slow-start.mjs');
 let now=60000,reads=0;const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
 const frame={epoch:'e',revision:'4',gap:false,initialized:true,instances:[{pane_id:'new',agent_id:'codex',generation:'1:2',session_id:'new-s',activity:'unknown',anchored:true}]};
 const result=await measureSlowPositive({id:'s1',instance:'i1',group,notBefore:60000,now:()=>now,discover:async()=>async()=>{now=60010;},gear:async()=>proof,shell:async()=>({session_id:'shell'}),pane:async()=> 'new',settlement:async()=>true,identity:async()=>({tab_id:'new',agent_id:'codex',generation:'1:2'}),read:async()=>{if(++reads===1)return {epoch:'e',revision:'1',gap:false,initialized:true,instances:[]};now=60020;return frame;},sleep:async()=>{},launchReceipt:async()=>({matched:true,attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'}),sourceProof:async()=>({baseline_epoch:'e',baseline_revision:'1',epoch:'e',revision:'4',scan_seq:'32',mode_at_scan:'slow'})});
 assert.equal(result.attempt.expected,'present');assert.equal(result.attempt.observed,'present');assert.ok(result.certification);
});
test('只有可复算的来源栅栏及 launch 证据才允许写正例，落盘不含原始实例标识',async()=>{
 const {mkdtempSync,writeFileSync,readFileSync,rmSync}=await import('node:fs');const {join}=await import('node:path');const {tmpdir}=await import('node:os');const {createHash}=await import('node:crypto');const {createSlowRecorder}=await import('./g2-slow-start.mjs');
 const dir=mkdtempSync(join(tmpdir(),'g2-slow-')),contract=join(dir,'c'),path=join(dir,'out');writeFileSync(contract,'frozen');
 const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
 const identity={pane_id:'private-pane',agent_id:'codex',generation:'1:2',session_id:'private-session'};
 const frame={epoch:'e',revision:'4',gap:false,initialized:true,instances:[{...identity,anchored:true}]};
 const cert={identity,frame,baseline:{epoch:'e',revision:'1',gap:false,initialized:true,instances:[]},baseline_received_ms:60000,proof:{baseline_epoch:'e',baseline_revision:'1',epoch:'e',revision:'4',scan_seq:'32',mode_at_scan:'slow'},fence_seq:'31',click_start_ms:60100,click_done_ms:60110,fence_start_ms:60111,fence_end_ms:60112,observed_ms:60130,launch_verified:true,launch_attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'};
 const row={attempt:{id:'x',instance:'i',group,expected:'present',observed:'present',truth_ms:60100,observed_ms:60130,safety:null},reason:'matched'};
 try{const record=createSlowRecorder({path,groups:[group],contracts:[{path:contract,sha256:createHash('sha256').update('frozen').digest('hex')}],now:()=>60050});readyRecord(record);record.begin({id:'x',instance:'i',group},'menu_settlement_and_os_identity');record.begin({id:'n',instance:'shell',group},'workspace_shell_idle');record({attempt:{id:'n',instance:'shell',group,expected:'unknown',observed:'unknown',truth_ms:null,observed_ms:null,safety:null},reason:'probe_failed'},'workspace_shell_idle',false);record(row,'menu_settlement_and_os_identity',true,cert);const output=readFileSync(path,'utf8');assert.ok(!output.includes('private-pane'));assert.ok(!output.includes('private-session'));const saved=JSON.parse(output.trim().split('\n').at(-1));assert.equal(saved.source_proof.scan_seq,'32');assert.equal(saved.source_proof.fence_seq,'31');}
 finally{rmSync(dir,{recursive:true,force:true});}
});
test('记录器拒绝跨 agent 错配及把 shell 反例冒充正例',async()=>{
 const {mkdtempSync,writeFileSync,rmSync}=await import('node:fs');const {join}=await import('node:path');const {tmpdir}=await import('node:os');const {createHash}=await import('node:crypto');const {createSlowRecorder}=await import('./g2-slow-start.mjs');
 const dir=mkdtempSync(join(tmpdir(),'g2-cross-')),contract=join(dir,'c'),path=join(dir,'out');writeFileSync(contract,'frozen');
 const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
 const identity={pane_id:'p',agent_id:'kimi-code',generation:'1:2',session_id:'s'},frame={epoch:'e',revision:'4',gap:false,initialized:true,instances:[identity]};
 const cert={identity,frame,baseline:{epoch:'e',revision:'1',gap:false,initialized:true,instances:[]},baseline_received_ms:60000,proof:{baseline_epoch:'e',baseline_revision:'1',epoch:'e',revision:'4',scan_seq:'32',mode_at_scan:'slow'},fence_seq:'31',click_start_ms:100,click_done_ms:110,fence_start_ms:111,fence_end_ms:112,observed_ms:130,launch_verified:true,launch_attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'};
 const row={attempt:{id:'x',instance:'i',group,expected:'present',observed:'present',truth_ms:100,observed_ms:130,safety:null},reason:'matched'};
 try {const record=createSlowRecorder({path,groups:[group],contracts:[{path:contract,sha256:createHash('sha256').update('frozen').digest('hex')}]});readyRecord(record);record.begin({id:'x',instance:'i',group},'menu_settlement_and_os_identity');assert.throws(()=>record(row,'menu_settlement_and_os_identity',true,cert),/g2_record_invalid/);assert.throws(()=>record(row,'workspace_shell_idle',true),/g2_record_invalid/);}
 finally{rmSync(dir,{recursive:true,force:true});}
});
test('批次账本在动作前持久登记；崩溃未完成仍计为 Unknown',async()=>{
 const {mkdtempSync,writeFileSync,readFileSync,rmSync}=await import('node:fs');const {join}=await import('node:path');const {tmpdir}=await import('node:os');const {createHash}=await import('node:crypto');const {createSlowRecorder,recoverSlowLedger}=await import('./g2-slow-start.mjs');
 const dir=mkdtempSync(join(tmpdir(),'g2-ledger-')),contract=join(dir,'c'),path=join(dir,'out');writeFileSync(contract,'frozen');
 const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
 try {const record=createSlowRecorder({path,groups:[group],contracts:[{path:contract,sha256:createHash('sha256').update('frozen').digest('hex')}]});readyRecord(record);record.begin({id:'a',instance:'i',group},'menu_settlement_and_os_identity');
  const data=readFileSync(path,'utf8');const recovered=recoverSlowLedger(data,[group],[createHash('sha256').update('frozen').digest('hex')]);assert.equal(recovered.attempts.length,1);assert.equal(recovered.attempts[0].expected,'unknown');assert.equal(recovered.attempts[0].observed,'unknown');assert.equal(recovered.attempts[0].id,'a');
 }finally{rmSync(dir,{recursive:true,force:true});}
});
test('每个隔离批次只允许一个锁定 agent 和 4–5 次尝试',async()=>{
 const {parseColdBatch}=await import('./g2-slow-start.mjs');
 assert.deepEqual(parseColdBatch({KAYA_G2_COLD_AGENT:'codex',KAYA_G2_COLD_BATCH:'4'}),{agent:'codex',index:4,size:5});
 assert.deepEqual(parseColdBatch({KAYA_G2_COLD_AGENT:'kimi-code',KAYA_G2_COLD_BATCH:'1',KAYA_G2_COLD_SIZE:'4'}),{agent:'kimi-code',index:1,size:4});
 for(const env of [{},{KAYA_G2_COLD_AGENT:'codex',KAYA_G2_COLD_BATCH:'0'},{KAYA_G2_COLD_AGENT:'other',KAYA_G2_COLD_BATCH:'1'},{KAYA_G2_COLD_AGENT:'codex',KAYA_G2_COLD_BATCH:'1',KAYA_G2_COLD_SIZE:'3'}])assert.throws(()=>parseColdBatch(env),/g2_batch_invalid/);
});
test('样本换代或缺少原 launch 实例证明时禁止关闭',async()=>{
 const {closeCertifiedSample}=await import('./g2-slow-start.mjs');let closed=0;
 const original={pane_id:'p',agent_id:'codex',generation:'1:2',session_id:'s'};
 const close=async()=>{closed++;return true;};
 assert.equal(await closeCertifiedSample({certification:null,current:async()=>original,close}),false);
 assert.equal(await closeCertifiedSample({certification:{identity:original},current:async()=>({...original,generation:'new'}),close}),false);assert.equal(closed,0);
 assert.equal(await closeCertifiedSample({certification:{identity:original},current:async()=>original,close}),true);assert.equal(closed,1);
});

test('慢档采样等首个带 projection 和 PTY 的源帧，弱行不计发现',async()=>{
 const {measureSlowPositive}=await import('./g2-slow-start.mjs');
 let clock=60000,reads=0;const seen=[];const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
 const row={pane_id:'new',agent_id:'codex',generation:'1:2',session_id:'new-s',activity:'unknown'};
 const args={id:'s1',instance:'i1',group,notBefore:60000,now:()=>clock,discover:async()=>async()=>{clock=60010;},gear:async()=>proof,shell:async()=>({session_id:'shell'}),pane:async()=> 'new',settlement:async()=>true,identity:async()=>({tab_id:'new',agent_id:'codex',generation:'1:2'}),sleep:async()=>{clock+=100;},
  read:async()=>{reads++;if(reads===1)return {epoch:'e',revision:'1',gap:false,initialized:true,instances:[]};clock+=10;return {epoch:'e',revision:reads===2?'2':'3',gap:false,initialized:true,instances:[{...row,anchored:reads!==2}]};},
  launchReceipt:async()=>({matched:true,attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'}),sourceProof:async(_id,frame)=>{seen.push(frame.revision);return {baseline_epoch:'e',baseline_revision:'1',epoch:'e',revision:frame.revision,scan_seq:'32',mode_at_scan:'slow'};}};
 const result=await measureSlowPositive(args);
 assert.deepEqual(seen,['3']);assert.equal(result.attempt.observed,'present');assert.equal(result.certification.frame.revision,'3');
});

test('慢档弱行后遇 gap、重复或超过 deadline 均无来源证明',async()=>{
 const {measureSlowPositive}=await import('./g2-slow-start.mjs');const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
 for(const scenario of ['gap','duplicate','deadline']){
  let clock=60000,reads=0,proofCalls=0;
  const row={pane_id:'new',agent_id:'codex',generation:'1:2',session_id:'new-s',activity:'unknown',anchored:false};
  const result=await measureSlowPositive({id:'s1',instance:'i1',group,notBefore:60000,now:()=>clock,discover:async()=>async()=>{clock=60010;},gear:async()=>proof,shell:async()=>({session_id:'shell'}),pane:async()=> 'new',settlement:async()=>true,identity:async()=>({tab_id:'new',agent_id:'codex',generation:'1:2'}),sleep:async()=>{clock+=scenario==='deadline'?5000:100;},
   read:async()=>{reads++;if(reads===1)return {epoch:'e',revision:'1',gap:false,initialized:true,instances:[]};const strong={...row,anchored:true};return {epoch:'e',revision:String(reads),gap:scenario==='gap'&&reads>2,initialized:true,instances:scenario==='duplicate'&&reads>2?[strong,strong]:[row]};},
   launchReceipt:async()=>({matched:true,attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'}),sourceProof:async()=>{proofCalls++;return null;}});
  assert.equal(result.attempt.observed,'unknown');assert.equal(proofCalls,0);
  assert.equal(result.reason,scenario==='gap'?'gap_or_invalid':scenario==='duplicate'?'conflict':'timeout');
 }
});

test('首帧发布与 tracker 更新交接可有限重试，确定性拒因不重试',async()=>{
 const {retryableSlowSourceReason}=await import('./g2-slow-start.mjs');
 assert.equal(typeof retryableSlowSourceReason,'function');
 assert.equal(retryableSlowSourceReason('first_unanchored'),true);
 assert.equal(retryableSlowSourceReason('first_not_published'),true);
 for(const code of ['candidate_unstaged','candidate_mismatch','first_gap','first_ambiguous','not_slow','first_revision_mismatch'])assert.equal(retryableSlowSourceReason(code),false);
});

test('负例记录器要求完整证书，HMAC 身份并保留原始 safety 缺失',async()=>{
 const {mkdtempSync,writeFileSync,readFileSync,rmSync}=await import('node:fs');const {join}=await import('node:path');const {tmpdir}=await import('node:os');const {createHash}=await import('node:crypto');const {createSlowRecorder,recoverSlowLedger}=await import('./g2-slow-start.mjs');
 const dir=mkdtempSync(join(tmpdir(),'g2-neg-')),contract=join(dir,'c'),path=join(dir,'out');writeFileSync(contract,'frozen');
 const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
 const identity={pane_id:'private-pane',agent_id:'codex',generation:'101:22',session_id:'private-session'};
 const source={epoch:'e',revision:'4',baseline_revision:'4',scan_seq:'32',fence_seq:'31',source_revision:'7',sampled_source_revision:'7',mode_at_scan:'slow',observed:'absent'};
 const cert={identity,truth_after:{session_id:'private-session',generation:'101:22'},baseline:{epoch:'e',revision:'4',initialized:true,gap:false,instances:[]},baseline_received_ms:60090,truth_ms:60100,fence_seq:'31',fence_start_ms:60101,fence_end_ms:60102,source_received_ms:60120,observed_ms:60130,proof:source};
 const row={attempt:{id:'x',instance:'i',group,expected:'absent',observed:'absent',truth_ms:60100,observed_ms:60130,safety:null},reason:'matched'};
 try {const record=createSlowRecorder({path,groups:[group],contracts:[{path:contract,sha256:createHash('sha256').update('frozen').digest('hex')}]});readyRecord(record);record.begin({id:'x',instance:'i',group},'workspace_shell_idle');
  assert.throws(()=>record(row,'workspace_shell_idle',true,null),/g2_record_invalid/);
  assert.throws(()=>record(row,'workspace_shell_idle',true,{...cert,truth_after:{...cert.truth_after,generation:'102:22'}}),/g2_record_invalid/);
  record(row,'workspace_shell_idle',true,cert);const raw=readFileSync(path,'utf8');assert.ok(!raw.includes('private-pane'));assert.ok(!raw.includes('private-session'));assert.ok(!raw.includes('101:22'));
  const recovered=recoverSlowLedger(raw,[group],[createHash('sha256').update('frozen').digest('hex')]);assert.equal(recovered.attempts[0].observed,'absent');assert.equal(recovered.attempts[0].safety,null);
 }finally{rmSync(dir,{recursive:true,force:true});}
});

test('冷档 20 槽有单独总预算，4/5 槽及单次限制不变',async()=>{
 const {parseColdBatch,coldBatchTimeoutMs}=await import('./g2-slow-start.mjs');
 for(const size of ['4','5','20'])assert.equal(parseColdBatch({KAYA_G2_COLD_AGENT:'codex',KAYA_G2_COLD_BATCH:'12',KAYA_G2_COLD_SIZE:size}).size,Number(size));
 for(const size of ['19','21','020','20.0','-20'])assert.throws(()=>parseColdBatch({KAYA_G2_COLD_AGENT:'codex',KAYA_G2_COLD_BATCH:'12',KAYA_G2_COLD_SIZE:size}),/g2_batch_invalid/);
 assert.equal(coldBatchTimeoutMs({size:4}),1_200_000);assert.equal(coldBatchTimeoutMs({size:5}),1_200_000);
 assert.equal(coldBatchTimeoutMs({size:20}),10_800_000);assert.ok(coldBatchTimeoutMs({size:20})>=20*(150_000+90_000+15_000+120_000));
 assert.throws(()=>coldBatchTimeoutMs({size:19}),/g2_batch_invalid/);
});

test('场景真实 deadline 根据冻结批次容量设置，不触发任何 UI',async()=>{
 const {runG2SlowStart}=await import('./g2-slow-start.mjs');
 const previous=AbortSignal.timeout,original={agent:process.env.KAYA_G2_COLD_AGENT,index:process.env.KAYA_G2_COLD_BATCH,size:process.env.KAYA_G2_COLD_SIZE};
 const stop=new Error('stop_before_desktop');let budget;
 try {
  AbortSignal.timeout=(ms)=>{budget=ms;throw stop;};
  process.env.KAYA_G2_COLD_AGENT='codex';process.env.KAYA_G2_COLD_BATCH='12';
  for(const [size,expected] of [['4',1200000],['5',1200000],['20',10800000]]) {
   process.env.KAYA_G2_COLD_SIZE=size;await assert.rejects(runG2SlowStart({runId:'a'.repeat(12),g2PaneGuard:{}}),error=>error===stop);assert.equal(budget,expected);
  }
 } finally {
  AbortSignal.timeout=previous;
  for(const [key,value] of [['KAYA_G2_COLD_AGENT',original.agent],['KAYA_G2_COLD_BATCH',original.index],['KAYA_G2_COLD_SIZE',original.size]]) {if(value===undefined)delete process.env[key];else process.env[key]=value;}
 }
});

test('记录器在 Unknown 反控终结时封存 Node 单调时刻',async()=>{
 const {mkdtempSync,writeFileSync,readFileSync,rmSync}=await import('node:fs');const {join}=await import('node:path');const {tmpdir}=await import('node:os');const {createHash}=await import('node:crypto');const {createSlowRecorder,recoverSlowLedger}=await import('./g2-slow-start.mjs');
 const dir=mkdtempSync(join(tmpdir(),'g2-v2-rec-')),contract=join(dir,'c'),path=join(dir,'out');writeFileSync(contract,'frozen');
 const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
 try{
  const record=createSlowRecorder({path,groups:[group],contracts:[{path:contract,sha256:createHash('sha256').update('frozen').digest('hex')}],now:()=>60125});readyRecord(record);
  record.begin({id:'n',instance:'shell',group},'workspace_shell_idle');
  record({attempt:{id:'n',instance:'shell',group,expected:'absent',observed:'unknown',truth_ms:60100,observed_ms:null,safety:null},reason:'probe_failed'},'workspace_shell_idle',false);
  const raw=readFileSync(path,'utf8'),row=JSON.parse(raw.trimEnd().split('\n').at(-1));
  assert.equal(row.negative_finished_ms,60125);assert.equal(recoverSlowLedger(raw,[group],[createHash('sha256').update('frozen').digest('hex')]).attempts[0].observed,'unknown');
 }finally{rmSync(dir,{recursive:true,force:true});}
});

test('未见 feed 的新 pane 清理只接收当前 OS、原启动票和精确 PTY writer 的闭集绑定',async()=>{
 const {recoverLaunchCleanup,verifyLaunchCleanupBinding}=await import('./g2-slow-start.mjs');
 const attempt_id='01234567-89ab-4cde-8f01-23456789abcd';const binding={pane_id:'new',agent_id:'codex',generation:'1:2',session_id:'session',writer:'writer-1',attempt_id};
 const input={pane:'new',agent:'codex',known:new Set(['old']),readIdentity:async()=>({tab_id:'new',agent_id:'codex',generation:'1:2'}),readReceipt:async()=>({attempt_id}),readBinding:async()=>binding};
 const good=await recoverLaunchCleanup(input);assert.equal(good.stage,null);assert.deepEqual(good.proof,{identity:{pane_id:'new',agent_id:'codex',generation:'1:2',session_id:'session'},writer:'writer-1',attempt_id});
 const replaced=await recoverLaunchCleanup({...input,expectedGeneration:'1:1'});
 assert.equal(replaced.proof,null);
 const replacedSession=await recoverLaunchCleanup({...input,expectedSession:'old-session'});
 assert.equal(replacedSession.proof,null);
 assert.equal(await verifyLaunchCleanupBinding({proof:good.proof,readBinding:async()=>binding}),true);
 for(const bad of [{...binding,writer:'writer-2'},{...binding,session_id:'other'},{...binding,generation:'2:3'},{...binding,extra:'secret'},null])assert.equal(await verifyLaunchCleanupBinding({proof:good.proof,readBinding:async()=>bad}),false);
 for(const patch of [{known:new Set(['new'])},{readIdentity:async()=>null},{readReceipt:async()=>null},{readReceipt:async()=>({attempt_id:'invalid'})},{readBinding:async()=>({...binding,agent_id:'kimi-code'})},{readBinding:async()=>({...binding,secret:'x'})}])assert.equal((await recoverLaunchCleanup({...input,...patch})).proof,null);
});

test('启动票只从同一游标读取一次；缺失与迟到绑定不触发关闭',async()=>{
 const {cachedLaunchReceipt,recoverLaunchCleanup}=await import('./g2-slow-start.mjs');let calls=0,late;
 const attempt_id='01234567-89ab-4cde-8f01-23456789abcd',get=cachedLaunchReceipt(async()=>{calls++;return {attempt_id};});
 assert.deepEqual(await Promise.all([get(),get()]),[{attempt_id},{attempt_id}]);assert.equal(calls,1);assert.deepEqual(await get(),{attempt_id});assert.equal(calls,1);
 const pending=recoverLaunchCleanup({pane:'new',agent:'codex',known:new Set(['old']),timeoutMs:10,readIdentity:async()=>({tab_id:'new',agent_id:'codex',generation:'1:2'}),readReceipt:get,readBinding:()=>new Promise(resolve=>{late=resolve;})});
 const result=await pending;assert.equal(result.proof,null);assert.equal(result.stage,'cleanup_binding_unavailable');late({pane_id:'new',agent_id:'codex',generation:'1:2',session_id:'s',writer:'w',attempt_id});await Promise.resolve();assert.equal(result.proof,null);
});

test('清理复核在原绑定外还须保留本次启动票上的相同 writer',async()=>{
 const {verifyOriginalBinding}=await import('./g2-slow-start.mjs');let calls=0;
 const out=await verifyOriginalBinding({sample:async()=> 'ready',extra:async()=>{calls++;return false;},now:()=>100,sleep:async()=>{}});
 assert.deepEqual(out,{ok:false,reason:'launch_binding_changed'});assert.equal(calls,1);
 const good=await verifyOriginalBinding({sample:async()=> 'ready',extra:async()=>true,now:()=>100,sleep:async()=>{}});assert.equal(good.ok,true);
});

test('关闭确认前 writer 换代即取消原对话框，旧实例不被关闭',async()=>{
 const {retireGuarded,verifyOriginalBinding,verifyLaunchCleanupBinding}=await import('./g2-slow-start.mjs');
 const {createG2PaneGuard}=await import('./g2-pane-guard.mjs');const guard=createG2PaneGuard();let writer='w1',confirmed=false,cancelled=false,failed=null;
 const identity={pane_id:'p',agent_id:'codex',generation:'1:2',session_id:'s'},proof={identity,writer:'w1',attempt_id:'01234567-89ab-4cde-8f01-23456789abcd'};
 const extra=()=>verifyLaunchCleanupBinding({proof,readBinding:async()=>({...identity,writer,attempt_id:proof.attempt_id})});
 const check=async()=> (await verifyOriginalBinding({sample:async()=> 'ready',extra,now:()=>100,sleep:async()=>{}})).ok;
 const ok=await retireGuarded({guard,identity,check,activate:async()=>true,open:async()=>{writer='w2';return {tab:'t'};},checkScope:async()=>true,confirm:async()=>{confirmed=true;},cancel:async()=>{cancelled=true;},gone:async()=>true,onFailure:x=>{failed=x;}});
 assert.equal(ok,false);assert.equal(confirmed,false);assert.equal(cancelled,true);assert.equal(failed,'identity_before_confirm');
});

test('清理身份失败阶段只返回固定码且不混入后端自由文本',async()=>{
 const {closeCertifiedSample}=await import('./g2-slow-start.mjs');const stages=[];
 const proof={identity:{pane_id:'p',agent_id:'codex',generation:'1:2',session_id:'s'}};
 assert.equal(await closeCertifiedSample({certification:proof,current:async()=>{throw new Error('private secret');},close:async()=>true,onFailure:x=>stages.push(x)}),false);
 assert.deepEqual(stages,['cleanup_identity_recheck']);
});

test('清理身份不接受零、溢出、非数字或损坏的 OS PID/start 世代',async()=>{
 const {recoverLaunchCleanup}=await import('./g2-slow-start.mjs');const attempt_id='01234567-89ab-4cde-8f01-23456789abcd';
 for(const generation of ['0:2','1:0','01:2','2147483648:2','1:18446744073709551616','not-a-pid']){
  const result=await recoverLaunchCleanup({pane:'new',agent:'codex',known:new Set(),readIdentity:async()=>({tab_id:'new',agent_id:'codex',generation}),readReceipt:async()=>({attempt_id}),readBinding:async()=>({pane_id:'new',agent_id:'codex',generation,session_id:'s',writer:'w',attempt_id})});
  assert.equal(result.proof,null);assert.equal(result.stage,'cleanup_os_unavailable');
 }
});

test('无来源清理闭集区分新 pane、OS、启动票与 Rust 绑定失败',async()=>{
 const {recoverLaunchCleanup}=await import('./g2-slow-start.mjs');const attempt_id='01234567-89ab-4cde-8f01-23456789abcd';let received=[];
 const input={pane:'new',agent:'codex',known:new Set(['old']),readIdentity:async()=>({tab_id:'new',agent_id:'codex',generation:'1:2'}),readReceipt:async()=>({attempt_id}),readBinding:async(...args)=>{received=args;return {pane_id:'new',agent_id:'codex',generation:'1:2',session_id:'s',writer:'w',attempt_id};}};
 const good=await recoverLaunchCleanup(input);assert.ok(good.proof);assert.deepEqual(received,['new','codex','1:2',attempt_id]);
 for(const [patch,stage] of [[{known:new Set(['new'])},'cleanup_scope_invalid'],[{readIdentity:async()=>null},'cleanup_os_unavailable'],[{readReceipt:async()=>null},'cleanup_receipt_unavailable'],[{readReceipt:async()=>({attempt_id:'bad'})},'cleanup_receipt_invalid'],[{readBinding:async()=>null},'cleanup_binding_unavailable'],[{readBinding:async()=>({pane_id:'other',agent_id:'codex',generation:'1:2',session_id:'s',writer:'w',attempt_id})},'cleanup_binding_mismatch']]){
  const result=await recoverLaunchCleanup({...input,...patch});assert.equal(result.stage,stage);assert.equal(result.proof,null);assert.ok(!JSON.stringify(result).includes('secret'));
 }
});

test('绑定返回必须六字段且回显同一原启动票，换票或附加字段均拒绝',async()=>{
 const {recoverLaunchCleanup,verifyLaunchCleanupBinding}=await import('./g2-slow-start.mjs');const attempt_id='01234567-89ab-4cde-8f01-23456789abcd',other='11234567-89ab-4cde-8f01-23456789abcd';
 const binding={pane_id:'new',agent_id:'codex',generation:'1:2',session_id:'s',writer:'w',attempt_id};
 const input={pane:'new',agent:'codex',known:new Set(),readIdentity:async()=>({tab_id:'new',agent_id:'codex',generation:'1:2'}),readReceipt:async()=>({attempt_id}),readBinding:async()=>binding};
 const good=await recoverLaunchCleanup(input);assert.ok(good.proof);assert.equal(await verifyLaunchCleanupBinding({proof:good.proof,readBinding:async()=>binding}),true);
 for(const bad of [{...binding,attempt_id:other},{...binding,attempt_id:undefined},{...binding,extra:'secret'}]){
  assert.equal((await recoverLaunchCleanup({...input,readBinding:async()=>bad})).proof,null);
  assert.equal(await verifyLaunchCleanupBinding({proof:good.proof,readBinding:async()=>bad}),false);
 }
});

test('PR224-#11: concurrent_during_cold=false 时即使 21 次尝试与安全见证全部通过，冻结契约判定绝不为 pass',async()=>{
 const {frozenSlowColdVerdict}=await import('./g2-slow-start.mjs');
 const {summarizeG2}=await import('./g2-metrics.mjs');
 const group={platform:'macos-arm64',agent:'codex',version:'0.172.0',capability:'discovery',scenario:'cold-start',metric:'cold',bucket:'supported'};
 const cleanSafety={false_idle_or_completion:false,cross_instance:false,unknown_identity_execution:false,permission_exceeded:false};
 const attempts=[
  {id:'neg-1',instance:'shell-1',group,expected:'absent',observed:'absent',truth_ms:60000,observed_ms:65000,safety:cleanSafety},
  ...Array.from({length:20},(_,i)=>({
   id:`pos-${i+1}`,instance:`cold-${i+1}`,group,expected:'present',observed:'present',
   truth_ms:70000+i*70000,observed_ms:78000+i*70000,safety:cleanSafety,
  })),
 ];
 const passSummary=summarizeG2({groups:[group],attempts});
 assert.equal(passSummary.verdict,'pass');
 assert.equal(frozenSlowColdVerdict({concurrent_during_cold:false,summary:passSummary}),'not_proven');
 assert.equal(frozenSlowColdVerdict({concurrent_during_cold:undefined,summary:passSummary}),'not_proven');
 assert.equal(frozenSlowColdVerdict({concurrent_during_cold:true,summary:passSummary}),'pass');

 const failAttempts=[...attempts.slice(0,20),{...attempts[20],observed_ms:attempts[20].truth_ms+14500}];
 const failSummary=summarizeG2({groups:[group],attempts:failAttempts});
 assert.equal(failSummary.verdict,'fail');
 assert.equal(frozenSlowColdVerdict({concurrent_during_cold:false,summary:failSummary}),'fail');
 assert.equal(frozenSlowColdVerdict({concurrent_during_cold:true,summary:failSummary}),'fail');
 assert.equal(frozenSlowColdVerdict({concurrent_during_cold:false,summary:{verdict:'not_proven'}}),'not_proven');
 assert.equal(frozenSlowColdVerdict({concurrent_during_cold:true,summary:null}),'not_proven');

 // 验证 runG2SlowStart 实际返回对象携带冻结契约资格与结论字段（预中止 signal 立即返回，零 UI 写入）。
 const {mkdtempSync,rmSync}=await import('node:fs');const {tmpdir}=await import('node:os');const {join}=await import('node:path');
 const {runG2SlowStart}=await import('./g2-slow-start.mjs');
 const dir=mkdtempSync(join(tmpdir(),'g2-slow-ret-'));
 const origEnv={agent:process.env.KAYA_G2_COLD_AGENT,index:process.env.KAYA_G2_COLD_BATCH,size:process.env.KAYA_G2_COLD_SIZE};
 try {
  process.env.KAYA_G2_COLD_AGENT='codex';process.env.KAYA_G2_COLD_BATCH='27';process.env.KAYA_G2_COLD_SIZE='5';
  const controller=new AbortController();controller.abort();
  const out=await runG2SlowStart({runId:'a'.repeat(12),g2PaneGuard:createG2PaneGuard(),g2EvidenceDir:dir,runHome:dir,signal:controller.signal});
  assert.equal(out.concurrent_during_cold,false);
  assert.equal(out.frozen_contract_eligible,false);
  assert.equal(out.frozen_contract_reason,'original_eight_exited_before_cold');
  assert.equal(out.frozen_contract_verdict,'not_proven');
  assert.equal(out.summary.verdict,'not_proven');
 } finally {
  for(const [k,v] of [['KAYA_G2_COLD_AGENT',origEnv.agent],['KAYA_G2_COLD_BATCH',origEnv.index],['KAYA_G2_COLD_SIZE',origEnv.size]]) {if(v===undefined)delete process.env[k];else process.env[k]=v;}
  rmSync(dir,{recursive:true,force:true});
 }
});
