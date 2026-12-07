//! 判断本次进程是不是被「开机/登录自启」拉起来的。
//!
//! 主窗口在关闭时会被销毁以释放 WebView 渲染进程，所以启动时是否显示窗口
//! 必须只影响自启场景：用户自己点程序坞图标 / 在访达里打开时，一定要看到界面。

/// 自启 plist 里写入的参数标记，见 `run()` 里的 autostart 插件初始化。
pub const AUTOSTART_ARG: &str = "--autostart";

/// 是否由自启机制拉起。
pub fn launched_by_autostart() -> bool {
    if std::env::args().any(|arg| arg == AUTOSTART_ARG) {
        return true;
    }

    // 兼容本次改动之前就注册好的自启 plist（里面没有 `--autostart`）。实测三种启动方式：
    // - launchd 任务拉起：XPC_SERVICE_NAME 是任务标签，如 `OpenList-Desktop`
    // - 程序坞 / 访达 / open -a：`application.<bundle-id>.<pid>.<pid>`
    // - 终端里直接跑二进制：`0`
    #[cfg(target_os = "macos")]
    if let Ok(value) = std::env::var("XPC_SERVICE_NAME") {
        return value != "0" && !value.starts_with("application.");
    }

    false
}
