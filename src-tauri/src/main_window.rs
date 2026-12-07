//! 主窗口的按需创建与销毁。
//!
//! 上游实现在收到 `CloseRequested` 时只调用 `window.hide()`，WebView 没有被释放，
//! WebKit 的 WebContent 渲染进程会一直挂着；配合「开机自启 + 隐藏 Dock 图标」，
//! 一个长时间不用的窗口能在几天内把渲染进程堆到 1GB 级别。
//!
//! 这里改成「关闭即销毁窗口」：WKWebView 被释放，渲染进程随之下线，
//! 需要界面时再从托盘 / 单实例激活里按原配置重建。
//!
//! 窗口参数不再硬编码，统一取自 `tauri.conf.json`（含平台覆盖文件）里的
//! `app.windows` 定义，那边只把 `create` 设成 `false`，交给这里按需创建。
//!
//! 注意：Windows 下在事件回调里同步创建 WebView 会死锁（WebView2 的已知问题），
//! Tauri 文档要求改用异步命令或独立线程。托盘图标事件、单实例激活都跑在主线程回调里，
//! 因此对外提供的入口统一是 `spawn_*` 版本，真正建窗口放到异步任务上执行。

use tauri::{AppHandle, Manager, WebviewWindow, WebviewWindowBuilder};

const MAIN_LABEL: &str = "main";

/// 给窗口挂上「关闭即销毁」的处理。
pub fn attach_close_handler(app: &AppHandle, window: &WebviewWindow) {
    let app = app.clone();
    window.on_window_event(move |event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            destroy_main_window(&app);
        }
    });
}

/// 返回已有的主窗口；不存在就按配置里的窗口定义重建一个。
///
/// 不要在事件回调里直接调用本函数，用 [`spawn_show_main_window`]。
pub fn get_or_create_main_window(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    if let Some(window) = app.get_webview_window(MAIN_LABEL) {
        return Ok(window);
    }

    let config = app
        .config()
        .app
        .windows
        .iter()
        .find(|w| w.label == MAIN_LABEL)
        .ok_or(tauri::Error::WindowNotFound)?;

    match WebviewWindowBuilder::from_config(app, config)?.build() {
        Ok(window) => {
            attach_close_handler(app, &window);
            log::info!("Main window created on demand");
            Ok(window)
        }
        Err(e) => {
            // 并发触发时另一个任务可能已经建好了窗口，直接复用。
            if let Some(window) = app.get_webview_window(MAIN_LABEL) {
                return Ok(window);
            }
            Err(e)
        }
    }
}

/// 显示主窗口，必要时先创建。
pub fn show_main_window(app: &AppHandle) {
    match get_or_create_main_window(app) {
        Ok(window) => {
            let _ = window.show();
            let _ = window.set_focus();
        }
        Err(e) => log::error!("Failed to show main window: {e}"),
    }
}

/// 在异步任务里创建并显示主窗口。
///
/// 供托盘图标事件、单实例激活这类主线程回调使用：Windows 上同步建 WebView 会死锁。
pub fn spawn_show_main_window(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        show_main_window(&app);
    });
}

/// 销毁主窗口，释放 WebView 与 WebKit 渲染进程。
pub fn destroy_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(MAIN_LABEL) {
        match window.destroy() {
            Ok(()) => log::info!("Main window destroyed, webview released"),
            Err(e) => log::error!("Failed to destroy main window: {e}"),
        }
    }
}

/// 托盘左键的显隐切换：可见就销毁，其余情况创建并显示。
pub fn toggle_main_window(app: &AppHandle) {
    match app.get_webview_window(MAIN_LABEL) {
        Some(window) if window.is_visible().unwrap_or(false) => destroy_main_window(app),
        _ => show_main_window(app),
    }
}

/// 在异步任务里做显隐切换，供托盘图标事件这类主线程回调使用。
pub fn spawn_toggle_main_window(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        toggle_main_window(&app);
    });
}
