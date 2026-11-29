//! The EasyRazer tray helper: the part of the app that has to live in the user's session. The
//! service owns the keyboards and the engine; this process shows the tray icon, watches the
//! keyboards' wheel for it, and types where the service asks it to.
//!
//! It is never trusted with more than that: it reports wheel turns and the key repeat, and the
//! service types nothing it asks for. Whether the focused window may be typed into the service
//! learns from its own SYSTEM watcher, which no process of the user can get into.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![deny(unsafe_code)]

mod link;
mod menu;
#[allow(unsafe_code)]
mod sys;

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use easyrazer_api::dto::TrayInfo;
use easyrazer_api::{Api, Client, Options, PIPE_NAME, Role, Trust};
use easyrazer_backend::{autostart, sys as win};
use link::{Link, Ui};
use menu::{Action, Tray};

const MUTEX: &str = "Local\\EasyRazer.Tray";
/// Only the service starts the helper with this; started any other way it asks the service for one.
const RUN: &str = "--run";
const VERSION: &str = match option_env!("EASYRAZER_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};
/// How long to wait for a service that is still starting.
const SERVICE_WAIT: Duration = Duration::from_secs(60);

fn main() -> ExitCode {
    let _ = win::safe_dll_search();
    let run = std::env::args().skip(1).any(|a| a == RUN);
    let result = if run { serve() } else { ask() };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("easyrazer-tray: {e}");
            ExitCode::FAILURE
        }
    }
}

fn options(role: Role) -> Options {
    Options {
        name: PIPE_NAME.into(),
        role,
        version: VERSION.into(),
        trust: trust(),
    }
}

fn trust() -> Trust {
    // `easyrazer-service --console` for development.
    #[cfg(debug_assertions)]
    if std::env::var("EASYRAZER_SERVICE").is_ok_and(|v| v == "console") {
        return Trust::Console;
    }
    Trust::Service
}

/// A start by hand: the service decides whether a helper runs in this session, and starts one.
fn ask() -> Result<(), String> {
    let (client, _) = Client::connect(options(Role::Launcher)).map_err(|e| e.to_string())?;
    client.ensure_tray()
}

fn connect() -> Result<(Client, easyrazer_api::Notices), String> {
    let until = Instant::now() + SERVICE_WAIT;
    loop {
        match Client::connect(options(Role::Tray)) {
            Ok(connected) => return Ok(connected),
            Err(e) if Instant::now() < until && e.kind() != std::io::ErrorKind::Unsupported => {
                std::thread::sleep(Duration::from_secs(1));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

fn serve() -> Result<(), String> {
    let Ok((_held, false)) = win::create_mutex(MUTEX) else {
        return Ok(());
    };
    // An earlier app started with Windows through this value; the service starts the helper now.
    let _ = autostart::set(false);
    let thread = win::start_message_queue();
    let (client, notices) = connect()?;
    let client = Arc::new(client);
    let info = client.tray_info()?;
    let (ui, queued) = mpsc::channel();
    let link = Link::start(client.clone(), notices, ui.clone(), move || {
        sys::wake(thread)
    });
    let act = {
        let (link, ui) = (link.clone(), ui.clone());
        move |action| {
            link.act(action);
            if action == Action::Quit {
                let _ = ui.send(Ui::Leave);
            }
            sys::wake(thread);
        }
    };
    // What start-up touched is not needed again; the helper sits in memory all session.
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(3));
        win::trim_working_set();
    });
    let tray = Tray::new(&language(&info), info.tray_autostart, act).map_err(|e| e.to_string())?;
    sys::run(|| {
        while let Ok(change) = queued.try_recv() {
            match change {
                Ui::Info(info) => {
                    tray.retitle(&language(&info));
                    tray.show_autostart(info.tray_autostart);
                }
                Ui::Autostart => link.set_autostart(tray.autostart()),
                Ui::Quit => win::quit_thread(thread),
                Ui::Leave => {
                    link.leave();
                    win::quit_thread(thread);
                }
            }
        }
    });
    Ok(())
}

fn language(info: &TrayInfo) -> String {
    if info.lang.is_empty() {
        "en".into()
    } else {
        info.lang.clone()
    }
}
