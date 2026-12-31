import { availableParallelism } from "node:os";
import { fileURLToPath, pathToFileURL } from "node:url";
import { runChild } from "./child-lifecycle.mjs";

export const workerLimit = (available = availableParallelism()) => Math.max(1, Math.min(4, available));

// 两个 Mac runner 共用 CPU。只给 npm test 全量入口留出调度余量，
// 定向和覆盖率运行保留原参数。CI 避免转发通过用例的大量终端调试输出。
export function runOptions(args, platform, ci) {
  if (args.length || platform !== "darwin") return args;
  return ci ? ["--testTimeout=15000", "--silent=passed-only"] : ["--testTimeout=15000"];
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  try {
    process.exitCode = await runChild(process.execPath, [
      fileURLToPath(new URL("../node_modules/vitest/vitest.mjs", import.meta.url)),
      "run", ...runOptions(process.argv.slice(2), process.platform, process.env.CI === "true"), `--maxWorkers=${workerLimit()}`,
    ], { spawnOptions: { stdio: "inherit" } });
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
