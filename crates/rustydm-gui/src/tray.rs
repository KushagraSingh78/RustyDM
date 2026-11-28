use std::sync::Arc;

use tokio::sync::mpsc;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const ICON_64_RGBA: &[u8] = include_bytes!("../../../assets/icon64.rgba");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Show,
    AddUrl,
    Quit,
}

pub struct TrayHandle {
    _tray: TrayIcon,
}

impl TrayHandle {
    /// Creates the system tray icon on the main GUI thread and returns an event receiver.
    pub fn init() -> Option<(Self, mpsc::Receiver<TrayAction>)> {
        let (tx, rx) = mpsc::channel(32);

        let show_item = MenuItem::new("Show RustyDM", true, None);
        let add_item = MenuItem::new("Add URL...", true, None);
        let quit_item = MenuItem::new("Quit", true, None);

        let show_id = show_item.id().clone();
        let add_id = add_item.id().clone();
        let quit_id = quit_item.id().clone();

        let menu = Menu::new();
        let _ = menu.append(&show_item);
        let _ = menu.append(&add_item);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&quit_item);

        let icon = build_tray_icon()?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("RustyDM — Download Manager")
            .with_icon(icon)
            .build()
            .ok()?;

        let tx_click = tx.clone();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => {
                let _ = tx_click.try_send(TrayAction::Show);
            }
            _ => {}
        }));

        MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
            if event.id == show_id {
                let _ = tx.try_send(TrayAction::Show);
            } else if event.id == add_id {
                let _ = tx.try_send(TrayAction::AddUrl);
            } else if event.id == quit_id {
                let _ = tx.try_send(TrayAction::Quit);
            }
        })));

        Some((Self { _tray: tray }, rx))
    }
}

pub fn build_window_icon() -> Option<iced::window::Icon> {
    iced::window::icon::from_rgba(ICON_64_RGBA.to_vec(), 64, 64).ok()
}

fn build_tray_icon() -> Option<Icon> {
    Icon::from_rgba(ICON_64_RGBA.to_vec(), 64, 64).ok()
}
