import { runChild } from "./child-lifecycle.mjs";
import { pathToFileURL } from "node:url";
import { withTestResource } from "./test-resource-lock.mjs";

export { resolveSpawnCommand } from "./child-lifecycle.mjs";

export async function runWithTestResource(args, options = {}) {
  const separator = args.indexOf("--");
  if (separator < 1 || separator === args.length - 1) {
    throw new Error("用法: with-test-resource <name> -- <command...>");
  }
  const parentEnv = options.parentEnv ?? options.env ?? process.env;
  if (parentEnv.KAYA_TEST_RESOURCE_OWNER) throw new Error("测试资源包装不支持在已有资源流水线内重入");
  const name = args[0];
  const command = args[separator + 1];
  const commandArgs = args.slice(separator + 2);
  return withTestResource(name, (lease) => runChild(command, commandArgs, {
    ...options,
    groupRole: "owner",
    resourceOwner: true,
    beforeStart: async pid => { await lease?.retainUntil(pid); },
    signal: lease?.signal,
    spawnOptions: { stdio: "inherit", env: options.childEnv ?? process.env },
  }), options);
}

if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(process.argv[1]).href
) {
  runWithTestResource(process.argv.slice(2)).then(
    (code) => { process.exitCode = code; },
    (error) => {
      console.error(error instanceof Error ? error.message : error);
      process.exitCode = 1;
    },
  );
}
