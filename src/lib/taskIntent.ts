// 任务清单 chat 意图识别。纯函数，无副作用。

export type TaskRef =
  | { by: "index"; index: number }
  | { by: "title"; title: string };

export type TaskIntent =
  | { kind: "extract"; source: string }
  | { kind: "list" }
  | { kind: "add"; title: string }
  | { kind: "update"; ref: TaskRef; newTitle: string }
  | { kind: "delete"; ref: TaskRef }
  | { kind: "clear" }
  | { kind: "none" };

const EXTRACT_RE = /提炼任务|提取任务|extract\s+tasks?/i;
// 待办 同义词只收「明确指清单」的说法:待办清单/待办列表/待办事项/
// 哪些(什么)待办/看看待办。「任务」侧只加 任务清单 —— 泛化的
// 「这个任务怎么做」不含这些词,不会被吞成 list。
const LIST_RE =
  /查看任务|任务列表|任务清单|我的任务|待办清单|待办列表|待办事项|我的待办|哪些待办|什么待办|看{1,2}(?:一?下)?待办|list\s+tasks?/i;
// LIST_RE 未锚定,「任务清单怎么用?」「我在问题中提到了任务清单」这类
// 提问/陈述也会命中 list,把消息吞成「展示清单」。黑名单(枚举疑问词)
// 列不全 —— 陈述句没有疑问词照样被吞。改用白名单:命中后检查触发词之外
// 的剩余文本,只允许是「查清单」的填充词(帮我/看看/有什么/一下…);
// 出现任何其它实义词(怎么/提到/功能/截图…)说明是在谈论清单本身,
// 交给 kaya 回答,不吞成 list。
const LIST_FILLER_RE =
  /^(?:帮我|请|麻烦|看看|看一看|看一下|看下|瞧瞧|查看|看|一下|现在|目前|今天|里面|里|中|有|没有|没什么|什么|哪些|哪|啥|所有|全部|都|还|也|就|想要|想|我的|我|给|把|了|呢|吧|啊|呀|嘛|哦|哈|my|all|the|\s|[？?。！!~～,，、；;：:])*$/i;
// LIST_RE 全局变体:触发词可重叠(「我的任务」⊂「我的任务清单」),要消费
// 全部触发词必须全局扫描(见 detectTaskIntent 的 LIST 分支注释)。
const LIST_RE_G = new RegExp(LIST_RE.source, LIST_RE.flags + "g");
const ADD_RE =
  // 2026-10-04 扩宽(任务清单受控写配套):动词扩展 + 量词 + 倒装 +
  // 「记到/加到/放到 + 目标 + 冒号」+ en 的 todo/create 形态。
  // 全部句首锚定,UPDATE/DELETE/CLEAR/LIST 优先级不变。
  // 分支 1:动词(创建|新建|添加|新增|记录)+ 可选量词 + 任务/待办 + 内容。
  // en 分支 tasks?/todos? 带词尾 s(2026-10-05 评审 M1):否则
  // 「add tasks: X」的复数 s 会被吞进 title。
  /^(?:创建|新建|添加|新增|记录)(?:一)?(?:个|条|项)?(?:任务|待办)(?:事项|清单|列表)?\s*[:：]?\s*(.+)$|^add\s+tasks?\s*[:：]?\s*(.+)$/i;
// 分支 2(2026-10-04):「做/建/列 + 个 + 待办/任务 + 清单/列表」带内容。
const ADD_LIST_RE = /^(?:做|建|列)个(?:待办|任务)(?:清单|列表)\s*[:：]?\s*(.+)$/;
// 分支 3(2026-10-04):倒装「把 X 记到/加到/放到 待办(清单)里」。
// 目标后缀(清单/列表/list)允许前导空白(「记到 todo list」)。
const ADD_INVERTED_RE =
  /^把\s*(.+?)\s*(?:记|加|放)到\s*(?:待办|任务|to[\s-]?do)(?:\s*(?:事项|清单|列表|list))?\s*(?:吧|呀|啊|里|中|里面)?\s*$/i;
