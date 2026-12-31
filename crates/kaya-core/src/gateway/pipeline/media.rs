//! 精确内联媒体校验(2026-10-26 Task 3,spec §8)。
//!
//! 取代旧的「通用键名 + base64 alphabet」豁免(`BINARY_CARRIER_KEYS`,已退出
//! 生产路径):只有**协议精确媒体路径**(Task 2 walker 标出的
//! `ContentKind::InlineMedia`)且**声明与载荷互相印证**的载体才逐字节
//! Preserve:
//!
//! 1. 声明来源只接受协议自身明确、一致的形态 —— data URL 的 MIME 前缀、
//!    兄弟节点 `media_type`,以及音频 `format`(wav / mp3);多个来源都在且
//!    不一致 = 声明冲突(Invalid);都没有 = 无法验证(Unsupported,
//!    fail-closed,不猜着放行)。Responses `input_file` 的 `filename` 扩展名
//!    **不**作为声明来源。
//! 2. base64 只走 STANDARD / STANDARD_NO_PAD 两种明确 engine:混合
//!    alphabet(URL-safe `-` / `_`)、非法字符、非法尾位一律 Invalid。
//! 3. PNG / JPEG / GIF / WebP / PDF / WAV / MP3:声明 MIME 与解码后 magic
//!    bytes 必须一致才 Preserve(逐字节不变,不过任何文本规则)。
//! 4. `text/*` UTF-8 文本载体:有界解码 → 交给 pipeline 按 Prose 语境过
//!    动作矩阵 → 有改写时按原编码形态(同 engine)重建,保证载体仍合法;
//!    无需改写时保留原始 base64 逐字节不变。
//! 5. 不支持(其它 audio / video / octet-stream 等)、声明冲突、验证失败:
//!    结构化 400,**绝不退化成对 base64 字符流做随机片段替换**。
//!
//! 边界(如实声明,spec §8.2 末段):文件头验证只能阻止简单文本伪装;带
//! 有效图片 / PDF / 音频头的任意字节仍可能夹带敏感信息,这是二进制内容的
//! 既定检测盲区,「已验证文件头」不等于绝对安全。

use base64::Engine as _;
use std::io::Read;

use crate::gateway::action::{FieldContext, MediaDeclarationIssue};

/// 媒体校验结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaInspection {
    /// 二进制媒体(PNG / JPEG / GIF / WebP / PDF / WAV / MP3)声明与 magic
    /// 一致:载荷逐字节保留,不过任何文本规则。
    Preserve,
    /// UTF-8 文本载体:已解码的文本 + 重建所需的编码形态。
    /// `data_url_prefix` 是 `data:...;base64,` 原样前缀(裸 base64 形态为
    /// 空串);`no_pad` 标记原载荷使用 STANDARD_NO_PAD engine。
    DecodedText {
        text: String,
        data_url_prefix: String,
        no_pad: bool,
    },
}

/// 媒体校验失败(零内容:不携带原文 / base64 片段 / 解码文本)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaError {
    /// 媒体类型 / 路径不在支持面,或声明缺失无法验证(fail-closed)。
    Unsupported,
    /// 声明与载荷不符:base64 非法、magic 不匹配、声明冲突、文本载体非
    /// UTF-8。
    Invalid,
}

impl std::fmt::Display for MediaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => f.write_str("kaya_gateway_unsupported_inline_media"),
            Self::Invalid => f.write_str("kaya_gateway_invalid_inline_media"),
        }
    }
}

impl std::error::Error for MediaError {}

/// 非音频路径的无声明裸 base64 最短候选长度，避免普通散文误判。
/// 精确音频叶不使用候选阈值，始终严格校验。
const MIN_BARE_BASE64_LEN: usize = 64;

/// 有兄弟 `media_type` 声明时裸 base64 形态的最短长度:Anthropic
/// `source.data` 的 base64 载体没有 data URL 前缀,长度随文件大小变化;
/// 普通散文几乎不会落在「全 base64 alphabet 且 ≥16 字符」的形态里。
const MIN_DECLARED_BASE64_LEN: usize = 16;

/// data URL scheme 的长度(`data:` = 5 字节);RFC 2397 scheme 大小写不
/// 敏感,非 data URL 返回 None。
fn data_url_scheme_len(value: &str) -> Option<usize> {
    value
        .get(..5)
        .filter(|p| p.eq_ignore_ascii_case("data:"))
        .map(|_| 5)
}

/// 值是否呈内联媒体形态(data URL 或达到一定长度的全 base64 alphabet 串)。
///
/// 非音频路径上的非媒体形态(https URL、短字符串)按普通文本规则处理，
/// 不享受豁免。精确音频叶由 pipeline 无条件校验，不受本筛选影响。
/// 候选不代表放行:`inspect_inline_media` 仍会做声明合一与 magic 校验,
/// 声明缺失的裸 base64(input_audio 形态)判 Unsupported。
pub fn is_media_candidate(ctx: &FieldContext, value: &str) -> bool {
    if data_url_scheme_len(value).is_some() {
        return true;
    }
    if !value.bytes().all(is_base64_byte) {
        return false;
    }
    let min = if ctx.media_type.is_some() {
        MIN_DECLARED_BASE64_LEN
    } else {
        MIN_BARE_BASE64_LEN
    };
    value.len() >= min
}

fn is_base64_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')
}

/// 精确媒体校验入口:仅由 pipeline 对 `ContentKind::InlineMedia` 的
/// 音频叶、声明错误或 [`is_media_candidate`] 为真的字符串调用。
///
/// 判定顺序:形态解析(data URL / 裸 base64)→ 声明合一(URL mime × 兄弟
/// `media_type`,冲突即 Invalid,缺失即 Unsupported)→ 文本载体有界解码
/// → 二进制载体 magic 校验。任一步失败都不退化成文本改写。
pub fn inspect_inline_media(
    ctx: &FieldContext,
    value: &str,
) -> Result<MediaInspection, MediaError> {
    if ctx.media_declaration_issue == Some(MediaDeclarationIssue::Invalid) {
        return Err(MediaError::Invalid);
    }
    // ── 1. 形态解析:data URL 拆出声明段与载荷;否则整体是裸 base64 载荷 ──
    let (url_mime, prefix, payload) = if let Some(scheme_len) = data_url_scheme_len(value) {
        // 只查找前缀而不复制整段 base64 载荷；ASCII 标记大小写不敏感。
        // 无标记的 data URL 不在支持形态内(不猜 percent-decode,fail-closed)。
        let marker = value
            .match_indices(';')
            .find_map(|(index, _)| {
                value
                    .as_bytes()
                    .get(index..index + b";base64,".len())
                    .filter(|window| window.eq_ignore_ascii_case(b";base64,"))
                    .map(|_| index)
            })
            .ok_or(MediaError::Invalid)?;
        // head = `<mime>[;param…]`;mime 取第一个 `;` 之前。
        let mime = value[scheme_len..marker]
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let prefix_end = marker + ";base64,".len();
        // 前缀保留原大小写形态(无命中逐字节 / 有命中重建都依赖它)。
        let prefix = value[..prefix_end].to_string();
        (
            (!mime.is_empty()).then_some(mime),
            prefix,
            &value[prefix_end..],
        )
    } else {
        (None, String::new(), value)
    };
    // ── 2. 声明合一:URL 声明与兄弟声明都在且不一致 → Invalid;都没有 →
    //    Unsupported(声明缺失 fail-closed,不猜着放行)────────────────────
    let sibling = ctx
        .media_type
        .as_deref()
        .map(|m| m.trim().to_ascii_lowercase())
        .filter(|m| !m.is_empty());
    let declared = match (&url_mime, &sibling) {
        (Some(a), Some(b)) if a != b => return Err(MediaError::Invalid),
        (Some(a), _) => a.clone(),
        (None, Some(b)) => b.clone(),
        (None, None) => return Err(MediaError::Unsupported),
    };
    if ctx.media_declaration_issue == Some(MediaDeclarationIssue::Unsupported) {
        return Err(MediaError::Unsupported);
    }
    // ── 3. UTF-8 文本载体:有界解码(请求体上限即界,不引入额外无界分配),
    //    解码文本交给 pipeline 按 Prose 语境过动作矩阵 ────────────────────
    if declared.starts_with("text/") {
        let (bytes, no_pad) = decode_strict(payload).ok_or(MediaError::Invalid)?;
        let text = String::from_utf8(bytes).map_err(|_| MediaError::Invalid)?;
        return Ok(MediaInspection::DecodedText {
            text,
            data_url_prefix: prefix,
            no_pad,
        });
    }
    // ── 4. 二进制载体:声明 MIME 必须在支持面,且 magic 与声明一致 ────────
    if declared.starts_with("audio/") && !ctx.allow_audio {
        return Err(MediaError::Unsupported);
    }
    let Some(magic_ok) = magic_check(&declared) else {
        return Err(MediaError::Unsupported);
    };
    if !inspect_binary_payload(payload, &declared, magic_ok) {
        return Err(MediaError::Invalid);
    }
    Ok(MediaInspection::Preserve)
}

/// 严格 base64 解码:只走 STANDARD / STANDARD_NO_PAD 两种明确 engine。
/// 混合 alphabet(URL-safe `-` / `_`)、非法字符、非法尾位一律 None。
/// 返回 (解码字节, 是否 NO_PAD 形态);STANDARD 优先(带尾位的规范形态)。
fn decode_strict(payload: &str) -> Option<(Vec<u8>, bool)> {
    if payload.is_empty() {
        return None;
    }
    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(payload) {
        return Some((bytes, false));
    }
    if let Ok(bytes) = base64::engine::general_purpose::STANDARD_NO_PAD.decode(payload) {
        return Some((bytes, true));
    }
    None
}

/// 完整验证二进制 base64，但只保存文件头及 ID3 标签后的帧头。
/// 读取到 EOF 后才能返回，避免合法开头掩盖载荷后部的非法字符或填充。
fn inspect_binary_payload(payload: &str, mime: &str, magic_ok: fn(&[u8]) -> bool) -> bool {
    if payload.is_empty() {
        return false;
    }
    // 无 padding 且长度不整除 4 时只能由 NO_PAD 接受；其它形态交给
    // STANDARD，内部/多余 padding 仍会被解码器拒绝。
    let engine = if !payload.ends_with('=') && payload.len() % 4 != 0 {
        &base64::engine::general_purpose::STANDARD_NO_PAD
    } else {
        &base64::engine::general_purpose::STANDARD
    };
    let mut reader = base64::read::DecoderReader::new(payload.as_bytes(), engine);
    let mut buffer = [0u8; 8192];
    let mut head = [0u8; 12];
    let mut head_len = 0usize;
    let mut tail = [0u8; 4];
    let mut tail_len = 0usize;
    let mut tag_end = None;
    let mut total = 0usize;
    loop {
        let count = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(_) => return false,
        };
        let Some(end) = total.checked_add(count) else {
            return false;
        };
        let take = (head.len() - head_len).min(count);
        head[head_len..head_len + take].copy_from_slice(&buffer[..take]);
        head_len += take;
        if mime == "audio/mpeg" && head_len >= 10 && head.starts_with(b"ID3") {
            tag_end = id3v2_tag_end(&head[..head_len]);
        }
        if let Some(offset) = tag_end {
            let start = offset.max(total);
            let stop = offset.saturating_add(tail.len()).min(end);
            if start < stop {
                let part = &buffer[start - total..stop - total];
                let dest = start - offset;
                tail[dest..dest + part.len()].copy_from_slice(part);
                tail_len += part.len();
            }
        }
        total = end;
    }
    if mime == "audio/mpeg" && head[..head_len].starts_with(b"ID3") {
        return tag_end.is_some_and(|end| {
            end <= total && (end == total || (tail_len == 4 && valid_mpeg_frame(&tail)))
        });
    }
    magic_ok(&head[..head_len])
}

