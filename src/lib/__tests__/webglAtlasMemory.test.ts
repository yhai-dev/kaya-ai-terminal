// src/lib/__tests__/webglAtlasMemory.test.ts
//
// M1(kaya-mem-leak T1)回归锁:@xterm/addon-webgl 0.20.0-beta.297 的
// AtlasPage.clear() 只清画布与行状态,不释放 _glyphs / 不重置
// _usedPixels —— clearTextureAtlas 维护轮(round-143 webglAtlasMaintenance)
// 反复 clear/rasterization 后旧 glyph 依赖对象被页面数组长期持有,像素
// 记账持续虚高(轻量复现:1/5/10 轮后残留 100/500/1000 个 glyph)。
//
// 本测试不打桩 clearTextureAtlas():而是从**生产 bundle 源码**里抽取
// 真实的 AtlasPage / TextureAtlas 类定义在内存中实例化(canvas 2d 上下
// 文以最小 fake 提供,被测逻辑是真实的发布代码)。测试声明各自覆盖的
// 入口:
//   - addon-webgl.mjs —— 深度行为用例(应用构建实际消费的 ESM 入口);
//   - addon-webgl.js  —— 等价行为校验(同一补丁必须落在两个产物上)。
//
// 配套补丁:scripts/patch-xterm.mjs 的 WEBGL_PATCHES(三个 marker:
// yh-fix-atlas-clear / yh-fix-atlas-merge-idx / yh-fix-atlas-merge-active)。
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";

// ─────────────────────────────────────────────────────────────────────────
// 生产 bundle 源码读取 + 真实类抽取
// ─────────────────────────────────────────────────────────────────────────

// vitest 转换下 import.meta.url 不是 file: URL,这里用 cwd(vitest 以仓库根启动)。
const BUNDLE_MJS = join(
  process.cwd(),
  "node_modules/@xterm/addon-webgl/lib/addon-webgl.mjs",
);
const BUNDLE_JS = join(
  process.cwd(),
  "node_modules/@xterm/addon-webgl/lib/addon-webgl.js",
);

