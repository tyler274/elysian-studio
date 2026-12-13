//! Dynamic Studio/Orca chrome tokens supporting Studio Dark, Studio Light,
//! Midnight Slate, and High Contrast themes.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, MutexGuard};

use iced::theme::Palette;
use iced::widget::overlay::menu;
use iced::widget::{button, checkbox, container, pick_list, scrollable, slider, text_input};
use iced::{Background, Border, Color, Shadow, Theme, Vector};

use crate::prefs::AppearanceTheme;

/// Legacy default dark constants (retained for backward compatibility with callers).
pub const HEADER: Color = Color::from_rgb(0.07, 0.08, 0.10);
pub const SIDEBAR: Color = Color::from_rgb(0.10, 0.11, 0.13);
pub const CARD: Color = Color::from_rgb(0.13, 0.14, 0.16);
pub const CARD_BORDER: Color = Color::from_rgb(0.18, 0.20, 0.22);
pub const INACTIVE: Color = Color::from_rgb(0.16, 0.17, 0.19);
pub const INACTIVE_HOVER: Color = Color::from_rgb(0.20, 0.22, 0.24);
pub const TEXT: Color = Color::from_rgb(0.90, 0.90, 0.90);
pub const TEXT_MUTED: Color = Color::from_rgb(0.62, 0.64, 0.66);
/// Active Prepare fill: Studio green `#00AE42`.
pub const PREPARE: Color = Color::from_rgb8(0x00, 0xAE, 0x42);
/// Active Preview fill: Orca teal `#1A9B8A`.
pub const PREVIEW: Color = Color::from_rgb8(0x1A, 0x9B, 0x8A);
/// Plate name overlay.
pub const PLATE_ORANGE: Color = Color::from_rgb8(0xFF, 0x8A, 0x1A);
pub const RADIUS: f32 = 4.0;

pub const HEADER_PAD: [u16; 2] = [4, 10];
/// Overlay menus sit just below the compact header row.
pub const HEADER_DROPDOWN_TOP: f32 = 32.0;
pub const SIDEBAR_PAD: [u16; 2] = [8, 10];
pub const BODY_SIZE: u32 = 13;
pub const TITLE_SIZE: u32 = 14;

static ACTIVE_THEME: AtomicU8 = AtomicU8::new(0);
static THEME_TEST_LOCK: Mutex<()> = Mutex::new(());

/// RAII guard that serializes tests reading/mutating the process-global theme
/// and restores the previous theme on drop (even across panics).
pub struct ThemeTestGuard {
    _lock: MutexGuard<'static, ()>,
    prev: AppearanceTheme,
}

impl Drop for ThemeTestGuard {
    fn drop(&mut self) {
        set_active(self.prev);
    }
}

/// Acquire the global theme test lock, switch to `appearance`, and restore the
/// previous theme when the returned guard is dropped.
pub fn lock_theme_for_test(appearance: AppearanceTheme) -> ThemeTestGuard {
    let lock = THEME_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let prev = active();
    set_active(appearance);
    ThemeTestGuard { _lock: lock, prev }
}

#[derive(Debug, Clone, Copy)]
pub struct PaletteTokens {
    pub header: Color,
    pub sidebar: Color,
    pub card: Color,
    pub card_border: Color,
    pub inactive: Color,
    pub inactive_hover: Color,
    pub text: Color,
    pub text_muted: Color,
    pub prepare: Color,
    pub accent: Color,
    pub preview: Color,
    pub plate_orange: Color,
    pub warn: Color,
    pub danger: Color,
    pub floating_bg: Color,
    pub backdrop: Color,
    pub is_light: bool,
}

pub fn set_active(appearance: AppearanceTheme) {
    ACTIVE_THEME.store(appearance.to_u8(), Ordering::Relaxed);
}

pub fn active() -> AppearanceTheme {
    AppearanceTheme::from_u8(ACTIVE_THEME.load(Ordering::Relaxed))
}

