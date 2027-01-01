// src/lib/imeState.ts — IME composition 状态机(纯函数,无 timer)
//
// 三态状态机驱动所有键盘 / beforeinput / composition 事件:
//   idle ─────────► composing ────────► justCommitted ───► idle
//     ▲                  │                     │              │
//     │                  └─────────────────────┘              │
//     │                       compositionend                 │
//     └──────────── blur / 非 Enter keydown ─────────────────┘
//
// 转换严格只由事件触发,无 setTimeout/clearTimeout。
//
// "justCommitted" 是 compositionend 之后的 post-commit guard 状态:
//   - compositionstart 在 justComitted 状态被吞掉(macOS WKWebView IME
//     commit 候选词后会立即自动 fire 一次无 user input 的 compositionstart)
//   - **Enter** 在 justComitted 状态走 `isFirstEnter` flag 二段式:
//     - 1st Enter(isFirstEnter=true)→ swallow(IME 同步 fire 的 keydown,
//       跟 iTerm2 / WezTerm 一致:输入"nihao" + Enter,PTY 看到"nihao"不是"nihao\\r")
//     - 2nd+ Enter(isFirstEnter=false)→ write \\r(用户主动 execute)
//     - state 在两种情况下都保持 justComitted(rapid Enter 支持 +
//       compositionend 还能 dedupe lastWrite,避免"clear"双写)
//   - 非 Enter 键 / beforeinput / blur 把 justComitted 转回 idle
//
// 设计动机(2026-07-01 调研):Alacritty / WezTerm / VSCode terminal /
// 主流 emulator 全部走 OS native IME 事件,纯事件驱动,无 timer。xterm.js
// 的 CompositionHelper.ts 用 setTimeout 兜底仅因为 Chromium 上
// compositionend.data 不可靠 — 我们绕开 xterm.js 直接走 WKWebView textarea
// 的 NSTextInputClient → W3C CompositionEvent,事件可靠,无需 timer。
//
// "lastData" 字段在所有状态下都存在:
//   - composing: 缓存 compositionupdate 的 data
//   - justCommitted: 缓存 rapid repeat 周期中 compositionupdate 的 data
//   - idle: 在 blur 中断 composition 后,compositionupdate 仍然能缓存
//     data,让 compositionend 写出 commit 文本(blur 不取消 lifecycle,
//     只 reset "用户焦点"状态)
//
// 平台评估(Windows 移植 Phase 3b,2026-08-24):
//   - 状态机主体是纯事件驱动,compositionstart/update/end 序列在
//     WebView2(Chromium)下可靠 fire,大部分分支天然跨平台:
//     beforeinput commit 路径的 lastWrite dedupe 本来就是为
//     "Chrome 等其他浏览器也 fire compositionend" 设计的(见 onBeforeInput)。
//   - 唯一确认需要平台门控的分支:justCommitted 的 1st Enter swallow
//     (macOS WKWebView 特有 —— IME 消费 Enter 触发 commit 后会同步
//     再 fire 一次 keydown Enter;Chromium 的 commit Enter keydown 在
//     composing 阶段已被吞,commit 后没有同步 keydown,不吞)。见 onKeyDown。
//   - 保守保留(Chromium 下无害,待 Windows 真机验证)的分支已在各自
//     位置标注:idle auto-fire compositionstart 吞掉、justCommitted
//     Delete/Backspace fast path。

import { isMacPlatform } from "./platform";
import { isManualCtrlCEvent } from "./terminalKeys";

