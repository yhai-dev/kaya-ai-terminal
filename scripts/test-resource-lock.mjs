import { link, mkdir, readdir, readFile, rename, rm, rmdir, stat, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import { join } from "node:path";
import { randomUUID } from "node:crypto";
import { setTimeout as delay } from "node:timers/promises";

const OWNER_FILE = "owner.json";
const STALE_PREFIX = "owner.json.stale-";

function pidAlive(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return error.code === "EPERM";
  }
}

async function readOwner(lockPath, file = OWNER_FILE, read = readFile) {
  let raw = null;
  try {
    raw = await read(join(lockPath, file), "utf8");
  } catch (error) {
    if (error.code !== "ENOENT") throw error;
  }
  try {
    const owner = JSON.parse(raw);
    const valid = Number.isInteger(owner?.pid) && owner.pid > 0 && typeof owner.nonce === "string" && Number.isFinite(owner.updatedAt);
    return { raw, owner: valid ? owner : null };
  } catch {
    return { raw, owner: null };
  }
}

/**
 * 归还被挪走的 owner 文件。
 * 用 link 而不是 rename：rename 会覆盖别人刚装上的 owner，link 遇到已存在
 * 的目标直接失败（EEXIST），因此「别人已经接管」时我们只丢掉自己的副本。
 * 副本本身可能已被清理（ENOENT），此时没有可归还的内容，同样放弃。
 */
async function restoreOwner(stalePath, ownerPath) {
  try {
    await link(stalePath, ownerPath);
  } catch (error) {
    if (error.code !== "EEXIST" && error.code !== "ENOENT") throw error;
  }
}

/**
 * 清理锁目录里遗留的回收副本。
 * 自有 nonce 可立即清理；其它 nonce 至少保留 120s，避免碰到在途安装/复验。
 * 未知用户文件始终保留，目录非空时不强删。
 */
async function cleanupStaleCopies(lockPath, nonce, staleMs) {
  let entries;
  try {
    entries = await readdir(lockPath);
  } catch (error) {
    if (error.code === "ENOENT") return;
    throw error;
  }
  for (const entry of entries) {
    const ours = entry.startsWith(`owner.json.${nonce}.`);
    if (!ours && !entry.startsWith(STALE_PREFIX) && !/^owner\.json\.[a-f0-9-]+\.[a-f0-9-]+\.tmp$/.test(entry)) continue;
    if (!ours) {
      const metadata = await stat(join(lockPath, entry)).catch(() => null);
      if (!metadata || Date.now() - metadata.mtimeMs < Math.max(staleMs, 120_000)) continue;
    }
    await rm(join(lockPath, entry), { force: true }).catch(() => {});
  }
}

// Lamport bakery：choosing 发布早于读取最大票号；每个 contender 只更新自己
// PID/nonce 唯一路径。回收仅删除已死 PID 的唯一文件，从不 unlink 固定新一代门。
async function acquireTransition(lockPath, nonce, { pollMs, started, waitTimeoutMs, name }) {
  const id = `transition-${process.pid}-${nonce}`;
  const choosing = join(lockPath, `${id}.choosing`);
  const ticket = join(lockPath, `${id}.ticket`);
  const cleanup = async () => {
    await rm(choosing, { force: true });
    await rm(ticket, { force: true });
  };
  const scan = async () => {
    const rows = [];
    for (const file of await readdir(lockPath)) {
      const match = /^(transition-([1-9][0-9]*)-[a-f0-9-]{36})\.(choosing|ticket)$/.exec(file);
      if (!match) continue;
      if (!pidAlive(Number(match[2]))) {
        await rm(join(lockPath, file), { force: true });
        continue;
      }
      if (match[1] === id) continue;
      let value = 0;
      if (match[3] === "ticket") {
        try { value = Number(await readFile(join(lockPath, file), "utf8")); }
        catch (error) { if (error.code === "ENOENT") continue; throw error; }
        // 在 choosing 存在期间票号可能尚未写完；等待阶段会先看到 choosing。
        if (!Number.isSafeInteger(value) || value < 1) value = Infinity;
      }
      rows.push({ id: match[1], choosing: match[3] === "choosing", value });
    }
    return rows;
  };
  try {
    await writeFile(choosing, "", {flag: "wx", mode: 0o600});
    const rows = await scan();
    const number = 1 + Math.max(0, ...rows.filter(row => Number.isFinite(row.value)).map(row => row.value));
    await writeFile(ticket, String(number), {flag: "wx", mode: 0o600});
    await rm(choosing);
    for (;;) {
      const rows = await scan();
      if (!rows.some(row => row.choosing || row.value < number || (row.value === number && row.id < id) || row.value === Infinity)) return cleanup;
      if (Date.now() - started >= waitTimeoutMs) throw new Error(`等待测试资源 ${name} 超时 (${waitTimeoutMs}ms)`);
      await delay(pollMs);
    }
  } catch (error) {
    await cleanup();
    throw error;
  }
}

