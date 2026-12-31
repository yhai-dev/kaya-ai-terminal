import { describe, expect, it } from "vitest";
import { detectTaskIntent } from "../taskIntent";

describe("detectTaskIntent", () => {
  it("extract: 提炼任务 strips trigger and keeps source", () => {
    expect(detectTaskIntent("提炼任务：下周写周报，联系法务")).toEqual({
      kind: "extract",
      source: "下周写周报，联系法务",
    });
  });

  it("extract: empty source falls back to whole text", () => {
    expect(detectTaskIntent("提炼任务")).toEqual({ kind: "extract", source: "提炼任务" });
  });

  it("list", () => {
    expect(detectTaskIntent("查看任务")).toEqual({ kind: "list" });
    expect(detectTaskIntent("任务列表")).toEqual({ kind: "list" });
  });

  it("list: 待办 自然说法", () => {
    expect(detectTaskIntent("看一下现在有哪些待办")).toEqual({ kind: "list" });
    expect(detectTaskIntent("看看待办")).toEqual({ kind: "list" });
    expect(detectTaskIntent("看一下待办")).toEqual({ kind: "list" });
    expect(detectTaskIntent("待办清单")).toEqual({ kind: "list" });
    expect(detectTaskIntent("任务清单")).toEqual({ kind: "list" });
    expect(detectTaskIntent("我的待办")).toEqual({ kind: "list" });
    expect(detectTaskIntent("现在有什么待办")).toEqual({ kind: "list" });
  });

  it("list: 复合触发短语(触发词带 清单/事项 后缀 + 触发词重叠)", () => {
    // code-review round 回归:触发词互相重叠(「我的任务」⊂「我的任务清单」、
    // 「哪些待办」⊂「哪些待办事项」),exec 只取第一个匹配时这些自然查清单
    // 说法被误判 none。
    expect(detectTaskIntent("我的任务清单")).toEqual({ kind: "list" });
    expect(detectTaskIntent("查看任务清单")).toEqual({ kind: "list" });
    expect(detectTaskIntent("我的待办清单")).toEqual({ kind: "list" });
    expect(detectTaskIntent("哪些待办事项")).toEqual({ kind: "list" });
    expect(detectTaskIntent("现在有哪些待办事项")).toEqual({ kind: "list" });
    expect(detectTaskIntent("看看我的任务清单")).toEqual({ kind: "list" });
    expect(detectTaskIntent("查看我的任务清单")).toEqual({ kind: "list" });
    // 复合后缀但正文仍带实义词 → 仍是提问,不吞
    expect(detectTaskIntent("查看任务清单的用途")).toEqual({ kind: "none" });
    expect(detectTaskIntent("如何查看任务清单")).toEqual({ kind: "none" });
  });

  it("add", () => {
    expect(detectTaskIntent("添加任务 写周报")).toEqual({ kind: "add", title: "写周报" });
    expect(detectTaskIntent("新增任务：写周报")).toEqual({ kind: "add", title: "写周报" });
  });

  it("add: 待办 同义词", () => {
    expect(detectTaskIntent("添加待办 买牛奶")).toEqual({ kind: "add", title: "买牛奶" });
    expect(detectTaskIntent("新增待办：写周报")).toEqual({ kind: "add", title: "写周报" });
  });

  // 2026-10-04 受控写配套:ADD 门扩宽(动词/量词/倒装/记到/en todo+create)。
  it("add: 动词扩展(创建/新建/记录)+ 可选量词", () => {
    expect(detectTaskIntent("创建待办:买牛奶")).toEqual({ kind: "add", title: "买牛奶" });
    expect(detectTaskIntent("新建任务 写周报")).toEqual({ kind: "add", title: "写周报" });
    expect(detectTaskIntent("记录待办:回邮件")).toEqual({ kind: "add", title: "回邮件" });
    expect(detectTaskIntent("添加一个任务：发版")).toEqual({ kind: "add", title: "发版" });
    expect(detectTaskIntent("新增一条待办 买菜")).toEqual({ kind: "add", title: "买菜" });
  });

  it("add: 「做/建/列 + 个 + 待办/任务 + 清单/列表」带内容", () => {
    expect(detectTaskIntent("做个待办清单:发版")).toEqual({ kind: "add", title: "发版" });
    expect(detectTaskIntent("建个任务列表：写周报")).toEqual({ kind: "add", title: "写周报" });
    expect(detectTaskIntent("列个待办清单 买牛奶")).toEqual({ kind: "add", title: "买牛奶" });
  });

  it("add: 倒装「把 X 记到/加到/放到 待办(清单)」", () => {
    expect(detectTaskIntent("把买牛奶记到待办")).toEqual({ kind: "add", title: "买牛奶" });
    expect(detectTaskIntent("把写周报加到待办清单里")).toEqual({ kind: "add", title: "写周报" });
    expect(detectTaskIntent("把回邮件放到任务列表")).toEqual({ kind: "add", title: "回邮件" });
    expect(detectTaskIntent("把买牛奶记到 todo list")).toEqual({ kind: "add", title: "买牛奶" });
    expect(detectTaskIntent("把发版记到待办吧")).toEqual({ kind: "add", title: "发版" });
  });

  it("add: 「记到/加到/放到 + 目标 + 冒号 + 内容」", () => {
    expect(detectTaskIntent("记到待办:买牛奶")).toEqual({ kind: "add", title: "买牛奶" });
    expect(detectTaskIntent("加到任务清单：写周报")).toEqual({ kind: "add", title: "写周报" });
    expect(detectTaskIntent("放到 to-do: 回邮件")).toEqual({ kind: "add", title: "回邮件" });
  });

  it("add: en 扩展(todo / create / 冠词)", () => {
    expect(detectTaskIntent("add todo buy milk")).toEqual({ kind: "add", title: "buy milk" });
    expect(detectTaskIntent("add a task write report")).toEqual({ kind: "add", title: "write report" });
    expect(detectTaskIntent("create task 发版")).toEqual({ kind: "add", title: "发版" });
    expect(detectTaskIntent("create todo: buy milk")).toEqual({ kind: "add", title: "buy milk" });
  });

  it("add: en 复数形态不带残 s(2026-10-05 评审 M1)", () => {
    // 「add tasks: X」的复数 s 曾被吞进 title("s: X")——tasks?/todos? 锁定。
    expect(detectTaskIntent("add tasks: buy milk")).toEqual({ kind: "add", title: "buy milk" });
    expect(detectTaskIntent("create tasks: buy milk")).toEqual({ kind: "add", title: "buy milk" });
    expect(detectTaskIntent("add todos: a, b")).toEqual({ kind: "add", title: "a, b" });
    expect(detectTaskIntent("create todos: a, b")).toEqual({ kind: "add", title: "a, b" });
  });

  it("add: 代词守卫 —— 回指代词不进本地落库,放行给 LLM(create action 处理)", () => {
    // 「把这个记到待办」的内容在上下文里,本地门猜不到;返回 none 让消息
    // 进 LLM(task_list action=create 能结合上下文创建)。
    expect(detectTaskIntent("把这个记到待办")).toEqual({ kind: "none" });
    expect(detectTaskIntent("把那条加到任务清单")).toEqual({ kind: "none" });
    expect(detectTaskIntent("记到待办:它")).toEqual({ kind: "none" });
    expect(detectTaskIntent("add todo this")).toEqual({ kind: "none" });
    expect(detectTaskIntent("create task that")).toEqual({ kind: "none" });
  });

  it("add 新模式不误吞提问/陈述", () => {
    // 谈论清单本身的句子仍必须 none(LIST_FILLER_RE 白名单 + 句首锚定保护)。
    expect(detectTaskIntent("任务清单怎么用?")).toEqual({ kind: "none" });
    expect(detectTaskIntent("我提到了任务清单")).toEqual({ kind: "none" });
    // 无内容的半截指令不命中 add( (.+) 要求有标题)。
    expect(detectTaskIntent("创建待办")).toEqual({ kind: "none" });
    expect(detectTaskIntent("做个待办清单")).toEqual({ kind: "none" });
    // 「把任务清单给我看看」是查清单,不是倒装 add。
    expect(detectTaskIntent("把任务清单给我看看")).toEqual({ kind: "list" });
    // 查清单语义不被「记到/加到」形态抢走。
    expect(detectTaskIntent("待办事项有哪些")).toEqual({ kind: "list" });
  });

  it("update by index and by title", () => {
    expect(detectTaskIntent("修改任务 1 为 写月报")).toEqual({
      kind: "update",
      ref: { by: "index", index: 1 },
      newTitle: "写月报",
    });
    expect(detectTaskIntent("修改任务 写周报 为 写月报")).toEqual({
      kind: "update",
      ref: { by: "title", title: "写周报" },
      newTitle: "写月报",
    });
  });

  it("delete", () => {
    expect(detectTaskIntent("删除任务 1")).toEqual({
      kind: "delete",
      ref: { by: "index", index: 1 },
    });
    expect(detectTaskIntent("删除任务 写周报")).toEqual({
      kind: "delete",
      ref: { by: "title", title: "写周报" },
    });
  });

  it("delete by index: 第 N 个", () => {
    expect(detectTaskIntent("删除任务 第 3 个")).toEqual({
      kind: "delete",
      ref: { by: "index", index: 3 },
    });
  });

  it("delete by index: 任务 N", () => {
    expect(detectTaskIntent("删除任务 任务 3")).toEqual({
      kind: "delete",
      ref: { by: "index", index: 3 },
    });
  });

  it("update/delete: 待办 同义词", () => {
    expect(detectTaskIntent("修改待办 1 为 写月报")).toEqual({
      kind: "update",
      ref: { by: "index", index: 1 },
      newTitle: "写月报",
    });
    expect(detectTaskIntent("删除待办 1")).toEqual({
      kind: "delete",
      ref: { by: "index", index: 1 },
    });
    expect(detectTaskIntent("删掉待办 写周报")).toEqual({
      kind: "delete",
      ref: { by: "title", title: "写周报" },
    });
  });

  it("clear: 删除/清空整个清单", () => {
    expect(detectTaskIntent("删除任务清单")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("删除任务列表")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("删除待办清单")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("清空任务")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("清空任务清单")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("清空待办")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("删除所有任务")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("删除全部任务")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("清空所有待办")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("删除任务清单全部")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("删除待办事项")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("删除待办事项 全部")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("全部删除")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("全部清空")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("把任务全部删除")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("把待办列表清空")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("clear all tasks")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("clear tasks")).toEqual({ kind: "clear" });
    expect(detectTaskIntent("delete all tasks")).toEqual({ kind: "clear" });
  });

  it("clear 不抢走单任务删除", () => {
    expect(detectTaskIntent("删除任务 1")).toEqual({
      kind: "delete",
      ref: { by: "index", index: 1 },
    });
    expect(detectTaskIntent("删除任务 写周报")).toEqual({
      kind: "delete",
      ref: { by: "title", title: "写周报" },
    });
    expect(detectTaskIntent("删除待办事项 买牛奶")).toEqual({
      kind: "delete",
      ref: { by: "title", title: "买牛奶" },
    });
    // 「删除任务清单 X」指清单里的一项,仍按标题删除,不是清空
    expect(detectTaskIntent("删除任务清单 写周报")).toEqual({
      kind: "delete",
      ref: { by: "title", title: "写周报" },
    });
  });

  it("clear 不吞掉没有目标的删除指令（裸 删除任务/delete task 不触发清空）", () => {
    // 半截指令还没说要删哪个任务,绝不能触发不可逆的全清单清空
    expect(detectTaskIntent("删除任务")).toEqual({ kind: "none" });
    expect(detectTaskIntent("删除待办")).toEqual({ kind: "none" });
    expect(detectTaskIntent("移除任务")).toEqual({ kind: "none" });
    expect(detectTaskIntent("把任务删除")).toEqual({ kind: "none" });
    expect(detectTaskIntent("delete task")).toEqual({ kind: "none" });
    expect(detectTaskIntent("delete tasks")).toEqual({ kind: "none" });
    expect(detectTaskIntent("remove task")).toEqual({ kind: "none" });
  });

  it("none: 不过度吞掉含 任务/待办 的泛化句子", () => {
    // 泛化的「任务」提问(不是问清单)不应命中 list
    expect(detectTaskIntent("这个任务怎么做")).toEqual({ kind: "none" });
    // 「看看 X 待办」中间隔了词,不是「看看待办」这种查清单说法
    expect(detectTaskIntent("帮我看看这个待办应该怎么写")).toEqual({ kind: "none" });
  });

  it("none: 提问中提及 任务清单 不被吞成 list(交给 kaya)", () => {
    // bug 复现:用户在问题里提到「任务清单」,chat 里 kaya 只回显清单,
    // 不回答问题。判定改为白名单:触发词之外的剩余文本只允许是
    // 「查清单」填充词(帮我/看看/有什么…),出现任何其它实义词
    // (疑问词、提到、功能…)都说明是在谈论清单而非查清单。
    expect(detectTaskIntent("任务清单怎么用？")).toEqual({ kind: "none" });
    expect(detectTaskIntent("任务清单是什么")).toEqual({ kind: "none" });
    expect(detectTaskIntent("这个任务清单管理功能怎么实现的")).toEqual({ kind: "none" });
    expect(detectTaskIntent("任务清单有什么好处")).toEqual({ kind: "none" });
    // 陈述句提及同样不吞:没有疑问词,但剩余文本含「提到」等实义词
    expect(detectTaskIntent("我在问题中提到了任务清单")).toEqual({ kind: "none" });
    expect(detectTaskIntent("刚才说的任务清单功能有问题")).toEqual({ kind: "none" });
    expect(detectTaskIntent("把任务清单截图发给老板")).toEqual({ kind: "none" });
    // 明确的查看请求仍应命中 list
    expect(detectTaskIntent("帮我看看任务清单")).toEqual({ kind: "list" });
    expect(detectTaskIntent("任务清单里有什么")).toEqual({ kind: "list" });
    expect(detectTaskIntent("把任务清单给我看看")).toEqual({ kind: "list" });
    // 问怎么查看也是提问,不是查清单
    expect(detectTaskIntent("如何查看任务清单")).toEqual({ kind: "none" });
  });

  it("add/update/delete: 带 事项/清单 后缀的变更指令不被 list 抢走", () => {
    // code-review round: LIST_RE 未锚定且先于变更 regex 检查,
    // 「添加待办事项 买牛奶」里的「待办事项」会先命中 list,静默吞掉 add。
    expect(detectTaskIntent("添加待办事项 买牛奶")).toEqual({ kind: "add", title: "买牛奶" });
    expect(detectTaskIntent("新增任务清单：写周报")).toEqual({ kind: "add", title: "写周报" });
    expect(detectTaskIntent("删除待办事项 买牛奶")).toEqual({
      kind: "delete",
      ref: { by: "title", title: "买牛奶" },
    });
    expect(detectTaskIntent("修改待办事项 1 为 写月报")).toEqual({
      kind: "update",
      ref: { by: "index", index: 1 },
      newTitle: "写月报",
    });
  });

  it("none", () => {
    expect(detectTaskIntent("今天天气怎么样")).toEqual({ kind: "none" });
  });

  it("extract wins over list when both present", () => {
    expect(detectTaskIntent("提炼任务并查看任务")).toEqual({
      kind: "extract",
      source: "并查看任务",
    });
  });
});
