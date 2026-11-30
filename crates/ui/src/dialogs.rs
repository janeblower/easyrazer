//! Questions the window asks over everything else, one at a time.

use easyrazer_api::Api;
use easyrazer_api::dto::LegacySummary;
use razer_core::binding::Action;
use egui::RichText;

use crate::app::App;
use crate::jobs::Done;
use crate::keys::model::Move;
use crate::text::tag;
use crate::widgets::{self, Answer};
use crate::{about, changes, theme};

pub enum Dialog {
    ConfirmWrite { dont_ask: bool },
    /// Bindings Apply would send name macros the keyboard's flash lacks.
    WriteMacros { ids: Vec<u16>, then: Done },
    Move { key: u8, m: Move },
    RemoveProfile(u32),
    /// Run a profile read from the keyboard as read, remaps and macros included.
    TrustProfile(u32),
    Forget(String),
    /// Loading another profile or keyboard drops the edits.
    Switch(Box<dyn FnOnce(&mut App) + Send>),
    /// The settings of EasyRazer before the service are there to take over: `text` as read once,
    /// so what is brought over is what the summary counted.
    Legacy { text: String, summary: LegacySummary, macros: bool },
    About(about::About),
    /// HIDMaestro from an earlier version is still installed.
    LegacyDriver,
    UninstallDriver,
}

pub fn show(app: &mut App, ctx: &egui::Context) {
    let Some(d) = app.dialogs.pop() else { return };
    if let Some(d) = ask(app, ctx, d) {
        app.dialogs.push(d);
    }
}