// 分支 4(2026-10-04):「记到/加到/放到 + 目标 + 冒号 + 内容」。
const ADD_TO_RE =
  /^(?:记|加|放)到\s*(?:待办|任务|to[\s-]?do)(?:清单|列表)?\s*[:：]\s*(.+)$/i;
// 分支 5(2026-10-04):en 扩展(create + todo;原 add task 保留在 ADD_RE)。
const ADD_EN_RE = /^(?:add|create)\s+(?:a\s+)?(?:tasks?|todos?)\s*[:：]?\s*(.+)$/i;
// 代词守卫(2026-10-04):capture 出的 title 是回指代词时返回 none ——
// 「把这个记到待办」的内容在上下文里,本地门猜不到,放行进 LLM
// (task_list 的 action=create 能结合上下文处理)。
const PRONOUN_TITLES = new Set([
  "这个",
  "这条",
  "这件事",
  "这事",
  "那个",
  "那条",
  "它",
  "this",
  "that",
  "this one",
]);
function isPronounTitle(title: string): boolean {
  return PRONOUN_TITLES.has(title.trim().toLowerCase());
}
const UPDATE_RE =
  /^(?:修改|改)(?:任务|待办)(?:事项|清单|列表)?\s*(.+?)\s*(?:为|改成|->|→)\s*(.+)$|^update\s+task\s*(.+?)\s*(?:to|->|→)\s*(.+)$/i;
const DELETE_RE =
  /^(?:删除|删掉)(?:任务|待办)(?:事项|清单|列表)?\s*(.+)$|^delete\s+tasks?(?=\s|$)\s*(.+)$/i;
// 清空整个清单。必须先于 DELETE_RE:否则「删除任务清单」的「清单」
// 会被 DELETE_RE 当成待删任务的标题(解析成 title="清单",找不到目标,
// 回复 notFound,清单原封不动)。「删除任务清单 X」因末尾还有内容,
// 不匹配 CLEAR_RE,仍落到 DELETE_RE 按标题删单项。
// 注意:只有 清空/clear 可裸用;删除/删掉/移除/delete/remove 必须带
// 限定词(清单/列表/全部/所有),否则「删除任务」这类还没说完目标的
// 半截指令会被误判成全清单清空 —— 那是不可逆的批量删除。
const CLEAR_RE =
  /^清空\s*(?:全部|所有)?\s*(?:任务|待办)(?:\s*事项)?(?:\s*清单|\s*列表)?\s*(?:任务|待办)?\s*(?:全部|所有)?$|^(?:删除|删掉|移除)\s*(?:(?:全部|所有)\s*(?:任务|待办)(?:\s*事项)?(?:\s*清单|\s*列表)?\s*(?:任务|待办)?\s*(?:全部|所有)?|(?:任务|待办)(?:\s*事项)?(?:\s*清单|\s*列表)(?:\s*(?:任务|待办))?\s*(?:全部|所有)?|(?:任务|待办)\s*(?:全部|所有)|(?:任务|待办)\s*事项(?:\s*全部|所有)?)$|^(?:把\s*)?(?:任务|待办)(?:\s*事项)?(?:\s*清单|\s*列表)?\s*(?:全部|所有)?\s*清空$|^(?:把\s*)?(?:任务|待办)(?:\s*事项)?(?:(?:\s*清单|\s*列表)\s*(?:全部|所有)?|\s*(?:全部|所有))\s*(?:删除|删掉|移除掉?)$|^(?:全部|所有)\s*(?:清空|删除|删掉|移除)$|^(?:清空|删除|删掉|移除)\s*(?:全部|所有)$|^clear(?:\s+all)?\s+tasks?$|^(?:delete|remove)\s+all\s+tasks?$/i;

function parseRef(raw: string): TaskRef | null {
  const s = raw.trim();
  if (!s) return null;
  const indexMatch = /^(?:第\s*)?(\d+)(?:\s*个)?$/.exec(s) || /^任务\s*(\d+)$/.exec(s);
  if (indexMatch) {
    return { by: "index", index: parseInt(indexMatch[1]!, 10) };
  }
  return { by: "title", title: s };
}

function firstCapture(m: RegExpExecArray): string {
  for (let i = 1; i < m.length; i++) {
    if (m[i] !== undefined) return m[i]!.trim();
  }
  return "";
}