pub fn palette_for(appearance: AppearanceTheme) -> PaletteTokens {
    match appearance {
        AppearanceTheme::StudioDark => PaletteTokens {
            header: HEADER,
            sidebar: SIDEBAR,
            card: CARD,
            card_border: CARD_BORDER,
            inactive: INACTIVE,
            inactive_hover: INACTIVE_HOVER,
            text: TEXT,
            text_muted: TEXT_MUTED,
            prepare: PREPARE,
            accent: PREPARE,
            preview: PREVIEW,
            plate_orange: PLATE_ORANGE,
            warn: PLATE_ORANGE,
            danger: Color::from_rgb8(0xC3, 0x42, 0x3F),
            floating_bg: Color::from_rgba(0.09, 0.10, 0.12, 0.94),
            backdrop: Color::from_rgba(0.0, 0.0, 0.0, 0.62),
            is_light: false,
        },
        AppearanceTheme::StudioLight => PaletteTokens {
            header: Color::from_rgb8(0xEA, 0xEC, 0xEF),
            sidebar: Color::from_rgb8(0xF4, 0xF5, 0xF7),
            card: Color::from_rgb8(0xFF, 0xFF, 0xFF),
            card_border: Color::from_rgb8(0xD0, 0xD5, 0xDD),
            inactive: Color::from_rgb8(0xE6, 0xE9, 0xEE),
            inactive_hover: Color::from_rgb8(0xD6, 0xDC, 0xE4),
            text: Color::from_rgb8(0x18, 0x1C, 0x22),
            text_muted: Color::from_rgb8(0x52, 0x5A, 0x66),
            prepare: Color::from_rgb8(0x00, 0x99, 0x3A),
            accent: Color::from_rgb8(0x00, 0x99, 0x3A),
            preview: Color::from_rgb8(0x13, 0x85, 0x76),
            plate_orange: Color::from_rgb8(0xD9, 0x6B, 0x00),
            warn: Color::from_rgb8(0xD9, 0x6B, 0x00),
            danger: Color::from_rgb8(0xC6, 0x36, 0x33),
            floating_bg: Color::from_rgba(0.98, 0.98, 0.99, 0.95),
            backdrop: Color::from_rgba(0.08, 0.10, 0.14, 0.42),
            is_light: true,
        },
        AppearanceTheme::MidnightSlate => PaletteTokens {
            header: Color::from_rgb8(0x0B, 0x10, 0x1D),
            sidebar: Color::from_rgb8(0x10, 0x17, 0x28),
            card: Color::from_rgb8(0x16, 0x20, 0x36),
            card_border: Color::from_rgb8(0x26, 0x35, 0x54),
            inactive: Color::from_rgb8(0x1C, 0x28, 0x42),
            inactive_hover: Color::from_rgb8(0x25, 0x34, 0x56),
            text: Color::from_rgb8(0xEC, 0xF1, 0xFA),
            text_muted: Color::from_rgb8(0x8E, 0x9E, 0xBA),
            prepare: Color::from_rgb8(0x00, 0xB8, 0x4A),
            accent: Color::from_rgb8(0x00, 0xB8, 0x4A),
            preview: Color::from_rgb8(0x22, 0xA8, 0x98),
            plate_orange: Color::from_rgb8(0xFF, 0x96, 0x2A),
            warn: Color::from_rgb8(0xFF, 0x96, 0x2A),
            danger: Color::from_rgb8(0xD1, 0x48, 0x45),
            floating_bg: Color::from_rgba(0.07, 0.10, 0.18, 0.94),
            backdrop: Color::from_rgba(0.0, 0.02, 0.06, 0.68),
            is_light: false,
        },
        AppearanceTheme::HighContrast => PaletteTokens {
            header: Color::from_rgb8(0x00, 0x00, 0x00),
            sidebar: Color::from_rgb8(0x06, 0x06, 0x06),
            card: Color::from_rgb8(0x0F, 0x0F, 0x11),
            card_border: Color::from_rgb8(0x52, 0x57, 0x62),
            inactive: Color::from_rgb8(0x16, 0x17, 0x1A),
            inactive_hover: Color::from_rgb8(0x28, 0x2A, 0x30),
            text: Color::from_rgb8(0xFF, 0xFF, 0xFF),
            text_muted: Color::from_rgb8(0xC4, 0xC9, 0xD4),
            prepare: Color::from_rgb8(0x00, 0xC8, 0x4E),
            accent: Color::from_rgb8(0x00, 0xC8, 0x4E),
            preview: Color::from_rgb8(0x24, 0xC2, 0xB0),
            plate_orange: Color::from_rgb8(0xFF, 0xA6, 0x2B),
            warn: Color::from_rgb8(0xFF, 0xA6, 0x2B),
            danger: Color::from_rgb8(0xE5, 0x48, 0x45),
            floating_bg: Color::from_rgba(0.02, 0.02, 0.03, 0.96),
            backdrop: Color::from_rgba(0.0, 0.0, 0.0, 0.78),
            is_light: false,
        },
    }
}