/// Shows one dialog; gives it back while it stays open.
fn ask(app: &mut App, ctx: &egui::Context, d: Dialog) -> Option<Dialog> {
    let t = |k: &str| app.t(k);
    match d {
        Dialog::ConfirmWrite { mut dont_ask } => {
            let (text, dont, yes, no) = (t("dialogs.write.text"), t("common.dontAsk"), t("dialogs.write.yes"), t("dialogs.write.no"));
            let a = widgets::modal(
                ctx,
                "write",
                &t("dialogs.write.title"),
                |ui| {
                    widgets::para(ui, &text);
                    ui.checkbox(&mut dont_ask, RichText::new(dont).color(theme::MUTED));
                },
                |ui| no_yes(ui, &yes, &no),
            );
            match a {
                Answer::Open => return Some(Dialog::ConfirmWrite { dont_ask }),
                Answer::Pick(true) => {
                    if dont_ask && let Err(e) = app.jobs.service().set_confirm_write(false) {
                        app.message = e;
                    }
                    changes::write_from(app, 0);
                }
                _ => {}
            }
        }
        Dialog::WriteMacros { ids, then } => {
            let names: Vec<String> = ids
                .iter()
                .map(|id| app.macro_state.as_ref().and_then(|m| m.macros.get(id)).map_or(format!("#{id}"), |m| m.name.clone()))
                .collect();
            let text = app.tf("bindings.writeMacros", &[("names", &names.join(", "))]);
            let (yes, no) = (t("dialogs.write.yes"), t("dialogs.write.no"));
            match widgets::modal(ctx, "write-macros", &t("dialogs.write.title"), |ui| widgets::para(ui, &text), |ui| no_yes(ui, &yes, &no)) {
                Answer::Open => return Some(Dialog::WriteMacros { ids, then }),
                Answer::Pick(true) => app.write_macros_then_apply(ids, then),
                _ => {}
            }
        }
        Dialog::Move { key, m } => {
            let action = t(&format!("bindings.system.{}", tag(&m.action)));
            let to = crate::keys::combo(app, Some(key)).unwrap_or_default();
            let from = crate::keys::combo(app, Some(m.from)).unwrap_or_default();
            let title = app.tf("bindings.moveTitle", &[("action", &action), ("to", &to)]);
            let text = app.tf("bindings.moveText", &[("from", &from)]);
            let (yes, no) = (t("bindings.move"), t("profiles.cancel"));
            match widgets::modal(ctx, "move", &title, |ui| widgets::para(ui, &text), |ui| yes_no(ui, &yes, &no)) {
                Answer::Open => return Some(Dialog::Move { key, m }),
                Answer::Pick(true) => app.keys.confirm_move(key, m),
                _ => {}
            }
        }
        Dialog::RemoveProfile(id) => {
            let name = app.profiles.as_ref().and_then(|v| v.profiles.iter().find(|p| p.id == id)).map_or(String::new(), |p| p.name.clone());
            let title = app.tf("profiles.removeTitle", &[("name", &name)]);
            let (text, yes, no) = (t("profiles.removeText"), t("profiles.remove"), t("profiles.cancel"));
            match widgets::modal(ctx, "remove", &title, |ui| widgets::para(ui, &text), |ui| yes_no(ui, &yes, &no)) {
                Answer::Open => return Some(Dialog::RemoveProfile(id)),
                Answer::Pick(true) => app.profile_op(move |b, kb| b.delete_profile(kb, id)),
                _ => {}
            }
        }
        Dialog::TrustProfile(id) => {
            let name = app.profiles.as_ref().and_then(|v| v.profiles.iter().find(|p| p.id == id)).map_or(String::new(), |p| p.name.clone());
            let title = app.tf("profiles.trust.title", &[("name", &name)]);
            let (text, yes, no) = (t("profiles.trust.text"), t("profiles.trust.accept"), t("profiles.cancel"));
            let lines = accepted(app);
            let listed = if lines.is_empty() { t("profiles.trust.nothing") } else { t("profiles.trust.list") };
            let body = |ui: &mut egui::Ui| {
                widgets::para(ui, &text);
                widgets::para(ui, &listed);
                egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                    for line in &lines {
                        ui.label(RichText::new(line).color(theme::WARN));
                    }
                });
            };
            match widgets::modal(ctx, "trust", &title, body, |ui| no_yes(ui, &yes, &no)) {
                Answer::Open => return Some(Dialog::TrustProfile(id)),
                Answer::Pick(true) => app.profile_op(move |b, kb| b.trust_profile(kb, id, true)),
                _ => {}
            }
        }
        Dialog::Forget(id) => {
            let name = app.devices.as_ref().and_then(|v| v.devices.iter().find(|d| d.id == id)).map_or(String::new(), |d| d.name.clone());
            let text = app.tf("devices.forgetConfirm", &[("name", &name)]);
            let (yes, no) = (t("devices.forget"), t("profiles.cancel"));
            match widgets::modal(ctx, "forget", &t("devices.forget"), |ui| widgets::para(ui, &text), |ui| yes_no(ui, &yes, &no)) {
                Answer::Open => return Some(Dialog::Forget(id)),
                Answer::Pick(true) => app.forget_keyboard_confirmed(id),
                _ => {}
            }
        }
        Dialog::Switch(op) => {
            let (yes, no) = (t("profiles.drop"), t("profiles.cancel"));
            match widgets::modal(ctx, "switch", &t("profiles.dropTitle"), |_| {}, |ui| yes_no(ui, &yes, &no)) {
                Answer::Open => return Some(Dialog::Switch(op)),
                Answer::Pick(true) => {
                    crate::changes::revert_all(app);
                    op(app);
                }
                _ => {}
            }
        }
        Dialog::Legacy { text: old, summary, mut macros } => {
            let path = crate::legacy::file().map(|p| p.display().to_string()).unwrap_or_default();
            let text = app.tf("dialogs.legacy.text", &[("path", &path)]);
            let n = |v: usize| v.to_string();
            let (keyboards, profiles, count, bindings) = (n(summary.keyboards), n(summary.profiles), n(summary.macros), n(summary.bindings));
            let counted = app.tf("dialogs.legacy.summary", &[("keyboards", &keyboards), ("profiles", &profiles), ("macros", &count), ("bindings", &bindings)]);
            let (warning, with_macros) = (t("dialogs.legacy.warning"), t("dialogs.legacy.macros"));
            let (yes, no) = (t("dialogs.legacy.yes"), t("dialogs.legacy.no"));
            let body = |ui: &mut egui::Ui| {
                widgets::para(ui, &text);
                widgets::para(ui, &counted);
                ui.label(RichText::new(&warning).color(theme::WARN));
                if summary.macros > 0 {
                    ui.checkbox(&mut macros, with_macros.as_str());
                }
            };
            match widgets::modal(ctx, "legacy-settings", &t("dialogs.legacy.title"), body, |ui| yes_no(ui, &yes, &no)) {
                Answer::Open => return Some(Dialog::Legacy { text: old, summary, macros }),
                Answer::Pick(true) => crate::legacy::migrate(app, old, macros),
                Answer::Pick(false) => crate::legacy::skip(app),
                // Asked again when the window next starts.
                Answer::Cancel => {}
            }
        }
        Dialog::About(mut a) => {
            if about::show(app, ctx, &mut a) {
                return Some(Dialog::About(a));
            }
        }
        Dialog::LegacyDriver => {
            let (text, remove, keep) = (t("gamepad.legacyText"), t("gamepad.legacyRemove"), t("gamepad.legacyKeep"));
            match widgets::modal(ctx, "legacy", &t("gamepad.legacyTitle"), |ui| widgets::para(ui, &text), |ui| yes_no(ui, &remove, &keep)) {
                Answer::Open => return Some(Dialog::LegacyDriver),
                Answer::Pick(remove) => crate::gamepad::change_driver(app, crate::gamepad::DriverOp::Install, remove),
                Answer::Cancel => {}
            }
        }
        Dialog::UninstallDriver => {
            let (text, yes, no) = (t("gamepad.uninstallText"), t("gamepad.uninstall"), t("profiles.cancel"));
            match widgets::modal(ctx, "uninstall", &t("gamepad.uninstallTitle"), |ui| widgets::para(ui, &text), |ui| yes_no(ui, &yes, &no)) {
                Answer::Open => return Some(Dialog::UninstallDriver),
                Answer::Pick(true) => crate::gamepad::change_driver(app, crate::gamepad::DriverOp::Uninstall, false),
                _ => {}
            }
        }
    }
    None
}

