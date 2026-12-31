#!/usr/bin/env node
/**
 * Vendored fixes for the pinned `@xterm/xterm 6.1.0-beta.300` bundles
 * (round-143 upgrade) and `@xterm/addon-webgl 0.20.0-beta.297` bundles
 * (M1, kaya-mem-leak T1). The published bundles are minified; every patch
 * keys on minified-code markers and derives local minified variable names
 * from the bundle itself. Each patch THROWS if its marker pattern is not
 * found, so an xterm version bump that invalidates it fails loudly instead
 * of silently rotting. Each patch is idempotent (keyed on its own marker),
 * so a partially-patched bundle from an older postinstall run converges on
 * re-run; a marker that survives without its full inserted shape is treated
 * as a corrupted bundle and throws instead of being skipped.
 *
 * Patches (see each apply* function for the full root-cause write-up):
 *   - #6063        Buffer.resize row-grow viewport invariant (round-143; bounded + ybase clamp)
 *   - #6046        ED 3 scrollback trim resets isUserScrolling  (round-148)
 *   - drift        capped-scrollback drift re-follows at ydisp 0 (round-148)
 *   - empty-maxlen Buffer.resize shrinks empty alt buffer maxLength
 *   - atlas        AtlasPage.clear() glyph retention + merge    (kaya-mem-leak T1)
 *                  empty-page / _activePages reuse
 *
 * Wiring: `postinstall` in package.json — a fresh `npm install` re-applies
 * the whole set. Regression locks: src/lib/__tests__/xtermResizeInvariant.test.ts
 * (#6063), src/lib/__tests__/xtermScrollFollow.test.ts (#6046 + drift),
 * src/lib/__tests__/webglAtlasMemory.test.ts (atlas),
 * scripts/patch-xterm.test.mjs (patch mechanism: both artifacts, idempotence,
 * anchor drift).
 */
import { readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath, pathToFileURL } from "node:url";
import { dirname, resolve, relative, isAbsolute } from "node:path";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");

/** @xterm/xterm bundles —— 既有三个补丁(#6063 / #6046 / drift)。 */
const XTERM_TARGETS = [
  "node_modules/@xterm/xterm/lib/xterm.mjs",
  "node_modules/@xterm/xterm/lib/xterm.js",
  "node_modules/@xterm/headless/lib-headless/xterm-headless.mjs",
  "node_modules/@xterm/headless/lib-headless/xterm-headless.js",
];

/** @xterm/addon-webgl bundles —— M1 atlas 补丁(.mjs 与 .js 两个产物都必须打)。 */
const WEBGL_TARGETS = [
  "node_modules/@xterm/addon-webgl/lib/addon-webgl.mjs",
  "node_modules/@xterm/addon-webgl/lib/addon-webgl.js",
];

/**
 * End of the rows-shrink loop body (`?this.lines.pop():(this.ybase++,this.ydisp++)`)
 * plus the `;` that closes the for statement. The invariant-restore while loop
 * is inserted right AFTER this anchor (a no-op when the invariant already holds).
 */
const SHRINK_TAIL_RE = /this\.lines\.pop\(\):\(this\.ybase\+\+,this\.ydisp\+\+\)\);/;

/** `for(let x = this._rows; x > newRows; x--)` — captures newRows var name. */
const SHRINK_FOR_RE = /else for\(let [A-Za-z_$]+=this\._rows;[A-Za-z_$]+>([A-Za-z_$]+);[A-Za-z_$]+--\)/;

/** `this.lines.push(new BufferLine(this._stringCache, cols, nullCell, !1))`. */
const PUSH_RE = /this\.lines\.push\(new ([A-Za-z_$][A-Za-z_$.]*)\(this\._stringCache,([A-Za-z_$]+),([A-Za-z_$]+),!1\)\)/;

/**
 * xtermjs/xterm.js#6063: `Buffer.resize`'s row-grow path can leave viewport
 * rows with NO live `BufferLine` when rows grow while `ybase > 0` and the
 * buffer's logical `lines.length` has dropped below `ybase + rows` (a state
 * masked by stale `CircularList` backing slots). Symptom in yunhou-terminal:
 * close a pane → the remaining pane grows → scrolling the scrollback shows
 * garbled/blank/repeated rows. Fix (as proposed upstream): after the
 * row-adjust loops, restore `lines.length >= ybase + newRows` by pushing
 * blank lines — a no-op when the invariant already holds.
 *
 * 终止性兜底：CircularList.push() 在 length === maxLength 时不会增长 length
 *（只覆盖队首并触发 onTrim）。若 ybase + newRows > lines.maxLength（例如 alt
 * buffer 出现脏 ybase > 0，或 normal buffer 出现 ybase > scrollback），无界
 * while 会把主线程锁死在无限循环里。先将超界的 ybase / ydisp 钳回
 * maxLength - newRows，并把 while 显式限制在 lines.length < lines.maxLength 内。
 */
