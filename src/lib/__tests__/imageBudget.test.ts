// 2026-11-12 前端 live 图片 dataURL 预算(Task 7,内存泄漏修复):
// 32 MiB live dataURL 预算的确定性账目/淘汰/reject 语义。
//
// 口径(见 docs/superpowers/reports/2026-11-11-kaya-mem-leak-sdd/task-7-brief.md):
// - 预算按 dataURL.length 计(dataURL 是 ASCII,字符数 == UTF-8 字节数,
//   O(1) 无二次拷贝)。这是确定性的「源字节账目」,不是 RSS/GC 断言。
// - 账源保守合计:store Message.images + Composer pending +
//   lastSentImages(in-flight / failed retry 源)。同一来源在 pending →
//   store 交接窗口被重复计入是**有意的过度估计**(比漏账安全)。
// - 超预算时先淘汰最旧的合格终态消息图片 payload;「合格」= 非 pending、
//   非当前 lastSentImages 保护源、非活动发送路径。淘汰只摘掉 dataURL 强
//   引用,保留 imageCount 与 path(发送给 agent 的路径交接)以及
//   id/mime/bytes 元数据;不删消息文本、不动 Rust 会话图片与 tmp-images
//   文件。无足够合格 payload → 明确拒绝新粘贴(toast 由调用方出)。
//
// RED:模块 ../imageBudget 尚不存在 —— 本文件先写,import 即红。

import { describe, it, expect, beforeEach, afterEach } from "vitest";
import {
  LIVE_IMAGE_BUDGET_BYTES,
  setImageBudgetForTests,
  setPendingImageDraftForBudget,
  reserveImageBudget,
  currentImageBudget,
  imageDataUrlBytes,
  accountLiveImageBytes,
  enforceImageBudget,
  enforceImageBudgetForAddition,
} from "../imageBudget";
import { useStore, type Message } from "../store";
import {
  setLastSentImages,
  getLastSentImages,
} from "../lastSentImages";
import { sanitizeForPersist } from "../messagesPersist";

// 构造确定性长度的 dataURL(ASCII,'x'.repeat 精确控长)。
// ch 区分同长度的不同逻辑图片 —— dataUrlOf(200,"a") 与
// dataUrlOf(200,"b") 是不同字符串(lastSent 保护集按 dataUrl 判归属)。
function dataUrlOf(len: number, ch = "x"): string {
  // "data:image/png;base64," 前缀 + 填充,总长恰好 len。
  const prefix = "data:image/png;base64,";
  if (len <= prefix.length) return prefix.slice(0, len);
  return prefix + ch.repeat(len - prefix.length);
}

function makeImg(id: string, dataUrlLen: number, path?: string) {
  return {
    id,
    mime: "image/png",
    dataUrl: dataUrlOf(dataUrlLen),
    bytes: 3,
    ...(path ? { path } : {}),
  };
}

function makeMsg(id: string, images: Message["images"]): Message {
  return {
    id,
    role: "user",
    content: `文本-${id}`,
    createdAt: 0,
    ...(images ? { images } : {}),
  };
}

function setMessages(messages: Message[]): void {
  useStore.setState({ messages });
}

beforeEach(() => {
  setImageBudgetForTests(null);
  setPendingImageDraftForBudget([]);
  setLastSentImages(null);
  setMessages([]);
});

afterEach(() => {
  setImageBudgetForTests(null);
  setPendingImageDraftForBudget([]);
  setLastSentImages(null);
  setMessages([]);
});

describe("imageBudget — 常量与账目口径", () => {
  it("默认预算为 32 MiB,测试可覆写且可复位", () => {
    expect(LIVE_IMAGE_BUDGET_BYTES).toBe(32 * 1024 * 1024);
    expect(currentImageBudget()).toBe(LIVE_IMAGE_BUDGET_BYTES);
    setImageBudgetForTests(1024);
    expect(currentImageBudget()).toBe(1024);
    setImageBudgetForTests(null);
    expect(currentImageBudget()).toBe(LIVE_IMAGE_BUDGET_BYTES);
  });

  it("imageDataUrlBytes 按字符数计(ASCII 源字节账目)", () => {
    const s = dataUrlOf(4096);
    expect(imageDataUrlBytes(s)).toBe(4096);
    expect(imageDataUrlBytes(undefined)).toBe(0);
  });

  it("accountLiveImageBytes 保守合计 store + pending + lastSent", () => {
    setMessages([
      makeMsg("m1", [makeImg("a", 100), makeImg("b", 200)]),
      makeMsg("m2", [makeImg("c", 300)]),
      makeMsg("m3", undefined), // 无图消息
    ]);
    const lastSent = [{ mime: "image/png", dataUrl: dataUrlOf(400), bytes: 3 }];
    const total = accountLiveImageBytes({
      messages: useStore.getState().messages,
      pending: [{ dataUrl: dataUrlOf(500) }],
      lastSent,
    });
    // 100+200+300(store)+500(pending)+400(lastSent)
    expect(total).toBe(1500);
  });
});

