#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![deny(unsafe_code)]

mod about;
mod app;
mod changes;
mod dev;
mod dialogs;
mod gamepad;
mod helper;
mod icons;
mod instance;
mod jobs;
mod keypath;
mod keys;
mod launch;
mod legacy;
mod lighting;
mod service;
mod session;
mod settings;
mod shell;
mod status;
mod text;
mod theme;
mod tray;
mod updates;
mod widgets;

use easyrazer_api::Api;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use easyrazer_backend::i18n;
use launch::Mode;

const ICON: &[u8] = include_bytes!("../assets/icon.png");

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match launch::mode(&args) {
        Mode::Helper(job) => std::process::exit(helper::run(job)),
        Mode::Window { hidden } if launch::high() => {
            // Nothing a Medium process can write may load into the High window.
            let _ = easyrazer_backend::sys::safe_dll_search();
            // COM would load a class Medium registered in HKCU over the system's.
            if let Err(e) = easyrazer_backend::sys::refuse_classes(&[easyrazer_backend::sys::TASKBAR_LIST]) {
                eprintln!("easyrazer: cannot refuse COM classes: {e}");
            }
            window(hidden)
        }
        Mode::Window { hidden } | Mode::Launcher { hidden } => launcher(hidden),
    }
}

/// With the service installed, the window is the service's to open; without it, it runs here.
fn launcher(hidden: bool) -> eframe::Result {
    if !easyrazer_api::service_installed() {
        return window(hidden);
    }
    if let Err(e) = launch::ask_service(hidden) {
        // A start with Windows goes quietly: nobody clicked anything to be told about.
        if hidden {
            eprintln!("easyrazer: {e}");
            std::process::exit(1);
        }
        startup_failed(i18n::system_language(&easyrazer_backend::sys::user_locale()), &e);
        std::process::exit(1);
    }
    Ok(())
}

fn window(hidden: bool) -> eframe::Result {
    // The service keeps one window per session; without it, this process does.
    let instance = if easyrazer_api::service_installed() {
        None
    } else {
        let Some(instance) = instance::acquire() else { return Ok(()) };
        Some(instance)
    };
    let (service, events) = match service::connect() {
        Ok(connected) => connected,
        Err(e) => {
            startup_failed(i18n::system_language(&easyrazer_backend::sys::user_locale()), &e);
            std::process::exit(1);
        }
    };
    let remote = service.remote();
    let service = Arc::new(service);
    let lang = service.app_settings().ok().and_then(|s| s.language).unwrap_or_else(|| "en".into());
    // Without a tray of its own, a hidden window could not be brought back.
    let shown = !hidden || remote;
    let icon = eframe::icon_data::from_png_bytes(ICON).expect("bundled icon");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("EasyRazer")
            .with_inner_size([1153.0, 923.0])
            .with_min_inner_size([1153.0, 923.0])
            .with_icon(icon.clone())
            .with_visible(shown)
            // A drop hands the window objects from another process, through proxies COM
            // also looks up in HKCU; nothing in the window takes drops anyway.
            .with_drag_and_drop(false),
        ..Default::default()
    };
    let shutdown = service.clone();
    let tray_lang = lang.clone();
    let started = Arc::new(AtomicBool::new(false));
    let created = started.clone();
    // eframe panics, not errs, when OpenGL has no usable configuration.
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| eframe::run_native(
        "EasyRazer",
        options,
        Box::new(move |cc| {
            created.store(true, Ordering::Relaxed);
            theme::install(&cc.egui_ctx);
            // The service has its own tray helper; the window has the tray only without one.
            let tray = if remote { None } else { Some(tray::Tray::new(&icon, &tray_lang, &cc.egui_ctx).map_err(|e| e.to_string())?) };
            if let Some(instance) = instance {
                instance.on_activate(cc.egui_ctx.clone());
            }
            Ok(Box::new(app::App::new(service, events, tray, &cc.egui_ctx, shown)))
        }),
    )));
    shutdown.shutdown();
    let opened = started.load(Ordering::Relaxed);
    match run {
        Ok(Err(e)) if !opened => {
            startup_failed(&lang, &e.to_string());
            Err(e)
        }
        Ok(result) => result,
        Err(panic) if !opened => {
            let text = panic.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| panic.downcast_ref::<String>().cloned()).unwrap_or_default();
            startup_failed(&lang, &text);
            std::process::exit(1);
        }
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// Built without a console, the exe would otherwise end without a word.
fn startup_failed(lang: &str, error: &str) {
    use easyrazer_backend::api::Link;
    use rfd::{MessageButtons, MessageDialog, MessageDialogResult, MessageLevel};
    let mut text = i18n::tf(lang, "startup.failed", &[("error", error)]);
    // Windows on ARM has OpenGL only through a Store package.
    let arm = cfg!(target_arch = "aarch64");
    if arm {
        text = format!("{text}\n\n{}", i18n::t(lang, "startup.glPack"));
    }
    let dialog = MessageDialog::new().set_level(MessageLevel::Error).set_title("EasyRazer").set_description(text);
    let buttons = if arm { MessageButtons::YesNo } else { MessageButtons::Ok };
    if dialog.set_buttons(buttons).show() == MessageDialogResult::Yes {
        let _ = helper::open_link(Link::GlCompatibilityPack);
    }
}