pub fn tokens() -> PaletteTokens {
    palette_for(active())
}

pub fn tokens_for(theme: &Theme) -> PaletteTokens {
    let bg = theme.palette().background;
    let luma = 0.2126 * bg.r + 0.7152 * bg.g + 0.0722 * bg.b;
    if luma > 0.55 {
        palette_for(AppearanceTheme::StudioLight)
    } else if luma < 0.015 {
        palette_for(AppearanceTheme::HighContrast)
    } else if bg.b > bg.r + 0.045 {
        palette_for(AppearanceTheme::MidnightSlate)
    } else {
        palette_for(active())
    }
}

pub fn text_color() -> Color {
    tokens().text
}

pub fn text_muted_color() -> Color {
    tokens().text_muted
}

pub fn theme_for(appearance: AppearanceTheme) -> Theme {
    set_active(appearance);
    let t = palette_for(appearance);
    let name = match appearance {
        AppearanceTheme::StudioDark => "Studio Dark",
        AppearanceTheme::StudioLight => "Studio Light",
        AppearanceTheme::MidnightSlate => "Midnight Slate",
        AppearanceTheme::HighContrast => "High Contrast",
    };
    Theme::custom(
        name,
        Palette {
            background: t.header,
            text: t.text,
            primary: t.prepare,
            success: t.prepare,
            warning: t.plate_orange,
            danger: t.danger,
        },
    )
}

pub fn studio() -> Theme {
    theme_for(active())
}

pub fn header_bar() -> container::Style {
    let t = tokens();
    container::Style {
        background: Some(Background::Color(t.header)),
        text_color: Some(t.text),
        border: Border {
            color: t.card_border,
            width: if t.is_light { 1.0 } else { 0.0 },
            radius: 0.0.into(),
        },
        ..container::Style::default()
    }
}

pub fn sidebar_pane() -> container::Style {
    let t = tokens();
    container::Style {
        background: Some(Background::Color(t.sidebar)),
        text_color: Some(t.text),
        ..container::Style::default()
    }
}

pub fn card() -> container::Style {
    let t = tokens();
    container::Style {
        background: Some(Background::Color(t.card)),
        text_color: Some(t.text),
        border: Border {
            color: t.card_border,
            width: 1.0,
            radius: 6.0.into(),
        },
        ..container::Style::default()
    }
}

pub fn chip() -> container::Style {
    let t = tokens();
    container::Style {
        background: Some(Background::Color(t.inactive)),
        text_color: Some(t.text),
        border: Border {
            color: t.card_border,
            width: 1.0,
            radius: RADIUS.into(),
        },
        ..container::Style::default()
    }
}

