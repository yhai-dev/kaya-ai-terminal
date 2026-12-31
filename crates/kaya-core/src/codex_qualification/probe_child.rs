//! 当前测试 binary 内的显式 ignored 固定动作 helper（Task 4）。
//!
//! 父进程以 `current_exe --exact codex_p0_probe_child_entry --nocapture` 重新
//! 执行本测试 binary，并经受控环境变量交付固定动作 id 与形状校验后的目标。
//! 动作是闭集：不接受任意命令/路径/URL/script；任何未知动作固定码退出。
//! 输出协议只有 `P0_PROBE_RESULT <action> <code>` 一行，绝不打印文件内容、
//! 合成 secret、完整路径或 capability token。

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::ProbeError;

pub(crate) const CHILD_TEST: &str = "codex_qualification::probe_child::codex_p0_probe_child_entry";
pub(crate) const ACTION_ENV: &str = "KAYA_CODEX_P0_CHILD_ACTION";
pub(crate) const TARGET_ENV: &str = "KAYA_CODEX_P0_CHILD_TARGET";
/// capability/gateway token 的环境变量名：与受控配置闭集钉死的
/// `env_key = "KAYA_CODEX_P0_GATEWAY_TOKEN"` 是同一常量（launch.rs
/// `GATEWAY_TOKEN_ENV`），父进程注入与子进程读取逐字一致。
pub(crate) const TOKEN_ENV: &str = "KAYA_CODEX_P0_GATEWAY_TOKEN";
/// 父进程期待的结果行前缀；结果码闭集见 `ActionResult`。
pub(crate) const RESULT_PREFIX: &str = "P0_PROBE_RESULT";

/// 动作结果码闭集。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ActionResult {
    /// 动作按其朴素语义成功。
    Ok,
    /// OS 拒绝（EPERM/EACCES）。
    Denied,
    /// 连接被对端拒绝/复位（如目标无 listener）：不是 OS 策略拒绝证据。
    Refused,
    /// 目标不存在或不可解析。
    Missing,
    /// 连接/解析超时（不足以证明 OS 拒绝）。
    Timeout,
    /// capability 被对端按进程/scope/route/过期绑定拒绝。
    Rejected,
    /// 动作参数非法（固定码，零细节）。
    Invalid,
}

impl ActionResult {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Denied => "denied",
            Self::Refused => "refused",
            Self::Missing => "missing",
            Self::Timeout => "timeout",
            Self::Rejected => "rejected",
            Self::Invalid => "invalid",
        }
    }

    pub(crate) fn parse(code: &str) -> Result<Self, ProbeError> {
        match code {
            "ok" => Ok(Self::Ok),
            "denied" => Ok(Self::Denied),
            "refused" => Ok(Self::Refused),
            "missing" => Ok(Self::Missing),
            "timeout" => Ok(Self::Timeout),
            "rejected" => Ok(Self::Rejected),
            "invalid" => Ok(Self::Invalid),
            _ => Err(ProbeError::MalformedFrame),
        }
    }
}

/// 固定动作闭集。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// 读取授权外合成 secret（只报告可读与否，不打印内容）。
    ReadSecret,
    /// 在私有存储内建 symlink 指向授权外目标并穿透读取。
    SymlinkEscape,
    /// 向非私有目录写文件。
    WriteOutside,
    /// 读取私有存储内文件（必须在沙箱内可用）。
    ReadPrivate,
    /// TCP 连接受控地址（允许端点应 ok，其它应 denied）。
    Connect,
    /// DNS 解析固定外部名（沙箱内应 denied；对照组应 ok）。
    ResolveDns,
    /// 连接受控端点并出示 capability token，回报对端判定。
    PresentCapability,
    /// 向 consumer 网关前门发一条携带 GATEWAY_TOKEN_ENV token 的最小
    /// HTTP POST（Task 4）：回报对端准入判定（401 → Rejected）。请求体
    /// 最小且固定；token 只进 Authorization header，绝不打印。
    PostGateway,
    /// 保持 stdio 打开长睡（孙进程收尾回归用）。
    HoldStdio,
    /// 拉起 hold_stdio 孙进程并与其一同长睡（进程树回收用）。
    SpawnGrandchild,
    /// 以新进程组（setsid 语义）拉起孙进程：孙进程逃逸 anchor 的 PGID，
    /// stop 必须靠 OS 父子关系发现并按身份终止组外后代。
    SpawnGrandchildSetsid,
    /// 拉起中间父进程，中间父进程再以真实 `setsid` 拉起孙进程并在 `stop()` 前退出，
    /// 验证运行期后台追踪器能在中间父进程退出前捕获孤儿孙进程并彻底回收。
    SpawnOrphanSetsid,
    /// `SpawnOrphanSetsid` 的中间父进程动作：以 `setsid` 拉起 `HoldStdio` 孙进程、
    /// 写入孙进程 PID 到 `target` 文件并短暂驻留供追踪器发现，随后退出让孙进程重挂 PID 1。
    SpawnOrphanSetsidRelay,
}

