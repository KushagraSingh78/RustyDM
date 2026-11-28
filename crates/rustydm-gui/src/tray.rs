use std::sync::Arc;

use tokio::sync::mpsc;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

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

/// Generates a 32x32 RGBA tray icon (dark rounded tile with white download arrow).
fn build_tray_icon() -> Option<Icon> {
    const W: usize = 32;
    const H: usize = 32;
    let mut rgba = vec![0u8; W * H * 4];

    for y in 0..H {
        for x in 0..W {
            let idx = (y * W + x) * 4;
            let in_tile = (2..30).contains(&x) && (2..30).contains(&y);
            if !in_tile {
                continue;
            }

            // Rounded corners
            let dx = if x < 6 { 6 - x } else { x.saturating_sub(25) };
            let dy = if y < 6 { 6 - y } else { y.saturating_sub(25) };
            if dx * dx + dy * dy > 20 {
                continue;
            }

            // Arrow shaft + chevron + tray bar
            let on_shaft = (14..18).contains(&x) && (7..18).contains(&y);
            let on_head = (15..=21).contains(&y) && {
                let half_w = 22 - y;
                x >= 16 - half_w && x < 16 + half_w
            };
            let on_base = (9..23).contains(&x) && (23..26).contains(&y);

            if on_shaft || on_head || on_base {
                rgba[idx] = 240;
                rgba[idx + 1] = 245;
                rgba[idx + 2] = 255;
                rgba[idx + 3] = 255;
            } else {
                // Deep accent blue
                rgba[idx] = 37;
                rgba[idx + 1] = 99;
                rgba[idx + 2] = 235;
                rgba[idx + 3] = 255;
            }
        }
    }

    Icon::from_rgba(rgba, W as u32, H as u32).ok()
}
