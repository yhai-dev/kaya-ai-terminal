#include <errno.h>
#include <libproc.h>
#include <mach/vm_prot.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/proc.h>
#include <sys/proc_info.h>
#include <sys/sysctl.h>
#include <sys/time.h>

// 三态探测指定 PID 的内核进程状态（基于 SDK 的 kinfo_proc 布局）：
//   1  = ALIVE（非僵尸存活进程，*started_at 写入有效启动时间）
//   0  = EXITED（明确不存在：rc==0 && size==0，或 rc!=0 && errno==ESRCH，或 SZOMB 僵尸）
//  -1  = UNKNOWN（权限/内存/短读/字段失配/零状态/非法时间，*out_reason 写入负向原因码）
//
// *out_reason 原因码约定：
//   0 = 无异常（仅返回 0 或 1）
//   1 = INVALID_PID (pid <= 0)
//   2 = SYSCTL_EPERM
//   3 = SYSCTL_ENOMEM
//   4 = SYSCTL_OTHER_ERRNO
//   5 = SHORT_OR_MISMATCHED_READ
//   6 = PID_MISMATCH
//   7 = ZERO_STAT
//   8 = INVALID_TIMEVAL
int kaya_macos_probe_pid_sysctl(pid_t pid, struct timeval *started_at, int *out_reason) {
    if (out_reason != NULL) {
        *out_reason = 0;
    }
    if (pid <= 0) {
        if (out_reason != NULL) {
            *out_reason = 1;
        }
        return -1;
    }

    int mib[] = {CTL_KERN, KERN_PROC, KERN_PROC_PID, pid};
    struct kinfo_proc info;
    memset(&info, 0, sizeof(info));
    size_t size = sizeof(info);
    errno = 0;
    int rc = sysctl(mib, 4, &info, &size, NULL, 0);
    int err = errno;
    if (rc != 0) {
        if (err == ESRCH) {
            return 0;
        }
        if (out_reason != NULL) {
            if (err == EPERM) {
                *out_reason = 2;
            } else if (err == ENOMEM) {
                *out_reason = 3;
            } else {
                *out_reason = 4;
            }
        }
        return -1;
    }
    if (size == 0) {
        return 0;
    }
    if (size != sizeof(info)) {
        if (out_reason != NULL) {
            *out_reason = 5;
        }
        return -1;
    }
    if (info.kp_proc.p_pid != pid) {
        if (out_reason != NULL) {
            *out_reason = 6;
        }
        return -1;
    }
    if (info.kp_proc.p_stat == SZOMB) {
        return 0;
    }
    if (info.kp_proc.p_stat == 0) {
        if (out_reason != NULL) {
            *out_reason = 7;
        }
        return -1;
    }

    struct timeval start = info.kp_proc.p_starttime;
    if (start.tv_sec <= 0 || start.tv_usec < 0 || start.tv_usec >= 1000000) {
        if (out_reason != NULL) {
            *out_reason = 8;
        }
        return -1;
    }
    if (started_at != NULL) {
        *started_at = start;
    }
    return 1;
}

// 使用 SDK 的 kinfo_proc 布局读取指定 PID 的公开启动时间（保持 fail-closed：仅 ALIVE 返回 1）。
int kaya_macos_user_input_process_start_time(pid_t pid, struct timeval *started_at) {
    if (started_at == NULL) {
        return 0;
    }
    int reason = 0;
    return kaya_macos_probe_pid_sysctl(pid, started_at, &reason) == 1 ? 1 : 0;
}

