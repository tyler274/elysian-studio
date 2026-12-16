//! Preferences modal & persistent `ui_prefs.json` settings.

use std::path::{Path, PathBuf};

use elysian_protocol::cloud_print::PrintTransportPolicy;
use iced::widget::{
    button, checkbox, column, container, pick_list, row, scrollable, slider, text, Space,
};
use iced::{Alignment, Background, Border, Color, Element, Fill};
use serde::{Deserialize, Serialize};

use crate::theme;

const MM_PER_INCH: f64 = 25.4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AppearanceTheme {
    #[default]
    StudioDark,
    StudioLight,
    MidnightSlate,
    HighContrast,
}

impl AppearanceTheme {
    pub const ALL: &'static [Self] = &[
        Self::StudioDark,
        Self::StudioLight,
        Self::MidnightSlate,
        Self::HighContrast,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::StudioDark => "Studio Dark (Default)",
            Self::StudioLight => "Studio Light",
            Self::MidnightSlate => "Midnight Slate",
            Self::HighContrast => "High Contrast Dark",
        }
    }

    pub fn to_u8(self) -> u8 {
        match self {
            Self::StudioDark => 0,
            Self::StudioLight => 1,
            Self::MidnightSlate => 2,
            Self::HighContrast => 3,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::StudioLight,
            2 => Self::MidnightSlate,
            3 => Self::HighContrast,
            _ => Self::StudioDark,
        }
    }
}

impl std::fmt::Display for AppearanceTheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DisplayUnits {
    #[default]
    Millimeters,
    Inches,
}

impl DisplayUnits {
    pub const ALL: &'static [Self] = &[Self::Millimeters, Self::Inches];

    pub fn label(self) -> &'static str {
        match self {
            Self::Millimeters => "Millimeters (mm)",
            Self::Inches => "Inches (in)",
        }
    }

    pub fn suffix(self) -> &'static str {
        match self {
            Self::Millimeters => "mm",
            Self::Inches => "in",
        }
    }
}

impl std::fmt::Display for DisplayUnits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Convert a length in millimeters into the user's selected display unit.
pub fn to_display_length(mm: f32, units: DisplayUnits) -> f32 {
    match units {
        DisplayUnits::Millimeters => mm,
        DisplayUnits::Inches => (f64::from(mm) / MM_PER_INCH) as f32,
    }
}

/// Convert a value typed in the user's display unit back to millimeters.
pub fn from_display_length(val: f32, units: DisplayUnits) -> f32 {
    match units {
        DisplayUnits::Millimeters => val,
        DisplayUnits::Inches => (f64::from(val) * MM_PER_INCH) as f32,
    }
}

/// Format a millimeter measurement according to `units` (`mm` or `in`).
pub fn format_length(mm: f32, units: DisplayUnits) -> String {
    format_length_f64(f64::from(mm), units)
}

/// Format an `f64` millimeter measurement according to `units` (`mm` or `in`).
pub fn format_length_f64(mm: f64, units: DisplayUnits) -> String {
    match units {
        DisplayUnits::Millimeters => format!("{mm:.2} mm"),
        DisplayUnits::Inches => format!("{:.3} in", mm / MM_PER_INCH),
    }
}

