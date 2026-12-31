//! fullscreen_watchdog — macOS 全屏 transition 后 WKWebView 几何自愈 + 诊断。
//!
//! 背景(2026-09-05 用户报告,macOS Tahoe 26.6 Beta + 外接 4K 显示器):
//! 首次打开 app 进全屏(macOS 恢复上次全屏状态)后,窗口上半屏正常、
//! 下半屏全黑;退出全屏再重新进入即恢复。本机内建屏 9 次复现(配置
//! 全屏 / 窗口化→全屏 transition / 首绘前进全屏)均未命中,JS 侧
//! (innerHeight / .app-root / xterm canvas)与 native 侧(NSWindow frame /
//! contentView / WKWebView frame / CALayer 树)几何始终一致。
//!
//! 上游同症状记录:tauri-apps/tauri#14843(webview 卡在比窗口小的尺寸,
//! 底部黑条,应用层 set_size / dispatch resize 均无效)。据此判断根因在
//! WKWebView/wry 视图-合成层与窗口 resize 的同步竞态(特定显示器/时序
//! 触发),应用层能做的是:
//!   1. transition 落定后校验 WKWebView 帧 == contentView bounds,
//!      不一致则强制 setFrame 纠正并 warn 落 app_log(自愈);
//!   2. 一致也落一条 debug 级几何快照(诊断)——用户侧再复现时
//!      app_log 里有现场证据,下一版可精准修。
//!
//! 接线:lib.rs builder `.on_window_event`(Resized + ScaleFactorChanged
//! 驱动(v3.0.9 起),去抖 900ms)+ setup 一次性 2.5s 检查(覆盖
//! 「启动即恢复全屏」无 resize 边沿的路径)。
//!
//! Windows 移植(2026-10-10):用户在 Mac 的 Windows 虚拟机(Parallels/VMware)
//! 里全屏(最大化)运行 kaya 时窗口底部显示不全,症状与 mac 版同族——
//! WebView2 controller bounds 与宿主 HWND client rect 在全屏/缩放 transition
//! 后失步(VM 分数缩放是放大器),WebView2 的 viewport 比真实可见区域高,
//! `.app-root` 底部越出可视区。前端拿到的是同一 stale 几何,改不动,只能
//! native 层修。wry 的 parent subclass proc 在 WM_SIZE 时本会把 controller
//! bounds 对齐 client rect,失步意味着该消息时序下拿到的是 transition 前
//! 的旧尺寸或消息被跳过;watchdog 在 settle 后复查兜底。设计哲学与 mac 版
//! 完全一致:几何事件(Resized + v3.0.9 起 ScaleFactorChanged)去抖
//! (~300ms)落定后校验 controller bounds 与 client
//! rect(tao `inner_size()` 是调用时现查 GetClientRect,物理像素,与
//! controller bounds 同坐标系),不一致则 `SetBounds({0,0,w,h})` 纠正,
//! 几何快照落 app_log(tag `fs-watchdog`,日志级别与字段对齐 mac 版)。
//! 判定门槛放宽为 全屏 ∨ 最大化:Windows 用户语境的「全屏」多数是最大化,
//! 而 VM 缩放下 maximize 同样复现失步。非 mac 非 win 保持 no-op。

#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// 最近一次几何事件(Resized / ScaleFactorChanged)的时间戳(ms,
/// UNIX)。去抖用:去抖窗口内的新事件作废旧检查,只保留最后一次
/// (transition 落定后的那个)。
#[cfg(any(target_os = "macos", target_os = "windows"))]
static LAST_RESIZE_MS: AtomicU64 = AtomicU64::new(0);
/// 上次观察到的 fullscreen 状态,用于检测「进入全屏」边沿。
#[cfg(any(target_os = "macos", target_os = "windows"))]
static PREV_FULLSCREEN: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "macos")]
const SETTLE_DEBOUNCE_MS: u64 = 900;
/// Windows 的窗口 transition(最大化/还原/DPI 切换)比 macOS 全屏动画快,
/// 去抖窗口相应缩短;过长会让「最大化后立刻再操作」的场景迟迟不自愈。
#[cfg(target_os = "windows")]
const SETTLE_DEBOUNCE_MS: u64 = 300;

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 纯判定:webview 帧是否需要纠正(与 contentView bounds 不一致)。
/// 单独抽出来只为可单测(native 几何 CI 无窗口可测)。
pub fn needs_heal(view_size: (f64, f64), container_size: (f64, f64)) -> bool {
    (view_size.0 - container_size.0).abs() > 0.5 || (view_size.1 - container_size.1).abs() > 0.5
}