export function detectTaskIntent(text: string): TaskIntent {
  const t = text.trim();
  if (!t) return { kind: "none" };

  // extract 优先：触发词出现即视为提炼，source 为去掉触发词后的剩余文本，
  // 并剥掉紧跟触发词的冒号/逗号等分隔符。
  const extractIdx = t.search(EXTRACT_RE);
  if (extractIdx !== -1) {
    const matched = t.match(EXTRACT_RE)![0];
    const source = (t.slice(0, extractIdx) + " " + t.slice(extractIdx + matched.length))
      .trim()
      .replace(/^[:：,，\s]+/, "");
    return { kind: "extract", source: source || t };
  }

  // 清空整个清单:先于变更意图检查,避免「删除任务清单」被当成删单项。
  if (CLEAR_RE.test(t)) return { kind: "clear" };

  // 变更意图(锚定开头、更具体)先于 LIST 检查:LIST_RE 未锚定,
  // 「添加待办事项 买牛奶」里的「待办事项」若先命中 list 会静默吞掉
  // add/update/delete(code-review round 发现)。
  let m = UPDATE_RE.exec(t);
  if (m) {
    const parts = m.filter((_, i) => i > 0 && m![i] !== undefined);
    // 中文分支: ref, newTitle;英文分支: ref, newTitle —— 统一取前两个非空 capture
    const ref = parseRef(parts[0] ?? "");
    const newTitle = (parts[1] ?? "").trim();
    if (ref && newTitle) return { kind: "update", ref, newTitle };
  }

  m = DELETE_RE.exec(t);
  if (m) {
    const ref = parseRef(firstCapture(m));
    if (ref) return { kind: "delete", ref };
  }

  // add 五分支按序尝试(全部句首锚定);代词守卫对任一分支的 capture
  // 生效:回指代词猜不出内容,放行进 LLM(create action 处理)。
  m = ADD_RE.exec(t) ?? ADD_LIST_RE.exec(t) ?? ADD_INVERTED_RE.exec(t) ?? ADD_TO_RE.exec(t) ?? ADD_EN_RE.exec(t);
  if (m) {
    const title = firstCapture(m);
    if (title && !isPronounTitle(title)) return { kind: "add", title };
    if (title && isPronounTitle(title)) return { kind: "none" };
  }

  // 触发词之外的剩余文本必须是「查清单」填充词(或为空)才命中 list。
  // 「任务清单」/「帮我看看任务清单」剩余为空或全是填充词;带实义词的
  // 提问/陈述(「怎么用」「提到了」)落回 none,交给 kaya 回答。
  //
  // code-review round 修复(复合短语误判):LIST_RE 交替项互相重叠
  // (「我的任务」⊂「我的任务清单」、「哪些待办」⊂「哪些待办事项」),
  // exec 只取第一个匹配,剩余文本里的 清单/事项 后缀不在填充词白名单 ——
  // 「我的任务清单」「查看任务清单」「哪些待办事项」这类极自然的查清单
  // 说法被误判 none,改走 LLM 不再内嵌渲染清单。修法:循环消费**全部**
  // 触发词(触发词改写字符串后重置 lastIndex 重新扫描),并把紧跟触发词
  // 的复合后缀(清单/列表/事项)一并剔除,再校验剩余文本。
  let listRest = t;
  let listHit = false;
  LIST_RE_G.lastIndex = 0;
  let listM: RegExpExecArray | null;
  while ((listM = LIST_RE_G.exec(listRest))) {
    listHit = true;
    const after = listRest.slice(listM.index + listM[0].length);
    const suffixM = /^(?:清单|列表|事项)/.exec(after);
    const consumed = listM[0] + (suffixM ? suffixM[0] : "");
    listRest =
      listRest.slice(0, listM.index) + " " + listRest.slice(listM.index + consumed.length);
    LIST_RE_G.lastIndex = 0; // 已改写字符串,重置扫描起点
  }
  if (listHit && LIST_FILLER_RE.test(listRest.trim())) return { kind: "list" };

  return { kind: "none" };
}