pub fn floating_bar() -> container::Style {
    let t = tokens();
    container::Style {
        background: Some(Background::Color(t.floating_bg)),
        text_color: Some(t.text),
        border: Border {
            color: t.card_border,
            width: 1.0,
            radius: 7.0.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, if t.is_light { 0.18 } else { 0.45 }),
            offset: Vector::new(0.0, 3.0),
            blur_radius: 10.0,
        },
        ..container::Style::default()
    }
}

pub fn tooltip_box() -> container::Style {
    let t = tokens();
    container::Style {
        background: Some(Background::Color(if t.is_light {
            Color::from_rgb8(0x1F, 0x24, 0x2D)
        } else {
            t.header
        })),
        text_color: Some(Color::WHITE),
        border: Border {
            color: t.card_border,
            width: 1.0,
            radius: RADIUS.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.40),
            offset: Vector::new(0.0, 2.0),
            blur_radius: 6.0,
        },
        ..container::Style::default()
    }
}

pub fn modal_dialog() -> container::Style {
    let t = tokens();
    container::Style {
        background: Some(Background::Color(t.sidebar)),
        text_color: Some(t.text),
        border: Border {
            color: t.card_border,
            width: 1.0,
            radius: 8.0.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, if t.is_light { 0.28 } else { 0.65 }),
            offset: Vector::new(0.0, 8.0),
            blur_radius: 24.0,
        },
        ..container::Style::default()
    }
}

pub fn modal_backdrop() -> container::Style {
    let t = tokens();
    container::Style {
        background: Some(Background::Color(t.backdrop)),
        ..container::Style::default()
    }
}

pub fn dropdown() -> container::Style {
    let t = tokens();
    container::Style {
        background: Some(Background::Color(t.card)),
        text_color: Some(t.text),
        border: Border {
            color: t.card_border,
            width: 1.0,
            radius: RADIUS.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, if t.is_light { 0.20 } else { 0.45 }),
            offset: Vector::new(0.0, 4.0),
            blur_radius: 12.0,
        },
        ..container::Style::default()
    }
}

pub fn active_tab_fill(workspace: crate::Workspace) -> Color {
    let t = tokens();
    match workspace {
        crate::Workspace::Preview => t.preview,
        _ => t.prepare,
    }
}

pub fn active_tab_hex(workspace: crate::Workspace) -> &'static str {
    match workspace {
        crate::Workspace::Preview => "#1A9B8A",
        _ => "#00AE42",
    }
}

fn fill_button(fill: Color, text: Color, status: button::Status) -> button::Style {
    let background = match status {
        button::Status::Disabled => Color { a: 0.45, ..fill },
        button::Status::Pressed => Color {
            r: (fill.r * 0.85).clamp(0.0, 1.0),
            g: (fill.g * 0.85).clamp(0.0, 1.0),
            b: (fill.b * 0.85).clamp(0.0, 1.0),
            a: fill.a,
        },
        button::Status::Hovered => Color {
            r: (fill.r * 1.08).min(1.0),
            g: (fill.g * 1.08).min(1.0),
            b: (fill.b * 1.08).min(1.0),
            a: fill.a,
        },
        button::Status::Active => fill,
    };
    button::Style {
        background: Some(Background::Color(background)),
        text_color: text,
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: RADIUS.into(),
        },
        ..button::Style::default()
    }
}

/// Notebook tab: Prepare green / Preview teal when selected.
pub fn notebook_tab(active: bool, fill: Color, status: button::Status) -> button::Style {
    let t = tokens();
    if active {
        // Keep active selected tabs full-opacity even before the first pointer update
        // (e.g. initial frame / headless snapshot) so white text stays crisp in Light mode.
        let effective = match status {
            button::Status::Disabled => button::Status::Active,
            other => other,
        };
        fill_button(fill, Color::WHITE, effective)
    } else {
        let bg = match status {
            button::Status::Hovered | button::Status::Pressed => t.inactive_hover,
            _ => Color::TRANSPARENT,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: t.text_muted,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: RADIUS.into(),
            },
            ..button::Style::default()
        }
    }
}

