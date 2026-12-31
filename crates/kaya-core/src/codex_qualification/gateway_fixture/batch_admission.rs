//! 仅 macOS 合成资格夹具：已批准批次的单次、保守不回收占位。

use super::{RouteIdentity, UpstreamScenario, WireProtocol, MODEL};
use crate::gateway::{
    pipeline::Protocol,
    qualification_budget::{
        AttemptTotals, QualificationBudget, SyntheticWire, TurnRouteBinding, MAX_LOGICAL_TURNS,
    },
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::{CStr, CString};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

mod control;
mod tests;

const STAMP: &[u8] = b"KAYA-CODEX-P0-STARTED-v1\n";

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    directory: PathBuf,
    dev: u64,
    ino: u64,
    run_id: String,
    wire: Wire,
    requests: u8,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum Wire {
    #[serde(rename = "qualification-native")]
    Native,
    #[serde(rename = "qualification-chat")]
    Chat,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
enum ClaimError {
    #[serde(rename = "batch_claim_identity")]
    Identity,
    #[serde(rename = "batch_claim_occupied")]
    Occupied,
    #[serde(rename = "batch_claim_io")]
    Io,
}

enum Profile {
    One,
    Two,
}

#[must_use = "批次占位不会无凭据释放或重开"]
pub(super) struct BatchStart {
    wire: Wire,
    profile: Profile,
    logical_turns: Option<usize>,
    scenario: UpstreamScenario,
    /// Memory 批次的可信 scope home（控制管绑定）；非 Memory 批次为 None。
    /// 只进 peer 判定，不进 counts/probe/日志。
    memory_scope_root: Option<PathBuf>,
}

impl BatchStart {
    pub(super) fn route(&self) -> RouteIdentity {
        let (provider, protocol) = match self.wire {
            Wire::Native => ("qualification-native", WireProtocol::Responses),
            Wire::Chat => ("qualification-chat", WireProtocol::ChatCompletions),
        };
        RouteIdentity {
            provider_id: provider.into(),
            model_id: MODEL.into(),
            protocol,
        }
    }

    /// 该批次选中的上游 scenario；只有已批准批次能选 Memory Phase 1 / Phase 2。
    pub(super) fn scenario(&self) -> UpstreamScenario {
        self.scenario
    }

    /// Memory 批次的可信 scope home；非 Memory 批次没有 scope 根。
    pub(super) fn memory_scope_root(&self) -> Option<&Path> {
        self.memory_scope_root.as_deref()
    }

    pub(super) fn budget(self, origin: &str) -> Result<QualificationBudget, &'static str> {
        let wire = match self.wire {
            Wire::Native => SyntheticWire::Responses,
            Wire::Chat => SyntheticWire::ChatCompletions,
        };
        let requests = match self.profile {
            Profile::One => 1,
            Profile::Two => 2,
        };
        // Memory Phase 1 每次执行只有一问一答（输出上限 64）；Memory Phase 2 是
        // 真实工具往返，单回合两次 attempt 各自按 64KiB/64 输出上限预留，批预算
        // 按 attempt 数放大（成本口径与 synthetic 计量一致：2×input + 3×output）。
        let (input_tokens, output_tokens, cost_microusd) = if self.scenario.is_memory_phase2() {
            let scale = requests as u64;
            (65_536 * scale, 64 * scale, 131_264 * scale)
        } else if self.scenario.is_memory_phase1() {
            (65_536, 64, 131_264)
        } else {
            (8192, 64, 32768)
        };
        let limits = AttemptTotals {
            requests,
            input_tokens,
            output_tokens,
            cost_microusd,
        };
        match self.logical_turns {
            None => QualificationBudget::new_synthetic_settled(origin, limits, wire, MODEL),
            Some(logical_limit) => {
                let route = self.route();
                let route_binding = TurnRouteBinding {
                    agent_id: "qualification".into(),
                    route_id: format!("{}:{MODEL}", route.provider_id),
                    provider_id: route.provider_id,
                    inbound_protocol: Protocol::OpenAiResponses,
                };
                if self.scenario.is_memory_phase2() {
                    QualificationBudget::new_synthetic_memory_phase2_turn_scoped(
                        origin,
                        limits,
                        wire,
                        MODEL,
                        logical_limit,
                        route_binding,
                        /*attempt_output_cap*/ 64,
                    )
                } else if self.scenario.is_memory_scoped() {
                    QualificationBudget::new_synthetic_memory_turn_scoped(
                        origin,
                        limits,
                        wire,
                        MODEL,
                        logical_limit,
                        route_binding,
                    )
                } else {
                    QualificationBudget::new_synthetic_turn_scoped(
                        origin,
                        limits,
                        wire,
                        MODEL,
                        logical_limit,
                        route_binding,
                    )
                }
            }
        }
    }
}

async fn claim(
    approval: Approval,
    logical_turns: Option<usize>,
    scenario: UpstreamScenario,
    scope_root: Option<PathBuf>,
    after_create: impl AsyncFnOnce() -> Result<(), ClaimError>,
) -> Result<BatchStart, ClaimError> {
    let mut id = approval.run_id.bytes();
    if approval.run_id.len() > 96
        || !id.next().is_some_and(|b| b.is_ascii_alphanumeric())
        || !id.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        || !approval.directory.is_absolute()
        || logical_turns.is_some_and(|limit| !(1..=MAX_LOGICAL_TURNS).contains(&limit))
    {
        return Err(ClaimError::Identity);
    }
    // scope 根口径：Memory 批次必须携带控制管绑定的合法根；非 Memory 批次
    // 不得携带。合法 = 绝对路径、不是 `/`、原始分段无字面 `.` / `..`。缺失或非法
    // 一律按 batch_claim_identity 拒绝，绝不让正文自声明的根接管判定。
    if scenario.is_memory_scoped() {
        if !scope_root.as_deref().is_some_and(memory_scope_root_legal) {
            return Err(ClaimError::Identity);
        }
    } else if scope_root.is_some() {
        return Err(ClaimError::Identity);
    }
    let profile = match approval.requests {
        1 => Profile::One,
        2 => Profile::Two,
        _ => return Err(ClaimError::Identity),
    };
    // SAFETY: geteuid 不接受参数，只读取当前进程的有效 UID。
    let uid = unsafe { libc::geteuid() };
    let directory = approved_directory(&approval, uid)?;
    let basename = CString::new(format!(
        "{:x}.started",
        Sha256::digest(approval.run_id.as_bytes())
    ))
    .map_err(|_| ClaimError::Identity)?;
    let mut file = create_receipt(&directory, &basename)?;

    // 从独占创建起，所有失败（包括停点取消）均保留占位。
    verify_receipt(&file, &directory, &basename, uid, 0)?;
    after_create().await?;
    file.write_all(STAMP).map_err(|_| ClaimError::Io)?;
    file.sync_all().map_err(|_| ClaimError::Io)?;
    directory.sync_all().map_err(|_| ClaimError::Io)?;
    verify_receipt(&file, &directory, &basename, uid, STAMP.len() as u64)?;
    // 只用路径重验批准身份；创建、核票与同步始终在原目录 fd 上。
    approved_directory(&approval, uid)?;
    Ok(BatchStart {
        wire: approval.wire,
        profile,
        logical_turns,
        scenario,
        memory_scope_root: if scenario.is_memory_scoped() {
            scope_root
        } else {
            None
        },
    })
}

/// Memory scope 根的合法性：绝对路径、不是 `/`、原始分段无字面 `.` / `..`，
/// 归一后的组件也无 ParentDir / 前缀等异常。先查原文是因为 components()
/// 会归一绝对路径中的 CurDir。
fn memory_scope_root_legal(root: &Path) -> bool {
    let literal_dot_component = root
        .as_os_str()
        .as_encoded_bytes()
        .split(|byte| *byte == b'/')
        .any(|segment| segment == b"." || segment == b"..");
    root.is_absolute()
        && root.parent().is_some()
        && !literal_dot_component
        && root
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::RootDir))
}

