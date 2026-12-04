pub mod bridge;
pub mod config;
pub mod probe;
pub mod setup_page;

use crate::bridge::{start_bridge, AssetSource, BridgeHandle, BridgeOptions};
use crate::config::{
    ENV_BACKEND_URL, ENV_BRIDGE_ADDR_FILE, ENV_BRIDGE_PORT, ENV_CONFIG_DIR, ENV_WEBVIEW_DATA_DIR,
};
use std::path::PathBuf;
use std::sync::Mutex;
use tauri::menu::{MenuBuilder, MenuItemBuilder, PredefinedMenuItem, SubmenuBuilder};
use tauri::{Manager, Url, WebviewUrl, WebviewWindowBuilder};

const MENU_OPEN_APP: &str = "desktop_open_app";
const MENU_BACKEND_SETUP: &str = "desktop_backend_setup";
const MENU_RELOAD: &str = "desktop_reload";

struct DesktopBridgeState {
    handle: Mutex<BridgeHandle>,
}

fn resolve_config_dir(app: &tauri::App) -> Result<PathBuf, String> {
    if let Ok(override_dir) = std::env::var(ENV_CONFIG_DIR) {
        let trimmed = override_dir.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    app.path()
        .app_config_dir()
        .map_err(|err| format!("Failed to resolve Tauri app config directory: {err}"))
}

fn resolve_fixed_bridge_port() -> Option<u16> {
    std::env::var(ENV_BRIDGE_PORT)
        .ok()
        .and_then(|v| v.trim().parse::<u16>().ok())
        .filter(|p| *p > 0)
}

fn resolve_addr_file() -> Option<PathBuf> {
    std::env::var(ENV_BRIDGE_ADDR_FILE)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn build_desktop_menu(app: &tauri::App) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    let open_app = MenuItemBuilder::with_id(MENU_OPEN_APP, "Open PocketRisu").build(app)?;
    let backend_setup =
        MenuItemBuilder::with_id(MENU_BACKEND_SETUP, "Backend Settings…").build(app)?;
    let reload = MenuItemBuilder::with_id(MENU_RELOAD, "Reload").build(app)?;
    let quit = PredefinedMenuItem::quit(app, Some("Quit"))?;

    let app_submenu = SubmenuBuilder::new(app, "PocketRisu")
        .item(&open_app)
        .item(&backend_setup)
        .separator()
        .item(&reload)
        .separator()
        .item(&quit)
        .build()?;

    let edit_submenu = SubmenuBuilder::new(app, "Edit")
        .undo()
        .redo()
        .separator()
        .cut()
        .copy()
        .paste()
        .select_all()
        .build()?;

    MenuBuilder::new(app)
        .item(&app_submenu)
        .item(&edit_submenu)
        .build()
}

fn navigate_main_window_url(app: &tauri::AppHandle, target_url: &str) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let Ok(url_json) = serde_json::to_string(target_url) else {
        return;
    };
    // Set the desktop navigation guard in the same JS turn as navigation so any
    // app beforeunload handler sees it reliably before leaving.
    let script = format!(
        "globalThis.__POCKETRISU_DESKTOP_NAVIGATING__ = true; window.location.assign({url_json});"
    );
    let _ = window.eval(&script);
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .setup(|app| {
            let config_dir = resolve_config_dir(app)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::Other, err))?;
            let env_backend_url = std::env::var(ENV_BACKEND_URL)
                .ok()
                .filter(|v| !v.trim().is_empty());

            let asset_source = if tauri::is_dev() {
                let dev_url = app
                    .config()
                    .build
                    .dev_url
                    .as_ref()
                    .map(|u| u.to_string().trim_end_matches('/').to_string())
                    .unwrap_or_else(|| "http://127.0.0.1:5174".to_string());
                AssetSource::ViteDevProxy { dev_url }
            } else {
                AssetSource::TauriBundled(app.handle().clone())
            };

            let app_version = app.package_info().version.to_string();
            let bridge_handle = tauri::async_runtime::block_on(start_bridge(BridgeOptions {
                fixed_port: resolve_fixed_bridge_port(),
                config_dir,
                env_backend_url,
                asset_source,
                app_version,
                addr_file: resolve_addr_file(),
            }))
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::Other, err))?;

            let initial_target = bridge_handle.initial_window_url();
            let initial_url = Url::parse(&initial_target)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;

            app.manage(DesktopBridgeState {
                handle: Mutex::new(bridge_handle),
            });

            let menu = build_desktop_menu(app)?;
            app.set_menu(menu)?;

            let mut window_builder =
                WebviewWindowBuilder::new(app, "main", WebviewUrl::External(initial_url))
                    .title("PocketRisu")
                    .inner_size(1280.0, 840.0)
                    .min_inner_size(420.0, 560.0)
                    .resizable(true);

            if let Ok(data_dir) = std::env::var(ENV_WEBVIEW_DATA_DIR) {
                let trimmed = data_dir.trim();
                if !trimmed.is_empty() {
                    window_builder = window_builder.data_directory(PathBuf::from(trimmed));
                }
            }

            window_builder.build()?;

            Ok(())
        })
        .on_menu_event(|app, event| match event.id().as_ref() {
            MENU_OPEN_APP => {
                let target = app
                    .try_state::<DesktopBridgeState>()
                    .and_then(|state| state.handle.lock().ok().map(|guard| {
                        if guard.has_active_app_listener() {
                            format!("{}/", guard.active_base_url())
                        } else {
                            format!("{}/__desktop/setup", guard.control_base_url())
                        }
                    }));
                if let Some(url) = target {
                    navigate_main_window_url(app, &url);
                }
            }
            MENU_BACKEND_SETUP => {
                let target = app.try_state::<DesktopBridgeState>().and_then(|state| {
                    state
                        .handle
                        .lock()
                        .ok()
                        .map(|guard| format!("{}/__desktop/setup", guard.control_base_url()))
                });
                if let Some(url) = target {
                    navigate_main_window_url(app, &url);
                }
            }
            MENU_RELOAD => {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.eval(
                        "globalThis.__POCKETRISU_DESKTOP_NAVIGATING__ = true; window.location.reload();",
                    );
                }
            }
            _ => {}
        })
        .run(tauri::generate_context!())
        .expect("error while running PocketRisu Desktop");
}
