// 单次验收只清理由该次调用自己签发的票，绝不重置整个 fixture。
export function discardOwnedControls(fixture,ids) {
 if(!Array.isArray(ids))throw new Error('control_cleanup_failed');
 let failed=false;
 for(const id of ids)try{if(fixture.discardControl(id)!==true)failed=true;}catch{failed=true;}
 if(failed)throw new Error('control_cleanup_failed');
}
