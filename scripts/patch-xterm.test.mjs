// scripts/patch-xterm.test.mjs
//
// M1(kaya-mem-leak T1)补丁机制锁:scripts/patch-xterm.mjs 新增的
// WEBGL_PATCHES(@xterm/addon-webgl AtlasPage glyph retention + merge 修复)
// 必须同时落在两个生产产物(addon-webgl.mjs / addon-webgl.js)上,具备
// 幂等性,且 anchor 漂移时显式抛错。现有 xterm 三个补丁(#6063 / #6046 /
// drift)保持不变。
//
// 注意:这里在**内存副本**上应用补丁(剥掉 marker 后重新应用),不依赖
// node_modules 当前是否已打补丁,因此 CI 与本地行为一致。
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import test from "node:test";
import {
  applyPatchSet,
  WEBGL_PATCHES,
  WEBGL_TARGETS,
  XTERM_PATCHES,
} from "./patch-xterm.mjs";

// `URL.pathname` 不是文件系统路径:Windows 上带盘符 / 前导斜杠,含空格或
// 非 ASCII 时还是百分号编码。统一经 fileURLToPath 取 POSIX / Win32 路径。
const root = fileURLToPath(new URL("..", import.meta.url));
const bundlePath = (rel) => join(root, rel);

test("产物路径经 fileURLToPath 解析:空格 / 非 ASCII / 相对子路径", () => {
  // URL.pathname 会把空格与非 ASCII 变成百分号编码;fileURLToPath 才是
  // 跨平台的文件路径来源。这里只断言与平台无关的语义(路径往返、分隔符
  // 由 path 模块归一),不断言 Windows 绝对路径的具体形态。
  const tricky = join(
    tmpdir(),
    "kaya patch space 空格 ✓",
    "node_modules",
    "@xterm",
    "xterm",
    "lib",
    "xterm.mjs",
  );
  assert.equal(fileURLToPath(pathToFileURL(tricky)), tricky);
  assert.equal(
    resolve(fileURLToPath(new URL("..", import.meta.url))),
    resolve(root),
    "root 必须来自 fileURLToPath(而不是 URL.pathname)",
  );
  for (const rel of [...WEBGL_TARGETS, ...XTERM_BUNDLES]) {
    assert.ok(existsSync(bundlePath(rel)), `${rel}: bundlePath 未解析到真实文件`);
    assert.equal(bundlePath(rel), resolve(root, ...rel.split("/")));
  }
});

/** 把三个 atlas 补丁的完整插入还原掉,得到可重新应用补丁的"干净"源码。
 *  对已打补丁的产物(常规状态)和未打补丁的产物都必须是恒等的无操作。
 *  只剥 marker 不够 —— 插入代码本身仍在,anchor 匹配不到。 */
function restorePristine(src) {
  return src
    .split("/*yh-fix-atlas-clear*/this._glyphs.length=0,this._usedPixels=0,")
    .join("")
    .replace(
      /\.map\(\(([A-Za-z_$][\w$]*)\)=>\/\*yh-fix-atlas-merge-idx\*\/this\._pages\.indexOf\(\1\)\)/,
      ".map($1=>$1.glyphs[0].texturePage)",
    )
    .replace(
      /;\/\*yh-fix-atlas-merge-active\*\/([A-Za-z_$][\w$]*)\.glyphs\.length===0&&this\._activePages\.push\(\1\);/,
      ";",
    );
}

test("webgl 补丁集覆盖 .mjs 与 .js 两个生产产物且全部应用", () => {
  assert.equal(WEBGL_TARGETS.length, 2);
  for (const rel of WEBGL_TARGETS) {
    const clean = restorePristine(readFileSync(bundlePath(rel), "utf8"));
    const { src, applied } = applyPatchSet(clean, WEBGL_PATCHES);
    assert.equal(applied.length, WEBGL_PATCHES.length, `${rel}: 补丁未全部应用`);
    for (const p of WEBGL_PATCHES) {
      assert.ok(src.includes(p.marker), `${rel} 缺少 marker ${p.marker}`);
    }
  }
});

test("重复应用补丁是幂等的(第二次零修改)", () => {
  for (const rel of WEBGL_TARGETS) {
    const clean = restorePristine(readFileSync(bundlePath(rel), "utf8"));
    const first = applyPatchSet(clean, WEBGL_PATCHES);
    const second = applyPatchSet(first.src, WEBGL_PATCHES);
    assert.equal(second.applied.length, 0, `${rel}: 第二次应用不应再改内容`);
    assert.equal(second.src, first.src, `${rel}: 重复应用产生了差异`);
  }
});