/// Format a compact bed dimension pair (`330×320 mm` or `13.0×12.6 in`).
pub fn format_bed_dims(w_mm: f32, h_mm: f32, units: DisplayUnits) -> String {
    match units {
        DisplayUnits::Millimeters => format!("{w_mm:.0}×{h_mm:.0} mm"),
        DisplayUnits::Inches => format!(
            "{:.1}×{:.1} in",
            f64::from(w_mm) / MM_PER_INCH,
            f64::from(h_mm) / MM_PER_INCH
        ),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TransportPref {
    #[default]
    TryLanFirst,
    LanOnly,
    CloudOnly,
}

impl TransportPref {
    pub const ALL: &'static [Self] = &[Self::TryLanFirst, Self::LanOnly, Self::CloudOnly];

    pub fn label(self) -> &'static str {
        match self {
            Self::TryLanFirst => "Try LAN First (Cloud Fallback)",
            Self::LanOnly => "LAN Only (Local Network)",
            Self::CloudOnly => "Cloud Only",
        }
    }

    pub fn to_policy(self) -> PrintTransportPolicy {
        match self {
            Self::TryLanFirst => PrintTransportPolicy::TryLanFirst,
            Self::LanOnly => PrintTransportPolicy::LanOnly,
            Self::CloudOnly => PrintTransportPolicy::CloudOnly,
        }
    }

    pub fn from_policy(policy: PrintTransportPolicy) -> Self {
        match policy {
            PrintTransportPolicy::TryLanFirst => Self::TryLanFirst,
            PrintTransportPolicy::LanOnly => Self::LanOnly,
            PrintTransportPolicy::CloudOnly => Self::CloudOnly,
        }
    }
}

impl std::fmt::Display for TransportPref {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

fn default_true() -> bool {
    true
}

/// Persistent user preferences stored in `ui_prefs.json`.
/// Backward-compatible with legacy `{"show_axes": bool}` files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiPrefs {
    #[serde(default)]
    pub appearance: AppearanceTheme,
    #[serde(default = "default_true")]
    pub show_axes: bool,
    #[serde(default = "default_true")]
    pub show_grid: bool,
    #[serde(default)]
    pub default_transport: TransportPref,
    #[serde(default)]
    pub lan_developer_mode: bool,
    #[serde(default = "default_true")]
    pub lan_tls_pinning: bool,
    #[serde(default)]
    pub auto_slice: bool,
    /// `0` means automatic (all logical CPU cores).
    #[serde(default)]
    pub slice_threads: u16,
    #[serde(default)]
    pub camera_auto_start: bool,
    #[serde(default)]
    pub units: DisplayUnits,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            appearance: AppearanceTheme::StudioDark,
            show_axes: true,
            show_grid: true,
            default_transport: TransportPref::TryLanFirst,
            lan_developer_mode: false,
            lan_tls_pinning: true,
            auto_slice: false,
            slice_threads: 0,
            camera_auto_start: false,
            units: DisplayUnits::Millimeters,
        }
    }
}

impl UiPrefs {
    pub fn default_path() -> PathBuf {
        elysian_protocol::default_config_dir().join("ui_prefs.json")
    }

    /// Resolve `slice_threads` (`0` = automatic logical CPU count).
    pub fn effective_slice_threads(&self) -> usize {
        if self.slice_threads == 0 {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1)
        } else {
            usize::from(self.slice_threads)
        }
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(bytes) = std::fs::read(path) else {
            return Self::default();
        };
        serde_json::from_slice(&bytes).unwrap_or_default()
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, bytes).map_err(|e| e.to_string())
    }

    pub fn effective_threads(&self) -> usize {
        if self.slice_threads == 0 {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
        } else {
            self.slice_threads as usize
        }
    }
}

#[derive(Debug, Clone)]
pub enum PrefsMsg {
    Open,
    Close,
    Appearance(AppearanceTheme),
    ShowAxes(bool),
    ShowGrid(bool),
    DefaultTransport(TransportPref),
    LanDeveloperMode(bool),
    LanTlsPinning(bool),
    AutoSlice(bool),
    SliceThreads(u16),
    CameraAutoStart(bool),
    Units(DisplayUnits),
    ResetDefaults,
    SaveAndClose,
}

#[derive(Debug, Clone)]
pub struct PrefsState {
    pub open: bool,
    pub prefs: UiPrefs,
    pub pinned_certs: usize,
    pub tls_status_label: String,
    snapshot: Option<UiPrefs>,
}

impl Default for PrefsState {
    fn default() -> Self {
        Self {
            open: false,
            prefs: UiPrefs::default(),
            pinned_certs: 0,
            tls_status_label: "System WebPKI + LAN Cert Pinning".into(),
            snapshot: None,
        }
    }
}

impl PrefsState {
    /// Open the preferences modal and snapshot current preferences so `Cancel` can revert edits.
    pub fn begin_open(&mut self) {
        self.snapshot = Some(self.prefs.clone());
        self.open = true;
    }

    /// Close the modal and roll back any unsaved edits made since [`Self::begin_open`].
    pub fn cancel_and_revert(&mut self) -> UiPrefs {
        if let Some(prev) = self.snapshot.take() {
            self.prefs = prev;
        }
        self.open = false;
        theme::set_active(self.prefs.appearance);
        self.prefs.clone()
    }

    /// Commit current edits and close the modal.
    pub fn commit_and_close(&mut self) {
        self.snapshot = None;
        self.open = false;
        theme::set_active(self.prefs.appearance);
    }

    pub fn refresh_tls_status(&mut self, serial: &str, has_lan_code: bool) {
        let dir = elysian_protocol::default_config_dir();
        let has_device_cert = !serial.is_empty()
            && elysian_protocol::load_device_cert(&dir, serial)
                .ok()
                .flatten()
                .is_some();
        self.pinned_certs = usize::from(has_device_cert);
        self.tls_status_label = if has_device_cert {
            format!("Pinned leaf cert active for {serial}")
        } else if has_lan_code {
            "Ready — cert harvests automatically via app_cert_install".into()
        } else {
            "Cloud WebPKI active (connect printer to pin LAN TLS)".into()
        };
    }