export const withTestResource = createTestResourceRunner();

// 故障注入仅通过测试 factory；生产 options 不接受文件系统覆写。
export function createTestResourceRunner({ writeFile: ownerWriteFile = writeFile, link: installLink = link, readFile: ownerReadFile = readFile } = {}) {
  return async function withTestResource(name, fn, options = {}) {
    const env = options.env ?? process.env;
    if (env.CI) return fn();
    if (!/^[a-z0-9-]+$/.test(name)) throw new Error(`非法测试资源名: ${name}`);
    const root = options.root ?? join(homedir(), ".kaya-test-locks");
    const lockPath = join(root, `${name}.lock`);
    const ownerPath = join(lockPath, OWNER_FILE);
    const holderPath = join(lockPath, "holder.json");
    const waitTimeoutMs = options.waitTimeoutMs ?? 45 * 60 * 1000;
    const pollMs = options.pollMs ?? 100;
    const heartbeatMs = options.heartbeatMs ?? 10_000;
    const staleMs = options.staleMs ?? 120_000;
    const nonce = randomUUID();
    const started = Date.now();
    const controller = new AbortController();
    let keeperPid, handingOffPid, handoffPromise, handoffStarted = false, holderEstablished = false, leaseClosed = false;
    const lease = {
      signal: controller.signal,
      get lostOwnership() { return controller.signal.aborted; },
      retainUntil(pid) {
        if (leaseClosed) return Promise.reject(new Error("资源 lease 已结束，不能移交子树"));
        if (handoffStarted) return Promise.reject(new Error("资源 lease 不允许第二次子树移交"));
        handoffStarted = true;
        handoffPromise = (async () => {
          const currentHolder = await readOwner(lockPath, "holder.json");
          if (currentHolder.owner?.nonce !== nonce || controller.signal.aborted) throw new Error("测试资源所有权已丢失");
          if (!pidAlive(pid)) throw new Error("子树持有者尚未就绪");
          handingOffPid = pid;
          const temp = join(lockPath, `owner.json.${nonce}.${randomUUID()}.tmp`);
          try {
            await ownerWriteFile(temp, JSON.stringify({pid, nonce, updatedAt:Date.now()}), {mode:0o600});
            await rename(temp, holderPath);
            keeperPid = pid;
            if (controller.signal.aborted) throw controller.signal.reason;
          } finally { handingOffPid = undefined; await rm(temp, {force:true}); }
        })();
        // 调用方即使忘记 await，锁层也持有同一屏障并负责传播失败。
        void handoffPromise.catch(() => {});
        return handoffPromise;
      },
    };
    const loseOwnership = () => controller.abort(new Error("测试资源所有权已丢失"));
    await mkdir(root, { recursive: true, mode: 0o700 });

    const ownerJson = () => JSON.stringify({
      pid: process.pid,
      nonce,
      updatedAt: Date.now(),
    });

    /**
     * 原子排他安装 owner。
     *
     * 先把内容写进临时文件，再用 link 让 owner.json 一次性出现：link 在目标已
     * 存在时失败（EEXIST），所以「安装成功」等价于「此刻自己是唯一 owner」。
     * 用 rename 安装会直接覆盖别人的 owner —— 那正是两个进程同时进入临界区的
     * 根因。临时文件写在锁目录内，保证与 owner.json 同一文件系统。
     */
    const installOwner = async (destination = ownerPath) => {
      const tempPath = join(lockPath, `${OWNER_FILE}.${nonce}.${randomUUID()}.tmp`);
      try {
        await ownerWriteFile(tempPath, ownerJson(), { mode: 0o600 });
        await installLink(tempPath, destination);
        return true;
      } catch (error) {
        // EEXIST：别人已经是 owner；ENOENT：锁目录已被别人回收。
        if (error.code === "EEXIST" || error.code === "ENOENT") return false;
        if (["ENOTSUP", "EOPNOTSUPP", "EPERM", "EXDEV"].includes(error.code)) {
          throw new Error("测试资源锁需要支持硬链接的本地文件系统；请将锁根目录移到支持硬链接且允许写入的本地磁盘", { cause: error });
        }
        throw error;
      } finally {
        await rm(tempPath, { force: true }).catch(() => {});
      }
    };

    /**
     * 接管已死的 owner。
     *
     * 先把 owner 文件原子挪到一边（rename 独占，同一时刻只有一个回收者能拿到），
     * 确认内容与自己观察到的一致（期间没有心跳续期）后，再排他安装自己的
     * owner；内容不一致说明 owner 刚被续期，改为归还并放弃接管。
     *
     * 全程不删除锁目录本身 —— 目录是跨代共享的容器，递归删除会把新主人的
     * owner 文件一起删掉（表现为 ENOTEMPTY，或更糟的「两个持有者」）。
     */
    const takeOverStaleOwner = async (expectedRaw, destination = ownerPath) => {
      const stalePath = join(lockPath, `${STALE_PREFIX}${randomUUID()}`);
      try {
        await rename(destination, stalePath);
      } catch (error) {
        // 别人先挪走了 owner：这一轮不是我们接管。
        if (error.code === "ENOENT") return false;
        throw error;
      }
      try {
        let currentRaw;
        try {
          currentRaw = await readFile(stalePath, "utf8");
        } catch (error) {
          // 副本被并发清理（锁目录已换代）：这一轮不是我们接管。
          if (error.code === "ENOENT") return false;
          throw error;
        }
        if (currentRaw !== expectedRaw) {
          await restoreOwner(stalePath, destination);
          return false;
        }
        try {
          return await installOwner(destination);
        } catch (error) {
          await restoreOwner(stalePath, destination);
          throw error;
        }
      } finally {
        await rm(stalePath, { force: true }).catch(() => {});
      }
    };

    let acquired = false;
    while (!acquired) {
      let createdDir = false;
      try {
        await mkdir(lockPath, { mode: 0o700 });
        createdDir = true;
      } catch (error) {
        if (error.code !== "EEXIST") throw error;
        let metadata;
        try { metadata = await stat(lockPath); }
        catch (error) { if (error.code === "ENOENT") continue; throw error; }
        if (!metadata.isDirectory()) throw new Error("测试资源锁路径不是目录；请手工移走同名文件后重试");
      }

      if (createdDir) {
        // 我们建了容器目录；能不能成为 owner 取决于排他安装的结果。
        try {
          acquired = await installOwner();
        } catch (error) {
          // 写盘失败：目录是我们建的，此刻仍为空，回收后把错误抛给调用方。
          await rmdir(lockPath).catch(() => {});
          throw error;
        }
      } else {
        const { raw, owner } = await readOwner(lockPath);
        if (owner?.nonce === nonce) {
          acquired = true;
        } else if (owner) {
          // 有 owner：只有「进程已死 + 心跳超时」才允许接管，活进程一律不夺。
          if (!pidAlive(owner.pid) && Date.now() - owner.updatedAt > staleMs) {
            acquired = await takeOverStaleOwner(raw);
          }
        } else {
          if (raw !== null) {
            const holder = await readOwner(lockPath, "holder.json");
            if (!holder.owner) throw new Error("测试资源 owner 损坏且无可靠 holder；请确认相关进程已退出后手工移走损坏锁文件");
            if (pidAlive(holder.owner.pid)) {
              if (Date.now() - started >= waitTimeoutMs) throw new Error(`等待测试资源 ${name} 超时 (${waitTimeoutMs}ms)`);
              await delay(pollMs);
              continue;
            }
          }
          // 没有 owner：目录要么是别人正在创建（mtime 新），要么是陈旧残留。
          let stale = false;
          try {
            const metadata = await stat(lockPath);
            stale = Date.now() - metadata.mtimeMs > staleMs;
          } catch (error) {
            if (error.code !== "ENOENT") throw error;
          }
          if (stale) {
            acquired = raw === null ? await installOwner() : await takeOverStaleOwner(raw);
          }
        }
      }

      if (!acquired) {
        if (Date.now() - started >= waitTimeoutMs) {
          throw new Error(`等待测试资源 ${name} 超时 (${waitTimeoutMs}ms)`);
        }
        await delay(pollMs);
      }
    }

    /**
     * 周期验证所有权；owner 不变，holder 只允许本代一次子树移交。
     */
    const renewOwner = async () => {
      const { owner } = await readOwner(lockPath, OWNER_FILE, ownerReadFile);
      if (owner?.nonce !== nonce) loseOwnership();
      if (holderEstablished) {
        // readFile 可能在移交 rename 前取得旧 holder，却在移交完成后才返回。
        // 同一 nonce 的本次移交两端均有效，不能用 await 后的新 PID 误判旧样本。
        const expectedBeforeRead = [keeperPid ?? process.pid, handingOffPid];
        const holder = await readOwner(lockPath, "holder.json", ownerReadFile);
        const expectedPids = [...expectedBeforeRead, keeperPid ?? process.pid, handingOffPid];
        if (holder.owner?.nonce !== nonce || !expectedPids.includes(holder.owner?.pid)) loseOwnership();
      }
      // 不替换 owner inode，避免异步写盘窗口覆盖后来安装的 owner。
      // 活 PID 永不被夺；mtime 仅供残留文件回收参考。
    };

    let pendingWrite = Promise.resolve();
    const heartbeat = setInterval(() => {
      pendingWrite = pendingWrite.then(renewOwner).catch(loseOwnership);
    }, heartbeatMs);
    heartbeat.unref();

    try {
      // 不可变旁证独立 inode：owner 损坏或丢失后，仍须等旧临界区实际退出。
      // 所有持有者进入 fn 前争用同一个排他 holder，并重新验证 owner。
      let held = false;
      while (!held) {
        const releaseTransition = await acquireTransition(lockPath, nonce, {
          pollMs, started, waitTimeoutMs, name,
        });
        try {
          held = await installOwner(holderPath);
          if (!held) {
            const { raw, owner } = await readOwner(lockPath, "holder.json");
            if (raw !== null && !owner) throw new Error("测试资源 holder 损坏；请确认相关进程已退出后手工移走 holder.json");
            if (owner && !pidAlive(owner.pid)) held = await takeOverStaleOwner(raw, holderPath);
          }
        } finally {
          await releaseTransition();
        }
        if (!held) {
          if (Date.now() - started >= waitTimeoutMs) throw new Error(`等待测试资源 ${name} 超时 (${waitTimeoutMs}ms)`);
          await delay(pollMs);
        }
      }
      holderEstablished = true;
      await renewOwner();
      if (lease.lostOwnership) throw lease.signal.reason;
      const result = await fn(lease);
      leaseClosed = true;
      await handoffPromise;
      await renewOwner();
      if (lease.lostOwnership) throw lease.signal.reason;
      return result;
    } finally {
      leaseClosed = true;
      // FS 操作不可中断：先等所有本代移交结束，再释放 owner/holder。
      await handoffPromise?.catch(() => {});
      clearInterval(heartbeat);
      await pendingWrite;
      const holder = await readOwner(lockPath, "holder.json");
      if (holder.owner?.nonce === nonce && !(keeperPid && pidAlive(keeperPid))) await rm(holderPath, { force: true });
      const { owner } = await readOwner(lockPath);
      await cleanupStaleCopies(lockPath, nonce, staleMs);
      if (owner?.nonce === nonce) {
        // 只删自己认领的 owner 文件，再尝试删空目录；不做递归删除，避免把新
        // 一代 owner 的文件一起删掉（跨代删除）。
        await rm(ownerPath, { force: true }).catch(() => {});
        await rmdir(lockPath).catch(() => {});
      }
    }
  };
}