/** IME composition 状态。所有 state 都带 lastData 用于 compositionend fallback。 */
export type ImState =
  | {
      kind: "idle";
      lastData: string;
      /**
       * 用户最近有真实键入(keydown 非 Enter / beforeinput 等)→ true,
       * 之后下一个 compositionstart 是用户主动开 IME session → 转 composing。
       * 没真实键入的 idle 期间 compositionstart 是 IME 自动 fire → 吞掉,
       * 不让 state 拉回 composing。
       */
      hasUserActivity: boolean;
    }
  | {
      kind: "composing";
      lastData: string;
      beforeinputWrote: boolean;
    }
  | {
      kind: "justCommitted";
      lastData: string;
      /**
       * 上一次 write 的数据(2026-07-02 加,WKWebView IME 修复):
       * WKWebView Chinese IME commit 走 beforeinput(insertText, isComposing=false)
       * **不 fire compositionend**。如果只在这里写,state 永远卡在 composing。
       * 解决:composing + insertText(isComposing=false) → write + 转 justCommitted,
       * 并把写入的数据记到 lastWrite。后续如果 compositionend 终于 fire 了(Chrome
       * 等其他浏览器),用 lastWrite 做 dedupe:composed === lastWrite → passthrough,
       * 避免双写。
       */
      lastWrite: string;
      /**
       * 1st Enter 是否被消费(2026-07-02 加,跟其他 terminal 行为对齐):
       * macOS WKWebView Chinese IME commit 时,IME 同步 fire 的 keydown Enter
       * 是 "被 IME 消费来 commit",**不**写 \r。用户期望跟 iTerm2 / WezTerm 一致:
       *   - 1st Enter:IME commit 触发,swallow,isFirstEnter=false
       *   - 2nd Enter:用户主动按,写 \r,state 保持 justCommitted(rapid Enter 支持)
       * — state 保持 justCommitted(不转 idle),这样 compositionend 还能 dedupe
       *   (lastWrite 还在 state 里),避免 "clear" 出现两次的 double-write 问题
       * — 不依赖 timestamp(测试难以模拟时间推进,也不需要 50ms 阈值判断)
       */
      isFirstEnter: boolean;
    };

/** 输入到 decide() 的事件 — composition / keydown / beforeinput / blur */
export type ImEvent =
  | { type: "compositionstart" }
  | { type: "compositionupdate"; data?: string }
  | { type: "compositionend"; data?: string }
  | {
      type: "keydown";
      key: string;
      code?: string;
      isComposing: boolean;
      modifiers: { ctrl: boolean; meta: boolean; alt: boolean };
    }
  | {
      type: "beforeinput";
      inputType: string;
      data: string;
      isComposing: boolean;
    }
  | { type: "blur" };

/** decide() 返回的动作 — caller 据此 dispatch writeToShell / preventDefault 等 */
export type ImDecision = {
  action: "swallow" | "write" | "passthrough" | "noop";
  /** 仅 action === "write" 时存在 */
  data?: string;
  /** 转换后的状态(caller 必须用这个作为新 state) */
  nextState: ImState;
};

export function initialState(): ImState {
  return { kind: "idle", lastData: "", hasUserActivity: false };
}

/**
 * 纯函数:根据当前 state + event 决定下一步动作 + 状态转换。
 * 不修改入参 state,返回新对象作为 nextState(参考 Redux 风格)。
 */
export function decide(state: ImState, event: ImEvent): ImDecision {
  switch (event.type) {
    case "compositionstart":
      return onCompositionStart(state);

    case "compositionupdate":
      return onCompositionUpdate(state, event.data);

    case "compositionend":
      return onCompositionEnd(state, event.data);

    case "keydown":
      return onKeyDown(state, event);

    case "beforeinput":
      return onBeforeInput(state, event);

    case "blur":
      return {
        action: "passthrough",
        nextState: { kind: "idle", lastData: "", hasUserActivity: false },
      };

    default: {
      const _exhaustive: never = event;
      void _exhaustive;
      return { action: "noop", nextState: state };
    }
  }
}

// ─── 内部 handler(纯函数)───────────────────────────────────────────────

