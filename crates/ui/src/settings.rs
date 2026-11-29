//! The Settings tab: the app, the keyboard, the gamepad driver and the developer switches.

use std::time::{Duration, Instant};

use easyrazer_api::Api;
use easyrazer_api::dto::KeyPath;
use easyrazer_backend::api::AppSettings;
use easyrazer_backend::i18n;
use easyrazer_backend::settings::CloseAction;
use egui::{RichText, Stroke, Ui};

use crate::app::{App, Tab};
use crate::dialogs::Dialog;
use crate::gamepad::{self, DriverOp};
use crate::icons::{self, Icon};
use crate::keypath::Action;
use crate::text::VERSION;
use crate::{theme, widgets};

/// The settings as last read; read again after every change and on `SettingsChanged`.
pub fn reload(app: &mut App) {
    app.settings_asked = true;
    app.jobs.run(|b| b.app_settings(), |app, r| {
        app.settings_asked = false;
        match r {
            Ok(s) => {
                let dev_mode = s.dev_mode;
                crate::gamepad::set_available(s.gamepad);
                app.settings_view = Some(s);
                app.sync_subscription(dev_mode);
                crate::dev::on_settings(app);
            }
            Err(e) => app.settings_message = e,
        }
    });
}

/// Runs a setting change and reads the settings back, whatever came of it.
fn set(app: &mut App, change: impl FnOnce(&crate::service::Service) -> Result<(), String>) {
    app.settings_message = change(app.jobs.service()).err().unwrap_or_default();
    reload(app);
}

/// Room for a switch on the right of a row, and for a drop-down or a button.
const SWITCH: f32 = 50.0;
const WIDE: f32 = 190.0;

/// A card with its title; `outline` marks the developer switches apart.
fn block(ui: &mut Ui, title: &str, color: egui::Color32, outline: Option<egui::Color32>, add: impl FnOnce(&mut Ui)) {
    let frame = egui::Frame::new().fill(theme::PANEL).corner_radius(theme::RADIUS).inner_margin(egui::Margin::symmetric(16, 12));
    let frame = match outline {
        Some(c) => frame.stroke(Stroke::new(1.0, c)),
        None => frame,
    };
    frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.label(RichText::new(title.to_uppercase()).size(11.0).strong().color(color));
        add(ui);
    });
}

/// A row with its title and a muted line under it, the control on the right in `control_width`.
fn row(ui: &mut Ui, title: &str, desc: Option<&str>, control_width: f32, control: impl FnOnce(&mut Ui)) {
    ui.separator();
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_width(ui.available_width() - control_width);
            ui.label(title);
            if let Some(d) = desc {
                ui.add(egui::Label::new(RichText::new(d).small().color(theme::MUTED)).wrap());
            }
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), control);
    });
}

fn switch(ui: &mut Ui, on: bool, enabled: bool) -> Option<bool> {
    let mut v = on;
    widgets::toggle(ui, &mut v, "", enabled).changed().then_some(v)
}

pub fn ui(app: &mut App, ui: &mut Ui) {
    if app.settings_view.is_none() && !app.settings_asked {
        reload(app);
    }
    let Some(s) = app.settings_view.clone() else { return };
    if !app.settings_message.is_empty() {
        ui.label(RichText::new(&app.settings_message).color(theme::ERROR));
    }
    // Two columns of blocks, so the tab fits the window the Actuation tab sets.
    let gap = ui.spacing().item_spacing.y;
    let width = (ui.available_width() - gap) / 2.0;
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        let column = |ui: &mut Ui, add: &mut dyn FnMut(&mut Ui)| {
            ui.allocate_ui_with_layout(egui::vec2(width, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                ui.set_width(width);
                ui.spacing_mut().item_spacing.y = gap;
                add(ui);
            });
        };
        column(ui, &mut |ui| {
            block(ui, &app.t("settings.groups.app"), theme::MUTED, None, |ui| app_group(app, ui, &s));
            block(ui, &app.t("settings.groups.updates"), theme::MUTED, None, |ui| updates_group(app, ui, &s));
            block(ui, &app.t("settings.groups.dev"), theme::WARN, Some(theme::WRITE_LINE), |ui| dev_group(app, ui, &s));
        });
        column(ui, &mut |ui| {
            block(ui, &app.t("settings.groups.keyboard"), theme::MUTED, None, |ui| keyboard_group(app, ui, &s));
            if crate::gamepad::available() {
                block(ui, &app.t("settings.groups.gamepad"), theme::MUTED, None, |ui| driver_group(app, ui));
            }
        });
    });
}

