// 跨机授权卡接线:独立接线模块避免 setup 阶段把 peerSync 缓存进 module registry。
// 幂等(App 重挂载 / 测试重复调用不重复挂 listener)。

import { listen } from "@tauri-apps/api/event";
import {
  failPeerGrantsForDevice,
  handlePeerGrantResolvedEvent,
  handlePeerGrantSync,
  handlePeerRemoteGrantRequested,
  type PeerGrantResolvedPayload,
} from "./controlGrants";
import {
  onPeerDeviceOffline,
  onPeerGrantRequest,
  onPeerGrantSync,
} from "./peerSync";

let initGeneration = 0;
let initialized = false;
let initInFlight: Promise<void> | null = null;
let unlistenGrantResolved: (() => void) | null = null;
let unsubsPeerSync: Array<() => void> = [];

function clearPeerSyncUnsubs(): void {
  const prevUnsubs = unsubsPeerSync;
  unsubsPeerSync = [];
  for (const unsub of prevUnsubs) unsub();
}

/** 把跨机授权卡与终态处理器注册进 peerSync 槽位并订阅 `peer:grant-resolved`。 */
export function initPeerGrants(): Promise<void> {
  if (initialized) return Promise.resolve();
  if (initInFlight) return initInFlight;

  const myGeneration = ++initGeneration;
  clearPeerSyncUnsubs();

  unsubsPeerSync = [
    onPeerGrantRequest(handlePeerRemoteGrantRequested),
    onPeerGrantSync((frame, event) => {
      handlePeerGrantSync(frame, event);
      if (frame.action === "resolved") {
        const status = frame.status ?? "expired";
        void import("./handoffDispatch")
          .then((m) =>
            m.handleTodoPeerGrantResolved({
              grant_id: frame.grant_id,
              device_id: event.from_device_id,
              pane_id: frame.pane_id,
              agent_id: frame.agent_id,
              generation: frame.generation,
              resolution:
                status === "write_failed"
                  ? { status: "write_failed", code: frame.code ?? "internal" }
                  : { status },
            }),
          )
          .catch(() => {});
      }
    }),
    onPeerDeviceOffline((deviceId) => {
      failPeerGrantsForDevice(deviceId);
      void import("./handoffDispatch")
        .then((m) => m.failPendingTodoGrantsForDevice(deviceId))
        .catch(() => {});
    }),
  ];

  let listenPromise: Promise<() => void>;
  try {
    listenPromise = listen<PeerGrantResolvedPayload>("peer:grant-resolved", (event) => {
      if (myGeneration !== initGeneration) return;
      handlePeerGrantResolvedEvent(event.payload);
      void import("./handoffDispatch")
        .then((m) => m.handleTodoPeerGrantResolved(event.payload))
        .catch(() => {});
    });
  } catch (err) {
    if (myGeneration === initGeneration) {
      initGeneration += 1;
      initialized = false;
      clearPeerSyncUnsubs();
    }
    return Promise.reject(err);
  }

  const promise: Promise<void> = listenPromise.then(
    (unlisten) => {
      if (myGeneration !== initGeneration) {
        unlisten();
        return;
      }
      unlistenGrantResolved = unlisten;
      initialized = true;
      if (initInFlight === promise) initInFlight = null;
    },
    (err) => {
      if (myGeneration === initGeneration) {
        initGeneration += 1;
        initialized = false;
        if (initInFlight === promise) initInFlight = null;
        clearPeerSyncUnsubs();
      }
      throw err;
    },
  );
  initInFlight = promise;
  return promise;
}

/** 停止跨机授权监听并注销 peerSync 槽位；递增代际使在途旧注册自动解绑。 */
export function stopPeerGrants(): void {
  initGeneration += 1;
  initialized = false;
  initInFlight = null;
  const unlisten = unlistenGrantResolved;
  unlistenGrantResolved = null;
  unlisten?.();
  clearPeerSyncUnsubs();
}

/** 测试专用:重置幂等旗标并解绑监听。 */
export function __resetPeerGrantsForTests(): void {
  stopPeerGrants();
}
