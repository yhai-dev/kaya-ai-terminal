// 粘贴图片处理管线测试(2026-10-02,粘贴图片 Task 6;
// spec docs/superpowers/specs/2026-10-02-chat-image-paste-design.md §2.3):
// jsdom 无 canvas / createImageBitmap —— createImageBitmap 用 stubGlobal,
// 重编码用 processPastedImage 第三参注入假实现(brief 指定的可注入参数)。
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import {
  processPastedImage,
  fitImageDimensions,
  formatImageSize,
  MAX_IMAGES_PER_MESSAGE,
  MAX_IMAGE_BYTES,
  MAX_IMAGE_DIMENSION,
  type ReencodeFn,
} from "../imagePaste";

function fakeBitmap(width: number, height: number): ImageBitmap {
  return { width, height, close: () => {} } as unknown as ImageBitmap;
}

function makeFile(type: string, bytes = 64): File {
  return new File([new Uint8Array(bytes)], "pasted", { type });
}

/** 生成指定大小/mime 的假重编码结果。 */
function fakeReencode(blobBytes: number, outMime: string): ReencodeFn {
  return async () => new Blob([new Uint8Array(blobBytes)], { type: outMime });
}

const createImageBitmapMock = vi.fn<(f: File) => Promise<ImageBitmap>>();

beforeEach(() => {
  createImageBitmapMock.mockReset();
  createImageBitmapMock.mockImplementation(async () => fakeBitmap(100, 100));
  vi.stubGlobal("createImageBitmap", createImageBitmapMock);
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("fitImageDimensions(长边 ≤1568 等比缩放)", () => {
  it("不超长边原样返回", () => {
    expect(fitImageDimensions(100, 100)).toEqual({ width: 100, height: 100 });
    expect(fitImageDimensions(MAX_IMAGE_DIMENSION, 10)).toEqual({
      width: MAX_IMAGE_DIMENSION,
      height: 10,
    });
  });

  it("横向超长:长边压到 1568,短边等比", () => {
    expect(fitImageDimensions(3136, 784)).toEqual({ width: 1568, height: 392 });
  });

  it("纵向超长:长边压到 1568,短边等比", () => {
    expect(fitImageDimensions(784, 3136)).toEqual({ width: 392, height: 1568 });
  });
});

describe("formatImageSize(chips 大小标注)", () => {
  it("KB / MB 两档", () => {
    expect(formatImageSize(2048)).toBe("2 KB");
    expect(formatImageSize(3 * 1024 * 1024)).toBe("3.0 MB");
  });
});

describe("processPastedImage", () => {
  it("张数已满(4 张)→ too_many,且不解码不重编码", async () => {
    const reencode = vi.fn(fakeReencode(64, "image/png"));
    const r = await processPastedImage(makeFile("image/png"), MAX_IMAGES_PER_MESSAGE, reencode);
    expect(r).toEqual({ ok: false, reason: "too_many" });
    expect(createImageBitmapMock).not.toHaveBeenCalled();
    expect(reencode).not.toHaveBeenCalled();
  });

  it.each(["image/svg+xml", "image/heic", "image/bmp"])(
    "mime 白名单外(%s)→ unsupported_type(入口判 file.type,不解码)",
    async (type) => {
      const r = await processPastedImage(makeFile(type), 0, fakeReencode(64, "image/png"));
      expect(r).toEqual({ ok: false, reason: "unsupported_type" });
      expect(createImageBitmapMock).not.toHaveBeenCalled();
    },
  );

  it("重编码后仍 >5MB:PNG 降级 JPEG 再试一次,仍超 → too_large", async () => {
    const calls: string[] = [];
    const reencode: ReencodeFn = async (_bmp, mime) => {
      calls.push(mime);
      return new Blob([new Uint8Array(MAX_IMAGE_BYTES + 1)], { type: mime });
    };
    const r = await processPastedImage(makeFile("image/png"), 0, reencode);
    expect(r).toEqual({ ok: false, reason: "too_large" });
    // 第一次按源 mime 能力请求 png,超限后降级 jpeg 重试。
    expect(calls).toEqual(["image/png", "image/jpeg"]);
  });

  it("PNG 首试超限、JPEG 降级后达标 → ok 且 mime 为 image/jpeg", async () => {
    const reencode: ReencodeFn = async (_bmp, mime) =>
      new Blob(
        [new Uint8Array(mime === "image/png" ? MAX_IMAGE_BYTES + 1 : 1024)],
        { type: mime },
      );
    const r = await processPastedImage(makeFile("image/png"), 0, reencode);
    expect(r.ok).toBe(true);
    if (r.ok) {
      expect(r.image.mime).toBe("image/jpeg");
      expect(r.image.bytes).toBe(1024);
      expect(r.image.dataUrl.startsWith("data:image/jpeg;base64,")).toBe(true);
    }
  });

  it("正常 png → ok:dataUrl 以 data:image/ 开头,bytes/宽高正确", async () => {
    const r = await processPastedImage(makeFile("image/png"), 1, fakeReencode(2048, "image/png"));
    expect(r.ok).toBe(true);
    if (r.ok) {
      expect(r.image.mime).toBe("image/png");
      expect(r.image.dataUrl.startsWith("data:image/")).toBe(true);
      expect(r.image.bytes).toBe(2048);
      expect(r.image.width).toBe(100);
      expect(r.image.height).toBe(100);
    }
  });

  it("jpeg 源:直接按 image/jpeg 请求重编码(无透明通道可能)", async () => {
    const calls: string[] = [];
    const reencode: ReencodeFn = async (_bmp, mime) => {
      calls.push(mime);
      return new Blob([new Uint8Array(128)], { type: mime });
    };
    const r = await processPastedImage(makeFile("image/jpeg"), 0, reencode);
    expect(r.ok).toBe(true);
    expect(calls).toEqual(["image/jpeg"]);
  });

  it("大图:PendingImage 宽高为缩放后尺寸(长边 1568)", async () => {
    createImageBitmapMock.mockResolvedValue(fakeBitmap(3136, 784));
    const r = await processPastedImage(makeFile("image/png"), 0, fakeReencode(128, "image/png"));
    expect(r.ok).toBe(true);
    if (r.ok) {
      expect(r.image.width).toBe(1568);
      expect(r.image.height).toBe(392);
    }
  });

  it("解码失败(createImageBitmap 抛)→ decode_failed", async () => {
    createImageBitmapMock.mockRejectedValue(new Error("corrupt"));
    const r = await processPastedImage(makeFile("image/png"), 0, fakeReencode(64, "image/png"));
    expect(r).toEqual({ ok: false, reason: "decode_failed" });
  });
});
