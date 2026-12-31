use super::*;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc as std_mpsc;

const TEST_KEY: &str = "gate_receipt_test_permission";
const CHILD_PATH: &str = "KAYA_GATE_RECEIPT_TEST_CHILD_PATH";
const WAIT: Duration = Duration::from_secs(10);

fn fixture() -> (tempfile::TempDir, PathBuf, WorkStore) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("coordination/work.sqlite3");
    let store = WorkStore::open(&path).unwrap();
    store
        .conn
        .execute(
            "INSERT INTO meta(key, value) VALUES (?1, 'allowed')",
            [TEST_KEY],
        )
        .unwrap();
    (directory, path, store)
}

fn read_permission(store: &WorkStore) -> CoordinationResult<String> {
    Ok(store
        .conn
        .query_row("SELECT value FROM meta WHERE key=?1", [TEST_KEY], |row| {
            row.get(0)
        })?)
}

fn permission_receipt(store: &mut WorkStore) -> CoordinationResult<(String, GateReceipt)> {
    let mut permission = String::new();
    let receipt = store.with_gate_receipt(|view| {
        permission = read_permission(view)?;
        Ok(())
    })?;
    Ok((permission, receipt))
}

#[test]
fn cwd_receipt_expires_even_when_the_directory_value_returns() {
    use crate::agents::state_registry::{
        invalidate_observed_cwd, new_agent_state_registry, reconcile_observed_instance, seed,
        update_observed_cwd, AgentRunState,
    };

    for cwd in [None, Some("/project")] {
        let (_directory, _path, mut store) = fixture();
        let registry = new_agent_state_registry();
        seed(
            &registry,
            "pane",
            "codex",
            AgentRunState::Idle,
            String::new(),
            vec![],
            None,
        );
        reconcile_observed_instance(&registry, "pane", "codex", Some("42:1"));
        update_observed_cwd(&registry, "pane", "codex", "42:1", 1, cwd);
        let (_, receipt) = permission_receipt(&mut store).unwrap();
        let receipt = receipt.bind_cwd(&registry.lock()["pane"]);
        assert!(receipt.matches_cwd(&registry.lock()["pane"]));

        invalidate_observed_cwd(&registry, "pane");
        assert!(!receipt.matches_cwd(&registry.lock()["pane"]));
        update_observed_cwd(&registry, "pane", "codex", "42:1", 2, cwd);
        assert_eq!(registry.lock()["pane"].cwd.as_deref(), cwd);
        assert!(receipt.is_current(), "此处没有 SQL 权限变化");
        assert!(!receipt.matches_cwd(&registry.lock()["pane"]));
    }
}

#[test]
fn read_only_observation_sync_does_not_revoke_a_control_snapshot() {
    let (_directory, _path, mut store) = fixture();
    let (_, receipt) = permission_receipt(&mut store).unwrap();
    store.fence_observation_continuity(vec![]).unwrap();
    assert!(receipt.is_current(), "没有新安全事实的同步不得撤销权威快照");
    store.sync_observed_busy(vec![]).unwrap();
    assert!(receipt.is_current(), "只读确认不得制造新的数据库提交");
}

#[test]
fn committed_sql_on_the_same_connection_invalidates_a_receipt() {
    let (_directory, _path, mut store) = fixture();
    let (permission, receipt) = permission_receipt(&mut store).unwrap();
    assert_eq!(permission, "allowed");
    assert!(receipt.is_current());
    store
        .conn
        .execute("UPDATE meta SET value='revoked' WHERE key=?1", [TEST_KEY])
        .unwrap();
    assert!(!receipt.is_current());
}

#[test]
fn committed_sql_on_an_already_open_second_store_invalidates_a_receipt() {
    let (_directory, path, mut first) = fixture();
    let second = WorkStore::open(&path).unwrap();
    // 先打开第二连接再签发，保证断言核验的是 SQL commit 而非 open 的保守 bump。
    let (_, receipt) = permission_receipt(&mut first).unwrap();
    assert!(receipt.is_current());
    second
        .conn
        .execute("UPDATE meta SET value='revoked' WHERE key=?1", [TEST_KEY])
        .unwrap();
    assert!(!receipt.is_current());
    assert_eq!(read_permission(&first).unwrap(), "revoked");
}

#[test]
fn a_successful_check_cannot_write_sql_and_mint_a_receipt() {
    let (_directory, _path, mut store) = fixture();
    let result = store.with_gate_receipt(|view| {
        view.conn
            .execute("UPDATE meta SET value='revoked' WHERE key=?1", [TEST_KEY])?;
        Ok(())
    });
    assert!(matches!(result, Err(CoordinationError::WorkWriteDenied)));
    assert_eq!(read_permission(&store).unwrap(), "allowed");
    assert!(store.conn.is_autocommit());
}

