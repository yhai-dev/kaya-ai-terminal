// 仅 supervisor 使用；不写目录，不输出 HOME、配置或其他用户数据。
import {lstatSync,readFileSync,realpathSync} from 'node:fs';
import {createHash} from 'node:crypto';
import {isAbsolute,join,resolve} from 'node:path';
const underHome=[['.kimi-code','config.toml'],['.codex','hooks.json'],['.claude','settings.json'],['.config','opencode','plugins','kaya-observation.js'],['.kaya','agent-observation'],['.local','share'],['.cache'],['tmp']];
function noSymlink(root,parts) {
 let path=root;
 for(let i=0;i<parts.length;i++) {
  path=join(path,parts[i]);let st;
  try{st=lstatSync(path);}catch(error){return error?.code==='ENOENT';}
  if(st.isSymbolicLink() || (i<parts.length-1 && !st.isDirectory()))return false;
 }
 return true;
}
export function nativeSetupProfileSafe(profile,manifest,realHome) {
 try {
  if(typeof realHome!=='string'||!isAbsolute(realHome))return false;
  if(!profile||profile.mode!=='run'||!manifest||manifest.mode!=='run'||!/^[a-f0-9]{12}$/.test(profile.id??'')||!/^[a-f0-9]{12}$/.test(profile.checkoutId??'')||manifest.run_id!==profile.id||manifest.checkout_id!==profile.checkoutId||manifest.project_root!==profile.projectRoot||manifest.identifier!==`com.kaya.dev.${profile.id}`||profile.identifier!==manifest.identifier||!Array.isArray(manifest.features)||(!manifest.features.includes('isolated-test')||!manifest.features.includes('mock-auth')))return false;
  const trusted=resolve(realHome);const expectedRoot=join(trusted,'.kaya-dev-home','runs',profile.checkoutId,profile.id),home=join(expectedRoot,'home');
  if(profile.root!==expectedRoot||profile.home!==home||manifest.dirs?.root!==expectedRoot||manifest.dirs?.home!==home||profile.env?.HOME!==home||profile.env.USERPROFILE!==home||profile.env.KAYA_DEV_PROFILE_ID!==profile.id||profile.env.KAYA_VERIFY_MANIFEST!==join(expectedRoot,'runtime.json') || profile.targetDir!==join(trusted,'.kaya-dev-home','targets',profile.checkoutId) || manifest.dirs?.target!==profile.targetDir || profile.env.CARGO_TARGET_DIR!==profile.targetDir || profile.env.TMPDIR!==join(home,'tmp'))return false;
  for(const [key,parts] of Object.entries({KIMI_CODE_HOME:['.kimi-code'],CODEX_HOME:['.codex'],CLAUDE_CONFIG_DIR:['.claude'],XDG_CONFIG_HOME:['.config'],XDG_DATA_HOME:['.local','share'],XDG_CACHE_HOME:['.cache']}))if(profile.env[key]!==join(home,...parts))return false;
  const rp=realpathSync(trusted);
  if(!noSymlink(rp,['.kaya-dev-home','runs',profile.checkoutId,profile.id,'home']))return false;
  const physicalHome=join(rp,'.kaya-dev-home','runs',profile.checkoutId,profile.id,'home');
  if(realpathSync(home)!==physicalHome)return false;
  return underHome.every((path)=>noSymlink(physicalHome,path));
 }catch{return false;}
}

// 只验证真实资源二进制、架构与 manifest/仓库版本；不运行 helper 或声称从源码构建。
export function nativeObserverArtifactValid(projectRoot) {
 try {
  if(typeof projectRoot!=='string'||!isAbsolute(projectRoot))return false;
  const dir=join(projectRoot,'src-tauri','resources','agent-observation'),binary=join(dir,'kaya-agent-observer'),manifest=join(dir,'manifest.json');
  const binStat=lstatSync(binary),metaStat=lstatSync(manifest);
  if(!binStat.isFile()||binStat.isSymbolicLink()||!metaStat.isFile()||metaStat.isSymbolicLink()||!(binStat.mode&0o111)||binStat.size<12||binStat.size>32*1024*1024||metaStat.size>4096)return false;
  const spec=JSON.parse(readFileSync(manifest,'utf8'));
  const cargo=readFileSync(join(projectRoot,'crates','kaya-agent-observer','Cargo.toml'),'utf8');
  const pkg=cargo.split(/^\[/m).find((block)=>/^package\]/.test(block))??'';
  const version=pkg.match(/^\s*version\s*=\s*"([0-9]+(?:\.[0-9]+)+)"\s*(?:#.*)?$/m)?.[1];
  if(spec?.schema_version!==1||spec.binary!=='kaya-agent-observer'||!version||spec.version!==version||typeof spec.sha256!=='string'||!/^[a-f0-9]{64}$/.test(spec.sha256))return false;
  const bytes=readFileSync(binary);
  if(bytes.length!==binStat.size||bytes.readUInt32LE(0)!==0xfeedfacf||bytes.readUInt32LE(4)!==0x0100000c)return false;
  return createHash('sha256').update(bytes).digest('hex')===spec.sha256;
 }catch{return false;}
}
