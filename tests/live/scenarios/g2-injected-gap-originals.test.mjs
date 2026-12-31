import test from 'node:test';import assert from 'node:assert/strict';import {captureGapAnchors} from './g2-injected-gap-originals.mjs';
const agents=['kimi-code','codex','claude-code','opencode'].flatMap(agent_id=>[0,1].map(i=>({pane_id:`${agent_id}-${i}`,agent_id,generation:`${agent_id}-g${i}`,session_id:`${agent_id}-s${i}`})));
function fakeCapture({bound}){return Promise.all(agents.map(async a=>await bound(a)?a:null)).then(result=>result.includes(null)?null:result);}
const args=()=>({captureOriginals:fakeCapture,agents:[],versions:{},cwd:'/safe',identity:()=>{},read:()=>{},paneCwd:()=>{},sessionReady:()=>{},available:()=>true,boundWriter:async a=>`${a.pane_id}-writer`});
test('uses read-only bound callback for all originals and retains exact distinct writers',async()=>{
 const result=await captureGapAnchors(args());assert.equal(result.length,8);assert.deepEqual(result.map(a=>a.writer),agents.map(a=>`${a.pane_id}-writer`));
});
test('missing identity, bad or duplicated writer, or unavailable pane fails closed',async()=>{
 for(const o of [{captureOriginals:async()=>null},{boundWriter:async()=>null},{boundWriter:async()=> 'same'},{available:p=>p!=='codex-1'}])assert.equal(await captureGapAnchors({...args(),...o}),null);
});
test('reuses actual read-only captureOriginals with exact OS/feed/cwd/session checks',async()=>{
 const {readFileSync}=await import('node:fs');
 const setup=readFileSync(new URL('./g2-setup.mjs',import.meta.url),'utf8'),slow=readFileSync(new URL('./g2-slow-start.mjs',import.meta.url),'utf8');
 const extract=(src,prefix)=>{const a=src.indexOf(prefix),b=src.indexOf('\n}',a);assert.ok(a>=0&&b>a);return src.slice(a,b+2).replace('export ','');};
 const versions={'kimi-code':'2.8.1',codex:'0.172.0','claude-code':'2.1.319',opencode:'1.19.5'};
 const [validateG2Setup,anchorG2Feed]=new Function('VERSIONS',`${extract(setup,'export function validateG2Setup')}\n${extract(setup,'export function anchorG2Feed')}\nreturn [validateG2Setup,anchorG2Feed];`)(versions);
 const captureOriginals=new Function('validateG2Setup','anchorG2Feed',`${extract(slow,'export async function captureOriginals')}\nreturn captureOriginals;`)(validateG2Setup,anchorG2Feed);
 const running=agents.map(a=>({paneId:a.pane_id,agentId:a.agent_id})),frame={initialized:true,gap:false,instances:agents.map(a=>({...a}))};
 const input={captureOriginals,agents:running,versions,cwd:'/safe',identity:async p=>{const a=agents.find(a=>a.pane_id===p);return {tab_id:p,agent_id:a.agent_id,generation:a.generation};},read:async()=>frame,paneCwd:async()=>'/safe',sessionReady:async()=>true,available:()=>true,boundWriter:async a=>`${a.pane_id}-writer`};
 assert.equal((await captureGapAnchors(input)).length,8);
 assert.equal(await captureGapAnchors({...input,read:async()=>({...frame,gap:true})}),null);
 assert.equal(await captureGapAnchors({...input,paneCwd:async()=>'/wrong'}),null);
 assert.equal(await captureGapAnchors({...input,identity:async p=>({tab_id:p,agent_id:'codex',generation:'same'})}),null);
});
