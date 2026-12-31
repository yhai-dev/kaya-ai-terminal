// 仅隔离 HOME：游标之后的固定 agent_launch 回执，不返回日志正文。
import {constants,closeSync,fstatSync,openSync,readSync,readdirSync} from 'node:fs';
import {join} from 'node:path';
const NAME=/^app-\d{4}-\d{2}-\d{2}\.jsonl$/;
const UUID=/^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;
const MAX=1024*1024;
function names(dir){try{return readdirSync(dir).filter((v)=>NAME.test(v)).sort().slice(-2);}catch(error){if(error?.code==='ENOENT')return [];throw error;}}
function opened(path,fn){const fd=openSync(path,constants.O_RDONLY|(constants.O_NOFOLLOW??0));try{const stat=fstatSync(fd);if(!stat.isFile()||![stat.dev,stat.ino,stat.size].every(Number.isSafeInteger))throw new Error('launch_cursor_invalid');return fn(fd,stat);}finally{closeSync(fd);}}
export function primeLaunchCursor(dir){const files=new Map();for(const name of names(dir))opened(join(dir,name),(_fd,st)=>files.set(name,{identity:`${st.dev}:${st.ino}`,offset:st.size,carry:''}));return {files,invalid:false};}
export function readLaunchReceipt(dir,cursor,pane,agent){
 if(!cursor||cursor.invalid||typeof pane!=='string'||!pane||!['kimi-code','codex','claude-code','opencode'].includes(agent))throw new Error('launch_cursor_invalid');
 const listed=names(dir);for(const name of cursor.files.keys())if(!listed.includes(name)){cursor.invalid=true;throw new Error('launch_cursor_invalid');}
 const found=new Set();
 for(const name of listed){
  const old=cursor.files.get(name);const state=old??{identity:null,offset:0,carry:''};
  try {opened(join(dir,name),(fd,st)=>{
   const identity=`${st.dev}:${st.ino}`;if((old&&state.identity!==identity)||st.size<state.offset)throw new Error('launch_cursor_invalid');
   state.identity=identity;const size=Math.min(MAX,st.size-state.offset);const bytes=Buffer.alloc(size);let used=0;
   while(used<size){const n=readSync(fd,bytes,used,size-used,state.offset+used);if(!n)break;used+=n;}
   state.offset+=used;const raw=state.carry+bytes.subarray(0,used).toString('utf8');const last=raw.lastIndexOf('\n');
   state.carry=last<0?raw:raw.slice(last+1);if(state.carry.length>65536)throw new Error('launch_cursor_invalid');
   const complete=last<0?'':raw.slice(0,last);for(const line of complete.split('\n')){
    let obj;try{obj=JSON.parse(line);}catch{continue;}const p=obj?.payload;
    if(obj?.tag==='agent_launch'&&p?.phase==='observed'&&p.pane_id===pane&&p.agent_id===agent&&typeof p.attempt_id==='string'&&UUID.test(p.attempt_id)&&Object.keys(p).every((k)=>['phase','pane_id','agent_id','attempt_id','verify'].includes(k)))found.add(p.attempt_id);
   }
  });} catch{cursor.invalid=true;throw new Error('launch_cursor_invalid');}
  cursor.files.set(name,state);
 }
 if(found.size>1){cursor.invalid=true;throw new Error('launch_cursor_invalid');}
 return found.size===1?{attempt_id:[...found][0]}:null;
}
