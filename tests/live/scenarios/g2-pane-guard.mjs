// 仅存于一次 dev:verify 进程。按 pane 永久保守排除未证收尾的写意图。
const KEYS=['pane_id','agent_id','session_id','generation'];
const id=(value)=>typeof value==='string' && /^[A-Za-z0-9_.:-]{1,128}$/.test(value);
const valid=(identity)=>identity && KEYS.every((key)=>id(identity[key]));
const same=(expected,actual)=>valid(actual) && KEYS.every((key)=>actual[key]===expected[key]);
const RESTORATIONS=new Set(['marker_erased','submitted_recovered','cancelled_recovered','pane_closed']);
const REASONS=new Set(['write_unverified','draft_unproven','cleanup_failed','identity_missing','request_unconfirmed','scope_changed','restoration_unproven','cancelled','probe_failed','cleanup_unconfirmed']);
async function bounded(fn) {
  let timer;
  try {return await Promise.race([Promise.resolve().then(fn),new Promise((resolve)=>{timer=setTimeout(()=>resolve(null),5000);})]);}
  finally {clearTimeout(timer);}
}

export function createG2PaneGuard() {
  const entries=new Map();
  let quarantined=false;
  return Object.freeze({
    available(pane) {return !quarantined && id(pane) && !entries.has(pane);},
    acquire(identity) {
      if (quarantined || !valid(identity) || entries.has(identity.pane_id)) return null;
      const lease=Object.freeze({});
      entries.set(identity.pane_id,{lease,identity:Object.fromEntries(KEYS.map((key)=>[key,identity[key]])),releasing:false,sealed:false,reason:'write_unverified'});
      return lease;
    },
    owns(lease,identity) {
      if (quarantined || !valid(identity)) return false;
      const entry=entries.get(identity.pane_id);
      return !!entry && entry.lease===lease && !entry.releasing && !entry.sealed && same(entry.identity,identity);
    },
    exclude(lease,reason) {
      if (!REASONS.has(reason)) return false;
      const entry=[...entries.values()].find((value)=>value.lease===lease);
      if (!entry || entry.sealed) return false;
      entry.reason=reason;entry.sealed=true;return true;
    },
    quarantine(reason='cleanup_unconfirmed') {
      const code=REASONS.has(reason)?reason:'cleanup_unconfirmed';
      quarantined=true;
      for (const entry of entries.values()) {
        entry.sealed=true;
        entry.reason=code;
      }
      return true;
    },
    async release(lease,{restoration,verifyRestoration,observe,noRequests}={}) {
      const pair=[...entries.entries()].find(([,entry])=>entry.lease===lease);
      if (!pair) return false;
      const [pane,entry]=pair;
      if (quarantined || entry.sealed) return false;
      if (entry.releasing || !RESTORATIONS.has(restoration) || typeof verifyRestoration!=='function' || typeof observe!=='function' || typeof noRequests!=='function') {
        entry.sealed=true;entry.reason='restoration_unproven';return false;
      }
      entry.releasing=true;
      try {
        if (await bounded(verifyRestoration)!==true) return false;
        const first=await bounded(observe);
        if (!same(entry.identity,first) || first.empty!==true || await bounded(noRequests)!==true) return false;
        const second=await bounded(observe);
        if (!same(entry.identity,second) || second.empty!==true || await bounded(noRequests)!==true || await bounded(verifyRestoration)!==true) return false;
        if (quarantined || entries.get(pane)!==entry || entry.sealed) return false;
        entries.delete(pane);
        return true;
      } catch {return false;} finally {
        entry.releasing=false;
        if (entries.get(pane)===entry && !entry.sealed) {entry.sealed=true;entry.reason=quarantined?'cleanup_unconfirmed':'restoration_unproven';}
      }
    },
    counts() {
      const reasons={};
      for (const entry of entries.values()) reasons[entry.reason]=(reasons[entry.reason]??0)+1;
      return quarantined ? {excluded:entries.size,reasons,quarantined:true} : {excluded:entries.size,reasons};
    },
  });
}

export function createG2RunContext() {
  const guard=createG2PaneGuard();
  let setup=null;
  return Object.freeze({
    forScenario(id) {
      if (id === 'g2-setup') return {
        g2PaneGuard: guard,
        registerG2Setup({epoch, bindings}) {
          if (setup !== null || typeof epoch !== 'string' || !Array.isArray(bindings) || bindings.length !== 8) return false;
          setup = Object.freeze({epoch, bindings: Object.freeze(bindings.map((row) => Object.freeze({...row})))});
          return true;
        },
      };
      return typeof id==='string' && id.startsWith('g2-') ? {g2PaneGuard:guard, g2Setup:setup} : {};
    },
    allows(id) {
      if (typeof id!=='string') return false;
      const status=guard.counts();
      if (status.quarantined) return false;
      if (!id.startsWith('g2-')) return status.excluded===0;
      if (id==='g2-setup' || id==='g2-native-setup' || id==='g2-native-wait-probe' || id==='g2-injected-gap-probe' || id==='g2-injected-conflict-probe') return status.excluded===0;
      if (id==='g2-slow-start' || id==='g2-cold-start') return status.excluded===0;
      return ['g2-fixture-probe','g2-input-edit','g2-draft-diagnostic','g2-sample','g2-interrupt-probe','g2-wait-probe','g2-failure-retry'].includes(id);
    },
    quarantine(reason='cleanup_unconfirmed') {return guard.quarantine(reason);},
    counts() {return guard.counts();},
  });
}

// 仅在场景提供独立的清理/提交结果后，才复验原范围、空输入与网络收尾。
export async function releaseG2Pane({guard,lease,identity,restoration,restoreProof,verify,ready,noRequests}) {
  if (!guard?.owns(lease,identity)) {guard?.exclude(lease,'identity_missing');return false;}
  if (typeof restoreProof!=='function' || typeof verify!=='function' || typeof ready!=='function' || typeof noRequests!=='function') {guard.exclude(lease,'restoration_unproven');return false;}
  return guard.release(lease,{restoration,verifyRestoration:restoreProof,
    observe:async()=>await verify() && await ready()?{...identity,empty:true}:null,noRequests});
}

// 只读身份核验与写许可分离：释放复核期间禁止写入，但仍须能读原范围。
export function guardedScopeChecks({guard,lease,identity,probe}) {
  return Object.freeze({
    read:async()=>await probe()===true,
    write:async()=>guard.owns(lease(),identity) && await probe()===true,
  });
}