describe("imageBudget — 32 MiB 预算淘汰(RED: Task 7 资源设计)", () => {
  it("预算内新图:不淘汰任何存量 payload", () => {
    setMessages([makeMsg("m1", [makeImg("a", 100)])]);
    const verdict = enforceImageBudget(
      { dataUrl: dataUrlOf(200) },
      [], // pending
    );
    expect(verdict.ok).toBe(true);
    if (verdict.ok) expect(verdict.freedBytes).toBe(0);
    // 存量 payload 原样保留
    expect(useStore.getState().messages[0]!.images![0]!.dataUrl).toBe(
      dataUrlOf(100),
    );
  });

  it("越界:最旧的合格 payload 先淘汰,count/bytes 精确落回预算内", () => {
    // 预算 1000;存量 m1(100)+m2(200)+m3(400)=700;新图 400 → 1100 超 100。
    setMessages([
      makeMsg("m1", [makeImg("a", 100)]),
      makeMsg("m2", [makeImg("b", 200)]),
      makeMsg("m3", [makeImg("c", 400)]),
    ]);
    setImageBudgetForTests(1000);
    const verdict = enforceImageBudget({ dataUrl: dataUrlOf(400) }, []);
    expect(verdict.ok).toBe(true);
    if (verdict.ok) expect(verdict.freedBytes).toBe(100); // 恰好 m1
    const msgs = useStore.getState().messages;
    // 最旧一条 payload 被摘(dataUrl 清除),path/元数据保留
    expect(msgs[0]!.images![0]!.dataUrl).toBeUndefined();
    expect(msgs[0]!.images![0]!.id).toBe("a");
    // 其余合格 payload 保留原 dataUrl
    expect(msgs[1]!.images![0]!.dataUrl).toBe(dataUrlOf(200));
    expect(msgs[2]!.images![0]!.dataUrl).toBe(dataUrlOf(400));
    // 消息文本一条不少(无消息删除)
    expect(msgs).toHaveLength(3);
    expect(msgs[0]!.content).toBe("文本-m1");
  });

  it("淘汰保留 imageCount 与 path:发送给 agent 路径交接存活", () => {
    setMessages([
      makeMsg("m1", [makeImg("a", 300, "/tmp/.kaya/tmp-images/s/img.png")]),
    ]);
    setImageBudgetForTests(100);
    const verdict = enforceImageBudget({ dataUrl: dataUrlOf(50) }, []);
    expect(verdict.ok).toBe(true);
    const m = useStore.getState().messages[0]!;
    expect(m.images![0]!.dataUrl).toBeUndefined();
    expect(m.images![0]!.path).toBe("/tmp/.kaya/tmp-images/s/img.png");
    // imageCount 语义 = images.length,淘汰不缩张数占位
    const persisted = sanitizeForPersist([m]);
    expect(persisted[0]!.imageCount).toBe(1);
    // persist 输出不含任何图片 payload / path(剥离不变量)
    expect(persisted[0]!.images).toBeUndefined();
    expect(JSON.stringify(persisted[0])).not.toContain("tmp-images");
    expect(JSON.stringify(persisted[0])).not.toContain("base64");
  });

  it("lastSentImages 保护源(in-flight / failed retry)永不被淘汰", () => {
    const retrySource = {
      mime: "image/png",
      dataUrl: dataUrlOf(300),
      bytes: 3,
    };
    // store 里的消息图片与 lastSentImages 同源(发送交接同一份 dataUrl)。
    setMessages([
      makeMsg("m1", [makeImg("old", 100)]),
      makeMsg("m2", [makeImg("retry", 300)]), // 与 lastSent 同 dataUrl
    ]);
    setLastSentImages([retrySource]);
    setImageBudgetForTests(350);
    // current = 100 + 300(store) + 300(lastSent,重复计入)= 700;incoming 100
    // → 800,缺口 450。若误淘汰 retry 源只腾出 100,仍超 → 必须拒绝而不是
    // 动保护源。
    const verdict = enforceImageBudget({ dataUrl: dataUrlOf(100) }, []);
    expect(verdict.ok).toBe(false);
    if (!verdict.ok) expect(verdict.reason).toBe("budget_exceeded");
    const msgs = useStore.getState().messages;
    expect(msgs[1]!.images![0]!.dataUrl).toBe(dataUrlOf(300));
    // 拒绝时不得有部分淘汰副作用:合格但未凑够的旧 payload 原样保留
    expect(msgs[0]!.images![0]!.dataUrl).toBe(dataUrlOf(100));
    expect(getLastSentImages()).toEqual([retrySource]);
  });

  it("pending 草稿计入账但永不被淘汰;只有保护源时新粘贴被明确拒绝", () => {
    const pending = [
      { mime: "image/png", dataUrl: dataUrlOf(300), bytes: 3, width: 1, height: 1 },
    ];
    // store 空、无 lastSent:账全在 pending。预算 350,incoming 100 →
    // 300+100=400 超 50,但无合格可淘汰 → 拒绝,pending 原样。
    setImageBudgetForTests(350);
    const verdict = enforceImageBudget({ dataUrl: dataUrlOf(100) }, pending);
    expect(verdict.ok).toBe(false);
    if (!verdict.ok) expect(verdict.reason).toBe("budget_exceeded");
    expect(pending[0]!.dataUrl).toBe(dataUrlOf(300));
    expect(useStore.getState().messages).toHaveLength(0);
  });

  it("淘汰只摘合格消息:pending + lastSent + 单条合格旧消息的精确账", () => {
    // budget 600:pending 200 + lastSent 200 + store old 200 + incoming 200
    // = 800 超 200;合格可淘汰只有 store old 200 → 恰好落回 600。
    // 同长度图用不同填充字符(dataUrl 撞串会被 lastSent 保护集误保护)。
    setMessages([makeMsg("m1", [
      { id: "old", mime: "image/png", dataUrl: dataUrlOf(200, "o"), bytes: 3 },
    ])]);
    setLastSentImages([
      { mime: "image/png", dataUrl: dataUrlOf(200, "l"), bytes: 3 },
    ]);
    setImageBudgetForTests(600);
    const pendingImgs = [
      { mime: "image/png", dataUrl: dataUrlOf(200, "p"), bytes: 3, width: 1, height: 1 },
    ];
    const verdict = enforceImageBudget(
      { dataUrl: dataUrlOf(200, "i") },
      pendingImgs,
    );
    expect(verdict.ok).toBe(true);
    if (verdict.ok) expect(verdict.freedBytes).toBe(200);
    expect(useStore.getState().messages[0]!.images![0]!.dataUrl).toBeUndefined();
  });

  it("单条消息多张图:按图粒度淘汰,达到缺口即停(不多淘汰)", () => {
    // budget 300:store m1[a100,b100,c100]=300,incoming 100 → 400 超 100。
    // 只需摘 1 张(a,最旧)。
    setMessages([makeMsg("m1", [makeImg("a", 100), makeImg("b", 100), makeImg("c", 100)])]);
    setImageBudgetForTests(300);
    const verdict = enforceImageBudget({ dataUrl: dataUrlOf(100) }, []);
    expect(verdict.ok).toBe(true);
    if (verdict.ok) expect(verdict.freedBytes).toBe(100);
    const imgs = useStore.getState().messages[0]!.images!;
    expect(imgs[0]!.dataUrl).toBeUndefined();
    expect(imgs[1]!.dataUrl).toBe(dataUrlOf(100));
    expect(imgs[2]!.dataUrl).toBe(dataUrlOf(100));
  });

  it("消息移除 / 新会话清空后账目回到基线", () => {
    setMessages([
      makeMsg("m1", [makeImg("a", 100)]),
      makeMsg("m2", [makeImg("b", 200)]),
    ]);
    expect(
      accountLiveImageBytes({
        messages: useStore.getState().messages,
        pending: [],
        lastSent: null,
      }),
    ).toBe(300);
    // 消息移除(removeMessages 语义:filter 丢弃)
    useStore.getState().removeMessages(["m1"]);
    expect(
      accountLiveImageBytes({
        messages: useStore.getState().messages,
        pending: [],
        lastSent: null,
      }),
    ).toBe(200);
    // /new 会话(resetMessages 语义)
    useStore.getState().resetMessages();
    expect(
      accountLiveImageBytes({
        messages: useStore.getState().messages,
        pending: [],
        lastSent: null,
      }),
    ).toBe(0);
  });
});

