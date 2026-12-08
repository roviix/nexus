//! 系统菜单栏（macOS 状态栏 / Windows 托盘）常驻控制。
//!
//! 解决的核心体验问题：
//! - 关掉主窗口时，本地网关继续在后台安静提供服务，不让终端里的 Claude Code / Codex 断联；
//! - 点开菜单栏图标一眼看到网关状态与监听地址，一键起停网关或直达接入与账号页；
//! - 点 Dock 图标（macOS `Reopen`）或菜单栏「打开主窗口」立即唤回界面；点「退出 Nexus」或按 `⌘Q` 才真正退出。

use crate::commands::events;
use crate::state::AppState;
use nexus_store::activity;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, Runtime};

const ID_STATUS: &str = "tray_gateway_status";
const ID_TOGGLE: &str = "tray_gateway_toggle";
const ID_OPEN_MAIN: &str = "tray_open_main";
const ID_OPEN_CONNECT: &str = "tray_open_connect";
const ID_OPEN_ACCOUNTS: &str = "tray_open_accounts";
const ID_QUIT: &str = "tray_quit";

pub struct TrayState {
    status_item: MenuItem<tauri::Wry>,
    toggle_item: MenuItem<tauri::Wry>,
    quitting: AtomicBool,
}

impl TrayState {
    pub fn is_quitting(&self) -> bool {
        self.quitting.load(Ordering::SeqCst)
    }

    pub fn mark_quitting(&self) {
        self.quitting.store(true, Ordering::SeqCst);
    }
}

fn labels_for(app: &AppHandle) -> (String, &'static str, String) {
    let Some(state) = app.try_state::<AppState>() else {
        return (
            "本地网关：初始化中…".into(),
            "开启本地网关",
            "Nexus · 本地网关".into(),
        );
    };
    match state.gateway.status() {
        Ok(st) => {
            if let Some(run) = st.running {
                (
                    format!("本地网关：运行中（{}）", run.addr),
                    "停止本地网关",
                    format!("Nexus · 网关运行中 ({})", run.addr),
                )
            } else {
                (
                    format!("本地网关：已停止（端口 {}）", st.settings.port),
                    "开启本地网关",
                    "Nexus · 本地网关已停止".into(),
                )
            }
        }
        Err(_) => ("本地网关：状态未知".into(), "开启本地网关", "Nexus".into()),
    }
}

pub fn refresh(app: &AppHandle) {
    let (status_text, toggle_text, tooltip) = labels_for(app);
    if let Some(tray_state) = app.try_state::<TrayState>() {
        let _ = tray_state.status_item.set_text(status_text);
        let _ = tray_state.toggle_item.set_text(toggle_text);
    }
    if let Some(tray) = app.tray_by_id("main-tray") {
        let _ = tray.set_tooltip(Some(tooltip));
    }
}

pub fn show_main_window<R: Runtime>(app: &AppHandle<R>, hash: Option<&str>) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
    if let Some(target_hash) = hash {
        let _ = app.emit(events::NAVIGATE_HASH, target_hash);
    }
}

pub fn install(app: &tauri::App) -> tauri::Result<()> {
    let handle = app.handle();
    let (status_text, toggle_text, tooltip) = labels_for(handle);

    let status_item = MenuItem::with_id(handle, ID_STATUS, status_text, false, None::<&str>)?;
    let toggle_item = MenuItem::with_id(handle, ID_TOGGLE, toggle_text, true, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(handle)?;
    let open_main = MenuItem::with_id(
        handle,
        ID_OPEN_MAIN,
        "打开 Nexus 主窗口",
        true,
        None::<&str>,
    )?;
    let open_connect = MenuItem::with_id(
        handle,
        ID_OPEN_CONNECT,
        "配置客户端接入…",
        true,
        None::<&str>,
    )?;
    let open_accounts = MenuItem::with_id(
        handle,
        ID_OPEN_ACCOUNTS,
        "查看账号与余量…",
        true,
        None::<&str>,
    )?;
    let sep2 = PredefinedMenuItem::separator(handle)?;
    let quit_item = MenuItem::with_id(handle, ID_QUIT, "退出 Nexus", true, Some("CmdOrCtrl+Q"))?;

    let menu = Menu::with_items(
        handle,
        &[
            &status_item,
            &toggle_item,
            &sep1,
            &open_main,
            &open_connect,
            &open_accounts,
            &sep2,
            &quit_item,
        ],
    )?;

    app.manage(TrayState {
        status_item,
        toggle_item,
        quitting: AtomicBool::new(false),
    });

    let mut builder = TrayIconBuilder::with_id("main-tray")
        .menu(&menu)
        .tooltip(tooltip)
        .show_menu_on_left_click(cfg!(target_os = "macos"))
        .on_menu_event(|app, event| match event.id().as_ref() {
            ID_OPEN_MAIN => show_main_window(app, None),
            ID_OPEN_CONNECT => show_main_window(app, Some("#connect")),
            ID_OPEN_ACCOUNTS => show_main_window(app, Some("#accounts")),
            ID_TOGGLE => {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let Some(state) = app.try_state::<AppState>() else {
                        return;
                    };
                    let currently_running = state
                        .gateway
                        .status()
                        .ok()
                        .and_then(|s| s.running)
                        .is_some();
                    let next = if currently_running {
                        let res = state.gateway.stop().await;
                        if res.is_ok() {
                            activity::info(&state.db, "gateway", None, "已从菜单栏关闭本地网关");
                        }
                        res
                    } else {
                        let proxy = state.gateway.settings().proxy_url;
                        nexus_playground::set_outbound_proxy(proxy.clone());
                        nexus_grokbot::set_outbound_proxy(proxy);
                        let res = state.gateway.start().await;
                        if let Ok(ref st) = res {
                            if let Some(ref r) = st.running {
                                activity::info(
                                    &state.db,
                                    "gateway",
                                    None,
                                    format!("已从菜单栏开启本地网关：{}", r.base_url),
                                );
                            }
                        }
                        res
                    };
                    refresh(&app);
                    if let Ok(st) = next {
                        let _ = app.emit(events::GATEWAY_CHANGED, st);
                    }
                });
            }
            ID_QUIT => {
                if let Some(ts) = app.try_state::<TrayState>() {
                    ts.mark_quitting();
                }
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if !cfg!(target_os = "macos") {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = event
                {
                    show_main_window(tray.app_handle(), None);
                }
            }
        });

    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }

    builder.build(app)?;
    Ok(())
}
