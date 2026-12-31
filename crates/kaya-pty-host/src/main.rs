#[cfg(not(unix))]
fn main() {
    eprintln!("kaya-pty-host is only supported on Unix platforms");
    std::process::exit(2);
}

#[cfg(unix)]
fn main() {
    unix_main::run();
}

#[cfg(unix)]
mod unix_main {
    use kaya_pty_host::server::{HostServer, HostServerConfig};
    use kaya_pty_protocol::{HostId, HostRole};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    use std::sync::Arc;
    use std::time::Duration;

    static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

    extern "C" fn handle_stop_signal(_sig: libc::c_int) {
        STOP_REQUESTED.store(true, Relaxed);
    }

    fn install_signals_and_detach(daemonize: bool) {
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            let h = handle_stop_signal as *const () as libc::sighandler_t;
            libc::signal(libc::SIGTERM, h);
            libc::signal(libc::SIGINT, h);
            if daemonize {
                let _ = libc::setsid();
                let null_fd = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
                if null_fd >= 0 {
                    for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
                        let _ = libc::dup2(null_fd, fd);
                    }
                    if null_fd > libc::STDERR_FILENO {
                        let _ = libc::close(null_fd);
                    }
                }
            }
        }
    }

    fn parse_args() -> Result<Option<(HostServerConfig, bool)>, String> {
        let mut args = std::env::args().skip(1);
        let (mut host_id, mut ctrl, mut rt, mut term) = (None, None, None, None);
        let (mut ver, mut sha) = (env!("CARGO_PKG_VERSION").to_owned(), String::new());
        let (mut grace_ms, mut daemonize) = (5_000u64, false);
        while let Some(arg) = args.next() {
            let mut val = || args.next().ok_or_else(|| format!("missing {arg} value"));
            match arg.as_str() {
                "--version" | "-V" => {
                    println!("kaya-pty-host {}", env!("CARGO_PKG_VERSION"));
                    return Ok(None);
                }
                "--daemonize" => daemonize = true,
                "--host-id" => host_id = Some(val()?),
                "--control-dir" => ctrl = Some(PathBuf::from(val()?)),
                "--runtime-dir" => rt = Some(PathBuf::from(val()?)),
                "--terminal-dir" => term = Some(PathBuf::from(val()?)),
                "--binary-version" => ver = val()?,
                "--binary-sha256" => sha = val()?,
                "--idle-grace-ms" => {
                    grace_ms = val()?.parse().map_err(|_| "invalid --idle-grace-ms")?;
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }
        let host_id = HostId::parse(host_id.as_deref().ok_or("missing --host-id")?)
            .map_err(|_| "invalid --host-id")?;
        if !sha.is_empty() && (sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit())) {
            return Err("invalid --binary-sha256".into());
        }
        let cfg = HostServerConfig {
            host_id,
            binary_version: ver,
            binary_sha256: sha,
            control_dir: ctrl.ok_or("missing --control-dir")?,
            runtime_dir: rt.ok_or("missing --runtime-dir")?,
            terminal_dir: term.ok_or("missing --terminal-dir")?,
            idle_grace: Duration::from_millis(grace_ms.clamp(50, 300_000)),
            initial_role: HostRole::Primary,
        };
        Ok(Some((cfg, daemonize)))
    }

    pub fn run() {
        let (cfg, daemonize) = match parse_args() {
            Ok(Some(v)) => v,
            Ok(None) => return,
            Err(msg) => {
                eprintln!("kaya-pty-host: {msg}");
                std::process::exit(2);
            }
        };
        install_signals_and_detach(daemonize);
        let handle = match HostServer::start_with_shutdown(cfg, Arc::new(AtomicBool::new(false))) {
            Ok(h) => h,
            Err(code) => {
                eprintln!("kaya-pty-host: start failed ({code:?})");
                std::process::exit(1);
            }
        };
        while !handle.is_finished() {
            if STOP_REQUESTED.load(Relaxed) {
                handle.request_shutdown();
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        handle.join();
    }
}
