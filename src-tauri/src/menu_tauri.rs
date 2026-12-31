// 原生菜单(2026-08-09): 应用菜单(关于/检查更新/设置)+ Help(产品文档)。
// 自定义项统一 emit "menu://action" 给前端路由;PredefinedMenuItem 系统项
// 由 macOS 自动本地化,自定义项按 sys-locale 选中/英(与 locale_tauri 同源)。
//
// 结构是数据驱动:CUSTOM_ITEMS 表 + build_menu 消费。测试只锁数据表 ——
// muda 在 macOS 上构建真实 NSMenu 必须在主线程,cargo test 的工作线程会
// panic,不能对 build_menu 做结构断言。

use tauri::menu::{MenuBuilder, MenuItem, MenuItemBuilder, PredefinedMenuItem, SubmenuBuilder};

/// 自定义菜单项 id —— 前端 App.tsx listen("menu://action") 按 id 路由。
pub const MENU_ID_ABOUT: &str = "about";
pub const MENU_ID_CHECK_UPDATE: &str = "check_update";
pub const MENU_ID_SETTINGS: &str = "settings";
pub const MENU_ID_SHORTCUTS: &str = "shortcuts";
pub const MENU_ID_CHANNEL: &str = "channel";
pub const MENU_ID_AGENTS: &str = "agents";
pub const MENU_ID_QUIT_STOP_TERMINALS: &str = "quit_stop_terminals";
pub const MENU_ID_DOCS: &str = "docs";

/// 自定义菜单项定义。`menu` 是所属子菜单:"app"(  应用菜单)| "help"。
struct CustomItem {
    id: &'static str,
    zh: &'static str,
    en: &'static str,
    accelerator: Option<&'static str>,
    menu: &'static str,
}

/// 菜单项表 —— 顺序 = 菜单内展示顺序。测试锁这张表(见下方 tests)。
const CUSTOM_ITEMS: &[CustomItem] = &[
    CustomItem {
        id: MENU_ID_ABOUT,
        zh: "关于 kaya",
        en: "About kaya",
        accelerator: None,
        menu: "app",
    },
    CustomItem {
        id: MENU_ID_CHECK_UPDATE,
        zh: "检查更新…",
        en: "Check for Updates…",
        accelerator: None,
        menu: "app",
    },
    CustomItem {
        id: MENU_ID_SETTINGS,
        zh: "设置…",
        en: "Settings…",
        accelerator: Some("CmdOrCtrl+,"),
        menu: "app",
    },
    // 2026-08-23:快捷键 / IM 渠道是 Settings 内两个 tab 的菜单栏快捷入口,
    // 实现仍在 Settings,菜单只是直落对应 tab(前端 settingsInitialTab)。
    CustomItem {
        id: MENU_ID_SHORTCUTS,
        zh: "快捷键…",
        en: "Keyboard Shortcuts…",
        accelerator: None,
        menu: "app",
    },
    CustomItem {
        id: MENU_ID_CHANNEL,
        zh: "IM 渠道…",
        en: "IM Channels…",
        accelerator: None,
        menu: "app",
    },
    CustomItem {
        id: MENU_ID_AGENTS,
        zh: "Agents…",
        en: "Agents…",
        accelerator: None,
        menu: "app",
    },
    CustomItem {
        id: MENU_ID_QUIT_STOP_TERMINALS,
        zh: "退出并结束所有终端",
        en: "Quit and Stop All Terminals",
        accelerator: Some("Alt+CmdOrCtrl+Q"),
        menu: "app",
    },
    CustomItem {
        id: MENU_ID_DOCS,
        zh: "产品文档",
        en: "Documentation",
        accelerator: None,
        menu: "help",
    },
];

struct MenuText {
    edit: &'static str,
    view: &'static str,
    fullscreen: &'static str,
    window: &'static str,
    help: &'static str,
}

/// sys-locale 检测:zh → 中文,其他 → 英文。
/// PredefinedMenuItem(隐藏/退出/复制等)由 macOS 按系统语言自动渲染,不用管。
fn is_zh_locale() -> bool {
    sys_locale::get_locale()
        .map(|l| l.to_lowercase().starts_with("zh"))
        .unwrap_or(false)
}

fn menu_text() -> MenuText {
    if is_zh_locale() {
        MenuText {
            edit: "编辑",
            view: "视图",
            fullscreen: "进入全屏",
            window: "窗口",
            help: "帮助",
        }
    } else {
        MenuText {
            edit: "Edit",
            view: "View",
            fullscreen: "Enter Full Screen",
            window: "Window",
            help: "Help",
        }
    }
}