describe("imageBudget — 错误横幅 retryImages 快照(C1)", () => {
  function makeRetryBanner(id: string, dataUrlLen: number): Message {
    return {
      id,
      role: "system",
      content: "err",
      createdAt: 0,
      kind: "error",
      action: "retry",
      retryText: "hi",
      retryHadImages: true,
      retryImages: [
        { mime: "image/png", dataUrl: dataUrlOf(dataUrlLen, "r"), bytes: 3 },
      ],
    };
  }

  it("accountLiveImageBytes 把 retryImages 快照计入账内", () => {
    setMessages([makeRetryBanner("b1", 300)]);
    const total = accountLiveImageBytes({
      messages: useStore.getState().messages,
      pending: [],
      lastSent: null,
    });
    expect(total).toBe(300);
  });

  it("超预算时整条快照被淘汰,retryHadImages 保留 → 后续重试走「图片已丢失」拒绝", () => {
    setMessages([makeRetryBanner("b1", 300)]);
    setImageBudgetForTests(200);
    const verdict = enforceImageBudget({ dataUrl: dataUrlOf(100) }, []);
    expect(verdict.ok).toBe(true);
    if (verdict.ok) expect(verdict.freedBytes).toBe(300);
    const m = useStore.getState().messages[0]!;
    expect(m.retryImages).toEqual([]);
    expect(m.retryHadImages).toBe(true);
    // 淘汰后账目归零(新图未入 store,由 Composer pending 计入)。
    expect(
      accountLiveImageBytes({
        messages: useStore.getState().messages,
        pending: [],
        lastSent: null,
      }),
    ).toBe(0);
  });

  it("lastSent 保护源同 dataUrl 的 retryImages 不被淘汰", () => {
    const retry = makeRetryBanner("b1", 300);
    retry.retryImages = [
      { mime: "image/png", dataUrl: dataUrlOf(300), bytes: 3 },
    ];
    setMessages([retry]);
    setLastSentImages([
      { mime: "image/png", dataUrl: dataUrlOf(300), bytes: 3 },
    ]);
    setImageBudgetForTests(350);
    const verdict = enforceImageBudget({ dataUrl: dataUrlOf(100) }, []);
    expect(verdict.ok).toBe(false);
    expect(useStore.getState().messages[0]!.retryImages).toHaveLength(1);
  });

  it("同一 dataURL 的历史副本只保护最新一份,旧消息的副本可被淘汰", () => {
    const same = dataUrlOf(300);
    setMessages([
      { id: "m-old", role: "user", content: "旧", createdAt: 0,
        images: [{ id: "old", mime: "image/png", dataUrl: same, bytes: 3 }] },
      { id: "m-new", role: "user", content: "新", createdAt: 1,
        images: [{ id: "new", mime: "image/png", dataUrl: same, bytes: 3 }] },
    ]);
    setLastSentImages([{ mime: "image/png", dataUrl: same, bytes: 3 }]);
    setImageBudgetForTests(900);
    const verdict = enforceImageBudget({ dataUrl: dataUrlOf(100, "i") }, []);
    expect(verdict.ok).toBe(true);
    const msgs = useStore.getState().messages;
    expect(msgs[0]!.images![0]!.dataUrl).toBeUndefined();
    expect(msgs[1]!.images![0]!.dataUrl).toBe(same);
  });

  it("多个横幅复用同一 retryImages 对象时,只保护最新消息位置", () => {
    const shared = [{ mime: "image/png", dataUrl: dataUrlOf(300, "s"), bytes: 3 }];
    const old = makeRetryBanner("b-old", 300);
    const latest = makeRetryBanner("b-latest", 300);
    old.retryImages = shared;
    latest.retryImages = shared;
    setMessages([old, latest]);
    setLastSentImages(shared);
    setImageBudgetForTests(900);
    const verdict = enforceImageBudget({ dataUrl: dataUrlOf(100, "i") }, []);
    expect(verdict.ok).toBe(true);
    const msgs = useStore.getState().messages;
    expect(msgs[0]!.retryImages).toEqual([]);
    expect(msgs[1]!.retryImages).toBe(shared);
    expect(msgs[1]!.retryImages![0]!.dataUrl).toBe(dataUrlOf(300, "s"));
  });
});

