// process.env.HOME 在浏览器里运行时是 undefined(Tauri WebView 也不暴露),
// 但我们用它兜底拿 $HOME。声明 process 避免 tsc 报错。
// 实际取值通过 `typeof process !== "undefined" && process.env?.HOME` 守好。
declare const process: {
  env: { HOME?: string; [key: string]: string | undefined };
};
