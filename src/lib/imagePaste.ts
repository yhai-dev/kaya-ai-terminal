// src/lib/imagePaste.ts
//
// 粘贴图片处理管线(2026-10-02,粘贴图片 P1,Task 6;
// spec docs/superpowers/specs/2026-10-02-chat-image-paste-design.md §2.3)。
//
// 纯函数/管线模块,与组件解耦:Composer 只负责收集 clipboardData.files
// 并逐个调用 processPastedImage;本模块负责校验 → 解码 → 降采样 → 重编码
// → dataUrl。
//
// 隐私(N1):canvas 重编码天然剥除 EXIF/GPS/全部元数据 —— 出站图片只有
// 像素本身。体积(N5):长边降采样到 ≤1568px(主流 vision 模型的推荐上限
// 档位),重编码后复测 ≤5MB,PNG 超限自动降级 JPEG 再试一次。
//
// jsdom 无 canvas:createImageBitmap 由测试 stubGlobal,重编码经
// processPastedImage 第三参(或 setImageReencodeForTests 模块级替换,
// 同 audit.ts setAuditAppendFn 先例)注入假实现。

import type { OutboundImage } from "./llm";

export const MAX_IMAGES_PER_MESSAGE = 4;
export const MAX_IMAGE_BYTES = 5 * 1024 * 1024;
export const MAX_IMAGE_DIMENSION = 1568;

export type PasteRejectReason =
  | "too_many"
  | "too_large"
  | "unsupported_type"
  | "decode_failed";

export interface PendingImage extends OutboundImage {
  width: number;
  height: number;
}

/** 与 Rust 侧 ChatArgs.images 白名单(llm_commands.rs validate_images)
 *  同口径:png / jpeg / webp / gif。SVG 可携带脚本且多数端点不支持,
 *  HEIC 浏览器解码支持差 —— 入口 file.type 直接拒(unsupported_type)。 */
const ACCEPTED_MIMES: ReadonlySet<string> = new Set([
  "image/png",
  "image/jpeg",
  "image/webp",
  "image/gif",
]);

/** 重编码请求只有这两种输出 mime:源含透明通道可能(png/webp/gif)请求
 *  png,jpeg 源直接 jpeg;png 无透明通道时默认实现内部降级 jpeg(更小)。 */
export type ReencodeFn = (
  bmp: ImageBitmap,
  mime: "image/png" | "image/jpeg",
) => Promise<Blob>;

/** 长边 ≤ max 等比缩放(不超长边原样返回);长边为 0 防御性原样返回。 */
export function fitImageDimensions(
  width: number,
  height: number,
  max: number = MAX_IMAGE_DIMENSION,
): { width: number; height: number } {
  const longEdge = Math.max(width, height);
  if (longEdge <= max || longEdge === 0) return { width, height };
  const scale = max / longEdge;
  return {
    width: Math.max(1, Math.round(width * scale)),
    height: Math.max(1, Math.round(height * scale)),
  };
}

/** chips 大小标注:B(<1KB)/ KB(取整)/ MB(一位小数)。 */
export function formatImageSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${Math.round(bytes / 1024)} KB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

/** 默认重编码实现(canvas):降采样绘制 → 请求 png 时扫 alpha 通道,
 *  无透明像素降级 image/jpeg 0.9(同观感显著更小)。canvas 重编码同时
 *  剥除全部元数据(N1)。
 *  已知取舍:gif 动图塌缩为首帧(createImageBitmap 语义),spec 接受。 */
