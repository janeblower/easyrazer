//! The helper's talk with the service: what it reports, and what it does when told.

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use easyrazer_api::dto::{TrayInfo, UnitInfo};
use easyrazer_api::{Api, Client, Event, Helper, Notice, Notices, TrayCmd};
use easyrazer_backend::{fallback, focus, sys, wheel};
use razer_core::devices;
use razer_core::hid::Unit;

use crate::menu::Action;

/// What the message loop has to do with the tray icon.
pub enum Ui {
    Info(TrayInfo),
    /// The item flipped; the service is told.
    Autostart,
    /// The service ended or asks the helper to end.
    Quit,
    /// The user picked Quit.
    Leave,
}

pub struct Link {
    client: Arc<Client>,
    ui: Sender<Ui>,
    /// What the service was last told of the focused window.
    blocked: Mutex<bool>,
    wake: Box<dyn Fn() + Send + Sync>,
}

impl Link {
    /// Reports focus and wheel turns to the service and acts on what it sends, until the
    /// helper ends. `wake` makes the message loop look at what was queued for it.
    pub fn start(
        client: Arc<Client>,
        notices: Notices,
        ui: Sender<Ui>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Arc<Self> {
        let link = Arc::new(Self {
            client,
            ui,
            blocked: Mutex::new(false),
            wake: Box::new(wake),
        });
        let turns = link.clone();
        wheel::on_turn(move |unit, notches| {
            let notches = notches.clamp(-wheel::MAX_NOTCHES, wheel::MAX_NOTCHES) as i8;
            turns.client.helper(Helper::Wheel { unit, notches });
        });
        link.report();
        let (focus, hear) = (link.clone(), link.clone());
        std::thread::spawn(move || {
            for blocked in focus::watch() {
                *focus.blocked.lock().unwrap_or_else(|e| e.into_inner()) = blocked;
                focus.client.helper(Helper::Focus { blocked });
            }
        });
        std::thread::spawn(move || hear.listen(&notices));
        link
    }

    /// Tells the service what it needs to know of this session; again after each reconnect.
    fn report(&self) {
        let (delay, speed) = sys::keyboard_repeat(1, 31);
        self.client.helper(Helper::Repeat {
            delay: delay.min(3) as u8,
            speed: speed.min(31) as u8,
        });
        let blocked = *self.blocked.lock().unwrap_or_else(|e| e.into_inner());
        self.client.helper(Helper::Focus { blocked });
    }

    fn listen(&self, notices: &Notices) {
        while let Some(notice) = notices.recv() {
            match notice {
                Notice::Tray(cmd) => self.tray(cmd),
                Notice::Event(Event::LanguageChanged) => self.refresh(),
                Notice::Event(Event::Shutdown { .. }) | Notice::Incompatible { .. } => {
                    self.send(Ui::Quit)
                }
                // Without the service a swallowed notch would be lost.
                Notice::Disconnected => wheel::watch(Vec::new()),
                Notice::Reconnected { .. } => {
                    self.report();
                    self.refresh();
                }
                Notice::Event(_) => {}
            }
        }
    }

    fn tray(&self, cmd: TrayCmd) {
        match cmd {
            TrayCmd::Keys(out) => fallback::type_out(&out),
            TrayCmd::Lock => sys::lock_workstation(),
            TrayCmd::WheelUnits(list) => wheel::watch(units(&list)),
            TrayCmd::Quit => self.send(Ui::Quit),
        }
    }

    /// Tells the service the end is on purpose, so it does not start the helper again.
    pub fn leave(&self) {
        let _ = self.client.tray_quit();
    }

    fn refresh(&self) {
        if let Ok(info) = self.client.tray_info() {
            self.send(Ui::Info(info));
        }
    }

    fn send(&self, change: Ui) {
        let _ = self.ui.send(change);
        (self.wake)();
    }

    /// A menu pick that needs the service.
    pub fn act(self: &Arc<Self>, action: Action) {
        match action {
            Action::Open => {
                let link = self.clone();
                std::thread::spawn(move || link.open());
            }
            Action::Autostart => self.send(Ui::Autostart),
            Action::Quit => {}
        }
    }

    fn open(&self) {
        // The service may wake a window already open before it answers.
        sys::allow_foreground();
        if let Ok(opened) = self.client.open_window() {
            sys::allow_foreground_to(opened.pid);
        }
    }

    pub fn set_autostart(self: &Arc<Self>, on: bool) {
        let link = self.clone();
        std::thread::spawn(move || {
            // Whatever came of it, the menu shows what the service holds.
            let _ = link.client.set_tray_autostart(on);
            link.refresh();
        });
    }
}

/// The keyboards the service names, under its numbers; one this build does not know cannot be
/// told from other devices by Raw Input and is left out.
pub fn units(list: &[UnitInfo]) -> Vec<(u64, Unit)> {
    list.iter()
        .filter_map(|u| {
            Some((
                u.id,
                Unit {
                    spec: devices::by_pid(u.pid)?,
                    container: u.container.clone(),
                },
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_keep_the_services_numbers_and_skip_unknown_models() {
        let known = UnitInfo {
            id: 7,
            pid: 0x0266,
            container: Some("{C}".into()),
        };
        let unknown = UnitInfo {
            id: 8,
            pid: 0xFFFF,
            container: None,
        };
        let list = units(&[known, unknown]);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].0, 7);
        assert_eq!(list[0].1.container.as_deref(), Some("{C}"));
    }
}