fn wait_for_child_marker(lines: &std_mpsc::Receiver<String>, marker: &str) {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let line = lines
            .recv_timeout(remaining)
            .expect("child did not reach its SQL handshake");
        // libtest 在 --nocapture 下可能把 test 名称与第一条消息写在同一行。
        if line.contains(marker) {
            return;
        }
    }
}

#[test]
fn committed_sql_in_an_already_open_child_process_invalidates_a_receipt() {
    let (_directory, path, mut store) = fixture();
    let module = module_path!().split_once("::").unwrap().1;
    let helper = format!("{module}::gate_receipt_sql_child_process");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &helper, "--nocapture"])
        .env(CHILD_PATH, &path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = child.stdout.take().unwrap();
    let (send_lines, lines) = std_mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(output).lines() {
            if send_lines.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    wait_for_child_marker(&lines, "GATE_RECEIPT_SQL_READY");
    let (_, receipt) = permission_receipt(&mut store).unwrap();
    assert!(receipt.is_current());
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"commit\n")
        .unwrap();
    wait_for_child_marker(&lines, "GATE_RECEIPT_SQL_COMMITTED");
    assert!(!receipt.is_current());
    assert_eq!(read_permission(&store).unwrap(), "revoked");
    let output = child.wait_with_output().unwrap();
    reader.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn gate_receipt_sql_child_process() {
    let Some(path) = std::env::var_os(CHILD_PATH) else {
        return;
    };
    let store = WorkStore::open(Path::new(&path)).unwrap();
    println!("GATE_RECEIPT_SQL_READY");
    std::io::stdout().flush().unwrap();
    let mut command = String::new();
    std::io::stdin().read_line(&mut command).unwrap();
    assert_eq!(command, "commit\n");
    store
        .conn
        .execute("UPDATE meta SET value='revoked' WHERE key=?1", [TEST_KEY])
        .unwrap();
    println!("GATE_RECEIPT_SQL_COMMITTED");
    std::io::stdout().flush().unwrap();
}

#[test]
fn permission_snapshot_waits_for_a_commit_whose_hook_already_bumped_the_epoch() {
    let (_directory, path, mut reader) = fixture();
    let (ready_tx, ready_rx) = std_mpsc::channel();
    let (start_tx, start_rx) = std_mpsc::channel();
    let (hook_tx, hook_rx) = std_mpsc::channel();
    let (release_tx, release_rx) = std_mpsc::channel();
    let writer = std::thread::spawn(move || {
        let mut store = WorkStore::open(&path).unwrap();
        let epoch = store.gate_epoch.clone();
        store
            .conn
            .commit_hook(Some(move || {
                epoch.bump();
                hook_tx.send(()).unwrap();
                release_rx.recv_timeout(WAIT).unwrap();
                false
            }))
            .unwrap();
        ready_tx.send(()).unwrap();
        start_rx.recv_timeout(WAIT).unwrap();
        store
            .conn
            .execute("UPDATE meta SET value='revoked' WHERE key=?1", [TEST_KEY])
            .unwrap();
    });
    ready_rx.recv_timeout(WAIT).unwrap();
    let (_, before) = permission_receipt(&mut reader).unwrap();
    start_tx.send(()).unwrap();
    hook_rx.recv_timeout(WAIT).unwrap();
    assert!(!before.is_current());

    // 对照旧做法：hook 已 bump，但 WAL 还未发布，旧权限与新 epoch 可以同时被读到。
    assert_eq!(read_permission(&reader).unwrap(), "allowed");
    let unsafe_receipt = reader.gate_receipt();
    assert!(unsafe_receipt.is_current());

    let (started_tx, started_rx) = std_mpsc::channel();
    let (result_tx, result_rx) = std_mpsc::channel();
    let permission_reader = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        result_tx.send(permission_receipt(&mut reader)).unwrap();
    });
    started_rx.recv_timeout(WAIT).unwrap();
    let early = result_rx.recv_timeout(Duration::from_millis(50));
    // 无论断言是否成立，先放行 writer，避免失败用例遗留被暂停的真实提交。
    release_tx.send(()).unwrap();
    writer.join().unwrap();
    let was_blocked = matches!(&early, Err(std_mpsc::RecvTimeoutError::Timeout));
    let result = match early {
        Ok(result) => result,
        Err(std_mpsc::RecvTimeoutError::Timeout) => result_rx.recv_timeout(WAIT).unwrap(),
        Err(error) => panic!("permission reader disconnected: {error}"),
    };
    permission_reader.join().unwrap();
    assert!(
        was_blocked,
        "permission read returned while the earlier commit was unpublished"
    );
    let (permission, receipt) = result.unwrap();
    assert_eq!(permission, "revoked");
    assert!(receipt.is_current());
}