fn app_group(app: &mut App, ui: &mut Ui, s: &AppSettings) {
    let current = s.language.clone().unwrap_or_else(|| app.lang.clone());
    row(ui, &app.t("settings.language"), None, WIDE, |ui| {
        let languages = i18n::languages();
        let name = languages.iter().find(|(c, _)| *c == current).map_or(current.clone(), |(_, n)| n.clone());
        egui::ComboBox::from_id_salt("language").selected_text(name).width(180.0).show_ui(ui, |ui| {
            for (code, name) in &languages {
                if ui.selectable_label(*code == current, name).clicked() {
                    let code = code.to_string();
                    set(app, move |b| b.set_language(code));
                }
            }
        });
    });
    let actions = [(CloseAction::Ask, app.t("settings.ask")), (CloseAction::Tray, app.t("settings.tray")), (CloseAction::Exit, app.t("settings.exit"))];
    // Closing the window with the service only ends it: there is nothing to choose.
    if app.tray.is_some() {
        close_row(app, ui, s, &actions);
    }
    row(ui, &app.t("settings.autostart"), Some(&app.t("settings.hints.autostart")), SWITCH, |ui| {
        if let Some(on) = switch(ui, app.autostart_on(), true) {
            app.settings_message = app.set_autostart(on).err().unwrap_or_default();
        }
    });
}

fn close_row(app: &mut App, ui: &mut Ui, s: &AppSettings, actions: &[(CloseAction, String)]) {
    row(ui, &app.t("settings.onClose"), Some(&app.t("settings.hints.onClose")), WIDE, |ui| {
        let shown = actions.iter().find(|(a, _)| *a == s.close_action).map_or(String::new(), |(_, t)| t.clone());
        egui::ComboBox::from_id_salt("close").selected_text(shown).width(180.0).show_ui(ui, |ui| {
            for (a, text) in actions {
                if ui.selectable_label(*a == s.close_action, text).clicked() {
                    let a = *a;
                    set(app, move |b| b.set_close_action(a));
                }
            }
        });
    });
}

fn updates_group(app: &mut App, ui: &mut Ui, s: &AppSettings) {
    row(ui, &app.t("updates.auto"), Some(&app.t("updates.autoHint")), SWITCH, |ui| {
        if let Some(on) = switch(ui, s.check_updates, true) {
            set(app, move |b| b.set_check_updates(on));
        }
    });
    let status = crate::updates::status(app);
    row(ui, &app.tf("updates.version", &[("version", VERSION)]), status.as_deref(), WIDE, |ui| {
        let checking = crate::updates::checking(app);
        if widgets::button(ui, app.t(if checking { "updates.checking" } else { "updates.check" }), !checking).clicked() {
            crate::updates::check(app);
        }
    });
}

fn keyboard_group(app: &mut App, ui: &mut Ui, s: &AppSettings) {
    row(ui, &app.t("settings.watchSynapse"), Some(&app.t("settings.hints.watchSynapse")), SWITCH, |ui| {
        if let Some(on) = switch(ui, s.watch_synapse, true) {
            set(app, move |b| b.set_watch_synapse(on));
        }
    });
    row(ui, &app.t("settings.confirmWrite"), Some(&app.t("settings.hints.confirmWrite")), SWITCH, |ui| {
        if let Some(on) = switch(ui, s.confirm_write, true) {
            set(app, move |b| b.set_confirm_write(on));
        }
    });
    row(ui, &app.t("settings.wheelVolume"), Some(&app.t("settings.hints.wheelVolume")), SWITCH, |ui| {
        if let Some(on) = switch(ui, s.wheel_volume, true) {
            // Turning it off joins the hook thread, which must not stall the window.
            app.jobs.run(move |b| b.set_wheel_volume(on), |app, r| {
                app.settings_message = r.err().unwrap_or_default();
                reload(app);
            });
        }
    });
    key_path_row(app, ui);
}

/// The way keys reach Windows, asked again every second while the settings are on screen: it
/// moves without an event, by the status poll, a failed claim or a retry.
#[derive(Default)]
pub struct KeyPathPoll {
    path: Option<KeyPath>,
    next: Option<Instant>,
    asking: bool,
}

pub fn poll_key_path(app: &mut App) {
    if app.tab != Tab::Settings || !app.is_visible() || app.key_path.asking || app.key_path.next.is_some_and(|t| t > Instant::now()) {
        return;
    }
    app.key_path.asking = true;
    app.jobs.run(|b| b.key_path(), |app, r| {
        app.key_path = KeyPathPoll { path: r.ok().flatten(), next: Some(Instant::now() + KEY_PATH_POLL), asking: false };
        app.jobs.wake_after(KEY_PATH_POLL);
    });
}

const KEY_PATH_POLL: Duration = Duration::from_secs(1);