fn approved_directory(approval: &Approval, uid: libc::uid_t) -> Result<File, ClaimError> {
    let directory = OpenOptions::new()
        .read(true)
        // Darwin 的 O_NOFOLLOW_ANY 覆盖叶节点和祖先，不可与 O_NOFOLLOW 并用。
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW_ANY | libc::O_CLOEXEC)
        .open(&approval.directory)
        .map_err(|_| ClaimError::Identity)?;
    let meta = directory.metadata().map_err(|_| ClaimError::Identity)?;
    if !meta.is_dir()
        || meta.uid() != uid
        || meta.mode() & 0o7777 != 0o700
        || (meta.dev(), meta.ino()) != (approval.dev, approval.ino)
    {
        return Err(ClaimError::Identity);
    }
    Ok(directory)
}

fn create_receipt(directory: &File, basename: &CStr) -> Result<File, ClaimError> {
    // SAFETY: 目录 fd 在借用期内有效；basename 是以 NUL 结尾的单个固定散列文件名。
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            basename.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(match io::Error::last_os_error().raw_os_error() {
            // basename 无分隔符；这些错误只能指向已占的叶条目。
            Some(libc::EEXIST | libc::EISDIR | libc::ELOOP) => ClaimError::Occupied,
            _ => ClaimError::Io,
        });
    }
    // SAFETY: openat 成功返回新的 fd；仅在此处移交给 File。
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn verify_receipt(
    file: &File,
    directory: &File,
    basename: &CStr,
    uid: libc::uid_t,
    len: u64,
) -> Result<(), ClaimError> {
    let meta = file.metadata().map_err(|_| ClaimError::Io)?;
    if !meta.is_file()
        || meta.uid() != uid
        || meta.mode() & 0o7777 != 0o600
        || meta.nlink() != 1
        || meta.len() != len
    {
        return Err(ClaimError::Identity);
    }
    let mut entry = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: 目录 fd 和 C 字符串存活至调用完成，entry 可容纳一个 stat。
    let result = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            basename.as_ptr(),
            entry.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if result != 0 {
        return Err(ClaimError::Identity);
    }
    // SAFETY: 成功的 fstatat 已初始化 stat。
    let entry = unsafe { entry.assume_init() };
    if (entry.st_dev as u64, entry.st_ino) != (meta.dev(), meta.ino())
        || entry.st_mode != libc::S_IFREG | 0o600
        || entry.st_uid != uid
        || entry.st_nlink != 1
        || entry.st_size != len as libc::off_t
    {
        return Err(ClaimError::Identity);
    }
    Ok(())
}
