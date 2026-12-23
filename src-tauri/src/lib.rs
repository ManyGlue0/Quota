mod commands;
mod holster;
mod page;
mod prices;
mod providers;
mod secrets;
mod settings;
mod spend;
mod shell;
mod update;
mod usage;

use std::sync::{Arc, OnceLock};

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, Theme, WindowEvent};
use tauri_plugin_autostart::ManagerExt as _;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

use crate::page::Page;
use crate::settings::{Prefs, Settings, SettingsStore};
use crate::shell::Shell;
use crate::usage::Poller;

pub struct Core {
    pub prefs: Arc<Prefs>,
    pub poller: Arc<Poller>,
    pub prices: Arc<prices::Prices>,
    shell: OnceLock<Arc<Shell>>,
    pub update: update::Pending,
}

impl Core {
    pub fn shell(&self) -> &Arc<Shell> {
        self.shell.get().expect("shell installed")
    }

    /// The shell, if setup got that far.
    pub fn try_shell(&self) -> Option<&Arc<Shell>> {
        self.shell.get()
    }

    /// Opens the panel and refreshes numbers that are getting old.
    pub fn open(&self) {
        self.shell().open();
        self.poller.refresh_if_old();
    }

    /// Side effects of a settings change.
    pub fn apply_settings_change(&self, app: &AppHandle, before: &Settings, after: &Settings) {
        if before.theme != after.theme {
            apply_theme(app, &after.theme);
        }
        if before.launch_at_startup != after.launch_at_startup {
            sync_autostart(app, after.launch_at_startup);
        }
        if before.providers != after.providers || before.refresh_minutes != after.refresh_minutes {
            self.poller.apply_settings(after);
        }
        if before.pinned != after.pinned {
            self.poller.publish();
        }
        self.prices.apply_settings(before, after);
    }
}

/// The panel's window comes and goes (see page.rs): built at startup and
/// whenever it's needed again.
fn panel_page(app: &AppHandle, shell: &Arc<Shell>, prefs: &Arc<Prefs>) -> Arc<Page> {
    let (attached, detached, hidden, prefs) = (shell.clone(), shell.clone(), shell.clone(), prefs.clone());
    let page = Page::new(
        app,
        page::Config {
            label: "main",
            build: Box::new(|app| page::from_config(app, "main")),
            attach: Box::new(move |window| prepare_window(window, &attached, &prefs)),
            detach: Box::new(move || detached.detach()),
            hidden: Box::new(move || hidden.mode() == shell::Mode::Closed),
            ask: true,
        },
    );
    shell.set_page(page.clone());
    page
}

fn prepare_window(window: &tauri::WebviewWindow, shell: &Arc<Shell>, prefs: &Prefs) {
    apply_theme(window.app_handle(), &prefs.get().theme);
    match window.hwnd() {
        Ok(h) => shell.attach(h.0 as isize),
        Err(e) => return eprintln!("the panel has no window: {e}"),
    }
    let (shell, win) = (shell.clone(), window.clone());
    window.on_window_event(move |event| match event {
        WindowEvent::ThemeChanged(_) => apply_material(&win),
        WindowEvent::Focused(false) => shell.on_blur(),
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            shell.close();
        }
        _ => {}
    });
}

/// An event for the panel, kept for it while it's unloaded.
fn tell(app: &AppHandle, event: &str, payload: &str) {
    if let Some(page) = app.try_state::<Arc<Page>>() {
        page.tell(event, payload);
    }
}

fn apply_theme(app: &AppHandle, theme: &str) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.set_theme(match theme {
            "light" => Some(Theme::Light),
            "dark" => Some(Theme::Dark),
            _ => None,
        });
        apply_material(&w);
    }
}

/// Tints the frosted material for the effective (light/dark) theme.
fn apply_material(w: &tauri::WebviewWindow) {
    let dark = w.theme().map(|t| t == Theme::Dark).unwrap_or(false);
    if let Ok(hwnd) = w.hwnd() {
        if !shell::apply_material(hwnd.0 as isize, dark) {
            let tint = if dark { (28, 26, 26, 160) } else { (244, 244, 246, 160) };
            let _ = window_vibrancy::apply_blur(w, Some(tint));
        }
    }
}

fn sync_autostart(app: &AppHandle, enabled: bool) {
    // Dev builds would register target/debug; only touch autostart in release.
    if cfg!(debug_assertions) {
        return;
    }
    let al = app.autolaunch();
    let _ = if enabled { al.enable() } else { al.disable() };
}

