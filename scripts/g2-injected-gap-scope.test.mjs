import test from 'node:test';import assert from 'node:assert/strict';import {mkdtempSync,mkdirSync,symlinkSync,rmSync} from 'node:fs';import {join} from 'node:path';import {tmpdir} from 'node:os';
import {injectedGapProfileSafe,injectedConflictProfileSafe} from './g2-injected-gap-scope.mjs';
function fixture(){
 const real=mkdtempSync(join(tmpdir(),'g2-gap-scope-')),id='0123456789ab',checkoutId='abcdef012345';
 const root=join(real,'.kaya-dev-home','runs',checkoutId,id),home=join(root,'home'),target=join(real,'.kaya-dev-home','targets',checkoutId);
 mkdirSync(home,{recursive:true});const projectRoot='/project',identifier=`com.kaya.dev.${id}`;
 const env={HOME:home,USERPROFILE:home,KAYA_DEV_PROFILE_ID:id,KAYA_VERIFY_MANIFEST:join(root,'runtime.json'),CARGO_TARGET_DIR:target,TMPDIR:join(home,'tmp'),KIMI_CODE_HOME:join(home,'.kimi-code'),CODEX_HOME:join(home,'.codex'),CLAUDE_CONFIG_DIR:join(home,'.claude'),XDG_CONFIG_HOME:join(home,'.config'),XDG_DATA_HOME:join(home,'.local','share'),XDG_CACHE_HOME:join(home,'.cache')};
 const profile={mode:'run',id,checkoutId,root,home,targetDir:target,projectRoot,identifier,env};
 const manifest={mode:'run',run_id:id,checkout_id:checkoutId,project_root:projectRoot,identifier,features:['mock-auth','isolated-test'],scenarios:['g2-injected-gap-probe'],dirs:{root,home,target}};
 return {real,home,profile,manifest,close:()=>rmSync(real,{recursive:true,force:true})};
}
test('valid isolated run with no observer package or configuration is accepted',()=>{const f=fixture();try{assert.equal(injectedGapProfileSafe(f.profile,f.manifest,f.real),true);}finally{f.close();}});
test('wrong HOME, stale manifest, missing isolation and non-run mode fail',()=>{const f=fixture();try{for(const [p,m] of [[{...f.profile,home:f.real},f.manifest],[f.profile,{...f.manifest,run_id:'ffffffffffff'}],[f.profile,{...f.manifest,features:['mock-auth']}],[f.profile,{...f.manifest,scenarios:['g2-setup']}],[{...f.profile,mode:'interactive'},f.manifest],[{...f.profile,env:{...f.profile.env,HOME:f.real}},f.manifest]])assert.equal(injectedGapProfileSafe(p,m,f.real),false);}finally{f.close();}});
test('symlinked run home fails closed',()=>{const f=fixture();try{rmSync(f.home,{recursive:true});symlinkSync(f.real,f.home);assert.equal(injectedGapProfileSafe(f.profile,f.manifest,f.real),false);}finally{f.close();}});
test('observer paths are irrelevant to this read-only core test',()=>{const f=fixture();try{mkdirSync(join(f.home,'.kaya'));symlinkSync(f.real,join(f.home,'.kaya','agent-observation'));assert.equal(injectedGapProfileSafe(f.profile,f.manifest,f.real),true);}finally{f.close();}});

test('conflict scope is exclusive and cannot borrow a gap manifest',()=>{const f=fixture();try{assert.equal(injectedConflictProfileSafe(f.profile,f.manifest,f.real),false);const conflict={...f.manifest,scenarios:['boot','gateway','g2-setup','g2-injected-conflict-probe']};assert.equal(injectedConflictProfileSafe(f.profile,conflict,f.real),true);assert.equal(injectedGapProfileSafe(f.profile,conflict,f.real),false);assert.equal(injectedConflictProfileSafe(f.profile,{...conflict,scenarios:[...conflict.scenarios,'g2-injected-gap-probe']},f.real),false);}finally{f.close();}});