function onCompositionStart(state: ImState): ImDecision {
  // justCommitted + compositionstart:IME 在 commit 后立即 fire 一次
  // compositionstart(无 user input)→ 吞掉,state 保持 justCommitted。
  // 注:hasUserActivity approach 不需要单独的 postCommitGuard — justCommitted
  // 状态下吞 compositionstart 是合理的(post-commit IME auto-fire 永远不会
  // 触发正常的 IME session,因为正常 session 由 user keydown 触发)。
  if (state.kind === "justCommitted") {
    return { action: "noop", nextState: state };
  }
  // idle 状态下区分 IME auto-fire vs 用户主动开 IME session:
  // - hasUserActivity=true:用户最近真实键入(keydown 非 Enter、beforeinput)
  //   → 下一个 compositionstart 是用户主动开 → 转 composing
  // - hasUserActivity=false:IME commit 后 IME 自动 fire 若干次 compositionstart
  //   来准备下一个候选 → 吞掉,不让 state 拉回 composing
  // 这样用户 IME commit "你好" 后,无论 IME 自动 fire 多少次 compositionstart,
  // state 都保持 idle,Delete / Enter 等键能正常操作 commit 的字符。
  //
  // Windows 移植 Phase 3b:保守保留,待 Windows 真机验证。auto-fire 是
  // macOS 中文 IME 的行为;Chromium 下 compositionstart 几乎都跟在真实
  // keydown 之后(hasUserActivity=true),本分支基本不命中,无害。
  if (state.kind === "idle") {
    if (!state.hasUserActivity) {
      return { action: "noop", nextState: state };
    }
    return {
      action: "passthrough",
      nextState: {
        kind: "composing",
        lastData: "",
        beforeinputWrote: false,
      },
    };
  }
  // composing → composing(重置 lastData + beforeinputWrote,新一轮 composition 开始)
  return {
    action: "passthrough",
    nextState: {
      kind: "composing",
      lastData: "",
      beforeinputWrote: false,
    },
  };
}

function onCompositionUpdate(
  state: ImState,
  data: string | undefined,
): ImDecision {
  if (typeof data !== "string") {
    return { action: "noop", nextState: state };
  }
  // composing / justCommitted / idle 都缓存 data,供 compositionend 使用
  return {
    action: "passthrough",
    nextState: { ...state, lastData: data },
  };
}

function onCompositionEnd(
  state: ImState,
  data: string | undefined,
): ImDecision {
  const composed =
    (typeof data === "string" && data) ||
    state.lastData ||
    "";

  // composing + end:写 data(if !beforeinputWrote)→ justCommitted(开启 post-commit guard)
  if (state.kind === "composing") {
    if (!state.beforeinputWrote && composed) {
      return {
        action: "write",
        data: composed,
        nextState: { kind: "justCommitted", lastData: "", lastWrite: composed, isFirstEnter: true },
      };
    }
    return {
      action: "passthrough",
      nextState: { kind: "justCommitted", lastData: "", lastWrite: "", isFirstEnter: true },
    };
  }

  // justCommitted + end:rapid repeat(10 个连续 composition 周期),
  // 写 data,保持 justCommitted(post-commit guard 维持)。
  // — 2026-07-02 加 dedupe:如果 composed === lastWrite(说明 commit 已经
  //   走 beforeinput 路径写过了),passthrough 不写,避免双写。
  // — 2026-07-02 加 isFirstEnter reset:每次进入 justCommitted(从新 commit),
  //   isFirstEnter 重新置 true,让下次的 1st Enter 重新被 swallow
  if (state.kind === "justCommitted") {
    if (composed) {
      if (composed === state.lastWrite) {
        return { action: "passthrough", nextState: state };
      }
      return {
        action: "write",
        data: composed,
        nextState: {
          kind: "justCommitted",
          lastData: "",
          lastWrite: composed,
          isFirstEnter: true,  // 新 commit,reset flag
        },
      };
    }
    return { action: "noop", nextState: state };
  }

  // idle + end:blur 中断了 composition,但 IME lifecycle 继续完成
  // (用户切走焦点期间 IME 在系统层继续运行)。写 data 进入 justCommitted。
  if (composed) {
    return {
      action: "write",
      data: composed,
      nextState: { kind: "justCommitted", lastData: "", lastWrite: composed, isFirstEnter: true },
    };
  }
  return { action: "noop", nextState: state };
}

