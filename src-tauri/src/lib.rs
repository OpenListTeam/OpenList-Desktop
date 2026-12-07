use std::collections::{HashMap, HashSet};

use tauri::Manager;
use tokio::time::{Duration, Instant, sleep, timeout};
use url::{Host, Url};

mod cmd;
mod conf;
mod core;
mod launch_context;
mod main_window;
mod object;
mod tray;
mod utils;

use cmd::admin_pass::{get_admin_password, reset_admin_password, set_admin_password};
use cmd::binary::get_binary_version;
use cmd::config::{load_settings, reset_settings, save_settings, save_settings_and_restart};
use cmd::firewall::{add_firewall_rule, check_firewall_rule, remove_firewall_rule};
use cmd::logs::{clear_logs, get_logs};
use cmd::macos_dock::set_dock_icon_visibility;
use cmd::openlist_core::{get_openlist_core_status, start_openlist_core, stop_openlist_core};
use cmd::os_operate::{
    get_available_versions, open_file, open_folder, open_logs_directory, open_openlist_data_dir,
    open_rclone_config_file, open_settings_file, open_url_in_browser, select_directory,
    update_tool_version,
};
use cmd::rclone_core::check_rclone_available;
use cmd::rclone_mount::{
    check_mount_status, get_mount_info_list, mount_remote, rclone_create_remote,
    rclone_delete_remote, rclone_list_config, rclone_list_remotes, rclone_update_remote,
    unmount_remote,
};
use cmd::updater::{get_current_version, is_auto_check_enabled, set_auto_check_enabled};
use object::structs::*;
use tauri::Emitter;

use crate::cmd::rclone_mount::{MountProcessInput, get_mount_process_id};
use crate::conf::rclone::RcloneMountConfig;
use crate::conf::rclone_config::RcloneConfigFile;

#[tauri::command]
async fn update_tray_menu(
    app_handle: tauri::AppHandle,
    service_running: bool,
) -> Result<(), String> {
    tray::update_tray_menu(&app_handle, service_running)
        .map_err(|e| format!("Failed to update tray menu: {e}"))
}

fn setup_background_update_checker(app_handle: &tauri::AppHandle) {
    use tauri_plugin_updater::UpdaterExt;
    let app_handle_initial = app_handle.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(300)).await;

        let app_state = app_handle_initial.state::<AppState>();
        match is_auto_check_enabled(app_state).await {
            Ok(enabled) if enabled => {
                log::info!("Performing initial background update check");
                if let Ok(updater) = app_handle_initial.updater() {
                    match updater.check().await {
                        Ok(Some(update)) => {
                            log::info!(
                                "Background check: Update available {} -> {}",
                                update.current_version,
                                update.version
                            );
                            if let Err(e) = app_handle_initial.emit(
                                "background-update-available",
                                serde_json::json!({
                                    "hasUpdate": true,
                                    "currentVersion": update.current_version,
                                    "latestVersion": update.version,
                                    "releaseNotes": update.body.unwrap_or_default(),
                                }),
                            ) {
                                log::error!(
                                    "Failed to emit background-update-available event: {e}"
                                );
                            }
                        }
                        Ok(None) => {
                            log::info!("Background check: App is up to date");
                        }
                        Err(e) => {
                            log::debug!("Background update check failed: {e}");
                        }
                    }
                }
            }
            _ => {
                log::info!("Auto-update disabled, skipping initial check");
            }
        }
    });
}

fn is_local_openlist_url(url: &str) -> bool {
    Url::parse(url)
        .map(|url| match url.host() {
            Some(Host::Domain("localhost")) => true,
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        })
        .unwrap_or(false)
}

async fn wait_for_openlist_core_ready(app_handle: &tauri::AppHandle) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(30);

    loop {
        let status = timeout(
            Duration::from_secs(2),
            get_openlist_core_status(app_handle.state()),
        )
        .await;
        if matches!(status, Ok(Ok(status)) if status.running) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("Timed out waiting for OpenList Core to become ready".into());
        }
        sleep(Duration::from_millis(500)).await;
    }
}

async fn auto_start_openlist_core_on_login(app_handle: &tauri::AppHandle) -> Result<(), String> {
    let app_state = app_handle.state::<AppState>();
    let settings = app_state
        .app_settings
        .read()
        .clone()
        .ok_or("Failed to read app settings")?;
    if settings.openlist.auto_launch {
        log::info!("Auto-start on login is enabled, starting OpenList Core process");
        match start_openlist_core(app_state.clone()).await {
            Ok(_) => {
                log::info!("OpenList Core process started successfully on login");
            }
            Err(e) => {
                log::error!("Failed to start OpenList Core process on login: {e}");
            }
        }
    } else {
        log::info!("Auto-start on login is disabled");
    }
    Ok(())
}

