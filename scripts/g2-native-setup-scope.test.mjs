import {test} from 'node:test';import assert from 'node:assert/strict';import {mkdtempSync,mkdirSync,rmSync,symlinkSync} from 'node:fs';import {tmpdir} from 'node:os';import {join} from 'node:path';
import {runProfile,writeRuntimeManifest,readRuntimeManifest} from './dev-profiles.mjs';
import {nativeSetupProfileSafe} from './g2-native-setup-scope.mjs';
test('原生安装仅允许同 run 的规范 HOME 和四家配置，软链或清单换代拒绝',()=>{
 const home=mkdtempSync(join(tmpdir(),'g2-native-scope-')); const p=runProfile(home,'/tmp/example-project','abcdef123456');
 try {
  mkdirSync(p.home,{recursive:true});writeRuntimeManifest(p);const m=readRuntimeManifest(p.env.KAYA_VERIFY_MANIFEST);
  assert.equal(nativeSetupProfileSafe(p,m,home),true);
  assert.equal(nativeSetupProfileSafe({...p,env:{...p.env,KIMI_CODE_HOME:'/Users/other/.kimi-code'}},m,home),false);
  assert.equal(nativeSetupProfileSafe(p,{...m,run_id:'ffffffffffff'},home),false);
  assert.equal(nativeSetupProfileSafe(p,{...m,dirs:{...m.dirs,home:'/Users/other'}},home),false);
  symlinkSync(home,join(p.home,'.kimi-code'));assert.equal(nativeSetupProfileSafe(p,m,home),false);
 }finally{rmSync(home,{recursive:true,force:true});}
});

test('helper 需为有效 arm64 Mach-O、匹配仓库版本和 manifest 哈希',async()=>{
 const {writeFileSync,chmodSync}=await import('node:fs'),{createHash}=await import('node:crypto'),{nativeObserverArtifactValid}=await import('./g2-native-setup-scope.mjs');
 const root=mkdtempSync(join(tmpdir(),'g2-observer-artifact-')),artifact=join(root,'src-tauri','resources','agent-observation'),manifest=join(artifact,'manifest.json'),bin=join(artifact,'kaya-agent-observer');
 try {
  mkdirSync(artifact,{recursive:true});mkdirSync(join(root,'crates','kaya-agent-observer'),{recursive:true});
  writeFileSync(join(root,'crates','kaya-agent-observer','Cargo.toml'),'[package]\nname="kaya-agent-observer"\nversion="0.1.0"\n');
  const bytes=Buffer.from([0xcf,0xfa,0xed,0xfe,0x0c,0,0,1,0,0,0,0]);writeFileSync(bin,bytes);chmodSync(bin,0o700);
  const sha256=createHash('sha256').update(bytes).digest('hex');writeFileSync(manifest,JSON.stringify({schema_version:1,version:'0.1.0',binary:'kaya-agent-observer',sha256}));
  assert.equal(nativeObserverArtifactValid(root),true);writeFileSync(bin,Buffer.from('bad'));chmodSync(bin,0o700);assert.equal(nativeObserverArtifactValid(root),false);
 }finally{rmSync(root,{recursive:true,force:true});}
});