test("anchor / 版本漂移时显式抛错而不是静默跳过", () => {
  for (const rel of WEBGL_TARGETS) {
    const clean = restorePristine(readFileSync(bundlePath(rel), "utf8"));
    // 模拟版本漂移:破坏 AtlasPage.clear 的 anchor
    const drifted = clean.replace(
      "this.ctx.clearRect(0,0,this.canvas.width,this.canvas.height)",
      "this.ctx.fillRect(0,0,1,1)",
    );
    assert.throws(
      () => applyPatchSet(drifted, WEBGL_PATCHES),
      new RegExp(WEBGL_PATCHES[0].name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")),
      `${rel}: anchor 漂移必须抛出带补丁名的错误`,
    );
  }
  // 完全无关的内容也必须抛错
  assert.throws(() => applyPatchSet("var totallyDifferent = 1;", WEBGL_PATCHES));
});

test("现有 xterm 三补丁(#6063 / #6046 / drift)保持注册不变", () => {
  // T6 追加 parse-fail 钩子在第四位,fix1 / fix2 / empty-maxlen 依次追加,
  // 前三位的顺序与 marker 不许变。
  assert.deepEqual(
    XTERM_PATCHES.map((p) => p.marker),
    [
      "/*yh-fix-6063*/",
      "/*yh-fix-6046*/",
      "/*yh-fix-drift*/",
      "/*yh-fix-parse-fail*/",
      "/*yh-fix-parse-fail-sync*/",
      "/*yh-fix-parse-fail-direct*/",
      "/*yh-fix-empty-maxlen*/",
    ],
  );
  // 已安装产物上的所有补丁标记仍在(由 postinstall 幂等维护)
  for (const rel of [
    "node_modules/@xterm/xterm/lib/xterm.mjs",
    "node_modules/@xterm/xterm/lib/xterm.js",
  ]) {
    const src = readFileSync(bundlePath(rel), "utf8");
    for (const p of XTERM_PATCHES) {
      assert.ok(src.includes(p.marker), `${rel} 丢失补丁 ${p.marker}`);
    }
  }
});

// ─── T6(kaya-mem-leak):xterm async parse 失败钩子 ─────────────────────
//
// xterm 6.1.0-beta.300 的 WriteBuffer._innerWrite 对 async parse 的
// rejection 只做 `queueMicrotask(()=>{throw h})` 并把同一块重新排队
// —— 失败不可经公共 API 观测、解析器永久楔死。T6 补丁在唯一的
// queueMicrotask-throw 站点注入 globalThis.__yhXtermParseFail(err, cb)
// 钩子(cb = 失败帧的 onParsed,带 __yhSessionId 标记,前端据此精确
// 关闭该 session)。四个 xterm 产物(xterm .mjs/.js + headless
// .mjs/.js)各有一个字节形状不同的锚点(.mjs `o.catch(...).then(l);
// return}` / .js `return void s.catch(...).then(e)}`),插入点统一为
// queueMicrotask(()=>{throw X}) 逗号序列,各自独立幂等。
const XTERM_BUNDLES = [
  "node_modules/@xterm/xterm/lib/xterm.mjs",
  "node_modules/@xterm/xterm/lib/xterm.js",
  "node_modules/@xterm/headless/lib-headless/xterm-headless.mjs",
  "node_modules/@xterm/headless/lib-headless/xterm-headless.js",
];

/** 剥掉 T6 parse-fail 插入,得到可重新应用的源码(对已打/未打补丁产物均幂等)。 */
function restoreParseFailPristine(src) {
  return src.replace(
    /,globalThis\.__yhXtermParseFail&&(?:\/\*yh-fix-parse-fail\*\/)?globalThis\.__yhXtermParseFail\(([A-Za-z_$][\w$]*),this\._callbacks\[this\._bufferOffset\]\)/,
    "",
  );
}

test("T6 parse-fail 钩子:四个产物各自唯一锚点,插入 hook 且幂等", () => {
  const parseFail = XTERM_PATCHES.find((p) => p.marker === "/*yh-fix-parse-fail*/");
  assert.ok(parseFail, "XTERM_PATCHES 必须注册 parse-fail 补丁");
  for (const rel of XTERM_BUNDLES) {
    const clean = restoreParseFailPristine(readFileSync(bundlePath(rel), "utf8"));
    const { src, applied } = applyPatchSet(clean, [parseFail]);
    assert.equal(applied.length, 1, `${rel}: parse-fail 补丁未应用`);
    // 插入形状:逗号序列第二项是 hook 调用,error 变量与 throw 同源。
    assert.match(
      src,
      /queueMicrotask\(\(\)=>\{throw [A-Za-z_$][\w$]*\}\),globalThis\.__yhXtermParseFail&&(?:\/\*yh-fix-parse-fail\*\/)?globalThis\.__yhXtermParseFail\([A-Za-z_$][\w$]*,this\._callbacks\[this\._bufferOffset\]\)/,
      `${rel}: hook 插入形状错误`,
    );
    // 幂等。
    const second = applyPatchSet(src, [parseFail]);
    assert.equal(second.applied.length, 0, `${rel}: 重复应用不应再改内容`);
    assert.equal(second.src, src, `${rel}: 重复应用产生了差异`);
  }
});

test("T6 parse-fail 锚点漂移显式抛错", () => {
  const parseFail = XTERM_PATCHES.find((p) => p.marker === "/*yh-fix-parse-fail*/");
  assert.throws(
    () => applyPatchSet("var totallyDifferent = 1;", [parseFail]),
    /parse-fail/,
    "锚点漂移必须抛出带补丁名的错误",
  );
});

// ─── 深 merge 行为矩阵(.mjs 与 .js 两个发布入口共用同一份用例) ────────
//
// 台账 M(2026-11-12 内存治理终审):深 merge 矩阵此前只在 addon-webgl.mjs
// 上跑,.js 发布入口只有 patch / clear 等价覆盖。这里把矩阵抽成参数化
// 用例,两个产物各跑一遍:clear / clearTexture / 四页非空合并 / 空页
// 合并。另加一条「未打补丁的同一产物必须在矩阵上失败」——证明矩阵确实
// 能区分修复前后的行为,而不是只对 marker 断言。
//
// 两个产物的 minified 依赖名不同:.mjs 是 ESM 顶层局部名(it/A/u0/D0/U/
// B0/s0),.js 是 webpack 模块里的 `p`/`a`/`Q` 加 namespace(n/l/L)。
// 注入表取并集,用不到的形参不会被执行。
const WEBGL_ARTIFACTS = [
  {
    rel: "node_modules/@xterm/addon-webgl/lib/addon-webgl.mjs",
    atlasProbe: "this._unicodeService=r;this._logService=s;",
  },
  {
    rel: "node_modules/@xterm/addon-webgl/lib/addon-webgl.js",
    atlasProbe: "this._unicodeService=i",
  },
];

/** 从 minified bundle 源码中按花括号配平抽取 class 表达式文本。 */
function extractClassExpr(source, probe) {
  const probeIdx = source.indexOf(probe);
  if (probeIdx === -1) throw new Error(`probe not found in bundle: ${probe}`);
  const start = source.lastIndexOf("class", probeIdx);
  if (start === -1) throw new Error(`class keyword not found before probe: ${probe}`);
  let i = source.indexOf("{", start);
  let depth = 0;
  for (; i < source.length; i++) {
    const ch = source[i];
    if (ch === "{") depth++;
    else if (ch === "}") {
      depth--;
      if (depth === 0) {
        i++;
        break;
      }
    }
  }
  return source.slice(start, i);
}

/** 最小 canvas / 2d 上下文 fake:只提供被测路径用到的成员。 */
function makeFakeDocument() {
  const makeCtx = () => ({ clearRect() {}, drawImage() {} });
  return {
    createElement: () => ({
      width: 0,
      height: 0,
      style: {},
      parentElement: null,
      remove() {},
      getContext: () => makeCtx(),
    }),
  };
}

function throwIfFalsy(v) {
  if (v === null || v === undefined) throw new Error("throwIfFalsy: falsy value");
  return v;
}

const createCanvas = (doc, w, h) => {
  const c = doc.createElement("canvas");
  c.width = w;
  c.height = h;
  return c;
};

/** TextureAtlas 构造里被 new 到的缓存 Map(纯 infra,非被测逻辑)。 */
class FakeCacheMap {
  set() {}
  get() {
    return undefined;
  }
  clear() {}
}

class FakeEmitter {
  constructor() {
    this.listeners = [];
  }
  get event() {
    return (fn) => {
      this.listeners.push(fn);
      return { dispose() {} };
    };
  }
  fire(e) {
    for (const l of [...this.listeners]) l(e);
  }
  dispose() {
    this.listeners = [];
  }
}

class FakeAttributeData {}

/** 抽取真实 AtlasPage + TextureAtlas 类并绑定最小 infra 依赖。 */
function loadAtlasClasses(source, atlasProbe) {
  const AtlasPage = new Function(
    "it",
    "A",
    "p",
    "a",
    `return ${extractClassExpr(source, "_usedPixels")};`,
  )(createCanvas, throwIfFalsy, createCanvas, { throwIfFalsy });
  AtlasPage.nextVersion = 0;
  const TextureAtlas = new Function(
    "it",
    "A",
    "p",
    "a",
    "u0",
    "D0",
    "U",
    "B0",
    "s0",
    "n",
    "l",
    "L",
    "Q",
    "T",
    "E",
    "h",
    `return ${extractClassExpr(source, atlasProbe)};`,
  )(
    createCanvas,
    throwIfFalsy,
    createCanvas,
    { throwIfFalsy },
    AtlasPage,
    FakeCacheMap,
    FakeEmitter,
    2,
    FakeAttributeData,
    { FourKeyMap: FakeCacheMap },
    { Emitter: FakeEmitter },
    { AttributeData: FakeAttributeData },
    AtlasPage,
    { DEFAULT_COLOR: 0, DEFAULT_EXT: 0 },
    { css: "" },
    { IdleTaskQueue: class {} },
  );
  return { AtlasPage, TextureAtlas };
}

const ATLAS_CONFIG = {
  deviceCellWidth: 8,
  deviceCellHeight: 16,
  deviceMaxTextureSize: 4096,
  allowTransparency: false,
  fontSize: 12,
  devicePixelRatio: 1,
  deviceCharWidth: 8,
  deviceCharHeight: 16,
};

function makeGlyph(pageIdx, seed) {
  return {
    texturePage: pageIdx,
    texturePosition: { x: seed % 8, y: seed % 4 },
    texturePositionClipSpace: { x: 0, y: 0 },
    size: { x: 4, y: 4 },
    sizeClipSpace: { x: 0, y: 0 },
    offset: { x: 0, y: 0 },
  };
}

/** 构造一个 4 页上限的 atlas(cap=4 是 _createNewPage 的 merge 门槛)。 */
function makeAtlas(source, atlasProbe) {
  const { AtlasPage, TextureAtlas } = loadAtlasClasses(source, atlasProbe);
  TextureAtlas.maxAtlasPages = 4;
  TextureAtlas.maxTextureSize = 4096;
  const atlas = new TextureAtlas(
    makeFakeDocument(),
    ATLAS_CONFIG,
    {},
    { debug() {}, info() {}, warn() {} },
  );
  return { atlas, AtlasPage, TextureAtlas };
}

/** 直接走真实 addGlyph 填充页面(绕过 _drawToCache 的光栅化细节)。 */
function fillPage(atlas, pageIdx, count) {
  while (atlas.pages.length <= pageIdx) atlas._createNewPage();
  for (let g = 0; g < count; g++) {
    atlas.pages[pageIdx].addGlyph(makeGlyph(pageIdx, g));
  }
}

test("深 merge 矩阵覆盖的产物与 WEBGL_TARGETS 一致", () => {
  assert.deepEqual(
    WEBGL_ARTIFACTS.map((a) => a.rel),
    [...WEBGL_TARGETS],
  );
});

for (const { rel, atlasProbe } of WEBGL_ARTIFACTS) {
  const label = rel.split("/").pop();

  test(`深 merge 矩阵(${label}):clear() 释放 glyph 并归零像素记账`, () => {
    const { atlas } = makeAtlas(readFileSync(bundlePath(rel), "utf8"), atlasProbe);
    for (let round = 0; round < 5; round++) {
      fillPage(atlas, 0, 100);
      const page = atlas.pages[0];
      page.clear();
      assert.equal(page.glyphs.length, 0, `${label}: clear() 未释放 glyphs`);
      assert.equal(page._usedPixels, 0, `${label}: clear() 未重置 _usedPixels`);
      assert.equal(page.percentageUsed, 0, `${label}: clear() 后像素占比非零`);
    }
    // 重新光栅化只计新 glyph
    atlas.pages[0].addGlyph(makeGlyph(0, 1));
    assert.equal(atlas.pages[0].glyphs.length, 1, `${label}: clear 后的新 glyph 记账错误`);
  });

  test(`深 merge 矩阵(${label}):clearTexture 多轮后无残留 glyph`, () => {
    const { atlas } = makeAtlas(readFileSync(bundlePath(rel), "utf8"), atlasProbe);
    for (let round = 0; round < 5; round++) {
      fillPage(atlas, 0, 100);
      // 模拟真实光栅化推进过的行状态,让 clearTexture 的守卫通过。
      atlas.pages[0].currentRow.x = 1;
      const versionBefore = atlas.pageLayoutVersion;
      atlas.clearTexture();
      assert.equal(atlas.pages[0].glyphs.length, 0, `${label}: 第 ${round + 1} 轮 clearTexture 残留 glyph`);
      assert.equal(atlas.pages[0].percentageUsed, 0, `${label}: 第 ${round + 1} 轮 clearTexture 未归零占比`);
      assert.equal(atlas.pageLayoutVersion, versionBefore + 1, `${label}: 布局版本未递增`);
    }
  });

  test(`深 merge 矩阵(${label}):四页非空合并保留 glyph、修正页下标`, () => {
    const { atlas } = makeAtlas(readFileSync(bundlePath(rel), "utf8"), atlasProbe);
    for (let p = 0; p < 4; p++) fillPage(atlas, p, 25);
    assert.equal(atlas.pages.length, 4, `${label}: 前置页数不符`);

    const fresh = atlas._createNewPage();
    assert.equal(atlas.pages.length, 2, `${label}: 合并后页数不符`);
    const merged = atlas.pages[0];
    assert.equal(merged.canvas.width, 1024, `${label}: 合并页宽度不符`);
    assert.equal(merged.glyphs.length, 100, `${label}: 合并丢失 glyph`);
    assert.deepEqual(
      [...new Set(merged.glyphs.map((g) => g.texturePage))],
      [0],
      `${label}: 合并后 texturePage 未统一指向合并页`,
    );
    assert.equal(atlas.pages[1], fresh, `${label}: 新页返回值不符`);
    // 非空合并页不得进入 _activePages(会被 glyph 放置逻辑在 (0,0) 重叠绘制)
    assert.equal(atlas._activePages.includes(merged), false, `${label}: 非空合并页被复用`);
  });

  test(`深 merge 矩阵(${label}):空页合并不抛错,空合并页回到 _activePages`, () => {
    const { atlas } = makeAtlas(readFileSync(bundlePath(rel), "utf8"), atlasProbe);
    for (let p = 0; p < 3; p++) atlas._createNewPage();
    assert.equal(atlas.pages.length, 4, `${label}: 前置页数不符`);

    // 修复前:`glyphs[0].texturePage` 在空页上 TypeError。
    const fresh = atlas._createNewPage();
    const merged = atlas.pages[0];
    assert.equal(merged.canvas.width, 1024, `${label}: 空页合并宽度不符`);
    assert.equal(merged.glyphs.length, 0, `${label}: 空页合并不应为合并页造 glyph`);
    assert.equal(atlas.pages[1], fresh, `${label}: 空页合并后的新页返回值不符`);
    assert.equal(
      atlas._activePages.includes(merged),
      true,
      `${label}: 空合并页未被登记为可复用页`,
    );
  });

  test(`深 merge 矩阵(${label}):未打补丁的同一产物在矩阵上失败`, () => {
    // 证明矩阵对修复敏感:剥掉 atlas 补丁后,clear 不释放 glyph、
    // 空页合并直接 TypeError。
    const pristine = restorePristine(readFileSync(bundlePath(rel), "utf8"));
    const { atlas, AtlasPage } = makeAtlas(pristine, atlasProbe);
    fillPage(atlas, 0, 100);
    atlas.pages[0].clear();
    assert.notEqual(atlas.pages[0].glyphs.length, 0, `${label}: 未打补丁产物竟然释放了 glyph(矩阵失效)`);

    const empty = new AtlasPage(makeFakeDocument(), 512);
    const clean = makeAtlas(pristine, atlasProbe);
    for (let p = 0; p < 3; p++) clean.atlas._createNewPage();
    assert.throws(
      () => clean.atlas._createNewPage(),
      TypeError,
      `${label}: 未打补丁产物竟然完成空页合并(矩阵失效)`,
    );
    assert.ok(empty.glyphs.length === 0);
  });

  test(`深 merge 矩阵(${label}):clearTexture 后合并出可复用的空页`, () => {
    // clearTexture → 全部页清空 → 下一次 _createNewPage 合并出的 1024px 页
    // 是**空**页:必须进 _activePages 供后续放置,否则每轮维护都会新造页。
    const { atlas } = makeAtlas(readFileSync(bundlePath(rel), "utf8"), atlasProbe);
    for (let p = 0; p < 4; p++) fillPage(atlas, p, 50);
    // 模拟真实光栅化推进过的行状态,让 clearTexture 的守卫通过。
    atlas.pages[0].currentRow.x = 1;
    atlas.clearTexture();
    for (const page of atlas.pages) {
      assert.equal(page.glyphs.length, 0, `${label}: clearTexture 未释放 glyph`);
      assert.equal(page.percentageUsed, 0, `${label}: clearTexture 未归零占比`);
    }

    const fresh = atlas._createNewPage();
    const merged = atlas.pages[0];
    assert.equal(atlas.pages.length, 2, `${label}: 空页合并后页数不符`);
    assert.equal(merged.canvas.width, 1024, `${label}: 空页合并宽度不符`);
    assert.equal(merged.glyphs.length, 0, `${label}: 空页合并不应为合并页造 glyph`);
    assert.equal(merged.percentageUsed, 0, `${label}: 空合并页占比非零`);
    assert.equal(atlas.pages[1], fresh, `${label}: 合并后新页返回值不符`);
    assert.equal(
      atlas._activePages.includes(merged),
      true,
      `${label}: 空合并页未回到 _activePages`,
    );
    assert.equal(atlas._activePages.includes(fresh), true, `${label}: 新页未登记为可复用`);
  });

  test(`深 merge 矩阵(${label}):页数上限且尺寸不可合并时整表淘汰重建`, () => {
    // maxTextureSize=512:512*2 > 512,merge 候选过滤为空 → _evictAllPages。
    const { AtlasPage, TextureAtlas } = loadAtlasClasses(
      readFileSync(bundlePath(rel), "utf8"),
      atlasProbe,
    );
    TextureAtlas.maxAtlasPages = 4;
    TextureAtlas.maxTextureSize = 512;
    const atlas = new TextureAtlas(
      makeFakeDocument(),
      ATLAS_CONFIG,
      {},
      { debug() {}, info() {}, warn() {} },
    );
    for (let p = 0; p < 4; p++) fillPage(atlas, p, 40);
    assert.equal(atlas.pages.length, 4, `${label}: 前置页数不符`);
    const removed = [];
    atlas.onRemoveTextureAtlasCanvas((e) => removed.push(e));
    const versionBefore = atlas.pageLayoutVersion;

    const fresh = atlas._createNewPage();
    assert.equal(atlas.pages.length, 1, `${label}: 淘汰后应只剩新页`);
    assert.equal(atlas.pages[0], fresh, `${label}: 淘汰后新页不是 pages[0]`);
    assert.equal(fresh.canvas.width, 512, `${label}: 重建页宽度不符`);
    assert.equal(fresh.glyphs.length, 0, `${label}: 重建页应为空`);
    assert.equal(atlas._activePages.length, 1, `${label}: 淘汰后 _activePages 未收敛`);
    assert.equal(atlas._activePages[0], fresh, `${label}: _activePages 未指向新页`);
    assert.equal(removed.length, 4, `${label}: 每个被淘汰页都应发失效通知`);
    assert.equal(atlas.pageLayoutVersion, versionBefore + 1, `${label}: 布局版本未递增`);
    assert.ok(AtlasPage, `${label}: AtlasPage 未加载`);
  });
}

test("marker 命中但插入形状损坏时显式抛错,不静默当成已打补丁", () => {
  const bundles = [
    ...WEBGL_TARGETS.map((rel) => ({ rel, patches: WEBGL_PATCHES })),
    ...XTERM_BUNDLES.map((rel) => ({ rel, patches: XTERM_PATCHES })),
  ];
  let checked = 0;
  for (const { rel, patches } of bundles) {
    const src = readFileSync(bundlePath(rel), "utf8");
    for (const p of patches) {
      const m = p.shape.exec(src);
      assert.ok(m, `${rel}: 真实产物应满足 ${p.name} 的插入形状`);
      // 只留 marker、删掉插入代码 = 半截损坏产物(幂等跳过路径会命中 marker)。
      const corrupted = src.slice(0, m.index) + p.marker + src.slice(m.index + m[0].length);
      assert.ok(corrupted.includes(p.marker), `${rel}: 损坏样例应保留 marker`);
      assert.equal(p.shape.test(corrupted), false, `${rel}: 损坏样例不应再满足形状`);
      assert.throws(
        () => applyPatchSet(corrupted, [p]),
        new RegExp(p.name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")),
        `${rel}: ${p.marker} 残留但插入代码缺失时必须抛错`,
      );
      checked += 1;
    }
  }
  assert.ok(checked >= WEBGL_TARGETS.length * WEBGL_PATCHES.length + XTERM_BUNDLES.length, "损坏覆盖不足");
});

// ─── T6 fix round 1:deferred synchronous _action throw ─────────────────
//
// `_innerWrite` 经 `_innerWriteTimer.cancelAndSet(()=>this._innerWrite(e,t),0)`
// 调度时,_action 的**纯同步 throw** 不经 Terminal writer 的 try/catch
// (那是 inline write 路径),也不经 promise-rejection 的 parse-fail 锚点
// —— 异常落在 setTimeout 回调里,失败帧停在 _bufferOffset,onParsed
// 永不触发,会话静默楔死。fix1 补丁用独立锚点/独立 marker 包一层
// try/catch,把同步 throw 接到同一个 __yhXtermParseFail 钩子(归因
// 仍靠 this._callbacks[this._bufferOffset] 的 __yhSessionId)。
test("T6 fix1 deferred sync-throw 补丁:四产物唯一锚点,插入 try/catch 且幂等", () => {
  const syncPatch = XTERM_PATCHES.find(
    (p) => p.marker === "/*yh-fix-parse-fail-sync*/",
  );
  assert.ok(syncPatch, "XTERM_PATCHES 必须注册 parse-fail-sync 补丁");
  for (const rel of XTERM_BUNDLES) {
    const clean = restoreParseFailSyncPristine(
      readFileSync(bundlePath(rel), "utf8"),
    );
    const { src, applied } = applyPatchSet(clean, [syncPatch]);
    assert.equal(applied.length, 1, `${rel}: sync 补丁未应用`);
    assert.match(
      src,
      /cancelAndSet\(\(\)=>\{try\{this\._innerWrite\([A-Za-z_$][\w$]*,[A-Za-z_$][\w$]*\)\}catch\(__yhErr\)\{globalThis\.__yhXtermParseFail&&(?:\/\*yh-fix-parse-fail-sync\*\/)?globalThis\.__yhXtermParseFail\(__yhErr,this\._callbacks\[this\._bufferOffset\]\)\}\},0\)/,
      `${rel}: sync 钩子插入形状错误`,
    );
    const second = applyPatchSet(src, [syncPatch]);
    assert.equal(second.applied.length, 0, `${rel}: 重复应用不应再改内容`);
    assert.equal(second.src, src, `${rel}: 重复应用产生了差异`);
  }
});

test("T6 fix1 deferred sync-throw 锚点漂移显式抛错", () => {
  const syncPatch = XTERM_PATCHES.find(
    (p) => p.marker === "/*yh-fix-parse-fail-sync*/",
  );
  assert.throws(
    () => applyPatchSet("var totallyDifferent = 1;", [syncPatch]),
    /parse-fail-sync/,
    "锚点漂移必须抛出带补丁名的错误",
  );
});

// ─── T6 fix round 2:async parse `.then(c)` 直接续写后的同步 throw ─────
//
// `_innerWrite` 对 async parse 的处置是 `o.catch(h=>…).then(c)`,其中 `c`
// 在**同一个微任务里直接调用** `this._innerWrite(r,h)`(仅当本次写入还没
// 超过 12ms 预算;超了才走 `_scheduleInnerWrite` 的定时器路径)。定时器
// 路径已被 /*yh-fix-parse-fail-sync*/ 包住,这条微任务直呼路径原本没有:
// 下一个缓冲块的 `_action` 若**同步抛错**,异常落进 `.then(c)` 的 promise,
// 变成 unhandled rejection,既不经 parse-fail 钩子,也不经 sync 钩子,该帧
// onParsed 永不触发 = 会话静默楔死、信用不归还。
//
// fix2(/*yh-fix-parse-fail-direct*/)把 `c` 的整个 body 包进 try/catch,
// 接到同一个 `__yhXtermParseFail`(归因仍是 `_callbacks[_bufferOffset]`,
// throw 发生时该下标仍指向失败帧)。下面的用例用**真实 @xterm/headless
// Terminal** 走完 async parse → 恢复直呼 → 同步 throw 全链路:
// 修复前 hookCalls 为空且出现 unhandled rejection,修复后钩子精确命中、
// 无 unhandled rejection。
//
// 复现放在**子进程**里跑:未处理的 rejection / uncaught exception 会被
// node:test 判为当前用例失败,无法在测试进程内断言「它没有发生」。
const WRITEBUFFER_RESUME_SCRIPT = `
import { createRequire } from "node:module";
const require = createRequire(process.cwd() + "/");
const { Terminal } = require("@xterm/headless");
// 把 _innerWrite 的 12ms 预算判定钉成「未超」:否则机器一忙,async parse
// 的续写会被推到 _scheduleInnerWrite 的定时器路径(fix1 覆盖的那条),
// 用例会经由 fix1 而不是 fix2 通过 —— 变成只证明「两个钩子之一命中」。
// clock 只在子进程里被替换,WriteBuffer / parser / 钩子仍是真实产物。
performance.now = () => 0;
const hookCalls = [];
globalThis.__yhXtermParseFail = (err, cb) =>
  hookCalls.push({ error: String(err && err.message), cb: cb && cb.__id });
const rejections = [];
const uncaught = [];
process.on("unhandledRejection", (r) => rejections.push(String(r && r.message)));
process.on("uncaughtException", (e) => uncaught.push(String(e && e.message)));
const term = new Terminal({ cols: 20, rows: 4, scrollback: 10 });
term.parser.registerOscHandler(99, () => Promise.resolve(true));
term.parser.registerOscHandler(98, () => { throw new Error("sync-throw-after-async-parse"); });
const parsed = [];
const onFirst = () => parsed.push(1);
onFirst.__id = "first";
const onFailing = () => parsed.push(2);
onFailing.__id = "failing";
// 计数器证明续写走的是「直呼」而不是定时器:write() 在队列为空时调度一次
// _scheduleInnerWrite(第 1 次),续写若落在定时器分支还会再调度一次。
const wb0 = term._core._writeBuffer;
const realSchedule = wb0._scheduleInnerWrite.bind(wb0);
let scheduleCalls = 0;
wb0._scheduleInnerWrite = (...a) => { scheduleCalls += 1; return realSchedule(...a); };
term.write("\\x1b]99;async\\x07", onFirst);
term.write("\\x1b]98;throw\\x07", onFailing);
setTimeout(() => {
  const wb = term._core._writeBuffer;
  process.stdout.write(JSON.stringify({
    parsed,
    hookCalls,
    rejections,
    uncaught,
    buffered: wb._writeBuffer.length,
    offset: wb._bufferOffset,
    failingCb: wb._callbacks[wb._bufferOffset] === onFailing,
    scheduleCalls,
  }, null, 0));
  term.dispose();
}, 100);
`;

test("T6 fix2 resume 直呼同步 throw:钩子命中失败帧、无 unhandled rejection", () => {
  // 产物必须是打过 fix2 的那份;stale node_modules 直接给出可读诊断。
  for (const rel of XTERM_BUNDLES) {
    assert.ok(
      readFileSync(bundlePath(rel), "utf8").includes("/*yh-fix-parse-fail-direct*/"),
      `${rel}: 缺少 fix2 勾子,先跑 npm run postinstall(patch-xterm)`,
    );
  }
  const child = spawnSync(
    process.execPath,
    ["--input-type=module", "-e", WRITEBUFFER_RESUME_SCRIPT],
    { cwd: root, encoding: "utf8" },
  );
  assert.equal(child.status, 0, `复现子进程失败: ${child.stderr}`);
  const out = JSON.parse(child.stdout);
  // 成功帧的 onParsed 正常触发;失败帧的 onParsed 不触发(帧停在原地)。
  assert.deepEqual(out.parsed, [1], "只有成功帧应触发 onParsed");
  // fix2 的核心:同步 throw 精确归因到失败帧的 onParsed 并上报。
  assert.deepEqual(
    out.hookCalls,
    [{ error: "sync-throw-after-async-parse", cb: "failing" }],
    "钩子必须命中,且归因到失败帧的回调(而不是别的帧)",
  );
  assert.deepEqual(out.rejections, [], "同步 throw 不得再变成 unhandled rejection");
  assert.deepEqual(out.uncaught, [], "不得出现未捕获异常");
  // 路径证据:全程只调度过 1 次 _scheduleInnerWrite(队列为空时的首次写入)。
  // 若续写落到定时器分支(clock 未钉住时机器一忙就会),这里会是 2,钩子
  // 便可能来自 fix1 —— 该断言保证本用例只证明 fix2 的直呼路径。
  assert.equal(out.scheduleCalls, 1, "续写不得走 _scheduleInnerWrite 定时器分支");
  // 与 fix1 一致:不新增重试,失败帧停在原地,只有会话关闭 + dispose 会清理。
  assert.equal(out.failingCb, true, "失败帧回调应仍可定位");
  assert.equal(out.buffered, 2, "队列保持原样(不发明 ACK、不清队列)");
  assert.equal(out.offset, 1, "停在失败帧");
});

test("T6 fix2 resume 同步 throw 补丁:四产物唯一锚点,插入 try/catch 且幂等", () => {
  const directPatch = XTERM_PATCHES.find(
    (p) => p.marker === "/*yh-fix-parse-fail-direct*/",
  );
  assert.ok(directPatch, "XTERM_PATCHES 必须注册 parse-fail-direct 补丁");
  const insertShape =
    /\{try\{this\._store\.isDisposed\|\|\(performance\.now\(\)-[A-Za-z_$][\w$]*>=12\?this\._scheduleInnerWrite\(0,[A-Za-z_$][\w$]*\):this\._innerWrite\([A-Za-z_$][\w$]*,[A-Za-z_$][\w$]*\)\)\}catch\(__yhErr\)\{globalThis\.__yhXtermParseFail&&(?:\/\*yh-fix-parse-fail-direct\*\/)?globalThis\.__yhXtermParseFail\(__yhErr,this\._callbacks\[this\._bufferOffset\]\)\}\}/;
  for (const rel of XTERM_BUNDLES) {
    const clean = restoreParseFailDirectPristine(readFileSync(bundlePath(rel), "utf8"));
    const { src, applied } = applyPatchSet(clean, [directPatch]);
    assert.equal(applied.length, 1, `${rel}: fix2 补丁未应用`);
    assert.match(src, insertShape, `${rel}: fix2 钩子插入形状错误`);
    const second = applyPatchSet(src, [directPatch]);
    assert.equal(second.applied.length, 0, `${rel}: 重复应用不应再改内容`);
    assert.equal(second.src, src, `${rel}: 重复应用产生了差异`);
  }
});

test("T6 fix2 resume 同步 throw 锚点漂移显式抛错", () => {
  const directPatch = XTERM_PATCHES.find(
    (p) => p.marker === "/*yh-fix-parse-fail-direct*/",
  );
  assert.throws(
    () => applyPatchSet("var totallyDifferent = 1;", [directPatch]),
    /parse-fail-direct/,
    "锚点漂移必须抛出带补丁名的错误",
  );
});

/** 剥掉 fix2 插入,得到可重新应用的源码(对已打/未打补丁产物均幂等)。 */
function restoreParseFailDirectPristine(src) {
  return src.replace(
    /\{try\{(this\._store\.isDisposed\|\|\(performance\.now\(\)-([A-Za-z_$][\w$]*)>=12\?this\._scheduleInnerWrite\(0,([A-Za-z_$][\w$]*)\):this\._innerWrite\(\2,\3\)\))\}catch\(__yhErr\)\{globalThis\.__yhXtermParseFail&&(?:\/\*yh-fix-parse-fail-direct\*\/)?globalThis\.__yhXtermParseFail\(__yhErr,this\._callbacks\[this\._bufferOffset\]\)\}\}/,
    (_m, body) => `{${body}}`,
  );
}

test("empty-maxlen 补丁:四产物唯一锚点,空 buffer 缩容同步 maxLength 且幂等", () => {
  const emptyMaxLen = XTERM_PATCHES.find(
    (p) => p.marker === "/*yh-fix-empty-maxlen*/",
  );
  assert.ok(emptyMaxLen, "XTERM_PATCHES 必须注册 empty-maxlen 补丁");
  for (const rel of XTERM_BUNDLES) {
    const clean = restorePristineXtermOnly(readFileSync(bundlePath(rel), "utf8"));
    const { src, applied } = applyPatchSet(clean, [emptyMaxLen]);
    assert.equal(applied.length, 1, `${rel}: empty-maxlen 补丁未应用`);
    assert.match(src, emptyMaxLen.shape, `${rel}: empty-maxlen 插入形状错误`);
    const second = applyPatchSet(src, [emptyMaxLen]);
    assert.equal(second.applied.length, 0, `${rel}: 重复应用不应再改内容`);
    assert.equal(second.src, src, `${rel}: 重复应用产生了差异`);
  }
});

test("empty-maxlen 锚点漂移显式抛错", () => {
  const emptyMaxLen = XTERM_PATCHES.find(
    (p) => p.marker === "/*yh-fix-empty-maxlen*/",
  );
  assert.throws(
    () => applyPatchSet("var totallyDifferent = 1;", [emptyMaxLen]),
    /empty-buffer maxLength shrink/,
    "锚点漂移必须抛出带补丁名的错误",
  );
});

test("#6063 旧无界形态可在已有 node_modules 上原位升级到有界形态并保持幂等", () => {
  const patch6063 = XTERM_PATCHES.find((p) => p.marker === "/*yh-fix-6063*/");
  assert.ok(patch6063, "XTERM_PATCHES 必须注册 #6063 补丁");
  for (const rel of XTERM_BUNDLES) {
    const installed = readFileSync(bundlePath(rel), "utf8");
    const m = patch6063.shape.exec(installed);
    assert.ok(m, `${rel}: 已安装产物应满足新版 #6063 形状`);
    // 将新版 #6063 改回旧版无界形态，模拟已有 node_modules 升级前状态。
    const whileIdx = m[0].indexOf("while(");
    const legacy =
      "/*yh-fix-6063*/" +
      m[0].slice(whileIdx).replace("this.lines.length<this.lines.maxLength&&", "");
    assert.match(legacy, patch6063.legacyShape, `${rel}: 构造的旧形态不匹配 legacyShape`);
    const withLegacy =
      installed.slice(0, m.index) + legacy + installed.slice(m.index + m[0].length);

    const upgraded = applyPatchSet(withLegacy, [patch6063]);
    assert.equal(upgraded.applied.length, 1, `${rel}: 旧 #6063 应触发原位升级`);
    assert.equal(upgraded.src, installed, `${rel}: 原位升级结果应与全新打补丁逐字节一致`);

    const again = applyPatchSet(upgraded.src, [patch6063]);
    assert.equal(again.applied.length, 0, `${rel}: 升级后重复运行应幂等`);

    // 混装旧无界 + 新有界、重复两份旧无界、或残留孤立 marker 均必须判为损坏并抛错。
    const mixed =
      installed.slice(0, m.index) + legacy + installed.slice(m.index);
    assert.throws(
      () => applyPatchSet(mixed, [patch6063]),
      /duplicate marker/,
      `${rel}: 混装旧无界与新有界 #6063 必须拒绝`,
    );

    const doubleLegacy =
      installed.slice(0, m.index) + legacy + legacy + installed.slice(m.index + m[0].length);
    assert.throws(
      () => applyPatchSet(doubleLegacy, [patch6063]),
      /duplicate marker/,
      `${rel}: 重复两份旧 #6063 必须拒绝`,
    );

    const orphanedExtra =
      installed.slice(0, m.index) + "/*yh-fix-6063*/" + installed.slice(m.index);
    assert.throws(
      () => applyPatchSet(orphanedExtra, [patch6063]),
      /duplicate marker/,
      `${rel}: 额外孤立 #6063 marker 必须拒绝`,
    );
  }
});

test("七个 xterm 补丁在同一产物上可叠加(互不吃掉对方)", () => {
  // 含 #6063 / empty-maxlen 与 fix1 / fix2 在内，全部剥掉后重新整套应用，
  // 结果必须逐字节回到已安装产物。
  const strip = (src) =>
    restoreParseFailSyncPristine(
      restoreParseFailDirectPristine(
        restoreParseFailPristine(
          restorePristineXtermOnly(src),
        ),
      ),
    );
  for (const rel of XTERM_BUNDLES) {
    const installed = readFileSync(bundlePath(rel), "utf8");
    const clean = strip(installed);
    const { src, applied } = applyPatchSet(clean, XTERM_PATCHES);
    assert.equal(applied.length, XTERM_PATCHES.length, `${rel}: 整套补丁未全部应用`);
    assert.equal(src, installed, `${rel}: 整套重放未收敛到已安装产物`);
    const second = applyPatchSet(src, XTERM_PATCHES);
    assert.equal(second.applied.length, 0, `${rel}: 整套重复应用不应再改动`);
  }
});

/** 剥掉 #6063 / #6046 / drift / empty-maxlen 补丁的插入(只对 xterm 产物用)。 */
function restorePristineXtermOnly(src) {
  return src
    .replace(
      /\/\*yh-fix-6063\*\/if\(this\.ybase\+([A-Za-z_$][\w$]*)>this\.lines\.maxLength\)\{this\.ybase=Math\.max\(0,this\.lines\.maxLength-\1\);this\.ydisp=Math\.min\(this\.ydisp,this\.ybase\);\}while\(this\.lines\.length<this\.lines\.maxLength&&this\.lines\.length<this\.ybase\+\1\)this\.lines\.push\(new [A-Za-z_$][\w$.]*\(this\._stringCache,[A-Za-z_$][\w$]*,[A-Za-z_$][\w$]*,!1\)\);/,
      "",
    )
    .replace(
      /\/\*yh-fix-6063\*\/while\(this\.lines\.length<this\.ybase\+[A-Za-z_$][\w$]*\)this\.lines\.push\(new [A-Za-z_$][\w$.]*\(this\._stringCache,[A-Za-z_$][\w$]*,[A-Za-z_$][\w$]*,!1\)\);/,
      "",
    )
    .replace(/\/\*yh-fix-6046\*\/this\._bufferService\.isUserScrolling=!1,/, "")
    .replace(
      /(this\.isUserScrolling&&\([A-Za-z_$][\w$]*\.ydisp=Math\.max\([A-Za-z_$][\w$]*\.ydisp-1,0\)),\/\*yh-fix-drift\*\/[A-Za-z_$][\w$]*\.ydisp===0&&\(this\.isUserScrolling=!1\)\)/,
      "$1)",
    )
    .replace(
      /if\(\/\*yh-fix-empty-maxlen\*\/\(([A-Za-z_$][\w$]*)>this\.lines\.maxLength\|\|this\.lines\.length===0&&\1<this\.lines\.maxLength\)&&\(this\.lines\.maxLength=\1\),this\.lines\.length>0\)\{/,
      "if($1>this.lines.maxLength&&(this.lines.maxLength=$1),this.lines.length>0){",
    );
}

/** 剥掉 fix1 插入,得到可重新应用的源码(对已打/未打补丁产物均幂等)。 */
function restoreParseFailSyncPristine(src) {
  return src.replace(
    /cancelAndSet\(\(\)=>\{try\{this\._innerWrite\([A-Za-z_$][\w$]*,[A-Za-z_$][\w$]*\)\}catch\(__yhErr\)\{globalThis\.__yhXtermParseFail&&(?:\/\*yh-fix-parse-fail-sync\*\/)?globalThis\.__yhXtermParseFail\(__yhErr,this\._callbacks\[this\._bufferOffset\]\)\}\},0\)/,
    (m) => {
      const inner = /this\._innerWrite\(([A-Za-z_$][\w$]*),([A-Za-z_$][\w$]*)\)/.exec(m);
      return `cancelAndSet(()=>this._innerWrite(${inner[1]},${inner[2]}),0)`;
    },
  );
}