async fn auto_mount_rclone_remotes_on_login(app_handle: &tauri::AppHandle) -> Result<(), String> {
    let app_state = app_handle.state::<AppState>();
    let settings = app_state
        .app_settings
        .read()
        .clone()
        .ok_or("Failed to read app settings")?;

    let remotes_to_mount: Vec<RcloneMountConfig> = settings
        .rclone
        .mount_config
        .as_ref()
        .unwrap_or(&HashMap::new())
        .values()
        .filter(|config| config.should_auto_mount())
        .cloned()
        .collect();
    if remotes_to_mount.is_empty() {
        log::info!("No Rclone remotes configured for auto-mount on login");
        return Ok(());
    }
    let local_remote_names: HashSet<String> = RcloneConfigFile::load_with_custom(app_state.clone())
        .map(|config| {
            remotes_to_mount
                .iter()
                .filter(|remote| {
                    config
                        .remotes
                        .get(&remote.name)
                        .and_then(|remote| remote.options.get("url"))
                        .is_some_and(|url| is_local_openlist_url(url))
                })
                .map(|remote| remote.name.clone())
                .collect()
        })
        .unwrap_or_else(|e| {
            log::error!("Failed to load Rclone config before mounting remotes: {e}");
            remotes_to_mount
                .iter()
                .filter(|remote| is_local_openlist_url(&remote.url))
                .map(|remote| remote.name.clone())
                .collect()
        });
    let has_local_remote = !local_remote_names.is_empty();
    if !settings.openlist.auto_launch && has_local_remote {
        log::info!("Trying to auto-start OpenList Core before mounting local remotes");
        match start_openlist_core(app_state.clone()).await {
            Ok(_) => {
                log::info!(
                    "OpenList Core process started successfully before mounting local remotes"
                );
            }
            Err(e) => {
                log::error!(
                    "Failed to start OpenList Core process before mounting local remotes: {e}"
                );
            }
        }
    }
    let mut core_ready = None;
    for remote in remotes_to_mount {
        if local_remote_names.contains(&remote.name) {
            let ready = match core_ready {
                Some(ready) => ready,
                None => {
                    let ready = match wait_for_openlist_core_ready(app_handle).await {
                        Ok(()) => true,
                        Err(e) => {
                            log::error!("OpenList Core is not ready for local auto-mounts: {e}");
                            false
                        }
                    };
                    core_ready = Some(ready);
                    ready
                }
            };
            if !ready {
                log::error!(
                    "Skipping local rclone remote '{}' because OpenList Core is not ready",
                    remote.name
                );
                continue;
            }
        }
        log::info!(
            "Auto-mount on login is enabled for remote '{}', attempting to mount",
            remote.name
        );
        let mut args = vec![
            format!(
                "{}:{}",
                remote.name,
                remote.volume_name.as_deref().unwrap_or("")
            ),
            remote.mount_point.as_deref().unwrap_or("").to_string(),
        ];
        if let Some(extra_flags) = &remote.extra_flags {
            args.extend(extra_flags.clone());
        }
        let id = get_mount_process_id(&remote.name);
        let create_remote_config = MountProcessInput {
            id: id.clone(),
            name: id.clone(),
            args,
            network_mode: remote.network_mode.unwrap_or(false),
        };
        match mount_remote(create_remote_config, app_state.clone()).await {
            Ok(_) => {
                log::info!(
                    "Rclone remote '{}' mounted successfully on login",
                    remote.name
                );
            }
            Err(e) => {
                log::error!(
                    "Failed to mount rclone remote '{}' on login: {e}",
                    remote.name
                );
            }
        }
    }

    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app_state = AppState::new();
    log::info!("Starting {}...", utils::path::APP_ID);

    #[cfg(target_os = "linux")]
    {
        unsafe { std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1") };
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            // 该回调在 Windows 上跑在 WndProc（主线程）里，不能同步创建 WebView。
            main_window::spawn_show_main_window(app);
        }))
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            // 自启拉起时带上标记参数，用来区分「登录自启」和「用户手动打开」。
            Some(vec![launch_context::AUTOSTART_ARG]),
        ))
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(app_state)
        .invoke_handler(tauri::generate_handler![
            // OpenList Core management
            start_openlist_core,
            stop_openlist_core,
            get_openlist_core_status,
            // Rclone availability check
            check_rclone_available,
            // Rclone remotes configuration (direct file management)
            rclone_list_config,
            rclone_list_remotes,
            rclone_create_remote,
            rclone_update_remote,
            rclone_delete_remote,
            // Rclone mount process management
            mount_remote,
            unmount_remote,
            check_mount_status,
            get_mount_info_list,
            // File operations
            open_file,
            open_folder,
            open_logs_directory,
            open_openlist_data_dir,
            open_rclone_config_file,
            open_settings_file,
            open_url_in_browser,
            // Settings
            save_settings,
            save_settings_and_restart,
            load_settings,
            reset_settings,
            // Logs
            get_logs,
            clear_logs,
            get_admin_password,
            reset_admin_password,
            set_admin_password,
            // Binary management
            get_binary_version,
            select_directory,
            get_available_versions,
            update_tool_version,
            // Tray
            update_tray_menu,
            // macOS dock
            set_dock_icon_visibility,
            // Firewall
            check_firewall_rule,
            add_firewall_rule,
            remove_firewall_rule,
            get_current_version,
            set_auto_check_enabled,
            is_auto_check_enabled
        ])
        .setup(|app| {
            let app_handle = app.app_handle();

            utils::path::get_app_logs_dir()?;
            utils::init_log::init_log()?;
            #[cfg(target_os = "windows")]
            if let Err(e) = utils::path::migrate_legacy_data_dir() {
                log::warn!("Failed to migrate legacy data: {e}");
            }
            utils::path::get_app_config_dir()?;
            let settings = conf::config::MergedSettings::load().unwrap_or_default();
            // 「启动时显示窗口」只对登录自启生效。用户自己打开应用时必须看到界面：
            // 主窗口关闭后会被销毁，若此时不建窗口，点程序坞图标也没有任何反应。
            let launched_by_autostart = launch_context::launched_by_autostart();
            let show_window = if launched_by_autostart {
                settings.app.show_window_on_startup.unwrap_or(true)
            } else {
                true
            };
            log::info!(
                "Launch context: autostart={launched_by_autostart}, show_window_on_startup={show_window}"
            );

            // Apply macOS dock icon visibility setting
            #[cfg(target_os = "macos")]
            {
                let hide_dock_icon = settings.app.hide_dock_icon.unwrap_or(false);
                if hide_dock_icon {
                    if let Err(e) =
                        app_handle.set_activation_policy(tauri::ActivationPolicy::Accessory)
                    {
                        log::error!("Failed to set activation policy: {e}");
                    } else {
                        log::info!("macOS dock icon hidden on startup (tray-only mode)");
                    }
                }
            }

            let app_state = app.state::<AppState>();
            if let Err(e) = app_state.init(app_handle) {
                log::error!("Failed to initialize app state: {e}");
                return Err(Box::new(std::io::Error::other(format!(
                    "App state initialization failed: {e}"
                ))));
            }
            if let Err(e) = tray::create_tray(app_handle) {
                log::error!("Failed to create system tray: {e}");
            } else {
                log::info!("System tray created successfully");
            }

            setup_background_update_checker(app_handle);
            let app_handle_clone = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                match auto_start_openlist_core_on_login(&app_handle_clone).await {
                    Ok(_) => {
                        log::info!("Auto-start openlist core task completed");
                        if let Err(e) = auto_mount_rclone_remotes_on_login(&app_handle_clone).await
                        {
                            log::error!("Failed to auto-mount rclone remotes on login: {}", e);
                        }
                    }
                    Err(e) => {
                        log::error!("Auto-start OpenList Core on login failed: {}", e);
                    }
                }
            });
            if show_window {
                match main_window::get_or_create_main_window(app_handle) {
                    Ok(window) => {
                        let _ = window.show();
                        log::info!("Main window shown on startup based on user preference");
                    }
                    Err(e) => log::error!("Failed to create main window on startup: {e}"),
                }
            } else {
                log::info!("Main window skipped on startup (tray-only mode)");
            }

            log::info!("OpenList Desktop initialized successfully");
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app_handle, event| {
            match event {
                // 主窗口销毁后不要退出进程：应用要留在托盘里。
                // 只有 app.exit() / app.restart() 这类显式退出（带 code）才真正结束。
                tauri::RunEvent::ExitRequested {
                    api, code: None, ..
                } => api.prevent_exit(),
                // 点程序坞图标、或在访达里再次打开时重建窗口。
                // 窗口已经被销毁，不处理这个事件就再也叫不出界面了。
                #[cfg(target_os = "macos")]
                tauri::RunEvent::Reopen { .. } => main_window::spawn_show_main_window(_app_handle),
                _ => {}
            }
        });
}

#[cfg(test)]
mod tests {
    use super::is_local_openlist_url;

    #[test]
    fn identifies_local_openlist_urls() {
        for url in [
            "http://localhost:5244/dav/1",
            "https://127.0.0.1:5244/dav/1",
            "http://[::1]:5244/dav/1",
        ] {
            assert!(is_local_openlist_url(url));
        }
    }

    #[test]
    fn rejects_remote_openlist_urls() {
        for url in [
            "https://openlist.example.com/dav/1",
            "http://192.168.1.10:5244/dav/1",
            "not a url",
        ] {
            assert!(!is_local_openlist_url(url));
        }
    }
}