function onKeyDown(
  state: ImState,
  event: Extract<ImEvent, { type: "keydown" }>,
): ImDecision {
  // composing + 任意 keydown → swallow(让 IME 消费)
  //
  // 注意:**不要**看 event.isComposing。WKWebView + macOS 在中文 IME
  // 输入后 isComposing 偶尔会卡在 true 不清零(W3C universal IME signal
  // 也有同样问题),旧版 encoder 用 isComposing 早 return 直接导致
  // Enter / Delete / Backspace 等 structural 键"假死"。我们只信
  // state 机器(composition 事件序列由 WKWebView 可靠 fire),不信
  // isComposing 这种单次事件标志。keyCode=229 兜底保留在 Terminal.tsx
  // 作为最后一道防线,但不在状态机里触发 swallow。
  if (state.kind === "composing") {
    // 手动 Ctrl+C(含中文 IME 的 key="Process"/"\x03" + code="KeyC")必须
    // 允许立即逃离 composing 状态并透传给 encodeKey,避免终端输入隔离后
    // 被中文 IME 吞掉无法解除。
    if (
      isManualCtrlCEvent({
        key: event.key,
        code: event.code,
        ctrlKey: event.modifiers.ctrl,
        altKey: event.modifiers.alt,
        metaKey: event.modifiers.meta,
      })
    ) {
      return {
        action: "passthrough",
        nextState: { kind: "idle", lastData: "", hasUserActivity: false },
      };
    }
    return { action: "swallow", nextState: state };
  }

  // justCommitted + Enter(无 modifier) → 1st Enter swallow,2nd+ Enter 写 \r
  // 2026-07-02 跟其他 terminal(iTerm2 / WezTerm)行为对齐:
  //   - 1st Enter:IME commit 同步 fire 的 keydown(IME 消费 Enter 触发
  //     commit),不应写 \r(否则跟其他 terminal 不一致,PTY 看到 "nihao\r"
  //     而不是 "nihao")。swallow + isFirstEnter=false
  //   - 2nd Enter:用户主动按下想执行命令,写 \r + 保持 justCommitted
  // 用 isFirstEnter flag 区分(不依赖时间戳,测试无需模拟时间推进):
  //   - isFirstEnter=true(IME commit 后的首次 Enter)→ swallow,isFirstEnter=false
  //   - isFirstEnter=false(用户主动 Enter)→ write \r,state 保持 justCommitted
  // state 保持 justCommitted 让 compositionend 还能 dedupe(lastWrite 还在
  // state 里),避免 "clear" 出现两次的 double-write 问题。
  if (
    state.kind === "justCommitted" &&
    event.key === "Enter" &&
    !event.modifiers.ctrl &&
    !event.modifiers.meta &&
    !event.modifiers.alt
  ) {
    // Windows 移植 Phase 3b:1st Enter swallow 是 macOS WKWebView 特有
    // workaround —— WKWebView 中文 IME 消费 Enter 触发 commit 后会**同步
    // 再 fire 一次 keydown Enter**,这次 keydown 不是用户意图,必须吞。
    // Chromium(WebView2)的事件序不同:commit 用的 Enter keydown 在
    // composing 阶段已经到达并被吞(keyCode 229 / isComposing=true),
    // commit 后不会再有同步 keydown —— 非 macOS 若保留 swallow,会把用户
    // commit 后第一次主动按的 Enter 误吃掉。故非 macOS 直接落 write \r。
    // macOS 路径(isMacPlatform()===true)判定与现状逐字节一致。
    if (state.isFirstEnter && isMacPlatform()) {
      // 1st Enter:IME commit 同步 keydown,swallow
      return {
        action: "swallow",
        nextState: { ...state, isFirstEnter: false },
      };
    }
    // 2nd+ Enter(macOS)/ 所有 Enter(非 macOS):用户主动 execute
    return {
      action: "write",
      data: "\r",
      nextState: state, // stay in justCommitted(post-commit guard + rapid Enter 支持)
    };
  }

  // justCommitted + Delete/Backspace(无 modifier) → write 字节,转 idle
  // 这是 2026-07-02 真机回归加的 fast path:macOS WKWebView Chinese IME
  // 在 post-commit selection mode 会吞掉 Backspace/Delete 的 keydown(用
  // 来做"清候选"等内部操作),走 passthrough → encodeKey() 路径在 IME
  // active 时 keydown 根本不到达 textarea,导致 1 次按键不生效(用户
  // 报告"中文 delete 需要按 3 次")。直接 write 字节绕过 encodeKey 二次
  // 进入,跟 Enter fast path 同思路。
  //
  // nextState 用 idle(不是 stay justCommitted) — 用户的"修正 commit 字符"
  // 操作已经完成,后续 IME 行为独立判断;不像 Enter 需要 stay 来保持
  // post-commit guard。hasUserActivity=false 让后续 IME auto-fire
  // compositionstart 继续被吞,不会让 state 拉回 composing。
  //
  // modifier 守卫:仅简单 structural key(无 ctrl/meta/alt)走 fast path。
  // Ctrl+Backspace = deleteWordBackward / Cmd+Delete = deleteHardLineForward
  // 等组合,字节序列不是单一 \x7f / \x1b[3~,留给 encodeKey 处理。
  //
  // Windows 移植 Phase 3b:保守保留,待 Windows 真机验证。「post-commit
  // 吞 Backspace/Delete keydown」是 WKWebView 行为;Chromium 下 keydown
  // 正常到达,走 passthrough → encodeKey 写的也是同一组字节(\x7f /
  // \x1b[3~),fast path 结果等价,无害。
  if (
    state.kind === "justCommitted" &&
    (event.key === "Backspace" || event.key === "Delete") &&
    !event.modifiers.ctrl &&
    !event.modifiers.meta &&
    !event.modifiers.alt
  ) {
    return {
      action: "write",
      data: event.key === "Backspace" ? "\x7f" : "\x1b[3~",
      nextState: {
        kind: "idle",
        lastData: "",
        hasUserActivity: false,
      },
    };
  }

  // justCommitted + non-Enter keydown → passthrough + idle(post-commit guard 结束)
  // hasUserActivity 根据按键类型决定:
  // - 字母键 → true(用户主动开新 IME session,后续 compositionstart 应转 composing)
  // - 控制键(其他方向键/Escape/F1-F12 等)→ false(用户操作 commit 后的
  //   文本,后续 IME auto-fire compositionstart 继续被吞)
  // 这样按字母键也能正常开新 IME session。
  if (state.kind === "justCommitted") {
    const isPrintableChar =
      event.key.length === 1 &&
      !event.modifiers.ctrl &&
      !event.modifiers.meta &&
      !event.modifiers.alt;
    return {
      action: "passthrough",
      nextState: {
        kind: "idle",
        lastData: "",
        hasUserActivity: isPrintableChar,
      },
    };
  }

  // idle + keydown:
  // - 字母键(a-z, A-Z)→ 用户主动开 IME session,设 hasUserActivity=true
  //   让后续 compositionstart 转 composing
  // - 控制键(Enter / Backspace / Delete / Escape / 方向键 / F1-F12)→
  //   用户操作已 commit 的文本,设 hasUserActivity=false 让 IME auto-fire
  //   compositionstart 继续被吞(避免 state 拉回 composing 后 keydown 被吞)
  //   触发 stuck detection 让用户操作立即生效
  if (state.kind === "idle") {
    const isPrintableChar =
      event.key.length === 1 &&
      !event.modifiers.ctrl &&
      !event.modifiers.meta &&
      !event.modifiers.alt;
    return {
      action: "passthrough",
      nextState: {
        ...state,
        hasUserActivity: isPrintableChar,
      },
    };
  }

  return { action: "passthrough", nextState: state };
}

