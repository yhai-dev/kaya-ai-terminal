import { beforeEach, describe, expect, it } from "vitest";
import { clearPeerNativeObservationDevice, clearPeerNativeObservations, peerNativeObservationFor, peerStateProjectionFor, updatePeerNativeObservation, updatePeerStateProjection } from "../peerNativeObservationStore";
const summary={activity:"idle",last_turn_observation:"interrupted_reported",observation_health:"observed",pending_permission_count:1,pending_input_count:0,background_count:2,background_completeness:"partial",observed_at_ms:10};
/** 窄化投影最小 fixture:只含枚举 / 计数 / 健康,不含 runtime 或身份。 */
const state={activity:"running",turn:"running",pending_permission_count:1,pending_input_count:0,pending_permission_state:"reported_pending",pending_input_state:"unknown",pending_conflict:false,background_count:0,background_completeness:"unknown",background_health:"unknown",channel_screen:"fresh",channel_native_hook:"unknown",activity_source:"screen",activity_confidence:"observed",activity_health:"fresh",activity_conflict:false,activity_observed_at_ms:10};
beforeEach(clearPeerNativeObservations);
it("binds native summary to the original source and exact generation",()=>{
  updatePeerNativeObservation("device-a","tab","codex","123:456",1,summary);
  expect(peerNativeObservationFor("device-a","tab","codex","123:456")).toEqual(summary);
  expect(peerNativeObservationFor("device-b","tab","codex","123:456")).toBeUndefined();
  expect(peerNativeObservationFor("device-a","tab","codex","123:789")).toBeUndefined();
});
it("drops unknown data and impossible counts",()=>{
  updatePeerNativeObservation("device-a","tab","codex","123:456",1,{...summary,prompt:"secret",native_turn_id:"sensitive"});
  expect(peerNativeObservationFor("device-a","tab","codex","123:456")).toEqual(summary);
  updatePeerNativeObservation("device-a","tab","codex","123:456",1,{...summary,pending_permission_count:129});
  expect(peerNativeObservationFor("device-a","tab","codex","123:456")).toBeUndefined();
});
it("disconnect or explicit missing projection clears old facts",()=>{
  updatePeerNativeObservation("device-a","tab","codex","123:456",1,summary);clearPeerNativeObservationDevice("device-a");
  expect(peerNativeObservationFor("device-a","tab","codex","123:456")).toBeUndefined();
  updatePeerNativeObservation("device-a","tab","codex","123:456",1,summary);updatePeerNativeObservation("device-a","tab","codex","123:456",1,undefined);
  expect(peerNativeObservationFor("device-a","tab","codex","123:456")).toBeUndefined();
});
it("old peers and absent generation cannot establish native facts",()=>{
  updatePeerNativeObservation("device-a","tab","codex",undefined,1,summary);
  updatePeerNativeObservation("device-a","tab","codex","123:456",undefined,summary);
  expect(peerNativeObservationFor("device-a","tab","codex","123:456")).toBeUndefined();
});
it("ages to unknown without erasing the reported interruption", async()=>{
  const { vi }=await import("vitest");
  const { subscribePeerNativeObservation }=await import("../peerNativeObservationStore");
  vi.useFakeTimers();
  const unsubscribe=subscribePeerNativeObservation(()=>{});
  updatePeerNativeObservation("device-a","tab","codex","123:456",1,summary);
  vi.advanceTimersByTime(31_000);
  expect(peerNativeObservationFor("device-a","tab","codex","123:456")).toMatchObject({activity:"unknown",observation_health:"stale",last_turn_observation:"interrupted_reported"});
  updatePeerNativeObservation("device-a","tab","codex","123:456",1,summary);
  expect(peerNativeObservationFor("device-a","tab","codex","123:456")?.observation_health).toBe("stale");
  unsubscribe();vi.useRealTimers();
});
describe("peer 统一投影最小摘要",()=>{
  it("screen-only projection binds to the exact generation without native facts",()=>{
    updatePeerStateProjection("device-a","tab","codex","123:456",1,state);
    expect(peerStateProjectionFor("device-a","tab","codex","123:456")).toEqual(state);
    expect(peerStateProjectionFor("device-a","tab","codex","123:789")).toBeUndefined();
    expect(peerNativeObservationFor("device-a","tab","codex","123:456")).toBeUndefined();
    clearPeerNativeObservationDevice("device-a");
    expect(peerStateProjectionFor("device-a","tab","codex","123:456")).toBeUndefined();
  });
  it("absent native projection does not erase the screen summary and vice versa",()=>{
    updatePeerStateProjection("device-a","tab","codex","123:456",1,state);
    updatePeerNativeObservation("device-a","tab","codex","123:456",1,summary);
    // 新端帧缺屏幕投影(native 仍在)→ native 保留，屏幕摘要被本帧清除。
    updatePeerStateProjection("device-a","tab","codex","123:456",1,undefined);
    expect(peerNativeObservationFor("device-a","tab","codex","123:456")).toEqual(summary);
    expect(peerStateProjectionFor("device-a","tab","codex","123:456")).toBeUndefined();
    // 旧端帧缺 native(schema 缺失)→ 只清 native 部分，屏幕摘要保留。
    updatePeerStateProjection("device-a","tab","codex","123:456",1,state);
    updatePeerNativeObservation("device-a","tab","codex","123:456",1,undefined);
    expect(peerNativeObservationFor("device-a","tab","codex","123:456")).toBeUndefined();
    expect(peerStateProjectionFor("device-a","tab","codex","123:456")).toEqual(state);
  });
  it("drops unknown fields and rejects impossible counts or old peers",()=>{
    // 多余未知字段(runtime / 身份)被窄化丢弃,不毒化摘要。
    updatePeerStateProjection("device-a","tab","codex","123:456",1,{...state,runtime:{model:"secret"},identity:{generation:"123:456"},writer_epoch:"x"});
    expect(peerStateProjectionFor("device-a","tab","codex","123:456")).toEqual(state);
    // 计数超界 → 整键丢弃。
    updatePeerStateProjection("device-a","tab","codex","123:456",1,{...state,pending_permission_count:129});
    expect(peerStateProjectionFor("device-a","tab","codex","123:456")).toBeUndefined();
    // 未知枚举 → 整键丢弃。
    updatePeerStateProjection("device-a","tab","codex","123:456",1,{...state,activity:"future-state"});
    expect(peerStateProjectionFor("device-a","tab","codex","123:456")).toBeUndefined();
    // 旧端(无 schema)与缺 generation 不能建立屏幕摘要。
    updatePeerStateProjection("device-a","tab","codex","123:456",undefined,state);
    updatePeerStateProjection("device-a","tab","codex",undefined,1,state);
    expect(peerStateProjectionFor("device-a","tab","codex","123:456")).toBeUndefined();
  });
  it("dedups identical frames and ages out without treating unknown as idle", async()=>{
    const { vi }=await import("vitest");
    const { subscribePeerNativeObservation }=await import("../peerNativeObservationStore");
    vi.useFakeTimers();
    let emissions=0;
    const unsubscribe=subscribePeerNativeObservation(()=>{emissions+=1;});
    updatePeerStateProjection("device-a","tab","codex","123:456",1,state);
    updatePeerStateProjection("device-a","tab","codex","123:456",1,state);
    expect(emissions).toBe(1);
    expect(peerStateProjectionFor("device-a","tab","codex","123:456")).toEqual(state);
    // 30s 无刷新 → 屏幕摘要过期不再展示(不把 unknown 当空闲)。
    vi.advanceTimersByTime(31_000);
    expect(peerStateProjectionFor("device-a","tab","codex","123:456")).toBeUndefined();
    unsubscribe();vi.useRealTimers();
  });
  it("expiry timer removes the expired state half with notify; native-only entries untouched", async()=>{
    const { vi }=await import("vitest");
    const { subscribePeerNativeObservation }=await import("../peerNativeObservationStore");
    vi.useFakeTimers();
    let emissions=0;
    const unsubscribe=subscribePeerNativeObservation(()=>{emissions+=1;});
    updatePeerStateProjection("device-a","tab","codex","123:456",1,state);
    expect(emissions).toBe(1);
    // 30s 内不得过期、不得因过期额外 notify。
    vi.advanceTimersByTime(29_000);
    expect(peerStateProjectionFor("device-a","tab","codex","123:456")).toEqual(state);
    expect(emissions).toBe(1);
    // 过期:timer 摘除 state 半区并恰好 notify 一次;getter 立即不返回。
    vi.advanceTimersByTime(2_000);
    expect(peerStateProjectionFor("device-a","tab","codex","123:456")).toBeUndefined();
    expect(emissions).toBe(2);
    // native-only 条目不受 state 过期影响(degraded 不触发 native aging)。
    const nativeSummary={...summary,observation_health:"degraded" as const};
    updatePeerNativeObservation("device-b","tab","codex","123:456",1,nativeSummary);
    vi.advanceTimersByTime(31_000);
    expect(peerNativeObservationFor("device-b","tab","codex","123:456")).toEqual(nativeSummary);
    unsubscribe();vi.useRealTimers();
  });
  it("re-announced fresh state after expiry is accepted and notified", async()=>{
    const { vi }=await import("vitest");
    const { subscribePeerNativeObservation }=await import("../peerNativeObservationStore");
    vi.useFakeTimers();
    let emissions=0;
    const unsubscribe=subscribePeerNativeObservation(()=>{emissions+=1;});
    updatePeerStateProjection("device-a","tab","codex","123:456",1,state);
    vi.advanceTimersByTime(31_000);
    expect(peerStateProjectionFor("device-a","tab","codex","123:456")).toBeUndefined();
    // 过期后同内容重发必须被接受(不被 dedup 误杀),并 notify 渲染。
    updatePeerStateProjection("device-a","tab","codex","123:456",1,state);
    expect(peerStateProjectionFor("device-a","tab","codex","123:456")).toEqual(state);
    expect(emissions).toBe(3);
    unsubscribe();vi.useRealTimers();
  });
  it("preserves valid capability evidence rows exactly and drops unknown keys or malformed rows",()=>{
    const evidence={turn_end:{state:"degraded" as const,last_observed_at_ms:5,reason_code:"invalid_payload"}};
    updatePeerStateProjection("device-a","tab","codex","123:456",1,{...state,capability_evidence:{
      ...evidence,
      // 未知能力键不得进入投影。
      future_capability:{state:"observed" as const,last_observed_at_ms:1},
      // 行状态枚举越界 → 整行丢弃。
      turn_failure:{state:"bogus" as const,last_observed_at_ms:1},
      // 未知 reason 短码 → 整行丢弃。
      background:{state:"unsupported" as const,last_observed_at_ms:1,reason_code:"mystery"},
    }});
    expect(peerStateProjectionFor("device-a","tab","codex","123:456")).toEqual({...state,capability_evidence:evidence});
    // 全部行非法 → 字段缺省,投影其余部分保留。
    updatePeerStateProjection("device-a","tab","codex","123:456",1,{...state,capability_evidence:{bad:{state:"nope",last_observed_at_ms:1}}});
    expect(peerStateProjectionFor("device-a","tab","codex","123:456")).toEqual(state);
    // capability_evidence 非对象 → 字段缺省,不毒化投影。
    updatePeerStateProjection("device-a","tab","codex","123:456",1,{...state,capability_evidence:"nope"});
    expect(peerStateProjectionFor("device-a","tab","codex","123:456")).toEqual(state);
  });
});