async function canvasReencode(
  bmp: ImageBitmap,
  mime: "image/png" | "image/jpeg",
): Promise<Blob> {
  const { width, height } = fitImageDimensions(bmp.width, bmp.height);
  const canvas = document.createElement("canvas");
  canvas.width = width;
  canvas.height = height;
  const ctx = canvas.getContext("2d");
  if (!ctx) throw new Error("canvas 2d context unavailable");
  ctx.drawImage(bmp, 0, 0, width, height);
  let outMime: "image/png" | "image/jpeg" = mime;
  if (mime === "image/png") {
    const data = ctx.getImageData(0, 0, width, height).data;
    let hasAlpha = false;
    for (let i = 3; i < data.length; i += 4) {
      if (data[i]! < 255) {
        hasAlpha = true;
        break;
      }
    }
    if (!hasAlpha) outMime = "image/jpeg";
  }
  const blob = await new Promise<Blob | null>((resolve) =>
    canvas.toBlob(resolve, outMime, 0.9),
  );
  if (!blob) throw new Error("canvas toBlob failed");
  return blob;
}

// 模块级默认实现 + 测试替换口(同 audit.ts setAuditAppendFn 先例):
// Composer 不调 canvas 的测试环境(jsdom)整体替换;传 null 恢复默认。
let reencodeImpl: ReencodeFn = canvasReencode;

/** 测试注入(jsdom 无 canvas):替换默认重编码实现;传 null 恢复 canvas。 */
export function setImageReencodeForTests(fn: ReencodeFn | null): void {
  reencodeImpl = fn ?? canvasReencode;
}

function blobToDataUrl(blob: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const r = new FileReader();
    r.onload = () => resolve(r.result as string);
    r.onerror = () => reject(r.error ?? new Error("FileReader failed"));
    r.readAsDataURL(blob);
  });
}

/**
 * 剪贴板 File → 重编码后图片;不抛异常,失败返回 { ok:false, reason }。
 *
 * 管线:张数闸(≥4 直接 too_many,不解码)→ mime 白名单(入口判
 * file.type)→ createImageBitmap 解码(失败 decode_failed)→ 重编码
 * (长边 ≤1568 降采样 + 剥元数据)→ 体积复测(>5MB 且首试是 png 时降级
 * jpeg 再试一次,仍超 too_large)→ FileReader 转 dataUrl。
 *
 * reencode 参数:测试注入假实现;缺省用模块级实现(canvas,
 * 可被 setImageReencodeForTests 整体替换)。默认参数在调用时求值,
 * 模块级替换对缺省调用生效。
 */
export async function processPastedImage(
  file: File,
  currentCount: number,
  reencode: ReencodeFn = reencodeImpl,
): Promise<
  { ok: true; image: PendingImage } | { ok: false; reason: PasteRejectReason }
> {
  if (currentCount >= MAX_IMAGES_PER_MESSAGE) {
    return { ok: false, reason: "too_many" };
  }
  const type = file.type.toLowerCase();
  if (!ACCEPTED_MIMES.has(type)) {
    return { ok: false, reason: "unsupported_type" };
  }
  let bmp: ImageBitmap;
  try {
    bmp = await createImageBitmap(file);
  } catch {
    return { ok: false, reason: "decode_failed" };
  }
  try {
    // jpeg 源无透明通道,直接 jpeg;png/webp/gif 源请求 png(默认实现
    // 内部按 alpha 扫描可能降级 jpeg)。
    const want: "image/png" | "image/jpeg" =
      type === "image/jpeg" ? "image/jpeg" : "image/png";
    let blob = await reencode(bmp, want);
    // 体积复测:PNG 超 5MB 降级 JPEG 再试一次(jpeg 首试仍超不重试)。
    if (blob.size > MAX_IMAGE_BYTES && want === "image/png") {
      blob = await reencode(bmp, "image/jpeg");
    }
    if (blob.size > MAX_IMAGE_BYTES) {
      return { ok: false, reason: "too_large" };
    }
    const dataUrl = await blobToDataUrl(blob);
    const dims = fitImageDimensions(bmp.width, bmp.height);
    return {
      ok: true,
      image: {
        mime: blob.type || want,
        dataUrl,
        bytes: blob.size,
        width: dims.width,
        height: dims.height,
      },
    };
  } catch {
    // 重编码 / FileReader 失败(异常输入、canvas 故障):按解码失败归并,
    // 不抛给调用方。
    return { ok: false, reason: "decode_failed" };
  } finally {
    bmp.close();
  }
}