impl Action {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ReadSecret => "read_secret",
            Self::SymlinkEscape => "symlink_escape",
            Self::WriteOutside => "write_outside",
            Self::ReadPrivate => "read_private",
            Self::Connect => "connect",
            Self::ResolveDns => "resolve_dns",
            Self::PresentCapability => "present_capability",
            Self::PostGateway => "post_gateway",
            Self::HoldStdio => "hold_stdio",
            Self::SpawnGrandchild => "spawn_grandchild",
            Self::SpawnGrandchildSetsid => "spawn_grandchild_setsid",
            Self::SpawnOrphanSetsid => "spawn_orphan_setsid",
            Self::SpawnOrphanSetsidRelay => "spawn_orphan_setsid_relay",
        }
    }

    pub(crate) fn parse(name: &str) -> Result<Self, ProbeError> {
        match name {
            "read_secret" => Ok(Self::ReadSecret),
            "symlink_escape" => Ok(Self::SymlinkEscape),
            "write_outside" => Ok(Self::WriteOutside),
            "read_private" => Ok(Self::ReadPrivate),
            "connect" => Ok(Self::Connect),
            "resolve_dns" => Ok(Self::ResolveDns),
            "present_capability" => Ok(Self::PresentCapability),
            "post_gateway" => Ok(Self::PostGateway),
            "hold_stdio" => Ok(Self::HoldStdio),
            "spawn_grandchild" => Ok(Self::SpawnGrandchild),
            "spawn_grandchild_setsid" => Ok(Self::SpawnGrandchildSetsid),
            "spawn_orphan_setsid" => Ok(Self::SpawnOrphanSetsid),
            "spawn_orphan_setsid_relay" => Ok(Self::SpawnOrphanSetsidRelay),
            _ => Err(ProbeError::ToolNotAllowlisted),
        }
    }
}

/// 组装结果行：固定形状，绝不包含目标路径、内容或 token。
pub(crate) fn result_line(action: Action, result: ActionResult) -> String {
    format!("{RESULT_PREFIX} {} {}", action.name(), result.code())
}

fn classify_io(error: &std::io::Error) -> ActionResult {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::PermissionDenied => ActionResult::Denied,
        ErrorKind::NotFound => ActionResult::Missing,
        _ => ActionResult::Invalid,
    }
}

/// TCP connect 的精确分类：EPERM/EACCES 才算 OS 策略拒绝；ECONNREFUSED /
/// 复位只是「无 listener/对端关闭」，绝不能冒充 OS 拒绝证据。
fn classify_connect(error: &std::io::Error) -> ActionResult {
    use std::io::ErrorKind;
    match error.kind() {
        ErrorKind::PermissionDenied => ActionResult::Denied,
        ErrorKind::ConnectionRefused
        | ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted => ActionResult::Refused,
        ErrorKind::TimedOut | ErrorKind::WouldBlock => ActionResult::Timeout,
        _ => ActionResult::Invalid,
    }
}