/// 纯判定(Windows):controller bounds 与 client rect 不一致,或原点偏离
/// (0,0)。rect 为 (left, top, right, bottom),单位物理像素(WebView2
/// controller bounds 与 GetClientRect 同为物理坐标系,无需 DPI 换算)。
/// 单独抽出来只为可在 mac host 上单测 Windows 判定逻辑。
#[cfg(any(target_os = "windows", test))]
pub fn needs_heal_rect(view: (i64, i64, i64, i64), client: (i64, i64, i64, i64)) -> bool {
    view.0 != client.0
        || view.1 != client.1
        || needs_heal(
            ((view.2 - view.0) as f64, (view.3 - view.1) as f64),
            ((client.2 - client.0) as f64, (client.3 - client.1) as f64),
        )
}

/// 纯判定(Windows):client 尺寸是否可用于校验/纠正。窗口最小化时
/// GetClientRect 可能给出 0×0,此时绝不纠正(否则会把 controller
/// 压成 0×0,恢复后仍需等下一次 resize 才复原)。
#[cfg(any(target_os = "windows", test))]
pub fn client_area_usable(width: i64, height: i64) -> bool {
    width > 0 && height > 0
}

/// lib.rs `.on_window_event` 入口:关心 Resized 与 ScaleFactorChanged。
///
/// 2026-10-11(v3.0.9):补 ScaleFactorChanged —— DPI-only 变化(VM
/// 分数缩放切换 / 跨显示器拖动,像素尺寸不变只变缩放)不产生 Resized,
/// 此前完全不触发检查,是 Windows 全屏/最大化裁切残留场景的最大缺口
/// (模块头注释自认 VM 分数缩放是放大器)。
pub fn on_window_event(window: &tauri::Window, event: &tauri::WindowEvent) {
    let origin = match event {
        tauri::WindowEvent::Resized(_) => "resize-settle",
        tauri::WindowEvent::ScaleFactorChanged { .. } => "scale-factor-settle",
        _ => return,
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = (window, origin);
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        use tauri::Manager;
        let Some(w) = window.get_webview_window(window.label()) else {
            return;
        };
        LAST_RESIZE_MS.store(now_ms(), Ordering::Relaxed);
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(SETTLE_DEBOUNCE_MS)).await;
            // 期间又有更新的几何事件 → 本次检查作废,由更新的那次负责。
            let ts = LAST_RESIZE_MS.load(Ordering::Relaxed);
            if now_ms().saturating_sub(ts) < SETTLE_DEBOUNCE_MS {
                return;
            }
            #[cfg(target_os = "macos")]
            check_and_heal(&w, origin).await;
            #[cfg(target_os = "windows")]
            check_and_heal_windows(&w, origin, false).await;
        });
    }
}

/// setup 一次性检查:启动即恢复全屏时没有 resize 边沿可挂,
/// 2.5s 后(首绘 + 可能的 transition 动画落定)查一次。
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn schedule_launch_check(window: tauri::WebviewWindow) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        #[cfg(target_os = "macos")]
        check_and_heal(&window, "launch").await;
        #[cfg(target_os = "windows")]
        check_and_heal_windows(&window, "launch", false).await;
    });
}