/// Slice plate: green outline, theme fill.
pub fn slice_plate(status: button::Status) -> button::Style {
    let t = tokens();
    let bg = match status {
        button::Status::Hovered | button::Status::Pressed => t.inactive_hover,
        _ => Color::TRANSPARENT,
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: t.prepare,
        border: Border {
            color: t.prepare,
            width: 1.0,
            radius: RADIUS.into(),
        },
        ..button::Style::default()
    }
}

/// Print plate: solid Studio green.
pub fn print_plate(status: button::Status) -> button::Style {
    fill_button(tokens().prepare, Color::WHITE, status)
}

/// Danger / cancel action button: muted crimson.
pub fn danger(status: button::Status) -> button::Style {
    fill_button(tokens().danger, Color::WHITE, status)
}

pub fn quiet(status: button::Status) -> button::Style {
    let t = tokens();
    let bg = match status {
        button::Status::Hovered | button::Status::Pressed => t.inactive_hover,
        button::Status::Disabled => Color {
            a: 0.55,
            ..t.inactive
        },
        _ => t.inactive,
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: if matches!(status, button::Status::Disabled) {
            t.text_muted
        } else {
            t.text
        },
        border: Border {
            color: t.card_border,
            width: 1.0,
            radius: RADIUS.into(),
        },
        ..button::Style::default()
    }
}

pub fn dropdown_item(status: button::Status) -> button::Style {
    let t = tokens();
    let bg = match status {
        button::Status::Hovered | button::Status::Pressed => t.inactive_hover,
        _ => Color::TRANSPARENT,
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: t.text,
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: RADIUS.into(),
        },
        ..button::Style::default()
    }
}

pub fn menubar(open: bool, status: button::Status) -> button::Style {
    let t = tokens();
    let bg = if open {
        t.inactive_hover
    } else {
        match status {
            button::Status::Hovered | button::Status::Pressed => t.inactive_hover,
            _ => Color::TRANSPARENT,
        }
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: t.text,
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: RADIUS.into(),
        },
        ..button::Style::default()
    }
}

pub fn process_tab(active: bool, status: button::Status) -> button::Style {
    notebook_tab(active, tokens().prepare, status)
}

/// Window fill derived dynamically from the active `&Theme`.
pub fn window(theme: &Theme) -> iced::theme::Style {
    let t = tokens_for(theme);
    iced::theme::Style {
        background_color: t.header,
        text_color: t.text,
    }
}

pub fn field(theme: &Theme, status: text_input::Status) -> text_input::Style {
    let t = tokens_for(theme);
    let border_color = match status {
        text_input::Status::Focused { .. } => t.prepare,
        text_input::Status::Hovered => t.inactive_hover,
        _ => t.card_border,
    };
    text_input::Style {
        background: Background::Color(if t.is_light { t.card } else { t.inactive }),
        border: Border {
            color: border_color,
            width: 1.0,
            radius: RADIUS.into(),
        },
        icon: t.text_muted,
        placeholder: t.text_muted,
        value: t.text,
        selection: t.prepare,
    }
}

pub fn choice(theme: &Theme, status: pick_list::Status) -> pick_list::Style {
    let t = tokens_for(theme);
    let bg = match status {
        pick_list::Status::Hovered | pick_list::Status::Opened { .. } => t.inactive_hover,
        pick_list::Status::Active => {
            if t.is_light {
                t.card
            } else {
                t.inactive
            }
        }
    };
    pick_list::Style {
        text_color: t.text,
        placeholder_color: t.text_muted,
        handle_color: t.text_muted,
        background: Background::Color(bg),
        border: Border {
            color: t.card_border,
            width: 1.0,
            radius: RADIUS.into(),
        },
    }
}

pub fn menu(theme: &Theme) -> menu::Style {
    let t = tokens_for(theme);
    menu::Style {
        background: Background::Color(t.card),
        border: Border {
            color: t.card_border,
            width: 1.0,
            radius: RADIUS.into(),
        },
        text_color: t.text,
        selected_text_color: Color::WHITE,
        selected_background: Background::Color(t.prepare),
        shadow: Shadow::default(),
    }
}

