// 流式 markdown 的稳定前缀分块。
//
// 背景:Rust 端把 LLM text_delta 按 50ms 批量上抛
// (crates/kaya-core/src/llm/events.rs),流式期间 store 以 ~20Hz 触发
// MessageItem 重渲染。如果整条 message 的 content 每次 delta 都完整跑一遍
// unified/remark pipeline,单 turn 的解析成本是 O(n²)(30KB 的回答在收尾
// 阶段每 50ms 重解析 30KB)。
//
// 修法:把 content 按"空行边界"切成块。流式追加只会让 *最后一个* 块继续
// 增长,前面的块(sealed / stable prefix)内容不再变化 —— MessageItem 用
// memo 把这些块的 <ReactMarkdown> 封住,delta 到达时只有尾部块重解析,
// 单 turn 总解析量降到 ~O(n)。
//
// 分块的关键约束是 **fence 安全**:空行可能出现在未闭合的 ``` 代码围栏
// 内部(LLM 常在代码里输出空行),naive 的空行切分会把一个 code block 劈成
// 两半。所以扫描时跟踪围栏状态,围栏未闭合期间不封任何块。
//
// 边界的前缀稳定性:content 只追加、不修改;空行边界一旦产生,位置不会因
// 后续追加而移动(围栏期间被抑制的边界,会在围栏闭合后作为 *一个更大的
// 块* 被封存,不影响更早已封存的块)。因此 sealed 块数组只会向后追加,
// 可以用数组下标做 React key。
//
// 已知的取舍(可接受):逐块独立解析与整文档解析在少数结构上不完全等价 ——
// 跨空行的松散列表会拆成两个 <ul>、link reference definition 若与被引用的
// 文本分属两块会失效。heading / table / tight list / fenced code / 链接等
// 常见内容与整文档解析逐字节一致(由 MessageItem.streaming-blocks 测试锁)。

// CommonMark 围栏标记:行首 ≤3 空格后跟 ≥3 个 ` 或 ~。
const FENCE_RE = /^ {0,3}(`{3,}|~{3,})/;

/**
 * 把 markdown content 切成块:除最后一块外都是以空行结尾的 sealed 块,
 * 最后一块是仍在增长的 in-progress 尾部(可能为空字符串,此时不返回)。
 *
 * 返回的块按顺序拼接在渲染上等价于原 content(块内文本逐字节保留;
 * 只有连续空行会被折叠进前一块或丢弃,markdown 语义不变)。
 */
export function splitMarkdownBlocks(content: string): string[] {
  const blocks: string[] = [];
  // 围栏状态:fenceChar === "" 表示不在围栏内。
  let fenceChar = "";
  let fenceLen = 0;
  let blockStart = 0;
  let lineStart = 0;
  const n = content.length;

  while (lineStart < n) {
    let nl = content.indexOf("\n", lineStart);
    if (nl < 0) nl = n;
    const line = content.slice(lineStart, nl);
    // 行尾(含 \n)之后的位置,作为封块/跳过的终点。
    const lineEnd = nl < n ? nl + 1 : n;

    const m = FENCE_RE.exec(line);
    if (m) {
      const marker = m[1];
      if (fenceChar === "") {
        fenceChar = marker[0];
        fenceLen = marker.length;
      } else if (
        marker[0] === fenceChar &&
        marker.length >= fenceLen &&
        // CommonMark:闭合围栏行不允许带 info string —— 围栏内出现的
        // ```js 是字面文本,不该把围栏提前关掉。
        line.slice(m[0].length).trim() === ""
      ) {
        fenceChar = "";
        fenceLen = 0;
      }
    } else if (fenceChar === "" && line.trim() === "") {
      // 围栏外的空行 = 块边界。把空行并入前一块封存;块内容全空白时
      // (连续空行)直接跳过,不产生空块。
      if (content.slice(blockStart, lineStart).trim() !== "") {
        blocks.push(content.slice(blockStart, lineEnd));
      }
      blockStart = lineEnd;
    }
    lineStart = lineEnd;
  }

  const tail = content.slice(blockStart);
  if (tail) blocks.push(tail);
  return blocks;
}
