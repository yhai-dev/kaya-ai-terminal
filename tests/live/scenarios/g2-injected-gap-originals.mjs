import {validNativeWaitAnchors} from './g2-native-wait-flow.mjs';
const id=value=>typeof value==='string'&&/^[A-Za-z0-9_.:-]{1,128}$/.test(value);
export async function captureGapAnchors({captureOriginals,boundWriter,available,...options}) {
 try {
  if(typeof captureOriginals!=='function'||typeof boundWriter!=='function'||typeof available!=='function')return null;
  const writers=new Map();
  const originals=await captureOriginals({...options,available,bound:async target=>{
   if(!target||!id(target.pane_id)||!id(target.agent_id)||!id(target.generation)||!id(target.session_id)||writers.has(target.pane_id)||available(target.pane_id)!==true)return false;
   const writer=await boundWriter(target);
   if(!id(writer)||available(target.pane_id)!==true)return false;
   writers.set(target.pane_id,writer);return true;
  }});
  if(!Array.isArray(originals)||originals.length!==8||writers.size!==8)return null;
  const anchors=originals.map(row=>({...row,writer:writers.get(row.pane_id)}));
  return validNativeWaitAnchors(anchors)&&anchors.every(a=>available(a.pane_id)===true)?anchors:null;
 }catch{return null;}
}