static HOTKEY_ERROR: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub fn hotkey_error() -> Option<String> {
    HOTKEY_ERROR.lock().unwrap().clone()
}

pub fn register_hotkey(app: &AppHandle, hotkey: &str) -> Result<(), String> {
    let result = register_hotkey_inner(app, hotkey);
    *HOTKEY_ERROR.lock().unwrap() =
        result.as_ref().err().map(|_| format!("{hotkey} is already used by another app. Record a different shortcut."));
    result
}

fn register_hotkey_inner(app: &AppHandle, hotkey: &str) -> Result<(), String> {
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    if hotkey.trim().is_empty() {
        return Ok(());
    }
    gs.on_shortcut(hotkey, |app, _shortcut, event| {
        if event.state == ShortcutState::Pressed {
            if let Some(core) = app.try_state::<Arc<Core>>() {
                toggle(&core);
            }
        }
    })
    .map_err(|e| format!("Couldn't register {hotkey}: {e}"))
}

fn toggle(core: &Core) {
    match core.shell().mode() {
        shell::Mode::Closed | shell::Mode::Closing => core.open(),
        _ => core.shell().close(),
    }
}

fn open_settings(app: &AppHandle) {
    tell(app, "navigate", "settings");
    if let Some(core) = app.try_state::<Arc<Core>>() {
        core.open();
    }
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "Open Quota", true, None::<&str>)?;
    let settings = MenuItem::with_id(app, "settings", "Settings…", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Quota", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &settings, &PredefinedMenuItem::separator(app)?, &quit])?;
    TrayIconBuilder::with_id("quota")
        .icon(app.default_window_icon().cloned().expect("app icon"))
        .tooltip("Quota")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => {
                if let Some(core) = app.try_state::<Arc<Core>>() {
                    core.open();
                }
            }
            "settings" => open_settings(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                if let Some(core) = tray.app_handle().try_state::<Arc<Core>>() {
                    toggle(&core);
                }
            }
        })
        .build(app)?;
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // Launching Quota again opens it; `quota.exe --settings` opens Settings.
            if args.iter().any(|a| a == "--settings") {
                open_settings(app);
            } else if let Some(core) = app.try_state::<Arc<Core>>() {
                core.open();
            }
        }))
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec!["--autostart"])))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let handle = app.handle().clone();
            let data_dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&data_dir)?;

            let prefs = Arc::new(Prefs::new(SettingsStore::new(&data_dir)));
            let settings = prefs.get();
            let poller = Poller::new(handle.clone(), prefs.clone(), &data_dir);
            // Before the poller starts, so its first spend scan has the latest prices.
            let prices = prices::Prices::new(handle.clone(), prefs.clone(), poller.clone(), &data_dir);
            let core = Arc::new(Core {
                prefs: prefs.clone(),
                poller: poller.clone(),
                prices: prices.clone(),
                shell: OnceLock::new(),
                update: Default::default(),
            });
            app.manage(core.clone());

            // Window: real acrylic behind a transparent webview. Hidden until opened.
            let window = app.get_webview_window("main").expect("main window");
            let _ = core.shell.set(Shell::install(&handle, prefs.clone()));
            let page = panel_page(&handle, core.shell(), &prefs);
            app.manage(page.clone());
            page.adopt(&window);
            // Quota lives in Holster's dock: preview, open route, signals.
            holster::start(handle.clone(), &data_dir, &poller.snapshot(), &settings.pinned);
            poller.start();
            prices.start();

            if let Err(e) = register_hotkey(&handle, &settings.hotkey) {
                eprintln!("{e}");
            }
            sync_autostart(&handle, settings.launch_at_startup);
            build_tray(&handle)?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            page::page_state,
            page::page_ready,
            page::page_answer,
            commands::shell_state,
            commands::shell_close,
            commands::shell_set_height,
            commands::usage_snapshot,
            commands::usage_refresh,
            commands::get_settings,
            commands::update_settings,
            commands::provider_keys,
            commands::set_provider_key,
            commands::clear_provider_key,
            commands::holster_status,
            commands::app_info,
            commands::update_check,
            commands::update_install,
            commands::prices_status,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Quota")
        .run(|_, event| {
            // No window left only means the panel is unloaded. Quitting (the
            // tray) comes with an exit code.
            if let tauri::RunEvent::ExitRequested { code: None, api, .. } = event {
                api.prevent_exit();
            }
        });
}