/// What accepting the loaded profile lets run: each binding of either layer that types other
/// than its key, as "key → what".
fn accepted(app: &App) -> Vec<String> {
    let layers = [(false, &app.keys.bind_base), (true, &app.keys.hs_bind_base)];
    let mut lines = Vec::new();
    for (fn_layer, base) in layers {
        for view in &app.layout {
            let key = view.key.key;
            let action = base.get(&key).copied().flatten();
            if razer_core::binding::harmless(key, action) {
                continue;
            }
            let from = crate::keys::key_name(app, view);
            let from = if fn_layer { format!("Fn+{from}") } else { from };
            if let Some(what) = action.map(|a| what(app, a)) {
                lines.push(format!("{from} → {what}"));
            }
        }
    }
    lines
}

fn what(app: &App, a: Action) -> String {
    match a {
        Action::Key { key, mods } => {
            let names = ["Ctrl", "Shift", "Alt", "Win"];
            let held = names.iter().enumerate().filter(|&(bit, _)| mods & ((1 << bit) | (1 << (bit + 4))) != 0).map(|(_, n)| format!("{n}+"));
            let name = app.layout.iter().find(|v| v.key.key == key).map_or(format!("#{key}"), |v| crate::keys::key_name(app, v));
            held.chain([name]).collect()
        }
        Action::Mouse { button } => format!("{}: {}", app.t("bindings.types.mouse"), app.t(&format!("bindings.mouse.{}", tag(&button)))),
        Action::Macro { id, .. } => {
            let found = app.macro_state.as_ref().and_then(|m| m.macros.get(&id));
            let name = found.map_or(format!("#{id}"), |m| m.name.clone());
            let steps = found.map_or(0, |m| m.events.len()).to_string();
            app.tf("profiles.trust.macro", &[("name", &name), ("steps", &steps)])
        }
        other => format!("{other:?}"),
    }
}

/// The primary button says yes; the plain one no.
fn yes_no(ui: &mut egui::Ui, yes: &str, no: &str) -> Option<bool> {
    if widgets::primary(ui, yes, true).clicked() {
        return Some(true);
    }
    ui.button(no).clicked().then_some(false)
}

/// The safe answer is the primary one: the plain button says yes.
fn no_yes(ui: &mut egui::Ui, yes: &str, no: &str) -> Option<bool> {
    if widgets::primary(ui, no, true).clicked() {
        return Some(false);
    }
    ui.button(yes).clicked().then_some(true)
}