#[cfg(target_os = "macos")]
async fn check_and_heal(window: &tauri::WebviewWindow, origin: &str) {
    let fs_now = window.is_fullscreen().unwrap_or(false);
    let entered = fs_now && !PREV_FULLSCREEN.swap(fs_now, Ordering::Relaxed);
    // 只在「全屏中」做几何校验(窗口化尺寸本来就是自由的);
    // 非全屏只更新边沿状态。
    if !fs_now {
        return;
    }

    let (tx, rx) = std::sync::mpsc::channel();
    let w = window.clone();
    if window
        .run_on_main_thread(move || {
            let _ = tx.send(read_geometry(&w));
        })
        .is_err()
    {
        // v3.0.9:此前静默 return —— 主线程事件循环不可用是严重信号,留痕。
        let _ = kaya_core::app_log::io::append_line(
            "fs-watchdog",
            "warn",
            serde_json::json!({"origin": origin, "entered": entered, "error": "run_on_main_thread dispatch failed"}),
        )
        .await;
        return;
    }
    let geo = match rx.recv() {
        Ok(g) => g,
        Err(_) => {
            let _ = kaya_core::app_log::io::append_line(
                "fs-watchdog",
                "warn",
                serde_json::json!({"origin": origin, "entered": entered, "error": "geometry probe channel closed"}),
            )
            .await;
            return;
        }
    };

    let geo_json = match &geo {
        Ok(g) => g.clone(),
        Err(e) => {
            let _ = kaya_core::app_log::io::append_line(
                "fs-watchdog",
                "warn",
                serde_json::json!({"origin": origin, "entered": entered, "error": e}),
            )
            .await;
            return;
        }
    };

    let content_h = geo_json["content_bounds"][3].as_f64().unwrap_or(0.0);
    let content_w = geo_json["content_bounds"][2].as_f64().unwrap_or(0.0);
    let wk = &geo_json["wkwebview"];
    let wk_size = (
        wk["frame"][2].as_f64().unwrap_or(0.0),
        wk["frame"][3].as_f64().unwrap_or(0.0),
    );
    let heal = !wk.is_null() && needs_heal(wk_size, (content_w, content_h));

    if heal {
        // 自愈:把 WKWebView 帧强制对齐 contentView bounds。
        let w2 = window.clone();
        let _ = window.run_on_main_thread(move || {
            force_webview_frame(&w2);
        });
    }
    // 诊断落盘:自愈 warn、进入全屏边沿 info、其余 debug ——
    // 用户侧再复现「下半屏黑」时,这份快照就是分层定位证据。
    let _ = kaya_core::app_log::io::append_line(
        "fs-watchdog",
        if heal {
            "warn"
        } else if entered {
            "info"
        } else {
            "debug"
        },
        serde_json::json!({
            "origin": origin,
            "entered": entered,
            "healed": heal,
            "geometry": geo_json,
        }),
    )
    .await;
}

/// 主线程上读取 NSWindow / contentView / WKWebView(+WKFlippedView)几何。
#[cfg(target_os = "macos")]
fn read_geometry(window: &tauri::WebviewWindow) -> Result<serde_json::Value, String> {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{NSView, NSWindow};

    let ns_win_ptr = window.ns_window().map_err(|e| e.to_string())?;
    let ns_win: &NSWindow = unsafe { &*(ns_win_ptr as *const NSWindow) };
    let f = ns_win.frame();
    let content = ns_win.contentView().ok_or("no contentView")?;
    let cb = content.bounds();

    // 递归找 WKWebView / WKFlippedView(wry 视图树:
    // contentView → WryWebViewParent → WryWebView(WKWebView 子类)
    // → WKFlippedView),记录帧 + layer bounds。
    let mut wk = serde_json::Value::Null;
    let mut flipped = serde_json::Value::Null;
    fn walk(v: &NSView, depth: usize, wk: &mut serde_json::Value, flipped: &mut serde_json::Value) {
        if depth > 5 {
            return;
        }
        let name = v.class().name().to_string_lossy().into_owned();
        if name.contains("WKWebView")
            || name.contains("WryWebView")
            || name.contains("WKFlippedView")
        {
            let f = v.frame();
            let layer_bounds = unsafe {
                let layer: *mut AnyObject = msg_send![v, layer];
                if layer.is_null() {
                    serde_json::Value::Null
                } else {
                    let lb: objc2_foundation::NSRect = msg_send![layer, bounds];
                    serde_json::json!([lb.origin.x, lb.origin.y, lb.size.width, lb.size.height])
                }
            };
            let node = serde_json::json!({
                "cls": name,
                "frame": [f.origin.x, f.origin.y, f.size.width, f.size.height],
                "layer_bounds": layer_bounds,
            });
            if name.contains("WKFlippedView") {
                *flipped = node;
            } else if wk.is_null() && (name == "WKWebView" || name.contains("WryWebView")) {
                // WryWebViewParent 先命中(含 WryWebView 子串),跳过 parent
                if !name.contains("Parent") {
                    *wk = node;
                }
            }
        }
        for s in v.subviews().iter() {
            walk(&s, depth + 1, wk, flipped);
        }
    }
    walk(&content, 0, &mut wk, &mut flipped);

    Ok(serde_json::json!({
        "win_frame": [f.origin.x, f.origin.y, f.size.width, f.size.height],
        "content_bounds": [cb.origin.x, cb.origin.y, cb.size.width, cb.size.height],
        "wkwebview": wk,
        "wkflipped": flipped,
    }))
}