pub fn tick(theme: &Theme, status: checkbox::Status) -> checkbox::Style {
    let t = tokens_for(theme);
    let (is_checked, hovered) = match status {
        checkbox::Status::Active { is_checked } => (is_checked, false),
        checkbox::Status::Hovered { is_checked } => (is_checked, true),
        checkbox::Status::Disabled { is_checked } => (is_checked, false),
    };
    let fill = if is_checked {
        t.prepare
    } else if hovered {
        t.inactive_hover
    } else if t.is_light {
        t.card
    } else {
        t.inactive
    };
    checkbox::Style {
        background: Background::Color(fill),
        icon_color: Color::WHITE,
        border: Border {
            color: if is_checked { t.prepare } else { t.card_border },
            width: 1.0,
            radius: 2.0.into(),
        },
        text_color: Some(t.text),
    }
}

pub fn range(theme: &Theme, status: slider::Status) -> slider::Style {
    let t = tokens_for(theme);
    let handle = match status {
        slider::Status::Hovered | slider::Status::Dragged => Color {
            r: (t.prepare.r * 1.08).min(1.0),
            g: (t.prepare.g * 1.08).min(1.0),
            b: (t.prepare.b * 1.08).min(1.0),
            a: t.prepare.a,
        },
        slider::Status::Active => t.prepare,
    };
    slider::Style {
        rail: slider::Rail {
            backgrounds: (Background::Color(t.prepare), Background::Color(t.inactive)),
            width: 4.0,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: 2.0.into(),
            },
        },
        handle: slider::Handle {
            shape: slider::HandleShape::Circle { radius: 6.5 },
            background: Background::Color(handle),
            border_width: 0.0,
            border_color: Color::TRANSPARENT,
        },
    }
}

pub fn scroll(theme: &Theme, _status: scrollable::Status) -> scrollable::Style {
    let t = tokens_for(theme);
    let rail = scrollable::Rail {
        background: Some(Background::Color(t.sidebar)),
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: 2.0.into(),
        },
        scroller: scrollable::Scroller {
            background: Background::Color(t.inactive_hover),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: 2.0.into(),
            },
        },
    };
    scrollable::Style {
        container: container::Style {
            background: Some(Background::Color(t.sidebar)),
            text_color: Some(t.text),
            ..container::Style::default()
        },
        vertical_rail: rail,
        horizontal_rail: rail,
        gap: None,
        auto_scroll: scrollable::AutoScroll {
            background: Background::Color(Color { a: 0.9, ..t.header }),
            border: Border {
                color: t.card_border,
                width: 1.0,
                radius: 16.0.into(),
            },
            shadow: Shadow {
                color: Color::BLACK,
                offset: Vector::ZERO,
                blur_radius: 2.0,
            },
            icon: t.text_muted,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luma(c: Color) -> f32 {
        0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b
    }

    #[test]
    fn dynamic_themes_produce_distinct_legible_palettes() {
        let dark_t = theme_for(AppearanceTheme::StudioDark);
        let dark_win = window(&dark_t);
        assert!(luma(dark_win.background_color) < 0.15);
        assert!(luma(dark_win.text_color) > 0.75);

        let light_t = theme_for(AppearanceTheme::StudioLight);
        let light_win = window(&light_t);
        assert!(luma(light_win.background_color) > 0.80);
        assert!(luma(light_win.text_color) < 0.20);
        assert!(tokens_for(&light_t).is_light);

        let hi_t = theme_for(AppearanceTheme::HighContrast);
        let hi_win = window(&hi_t);
        assert!(luma(hi_win.background_color) < 0.02);
        assert!(luma(hi_win.text_color) > 0.95);

        // Restore StudioDark default for any subsequent GUI tests in the same process.
        set_active(AppearanceTheme::StudioDark);
    }
}