function onBeforeInput(
  state: ImState,
  event: Extract<ImEvent, { type: "beforeinput" }>,
): ImDecision {
  // composing + insertText + isComposing=true → IME 预编辑片段,跳过
  if (
    state.kind === "composing" &&
    event.inputType === "insertText" &&
    event.isComposing
  ) {
    return { action: "noop", nextState: state };
  }

  // composing + insertText + isComposing=false → write data + 转 justCommitted
  // 这是 WKWebView Chinese IME commit 的关键路径(2026-07-02 真机回归发现):
  // WKWebView 把 commit 走 beforeinput(insertText, isComposing=false),但
  // **不 fire compositionend**。如果只在这里写 + 保持 composing,state 永远
  // 卡在 composing,用户后续按 Delete/Backspace 都被守卫吞,需要 3 次强制
  // reset 才能写(用户 2026-07-02 真机报告)。修复:直接转 justCommitted,
  // 让 Delete/Backspace fast path(justCommitted + Delete → write \x1b[3~)
  // 立即生效。
  //
  // 行为:无论 IME 处于哪种模式(convert / pass-through),这里都写 IME 提交
  // 的内容到 PTY。这是跟其他 terminal(iTerm2 / WezTerm / VSCode terminal)
  // 一致的行为:
  //   - convert 模式:IME fire insertText with Chinese("你好")→ 写"你好"
  //   - pass-through 模式:IME fire insertText with pinyin("nihao")→ 写"nihao"
  // 早期尝试加 ASCII 守卫把 pass-through 模式的 pinyin noop 掉(不让 pinyin
  // 漏到 PTY),但用户反馈这跟其他 terminal 行为不一致,要求恢复标准行为。
  //
  // Dedupe:Chrome 等其他浏览器在 commit 路径上也会 fire compositionend,
  // 可能跟我们的写重复。lastWrite 记录刚写的数据,compositionend 处理时
  // composed === lastWrite → passthrough(详见 onCompositionEnd)。
  // 此外,IME 会在 beforeinput 之后同步 fire 一个 input event(同 data),
  // Terminal.tsx 的 input handler 有 justCommitted + insertText 守卫跳过
  // 这个 duplicate,防止 double-write。
  //
  // Windows 移植 Phase 3b:本分支跨平台安全,保留 —— Chromium 的 IME
  // commit 同样走 beforeinput(insertText, isComposing=false),随后
  // fire 的 compositionend 由 lastWrite dedupe 掉,不会双写。
  // 待 Windows 真机验证(中文 IME 在 WebView2 的实测事件序)。
  if (
    state.kind === "composing" &&
    event.inputType === "insertText" &&
    !event.isComposing
  ) {
    return {
      action: "write",
      data: event.data,
      nextState: {
        kind: "justCommitted",
        lastData: "",
        lastWrite: event.data,
        isFirstEnter: true,
      },
    };
  }

  // composing + 其他 inputType → noop(让 IME 处理删除/编辑)
  if (state.kind === "composing") {
    return { action: "noop", nextState: state };
  }

  // justCommitted + insertText(isComposing=false) → write data + idle
  // 中文 IME commit 后用户开始打英文/标点 — 转回 idle 让后续事件正常处理。
  if (
    state.kind === "justCommitted" &&
    event.inputType === "insertText" &&
    !event.isComposing
  ) {
    return {
      action: "write",
      data: event.data,
      nextState: {
        kind: "idle",
        lastData: "",
        hasUserActivity: true, // beforeinput 是用户真实活动
      },
    };
  }

  // justCommitted + 其他 inputType → noop(继续保留 post-commit guard,
  // 让后续 Enter 仍能写 \r)
  if (state.kind === "justCommitted") {
    return { action: "noop", nextState: state };
  }

  // idle + insertText(isComposing=false) → write data,设 hasUserActivity
  if (event.inputType === "insertText" && !event.isComposing) {
    return {
      action: "write",
      data: event.data,
      nextState: {
        kind: "idle",
        lastData: "",
        hasUserActivity: true,
      },
    };
  }

  // 其他 idle 情况(passthrough),保留 hasUserActivity
  if (state.kind === "idle") {
    return {
      action: "passthrough",
      nextState: {
        kind: "idle",
        lastData: state.lastData,
        hasUserActivity: state.hasUserActivity,
      },
    };
  }
  // 不应到达这里(其他 state 在前面已处理)
  return { action: "noop", nextState: state };
}