// macOS GitHub-hosted runner 的 /bin/bash 仍是 3.2：Reusable macOS Release 的
// run 脚本与被它调用的仓库脚本都要留在 3.2 能跑的语法内。这里做零网络的最低
// 保障扫描，命中即给出可读标签，供测试断言；不参与任何执行路径。
//
// 这是**兼容闸门**，不是「禁止数组」：3.2.57 实测 `${#arr[@]}`、`${!arr[@]}`、
// `${arr[@]: -1}` 都正常，只有 `set -u` 下的空数组展开（`${a[@]}` / `${a[*]}`，
// Bash<4.4 才修）与负数组下标（Bash 4.3+）会失败，所以只拦这些。
// 扫描前先去掉整行 shell 注释（保留 shebang）：注释里出现这些写法不是风险代码，
// 不做行内 `#` 剥离（那会把 `${a#x}` 之类的参数展开切坏）。

const RULES = [
  [/\$\{[A-Za-z_][A-Za-z0-9_]*\[@\]\}/, "set -u 下空数组展开（Bash<4.4）"],
  [/\$\{[A-Za-z_][A-Za-z0-9_]*\[\*\]\}/, "set -u 下空数组展开（Bash<4.4）"],
  [/\$\{[A-Za-z_][A-Za-z0-9_]*\[-/, "负数组下标（Bash 4.3+）"],
  [/\$\{[A-Za-z_][A-Za-z0-9_]*\^\^\}/, "${var^^}"],
  [/\$\{[A-Za-z_][A-Za-z0-9_]*,,/, "${var,,}"],
  [/\bmapfile\b/, "mapfile"],
  [/\breadarray\b/, "readarray"],
  [/\bdeclare\s+-A\b/, "declare -A"],
  [/\blocal\s+-n\b/, "local -n"],
];

function withoutShellComments(script) {
  return script
    .split(/\r?\n/)
    .filter((line) => {
      const trimmed = line.trimStart();
      return trimmed.startsWith("#!") || !trimmed.startsWith("#");
    })
    .join("\n");
}

export function bash3Violations(script) {
  if (typeof script !== "string") return [];
  const code = withoutShellComments(script);
  return RULES.filter(([pattern]) => pattern.test(code)).map(([, label]) => label);
}