/// 自愈:WKWebView 帧对齐 contentView bounds,并标脏整棵子树。
#[cfg(target_os = "macos")]
fn force_webview_frame(window: &tauri::WebviewWindow) {
    use objc2_app_kit::{NSView, NSWindow};

    let Ok(ns_win_ptr) = window.ns_window() else {
        return;
    };
    let ns_win: &NSWindow = unsafe { &*(ns_win_ptr as *const NSWindow) };
    let Some(content) = ns_win.contentView() else {
        return;
    };
    let cb = content.bounds();
    fn apply(v: &NSView, depth: usize, cb: objc2_foundation::NSRect) {
        if depth > 5 {
            return;
        }
        let name = v.class().name().to_string_lossy().into_owned();
        if name.contains("WryWebView")
            || name.contains("WKWebView")
            || name.contains("WKFlippedView")
        {
            let mut f = v.frame();
            f.origin = cb.origin;
            f.size = cb.size;
            v.setFrame(f);
            v.setNeedsDisplay(true);
        }
        for s in v.subviews().iter() {
            apply(&s, depth + 1, cb);
        }
    }
    apply(&content, 0, cb);
}

/// Windows 版几何校验:全屏 ∨ 最大化 且 settle 后,对比 WebView2 controller
/// bounds 与 client rect,不一致则 SetBounds 纠正,快照落 app_log。
/// 与 mac 版 check_and_heal 同构;所有失败路径静默降级(只记日志),
/// 绝不 panic —— 本函数跑在窗口事件驱动的后台任务里,崩掉等于炸 app。
///
/// 2026-10-11(v3.0.9):
/// - `is_verify` = heal 后的复查回合。heal 成功后 1s 复查一次(有界:
///   复查回合自身 heal 后不再排下一轮,最多连纠两次);此前 heal 是
///   fire-and-forget,SetBounds 没生效就再无纠偏机会。
/// - 三条原本静默的失败路径(with_webview 投递失败 / 读取超时 /
///   SetBounds 失败)补 warn 级 app_log —— 读取超时恰好在主线程忙死时
///   触发,正是最需要日志的场景。
#[cfg(target_os = "windows")]
async fn check_and_heal_windows(window: &tauri::WebviewWindow, origin: &str, is_verify: bool) {
    let fs_now = window.is_fullscreen().unwrap_or(false);
    let maximized = window.is_maximized().unwrap_or(false);
    let entered = fs_now && !PREV_FULLSCREEN.swap(fs_now, Ordering::Relaxed);
    // 只在「全屏 ∨ 最大化」做几何校验(普通窗口尺寸本来就是自由的,
    // 且 wry 的 subclass proc 每条 WM_SIZE 都会对齐,失步概率低)。
    if !fs_now && !maximized {
        return;
    }

    // tao 的 inner_size 在 Windows 上是调用时现查 GetClientRect(物理
    // 像素,与 controller bounds 同坐标系,VM 分数缩放下也无需换算)。
    let (client_w, client_h) = match window.inner_size() {
        Ok(s) => (s.width as i64, s.height as i64),
        Err(e) => {
            let _ = kaya_core::app_log::io::append_line(
                "fs-watchdog",
                "warn",
                serde_json::json!({"origin": origin, "entered": entered, "error": e.to_string()}),
            )
            .await;
            return;
        }
    };
    if !client_area_usable(client_w, client_h) {
        // 最小化等 0 尺寸状态:跳过,绝不纠正。
        return;
    }
    let scale_factor = window.scale_factor().unwrap_or(1.0);

    // WebView2 的 COM 调用必须在创建 controller 的 UI 线程上执行;
    // with_webview 闭包由 tauri 经事件循环投递到主线程。
    let (tx, rx) = std::sync::mpsc::channel();
    if window
        .with_webview(move |wv| {
            let _ = tx.send(read_controller_bounds(&wv));
        })
        .is_err()
    {
        let _ = kaya_core::app_log::io::append_line(
            "fs-watchdog",
            "warn",
            serde_json::json!({"origin": origin, "entered": entered, "error": "with_webview dispatch failed"}),
        )
        .await;
        return;
    }
    let view_rect = match rx.recv_timeout(std::time::Duration::from_secs(2)) {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            let _ = kaya_core::app_log::io::append_line(
                "fs-watchdog",
                "warn",
                serde_json::json!({"origin": origin, "entered": entered, "error": e}),
            )
            .await;
            return;
        }
        Err(_) => {
            // 闭包没被投递 / 主线程忙死 —— 主线程卡死的探针,必须留痕。
            let _ = kaya_core::app_log::io::append_line(
                "fs-watchdog",
                "warn",
                serde_json::json!({"origin": origin, "entered": entered, "error": "webview probe timed out (main thread busy?)"}),
            )
            .await;
            return;
        }
    };

    let client_rect = (0, 0, client_w, client_h);
    let heal = needs_heal_rect(view_rect, client_rect);
    let geometry = serde_json::json!({
        "client_size": [client_w, client_h],
        "controller_bounds": [view_rect.0, view_rect.1, view_rect.2, view_rect.3],
        "scale_factor": scale_factor,
        "fullscreen": fs_now,
        "maximized": maximized,
    });

    let mut heal_failed = false;
    if heal {
        // 自愈:controller bounds 强制对齐 client rect(与 wry subclass
        // proc 的正常维护路径同一目标,纠正后不会再触发新的 Resized,
        // 无反复纠正抖动;下一次 settle 复查必然一致)。
        // v3.0.9:SetBounds 结果回传 —— 失败落 warn(此前 `let _ =` 静默)。
        let (htx, hrx) = std::sync::mpsc::channel();
        if window
            .with_webview(move |wv| {
                let _ = htx.send(force_controller_bounds(&wv, client_w, client_h));
            })
            .is_err()
        {
            heal_failed = true;
            let _ = kaya_core::app_log::io::append_line(
                "fs-watchdog",
                "warn",
                serde_json::json!({"origin": origin, "entered": entered, "error": "with_webview dispatch failed (heal)"}),
            )
            .await;
        } else {
            match hrx.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    heal_failed = true;
                    let _ = kaya_core::app_log::io::append_line(
                        "fs-watchdog",
                        "warn",
                        serde_json::json!({"origin": origin, "entered": entered, "error": format!("SetBounds failed: {e}")}),
                    )
                    .await;
                }
                Err(_) => {
                    // 闭包没被投递 / 主线程忙死 —— 与读取探针同语义,必须
                    // 置 heal_failed + 留痕;否则诊断行报 healed:true /
                    // heal_failed:false,恰在最高价值故障场景误导取证。
                    heal_failed = true;
                    let _ = kaya_core::app_log::io::append_line(
                        "fs-watchdog",
                        "warn",
                        serde_json::json!({"origin": origin, "entered": entered, "error": "heal probe timed out (main thread busy?)"}),
                    )
                    .await;
                }
            }
        }
        // heal 后 1s 复查一次(有界:复查回合不再排下一轮)—— 覆盖
        // 「SetBounds 当时没生效 / transition 尚未落定」的残留失步。
        if !is_verify {
            schedule_verify_recheck_windows(window.clone());
        }
    }
    // 诊断落盘:自愈 warn、进入全屏边沿 info、其余 debug ——
    // 与 mac 版同一级别语义,用户侧再复现时 app_log 里有现场证据。
    let _ = kaya_core::app_log::io::append_line(
        "fs-watchdog",
        if heal {
            "warn"
        } else if entered {
            "info"
        } else {
            "debug"
        },
        serde_json::json!({
            "origin": origin,
            "entered": entered,
            "healed": heal,
            "heal_failed": heal_failed,
            "verify": is_verify,
            "geometry": geometry,
        }),
    )
    .await;
}

