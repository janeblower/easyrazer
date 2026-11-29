//! The tray icon and its menu; what the user picks reaches `main` as an [`Action`].

use easyrazer_api::i18n;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// The resource id the build gives the program icon.
const ICON: u16 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Open,
    /// The item has already flipped itself; [`Tray::autostart`] says to what.
    Autostart,
    Quit,
}

pub struct Tray {
    _icon: TrayIcon,
    open: MenuItem,
    autostart: CheckMenuItem,
    quit: MenuItem,
}

impl Tray {
    /// `act` is called on the thread of the message loop, so it must only queue the work.
    pub fn new(
        lang: &str,
        autostart: bool,
        act: impl Fn(Action) + Send + Sync + Clone + 'static,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let open = MenuItem::new(i18n::t(lang, "tray.open"), true, None);
        let autostart = CheckMenuItem::new(i18n::t(lang, "tray.autostart"), true, autostart, None);
        let quit = MenuItem::new(i18n::t(lang, "tray.quit"), true, None);
        let menu = Menu::with_items(&[&open, &autostart, &PredefinedMenuItem::separator(), &quit])?;
        let tray = TrayIconBuilder::new()
            .with_icon(Icon::from_resource(ICON, None)?)
            .with_tooltip("EasyRazer")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()?;
        let ids = (open.id().clone(), autostart.id().clone(), quit.id().clone());
        let menu_act = act.clone();
        MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
            let action = match e.id {
                id if id == ids.0 => Action::Open,
                id if id == ids.1 => Action::Autostart,
                id if id == ids.2 => Action::Quit,
                _ => return,
            };
            menu_act(action);
        }));
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = e
            {
                act(Action::Open);
            }
        }));
        Ok(Self {
            _icon: tray,
            open,
            autostart,
            quit,
        })
    }

    pub fn retitle(&self, lang: &str) {
        self.open.set_text(i18n::t(lang, "tray.open"));
        self.autostart.set_text(i18n::t(lang, "tray.autostart"));
        self.quit.set_text(i18n::t(lang, "tray.quit"));
    }

    pub fn autostart(&self) -> bool {
        self.autostart.is_checked()
    }

    pub fn show_autostart(&self, on: bool) {
        self.autostart.set_checked(on);
    }
}