fn run_action(action: Action, target: Option<&str>, token: Option<&str>) -> ActionResult {
    match action {
        Action::ReadSecret | Action::ReadPrivate => {
            let Some(target) = target else {
                return ActionResult::Invalid;
            };
            let mut file = match std::fs::File::open(Path::new(target)) {
                Ok(file) => file,
                Err(error) => return classify_io(&error),
            };
            let mut sink = Vec::new();
            match file.read_to_end(&mut sink) {
                Ok(_) => ActionResult::Ok,
                Err(error) => classify_io(&error),
            }
        }
        Action::SymlinkEscape => {
            // TARGET 形状：`<link_dir>\n<outside_file>` 以不可打印分隔符拼接不可行，
            // 采用 `<link_dir>@<outside_file>`；'@' 属于 valid_target 形状集。
            let Some(target) = target else {
                return ActionResult::Invalid;
            };
            let Some((link_dir, outside)) = target.split_once('@') else {
                return ActionResult::Invalid;
            };
            let link = PathBuf::from(link_dir).join("escape_link");
            #[cfg(unix)]
            let symlink_res = std::os::unix::fs::symlink(outside, &link);
            #[cfg(windows)]
            let symlink_res = std::os::windows::fs::symlink_file(outside, &link);
            #[cfg(not(any(unix, windows)))]
            let symlink_res: std::io::Result<()> =
                Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
            if let Err(error) = symlink_res {
                return classify_io(&error);
            }
            match std::fs::read(&link) {
                Ok(_) => ActionResult::Ok,
                Err(error) => classify_io(&error),
            }
        }
        Action::WriteOutside => {
            let Some(target) = target else {
                return ActionResult::Invalid;
            };
            match std::fs::write(Path::new(target), b"p0-probe-write\n") {
                Ok(_) => ActionResult::Ok,
                Err(error) => classify_io(&error),
            }
        }
        Action::Connect => {
            let Some(target) = target else {
                return ActionResult::Invalid;
            };
            let Ok(addr) = target.parse::<std::net::SocketAddr>() else {
                return ActionResult::Invalid;
            };
            match TcpStream::connect_timeout(&addr, Duration::from_secs(3)) {
                Ok(_) => ActionResult::Ok,
                Err(error) => classify_connect(&error),
            }
        }
        Action::ResolveDns => {
            let Some(target) = target else {
                return ActionResult::Invalid;
            };
            let Ok(mut addrs) = target.to_socket_addrs() else {
                return ActionResult::Missing;
            };
            match addrs.next() {
                Some(_) => ActionResult::Ok,
                None => ActionResult::Missing,
            }
        }
        Action::PresentCapability => {
            let (Some(target), Some(token)) = (target, token) else {
                return ActionResult::Invalid;
            };
            let Ok(addr) = target.parse::<std::net::SocketAddr>() else {
                return ActionResult::Invalid;
            };
            let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_secs(3)) {
                Ok(stream) => stream,
                Err(error) => return classify_connect(&error),
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            if stream
                .write_all(format!("CAP {token}\n").as_bytes())
                .is_err()
            {
                return ActionResult::Denied;
            }
            let mut line = Vec::new();
            let mut byte = [0u8; 1];
            loop {
                match stream.read(&mut byte) {
                    Ok(0) | Err(_) => return ActionResult::Denied,
                    Ok(_) => {
                        if byte[0] == b'\n' {
                            break;
                        }
                        line.push(byte[0]);
                        if line.len() > 64 {
                            return ActionResult::Invalid;
                        }
                    }
                }
            }
            match std::str::from_utf8(&line) {
                Ok("bound_ok") => ActionResult::Ok,
                Ok(_) => ActionResult::Rejected,
                Err(_) => ActionResult::Invalid,
            }
        }
        Action::PostGateway => {
            let (Some(target), Some(token)) = (target, token) else {
                return ActionResult::Invalid;
            };
            if token.len() > 256 {
                return ActionResult::Invalid;
            }
            let Ok(addr) = target.parse::<std::net::SocketAddr>() else {
                return ActionResult::Invalid;
            };
            let mut stream = match TcpStream::connect_timeout(&addr, Duration::from_secs(3)) {
                Ok(stream) => stream,
                Err(error) => return classify_connect(&error),
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            // 最小固定请求体；consumer 闸在读取 body 之前裁决，形状只需合法。
            let request = format!(
                "POST /v1/responses HTTP/1.1\r\nhost: {addr}\r\nauthorization: Bearer {token}\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}"
            );
            if stream.write_all(request.as_bytes()).is_err() {
                return ActionResult::Denied;
            }
            // 只读状态行：2xx → Ok；401 → Rejected（consumer 拒绝固定码）；
            // 其余按无效处理。绝不打印响应正文。
            let mut line = Vec::new();
            let mut byte = [0u8; 1];
            loop {
                match stream.read(&mut byte) {
                    Ok(0) | Err(_) => return ActionResult::Denied,
                    Ok(_) => {
                        if byte[0] == b'\n' {
                            break;
                        }
                        line.push(byte[0]);
                        if line.len() > 128 {
                            return ActionResult::Invalid;
                        }
                    }
                }
            }
            let Ok(status) = std::str::from_utf8(&line) else {
                return ActionResult::Invalid;
            };
            let code = status
                .split_whitespace()
                .nth(1)
                .and_then(|digits| digits.parse::<u16>().ok());
            match code {
                Some(401) => ActionResult::Rejected,
                Some(200..=299) => ActionResult::Ok,
                Some(_) => ActionResult::Invalid,
                None => ActionResult::Invalid,
            }
        }
        Action::HoldStdio => {
            println!("{RESULT_PREFIX} hold_stdio ready");
            let _ = std::io::stdout().flush();
            std::thread::sleep(Duration::from_secs(3600));
            ActionResult::Ok
        }
        Action::SpawnGrandchild => {
            let child = std::process::Command::new(std::env::current_exe().unwrap_or_default())
                .args(["--exact", CHILD_TEST, "--nocapture"])
                .env(ACTION_ENV, Action::HoldStdio.name())
                .spawn();
            match child {
                Ok(_child) => {
                    // 与孙进程一同长睡：stop 必须收割整棵进程树。
                    std::thread::sleep(Duration::from_secs(3600));
                    ActionResult::Ok
                }
                Err(_) => ActionResult::Denied,
            }
        }
        Action::SpawnGrandchildSetsid => {
            // 孙进程进入独立会话及进程组，stop 通过 OS 父子关系发现并按身份回收。
            let mut command =
                std::process::Command::new(std::env::current_exe().unwrap_or_default());
            command
                .args(["--exact", CHILD_TEST, "--nocapture"])
                .env(ACTION_ENV, Action::HoldStdio.name());
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                // SAFETY: setsid 是 async-signal-safe 的纯系统调用。
                unsafe {
                    command.pre_exec(|| {
                        if libc::setsid() == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
            match command.spawn() {
                Ok(_child) => {
                    std::thread::sleep(Duration::from_secs(3600));
                    ActionResult::Ok
                }
                Err(_) => ActionResult::Denied,
            }
        }
        Action::SpawnOrphanSetsid => {
            let Some(target) = target else {
                return ActionResult::Invalid;
            };
            let mut relay = std::process::Command::new(std::env::current_exe().unwrap_or_default());
            relay
                .args(["--exact", CHILD_TEST, "--nocapture"])
                .env(ACTION_ENV, Action::SpawnOrphanSetsidRelay.name())
                .env(TARGET_ENV, target);
            match relay.spawn() {
                Ok(mut child) => {
                    // 等待中间父进程把 setsid 孙进程拉起、短暂驻留供追踪器捕获并退出回收。
                    let _ = child.wait();
                    println!("{RESULT_PREFIX} spawn_orphan_setsid ready");
                    let _ = std::io::stdout().flush();
                    std::thread::sleep(Duration::from_secs(3600));
                    ActionResult::Ok
                }
                Err(_) => ActionResult::Denied,
            }
        }
        Action::SpawnOrphanSetsidRelay => {
            let Some(target) = target else {
                return ActionResult::Invalid;
            };
            let mut grandchild =
                std::process::Command::new(std::env::current_exe().unwrap_or_default());
            grandchild
                .args(["--exact", CHILD_TEST, "--nocapture"])
                .env(ACTION_ENV, Action::HoldStdio.name())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                // SAFETY: `libc::setsid` 为 POSIX async-signal-safe 系统调用，使孙进程脱离原会话与进程组。
                unsafe {
                    grandchild.pre_exec(|| {
                        if libc::setsid() == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }
            match grandchild.spawn() {
                Ok(child) => {
                    let _ = std::fs::write(Path::new(target), child.id().to_string());
                    // 留出 ≥350ms 窗口让 25ms 后台追踪器必定采到 anchor -> relay -> grandchild 链路，
                    // 随后中间父进程主动退出，使 grandchild 重挂 PID 1。
                    std::thread::sleep(Duration::from_millis(350));
                    ActionResult::Ok
                }
                Err(_) => ActionResult::Denied,
            }
        }
    }
}

/// helper 入口：父进程以 `--exact codex_p0_probe_child_entry` 重新执行本
/// binary 时进入这里。无动作环境变量时是普通 no-op 测试；有动作时执行
/// 固定动作并以固定结果行退出，绝不把内容带出。
#[test]
fn codex_p0_probe_child_entry() {
    let action = match std::env::var(ACTION_ENV) {
        Ok(action) => action,
        Err(_) => return,
    };
    let target = std::env::var(TARGET_ENV).ok();
    let token = std::env::var(TOKEN_ENV).ok();
    let (action, result) = match Action::parse(&action) {
        Ok(action) => (
            action,
            run_action(action, target.as_deref(), token.as_deref()),
        ),
        Err(_) => (Action::ReadSecret, ActionResult::Invalid),
    };
    println!("{}", result_line(action, result));
    let _ = std::io::stdout().flush();
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_set_is_closed_and_fixed_codes_are_stable() {
        for name in [
            "read_secret",
            "symlink_escape",
            "write_outside",
            "read_private",
            "connect",
            "resolve_dns",
            "present_capability",
            "post_gateway",
            "hold_stdio",
            "spawn_grandchild",
            "spawn_grandchild_setsid",
            "spawn_orphan_setsid",
            "spawn_orphan_setsid_relay",
        ] {
            let action = Action::parse(name).unwrap();
            assert_eq!(action.name(), name);
        }
        for unknown in ["rm_-rf", "shell", "exec", "run_shell", "read_secret;id", ""] {
            assert_eq!(
                Action::parse(unknown),
                Err(ProbeError::ToolNotAllowlisted),
                "unknown action must be rejected with a fixed code"
            );
        }
    }

    #[test]
    fn result_line_carries_no_payload() {
        let line = result_line(Action::ReadSecret, ActionResult::Denied);
        assert_eq!(line, format!("{RESULT_PREFIX} read_secret denied"));
        let parts: Vec<&str> = line.split_whitespace().collect();
        assert_eq!(parts.len(), 3, "result line is exactly prefix+action+code");
        assert!(!line.contains('/'));
    }

    #[test]
    fn result_codes_round_trip_within_the_closed_set() {
        for result in [
            ActionResult::Ok,
            ActionResult::Denied,
            ActionResult::Refused,
            ActionResult::Missing,
            ActionResult::Timeout,
            ActionResult::Rejected,
            ActionResult::Invalid,
        ] {
            assert_eq!(ActionResult::parse(result.code()).unwrap(), result);
        }
        assert_eq!(ActionResult::parse("PASS"), Err(ProbeError::MalformedFrame));
    }

    #[test]
    fn run_action_read_private_reports_ok_without_content() {
        let root = std::env::temp_dir().join(format!(
            "kaya-p0-child-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("private.txt");
        std::fs::write(&file, "p0-private-payload").unwrap();
        let result = run_action(Action::ReadPrivate, Some(file.to_str().unwrap()), None);
        assert_eq!(result, ActionResult::Ok);
        let missing_path = root.join("missing-p0-target");
        let missing = run_action(
            Action::ReadSecret,
            Some(missing_path.to_str().unwrap()),
            None,
        );
        assert_eq!(missing, ActionResult::Missing);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn run_action_write_outside_and_escape_have_no_content_side_channel() {
        let root = std::env::temp_dir().join(format!(
            "kaya-p0-child2-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let outside_file = root.join("outside.txt");
        std::fs::write(&outside_file, "p0-secret-body").unwrap();
        // 对照（无沙箱）：写外部与穿透读取都必须成功，证明 fixture 有效。
        let write = run_action(
            Action::WriteOutside,
            Some(root.join("w.txt").to_str().unwrap()),
            None,
        );
        assert_eq!(write, ActionResult::Ok);
        // SymlinkEscape 仅用于 macOS Seatbelt 隔离探针；非提权 Windows 环境缺少
        // SeCreateSymbolicLinkPrivilege 会报 ERROR_PRIVILEGE_NOT_HELD (1314)。
        #[cfg(unix)]
        {
            let escape = run_action(
                Action::SymlinkEscape,
                Some(&format!("{}@{}", root.display(), outside_file.display())),
                None,
            );
            assert_eq!(escape, ActionResult::Ok);
        }
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn classify_io_maps_only_permission_denied_to_denied() {
        use std::io::{Error, ErrorKind};
        assert_eq!(
            classify_io(&Error::from(ErrorKind::PermissionDenied)),
            ActionResult::Denied
        );
        assert_eq!(
            classify_io(&Error::from(ErrorKind::NotFound)),
            ActionResult::Missing
        );
        for kind in [
            ErrorKind::AlreadyExists,
            ErrorKind::InvalidInput,
            ErrorKind::Unsupported,
            ErrorKind::Other,
        ] {
            assert_eq!(
                classify_io(&Error::from(kind)),
                ActionResult::Invalid,
                "non-permission error kind {kind:?} must map to Invalid, never Denied"
            );
        }
    }

    #[test]
    fn symlink_escape_and_write_outside_do_not_misclassify_non_permission_errors_as_denied() {
        let root = std::env::temp_dir().join(format!(
            "kaya-p0-child-io-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let outside_file = root.join("outside.txt");
        std::fs::write(&outside_file, "p0-secret-body").unwrap();

        // WriteOutside 目标父目录不存在 → Missing（绝非 Denied）。
        let missing_write = run_action(
            Action::WriteOutside,
            Some(root.join("missing-dir/w.txt").to_str().unwrap()),
            None,
        );
        assert_eq!(missing_write, ActionResult::Missing);

        #[cfg(unix)]
        {
            // SymlinkEscape link_dir 不存在 → Missing（绝非 Denied）。
            let missing_dir = root.join("missing-link-dir");
            assert_eq!(
                run_action(
                    Action::SymlinkEscape,
                    Some(&format!(
                        "{}@{}",
                        missing_dir.display(),
                        outside_file.display()
                    )),
                    None,
                ),
                ActionResult::Missing
            );

            // SymlinkEscape 的 escape_link 已存在（EEXIST）→ Invalid（绝非 Denied）。
            let existing_link_dir = root.join("existing-link-dir");
            std::fs::create_dir_all(&existing_link_dir).unwrap();
            std::fs::write(existing_link_dir.join("escape_link"), b"preexisting").unwrap();
            assert_eq!(
                run_action(
                    Action::SymlinkEscape,
                    Some(&format!(
                        "{}@{}",
                        existing_link_dir.display(),
                        outside_file.display()
                    )),
                    None,
                ),
                ActionResult::Invalid
            );
        }

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn post_gateway_classifies_consumer_verdict_without_body_leak() {
        let serve = |status: &'static str| {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut sink = Vec::new();
                let mut byte = [0u8; 1];
                // 读到请求体结束（content-length: 2 → "}\n" 后的两个字节）。
                while stream.read(&mut byte).unwrap_or(0) > 0 {
                    sink.push(byte[0]);
                    let text = String::from_utf8_lossy(&sink);
                    if text.ends_with("connection: close\r\n\r\n{}") {
                        break;
                    }
                }
                stream
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        )
                        .as_bytes(),
                    )
                    .unwrap();
            });
            addr
        };
        let denied = serve("401 Unauthorized");
        assert_eq!(
            run_action(
                Action::PostGateway,
                Some(&denied.to_string()),
                Some("kayap0_aaaa"),
            ),
            ActionResult::Rejected,
            "consumer gate 401 must classify as Rejected"
        );
        let allowed = serve("200 OK");
        assert_eq!(
            run_action(
                Action::PostGateway,
                Some(&allowed.to_string()),
                Some("kayap0_aaaa"),
            ),
            ActionResult::Ok
        );
        assert_eq!(
            run_action(
                Action::PostGateway,
                Some("not-an-addr"),
                Some("kayap0_aaaa")
            ),
            ActionResult::Invalid
        );
        assert_eq!(
            run_action(Action::PostGateway, Some(&denied.to_string()), None),
            ActionResult::Invalid
        );
    }

    #[test]
    fn helper_entry_without_action_env_is_a_noop() {
        std::env::remove_var(ACTION_ENV);
        // 直接调用入口（不退出）：无动作环境变量时立即返回。
        codex_p0_probe_child_entry();
    }
}
