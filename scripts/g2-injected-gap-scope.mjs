// Read-only verification of run ownership, without any native observer dependency.
import {lstatSync,realpathSync} from 'node:fs';
import {isAbsolute,join,resolve} from 'node:path';
function directoriesWithoutSymlinks(root,parts) {
 let current=root;
 for(const part of parts){current=join(current,part);const st=lstatSync(current);if(st.isSymbolicLink()||!st.isDirectory())return false;}
 return true;
}
function injectedProfileSafe(profile,manifest,realHome,scenario) {
 try {
  if(typeof realHome!=='string'||!isAbsolute(realHome)||!profile||profile.mode!=='run'||!manifest||manifest.mode!=='run'||!/^[a-f0-9]{12}$/.test(profile.id??'')||!/^[a-f0-9]{12}$/.test(profile.checkoutId??'')||manifest.run_id!==profile.id||manifest.checkout_id!==profile.checkoutId||manifest.project_root!==profile.projectRoot||manifest.identifier!==`com.kaya.dev.${profile.id}`||profile.identifier!==manifest.identifier||!Array.isArray(manifest.features)||!manifest.features.includes('isolated-test')||!manifest.features.includes('mock-auth')||!Array.isArray(manifest.scenarios)||manifest.scenarios.filter(v=>v===scenario).length!==1||manifest.scenarios.some(v=>['g2-injected-gap-probe','g2-injected-conflict-probe'].includes(v)&&v!==scenario))return false;
  const trusted=resolve(realHome),root=join(trusted,'.kaya-dev-home','runs',profile.checkoutId,profile.id),home=join(root,'home'),target=join(trusted,'.kaya-dev-home','targets',profile.checkoutId),env=profile.env;
  if(profile.root!==root||profile.home!==home||profile.targetDir!==target||manifest.dirs?.root!==root||manifest.dirs?.home!==home||manifest.dirs?.target!==target||!env||env.HOME!==home||env.USERPROFILE!==home||env.KAYA_DEV_PROFILE_ID!==profile.id||env.KAYA_VERIFY_MANIFEST!==join(root,'runtime.json')||env.CARGO_TARGET_DIR!==target||env.TMPDIR!==join(home,'tmp'))return false;
  for(const [key,parts] of Object.entries({KIMI_CODE_HOME:['.kimi-code'],CODEX_HOME:['.codex'],CLAUDE_CONFIG_DIR:['.claude'],XDG_CONFIG_HOME:['.config'],XDG_DATA_HOME:['.local','share'],XDG_CACHE_HOME:['.cache']}))if(env[key]!==join(home,...parts))return false;
  const physicalRoot=realpathSync(trusted),parts=['.kaya-dev-home','runs',profile.checkoutId,profile.id,'home'];
  return directoriesWithoutSymlinks(physicalRoot,parts)&&realpathSync(home)===join(physicalRoot,...parts);
 }catch{return false;}
}
export const injectedGapProfileSafe=(p,m,h)=>injectedProfileSafe(p,m,h,'g2-injected-gap-probe');
export const injectedConflictProfileSafe=(p,m,h)=>injectedProfileSafe(p,m,h,'g2-injected-conflict-probe');