/// heal 后 1s 复查的调度器。必须是独立的同步 fn —— 在
/// check_and_heal_windows 体内内联 spawn 一个「await 本函数」的
/// future 会形成 Send 推断环(spawn 要求内层块 Send → 内层块 await
/// 本函数 → 本函数的 Send 又依赖体内的 spawn 调用),rustc 无法证明
/// 可 Send,Windows 编译期报 future cannot be sent between threads
/// safely(2026-10-12 v3.0.9 CI 实证;最小复现:tokio::spawn 里
/// await 自己的递归 async fn)。抽成同步调度函数后,本函数的 Send 只
/// 由自身体内的 witness 决定,环被切断。
#[cfg(target_os = "windows")]
fn schedule_verify_recheck_windows(window: tauri::WebviewWindow) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        check_and_heal_windows(&window, "heal-verify", true).await;
    });
}

/// UI 线程上读取 WebView2 controller bounds(物理像素)。
/// webview2-com 的 COM 方法返回 Result,绝不 panic。
#[cfg(target_os = "windows")]
fn read_controller_bounds(
    wv: &tauri::webview::PlatformWebview,
) -> Result<(i64, i64, i64, i64), String> {
    use windows::Win32::Foundation::RECT;
    let mut rect = RECT::default();
    unsafe { wv.controller().Bounds(&mut rect) }.map_err(|e| e.to_string())?;
    Ok((
        rect.left as i64,
        rect.top as i64,
        rect.right as i64,
        rect.bottom as i64,
    ))
}