function apply6063(src) {
  const tailMatch = SHRINK_TAIL_RE.exec(src);
  if (!tailMatch) {
    throw new Error("shrink-loop tail marker not found — xterm version changed? Re-verify against xtermjs/xterm.js#6063 before bumping.");
  }
  const forMatch = SHRINK_FOR_RE.exec(src);
  if (!forMatch) throw new Error("shrink loop not found");
  const pushMatch = PUSH_RE.exec(src);
  if (!pushMatch) throw new Error("BufferLine push not found");

  const [, newRowsVar] = forMatch;
  const [, bufferLineCtor, newColsVar, nullCellVar] = pushMatch;

  const insert =
    `/*yh-fix-6063*/if(this.ybase+${newRowsVar}>this.lines.maxLength)` +
    `{this.ybase=Math.max(0,this.lines.maxLength-${newRowsVar});this.ydisp=Math.min(this.ydisp,this.ybase);}` +
    `while(this.lines.length<this.lines.maxLength&&this.lines.length<this.ybase+${newRowsVar})` +
    `this.lines.push(new ${bufferLineCtor}(this._stringCache,${newColsVar},${nullCellVar},!1));`;

  const patched = src.slice(0, tailMatch.index + tailMatch[0].length) + insert + src.slice(tailMatch.index + tailMatch[0].length);
  if (!patched.includes(`this.lines.length<this.lines.maxLength&&this.lines.length<this.ybase+${newRowsVar}`)) {
    throw new Error("verification failed (#6063 insert not present after patch)");
  }
  return patched;
}

/**
 * Round-148 (2026-08-14), xtermjs/xterm.js#6046: `eraseInDisplay` case 3
 * (`ESC[3J`) trims scrollback and clamps `ybase`/`ydisp` to 0 but leaves
 * `isUserScrolling` set, so a user who was scrolled up reading when the trim
 * lands stays pinned at the absolute top while output keeps writing at the
 * bottom — until they manually scroll back down. kaya is exposed to this by
 * design: the scrollbackErase filter (round-144/145) passes kimi code's
 * `?2026h … 2J … 3J … ?2026l` full-redraw triplet, and `2J` with
 * `scrollOnEraseInDisplay: true` first scrolls the screen into scrollback,
 * so the trailing `3J` trim always fires with the user's scroll offset live.
 * Fix: reset the flag inside the trim so follow-output resumes (the viewport
 * is showing the freshly redrawn screen; the pre-trim scroll position has no
 * content left to preserve).
 *
 * `\1` backreferences the same minified variable across the whole statement,
 * so the regex cannot accidentally match a hypothetical block whose
 * `let`/`const` name, guard name, and trim/arith names disagree.
 */