/// Shown while driver mode runs: the way keys reach Windows, and why it is not the driver.
fn key_path_row(app: &App, ui: &mut Ui) {
    let Some(path) = app.key_path.path else { return };
    let driver = app.gamepad.driver.as_ref();
    let line = crate::keypath::describe(path, driver.is_some_and(|d| d.installed), driver.map(|d| d.keyboard));
    let seconds = line.retry.unwrap_or_default().to_string();
    let hint = line.why.map(|key| app.tf(key, &[("seconds", &seconds)]));
    let (text, color) = if line.driver { (app.t("keyboard.viaDriver"), theme::ACCENT) } else { (app.t("keyboard.viaSendInput"), theme::MUTED) };
    row(ui, &app.t("keyboard.path"), hint.as_deref(), WIDE, |ui| {
        ui.label(RichText::new(text).color(color));
    });
}

fn driver_group(app: &mut App, ui: &mut Ui) {
    let status = app.gamepad.driver.clone();
    let op = app.gamepad.driver_op;
    let manageable = app.gamepad.manageable();
    let state = match (op, &status) {
        (Some(DriverOp::Install), _) => app.t("gamepad.installing"),
        (Some(DriverOp::Uninstall), _) => app.t("gamepad.uninstalling"),
        (None, None) => app.t("gamepad.checkingDriver"),
        (None, Some(d)) => app.t(if d.installed { "gamepad.driverInstalled" } else { "gamepad.driverNotInstalled" }),
    };
    let installed = status.as_ref().is_some_and(|d| d.installed);
    ui.separator();
    ui.horizontal(|ui| {
        ui.label("hidshim");
        let (dot, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
        ui.painter().circle_filled(dot.center(), 4.0, if installed { theme::ACCENT } else { theme::MUTED });
        ui.label(RichText::new(state).small().color(if installed { theme::ACCENT } else { theme::MUTED }));
        if op.is_some() {
            ui.spinner();
        }
    });
    let keyboard = status
        .as_ref()
        .filter(|_| op.is_none())
        .and_then(|d| crate::keypath::driver_line(d.keyboard, d.installed, d.manageable, app.gamepad.keyboard_stuck));
    if let Some(line) = &keyboard {
        let color = match (line.warn, line.text) {
            (true, _) => theme::WARN,
            (_, "keyboard.driverReady") => theme::ACCENT,
            _ => theme::MUTED,
        };
        ui.label(RichText::new(format!("{}: {}", app.t("keyboard.driver"), app.t(line.text))).small().color(color));
    }
    let action = keyboard.map_or(Action::None, |l| l.action);
    let hint = app.t(if manageable { "settings.hints.driver" } else { "gamepad.viaInstaller" });
    ui.add(egui::Label::new(RichText::new(hint).small().color(theme::MUTED)).wrap());
    if status.as_ref().is_some_and(|d| d.legacy) {
        ui.label(RichText::new(app.t("gamepad.legacyInstalled")).small().color(theme::WARN));
    }
    if manageable {
        // Under the text: half a window is too narrow for both buttons beside it.
        ui.horizontal(|ui| {
            if action == Action::InstallKeyboard && widgets::primary(ui, app.t("keyboard.install"), op.is_none()).clicked() {
                gamepad::change_driver(app, DriverOp::Install, false);
            }
            let label = app.t(if installed { "gamepad.uninstall" } else { "gamepad.install" });
            let b = egui::Button::image_and_text(icons::image(Icon::shield, 16.0, theme::TEXT), label);
            if ui.add_enabled(status.is_some() && op.is_none(), b).clicked() {
                if installed {
                    app.dialogs.push(Dialog::UninstallDriver);
                } else {
                    gamepad::install(app);
                }
            }
        });
    }
    if let Some(e) = &app.gamepad.install_error {
        ui.label(RichText::new(e).color(theme::ERROR));
    }
}

fn dev_group(app: &mut App, ui: &mut Ui, s: &AppSettings) {
    row(ui, &app.t("settings.devMode"), Some(&app.t("settings.hints.devMode")), SWITCH, |ui| {
        if let Some(on) = switch(ui, s.dev_mode, true) {
            set(app, move |b| b.set_dev_mode(on));
        }
    });
    row(ui, &app.t("settings.unverifiedWrites"), Some(&app.t("settings.hints.unverifiedWrites")), SWITCH, |ui| {
        if let Some(on) = switch(ui, s.unverified_writes, true) {
            set(app, move |b| b.set_unverified_writes(on));
        }
    });
    if s.dev_mode {
        row(ui, &app.t("settings.devLogSize"), None, WIDE, |ui| {
            let mut size = s.dev_log_size;
            let r = ui.add(egui::DragValue::new(&mut size).range(1000..=50_000).speed(100));
            if r.changed()
                && let Some(v) = &mut app.settings_view
            {
                v.dev_log_size = size;
            }
            // Sent once the value is settled: every step of a drag would resize the log.
            if r.drag_stopped() || r.lost_focus() {
                let size = app.settings_view.as_ref().map_or(size, |v| v.dev_log_size);
                set(app, move |b| b.set_dev_log_size(size));
            }
        });
    }
}