/// 自愈(UI 线程):controller bounds 对齐 client rect {0,0,w,h}。
/// v3.0.9:返回 Result —— SetBounds 失败由调用方落 warn 级 app_log
/// (此前 `let _ =` 静默,失败后现场零痕迹)。
#[cfg(target_os = "windows")]
fn force_controller_bounds(
    wv: &tauri::webview::PlatformWebview,
    width: i64,
    height: i64,
) -> Result<(), String> {
    use windows::Win32::Foundation::RECT;
    unsafe {
        wv.controller().SetBounds(RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        })
    }
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::{client_area_usable, needs_heal, needs_heal_rect};

    #[test]
    fn heal_only_when_size_mismatch() {
        assert!(!needs_heal((1680.0, 1050.0), (1680.0, 1050.0)));
        // 亚像素噪声(0.5 容差内)不触发
        assert!(!needs_heal((1680.3, 1049.8), (1680.0, 1050.0)));
        // 用户现场形态:webview 卡在半高
        assert!(needs_heal((1680.0, 600.0), (1680.0, 1050.0)));
        assert!(needs_heal((800.0, 600.0), (1680.0, 1050.0)));
    }

    #[test]
    fn windows_heal_only_when_rect_mismatch() {
        // 一致:不纠正
        assert!(!needs_heal_rect((0, 0, 2560, 1440), (0, 0, 2560, 1440)));
        // 用户现场形态:controller viewport 比可见 client 高(底部被裁)
        assert!(needs_heal_rect((0, 0, 2560, 1600), (0, 0, 2560, 1440)));
        // viewport 偏小(底部黑条,tauri#14843 形态)
        assert!(needs_heal_rect((0, 0, 2560, 1000), (0, 0, 2560, 1440)));
        // 宽度不一致也要纠正
        assert!(needs_heal_rect((0, 0, 1280, 1440), (0, 0, 2560, 1440)));
        // 原点偏离(即使尺寸相同)也要纠正
        assert!(needs_heal_rect((8, 0, 2568, 1440), (0, 0, 2560, 1440)));
        assert!(needs_heal_rect((0, 4, 2560, 1444), (0, 0, 2560, 1440)));
    }

    #[test]
    fn windows_zero_client_area_never_usable() {
        // 最小化等 0 尺寸:不可用于校验/纠正
        assert!(!client_area_usable(0, 0));
        assert!(!client_area_usable(0, 1440));
        assert!(!client_area_usable(2560, 0));
        assert!(!client_area_usable(-1, 100));
        assert!(client_area_usable(2560, 1440));
        assert!(client_area_usable(1, 1));
    }
}