const ED3_TAIL_RE =
  /case 3:(?:let|const) ([A-Za-z_$]+)=this\._activeBuffer\.lines\.length-this\._bufferService\.rows;\1>0&&\(this\._activeBuffer\.lines\.trimStart\(\1\),this\._activeBuffer\.ybase=Math\.max\(this\._activeBuffer\.ybase-\1,0\),this\._activeBuffer\.ydisp=Math\.max\(this\._activeBuffer\.ydisp-\1,0\),/;

function apply6046(src) {
  const m = ED3_TAIL_RE.exec(src);
  if (!m) {
    throw new Error("ED 3 trim tail not found — xterm version changed? Re-verify against xtermjs/xterm.js#6046 before bumping.");
  }
  // Lands inside the `s>0&&(...)` chain, right before `this._onScroll.fire(0)`.
  const insert = "/*yh-fix-6046*/this._bufferService.isUserScrolling=!1,";
  const patched = src.slice(0, m.index + m[0].length) + insert + src.slice(m.index + m[0].length);
  if (!patched.includes(insert)) throw new Error("verification failed (#6046 insert not present after patch)");
  return patched;
}

/**
 * Round-148 (2026-08-14), capped-scrollback drift: once `lines.length` hits
 * `scrollback + rows`, every streamed line recycles the oldest line and (with
 * `isUserScrolling` set) decrements `ydisp` to keep the viewport pinned on
 * the same content. That drift is intended upstream behavior — but when it
 * walks `ydisp` down to 0, the viewport clamps at the oldest surviving line,
 * the flag stays set, and sustained streaming visibly auto-scrolls the view
 * up to the very top and sticks there (the "TUI 长会话视口跳到起始顶部"
 * report; long claude/kimi sessions always hit the scrollback cap). Fix:
 * when the drift lands `ydisp` on 0, clear `isUserScrolling` — the same
 * `scroll()` call's trailing `isUserScrolling||(ydisp=ybase)` then snaps the
 * viewport back to the (churning) bottom, so reading is never left pinned to
 * a line that the very next recycle overwrites. While `ydisp > 0` the
 * content-pinning drift is untouched.
 *
 * User-visible consequence (accepted): parking at the very top (ydisp 0) of
 * a FULL scrollback now resumes follow on the next streamed line — there is
 * no stable content left to pin because that top line is the one recycled.
 */
const DRIFT_RE =
  /this\.isUserScrolling&&\(([A-Za-z_$]+)\.ydisp=Math\.max\(\1\.ydisp-1,0\)\):\(\1\.ybase\+\+,this\.isUserScrolling\|\|\1\.ydisp\+\+\)/;

function applyDrift(src) {
  const m = DRIFT_RE.exec(src);
  if (!m) {
    throw new Error("capped-scrollback drift ternary not found — xterm version changed? Re-verify the BufferService.scroll recycle branch before bumping.");
  }
  const b = m[1];
  const replacement =
    `this.isUserScrolling&&(${b}.ydisp=Math.max(${b}.ydisp-1,0),` +
    `/*yh-fix-drift*/${b}.ydisp===0&&(this.isUserScrolling=!1))` +
    `:(${b}.ybase++,this.isUserScrolling||${b}.ydisp++)`;
  const patched = src.slice(0, m.index) + replacement + src.slice(m.index + m[0].length);
  if (!patched.includes(`/*yh-fix-drift*/${b}.ydisp===0`)) {
    throw new Error("verification failed (drift insert not present after patch)");
  }
  return patched;
}

/**
 * T6 (kaya-mem-leak, 2026-11-12):WriteBuffer 对 async parse rejection 的
 * 唯一处置是 `queueMicrotask(()=>{throw h})` 后把**同一块**重新排回
 * 写队列 —— 失败不可经公共 API 观测(term.onError 在此版本不存在),
 * 且该帧的 onParsed 永不触发、解析器在同一块上无限重试 = 永久楔死。
 * kaya 的 parser-credit 背压(T6)依赖 onParsed 归还信用:楔死会话
 * 必须在失败瞬间被精确关闭(close → Rust 清台账),否则整条 PTY
 * 管线停摆。补丁在唯一锚点(四个产物各一处,变量名从 bundle 自身取)
 * 的逗号序列里插入 hook 调用:`__yhXtermParseFail(err, cb)`,cb 取
 * `this._callbacks[this._bufferOffset]` 的**当前**回调(不承诺它恒为失败帧:
 * 该下标已推进时可能取到下一回调,仅影响极窄的诊断归因)。terminalTabs 在
 * 该回调上挂了 `__yhSessionIds`(合帧可能跨多代 session,记录全部涉及会话;
 * 兼容旧单值 `__yhSessionId`),钩子据此逐个精确关闭。
 * 只加观测钩子,不重排控制流(重试循环随会话关闭 + xterm dispose 终止)。
 */
const PARSE_FAIL_RE =
  /queueMicrotask\(\(\)=>\{throw ([A-Za-z_$][\w$]*)\}\)/;

function applyParseFail(src) {
  const m = PARSE_FAIL_RE.exec(src);
  if (!m) {
    throw new Error("async parse rejection site not found — xterm version changed? Re-verify the WriteBuffer._innerWrite catch shape before bumping.");
  }
  const errVar = m[1];
  const insert =
    `queueMicrotask(()=>{throw ${errVar}}),globalThis.__yhXtermParseFail&&` +
    `/*yh-fix-parse-fail*/globalThis.__yhXtermParseFail(${errVar},this._callbacks[this._bufferOffset])`;
  const patched = src.slice(0, m.index) + insert + src.slice(m.index + m[0].length);
  if (!patched.includes(`/*yh-fix-parse-fail*/globalThis.__yhXtermParseFail(${errVar},this._callbacks[this._bufferOffset])`)) {
    throw new Error("verification failed (parse-fail insert not present after patch)");
  }
  return patched;
}

/**
 * T6 fix round 1 (kaya-mem-leak, 2026-11-12):deferred **synchronous**
 * _action throw。`_innerWrite` 被 12ms 预算让出时经
 * `_scheduleInnerWrite` 的 `cancelAndSet(()=>this._innerWrite(e,t),0)`
 * 调度;此时 _action 若**同步抛错**(非 promise rejection),异常落
 * 在 setTimeout 回调里 —— 不经 Terminal writer 的 inline try/catch
 * (Terminal.tsx 只包得住 buffer 为空时的同步路径),也不经上方
 * promise-rejection 的 parse-fail 锚点。失败帧停在原地,
 * onParsed 永不触发,会话静默楔死。fix1 用独立锚点/独立 marker 给
 * 调度回调包 try/catch,把同步 throw 接到同一个
 * __yhXtermParseFail 钩子(归因是当前
 * `this._callbacks[this._bufferOffset]` 回调上的 `__yhSessionIds`,
 * 兼容旧单值 `__yhSessionId`)。
 */
const PARSE_FAIL_SYNC_RE =
  /(this\._innerWriteTimer)\.cancelAndSet\(\(\)=>this\._innerWrite\(([A-Za-z_$][\w$]*),([A-Za-z_$][\w$]*)\),0\)/;

function applyParseFailSync(src) {
  const m = PARSE_FAIL_SYNC_RE.exec(src);
  if (!m) {
    throw new Error("_scheduleInnerWrite dispatch anchor not found — xterm version changed? Re-verify the WriteBuffer timer-deferral shape before bumping.");
  }
  const [, timerVar, budgetVar, flagVar] = m;
  const replacement =
    `${timerVar}.cancelAndSet(()=>{try{this._innerWrite(${budgetVar},${flagVar})}` +
    `catch(__yhErr){globalThis.__yhXtermParseFail&&/*yh-fix-parse-fail-sync*/globalThis.__yhXtermParseFail(__yhErr,this._callbacks[this._bufferOffset])}},0)`;
  const patched = src.slice(0, m.index) + replacement + src.slice(m.index + m[0].length);
  if (!patched.includes(`/*yh-fix-parse-fail-sync*/globalThis.__yhXtermParseFail(__yhErr,this._callbacks[this._bufferOffset])`)) {
    throw new Error("verification failed (parse-fail-sync insert not present after patch)");
  }
  return patched;
}

/**
 * T6 fix round 2(minor-fixes 2026-11-15):`.then(l)` 恢复链里**直接调用**
 * `_innerWrite` 时的同步 throw。
 *
 * async parse 失败后的恢复链是 `o.catch(h=>…).then(l)`。`l` 在 12ms 预算内
 * **直接**调用 `this._innerWrite(r,h)`(超预算才走 `_scheduleInnerWrite`)。
 * 恢复帧里若下一个缓冲块的 `_action` 又同步抛错,异常从 `.then` 回调抛出 →
 * 该 promise 被 reject 且无人持有 = **unhandled rejection**;它既不在 fix1 的
 * `cancelAndSet` try/catch 里(那只覆盖定时器分支),也不经 queueMicrotask
 * 锚点 → 失败帧 onParsed 永不触发,会话静默楔死、信用不归还。
 * fix2 把 `l` 的整个 body 包进 try/catch,接到同一个
 * `__yhXtermParseFail`(归因是当前 `_callbacks[_bufferOffset]` 回调上的
 * `__yhSessionIds`,兼容旧单值 `__yhSessionId`;**只有这条路径**由真实
 * WriteBuffer 回归锁定 throw 时该下标仍指向失败帧,另两个锚点不作此承诺)。
 * 只加观测:不补成功、不新增重试,失败帧停在原地,只有
 * 会话关闭 + dispose 清理(与 fix1 一致)。
 * 真机复现:scripts/patch-xterm.test.mjs 用真实 @xterm/headless Terminal +
 * OSC handler 走完 async parse → 恢复直呼 → 同步 throw 全链路,并用
 * _scheduleInnerWrite 调用计数钉住「确实走直呼、没落到定时器分支」。
 */
const PARSE_FAIL_DIRECT_RE =
  /(\{)(this\._store\.isDisposed\|\|\(performance\.now\(\)-([A-Za-z_$][\w$]*)>=12\?this\._scheduleInnerWrite\(0,([A-Za-z_$][\w$]*)\):this\._innerWrite\(\3,\4\)\))(\})/;

function applyParseFailDirect(src) {
  const m = PARSE_FAIL_DIRECT_RE.exec(src);
  if (!m) {
    throw new Error("_innerWrite resume arrow body not found — xterm version changed? Re-verify the `.catch(...).then(l)` resume path before bumping.");
  }
  const replacement =
    `{try{${m[2]}}catch(__yhErr){globalThis.__yhXtermParseFail&&` +
    `/*yh-fix-parse-fail-direct*/globalThis.__yhXtermParseFail(__yhErr,this._callbacks[this._bufferOffset])}}`;
  const patched = src.slice(0, m.index) + replacement + src.slice(m.index + m[0].length);
  if (!patched.includes("/*yh-fix-parse-fail-direct*/globalThis.__yhXtermParseFail(__yhErr,this._callbacks[this._bufferOffset])")) {
    throw new Error("verification failed (parse-fail-direct insert not present after patch)");
  }
  return patched;
}

/**
 * 空 buffer 缩容漏更新 `lines.maxLength`（xterm.js 6.1.0-beta.300 上游缺陷）：
 * `Buffer.resize(newCols, newRows)` 只在 `o > this.lines.maxLength` 时于外层扩容，
 * 而缩容逻辑 `if (o < this.lines.maxLength) { ... this.lines.maxLength = o; }`
 * 落在 `if (this.lines.length > 0)` 之内。当 alt buffer 尚未激活或刚被 clear
 * （`lines.length === 0`）且终端高度缩小时（包括默认 24 行首次 fit 到 <24 行的
 * 分屏），`_alt._rows` 缩小但 `_alt.lines.maxLength` 留在旧峰值。之后 TUI 进入
 * alt screen 填充 `_rows` 行时 `lines.isFull === false`，一旦滚屏就会把无滚动
 * 历史的 `_alt.ybase` 推到 > 0，破坏 alt buffer 不变量并在后续增高时触发 #6063
 * 死循环。当 `lines.length === 0` 且 `o < maxLength` 时同步缩小 `maxLength`。
 */
const EMPTY_MAXLEN_RE =
  /if\(([A-Za-z_$][\w$]*)>this\.lines\.maxLength&&\(this\.lines\.maxLength=\1\),this\.lines\.length>0\)\{/;

function applyEmptyMaxLength(src) {
  const m = EMPTY_MAXLEN_RE.exec(src);
  if (!m) {
    throw new Error(
      "Buffer.resize maxLength guard not found — xterm version changed? Re-verify empty-buffer maxLength shrink before bumping.",
    );
  }
  const v = m[1];
  const replacement =
    `if(/*yh-fix-empty-maxlen*/(${v}>this.lines.maxLength||this.lines.length===0&&${v}<this.lines.maxLength)` +
    `&&(this.lines.maxLength=${v}),this.lines.length>0){`;
  const patched = src.slice(0, m.index) + replacement + src.slice(m.index + m[0].length);
  if (!patched.includes(`/*yh-fix-empty-maxlen*/(${v}>this.lines.maxLength||this.lines.length===0&&${v}<this.lines.maxLength)`)) {
    throw new Error("verification failed (empty-maxlen insert not present after patch)");
  }
  return patched;
}

// 每个补丁的 `shape` 是「插入后的完整形状」正则。marker 单独出现不足以
// 判定已打好补丁:损坏 / 半截产物可能留着 marker 却丢了插入代码,只按
// marker 跳过会静默成功(继承自既有 patch 模式,本轮收紧)。形状按
// bundle 自身变量名泛化,四个产物共用一个正则。
const LEGACY_SHAPE_6063 =
  /\/\*yh-fix-6063\*\/while\(this\.lines\.length<this\.ybase\+[A-Za-z_$][\w$]*\)this\.lines\.push\(new [A-Za-z_$][\w$.]*\(this\._stringCache,[A-Za-z_$][\w$]*,[A-Za-z_$][\w$]*,!1\)\);/;
const SHAPE_6063 =
  /\/\*yh-fix-6063\*\/if\(this\.ybase\+([A-Za-z_$][\w$]*)>this\.lines\.maxLength\)\{this\.ybase=Math\.max\(0,this\.lines\.maxLength-\1\);this\.ydisp=Math\.min\(this\.ydisp,this\.ybase\);\}while\(this\.lines\.length<this\.lines\.maxLength&&this\.lines\.length<this\.ybase\+\1\)this\.lines\.push\(new [A-Za-z_$][\w$.]*\(this\._stringCache,[A-Za-z_$][\w$]*,[A-Za-z_$][\w$]*,!1\)\);/;
const SHAPE_6046 = /\/\*yh-fix-6046\*\/this\._bufferService\.isUserScrolling=!1,/;
const SHAPE_DRIFT =
  /\/\*yh-fix-drift\*\/[A-Za-z_$][\w$]*\.ydisp===0&&\(this\.isUserScrolling=!1\)\)/;
const SHAPE_PARSE_FAIL =
  /queueMicrotask\(\(\)=>\{throw [A-Za-z_$][\w$]*\}\),globalThis\.__yhXtermParseFail&&\/\*yh-fix-parse-fail\*\/globalThis\.__yhXtermParseFail\([A-Za-z_$][\w$]*,this\._callbacks\[this\._bufferOffset\]\)/;
const SHAPE_PARSE_FAIL_SYNC =
  /\.cancelAndSet\(\(\)=>\{try\{this\._innerWrite\([A-Za-z_$][\w$]*,[A-Za-z_$][\w$]*\)\}catch\(__yhErr\)\{globalThis\.__yhXtermParseFail&&\/\*yh-fix-parse-fail-sync\*\/globalThis\.__yhXtermParseFail\(__yhErr,this\._callbacks\[this\._bufferOffset\]\)\}\},0\)/;
const SHAPE_PARSE_FAIL_DIRECT =
  /\{try\{this\._store\.isDisposed\|\|\(performance\.now\(\)-([A-Za-z_$][\w$]*)>=12\?this\._scheduleInnerWrite\(0,([A-Za-z_$][\w$]*)\):this\._innerWrite\(\1,\2\)\)\}catch\(__yhErr\)\{globalThis\.__yhXtermParseFail&&\/\*yh-fix-parse-fail-direct\*\/globalThis\.__yhXtermParseFail\(__yhErr,this\._callbacks\[this\._bufferOffset\]\)\}\}/;
const SHAPE_EMPTY_MAXLEN =
  /if\(\/\*yh-fix-empty-maxlen\*\/\(([A-Za-z_$][\w$]*)>this\.lines\.maxLength\|\|this\.lines\.length===0&&\1<this\.lines\.maxLength\)&&\(this\.lines\.maxLength=\1\),this\.lines\.length>0\)\{/;

const PATCHES = [
  { marker: "/*yh-fix-6063*/", name: "#6063 resize invariant", apply: apply6063, shape: SHAPE_6063, legacyShape: LEGACY_SHAPE_6063 },
  { marker: "/*yh-fix-6046*/", name: "#6046 ED3 isUserScrolling", apply: apply6046, shape: SHAPE_6046 },
  { marker: "/*yh-fix-drift*/", name: "cap-drift follow-at-0", apply: applyDrift, shape: SHAPE_DRIFT },
  { marker: "/*yh-fix-parse-fail*/", name: "parse-fail observable hook", apply: applyParseFail, shape: SHAPE_PARSE_FAIL },
  { marker: "/*yh-fix-parse-fail-sync*/", name: "parse-fail-sync deferred sync-throw hook", apply: applyParseFailSync, shape: SHAPE_PARSE_FAIL_SYNC },
  { marker: "/*yh-fix-parse-fail-direct*/", name: "parse-fail-direct resume sync-throw hook", apply: applyParseFailDirect, shape: SHAPE_PARSE_FAIL_DIRECT },
  { marker: "/*yh-fix-empty-maxlen*/", name: "empty-buffer maxLength shrink", apply: applyEmptyMaxLength, shape: SHAPE_EMPTY_MAXLEN },
];

// ─── M1(kaya-mem-leak T1): @xterm/addon-webgl AtlasPage glyph retention ───
//
// 根因(已对 0.20.0-beta.297 两个产物核实):AtlasPage.clear() 只清画布与
// 行状态(this.ctx.clearRect + currentRow/fixedRows 重置 + version++),
// 不释放 this._glyphs、不重置 this._usedPixels。webglAtlasMaintenance 的
// 定期 clearTextureAtlas 轮询每次都会走 TextureAtlas.clearTexture() →
// 每页 clear():旧 glyph 依赖对象被页面数组长期持有(dependency-object
// retention),percentageUsed / merge 候选排序的像素记账持续虚高。轻量
// 复现:每轮 add 100 个 glyph 后 clear,1/5/10 轮后残留 100/500/1000 个。
//
// 只补 clear() 两个赋值不够,同一条 merge 路径还有两个已确认的隐患:
//
// 1) _createNewPage() 的 merge 分支用 a.map(T=>T.glyphs[0].texturePage)
//    反推被合并页的 _pages 下标 —— clear 后(修复后)或从未光栅化的空页
//    glyphs[0] 是 undefined,直接 TypeError。改为 this._pages.indexOf(T)
//    按身份取下标,空页、下标漂移都安全。
// 2) merge 产物页不进 _activePages:非空合并页的画布已被占用而
//    currentRow 无法反映这一点,放进 _activePages 会让 glyph 放置逻辑
//    在 (0,0) 重叠绘制;但**空**合并页(clearTexture 之后合并出的干净
//    大页)完全可复用,应进 _activePages 供后续放置。补丁带
//    glyphs.length===0 守卫,非空合并页保持上游语义不变。
//
// 三个补丁共用一个 marker 前缀族,各自独立幂等;anchor 在两个产物中
// 均已验证唯一。

/** AtlasPage.clear() 方法头 —— 两个产物(.mjs H0 / .js Q)字节一致。 */
const ATLAS_CLEAR_RE =
  /clear\(\)\{this\.ctx\.clearRect\(0,0,this\.canvas\.width,this\.canvas\.height\),this\.currentRow\.x=0,this\.currentRow\.y=0,this\.currentRow\.height=0,this\.fixedRows\.length=0,this\.version=/;

function applyAtlasClear(src) {
  const m = ATLAS_CLEAR_RE.exec(src);
  if (!m) {
    throw new Error("AtlasPage.clear() anchor not found — @xterm/addon-webgl version changed? Re-verify the M1 glyph-retention fix before bumping.");
  }
  const insert = "/*yh-fix-atlas-clear*/this._glyphs.length=0,this._usedPixels=0,";
  const patched = src.slice(0, m.index + "clear(){".length) + insert + src.slice(m.index + "clear(){".length);
  if (!patched.includes(insert)) throw new Error("verification failed (atlas clear insert not present after patch)");
  return patched;
}

/** merge 分支的页下标反推:`.map(v=>v.glyphs[0].texturePage)`(变量名
 *  从 bundle 自身取,回引保证两侧同名)。空页 glyphs[0] 为 undefined。 */
const ATLAS_MERGE_IDX_RE = /\.map\(([A-Za-z_$][\w$]*)=>\1\.glyphs\[0\]\.texturePage\)\.sort\(/;

function applyAtlasMergeIndex(src) {
  const m = ATLAS_MERGE_IDX_RE.exec(src);
  if (!m) {
    throw new Error("merge glyphs[0].texturePage anchor not found — @xterm/addon-webgl version changed? Re-verify the empty-page merge fix before bumping.");
  }
  const v = m[1];
  const replacement = `.map((${v})=>/*yh-fix-atlas-merge-idx*/this._pages.indexOf(${v})).sort(`;
  const patched = src.slice(0, m.index) + replacement + src.slice(m.index + m[0].length);
  if (!patched.includes(`/*yh-fix-atlas-merge-idx*/this._pages.indexOf(${v})`)) {
    throw new Error("verification failed (atlas merge-idx replacement not present after patch)");
  }
  return patched;
}

/** `_mergePages(...);X.version=++Y.nextVersion;` —— 在 version 自增前把
 *  **空**合并页挂回 _activePages(非空页保持上游语义,见上方根因说明)。 */
const ATLAS_MERGE_ACTIVE_RE =
  /(this\._mergePages\([A-Za-z_$][\w$]*,[A-Za-z_$][\w$]*\);)([A-Za-z_$][\w$]*)(\.version=\+\+[A-Za-z_$][\w$]*\.nextVersion;)/;

function applyAtlasMergeActive(src) {
  const m = ATLAS_MERGE_ACTIVE_RE.exec(src);
  if (!m) {
    throw new Error("merge _activePages anchor not found — @xterm/addon-webgl version changed? Re-verify the merged-page reuse fix before bumping.");
  }
  const replacement = `${m[1]}/*yh-fix-atlas-merge-active*/${m[2]}.glyphs.length===0&&this._activePages.push(${m[2]});${m[2]}${m[3]}`;
  const patched = src.slice(0, m.index) + replacement + src.slice(m.index + m[0].length);
  if (!patched.includes(`/*yh-fix-atlas-merge-active*/${m[2]}.glyphs.length===0`)) {
    throw new Error("verification failed (atlas merge-active insert not present after patch)");
  }
  return patched;
}

const SHAPE_ATLAS_CLEAR =
  /clear\(\)\{\/\*yh-fix-atlas-clear\*\/this\._glyphs\.length=0,this\._usedPixels=0,/;
const SHAPE_ATLAS_MERGE_IDX =
  /\.map\(\(([A-Za-z_$][\w$]*)\)=>\/\*yh-fix-atlas-merge-idx\*\/this\._pages\.indexOf\(\1\)\)\.sort\(/;
const SHAPE_ATLAS_MERGE_ACTIVE =
  /\/\*yh-fix-atlas-merge-active\*\/[A-Za-z_$][\w$]*\.glyphs\.length===0&&this\._activePages\.push\([A-Za-z_$][\w$]*\);/;

const WEBGL_PATCHES = [
  { marker: "/*yh-fix-atlas-clear*/", name: "atlas clear glyph retention", apply: applyAtlasClear, shape: SHAPE_ATLAS_CLEAR },
  { marker: "/*yh-fix-atlas-merge-idx*/", name: "atlas merge empty-page index", apply: applyAtlasMergeIndex, shape: SHAPE_ATLAS_MERGE_IDX },
  { marker: "/*yh-fix-atlas-merge-active*/", name: "atlas merge empty-page activePages reuse", apply: applyAtlasMergeActive, shape: SHAPE_ATLAS_MERGE_ACTIVE },
];

export { PATCHES as XTERM_PATCHES, WEBGL_PATCHES, WEBGL_TARGETS };

/** 统计源码中精确出现某个 marker 字面量的次数。 */
function countMarkerOccurrences(src, marker) {
  return src.split(marker).length - 1;
}

/** 对单个源码串应用补丁集;已正确应用的补丁跳过(幂等)。导出供测试。
 *  marker 命中时必须精确唯一且同时满足该补丁的 `shape`,否则抛出 —— 含重复
 *  marker、混装旧版与新版或缺失插入代码的损坏产物不得静默当成「已打好补丁」。 */
export function applyPatchSet(src, patches) {
  const applied = [];
  for (const p of patches) {
    const markerCount = countMarkerOccurrences(src, p.marker);
    if (markerCount > 1) {
      throw new Error(
        `[patch-xterm] ${p.name} failed: duplicate marker ${p.marker} (${markerCount} occurrences; bundle corrupted; reinstall node_modules)`,
      );
    }
    if (markerCount === 1) {
      if (p.shape.test(src)) {
        continue; // already applied by an earlier run
      }
      if (p.legacyShape && p.legacyShape.test(src)) {
        // 兼容既有 node_modules 原位升级：先剥离唯一且完整的旧插入，再走同一 apply 路径。
        const stripped = src.replace(p.legacyShape, "");
        if (countMarkerOccurrences(stripped, p.marker) !== 0) {
          throw new Error(
            `[patch-xterm] ${p.name} upgrade failed: stray marker ${p.marker} remained after stripping legacy patch`,
          );
        }
        try {
          src = p.apply(stripped);
        } catch (err) {
          throw new Error(`[patch-xterm] ${p.name} upgrade failed: ${err.message}`);
        }
        if (countMarkerOccurrences(src, p.marker) !== 1 || !p.shape.test(src)) {
          throw new Error(`[patch-xterm] ${p.name} upgrade failed: upgraded shape or uniqueness mismatch`);
        }
        applied.push(p.name);
        continue;
      }
      throw new Error(
        `[patch-xterm] ${p.name} failed: marker ${p.marker} present but the inserted shape is missing (bundle corrupted; reinstall node_modules)`,
      );
    }
    try {
      src = p.apply(src);
    } catch (err) {
      throw new Error(`[patch-xterm] ${p.name} failed: ${err.message}`);
    }
    if (countMarkerOccurrences(src, p.marker) !== 1 || !p.shape.test(src)) {
      throw new Error(`[patch-xterm] ${p.name} failed: applied shape or marker uniqueness mismatch`);
    }
    applied.push(p.name);
  }
  return { src, applied };
}

function patchFile(rel, patches) {
  const abs = resolve(root, rel);
  let src = readFileSync(abs, "utf8");
  const { src: patchedSrc, applied } = applyPatchSet(src, patches);
  src = patchedSrc;

  if (applied.length === 0) {
    console.log(`[patch-xterm] already patched: ${rel}`);
    return false;
  }
  writeFileSync(abs, src);
  console.log(`[patch-xterm] patched: ${rel} (${applied.join(", ")})`);
  return true;
}

function main() {
  let patchedCount = 0;
  let missingCount = 0;
  // 安全检查:patch 目标必须落在 node_modules 内。用 path.relative 判定
  // 而不是 startsWith(nmRoot + "/") —— Windows 上 path.resolve 返回 `\`
  // 分隔符,硬编码 "/" 会让检查恒失败(Windows 移植 Phase 3b)。语义不变:
  // relative 以 ".." 开头(逃逸)或返回绝对路径(跨盘符)即拒绝。
  const nmRoot = resolve(root, "node_modules");
  const jobs = [
    ...XTERM_TARGETS.map((rel) => ({ rel, patches: PATCHES })),
    ...WEBGL_TARGETS.map((rel) => ({ rel, patches: WEBGL_PATCHES })),
  ];
  for (const { rel, patches } of jobs) {
    const abs = resolve(root, rel);
    const relToNm = relative(nmRoot, abs);
    if (relToNm.startsWith("..") || isAbsolute(relToNm)) {
      throw new Error(`[patch-xterm] refusing to patch outside node_modules: ${rel}`);
    }
    try {
      readFileSync(abs, "utf8");
    } catch {
      console.log(`[patch-xterm] missing (skipping): ${rel}`);
      missingCount++;
      continue;
    }
    if (patchFile(rel, patches)) patchedCount++;
  }
  console.log(`[patch-xterm] done (${patchedCount} bundle(s) updated, ${missingCount} missing).`);
}

// postinstall 以 `node scripts/patch-xterm.mjs` 直跑时执行;被测试 import
// 时(scripts/patch-xterm.test.mjs)只做导出。
const invokedDirectly =
  typeof process.argv[1] === "string" && import.meta.url === pathToFileURL(process.argv[1]).href;
if (invokedDirectly) {
  main();
}