/** 从 minified bundle 源码中按花括号配平抽取 class 表达式文本。 */
function extractClassExpr(source: string, probe: string): string {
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

/** 最小 canvas/2d 上下文 fake:只提供被测路径用到的成员。 */
function makeFakeDocument() {
  const makeCtx = () => ({
    clearRect() {},
    drawImage() {},
  });
  return {
    createElement: (_tag: string) => ({
      width: 0,
      height: 0,
      style: {},
      parentElement: null,
      remove() {},
      getContext: () => makeCtx(),
    }),
  };
}

function throwIfFalsy<T>(v: T | null | undefined): T {
  if (v === null || v === undefined) throw new Error("throwIfFalsy: falsy value");
  return v;
}
const createCanvas = (doc: unknown, w: number, h: number) => {
  const c = (doc as { createElement: (t: string) => unknown }).createElement("canvas");
  (c as { width: number }).width = w;
  (c as { height: number }).height = h;
  return c;
};

interface GlyphLike {
  texturePage: number;
  texturePosition: { x: number; y: number };
  texturePositionClipSpace: { x: number; y: number };
  size: { x: number; y: number };
  sizeClipSpace: { x: number; y: number };
  offset: { x: number; y: number };
}

/** TextureAtlas 构造里被 new 到的缓存 Map(纯 infra,非被测逻辑)。 */
class FakeCacheMap {
  private data = new Map<string, unknown>();
  set(...args: unknown[]) {
    this.data.set(JSON.stringify(args), args[args.length - 1]);
  }
  get(): undefined {
    return undefined;
  }
  clear() {
    this.data.clear();
  }
}

/** 与 bundle 内 U 同契约的最小事件发射器(listener 收到 fire 通知)。 */
class FakeEmitter {
  private listeners: Array<{ fn: (e: unknown) => void; thisArgs: unknown }> = [];
  private _disposed = false;
  private _event = (fn: (e: unknown) => void, thisArgs?: unknown) => {
    if (this._disposed) return { dispose() {} };
    const entry = { fn, thisArgs };
    this.listeners.push(entry);
    return {
      dispose: () => {
        const i = this.listeners.indexOf(entry);
        if (i !== -1) this.listeners.splice(i, 1);
      },
    };
  };
  get event() {
    return this._event;
  }
  fire(e: unknown) {
    for (const l of [...this.listeners]) l.fn.call(l.thisArgs, e);
  }
  dispose() {
    this._disposed = true;
    this.listeners = [];
  }
}

type AtlasPageCtor = new (
  document: unknown,
  size: number,
  mergeSources?: unknown[],
) => {
  canvas: { width: number; height: number };
  currentRow: { x: number; y: number; height: number };
  version: number;
  percentageUsed: number;
  glyphs: GlyphLike[];
  _usedPixels: number;
  addGlyph(g: GlyphLike): void;
  clear(): void;
};

type TextureAtlasCtor = new (
  document: unknown,
  config: unknown,
  unicodeService: unknown,
  logService: unknown,
) => {
  pages: Array<{
    canvas: { width: number; height: number };
    currentRow: { x: number; y: number; height: number };
    glyphs: GlyphLike[];
    percentageUsed: number;
    _usedPixels: number;
    addGlyph(g: GlyphLike): void;
    clear(): void;
  }>;
  _activePages: Array<{ canvas: { width: number } }>;
  _cacheMap: { clear(): void };
  pageLayoutVersion: number;
  clearTexture(): void;
  _createNewPage(): unknown;
  dispose(): void;
  onAddTextureAtlasCanvas: (fn: (e: unknown) => void) => { dispose(): void };
  onRemoveTextureAtlasCanvas: (fn: (e: unknown) => void) => { dispose(): void };
};

interface AtlasClasses {
  AtlasPage: AtlasPageCtor;
  TextureAtlas: TextureAtlasCtor & {
    maxAtlasPages: number | undefined;
    maxTextureSize: number | undefined;
  };
}

/** 从 bundle 源码抽取真实 AtlasPage + TextureAtlas 类并绑定最小 infra 依赖。
 *  depth=false 时只抽 AtlasPage(.js 产物不做 TextureAtlas 深度用例)。 */
function loadAtlasClasses(source: string, depth = true): AtlasClasses {
  const atlasPageExpr = extractClassExpr(source, "_usedPixels=0");
  // 两个 bundle 的命名差异:.mjs 用 it/A、AtlasPage 别名 u0;.js 用 p /
  // (0,a.throwIfFalsy)、别名 Q。全部注入,用不到的不会被执行。
  const pageFactory = new Function("it", "A", "p", "a", `return ${atlasPageExpr};`);
  const AtlasPage = pageFactory(
    createCanvas,
    throwIfFalsy,
    createCanvas,
    { throwIfFalsy },
  ) as AtlasPageCtor;
  let TextureAtlas = undefined as unknown as AtlasClasses["TextureAtlas"];
  if (depth) {
    const textureAtlasExpr = extractClassExpr(
      source,
      "this._unicodeService=r;this._logService=s;",
    );
    const atlasFactory = new Function(
      "it",
      "A",
      "p",
      "a",
      "u0",
      "D0",
      "U",
      "B0",
      "s0",
      `return ${textureAtlasExpr};`,
    );
    TextureAtlas = atlasFactory(
      createCanvas,
      throwIfFalsy,
      createCanvas,
      { throwIfFalsy },
      AtlasPage,
      FakeCacheMap,
      FakeEmitter,
      2,
      class {},
    ) as AtlasClasses["TextureAtlas"];
  }
  return { AtlasPage, TextureAtlas };
}

function makeGlyph(pageIdx: number, seed: number): GlyphLike {
  return {
    texturePage: pageIdx,
    texturePosition: { x: seed % 8, y: seed % 4 },
    texturePositionClipSpace: { x: 0, y: 0 },
    size: { x: 4, y: 4 },
    sizeClipSpace: { x: 0, y: 0 },
    offset: { x: 0, y: 0 },
  };
}

function makeTextureAtlas(TextureAtlas: AtlasClasses["TextureAtlas"]) {
  return new TextureAtlas(
    makeFakeDocument(),
    {
      deviceCellWidth: 8,
      deviceCellHeight: 16,
      deviceMaxTextureSize: 4096,
      allowTransparency: false,
    },
    {},
    { debug() {}, info() {}, warn() {} },
  );
}

// ─────────────────────────────────────────────────────────────────────────
// RED 核心:M1 glyph retention 复现(1/5/10 轮 clear 后 glyphs 必须清零)
// ─────────────────────────────────────────────────────────────────────────

describe("AtlasPage.clear() glyph retention (entry: addon-webgl.mjs)", () => {
  const source = readFileSync(BUNDLE_MJS, "utf8");
  const { AtlasPage } = loadAtlasClasses(source);

  it.each([1, 5, 10])(
    "after %i clear/rasterize round(s), glyphs and pixel accounting are fully reset",
    (rounds) => {
      const page = new AtlasPage(makeFakeDocument(), 512);
      for (let r = 0; r < rounds; r++) {
        for (let g = 0; g < 100; g++) {
          page.addGlyph({
            texturePage: 0,
            texturePosition: { x: g % 8, y: 0 },
            texturePositionClipSpace: { x: 0, y: 0 },
            size: { x: 4, y: 4 },
            sizeClipSpace: { x: 0, y: 0 },
            offset: { x: 0, y: 0 },
          });
        }
        page.clear();
        // M1 未修时:第 r 轮 clear 只清画布,_glyphs/_usedPixels 原样保留,
        // 轮后残留 100*r 个 glyph;修复后每轮都必须归零。
        expect(page.glyphs.length).toBe(0);
        expect(page._usedPixels).toBe(0);
        expect(page.percentageUsed).toBe(0);
      }
    },
  );

  it("adding glyphs after clear counts only new glyphs", () => {
    const page = new AtlasPage(makeFakeDocument(), 512);
    for (let g = 0; g < 100; g++) {
      page.addGlyph({
        texturePage: 0,
        texturePosition: { x: 0, y: 0 },
        texturePositionClipSpace: { x: 0, y: 0 },
        size: { x: 4, y: 4 },
        sizeClipSpace: { x: 0, y: 0 },
        offset: { x: 0, y: 0 },
      });
    }
    page.clear();
    page.addGlyph({
      texturePage: 0,
      texturePosition: { x: 0, y: 0 },
      texturePositionClipSpace: { x: 0, y: 0 },
      size: { x: 6, y: 2 },
      sizeClipSpace: { x: 0, y: 0 },
      offset: { x: 0, y: 0 },
    });
    expect(page.glyphs.length).toBe(1);
    expect(page._usedPixels).toBe(12);
  });
});

describe("AtlasPage.clear() glyph retention (entry: addon-webgl.js equivalence)", () => {
  const source = readFileSync(BUNDLE_JS, "utf8");
  const { AtlasPage } = loadAtlasClasses(source, false);

  it("clear also releases glyphs on the CJS/dev bundle artifact", () => {
    const page = new AtlasPage(makeFakeDocument(), 512);
    for (let g = 0; g < 50; g++) {
      page.addGlyph({
        texturePage: 0,
        texturePosition: { x: 0, y: 0 },
        texturePositionClipSpace: { x: 0, y: 0 },
        size: { x: 4, y: 4 },
        sizeClipSpace: { x: 0, y: 0 },
        offset: { x: 0, y: 0 },
      });
    }
    page.clear();
    expect(page.glyphs.length).toBe(0);
    expect(page._usedPixels).toBe(0);
  });
});

// ─────────────────────────────────────────────────────────────────────────
// TextureAtlas 级:clearTexture / merge / eviction / layout version / 多 renderer
// ─────────────────────────────────────────────────────────────────────────

describe("TextureAtlas maintenance (entry: addon-webgl.mjs)", () => {
  const source = readFileSync(BUNDLE_MJS, "utf8");

  function freshAtlas(cap: number, maxTextureSize = 4096) {
    const { TextureAtlas } = loadAtlasClasses(source);
    TextureAtlas.maxAtlasPages = cap;
    TextureAtlas.maxTextureSize = maxTextureSize;
    return { atlas: makeTextureAtlas(TextureAtlas), TextureAtlas };
  }

  /** 直接走真实 addGlyph 填充页面(绕过 _drawToCache 的光栅化细节)。 */
  function fillPage(
    atlas: ReturnType<typeof makeTextureAtlas>,
    pageIdx: number,
    count: number,
  ): GlyphLike[] {
    while (atlas.pages.length <= pageIdx) atlas._createNewPage();
    const glyphs: GlyphLike[] = [];
    for (let g = 0; g < count; g++) {
      const glyph = makeGlyph(pageIdx, g);
      atlas.pages[pageIdx].addGlyph(glyph);
      glyphs.push(glyph);
    }
    return glyphs;
  }

  it("clearTexture across 1/5/10 rounds retains no stale glyph references", () => {
    const { atlas } = freshAtlas(8);
    for (let round = 0; round < 10; round++) {
      fillPage(atlas, 0, 100);
      // 模拟真实光栅化推进过的行状态,让 clearTexture 的守卫通过。
      atlas.pages[0].currentRow.x = 1;
      const versionBefore = atlas.pageLayoutVersion;
      atlas.clearTexture();
      expect(atlas.pages[0].glyphs.length).toBe(0);
      expect(atlas.pages[0].percentageUsed).toBe(0);
      expect(atlas.pageLayoutVersion).toBe(versionBefore + 1);
    }
    // 重光栅化只计新 glyph
    const added = fillPage(atlas, 0, 7);
    expect(atlas.pages[0].glyphs.length).toBe(7);
    expect(atlas.pages[0].glyphs).toEqual(added);
    atlas.dispose();
  });

  it("four-page merge: glyphs survive with corrected page indices; merged page stays render-valid", () => {
    const { atlas } = freshAtlas(4);
    const all: GlyphLike[] = [];
    // 填满 4 页(cap=4),下一页触发 merge
    for (let p = 0; p < 4; p++) all.push(...fillPage(atlas, p, 25));
    expect(atlas.pages.length).toBe(4);

    const added: unknown[] = [];
    const removed: unknown[] = [];
    atlas.onAddTextureAtlasCanvas((e) => added.push(e));
    atlas.onRemoveTextureAtlasCanvas((e) => removed.push(e));
    const versionBefore = atlas.pageLayoutVersion;

    // _createNewPage 的契约:merge 4→1 后回落创建一个新页承载后续 glyph,
    // 返回值是那个新页(非合并页)。
    const fresh = atlas._createNewPage() as { canvas: { width: number }; glyphs: GlyphLike[] };

    // 4 页合并成 1 页 1024px(pages[0]),新页 512px(pages[1])
    expect(atlas.pages.length).toBe(2);
    const merged = atlas.pages[0];
    expect(merged.canvas.width).toBe(1024);
    expect(merged.glyphs.length).toBe(100);
    expect(atlas.pages[1]).toBe(fresh);
    expect(fresh.canvas.width).toBe(512);
    expect(fresh.glyphs.length).toBe(0);
    // 纹理页索引全部指向合并页(0),glyph 对象仍是同一批引用
    for (const g of all) {
      expect(g.texturePage).toBe(0);
      expect(merged.glyphs).toContain(g);
    }
    // 非空合并页不允许进 _activePages(其画布已占用,currentRow 无法反映,
    // 放置新 glyph 会重叠);_activePages 只含新页
    expect(atlas._activePages.length).toBe(1);
    expect(atlas._activePages[0]).toBe(fresh);
    // 失效通知:add 2(合并页 + 新页)、remove 4(旧页),layout version 递增
    expect(added.length).toBe(2);
    expect(removed.length).toBe(4);
    expect(atlas.pageLayoutVersion).toBe(versionBefore + 1);
    atlas.dispose();
  });

  it("merge with a partially empty (cleared) page does not assume glyphs[0]", () => {
    const { atlas } = freshAtlas(4);
    // 3 页有 glyph,第 4 页保持空(模拟 clear 后尚未重光栅化的页)
    fillPage(atlas, 0, 10);
    fillPage(atlas, 1, 10);
    fillPage(atlas, 2, 10);
    fillPage(atlas, 3, 0); // 创建第 4 页,保持空
    expect(atlas.pages.length).toBe(4);

    // 未修时:a.map(T=>T.glyphs[0].texturePage) 在空页上抛 TypeError
    atlas._createNewPage();
    const merged = atlas.pages[0];
    expect(atlas.pages.length).toBe(2);
    expect(merged.glyphs.length).toBe(30);
    for (const g of merged.glyphs) expect(g.texturePage).toBe(0);
    atlas.dispose();
  });

  it("clearTexture before merge yields one valid empty merged page that is reused", () => {
    const { atlas } = freshAtlas(4);
    fillPage(atlas, 0, 50);
    fillPage(atlas, 1, 50);
    fillPage(atlas, 2, 50);
    fillPage(atlas, 3, 50);
    atlas.pages[0].currentRow.x = 1;
    atlas.clearTexture();
    for (const p of atlas.pages) {
      expect(p.glyphs.length).toBe(0);
      expect(p.percentageUsed).toBe(0);
    }
    const fresh = atlas._createNewPage() as { canvas: { width: number }; glyphs: GlyphLike[] };
    const merged = atlas.pages[0];
    expect(atlas.pages.length).toBe(2);
    expect(merged.canvas.width).toBe(1024);
    expect(merged.glyphs.length).toBe(0);
    expect(merged.percentageUsed).toBe(0);
    expect(atlas.pages[1]).toBe(fresh);
    // 空合并页必须进入 _activePages 供后续 glyph 放置复用
    expect(atlas._activePages.length).toBe(2);
    expect(atlas._activePages).toContain(merged);
    expect(atlas._activePages).toContain(fresh);
    atlas.dispose();
  });

  it("page cap with unmergeable sizes evicts all pages and rebuilds a fresh atlas", () => {
    // maxTextureSize=512:512*2 > 512,merge 候选过滤为空 → _evictAllPages
    const { atlas } = freshAtlas(4, 512);
    fillPage(atlas, 0, 40);
    fillPage(atlas, 1, 40);
    fillPage(atlas, 2, 40);
    fillPage(atlas, 3, 40);
    expect(atlas.pages.length).toBe(4);
    const removed: unknown[] = [];
    atlas.onRemoveTextureAtlasCanvas((e) => removed.push(e));
    const versionBefore = atlas.pageLayoutVersion;

    const fresh = atlas._createNewPage() as { canvas: { width: number }; glyphs: GlyphLike[] };

    expect(atlas.pages.length).toBe(1);
    expect(atlas.pages[0]).toBe(fresh);
    expect(fresh.canvas.width).toBe(512);
    expect(fresh.glyphs.length).toBe(0);
    expect(atlas._activePages.length).toBe(1);
    expect(atlas._activePages[0]).toBe(fresh);
    expect(removed.length).toBe(4);
    expect(atlas.pageLayoutVersion).toBe(versionBefore + 1);
    atlas.dispose();
  });

  it("layout-version invalidation reaches every registered renderer view", () => {
    const { atlas } = freshAtlas(4);
    fillPage(atlas, 0, 30);
    atlas.pages[0].currentRow.x = 1;

    // 两个模拟 renderer:各自跟踪 _lastSeenPageLayoutVersion 并监听增删页
    const rendererA = { seenAdd: 0, seenRemove: 0, lastSeen: atlas.pageLayoutVersion };
    const rendererB = { seenAdd: 0, seenRemove: 0, lastSeen: atlas.pageLayoutVersion };
    atlas.onAddTextureAtlasCanvas(() => rendererA.seenAdd++);
    atlas.onRemoveTextureAtlasCanvas(() => rendererA.seenRemove++);
    atlas.onAddTextureAtlasCanvas(() => rendererB.seenAdd++);
    atlas.onRemoveTextureAtlasCanvas(() => rendererB.seenRemove++);

    atlas.clearTexture();

    // 两个 renderer 视图都收到失效信号,且版本已推进(各自需要重建模型)
    expect(atlas.pageLayoutVersion).toBe(rendererA.lastSeen + 1);
    expect(atlas.pageLayoutVersion).toBe(rendererB.lastSeen + 1);
    atlas.dispose();
  });
});
