use iced::widget::{button, container};
use iced::{Background, Border, Color, Theme};

pub const BG_ROOT: Color = Color::from_rgb(0.075, 0.082, 0.102);
pub const BG_SURFACE: Color = Color::from_rgb(0.106, 0.118, 0.145);
pub const BG_ELEVATED: Color = Color::from_rgb(0.141, 0.157, 0.192);
pub const BG_SELECTED: Color = Color::from_rgb(0.165, 0.212, 0.294);
pub const BORDER_SUBTLE: Color = Color::from_rgb(0.200, 0.224, 0.275);
pub const TEXT_PRIMARY: Color = Color::from_rgb(0.925, 0.941, 0.969);
pub const TEXT_MUTED: Color = Color::from_rgb(0.580, 0.627, 0.706);
pub const ACCENT: Color = Color::from_rgb(0.231, 0.510, 0.965);
pub const SUCCESS: Color = Color::from_rgb(0.133, 0.773, 0.369);
pub const WARNING: Color = Color::from_rgb(0.961, 0.620, 0.043);
pub const DANGER: Color = Color::from_rgb(0.937, 0.267, 0.267);

pub fn toolbar_container(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_SURFACE)),
        border: Border {
            color: BORDER_SUBTLE,
            width: 1.0,
            radius: 0.0.into(),
        },
        ..Default::default()
    }
}

pub fn sidebar_container(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_SURFACE)),
        border: Border {
            color: BORDER_SUBTLE,
            width: 1.0,
            radius: 0.0.into(),
        },
        ..Default::default()
    }
}

pub fn modal_backdrop(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgba(0.02, 0.02, 0.04, 0.78))),
        ..Default::default()
    }
}

pub fn modal_panel(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_ELEVATED)),
        border: Border {
            color: BORDER_SUBTLE,
            width: 1.0,
            radius: 10.0.into(),
        },
        ..Default::default()
    }
}

pub fn segment_track(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgb(0.15, 0.17, 0.21))),
        border: Border {
            color: BORDER_SUBTLE,
            width: 0.5,
            radius: 2.0.into(),
        },
        ..Default::default()
    }
}

pub fn segment_fill(color: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        background: Some(Background::Color(color)),
        border: Border {
            radius: 2.0.into(),
            ..Default::default()
        },
        ..Default::default()
    }
}

pub fn badge_container(color: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        background: Some(Background::Color(Color::from_rgba(
            color.r, color.g, color.b, 0.16,
        ))),
        border: Border {
            color,
            width: 1.0,
            radius: 4.0.into(),
        },
        ..Default::default()
    }
}

pub fn sidebar_button(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |theme: &Theme, status: button::Status| {
        let mut base = button::text(theme, status);
        base.text_color = if active { TEXT_PRIMARY } else { TEXT_MUTED };
        base.background = Some(Background::Color(if active {
            BG_SELECTED
        } else if matches!(status, button::Status::Hovered) {
            BG_ELEVATED
        } else {
            Color::TRANSPARENT
        }));
        base.border = Border {
            radius: 6.0.into(),
            ..Default::default()
        };
        base
    }
}

pub fn row_button(selected: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| button::Style {
        background: Some(Background::Color(if selected {
            BG_SELECTED
        } else if matches!(status, button::Status::Hovered) {
            BG_ELEVATED
        } else {
            BG_SURFACE
        })),
        border: Border {
            color: if selected { ACCENT } else { BORDER_SUBTLE },
            width: 1.0,
            radius: 8.0.into(),
        },
        text_color: TEXT_PRIMARY,
        ..Default::default()
    }
}