// ---- 死组长回退(2026-11-28)----
//
// `ls -lt | less` 这类管道里,进程组组长(ls)先退出并被回收,组内仍有
// 存活成员(less)占据终端前台进程组;此时 tcgetpgrp 返回的组长 pid 已
// 不存在,PROC_PIDTBSDINFO 与 KERN_PROC_PID 都读不到启动时间,输入身份
// 过去一律 fail-closed(终端看似卡死)。本函数用 KERN_PROC_PGRP **定向**
// 枚举该前台进程组的存活成员(不做全量进程表扫描),由调用方确定身份锚,
// 候选仍须走原有身份读取路径复核。
//
// 只输出 pid 与启动时间元数据,不读取/记录进程参数或任何正文。
// 返回写入 out 的有效成员数;组记录数超过 capacity 或 sysctl 需要更大
// 缓冲时置 *overflow=1 并返回 0(调用方 fail-closed);sysctl 失败、
// 组为空或无有效成员返回 0。缓冲为固定有界分配,不重试扩张。
typedef struct {
    int32_t pid;
    int64_t start_sec;
    int64_t start_usec;
} kaya_group_member;

int kaya_macos_parse_group_members(pid_t pgid, const void *raw_list,
                                   size_t size, size_t cap, int sysctl_rc,
                                   int sysctl_errno, kaya_group_member *out,
                                   int capacity, int *overflow) {
    if (overflow == NULL) {
        return 0;
    }
    *overflow = 0;
    if (pgid <= 0 || out == NULL || capacity <= 0) {
        return 0;
    }
    if (sysctl_rc != 0) {
        if (sysctl_errno == ENOMEM) {
            *overflow = 1;
        }
        return 0;
    }
    // FFI 防御边界:sysctl 报告的成功尺寸必须落在本次缓冲内且是完整
    // 记录;异常/竞态下 size 越界或带半截记录一律 fail-closed,
    // 绝不越界读取。
    if (size > cap || size % sizeof(struct kinfo_proc) != 0) {
        *overflow = 1;
        return 0;
    }
    if (size == 0) {
        return 0;
    }
    if (raw_list == NULL) {
        return 0;
    }
    const struct kinfo_proc *list = (const struct kinfo_proc *)raw_list;
    size_t count = size / sizeof(struct kinfo_proc);
    int written = 0;
    for (size_t i = 0; i < count; i++) {
        const struct kinfo_proc *info = &list[i];
        if (info->kp_proc.p_pid <= 0 || info->kp_eproc.e_pgid != pgid ||
            info->kp_proc.p_stat == 0 || info->kp_proc.p_stat == SZOMB) {
            continue;
        }
        struct timeval start = info->kp_proc.p_starttime;
        if (start.tv_sec <= 0 || start.tv_usec < 0 || start.tv_usec >= 1000000) {
            continue;
        }
        if (written >= capacity) {
            *overflow = 1;
            return 0;
        }
        out[written].pid = info->kp_proc.p_pid;
        out[written].start_sec = (int64_t)start.tv_sec;
        out[written].start_usec = (int64_t)start.tv_usec;
        written++;
    }
    return written;
}

int kaya_macos_foreground_group_members(pid_t pgid, kaya_group_member *out,
                                        int capacity, int *overflow) {
    if (overflow == NULL) {
        return 0;
    }
    *overflow = 0;
    if (pgid <= 0 || out == NULL || capacity <= 0) {
        return 0;
    }
    size_t cap = (size_t)capacity * sizeof(struct kinfo_proc);
    struct kinfo_proc *list = malloc(cap);
    if (list == NULL) {
        return 0;
    }
    int mib[] = {CTL_KERN, KERN_PROC, KERN_PROC_PGRP, pgid};
    size_t size = cap;
    errno = 0;
    int rc = sysctl(mib, 4, list, &size, NULL, 0);
    int err = errno;
    int written = kaya_macos_parse_group_members(
        pgid, list, size, cap, rc, err, out, capacity, overflow);
    free(list);
    return written;
}