    pub fn seeded_demo() -> Self {
        Self {
            open: true,
            prefs: UiPrefs {
                appearance: AppearanceTheme::StudioDark,
                show_axes: true,
                show_grid: true,
                default_transport: TransportPref::TryLanFirst,
                lan_developer_mode: false,
                lan_tls_pinning: true,
                auto_slice: false,
                slice_threads: 0,
                camera_auto_start: true,
                units: DisplayUnits::Millimeters,
            },
            pinned_certs: 1,
            tls_status_label: "Pinned leaf cert active (H2C :8883 & :6000)".into(),
            snapshot: None,
        }
    }

    pub fn view(&self) -> Element<'_, PrefsMsg> {
        let tok = theme::tokens();
        let max_cores = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 64) as u16)
            .unwrap_or(16);
        let thread_label = if self.prefs.slice_threads == 0 {
            format!("Auto ({} logical cores)", self.prefs.effective_threads())
        } else {
            format!("{} worker threads", self.prefs.slice_threads)
        };

        let header = row![
            column![
                text("Preferences").size(17).color(tok.text),
                text("Persisted to ui_prefs.json")
                    .size(11)
                    .color(tok.text_muted),
            ]
            .spacing(2),
            Space::new().width(Fill),
            button(text("✕").size(13).color(tok.text))
                .padding([4, 9])
                .style(|_, s| theme::quiet(s))
                .on_press(PrefsMsg::Close),
        ]
        .align_y(Alignment::Center);

        let appearance_section = section_card(
            "Appearance & Viewport",
            column![
                labeled_row(
                    "Theme",
                    pick_list(
                        AppearanceTheme::ALL,
                        Some(self.prefs.appearance),
                        PrefsMsg::Appearance,
                    )
                    .width(240)
                    .style(theme::choice)
                    .menu_style(theme::menu)
                    .into(),
                ),
                labeled_row(
                    "Display Units",
                    pick_list(DisplayUnits::ALL, Some(self.prefs.units), PrefsMsg::Units)
                        .width(240)
                        .style(theme::choice)
                        .menu_style(theme::menu)
                        .into(),
                ),
                row![
                    checkbox(self.prefs.show_axes)
                        .label("Show buildplate XYZ axes")
                        .on_toggle(PrefsMsg::ShowAxes)
                        .style(theme::tick),
                    Space::new().width(18),
                    checkbox(self.prefs.show_grid)
                        .label("Show buildplate grid")
                        .on_toggle(PrefsMsg::ShowGrid)
                        .style(theme::tick),
                ]
                .align_y(Alignment::Center),
            ]
            .spacing(10)
            .into(),
        );

        let tls_badge_bg = tok.prepare;
        let network_section = section_card(
            "Network, Transport & Security",
            column![
                labeled_row(
                    "Default Print Transport",
                    pick_list(
                        TransportPref::ALL,
                        Some(self.prefs.default_transport),
                        PrefsMsg::DefaultTransport,
                    )
                    .width(240)
                    .style(theme::choice)
                    .menu_style(theme::menu)
                    .into(),
                ),
                checkbox(self.prefs.lan_developer_mode)
                    .label(
                        "LAN Developer Mode (bypass cloud signing requirement when printer allows)"
                    )
                    .on_toggle(PrefsMsg::LanDeveloperMode)
                    .style(theme::tick),
                checkbox(self.prefs.lan_tls_pinning)
                    .label("Strict LAN TLS leaf certificate pinning (:8883 MQTT & :6000 tunnel)")
                    .on_toggle(PrefsMsg::LanTlsPinning)
                    .style(theme::tick),
                container(
                    row![
                        container(text("TLS").size(10).color(Color::WHITE))
                            .padding([2, 6])
                            .style(move |_| container::Style {
                                background: Some(Background::Color(tls_badge_bg)),
                                border: Border {
                                    radius: 3.0.into(),
                                    ..Border::default()
                                },
                                ..container::Style::default()
                            }),
                        text(&self.tls_status_label).size(11).color(tok.text_muted),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .padding([6, 10])
                .width(Fill)
                .style(|_| theme::chip()),
                checkbox(self.prefs.camera_auto_start)
                    .label("Auto-start live chamber camera (TUTK / RTSPS) when entering Device tab")
                    .on_toggle(PrefsMsg::CameraAutoStart)
                    .style(theme::tick),
            ]
            .spacing(10)
            .into(),
        );

        let slicer_section = section_card(
            "Parallel Rust Slic3r Engine",
            column![
                checkbox(self.prefs.auto_slice)
                    .label("Auto-slice plate when switching to Preview or changing presets")
                    .on_toggle(PrefsMsg::AutoSlice)
                    .style(theme::tick),
                column![
                    row![
                        text("Parallel Worker Threads").size(12).color(tok.text),
                        Space::new().width(Fill),
                        text(thread_label).size(12).color(tok.prepare),
                    ],
                    slider(
                        0.0..=f64::from(max_cores),
                        f64::from(self.prefs.slice_threads),
                        |v| PrefsMsg::SliceThreads(v.round() as u16),
                    )
                    .step(1.0)
                    .style(theme::range),
                ]
                .spacing(4),
            ]
            .spacing(10)
            .into(),
        );

        let footer = row![
            button(text("Reset Defaults").size(12).color(tok.text_muted))
                .padding([6, 12])
                .style(|_, s| theme::quiet(s))
                .on_press(PrefsMsg::ResetDefaults),
            Space::new().width(Fill),
            button(text("Cancel").size(12).color(tok.text))
                .padding([6, 14])
                .style(|_, s| theme::quiet(s))
                .on_press(PrefsMsg::Close),
            button(text("Save & Close").size(12).color(Color::WHITE))
                .padding([6, 16])
                .style(|_, s| theme::print_plate(s))
                .on_press(PrefsMsg::SaveAndClose),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let dialog = container(
            column![
                header,
                scrollable(
                    column![appearance_section, network_section, slicer_section]
                        .spacing(12)
                        .padding([0, 4]),
                )
                .style(theme::scroll)
                .height(Fill),
                footer,
            ]
            .spacing(14),
        )
        .padding(20)
        .width(600)
        .max_height(640)
        .style(|_| theme::modal_dialog());

        container(dialog)
            .width(Fill)
            .height(Fill)
            .align_x(iced::alignment::Horizontal::Center)
            .align_y(iced::alignment::Vertical::Center)
            .style(|_| theme::modal_backdrop())
            .into()
    }
}

fn section_card<'a>(title: &'static str, body: Element<'a, PrefsMsg>) -> Element<'a, PrefsMsg> {
    let tok = theme::tokens();
    container(column![text(title).size(13).color(tok.text), body].spacing(8))
        .padding(12)
        .width(Fill)
        .style(|_| theme::card())
        .into()
}

fn labeled_row<'a>(label: &'static str, control: Element<'a, PrefsMsg>) -> Element<'a, PrefsMsg> {
    let tok = theme::tokens();
    row![
        text(label).size(12).color(tok.text_muted),
        Space::new().width(Fill),
        control,
    ]
    .align_y(Alignment::Center)
    .spacing(8)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_prefs_roundtrip_and_legacy_compat() {
        let dir =
            std::env::temp_dir().join(format!("elysian-ui-prefs-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("legacy_prefs.json");
        std::fs::write(&path, br#"{"show_axes": false}"#).expect("write legacy");
        let loaded = UiPrefs::load_from(&path);
        assert!(!loaded.show_axes);
        assert!(loaded.show_grid);
        assert_eq!(loaded.default_transport, TransportPref::TryLanFirst);
        assert_eq!(loaded.units, DisplayUnits::Millimeters);

        let full_path = dir.join("full_prefs.json");
        let custom = UiPrefs {
            appearance: AppearanceTheme::StudioLight,
            default_transport: TransportPref::LanOnly,
            slice_threads: 8,
            units: DisplayUnits::Inches,
            camera_auto_start: true,
            ..UiPrefs::default()
        };
        custom.save_to(&full_path).expect("save");
        let reloaded = UiPrefs::load_from(&full_path);
        assert_eq!(reloaded, custom);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_and_revert_restores_snapshot() {
        let mut st = PrefsState::default();
        st.prefs.appearance = AppearanceTheme::StudioDark;
        st.prefs.show_grid = true;
        st.prefs.units = DisplayUnits::Millimeters;
        st.begin_open();
        st.prefs.appearance = AppearanceTheme::StudioLight;
        st.prefs.show_grid = false;
        st.prefs.units = DisplayUnits::Inches;
        let restored = st.cancel_and_revert();
        assert!(!st.open);
        assert_eq!(restored.appearance, AppearanceTheme::StudioDark);
        assert!(restored.show_grid);
        assert_eq!(restored.units, DisplayUnits::Millimeters);
    }

    #[test]
    fn length_formatting_supports_mm_and_inches() {
        assert_eq!(format_length(25.4, DisplayUnits::Millimeters), "25.40 mm");
        assert_eq!(format_length(25.4, DisplayUnits::Inches), "1.000 in");
        assert!(
            (from_display_length(
                to_display_length(42.5, DisplayUnits::Inches),
                DisplayUnits::Inches
            ) - 42.5)
                .abs()
                < 1e-4
        );
    }
}