/// 构建应用菜单。macOS 上第一个子菜单自动变为应用菜单(  图标 + 应用名)。
pub fn build_menu<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> tauri::Result<tauri::menu::Menu<R>> {
    let t = menu_text();
    let zh = is_zh_locale();
    let mut app_custom: Vec<MenuItem<R>> = Vec::new();
    let mut help_custom: Vec<MenuItem<R>> = Vec::new();
    for item in CUSTOM_ITEMS {
        let text = if zh { item.zh } else { item.en };
        let mut b = MenuItemBuilder::with_id(item.id, text);
        if let Some(acc) = item.accelerator {
            b = b.accelerator(acc);
        }
        let built = b.build(app)?;
        match item.menu {
            "app" => app_custom.push(built),
            _ => help_custom.push(built),
        }
    }
    // CUSTOM_ITEMS 表保证恰好 7 个 app 项 + 1 个 help 项(测试锁定),
    // 直接用索引解包,越界即表被破坏后的 loud failure。
    let app_menu = SubmenuBuilder::new(app, "kaya")
        .item(&app_custom[0]) // about
        .item(&app_custom[1]) // check_update
        .separator()
        .item(&app_custom[2]) // settings
        .item(&app_custom[3]) // shortcuts
        .item(&app_custom[4]) // channel
        .item(&app_custom[5]) // agents
        .separator()
        .item(&PredefinedMenuItem::services(app, None)?)
        .separator()
        .item(&PredefinedMenuItem::hide(app, None)?)
        .item(&PredefinedMenuItem::hide_others(app, None)?)
        .item(&PredefinedMenuItem::show_all(app, None)?)
        .separator()
        .item(&PredefinedMenuItem::quit(app, None)?)
        .item(&app_custom[6]) // quit_stop_terminals
        .build()?;
    let edit_menu = SubmenuBuilder::new(app, t.edit)
        .item(&PredefinedMenuItem::undo(app, None)?)
        .item(&PredefinedMenuItem::redo(app, None)?)
        .separator()
        .item(&PredefinedMenuItem::cut(app, None)?)
        .item(&PredefinedMenuItem::copy(app, None)?)
        .item(&PredefinedMenuItem::paste(app, None)?)
        .separator()
        .item(&PredefinedMenuItem::select_all(app, None)?)
        .build()?;
    let view_menu = SubmenuBuilder::new(app, t.view)
        .item(&PredefinedMenuItem::fullscreen(app, Some(t.fullscreen))?)
        .build()?;
    let window_menu = SubmenuBuilder::new(app, t.window)
        .item(&PredefinedMenuItem::minimize(app, None)?)
        // macOS 上 PredefinedMenuItem::maximize 即 Zoom(绿灯放大)
        .item(&PredefinedMenuItem::maximize(app, None)?)
        // v2.0.1: 刻意【不】加 PredefinedMenuItem::close_window。它自带
        // ⌘W accelerator,会在 OS 层触发 NSWindow.performClose: →
        // close-requested,抢在 WebView keydown 之前 —— 真机上 JS 的
        // ⌘W handler(round-91 的上下文语义:焦点在 shell 关 tab,
        // 否则关 app)永远轮不到跑,keyboard-close flag 从未命中
        // (~/.kaya/logs 整个 8 月 0 次 intercept),且与 JS 侧
        // confirm 叠加成双弹窗。移除后 ⌘W 落入 WebView keydown,由
        // App.tsx 独占实现上述语义;红 X / 系统关闭仍走
        // close-requested → app 级确认,不受影响。
        .build()?;
    let help_menu = SubmenuBuilder::new(app, t.help)
        .item(&help_custom[0]) // docs
        .build()?;

    MenuBuilder::new(app)
        .items(&[&app_menu, &edit_menu, &view_menu, &window_menu, &help_menu])
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 菜单结构 tripwire:恰好 8 个自定义项;id 与导出常量一致;7 个在
    /// app 菜单、1 个(docs)在 help 菜单;settings 带 ⌘, accelerator,
    /// quit_stop_terminals 带 ⌥⌘Q accelerator。
    /// 数据表锁定即结构锁定(build_menu 是表的直接投影)。
    #[test]
    fn custom_items_table_is_the_menu_contract() {
        assert_eq!(CUSTOM_ITEMS.len(), 8, "恰好 8 个自定义菜单项");

        let ids: Vec<&str> = CUSTOM_ITEMS.iter().map(|i| i.id).collect();
        assert_eq!(
            ids,
            vec![
                MENU_ID_ABOUT,
                MENU_ID_CHECK_UPDATE,
                MENU_ID_SETTINGS,
                MENU_ID_SHORTCUTS,
                MENU_ID_CHANNEL,
                MENU_ID_AGENTS,
                MENU_ID_QUIT_STOP_TERMINALS,
                MENU_ID_DOCS
            ],
            "id 顺序 = 菜单展示顺序,变动需同步前端路由与 spec"
        );

        let app_items: Vec<_> = CUSTOM_ITEMS.iter().filter(|i| i.menu == "app").collect();
        assert_eq!(app_items.len(), 7, "app 菜单 7 个自定义项");
        let help_items: Vec<_> = CUSTOM_ITEMS.iter().filter(|i| i.menu == "help").collect();
        assert_eq!(help_items.len(), 1, "help 菜单 1 个自定义项");
        assert_eq!(help_items[0].id, MENU_ID_DOCS);

        let settings = CUSTOM_ITEMS
            .iter()
            .find(|i| i.id == MENU_ID_SETTINGS)
            .expect("settings item");
        assert_eq!(settings.accelerator, Some("CmdOrCtrl+,"), "⌘, 快捷键");

        let quit_stop = CUSTOM_ITEMS
            .iter()
            .find(|i| i.id == MENU_ID_QUIT_STOP_TERMINALS)
            .expect("quit_stop_terminals item");
        assert_eq!(
            quit_stop.accelerator,
            Some("Alt+CmdOrCtrl+Q"),
            "⌥⌘Q 退出并结束所有终端快捷键"
        );

        // 中英文案都非空(菜单文字不能裸 key)
        for i in CUSTOM_ITEMS {
            assert!(!i.zh.is_empty() && !i.en.is_empty(), "empty text: {}", i.id);
        }
    }
}