// 查询目标进程实际运行镜像的内核 vnode 身份 `(vst_dev, vst_ino)`：
// 经 `proc_pidinfo(PROC_PIDREGIONPATHINFO)` 有界遍历 VM 映射区（最多 4096 个区）：
// - 不要求 `pri_offset == 0`（通用/FAT Mach-O 如 `/bin/sleep` 的 __TEXT 段偏移非零）；
// - 收集全部可执行（`VM_PROT_EXECUTE`）且有 vnode（`vst_ino != 0`）的映射区；
// - 同时记录最低虚拟地址的非 `/usr/lib/dyld` 可执行 vnode 区域；
// - 仅当遍历完整结束、至少命中 1 个匹配 `exec_path` 的可执行 vnode 区域、所有匹配区域共享
//   唯一 `(vst_dev, vst_ino)`、且最低地址非 dyld 可执行 vnode 区域也具备完全一致的
//   `(vst_dev, vst_ino)` 时才返回 1（防止进程 mmap(PROT_EXEC) 诱饵已校验文件冒充主镜像）；
//   其余任意异常/歧义/越界一律 fail-closed 返回 0。
int kaya_macos_proc_exec_vnode(pid_t pid, const char *exec_path,
                               uint64_t *out_dev, uint64_t *out_ino) {
    if (out_dev != NULL) {
        *out_dev = 0;
    }
    if (out_ino != NULL) {
        *out_ino = 0;
    }
    if (pid <= 0 || exec_path == NULL || exec_path[0] == '\0' ||
        out_dev == NULL || out_ino == NULL) {
        return 0;
    }

    const int max_regions = 4096;
    uint64_t addr = 0;
    int exhausted = 0;

    int found_match = 0;
    uint64_t match_dev = 0;
    uint64_t match_ino = 0;

    int found_lowest_non_dyld = 0;
    uint64_t lowest_addr = 0;
    uint64_t lowest_dev = 0;
    uint64_t lowest_ino = 0;

    for (int i = 0; i < max_regions; i++) {
        struct proc_regionwithpathinfo rwp;
        memset(&rwp, 0, sizeof(rwp));
        errno = 0;
        int rc = proc_pidinfo(pid, PROC_PIDREGIONPATHINFO, addr, &rwp, (int)sizeof(rwp));
        if (rc <= 0) {
            int err = errno;
            if (err == EINVAL || err == 0) {
                exhausted = 1;
                break;
            }
            return 0;
        }
        if (rc != (int)sizeof(rwp)) {
            return 0;
        }

        uint64_t region_addr = rwp.prp_prinfo.pri_address;
        uint64_t region_size = rwp.prp_prinfo.pri_size;
        if (region_size == 0) {
            return 0;
        }

        if ((rwp.prp_prinfo.pri_protection & VM_PROT_EXECUTE) != 0 &&
            rwp.prp_vip.vip_vi.vi_stat.vst_ino != 0) {
            size_t path_cap = sizeof(rwp.prp_vip.vip_path);
            size_t path_len = strnlen(rwp.prp_vip.vip_path, path_cap);
            if (path_len == path_cap) {
                return 0;
            }

            const char *vpath = rwp.prp_vip.vip_path;
            uint64_t dev = (uint64_t)rwp.prp_vip.vip_vi.vi_stat.vst_dev;
            uint64_t ino = rwp.prp_vip.vip_vi.vi_stat.vst_ino;

            if (strcmp(vpath, "/usr/lib/dyld") != 0) {
                if (!found_lowest_non_dyld || region_addr < lowest_addr) {
                    found_lowest_non_dyld = 1;
                    lowest_addr = region_addr;
                    lowest_dev = dev;
                    lowest_ino = ino;
                }
            }

            if (strcmp(vpath, exec_path) == 0) {
                if (!found_match) {
                    found_match = 1;
                    match_dev = dev;
                    match_ino = ino;
                } else if (match_dev != dev || match_ino != ino) {
                    return 0;
                }
            }
        }

        if (region_addr > UINT64_MAX - region_size) {
            exhausted = 1;
            break;
        }
        uint64_t next_addr = region_addr + region_size;
        if (next_addr <= addr) {
            return 0;
        }
        addr = next_addr;
    }

    if (!exhausted || !found_match || !found_lowest_non_dyld) {
        return 0;
    }
    if (lowest_dev != match_dev || lowest_ino != match_ino) {
        return 0;
    }

    *out_dev = match_dev;
    *out_ino = match_ino;
    return 1;
}