describe("imageBudget — 连续失败重试(无新增粘贴)不突破预算", () => {
  it("每轮发送与错误横幅快照都过预算闸,20 轮失败后账目始终 ≤ 32 MiB 口径", () => {
    setImageBudgetForTests(4000);
    const dataUrl = dataUrlOf(800);
    const outbound = [{ mime: "image/png", dataUrl, bytes: 3 }];
    setLastSentImages(outbound);
    const account = () =>
      accountLiveImageBytes({
        messages: useStore.getState().messages,
        pending: [],
        lastSent: getLastSentImages(),
      });

    for (let i = 0; i < 20; i++) {
      // runAgent 写新用户消息前过闸(新增一份同图引用,不在粘贴入口)。
      expect(enforceImageBudgetForAddition(outbound).ok).toBe(true);
      setMessages([
        ...useStore.getState().messages,
        {
          id: `u${i}`, role: "user", content: "", createdAt: i,
          images: [{ id: `ui${i}`, mime: "image/png", dataUrl, bytes: 3 }],
        },
      ]);
      expect(account()).toBeLessThanOrEqual(4000);

      // 失败横幅挂 retryImages 快照前过闸。
      expect(enforceImageBudgetForAddition(outbound).ok).toBe(true);
      setMessages([
        ...useStore.getState().messages,
        {
          id: `b${i}`, role: "system", content: "err", createdAt: i, kind: "error",
          action: "retry", retryText: "", retryImages: outbound, retryHadImages: true,
        },
      ]);
      expect(account()).toBeLessThanOrEqual(4000);
    }
  });

  it("enforceImageBudgetForAddition 凑不够缺口时零副作用拒绝", () => {
    setImageBudgetForTests(1000);
    setMessages([makeMsg("m1", [makeImg("a", 300)])]);
    setLastSentImages([{ mime: "image/png", dataUrl: dataUrlOf(300), bytes: 3 }]);
    const verdict = enforceImageBudgetForAddition([
      { dataUrl: dataUrlOf(500, "i") },
    ]);
    expect(verdict.ok).toBe(false);
    if (!verdict.ok) expect(verdict.reason).toBe("budget_exceeded");
    expect(useStore.getState().messages[0]!.images![0]!.dataUrl).toBe(dataUrlOf(300));
  });

  it("非粘贴新增入口计住 Composer 独立待发草稿", () => {
    setImageBudgetForTests(1000);
    setMessages([makeMsg("m1", [{
      id: "old", mime: "image/png", dataUrl: dataUrlOf(300, "o"), bytes: 3,
    }])]);
    setLastSentImages([{ mime: "image/png", dataUrl: dataUrlOf(300, "l"), bytes: 3 }]);
    setPendingImageDraftForBudget([{ dataUrl: dataUrlOf(300, "p") }]);
    const verdict = enforceImageBudgetForAddition([
      { dataUrl: dataUrlOf(300, "i") },
    ]);
    expect(verdict.ok).toBe(true);
    // 账目 = 300 消息 + 300 lastSent + 300 独立草稿 + 300 新增 = 1200 > 1000;
    // 漏算草稿时只有 900,不会需要淘汰最旧的 m1。
    expect(useStore.getState().messages[0]!.images![0]!.dataUrl).toBeUndefined();
  });

  it("普通发送同数组草稿按三份保守计账:预算 1000 拒绝,1500 通过且入消息后仍 ≤ 1500", () => {
    setImageBudgetForTests(1000);
    const images = [{ dataUrl: dataUrlOf(500) }];
    setPendingImageDraftForBudget(images);
    expect(enforceImageBudgetForAddition(images, images).ok).toBe(false);
    setImageBudgetForTests(1500);
    const verdict = enforceImageBudgetForAddition(images, images);
    expect(verdict.ok).toBe(true);
    if (verdict.ok) expect(verdict.freedBytes).toBe(0);
    // 交接窗口三份(草稿 + lastSent + 新消息)合计 500×3=1500,不是两份。
    setMessages([{ id: "u1", role: "user", content: "", createdAt: 0,
      images: [{ id: "i1", mime: "image/png", dataUrl: dataUrlOf(500), bytes: 3 }] }]);
    expect(accountLiveImageBytes({
      messages: useStore.getState().messages, pending: images, lastSent: images,
    })).toBe(1500);
  });

  it("reserveImageBudget 在等待期间挡住其它入口占用同一份额度,release 后恢复", () => {
    setImageBudgetForTests(1500);
    const images = [{ mime: "image/png", dataUrl: dataUrlOf(500), bytes: 3 }];
    setPendingImageDraftForBudget(images);
    setLastSentImages(images);
    const release = reserveImageBudget(500);
    expect(enforceImageBudget({ dataUrl: dataUrlOf(100, "x") }, images).ok).toBe(false);
    release();
    expect(enforceImageBudget({ dataUrl: dataUrlOf(100, "x") }, images).ok).toBe(true);
  });
});
