#[cfg(target_os = "macos")]
fn main() {
    // 只借用空 Context；被测事件循环始终使用真实 Wry runtime。
    let context = tauri::test::mock_context::<tauri::Wry, _>(tauri::test::noop_assets());
    kaya_lib::run_isolated_codex_exit_regression(context);
}

#[cfg(not(target_os = "macos"))]
fn main() {
    panic!("real exit regression requires macOS");
}