/// 声明 MIME → magic bytes 校验器;不在支持面的类型返回 None(Unsupported)。
fn magic_check(mime: &str) -> Option<fn(&[u8]) -> bool> {
    match mime {
        "image/png" => Some(|b| b.starts_with(b"\x89PNG\r\n\x1a\n")),
        "image/jpeg" => Some(|b| b.starts_with(b"\xff\xd8\xff")),
        "image/gif" => Some(|b| b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a")),
        "image/webp" => Some(|b| b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP"),
        "application/pdf" => Some(|b| b.starts_with(b"%PDF-")),
        "audio/wav" => Some(|b| b.len() >= 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WAVE"),
        "audio/mpeg" => Some(valid_mp3),
        _ => None,
    }
}

fn valid_mp3(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"ID3") {
        return valid_id3v2(bytes);
    }
    valid_mpeg_frame(bytes)
}

/// ID3v2 头部长度:标识 3 + 版本 2 + 标志 1 + 同步安全大小 4。
const ID3V2_HEADER_LEN: usize = 10;

/// 结构完整的 ID3v2 标签判定。
///
/// - 完整 10 字节头,主版本 ∈ {2, 3, 4};
/// - 保留标志位必须为 0(v2.2 只用高 2 位、v2.3 高 3 位、v2.4 高 4 位);
/// - 四个大小字节必须是同步安全整数(最高位为 0),标签尾不越界;
/// - v2.4 的 footer 标志置位时,标签尾部还有一个 10 字节 footer;
/// - 标签未占满载荷时,紧接其后的第一个字节必须是合法 MPEG 音频帧头。
///
/// `ID3` 前缀本身**不构成**合法 MP3:`ID3` + 任意文本必须拒绝,否则
/// 任意文本会被当二进制媒体逐字节放行(spec §5「拒绝仅含相似前缀的
/// 随机字节」)。
fn valid_id3v2(bytes: &[u8]) -> bool {
    let Some(tag_end) = id3v2_tag_end(bytes) else {
        return false;
    };
    let Some(tail) = bytes.get(tag_end..) else {
        return false;
    };
    // 标签独占载荷:没有后续音频帧也合法;有则必须是合法帧头。
    tail.is_empty() || valid_mpeg_frame(tail)
}

fn id3v2_tag_end(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < ID3V2_HEADER_LEN {
        return None;
    }
    let major = bytes[3];
    // 各版本允许的标志位不同,其余是保留位(必须为 0)。
    let reserved_mask = match major {
        2 => 0x3f_u8,
        3 => 0x1f_u8,
        4 => 0x0f_u8,
        _ => return None,
    };
    let flags = bytes[5];
    if flags & reserved_mask != 0 {
        return None;
    }
    // 同步安全整数:四个字节最高位必须为 0,总长 < 2^28。
    let size_bytes = &bytes[6..ID3V2_HEADER_LEN];
    if size_bytes.iter().any(|byte| byte & 0x80 != 0) {
        return None;
    }
    let tag_size = ((size_bytes[0] as u64) << 21)
        | ((size_bytes[1] as u64) << 14)
        | ((size_bytes[2] as u64) << 7)
        | (size_bytes[3] as u64);
    let mut tag_end = ID3V2_HEADER_LEN as u64 + tag_size;
    // v2.4 的 footer 标志(0x10)置位时,标签尾部还有一个 10 字节 footer。
    if major == 4 && flags & 0x10 != 0 {
        tag_end += ID3V2_HEADER_LEN as u64;
    }
    usize::try_from(tag_end).ok()
}

/// 合法 MPEG 音频帧头:同步位 + 版本(非保留) + 层(非保留)+ 码率 +
/// 采样率。帧体内容不校验(不做完整 MP3 解码)。
fn valid_mpeg_frame(bytes: &[u8]) -> bool {
    if bytes.len() < 4 || bytes[0] != 0xff || bytes[1] & 0xe0 != 0xe0 {
        return false;
    }
    let version = (bytes[1] >> 3) & 0x03;
    let layer = (bytes[1] >> 1) & 0x03;
    let bitrate = bytes[2] >> 4;
    let sample_rate = (bytes[2] >> 2) & 0x03;
    version != 1 && layer != 0 && bitrate != 0x0f && sample_rate != 0x03
}

/// 按原编码形态重建文本载体(`;base64,` 前缀 + 同 engine 重编码)。
pub fn rebuild_text_carrier(data_url_prefix: &str, text: &str, no_pad: bool) -> String {
    let encoded = if no_pad {
        base64::engine::general_purpose::STANDARD_NO_PAD.encode(text.as_bytes())
    } else {
        base64::engine::general_purpose::STANDARD.encode(text.as_bytes())
    };
    format!("{data_url_prefix}{encoded}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::action::ContentKind;
    use crate::gateway::pipeline::{
        before_request, BeforeRequestError, BeforeRequestReport, Protocol,
    };
    use crate::gateway::tokenize::{HitAction, Tokenizer};
    use crate::llm::scrub::ScrubLevel;

    /// brief 夹具的 12 位数字片段(仅用于 PNG 夹具;phone-cn 有数字边界,
    /// 它本身不会被命中 —— PNG 测试的判别力来自 Strict 档高熵规则)。
    const PHONE: &str = "138001380000";
    /// 真实 11 位手机号形态(需要 phone-cn 命中的测试用它)。
    const PHONE11: &str = "13890891229";

    // ── 真实媒体夹具(对齐 base64 块,拒绝无效 base64 假阳性)──────────────

    /// brief Step 1 夹具:真实 PNG 头 + 对齐嵌入的手机号形态 base64 片段。
    /// 「138001380000」以独立对齐块出现在编码文本里 —— 若媒体载荷被文本
    /// 规则扫到,phone-cn 必然命中它。
    fn png_with_phone_shaped_base64() -> String {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.push(0); // 原始偏移 9,下一段 base64 独立对齐
        bytes.extend(
            base64::engine::general_purpose::STANDARD
                .decode(PHONE)
                .unwrap(),
        );
        bytes.extend([1, 2, 3, 4, 5, 6]);
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        assert!(encoded.contains(PHONE));
        encoded
    }

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn binary_media_validation_matches_full_strict_decode() {
        let mut fixtures = vec![
            ("image/png", b"\x89PNG\r\n\x1a\nimage".to_vec()),
            ("image/jpeg", jpeg_bytes()),
            ("image/gif", gif_bytes()),
            ("image/webp", webp_bytes()),
            ("application/pdf", pdf_bytes()),
            ("audio/wav", wav_bytes()),
            ("audio/mpeg", mp3_bytes()),
            ("audio/mpeg", mpeg_frame_header().to_vec()),
            ("audio/mpeg", id3v2_header(1, 0, 0)),
            ("audio/mpeg", id3v2_header(4, 0x01, 0)),
            ("audio/mpeg", id3v2_header(4, 0, 32)),
        ];
        // ID3 标签到解码缓冲区两侧，覆盖标签独占和后接帧两种形态。
        for size in [
            0, 757, 758, 759, 760, 1525, 1526, 1527, 8180, 8181, 8182, 8190, 8191, 8192, 16384,
        ] {
            let mut tag = id3v2_header(4, 0, size);
            tag.resize(10 + size as usize, 0);
            fixtures.push(("audio/mpeg", tag.clone()));
            tag.extend(mpeg_frame_header());
            fixtures.push(("audio/mpeg", tag));
        }
        let mut footer = id3v2_header(4, 0x10, 0);
        footer.extend([0; 10]);
        fixtures.push(("audio/mpeg", footer));
        let mut large_tag = id3v2_header(4, 0, 2 * 1024 * 1024);
        large_tag.resize(10 + 2 * 1024 * 1024, 0);
        large_tag.extend(mpeg_frame_header());
        fixtures.push(("audio/mpeg", large_tag));
        let mut large = b"\x89PNG\r\n\x1a\n".to_vec();
        large.resize(2 * 1024 * 1024, 42);
        fixtures.push(("image/png", large));

        for (mime, bytes) in fixtures {
            let padded = b64(&bytes);
            let unpadded = base64::engine::general_purpose::STANDARD_NO_PAD.encode(&bytes);
            let mut variants = vec![padded.clone(), unpadded];
            variants.push(format!("{padded}A"));
            variants.push(format!("{padded}="));
            variants.push(format!("{padded}!"));
            if padded.len() > 8 {
                let mut middle_padding = padded.clone();
                middle_padding.replace_range(4..5, "=");
                variants.push(middle_padding);
                let mut invalid_tail = padded.clone();
                let last = invalid_tail.trim_end_matches('=').len() - 1;
                invalid_tail.replace_range(last..last + 1, "_");
                variants.push(invalid_tail);
                let mut trailing_bits = padded.clone();
                trailing_bits.replace_range(last..last + 1, "B");
                variants.push(trailing_bits);
            }
            for (index, payload) in variants.into_iter().enumerate() {
                let expected = decode_strict(&payload)
                    .is_some_and(|(decoded, _)| magic_check(mime).unwrap()(&decoded));
                let actual = inspect_inline_media(&media_ctx(Some(mime)), &payload)
                    == Ok(MediaInspection::Preserve);
                assert_eq!(
                    actual,
                    expected,
                    "{mime}, {} bytes, variant {index}",
                    bytes.len()
                );
            }
        }
    }

    fn jpeg_bytes() -> Vec<u8> {
        let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        v.extend_from_slice(b"JFIF\x00fake-jpeg-body");
        v
    }

    fn gif_bytes() -> Vec<u8> {
        b"GIF89a\x01\x00\x01\x00\x80\x00\x00fake-gif".to_vec()
    }

    fn webp_bytes() -> Vec<u8> {
        b"RIFF\x1a\x00\x00\x00WEBPVP8 fake-webp".to_vec()
    }

    fn pdf_bytes() -> Vec<u8> {
        b"%PDF-1.7\nfake pdf body\n%%EOF".to_vec()
    }

    fn wav_bytes() -> Vec<u8> {
        b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00".to_vec()
    }

    /// 合法 MP3 夹具:ID3v2.4 头(10 字节)+ 一个最小 TIT2 帧(12 字节)+
    /// 合法 MPEG-1 Layer III 帧头。标签大小是同步安全整数,标签之后紧跟
    /// 合法帧头 —— 这才是「ID3 标签 + 音频帧」的真实形态(旧夹具只是
    /// `ID3` + 假文本,不能证明标签结构合法)。
    fn mp3_bytes() -> Vec<u8> {
        let mut bytes = id3v2_header(4, 0x00, 12);
        bytes.extend(b"TIT2"); // 帧 ID
        bytes.extend([0x00, 0x00, 0x00, 0x02]); // 帧大小(同步安全)
        bytes.extend([0x00, 0x00]); // 帧标志
        bytes.extend([0x00, b'x']); // 编码字节 + 文本
        bytes.extend(mpeg_frame_header());
        bytes.extend([0x00; 8]); // 帧体(帧头校验只读前 4 字节)
        bytes
    }

    /// ID3v2 头(10 字节):主版本、标志位、同步安全标签大小。
    fn id3v2_header(major: u8, flags: u8, tag_size: u32) -> Vec<u8> {
        assert!(tag_size < 0x0800_0000, "同步安全整数上限");
        vec![
            b'I',
            b'D',
            b'3',
            major,
            0x00,
            flags,
            ((tag_size >> 21) & 0x7f) as u8,
            ((tag_size >> 14) & 0x7f) as u8,
            ((tag_size >> 7) & 0x7f) as u8,
            (tag_size & 0x7f) as u8,
        ]
    }

    /// 合法 MPEG-1 Layer III 帧头(同步位 + 版本 + 层 + 码率 + 采样率)。
    fn mpeg_frame_header() -> [u8; 4] {
        [0xFF, 0xFB, 0x90, 0x64]
    }

    fn audio_with_aws_shaped_base64(mut bytes: Vec<u8>) -> String {
        const AWS: &str = "AKIArnHTZ1ZDgkxjo4i7";
        while !bytes.len().is_multiple_of(3) {
            bytes.push(0);
        }
        bytes.extend(
            base64::engine::general_purpose::STANDARD
                .decode(AWS)
                .unwrap(),
        );
        bytes.extend([1, 2, 3, 4, 5, 6]);
        let encoded = b64(&bytes);
        assert!(encoded.contains(AWS));
        encoded
    }

    fn media_ctx(media_type: Option<&str>) -> FieldContext {
        FieldContext {
            json_path: "/x".to_string(),
            content_kind: ContentKind::InlineMedia,
            role: None,
            media_type: media_type.map(str::to_string),
            media_declaration_issue: None,
            allow_audio: media_type.is_some_and(|value| value.starts_with("audio/")),
        }
    }

    fn run_chat(body: &str) -> (serde_json::Value, Vec<crate::gateway::tokenize::TokenHit>) {
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let BeforeRequestReport {
            body: out, hits, ..
        } = before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .expect("令牌化不应失败");
        (serde_json::from_slice(&out).expect("输出仍是 JSON"), hits)
    }

    fn strict_request(
        protocol: Protocol,
        body: &serde_json::Value,
    ) -> Result<BeforeRequestReport, BeforeRequestError> {
        before_request(
            body.to_string().as_bytes(),
            &mut Tokenizer::new([3u8; 32], vec![]),
            ScrubLevel::Strict,
            "m",
            protocol,
        )
    }

    /// Chat 音频与 Responses 各入口/两种单层叶键共用同一严格载荷矩阵。
    fn audio_leaf_requests(payload: &str, format: &str) -> Vec<(Protocol, serde_json::Value)> {
        let mut requests = vec![(
            Protocol::OpenAiChat,
            serde_json::json!({"messages":[{"role":"user","content":[{
                "type":"input_audio","input_audio":{"data":payload,"format":format}
            }]}]}),
        )];
        for audio_data in [
            serde_json::json!(payload),
            serde_json::json!({"data":payload}),
            serde_json::json!({"audio_data":payload}),
        ] {
            let part =
                serde_json::json!({"type":"input_audio","audio_data":audio_data,"format":format});
            for input in [
                serde_json::json!([part]),
                serde_json::json!([{"type":"message","role":"user","content":[part]}]),
                serde_json::json!([{"type":"function_call_output","output":[part]}]),
                serde_json::json!([{"type":"custom_tool_call_output","output":[part]}]),
            ] {
                requests.push((
                    Protocol::OpenAiResponses,
                    serde_json::json!({"input":input}),
                ));
            }
        }
        requests
    }

    // ── inspect_inline_media 单元矩阵 ────────────────────────────────────

    /// PNG / JPEG / GIF / WebP / PDF:声明与 magic 一致 → Preserve。
    /// data URL 形态与裸 base64 + 兄弟声明形态都覆盖。
    #[test]
    fn inspect_preserves_real_media_when_declaration_matches_magic() {
        for (mime, bytes) in [
            ("image/png", b"\x89PNG\r\n\x1a\npng-body".to_vec()),
            ("image/jpeg", jpeg_bytes()),
            ("image/gif", gif_bytes()),
            ("image/webp", webp_bytes()),
            ("application/pdf", pdf_bytes()),
        ] {
            let payload = b64(&bytes);
            // data URL 形态(声明来自 URL 自身)
            let url = format!("data:{mime};base64,{payload}");
            assert_eq!(
                inspect_inline_media(&media_ctx(None), &url),
                Ok(MediaInspection::Preserve),
                "{mime} data URL 应 Preserve"
            );
            // 裸 base64 + 兄弟 media_type 声明(Anthropic source.data 形态)
            assert_eq!(
                inspect_inline_media(&media_ctx(Some(mime)), &payload),
                Ok(MediaInspection::Preserve),
                "{mime} 裸 base64 + 兄弟声明应 Preserve"
            );
        }
    }

    /// 伪装媒体:声明 image/png 但解码后是 UTF-8 文本 / PDF → Invalid。
    #[test]
    fn inspect_rejects_magic_mismatch() {
        let text_payload = b64("hello, this is plain utf8 prose".as_bytes());
        let url = format!("data:image/png;base64,{text_payload}");
        assert_eq!(
            inspect_inline_media(&media_ctx(None), &url),
            Err(MediaError::Invalid),
            "声明 png 但解码是文本:必须拒绝"
        );
        let pdf_payload = b64(&pdf_bytes());
        let url = format!("data:image/png;base64,{pdf_payload}");
        assert_eq!(
            inspect_inline_media(&media_ctx(None), &url),
            Err(MediaError::Invalid),
            "声明 png 但 magic 是 PDF:必须拒绝"
        );
        // 裸形态同样校验(声明来自兄弟 media_type)
        assert_eq!(
            inspect_inline_media(&media_ctx(Some("image/png")), &pdf_payload),
            Err(MediaError::Invalid)
        );
    }

    /// 声明冲突:data URL 自带 MIME 与兄弟 media_type 不一致 → Invalid。
    #[test]
    fn inspect_rejects_conflicting_declarations() {
        let url = format!("data:image/jpeg;base64,{}", b64(&jpeg_bytes()));
        assert_eq!(
            inspect_inline_media(&media_ctx(Some("image/png")), &url),
            Err(MediaError::Invalid),
            "两个声明来源不一致:必须拒绝"
        );
        // 一致则不冲突
        assert_eq!(
            inspect_inline_media(&media_ctx(Some("image/jpeg")), &url),
            Ok(MediaInspection::Preserve)
        );
    }

    /// 非法 base64:URL-safe 字符(混合 alphabet)、中段 padding、尾位
    /// 非零(非规范)一律 Invalid(只走 STANDARD / STANDARD_NO_PAD 两种
    /// 明确 engine,默认配置即拒绝非零尾位)。
    #[test]
    fn inspect_rejects_non_canonical_base64() {
        for bad in [
            "data:image/png;base64,iVBORw0KGgo-AAAA", // URL-safe `-`
            "data:image/png;base64,iVBORw0KGgo_AAAA", // URL-safe `_`
            "data:image/png;base64,iVBO=Rw0KGgoAAAA", // 中段 padding
            "data:image/png;base64,iVBORw0KGgoAAB",   // 尾位非零(非规范)
        ] {
            assert_eq!(
                inspect_inline_media(&media_ctx(None), bad),
                Err(MediaError::Invalid),
                "{bad} 必须拒绝"
            );
        }
    }

    /// 裸 base64 无声明来源(兄弟 media_type 缺失)→ Unsupported
    /// (fail-closed,不猜着放行)。input_audio 即此形态。
    #[test]
    fn inspect_rejects_bare_base64_without_declaration() {
        let payload = b64(b"\x89PNG\r\n\x1a\npng-body");
        assert_eq!(
            inspect_inline_media(&media_ctx(None), &payload),
            Err(MediaError::Unsupported),
            "声明缺失:fail-closed"
        );
    }

    /// WAV / MP3 声明与 magic 一致时才 Preserve;MP3 同时覆盖 ID3 与
    /// 合法 MPEG frame header,保留其它音频类型的 fail-closed。
    #[test]
    fn inspect_preserves_only_valid_wav_and_mp3() {
        for (mime, bytes) in [
            ("audio/wav", wav_bytes()),
            ("audio/mpeg", mp3_bytes()),
            (
                "audio/mpeg",
                [vec![0xFF, 0xFB, 0x90, 0x64], vec![7; 32]].concat(),
            ),
        ] {
            let payload = b64(&bytes);
            assert_eq!(
                inspect_inline_media(&media_ctx(Some(mime)), &payload),
                Ok(MediaInspection::Preserve),
                "{mime} 合法载荷必须 Preserve"
            );
        }
        assert_eq!(
            inspect_inline_media(&media_ctx(None), &b64(&wav_bytes())),
            Err(MediaError::Unsupported),
            "无声明不得猜音频格式"
        );
        assert_eq!(
            inspect_inline_media(&media_ctx(Some("audio/mpeg")), &b64(&wav_bytes())),
            Err(MediaError::Invalid),
            "声明与 magic 不符"
        );
        assert_eq!(
            inspect_inline_media(&media_ctx(Some("audio/wav")), &b64(b"not a wav")),
            Err(MediaError::Invalid)
        );
        assert_eq!(
            inspect_inline_media(
                &media_ctx(Some("audio/mpeg")),
                &b64(&[0xFF, 0xF7, 0xF0, 0x64])
            ),
            Err(MediaError::Invalid),
            "保留 MPEG version / 非法 bitrate 不得当成 MP3"
        );
    }

    /// `ID3` 前缀不再是充分条件:必须是结构完整的 ID3v2 标签(10 字节头、
    /// 合法主版本、保留标志位为 0、同步安全大小),标签之后若还有内容则
    /// 必须是合法 MPEG 音频帧头。`ID3` + 任意文本一律拒绝。
    #[test]
    fn inspect_requires_structured_id3v2_tag() {
        let frame = mpeg_frame_header();
        // `ID3` 头 + 任意文本(标签之后不是帧头)
        let mut fake_text = id3v2_header(4, 0x00, 0);
        fake_text.extend_from_slice(b"this is not an mp3 frame");
        assert_eq!(
            inspect_inline_media(&media_ctx(Some("audio/mpeg")), &b64(&fake_text)),
            Err(MediaError::Invalid),
            "ID3 头 + 任意文本必须拒绝"
        );
        // 载荷不足 10 字节:连完整头都没有
        assert_eq!(
            inspect_inline_media(&media_ctx(Some("audio/mpeg")), &b64(b"ID3\x04\x00")),
            Err(MediaError::Invalid),
            "ID3 头不完整必须拒绝"
        );
        // 主版本必须是 2 / 3 / 4
        for major in [0x00u8, 0x01, 0x05, 0xff] {
            let mut bytes = id3v2_header(major, 0x00, 0);
            bytes.extend_from_slice(&frame);
            assert_eq!(
                inspect_inline_media(&media_ctx(Some("audio/mpeg")), &b64(&bytes)),
                Err(MediaError::Invalid),
                "主版本 {major:#x} 必须拒绝"
            );
        }
        // 保留标志位必须为 0(v2.2 只用高 2 位、v2.3 高 3 位、v2.4 高 4 位)
        for (major, reserved) in [(2u8, 0x3fu8), (3, 0x1f), (4, 0x0f)] {
            let mut bytes = id3v2_header(major, reserved, 0);
            bytes.extend_from_slice(&frame);
            assert_eq!(
                inspect_inline_media(&media_ctx(Some("audio/mpeg")), &b64(&bytes)),
                Err(MediaError::Invalid),
                "v2.{major} 的保留标志位必须拒绝"
            );
        }
        // 同步安全大小:四个字节最高位必须为 0
        for index in 0..4 {
            let mut bytes = id3v2_header(4, 0x00, 0);
            bytes[6 + index] |= 0x80;
            bytes.extend_from_slice(&frame);
            assert_eq!(
                inspect_inline_media(&media_ctx(Some("audio/mpeg")), &b64(&bytes)),
                Err(MediaError::Invalid),
                "非同步安全大小(第 {index} 字节)必须拒绝"
            );
        }
        // 声明大小超出载荷 → 标签越界
        let mut truncated = id3v2_header(4, 0x00, 100);
        truncated.extend_from_slice(&frame);
        assert_eq!(
            inspect_inline_media(&media_ctx(Some("audio/mpeg")), &b64(&truncated)),
            Err(MediaError::Invalid),
            "标签越界必须拒绝"
        );
        // v2.4 footer 标志置位时,尾部还要占 10 字节
        let mut missing_footer = id3v2_header(4, 0x10, 0);
        missing_footer.extend_from_slice(&frame);
        assert_eq!(
            inspect_inline_media(&media_ctx(Some("audio/mpeg")), &b64(&missing_footer)),
            Err(MediaError::Invalid),
            "声明了 footer 却没给 footer 必须拒绝"
        );
        let mut with_footer = id3v2_header(4, 0x10, 0);
        with_footer.extend_from_slice(&[0u8; 10]);
        with_footer.extend_from_slice(&frame);
        assert_eq!(
            inspect_inline_media(&media_ctx(Some("audio/mpeg")), &b64(&with_footer)),
            Ok(MediaInspection::Preserve),
            "带 footer 的合法标签必须 Preserve"
        );
    }

    /// 合法 ID3v2 标签(2.2 / 2.3 / 2.4)+ 紧随其后的合法 MPEG 帧头 →
    /// Preserve;标签独占载荷(无后续帧)同样合法。
    #[test]
    fn inspect_preserves_valid_id3v2_tag_with_mpeg_frame() {
        for major in [2u8, 3, 4] {
            let mut bytes = id3v2_header(major, 0x00, 4);
            bytes.extend_from_slice(b"TIT2");
            bytes.extend_from_slice(&mpeg_frame_header());
            bytes.extend_from_slice(&[0u8; 8]);
            assert_eq!(
                inspect_inline_media(&media_ctx(Some("audio/mpeg")), &b64(&bytes)),
                Ok(MediaInspection::Preserve),
                "合法 ID3v2.{major} 标签必须 Preserve"
            );
        }
        // 标签独占整个载荷(没有后续音频帧)也是合法形态
        let mut tag_only = id3v2_header(4, 0x00, 4);
        tag_only.extend_from_slice(b"TIT2");
        assert_eq!(
            inspect_inline_media(&media_ctx(Some("audio/mpeg")), &b64(&tag_only)),
            Ok(MediaInspection::Preserve),
            "标签独占载荷必须 Preserve"
        );
    }

    /// 不支持的媒体类型(video / octet-stream / 空 mime / 其它音频)→
    /// Unsupported,即使载荷是合法 base64。
    #[test]
    fn inspect_rejects_unsupported_media_types() {
        let payload = b64(&[7u8; 300]);
        for url in [
            format!("data:video/mp4;base64,{payload}"),
            format!("data:application/octet-stream;base64,{payload}"),
            format!("data:;base64,{payload}"),
        ] {
            assert_eq!(
                inspect_inline_media(&media_ctx(None), &url),
                Err(MediaError::Unsupported),
                "{url} 必须 Unsupported"
            );
        }
        assert_eq!(
            inspect_inline_media(&media_ctx(Some("audio/ogg")), &b64(b"OggS\0")),
            Err(MediaError::Unsupported)
        );
    }

    /// UTF-8 文本载体:有界解码 → DecodedText(带原前缀与编码形态)。
    #[test]
    fn inspect_decodes_utf8_text_carrier() {
        let inner = "联系手机 13833550909 谢谢";
        let payload = b64(inner.as_bytes());
        let url = format!("data:text/plain;base64,{payload}");
        match inspect_inline_media(&media_ctx(None), &url) {
            Ok(MediaInspection::DecodedText {
                text,
                data_url_prefix,
                no_pad,
            }) => {
                assert_eq!(text, inner);
                assert_eq!(data_url_prefix, "data:text/plain;base64,");
                assert!(!no_pad);
            }
            other => panic!("文本载体应 DecodedText: {other:?}"),
        }
        // STANDARD_NO_PAD 形态(去尾 `=`):重建必须用同一 engine
        let padded = b64("hi".as_bytes());
        assert!(padded.ends_with('='));
        let no_pad_payload = padded.trim_end_matches('=');
        let url = format!("data:text/plain;base64,{no_pad_payload}");
        match inspect_inline_media(&media_ctx(None), &url) {
            Ok(MediaInspection::DecodedText {
                text,
                data_url_prefix: _,
                no_pad,
            }) => {
                assert_eq!(text, "hi");
                assert!(no_pad, "NO_PAD 形态必须被识别");
            }
            other => panic!("NO_PAD 文本载体应 DecodedText: {other:?}"),
        }
    }

    /// 文本载体解码后不是合法 UTF-8 → Invalid(声明与载荷不符)。
    #[test]
    fn inspect_rejects_non_utf8_text_carrier() {
        let payload = b64(&[0xFF, 0xFE, 0xFD, 0xFC]);
        let url = format!("data:text/plain;base64,{payload}");
        assert_eq!(
            inspect_inline_media(&media_ctx(None), &url),
            Err(MediaError::Invalid)
        );
    }

    /// 无 `;base64,` 标记的 data URL 不在支持形态内 → Invalid(fail-closed,
    /// 不做 percent-decoding 猜测)。
    #[test]
    fn inspect_rejects_data_url_without_base64_marker() {
        assert_eq!(
            inspect_inline_media(&media_ctx(None), "data:text/plain,hello%20world"),
            Err(MediaError::Invalid)
        );
    }

    // ── 生产路径(before_request)三协议矩阵 ──────────────────────────────

    /// Anthropic `source.data`:真实 PNG(base64 内含手机号形态片段)逐字节
    /// 不变,且 hits 为空 —— 文本规则不得扫 base64。
    #[test]
    fn anthropic_real_png_with_phone_fragment_byte_identical() {
        let payload = png_with_phone_shaped_base64();
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[{{"type":"image","source":{{"type":"base64","media_type":"image/png","data":"{payload}"}}}}]}}]}}"#
        );
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let BeforeRequestReport {
            body: out, hits, ..
        } = before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Strict,
            "m",
            Protocol::Anthropic,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            v["messages"][0]["content"][0]["source"]["data"]
                .as_str()
                .unwrap(),
            payload,
            "真实 PNG 必须逐字节不变"
        );
        assert!(hits.is_empty(), "媒体载荷不得产生文本命中: {hits:?}");
    }

    /// OpenAI Chat data URL 形态:同款逐字节不变。
    #[test]
    fn chat_data_url_png_byte_identical() {
        let payload = png_with_phone_shaped_base64();
        let original = format!("data:image/png;base64,{payload}");
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[{{"type":"image_url","image_url":{{"url":"{original}"}}}}]}}]}}"#
        );
        let (v, hits) = run_chat(&body);
        assert_eq!(
            v["messages"][0]["content"][0]["image_url"]["url"]
                .as_str()
                .unwrap(),
            original
        );
        assert!(hits.is_empty(), "{hits:?}");
    }

    /// Responses 字符串形态:`input_image.image_url`(PNG data URL)与
    /// `input_file.file_data`(PDF data URL)都逐字节不变。
    #[test]
    fn responses_inline_media_byte_identical() {
        let png = format!("data:image/png;base64,{}", png_with_phone_shaped_base64());
        let pdf = format!("data:application/pdf;base64,{}", b64(&pdf_bytes()));
        let body = format!(
            r#"{{"model":"kaya/m_1","input":[{{"type":"message","role":"user","content":[
                {{"type":"input_image","image_url":"{png}"}},
                {{"type":"input_file","file_data":"{pdf}","filename":"a.pdf"}}
            ]}}]}}"#
        );
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let BeforeRequestReport {
            body: out, hits, ..
        } = before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Strict,
            "m",
            Protocol::OpenAiResponses,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            v["input"][0]["content"][0]["image_url"].as_str().unwrap(),
            png
        );
        assert_eq!(
            v["input"][0]["content"][1]["file_data"].as_str().unwrap(),
            pdf
        );
        assert!(hits.is_empty(), "{hits:?}");
    }

    /// Responses 工具输出的内容部件按各自语义处理:图片 / 文件逐字节保真,
    /// 普通文本仍按 ToolResult 观察手机号,不得借媒体修复放宽文本规则。
    #[test]
    fn responses_tool_output_parts_preserve_media_and_tool_result_text() {
        const AWS: &str = "AKIAIOSFODNN7EXAMPLE";
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.push(0);
        bytes.extend(
            base64::engine::general_purpose::STANDARD
                .decode(AWS)
                .unwrap(),
        );
        bytes.extend([1, 2, 3, 4, 5, 6]);
        let png_base64 = b64(&bytes);
        assert!(png_base64.contains(AWS));
        let png = format!("data:image/png;base64,{png_base64}");
        let pdf = format!("data:application/pdf;base64,{}", b64(&pdf_bytes()));

        for item_type in ["function_call_output", "custom_tool_call_output"] {
            let body = format!(
                r#"{{"model":"kaya/m_1","input":[{{"type":"{item_type}","call_id":"call_1","output":[
                    {{"type":"input_text","text":"{PHONE11}"}},
                    {{"type":"input_image","image_url":"{png}"}},
                    {{"type":"input_file","file_data":"{pdf}","filename":"a.pdf"}}
                ]}}]}}"#
            );
            let mut t = Tokenizer::new([3u8; 32], vec![]);
            let report = before_request(
                body.as_bytes(),
                &mut t,
                ScrubLevel::Strict,
                "m",
                Protocol::OpenAiResponses,
            )
            .unwrap();
            let v: serde_json::Value = serde_json::from_slice(&report.body).unwrap();
            assert_eq!(v["input"][0]["output"][0]["text"], PHONE11);
            assert_eq!(v["input"][0]["output"][1]["image_url"], png);
            assert_eq!(v["input"][0]["output"][2]["file_data"], pdf);
            assert_eq!(report.media_preserved, 2, "{item_type}: {report:?}");
            assert!(
                !report
                    .hits
                    .iter()
                    .any(|hit| hit.category == "aws-access-key"),
                "base64 中酷似 AWS Key 的片段不得按文本命中: {report:?}"
            );
            let phone = report
                .hits
                .iter()
                .find(|hit| hit.category == "phone-cn")
                .expect("工具输出文本仍应观察手机号");
            assert_eq!(phone.action, HitAction::Warned);
            assert_eq!(phone.context.content_kind, ContentKind::ToolResult);
        }
    }

    /// Chat `input_audio.data` 使用兄弟 `format` 作为声明:WAV / MP3 的
    /// base64 逐字节不变,酷似 AWS Key 的对齐片段不得进入文本规则。
    #[test]
    fn chat_declared_audio_byte_identical() {
        for (format, bytes) in [("wav", wav_bytes()), ("mp3", mp3_bytes())] {
            let payload = audio_with_aws_shaped_base64(bytes);
            let body = serde_json::json!({"model":"kaya/m_1","messages":[{
                "role":"user","content":[{"type":"input_audio","input_audio":{
                    "data":payload,"format":format
                }}]
            }]});
            let mut t = Tokenizer::new([3u8; 32], vec![]);
            let report = before_request(
                body.to_string().as_bytes(),
                &mut t,
                ScrubLevel::Strict,
                "m",
                Protocol::OpenAiChat,
            )
            .unwrap();
            let value: serde_json::Value = serde_json::from_slice(&report.body).unwrap();
            assert_eq!(
                value["messages"][0]["content"][0]["input_audio"]["data"],
                payload
            );
            assert_eq!(
                value["messages"][0]["content"][0]["input_audio"]["format"],
                format
            );
            assert_eq!(report.media_preserved, 1, "{format}: {report:?}");
            assert!(!report
                .hits
                .iter()
                .any(|hit| hit.category == "aws-access-key"));
        }
    }

    /// Responses 消息部件中的音频复用同一声明与保真规则。
    #[test]
    fn responses_declared_audio_byte_identical() {
        let payload = audio_with_aws_shaped_base64(wav_bytes());
        let body = serde_json::json!({"model":"kaya/m_1","input":[{
            "type":"message","role":"user","content":[{
                "type":"input_audio","audio_data":payload,"format":"wav"
            }]
        }]});
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let report = before_request(
            body.to_string().as_bytes(),
            &mut t,
            ScrubLevel::Strict,
            "m",
            Protocol::OpenAiResponses,
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&report.body).unwrap();
        assert_eq!(value["input"][0]["content"][0]["audio_data"], payload);
        assert_eq!(report.media_preserved, 1);
        assert!(!report
            .hits
            .iter()
            .any(|hit| hit.category == "aws-access-key"));
    }

    /// 两种 Responses 工具输出的音频部件也走精确媒体路径,而不是整棵
    /// output 子树按 ToolResult 扫描。
    #[test]
    fn responses_tool_output_audio_byte_identical() {
        let payload = audio_with_aws_shaped_base64(mp3_bytes());
        for item_type in ["function_call_output", "custom_tool_call_output"] {
            let body = serde_json::json!({"model":"kaya/m_1","input":[{
                "type":item_type,"call_id":"call_1","output":[{
                    "type":"input_audio","audio_data":payload,"format":"mp3"
                }]
            }]});
            let mut t = Tokenizer::new([3u8; 32], vec![]);
            let report = before_request(
                body.to_string().as_bytes(),
                &mut t,
                ScrubLevel::Strict,
                "m",
                Protocol::OpenAiResponses,
            )
            .unwrap();
            let value: serde_json::Value = serde_json::from_slice(&report.body).unwrap();
            assert_eq!(value["input"][0]["output"][0]["audio_data"], payload);
            assert_eq!(report.media_preserved, 1, "{item_type}: {report:?}");
            assert!(!report
                .hits
                .iter()
                .any(|hit| hit.category == "aws-access-key"));
        }
    }

    /// 未知工具输出部件**不获得**媒体豁免:仍按 ToolResult 语义处理,
    /// 具名 secret(这里是 AWS 形态值)照常令牌化,不会被媒体路径逐字节
    /// 放行。注意:精确的 AWS 公开示例常量才豁免,相似形态不是。
    #[test]
    fn responses_tool_output_unknown_part_keeps_tool_result_semantics() {
        const AWS: &str = "AKIArnHTZ1ZDgkxjo4i7";
        for item_type in ["function_call_output", "custom_tool_call_output"] {
            let body = serde_json::json!({"model":"kaya/m_1","input":[{
                "type":item_type,"call_id":"call_1","output":[{
                    "type":"output_audio","audio_data":AWS,"format":"mp3"
                }]
            }]});
            let mut t = Tokenizer::new([3u8; 32], vec![]);
            let report = before_request(
                body.to_string().as_bytes(),
                &mut t,
                ScrubLevel::Strict,
                "m",
                Protocol::OpenAiResponses,
            )
            .unwrap();
            let value: serde_json::Value = serde_json::from_slice(&report.body).unwrap();
            assert_eq!(report.media_preserved, 0, "{item_type}: {report:?}");
            let audio_data = value["input"][0]["output"][0]["audio_data"]
                .as_str()
                .unwrap();
            assert_ne!(
                audio_data, AWS,
                "{item_type}: 未知部件的具名 secret 必须令牌化"
            );
            let hit = report
                .hits
                .iter()
                .find(|hit| hit.category == "aws-access-key")
                .unwrap_or_else(|| panic!("{item_type}: 应记 aws-access-key 命中"));
            assert_eq!(hit.action, HitAction::Tokenized, "{item_type}");
            assert_eq!(hit.context.content_kind, ContentKind::ToolResult);
        }
    }

    /// Responses 的兄弟声明与 data URL 必须全部一致;不能只保留其中
    /// 一个来源而丢掉冲突。同一对象里的 media_type / format 也一样。
    #[test]
    fn responses_rejects_all_conflicting_media_declarations() {
        let mp3_url = format!("data:audio/mpeg;base64,{}", b64(&mp3_bytes()));
        let jpeg_url = format!("data:image/jpeg;base64,{}", b64(&jpeg_bytes()));
        let bodies = [
            serde_json::json!({"model":"kaya/m_1","input":[{"type":"message","role":"user","content":[{
                "type":"input_audio","audio_data":mp3_url,"format":"wav"
            }]}]}),
            serde_json::json!({"model":"kaya/m_1","input":[{"type":"message","role":"user","content":[{
                "type":"input_image","image_url":jpeg_url,"media_type":"image/png"
            }]}]}),
            serde_json::json!({"model":"kaya/m_1","input":[{"type":"message","role":"user","content":[{
                "type":"input_audio","audio_data":b64(&wav_bytes()),"media_type":"audio/wav","format":"mp3"
            }]}]}),
        ];
        for body in bodies {
            let mut t = Tokenizer::new([3u8; 32], vec![]);
            let err = before_request(
                body.to_string().as_bytes(),
                &mut t,
                ScrubLevel::Strict,
                "m",
                Protocol::OpenAiResponses,
            )
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                "kaya_gateway_invalid_inline_media",
                "{body}"
            );
        }
    }

    /// 显式 format 不能被有效 MIME 遮蔽；缺键仍可由 MIME 声明音频。
    #[test]
    fn media_boundary_audio_format_cannot_be_masked() {
        for (format, expected) in [
            (
                serde_json::json!("ogg"),
                "kaya_gateway_unsupported_inline_media",
            ),
            (serde_json::json!(null), "kaya_gateway_invalid_inline_media"),
            (
                serde_json::json!({"custom":"odd"}),
                "kaya_gateway_invalid_inline_media",
            ),
            (serde_json::json!([]), "kaya_gateway_invalid_inline_media"),
            (serde_json::json!(7), "kaya_gateway_invalid_inline_media"),
            (
                serde_json::json!(false),
                "kaya_gateway_invalid_inline_media",
            ),
            (serde_json::json!(""), "kaya_gateway_invalid_inline_media"),
            (serde_json::json!("  "), "kaya_gateway_invalid_inline_media"),
        ] {
            let payload = b64(&wav_bytes());
            let carrier =
                serde_json::json!({"data":payload,"media_type":"audio/wav","format":format});
            let part = serde_json::json!({"type":"input_audio","audio_data":payload,"media_type":"audio/wav","format":format});
            let mut cases = vec![
                (
                    Protocol::OpenAiChat,
                    serde_json::json!({"messages":[{"role":"user","content":[{"type":"input_audio","input_audio":carrier}]}]}),
                ),
                (
                    Protocol::OpenAiResponses,
                    serde_json::json!({"input":[part]}),
                ),
                (
                    Protocol::OpenAiResponses,
                    serde_json::json!({"input":[{"type":"message","role":"user","content":[part]}]}),
                ),
                (
                    Protocol::OpenAiResponses,
                    serde_json::json!({"input":[{"type":"input_audio","audio_data":carrier}]}),
                ),
            ];
            for item_type in ["function_call_output", "custom_tool_call_output"] {
                cases.push((
                    Protocol::OpenAiResponses,
                    serde_json::json!({"input":[{"type":item_type,"output":[part]}]}),
                ));
                cases.push((Protocol::OpenAiResponses, serde_json::json!({"input":[{"type":item_type,"output":[{"type":"input_audio","format":"wav","audio_data":carrier}]}]})));
            }
            for (protocol, body) in cases {
                let err = strict_request(protocol, &body).unwrap_err();
                assert_eq!(err.to_string(), expected, "{protocol:?}: {body}");
            }
        }
    }

    /// media_type 本身也必须合法，不能将 null/对象/空串视为缺键。
    #[test]
    fn media_boundary_malformed_mime_cannot_be_masked() {
        let payload = b64(&wav_bytes());
        let data_url = format!("data:audio/wav;base64,{payload}");
        let png = format!("data:image/png;base64,{}", png_with_phone_shaped_base64());
        for media_type in [
            serde_json::json!(null),
            serde_json::json!({"custom":"odd"}),
            serde_json::json!([]),
            serde_json::json!(7),
            serde_json::json!(false),
            serde_json::json!(""),
            serde_json::json!("  "),
        ] {
            let cases = [
                (
                    Protocol::OpenAiChat,
                    serde_json::json!({"messages":[{"role":"user","content":[{"type":"input_audio","input_audio":{"data":data_url,"format":"wav","media_type":media_type}}]}]}),
                ),
                (
                    Protocol::OpenAiChat,
                    serde_json::json!({"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":png,"media_type":media_type}}]}]}),
                ),
                (
                    Protocol::Anthropic,
                    serde_json::json!({"messages":[{"role":"user","content":[{"type":"image","source":{"type":"base64","data":png,"media_type":media_type}}]}]}),
                ),
                (
                    Protocol::OpenAiResponses,
                    serde_json::json!({"input":[{"type":"input_audio","audio_data":payload,"format":"wav","media_type":media_type}]}),
                ),
                (
                    Protocol::OpenAiResponses,
                    serde_json::json!({"input":[{"type":"input_audio","media_type":"audio/wav","audio_data":{"data":payload,"format":"wav","media_type":media_type}}]}),
                ),
            ];
            for (protocol, body) in cases {
                let err = strict_request(protocol, &body).unwrap_err();
                assert_eq!(
                    err.to_string(),
                    "kaya_gateway_invalid_inline_media",
                    "{protocol:?}: {body}"
                );
            }
        }
    }

    /// 声明错误先于载荷候选筛选，短串/非法 alphabet 也不能吞掉错误。
    #[test]
    fn media_boundary_bad_audio_declarations_precede_candidate_filter() {
        for payload in [
            "x",
            "audio-_not-standard-base64",
            "https://example.com/a.wav",
        ] {
            for (format, expected) in [
                (
                    serde_json::json!("ogg"),
                    "kaya_gateway_unsupported_inline_media",
                ),
                (serde_json::json!(null), "kaya_gateway_invalid_inline_media"),
            ] {
                let cases = [
                    (
                        Protocol::OpenAiChat,
                        serde_json::json!({"messages":[{"role":"user","content":[{"type":"input_audio","input_audio":{"data":payload,"media_type":"audio/wav","format":format}}]}]}),
                    ),
                    (
                        Protocol::OpenAiResponses,
                        serde_json::json!({"input":[{"type":"input_audio","audio_data":payload,"media_type":"audio/wav","format":format}]}),
                    ),
                ];
                for (protocol, body) in cases {
                    let err = strict_request(protocol, &body).unwrap_err();
                    assert_eq!(err.to_string(), expected, "{protocol:?}: {body}");
                }
            }
        }
    }

    /// 音频字符串没有普通文本/远程 URL 语义，合法 format 也必须严格验载荷。
    #[test]
    fn media_boundary_audio_payloads_always_require_strict_validation() {
        for format in ["wav", "mp3"] {
            for payload in [
                "x",
                "",
                "UklGRiQAAABXQVZF________________",
                "UklGRiQAAABXQVZF\nZm10IAAAAAAAAAAA",
                "AA==",
                "https://example.com/audio.wav",
            ] {
                for (protocol, body) in audio_leaf_requests(payload, format) {
                    let err = strict_request(protocol, &body).unwrap_err();
                    assert_eq!(
                        err.to_string(),
                        "kaya_gateway_invalid_inline_media",
                        "{protocol:?}: {body}"
                    );
                }
            }
        }
    }

    #[test]
    fn media_boundary_short_valid_audio_is_preserved() {
        // WAV 最短 RIFF/WAVE 头与合法 MPEG 帧头；后者的 base64 不足 16 字符。
        for (format, bytes) in [
            ("wav", b"RIFF\0\0\0\0WAVE".to_vec()),
            ("mp3", mpeg_frame_header().to_vec()),
        ] {
            let payload = b64(&bytes);
            for (protocol, body) in audio_leaf_requests(&payload, format) {
                let report = strict_request(protocol, &body).unwrap();
                assert_eq!(report.media_preserved, 1, "{protocol:?}: {body}");
                assert!(report.hits.is_empty(), "{report:?}");
                assert!(String::from_utf8_lossy(&report.body).contains(&payload));
            }
        }
    }

    #[test]
    fn media_boundary_remote_images_keep_non_media_candidate_behavior() {
        let url = "https://example.com/picture.png";
        let mut cases = vec![(
            Protocol::OpenAiChat,
            serde_json::json!({"messages":[{"role":"user","content":[{
                "type":"image_url","image_url":{"url":url}
            }]}]}),
        )];
        for image_url in [
            serde_json::json!(url),
            serde_json::json!({"url":url}),
            serde_json::json!({"data":url}),
        ] {
            cases.push((
                Protocol::OpenAiResponses,
                serde_json::json!({"input":[{"type":"input_image","image_url":image_url}]}),
            ));
        }
        for (protocol, body) in cases {
            let report = strict_request(protocol, &body).unwrap();
            assert_eq!(report.media_preserved, 0, "{protocol:?}: {body}");
            assert!(report.hits.is_empty(), "{report:?}");
            assert!(String::from_utf8_lossy(&report.body).contains(url));
        }
    }

    /// 相同媒体对象中的额外键仍是业务字段，不加入精确叶 key 的并集。
    #[test]
    fn media_boundary_non_carrier_keys_remain_unknown() {
        const AWS: &str = "AKIArnHTZ1ZDgkxjo4i7";
        let wav = format!(
            "data:audio/wav;base64,{}",
            audio_with_aws_shaped_base64(wav_bytes())
        );
        let png = format!(
            "data:image/png;base64,{}",
            audio_with_aws_shaped_base64(b"\x89PNG\r\n\x1a\n".to_vec())
        );
        for (protocol, kind, carrier, extra, mime, payload) in [
            (
                Protocol::OpenAiChat,
                "input_audio",
                "input_audio",
                "url",
                "audio/wav",
                &wav,
            ),
            (
                Protocol::OpenAiChat,
                "input_audio",
                "input_audio",
                "file_data",
                "audio/wav",
                &wav,
            ),
            (
                Protocol::OpenAiChat,
                "image_url",
                "image_url",
                "data",
                "image/png",
                &png,
            ),
            (
                Protocol::OpenAiChat,
                "file",
                "file",
                "url",
                "image/png",
                &png,
            ),
            (
                Protocol::OpenAiResponses,
                "input_audio",
                "audio_data",
                "url",
                "audio/wav",
                &wav,
            ),
            (
                Protocol::OpenAiResponses,
                "input_audio",
                "audio_data",
                "file_data",
                "audio/wav",
                &wav,
            ),
            (
                Protocol::OpenAiResponses,
                "input_image",
                "image_url",
                "audio_data",
                "image/png",
                &png,
            ),
            (
                Protocol::OpenAiResponses,
                "input_file",
                "file_data",
                "url",
                "image/png",
                &png,
            ),
        ] {
            let part = serde_json::json!({"type":kind,carrier:{extra:payload,"media_type":mime}});
            let body = if protocol == Protocol::OpenAiChat {
                serde_json::json!({"messages":[{"role":"user","content":[part]}]})
            } else {
                serde_json::json!({"input":[part]})
            };
            let report = strict_request(protocol, &body).unwrap();
            assert_eq!(report.media_preserved, 0, "{protocol:?}: {body}");
            assert!(
                !String::from_utf8_lossy(&report.body).contains(AWS),
                "{protocol:?}: {report:?}"
            );
            // Strict 的整段高熵命中可能覆盖内嵌 AWS 片段；锁定载荷确实被
            // 普通扫描并改写，不把检测器的重叠选择绑成媒体路径契约。
            let hit = report
                .hits
                .iter()
                .find(|hit| hit.original.contains(AWS))
                .unwrap();
            assert_eq!(hit.action, HitAction::Tokenized);
            assert_eq!(hit.context.content_kind, ContentKind::Unknown);
        }
    }

    /// 已知声明冲突/结构错误优先 Invalid，未知 format 单独是 Unsupported。
    #[test]
    fn media_boundary_declaration_error_precedence() {
        let payload = b64(&wav_bytes());
        for media_type in [serde_json::json!("audio/mpeg"), serde_json::json!(null)] {
            let body = serde_json::json!({"input":[{"type":"input_audio","media_type":media_type,"format":"ogg","audio_data":{
                "data":payload,"format":"wav","media_type":"audio/wav"
            }}]});
            let err = strict_request(Protocol::OpenAiResponses, &body).unwrap_err();
            assert_eq!(
                err.to_string(),
                "kaya_gateway_invalid_inline_media",
                "{body}"
            );
        }
    }

    /// 单层对象载体仍支持 PNG/PDF/WAV/MP3；非音频业务 format 不作声明。
    #[test]
    fn media_boundary_single_level_media_remains_byte_identical() {
        let fixtures = [
            (
                "input_image",
                "image_url",
                "url",
                "image/png",
                "wav",
                b"\x89PNG\r\n\x1a\n".to_vec(),
            ),
            (
                "input_file",
                "file_data",
                "file_data",
                "application/pdf",
                "mp3",
                pdf_bytes(),
            ),
            (
                "input_audio",
                "audio_data",
                "audio_data",
                "audio/wav",
                "wav",
                wav_bytes(),
            ),
            (
                "input_audio",
                "audio_data",
                "data",
                "audio/mpeg",
                "mp3",
                mp3_bytes(),
            ),
        ];
        let mut output = Vec::new();
        for (kind, carrier, leaf, mime, format, bytes) in fixtures {
            let url = format!("data:{mime};base64,{}", audio_with_aws_shaped_base64(bytes));
            output.push(serde_json::json!({"type":kind,carrier:{leaf:url,"media_type":mime,"format":format}}));
        }
        for item_type in ["function_call_output", "custom_tool_call_output"] {
            let body = serde_json::json!({"input":[{"type":item_type,"output":output}]});
            let report = strict_request(Protocol::OpenAiResponses, &body).unwrap();
            let value: serde_json::Value = serde_json::from_slice(&report.body).unwrap();
            assert_eq!(value["input"][0]["output"], body["input"][0]["output"]);
            assert_eq!(report.media_preserved, 4, "{item_type}: {report:?}");
            assert!(report.hits.is_empty(), "{item_type}: {report:?}");
        }
        // format 缺键但 MIME 有效是已有兼容形态，不能误判为缺少全部声明。
        for (protocol, body) in [
            (
                Protocol::OpenAiChat,
                serde_json::json!({"messages":[{"role":"user","content":[{"type":"input_audio","input_audio":{"data":b64(&wav_bytes()),"media_type":"audio/wav"}}]}]}),
            ),
            (
                Protocol::OpenAiResponses,
                serde_json::json!({"input":[{"type":"input_audio","audio_data":b64(&wav_bytes()),"media_type":"audio/wav"}]}),
            ),
        ] {
            assert_eq!(strict_request(protocol, &body).unwrap().media_preserved, 1);
        }
        let png = format!("data:image/png;base64,{}", png_with_phone_shaped_base64());
        let pdf = format!("data:application/pdf;base64,{}", b64(&pdf_bytes()));
        for (protocol, body) in [
            (
                Protocol::Anthropic,
                serde_json::json!({"messages":[{"role":"user","content":[{"type":"image","source":{"type":"base64","data":png,"media_type":"image/png","format":"wav"}}]}]}),
            ),
            (
                Protocol::Anthropic,
                serde_json::json!({"messages":[{"role":"user","content":[{"type":"document","source":{"type":"base64","data":pdf,"media_type":"application/pdf","format":"mp3"}}]}]}),
            ),
            (
                Protocol::OpenAiChat,
                serde_json::json!({"messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":png,"format":"wav"}}]}]}),
            ),
            (
                Protocol::OpenAiChat,
                serde_json::json!({"messages":[{"role":"user","content":[{"type":"file","file":{"file_data":pdf,"format":"mp3"}}]}]}),
            ),
        ] {
            assert_eq!(
                strict_request(protocol, &body).unwrap().media_preserved,
                1,
                "{body}"
            );
        }
        // 音频声明与 MIME 一样 trim + 大小写归一，但不改写原字段。
        for (format, bytes) in [(" WaV ", wav_bytes()), (" MP3 ", mp3_bytes())] {
            let payload = b64(&bytes);
            for (protocol, body) in [
                (
                    Protocol::OpenAiChat,
                    serde_json::json!({"messages":[{"role":"user","content":[{"type":"input_audio","input_audio":{"data":payload,"format":format}}]}]}),
                ),
                (
                    Protocol::OpenAiResponses,
                    serde_json::json!({"input":[{"type":"input_audio","audio_data":payload,"format":format}]}),
                ),
            ] {
                assert_eq!(
                    strict_request(protocol, &body).unwrap().media_preserved,
                    1,
                    "{body}"
                );
            }
        }
    }

    /// InlineMedia 仅精确字符串叶生效，data/url 下异常对象和数组仍扫描。
    #[test]
    fn media_boundary_nested_values_never_inherit_inline_media() {
        const AWS: &str = "AKIArnHTZ1ZDgkxjo4i7";
        for (kind, carrier, leaf, mime, bytes) in [
            (
                "input_image",
                "image_url",
                "data",
                "image/png",
                b"\x89PNG\r\n\x1a\n".to_vec(),
            ),
            (
                "input_file",
                "file_data",
                "file_data",
                "application/pdf",
                pdf_bytes(),
            ),
            (
                "input_audio",
                "audio_data",
                "audio_data",
                "audio/wav",
                wav_bytes(),
            ),
            (
                "input_audio",
                "audio_data",
                "data",
                "audio/mpeg",
                mp3_bytes(),
            ),
        ] {
            let url = format!("data:{mime};base64,{}", audio_with_aws_shaped_base64(bytes));
            for malformed in [
                serde_json::json!({"customer_blob":url}),
                serde_json::json!([url]),
                serde_json::json!([{"customer_blob":url}]),
                serde_json::json!({"data":url}),
            ] {
                let part =
                    serde_json::json!({"type":kind,carrier:{leaf:malformed,"media_type":mime}});
                let mut cases = vec![
                    (
                        Protocol::OpenAiResponses,
                        serde_json::json!({"input":[part]}),
                    ),
                    (
                        Protocol::OpenAiResponses,
                        serde_json::json!({"input":[{"type":"message","role":"user","content":[part]}]}),
                    ),
                ];
                for item_type in ["function_call_output", "custom_tool_call_output"] {
                    cases.push((
                        Protocol::OpenAiResponses,
                        serde_json::json!({"input":[{"type":item_type,"output":[part]}]}),
                    ));
                }
                let (chat_kind, chat_carrier, chat_leaf) = match kind {
                    "input_image" => ("image_url", "image_url", "url"),
                    "input_file" => ("file", "file", "file_data"),
                    _ => ("input_audio", "input_audio", "data"),
                };
                cases.push((Protocol::OpenAiChat, serde_json::json!({"messages":[{"role":"user","content":[{"type":chat_kind,chat_carrier:{chat_leaf:malformed,"media_type":mime}}]}]})));
                if kind != "input_audio" {
                    let block = if kind == "input_image" {
                        "image"
                    } else {
                        "document"
                    };
                    cases.push((Protocol::Anthropic, serde_json::json!({"messages":[{"role":"user","content":[{"type":block,"source":{"type":"base64","data":malformed,"media_type":mime}}]}]})));
                }
                for (protocol, body) in cases {
                    let report = strict_request(protocol, &body).unwrap();
                    assert_eq!(report.media_preserved, 0, "{protocol:?}: {body}");
                    assert!(
                        !String::from_utf8_lossy(&report.body).contains(AWS),
                        "{protocol:?}: {report:?}"
                    );
                    let hit = report
                        .hits
                        .iter()
                        .find(|hit| hit.original.contains(AWS))
                        .expect("异常子树的载荷必须经过普通扫描");
                    assert_eq!(hit.action, HitAction::Tokenized);
                    assert!(
                        matches!(
                            hit.context.content_kind,
                            ContentKind::Unknown | ContentKind::ToolResult
                        ),
                        "{hit:?}"
                    );
                }
            }
        }
    }

    /// WAV/MP3 只扩到精确 input_audio 载体;既有 file/image/document
    /// 路径不得因为共享 magic 校验而获得新的音频豁免。
    #[test]
    fn audio_is_limited_to_input_audio_carriers() {
        let payload = b64(&wav_bytes());
        let data_url = format!("data:audio/wav;base64,{payload}");
        let cases = [
            (
                Protocol::Anthropic,
                serde_json::json!({"model":"kaya/m_1","messages":[{"role":"user","content":[{
                    "type":"document","source":{"type":"base64","media_type":"audio/wav","data":payload}
                }]}]}),
            ),
            (
                Protocol::OpenAiChat,
                serde_json::json!({"model":"kaya/m_1","messages":[{"role":"user","content":[{
                    "type":"file","file":{"file_data":data_url,"filename":"a.wav"}
                }]}]}),
            ),
            (
                Protocol::OpenAiChat,
                serde_json::json!({"model":"kaya/m_1","messages":[{"role":"user","content":[{
                    "type":"image_url","image_url":{"url":data_url}
                }]}]}),
            ),
            (
                Protocol::OpenAiResponses,
                serde_json::json!({"model":"kaya/m_1","input":[{"type":"message","role":"user","content":[{
                    "type":"input_file","file_data":data_url,"filename":"a.wav"
                }]}]}),
            ),
            (
                Protocol::OpenAiResponses,
                serde_json::json!({"model":"kaya/m_1","input":[{"type":"message","role":"user","content":[{
                    "type":"input_image","image_url":data_url
                }]}]}),
            ),
        ];
        for (protocol, body) in cases {
            let mut t = Tokenizer::new([3u8; 32], vec![]);
            let err = before_request(
                body.to_string().as_bytes(),
                &mut t,
                ScrubLevel::Strict,
                "m",
                protocol,
            )
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                "kaya_gateway_unsupported_inline_media",
                "{body}"
            );
        }
    }

    /// Anthropic 文档块:PDF 声明与 magic 一致 → Preserve。
    #[test]
    fn anthropic_pdf_document_preserved() {
        let payload = b64(&pdf_bytes());
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[{{"type":"document","source":{{"type":"base64","media_type":"application/pdf","data":"{payload}"}}}}]}}]}}"#
        );
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let BeforeRequestReport {
            body: out, hits, ..
        } = before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::Anthropic,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            v["messages"][0]["content"][0]["source"]["data"]
                .as_str()
                .unwrap(),
            payload
        );
        assert!(hits.is_empty(), "{hits:?}");
    }

    /// 伪装 PNG(声明 image/png,base64 解码后是 UTF-8 文本)→ 固定哨兵
    /// `kaya_gateway_invalid_inline_media`,请求被拒(不是改写 base64)。
    #[test]
    fn disguised_png_with_text_payload_rejected() {
        let text_payload = b64("hello, definitely not a png".as_bytes());
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[{{"type":"image_url","image_url":{{"url":"data:image/png;base64,{text_payload}"}}}}]}}]}}"#
        );
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let err = before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "kaya_gateway_invalid_inline_media");
    }

    /// 错误 MIME(声明 image/png 实际是 PDF)→ Invalid。
    #[test]
    fn wrong_mime_rejected() {
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[{{"type":"image","source":{{"type":"base64","media_type":"image/png","data":"{}"}}}}]}}]}}"#,
            b64(&pdf_bytes())
        );
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let err = before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::Anthropic,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "kaya_gateway_invalid_inline_media");
    }

    /// `input_audio` 缺声明仍 Unsupported;声明 mp3 但 magic 不符则
    /// Invalid,不得因支持 WAV/MP3 而退化成 Preserve。
    #[test]
    fn input_audio_is_not_silently_preserved() {
        let audio = b64(&[7u8; 300]);
        for (format, expected) in [
            (None, "kaya_gateway_unsupported_inline_media"),
            (Some("mp3"), "kaya_gateway_invalid_inline_media"),
            (Some("ogg"), "kaya_gateway_unsupported_inline_media"),
        ] {
            let mut input_audio = serde_json::json!({"data":audio});
            if let Some(format) = format {
                input_audio["format"] = serde_json::json!(format);
            }
            let body = serde_json::json!({"model":"kaya/m_1","messages":[{
                "role":"user","content":[{"type":"input_audio","input_audio":input_audio}]
            }]});
            let mut t = Tokenizer::new([3u8; 32], vec![]);
            let err = before_request(
                body.to_string().as_bytes(),
                &mut t,
                ScrubLevel::Balanced,
                "m",
                Protocol::OpenAiChat,
            )
            .unwrap_err();
            assert_eq!(err.to_string(), expected, "format={format:?}");
        }
    }

    /// 生产路径:Chat `input_audio` 声明 mp3 但载荷只是 `ID3` + 任意文本
    /// → 固定哨兵 `kaya_gateway_invalid_inline_media`(不是 Preserve,
    /// 也不退化成对 base64 字符流做片段替换)。
    #[test]
    fn chat_input_audio_id3_prefix_with_text_is_rejected() {
        let mut bytes = id3v2_header(4, 0x00, 0);
        bytes.extend_from_slice(b"secret 13800138000 sk-live-not-a-real-mp3");
        let body = serde_json::json!({"model":"kaya/m_1","messages":[{
            "role":"user","content":[{"type":"input_audio","input_audio":{
                "data":b64(&bytes),"format":"mp3"
            }}]
        }]});
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let err = before_request(
            body.to_string().as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "kaya_gateway_invalid_inline_media");
    }

    /// 普通 `data` / `file` / `url` 字段(非精确媒体路径)不再享受任何
    /// 通用豁免:base64 形态的长串照常过文本规则。
    #[test]
    fn plain_carrier_key_fields_get_no_exemption() {
        // 顶层 `data` 键 + ≥64 字符 base64 形态 + 手机号片段 —— 旧实现按
        // 通用键名整体豁免;现在必须按普通文本处理(手机号被令牌化)。
        let value = format!("{PHONE11}{}", "a".repeat(80));
        let body = format!(r#"{{"model":"kaya/m_1","data":"{value}"}}"#);
        let (v, hits) = run_chat(&body);
        let actual = v["data"].as_str().unwrap();
        assert!(
            !actual.contains(PHONE11),
            "普通 data 字段不得豁免,手机号必须令牌化: {actual}"
        );
        assert!(
            hits.iter()
                .any(|h| h.category == "phone-cn" && h.action == HitAction::Tokenized),
            "{hits:?}"
        );
    }

    /// 精确媒体路径上的**非媒体形态**值(https URL / Anthropic 文本文档
    /// 原文):不享受媒体豁免,按 Prose 语境走普通文本规则。
    #[test]
    fn non_media_value_in_media_field_uses_text_rules() {
        // Chat image_url 的远程 URL 形态:合法 wire,不应 400;URL 里的
        // 手机号片段按文本规则令牌化。
        let url = format!("https://example.com/x.png?sig={PHONE11}");
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[{{"type":"image_url","image_url":{{"url":"{url}"}}}}]}}]}}"#
        );
        let (v, hits) = run_chat(&body);
        let actual = v["messages"][0]["content"][0]["image_url"]["url"]
            .as_str()
            .unwrap();
        assert!(!actual.contains(PHONE11), "远程 URL 走文本规则: {actual}");
        assert!(hits.iter().any(|h| h.category == "phone-cn"), "{hits:?}");
        // Anthropic text 文档:source.data 是原文(非 base64),按 Prose 扫描。
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[{{"type":"document","source":{{"type":"text","media_type":"text/plain","data":"手机 {PHONE11}"}}}}]}}]}}"#
        );
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let BeforeRequestReport {
            body: out, hits, ..
        } = before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::Anthropic,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        let data = v["messages"][0]["content"][0]["source"]["data"]
            .as_str()
            .unwrap();
        assert!(
            !data.contains(PHONE11),
            "文本文档原文必须过文本规则: {data}"
        );
        let hit = hits
            .iter()
            .find(|h| h.category == "phone-cn")
            .expect("应记 phone-cn 命中");
        assert_eq!(hit.context.content_kind, ContentKind::Prose);
        assert_eq!(hit.action, HitAction::Tokenized);
    }

    /// UTF-8 文本载体:解码文本过动作矩阵,命中后按原编码形态重建,
    /// 载体仍是合法 base64 data URL。
    #[test]
    fn text_carrier_tokenizes_decoded_text_and_rebuilds() {
        let inner = format!("联系手机 {PHONE11} 谢谢");
        let url = format!("data:text/plain;base64,{}", b64(inner.as_bytes()));
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[{{"type":"file","file":{{"file_data":"{url}","filename":"a.txt"}}}}]}}]}}"#
        );
        let (v, hits) = run_chat(&body);
        let rebuilt = v["messages"][0]["content"][0]["file"]["file_data"]
            .as_str()
            .unwrap();
        assert!(
            rebuilt.starts_with("data:text/plain;base64,"),
            "载体前缀必须保留: {rebuilt}"
        );
        let payload = rebuilt.strip_prefix("data:text/plain;base64,").unwrap();
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(payload)
            .expect("重建后仍是合法 base64");
        let decoded_text = String::from_utf8(decoded).expect("重建后仍是合法 UTF-8");
        assert!(
            !decoded_text.contains(PHONE11),
            "解码文本里的手机号必须被令牌化: {decoded_text}"
        );
        assert!(
            hits.iter()
                .any(|h| h.category == "phone-cn" && h.action == HitAction::Tokenized),
            "{hits:?}"
        );
    }

    /// 文本载体无命中时保留原始 base64(逐字节不变,不重编码)。
    #[test]
    fn text_carrier_without_hits_keeps_original_base64() {
        let inner = "hello world 你好";
        let url = format!("data:text/plain;base64,{}", b64(inner.as_bytes()));
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[{{"type":"file","file":{{"file_data":"{url}","filename":"a.txt"}}}}]}}]}}"#
        );
        let (v, hits) = run_chat(&body);
        assert_eq!(
            v["messages"][0]["content"][0]["file"]["file_data"]
                .as_str()
                .unwrap(),
            url,
            "无命中时原始 base64 逐字节保留"
        );
        assert!(hits.is_empty(), "{hits:?}");
    }

    /// 首个错误即止(真短路):第一条消息冲突后,后续字符串不再过令牌化
    /// —— 不改写,也不产生 vault 注册等副作用(整请求已被拒)。
    #[test]
    fn first_error_short_circuits_without_later_side_effects() {
        let truth1 = "user-Xph9oXrY@realmail.net";
        let mut probe = Tokenizer::new([3u8; 32], vec![]);
        let (auto_token, _) = probe.tokenize(truth1, ScrubLevel::Balanced).unwrap();
        // 用户目标 token 与 truth1 的自动令牌同形 → 运行期冲突。
        let mut t = Tokenizer::new([3u8; 32], vec![("alpha".into(), auto_token)]);
        t.tokenize("alpha", ScrubLevel::Balanced).unwrap();
        let second = "user-KUnkRBZC@realmail.net";
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":"{truth1}"}},{{"role":"user","content":"{second}"}}]}}"#
        );
        let err = before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::OpenAiChat,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "kaya_gateway_token_conflict");
        // 短路:第二条消息的 email 不得进 vault(无额外副作用)。
        let entries = t.restore_entries().unwrap();
        assert!(
            !entries
                .iter()
                .any(|(token, truth)| token == second || truth == second),
            "首个错误后后续字符串不得再注册 vault: {entries:?}"
        );
    }

    // ── fix round 1(2026-10-26 review)────────────────────────────────────

    /// Anthropic `source.type:"text"` 的 `data` 是**文本原文**,不是 base64:
    /// SHA-256 hex(64 字符全 base64 alphabet,带兄弟 `media_type` 时 ≥16
    /// 即候选)不得被当成媒体载荷误判拒绝;同时真实 secret 仍按文本规则
    /// 令牌化(分流不放空检测)。
    #[test]
    fn anthropic_text_document_hex_token_is_not_treated_as_base64() {
        // 64 位 sha256 hex:全 base64 alphabet,解码后不是合法 UTF-8 ——
        // 修复前走 InlineMedia 精确校验 → Invalid → 400 误拒。
        let hex = "3a6eb0790f39ac87c94f3856b2dd2c5d110e6811602261a9a923d3bb50adc8b7";
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[{{"type":"document","source":{{"type":"text","media_type":"text/plain","data":"{hex}"}}}}]}}]}}"#
        );
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let BeforeRequestReport {
            body: out,
            hits: _hits,
            ..
        } = before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::Anthropic,
        )
        .expect("text 文档原文不得被误判成 base64 媒体而拒绝");
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            v["messages"][0]["content"][0]["source"]["data"]
                .as_str()
                .unwrap(),
            hex,
            "text 文档原文必须逐字节不变(Balanced 高熵只 Warned 不改写)"
        );
        // 对照:同一字段里的真实 secret 仍按文本规则令牌化。
        let secret = "sk-Ppj7VeX7aGRR8hF4";
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[{{"type":"document","source":{{"type":"text","media_type":"text/plain","data":"key {secret}"}}}}]}}]}}"#
        );
        let mut t = Tokenizer::new([3u8; 32], vec![]);
        let BeforeRequestReport {
            body: out, hits, ..
        } = before_request(
            body.as_bytes(),
            &mut t,
            ScrubLevel::Balanced,
            "m",
            Protocol::Anthropic,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        let data = v["messages"][0]["content"][0]["source"]["data"]
            .as_str()
            .unwrap();
        assert!(
            !data.contains(secret),
            "text 文档里的 secret 必须被令牌化: {data}"
        );
        assert!(
            hits.iter()
                .any(|h| h.category == "deepseek-key" && h.action == HitAction::Tokenized),
            "{hits:?}"
        );
    }

    /// data URL 的 scheme(`data:`)与 `;base64,` 标记按 RFC 2397 **大小写
    /// 不敏感**:变体同样被识别为媒体候选;原前缀(含原大小写)在重建时
    /// 逐字节保留;无 base64 标记的大写形态走 Invalid,不退化成普通文本。
    #[test]
    fn inspect_accepts_case_insensitive_data_url_markers() {
        let png = b64(b"\x89PNG\r\n\x1a\npng-body");
        for url in [
            format!("DATA:image/png;base64,{png}"),
            format!("data:image/png;BASE64,{png}"),
            format!("Data:image/png;Base64,{png}"),
        ] {
            assert_eq!(
                inspect_inline_media(&media_ctx(None), &url),
                Ok(MediaInspection::Preserve),
                "{url} 大小写变体应被识别并 Preserve"
            );
        }
        // 文本载体:解码且前缀保留原大小写。
        let payload = b64("hello".as_bytes());
        let url = format!("DATA:text/plain;BASE64,{payload}");
        match inspect_inline_media(&media_ctx(None), &url) {
            Ok(MediaInspection::DecodedText {
                text,
                data_url_prefix,
                ..
            }) => {
                assert_eq!(text, "hello");
                assert_eq!(
                    data_url_prefix, "DATA:text/plain;BASE64,",
                    "前缀必须保留原大小写形态"
                );
            }
            other => panic!("大写文本载体应 DecodedText: {other:?}"),
        }
        // 无 `;base64,` 标记的大写 data URL:Invalid(fail-closed),
        // 不得退化成普通文本令牌化。
        assert_eq!(
            inspect_inline_media(&media_ctx(None), "DATA:text/plain,hello"),
            Err(MediaError::Invalid)
        );
    }

    /// 生产路径:大写 data URL(`DATA:…;BASE64,`)里的真实 PNG 逐字节不变,
    /// 且不被文本规则扫(候选判定同样大小写不敏感)。
    #[test]
    fn chat_uppercase_data_url_byte_identical() {
        let payload = png_with_phone_shaped_base64();
        let original = format!("DATA:image/png;BASE64,{payload}");
        let body = format!(
            r#"{{"model":"kaya/m_1","messages":[{{"role":"user","content":[{{"type":"image_url","image_url":{{"url":"{original}"}}}}]}}]}}"#
        );
        let (v, hits) = run_chat(&body);
        assert_eq!(
            v["messages"][0]["content"][0]["image_url"]["url"]
                .as_str()
                .unwrap(),
            original,
            "大写 data URL 媒体必须逐字节不变"
        );
        assert!(hits.is_empty(), "媒体载荷不得产生文本命中: {hits:?}");
    }
}
