//! Device StatusPanel: live H2C dual-nozzle telemetry, TUTK/RTSPS camera, AMS 2 Pro/HT,
//! Vortex rack, HMS 31B, File Browser, Print Options, Firmware OTA, Print History & Account.

use std::hash::{Hash, Hasher};
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iced::widget::{
    button, checkbox, column, container, image, pick_list, progress_bar, row, scrollable, slider,
    text, text_input, Space,
};
use iced::{Alignment, Background, Border, Color, ContentFit, Element, Fill};

use elysian_device::{
    AmsState, AmsTray, AmsUnit, MachineState, NozzleRackState, NozzleSlot, PrinterBackend,
};
use elysian_protocol::{
    capture_chamber, cloud_error_is_rate_limited, default_config_dir, describe_hms,
    is_valid_tag_uid, jpeg_to_frame, load_cached_catalog, load_cloud_session, save_cloud_session,
    stream_rtsps_frames, stream_ttcode_frames_with_opts, CameraFrameStats, CameraTransport,
    ChamberCapture, CloudApi, CloudBackend, CloudSession, JpegStream, TutkPathMode,
};

use crate::device_ext::{
    format_h2c_status_line, h2c_nozzle_temps, CameraTransportPref, DeviceExtMsg, DeviceSubTab,
};
use crate::theme;
use crate::{lan_from, ChamberResult, Message, MonitorSnapshot, PrintCmd, SendVia};

fn quiet_btn<'a>(content: impl Into<Element<'a, Message>>) -> button::Button<'a, Message> {
    button(content)
        .padding([4, 10])
        .style(|_, status| theme::quiet(status))
}

fn field<'a>(
    placeholder: &'a str,
    value: &str,
    msg: fn(String) -> Message,
) -> text_input::TextInput<'a, Message> {
    text_input(placeholder, value)
        .on_input(msg)
        .style(theme::field)
}

pub(crate) fn parse_tray_color(raw: &str) -> Color {
    let hex: String = raw
        .trim()
        .trim_start_matches('#')
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(6)
        .collect();
    if hex.len() < 6 {
        return Color::from_rgb(0.25, 0.26, 0.28);
    }
    let n = u32::from_str_radix(&hex, 16).unwrap_or(0);
    Color::from_rgb8(
        ((n >> 16) & 0xFF) as u8,
        ((n >> 8) & 0xFF) as u8,
        (n & 0xFF) as u8,
    )
}

pub(crate) const CAMERA_CLOUD_DISCOVER: &str =
    "Cloud MQTT has no JPEG tunnel — discovering LAN IP for :6000…";
pub(crate) const CAMERA_CLOUD_NEED_LAN: &str =
    "Need printer IP + LAN access code (same Wi‑Fi) or a cloud serial for TUTK/Agora liveview.";
pub(crate) const CAMERA_CLOUD_TUTK: &str =
    "connecting camera (LAN RTSPS :322 / JPEG :6000, else native TUTK 1080p)…";
pub(crate) const CAMERA_H2C_CONNECTING: &str =
    "connecting camera (native TUTK 1080p / LAN RTSPS :322)…";
pub(crate) const CAMERA_TUTK_ONLY: &str = "connecting camera (native TUTK 1080p)…";
pub(crate) const CAMERA_CLOUD_P2P: &str =
    "connecting camera (pure Bambu Cloud TUTK P2P / Relay)…";
pub(crate) const CAMERA_CLOUD_RELAY: &str =
    "connecting camera (forced Bambu Cloud TUTK Relay :3478)…";
pub(crate) const CAMERA_RTSPS_ONLY: &str = "connecting camera (LAN RTSPS :322)…";
pub(crate) const CAMERA_RTSPS_DISABLED: &str =
    "LAN RTSPS :322 disabled by printer (Cloud Mode) — select Auto or TUTK 1080p.";

pub(crate) fn lan_ready(host: &str, code: &str) -> bool {
    !host.is_empty() && !code.is_empty()
}

/// True for models whose `:6000` port is the CTRL file tunnel rather than raw MJPEG (X1/H2/P2).
pub(crate) fn serial_prefers_rtsps_or_tutk(serial: &str) -> bool {
    let s = serial.trim().to_ascii_uppercase();
    s.starts_with("31B")
        || s.starts_with("094")
        || s.starts_with("00M")
        || s.starts_with("03W")
        || s.starts_with("22E")
}

/// Initial camera connecting banner tailored to printer model, transport preference, and `ipcam.rtsp_url`.
pub(crate) fn initial_camera_note(
    serial: &str,
    host: &str,
    code: &str,
    pref: CameraTransportPref,
    rtsp_disabled: bool,
) -> &'static str {
    match pref {
        CameraTransportPref::Tutk => CAMERA_TUTK_ONLY,
        CameraTransportPref::CloudTutk => CAMERA_CLOUD_P2P,
        CameraTransportPref::CloudRelay => CAMERA_CLOUD_RELAY,
        CameraTransportPref::RtspsLan => {
            if rtsp_disabled {
                CAMERA_RTSPS_DISABLED
            } else {
                CAMERA_RTSPS_ONLY
            }
        }
        CameraTransportPref::Auto => {
            if rtsp_disabled {
                CAMERA_TUTK_ONLY
            } else if serial_prefers_rtsps_or_tutk(serial) {
                CAMERA_H2C_CONNECTING
            } else if lan_ready(host, code) {
                "connecting camera (LAN JPEG :6000 / RTSPS :322)…"
            } else {
                CAMERA_CLOUD_TUTK
            }
        }
    }
}

/// `iced_wgpu::image::cache::Cache::upload_raster` only uploads raster textures
/// synchronously on the first draw when `rgba.len() < 2 MiB`; larger frames (such
/// as 1680×1080 = 7.25 MiB) are deferred to an async worker and return `None` on
/// that frame — causing live 30 fps video to flicker black because each new frame
/// replaces the handle before the background upload completes.
///
/// Downscale live camera preview textures cleanly below 2 MiB (e.g. 1680×1080 →
/// 840×540 = 1.81 MiB via 2×2 box filtering) so every frame uploads synchronously
/// with zero flicker and 4× lower GPU bandwidth while preserving the true decoded
/// `(chamber_width, chamber_height)` in the status bar.
const ICED_MAX_SYNC_RGBA_BYTES: usize = 2 * 1024 * 1024;

pub(crate) fn camera_preview_rgba(width: u32, height: u32, rgba: Vec<u8>) -> (u32, u32, Vec<u8>) {
    if rgba.len() < ICED_MAX_SYNC_RGBA_BYTES || width < 2 || height < 2 {
        return (width, height, rgba);
    }
    let expected = (width as usize).saturating_mul(height as usize).saturating_mul(4);
    if rgba.len() < expected {
        return (width, height, rgba);
    }
    let mut step = 2u32;
    while ((width / step) as usize)
        .saturating_mul((height / step) as usize)
        .saturating_mul(4)
        >= ICED_MAX_SYNC_RGBA_BYTES
    {
        step += 1;
    }
    let dw = (width / step).max(1);
    let dh = (height / step).max(1);
    let mut out = vec![0u8; (dw as usize) * (dh as usize) * 4];
    let w = width as usize;
    let s = step as usize;
    if s == 2 {
        for y in 0..dh as usize {
            let row0 = (y * 2) * w * 4;
            let row1 = (y * 2 + 1) * w * 4;
            let dst_row = y * (dw as usize) * 4;
            for x in 0..dw as usize {
                let p00 = row0 + (x * 2) * 4;
                let p01 = p00 + 4;
                let p10 = row1 + (x * 2) * 4;
                let p11 = p10 + 4;
                let d = dst_row + x * 4;
                for c in 0..4 {
                    let sum = u16::from(rgba[p00 + c])
                        + u16::from(rgba[p01 + c])
                        + u16::from(rgba[p10 + c])
                        + u16::from(rgba[p11 + c]);
                    out[d + c] = ((sum + 2) >> 2) as u8;
                }
            }
        }
    } else {
        for y in 0..dh as usize {
            let sy = (y * s).min(height as usize - 1);
            let src_row = sy * w * 4;
            let dst_row = y * (dw as usize) * 4;
            for x in 0..dw as usize {
                let sx = (x * s).min(w - 1);
                let src = src_row + sx * 4;
                let dst = dst_row + x * 4;
                out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
            }
        }
    }
    (dw, dh, out)
}

pub(crate) fn camera_preview_handle(width: u32, height: u32, rgba: Vec<u8>) -> image::Handle {
    let (dw, dh, pixels) = camera_preview_rgba(width, height, rgba);
    image::Handle::from_rgba(dw, dh, pixels)
}

pub(crate) fn format_camera_stats_line(
    width: u32,
    height: u32,
    live: bool,
    demo_mode: bool,
    fps: f32,
    frame_count: u64,
    fec_recovered: usize,
) -> String {
    if width > 0 {
        let mut parts = vec![format!("{width}×{height}")];
        if fps >= 0.1 {
            parts.push(format!("{fps:.1} fps"));
        }
        if frame_count > 0 {
            parts.push(format!("#{frame_count}"));
        }
        if fec_recovered > 0 {
            parts.push(format!("FEC+{fec_recovered}"));
        }
        let state = if live {
            "live"
        } else if demo_mode {
            "TUTK 1080p"
        } else {
            "paused"
        };
        parts.push(state.to_string());
        parts.join(" · ")
    } else if live {
        "connecting…".into()
    } else {
        "no frame".into()
    }
}

/// Bambu Studio unified AMS slot name (`A1`–`A4`, `B1`–`B4`, `C1`–`C4`, `D1`–`D4`, `HT1`, `Ext R`/`Ext L`).
pub(crate) fn format_ams_slot_name(ams_id: u8, slot_id: u8) -> String {
    if ams_id == 255 || slot_id == 255 {
        return "Ext R".into();
    }
    if ams_id == 254 || slot_id == 254 {
        return "Ext L".into();
    }
    if ams_id >= 128 {
        return format!("HT{}", u16::from(ams_id - 128) + 1);
    }
    let unit_letter = match ams_id {
        0 => 'A',
        1 => 'B',
        2 => 'C',
        3 => 'D',
        other => return format!("AMS{}-{}", other + 1, slot_id + 1),
    };
    format!("{unit_letter}{}", slot_id + 1)
}

/// Returns `Some(label)` (`"R"`, `"L"`, or `"ACTIVE"`) if `tray` is currently loaded in an extruder.
///
/// Handles H2C & multi-AMS printers where `ams.active_slot` is `255` and live active trays are
/// reported via `machine.extruders[].snow` (`(ams_id << 8) | slot_id`).
pub(crate) fn tray_active_extruder(
    machine: &MachineState,
    ams: &AmsState,
    tray: &AmsTray,
) -> Option<&'static str> {
    for ext in &machine.extruders.extruders {
        if let Some((a, s)) = ext.snow_slot() {
            if a == tray.ams_id && s == tray.id {
                return Some(if machine.extruders.is_dual() {
                    if ext.id == 0 {
                        "R"
                    } else {
                        "L"
                    }
                } else {
                    "ACTIVE"
                });
            }
        }
    }
    if machine.extruders.extruders.is_empty()
        && ams.units.len() <= 1
        && tray.ams_id == 0
        && ams.active_slot == Some(tray.id)
    {
        return Some("ACTIVE");
    }
    None
}

/// Decode AMS-to-nozzle routing badge for dual-nozzle H2C / Track Switch units.
pub(crate) fn ams_nozzle_routing_badge(machine: &MachineState, unit: &AmsUnit) -> Option<String> {
    if !machine.extruders.is_dual()
        && !machine.supports_nozzle_rack()
        && !machine.supports_fila_switch()
    {
        return None;
    }
    if unit.bound_extruder == 0xE {
        let switch_label = if unit.switch_input == 1 {
            "Switch A"
        } else {
            "Switch B"
        };
        let target = if unit.switch_input == 1 {
            machine.fila_switch.out_a_extruder
        } else {
            machine.fila_switch.out_b_extruder
        };
        let nozzle = match target {
            Some(0) => " → Right (T1)",
            Some(1) => " → Left (T0)",
            _ => "",
        };
        Some(format!("{switch_label}{nozzle}"))
    } else if unit.bound_extruder == 0 {
        Some("→ Right (T1)".into())
    } else if unit.bound_extruder == 1 {
        Some("→ Left (T0)".into())
    } else {
        None
    }
}

/// Human-readable calibration / print stage label from `mc_print_stage`.
pub(crate) fn decode_print_stage_label(raw: &str, gcode_state: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return match gcode_state {
            "RUNNING" => "Printing".into(),
            "PAUSE" | "PAUSED" => "Paused".into(),
            "PREPARE" => "Preparing".into(),
            "FINISH" => "Completed".into(),
            "FAILED" => "Failed".into(),
            _ => "Idle".into(),
        };
    }
    match trimmed {
        "0" | "255" => {
            if gcode_state == "RUNNING" {
                "Printing".into()
            } else {
                "Idle".into()
            }
        }
        "1" => "Auto Bed Leveling".into(),
        "2" => "Heatbed Preheating".into(),
        "3" => "Vibration Compensation".into(),
        "4" => "Changing Filament".into(),
        "5" => "M400 Pause".into(),
        "6" => "Filament Runout Pause".into(),
        "7" => "Heating Hotend".into(),
        "8" => "Flow Dynamics Calibration".into(),
        "9" => "Scanning Bed Surface".into(),
        "10" => "Inspecting First Layer".into(),
        "11" => "Identifying Build Plate".into(),
        "12" => "Calibrating Micro Lidar".into(),
        "13" => "Homing Toolhead".into(),
        "14" => "Cleaning Nozzle Tip".into(),
        "15" => "Checking Extruder Temp".into(),
        "16" => "Paused by User".into(),
        "17" => "Front Cover Off".into(),
        "21" => "Calibrating Extrusion Flow".into(),
        "22" => "Filament Unloading".into(),
        "24" => "Filament Loading".into(),
        "25" => "Motor Noise Calibration".into(),
        other => other.to_string(),
    }
}

/// Parse RSSI integer dBm (e.g. `"-44dBm"`) to `0..=4` Wi-Fi signal bars.
pub(crate) fn wifi_signal_bars(raw: &str) -> u8 {
    let digits: String = raw
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    let Ok(dbm) = digits.parse::<i32>() else {
        return 0;
    };
    if dbm >= -55 {
        4
    } else if dbm >= -67 {
        3
    } else if dbm >= -78 {
        2
    } else if dbm >= -90 {
        1
    } else {
        0
    }
}

impl crate::App {
    pub(crate) fn can_monitor(&self) -> bool {
        lan_ready(&self.host, &self.access_code) || self.has_bearer
    }

    pub(crate) fn ams_chips(&self) -> Element<'_, Message> {
        let mut r = row![];
        if self.settings.filament_map.is_empty() {
            r = r.push(
                text("Filament mapping: —")
                    .size(11)
                    .color(theme::TEXT_MUTED),
            );
        }
        for (i, mapped) in self.settings.filament_map.iter().enumerate() {
            r = r.push(
                quiet_btn(text(format!("F{}→T{mapped}", i + 1)).size(11))
                    .on_press(Message::CycleAmsMap(i)),
            );
        }
        r.spacing(4).into()
    }

    #[allow(dead_code)]
    pub(crate) fn ams_load_row(&self) -> Element<'_, Message> {
        let mut r = row![];
        if self.ams.trays.is_empty() && self.ams.vt_tray.is_none() && self.ams.vir_slots.is_empty() {
            r = r.push(text("Load / Unload: —").size(11).color(theme::TEXT_MUTED));
        }
        let mut unloaded = Vec::new();
        for tray in &self.ams.trays {
            let ams_id = tray.ams_id;
            let slot_id = tray.id;
            let tag = format_ams_slot_name(ams_id, slot_id);
            r = r.push(
                quiet_btn(text(format!("Load {tag}")).size(11)).on_press(Message::DeviceExt(
                    DeviceExtMsg::AmsLoadWithExtruder { ams_id, slot_id },
                )),
            );
            if !unloaded.contains(&ams_id) {
                unloaded.push(ams_id);
                r = r.push(
                    quiet_btn(text(format!("Unload AMS {}", ams_id + 1)).size(11)).on_press(
                        Message::DeviceExt(DeviceExtMsg::AmsUnloadActive { ams_id }),
                    ),
                );
            }
        }
        if let Some(vt) = &self.ams.vt_tray {
            r = r.push(
                quiet_btn(text("Load External Spool").size(11)).on_press(Message::DeviceExt(
                    DeviceExtMsg::AmsLoadWithExtruder {
                        ams_id: vt.ams_id,
                        slot_id: vt.id,
                    },
                )),
            );
        }
        r.spacing(4).wrap().into()
    }

    pub(crate) fn monitor_line(&self) -> String {
        if self.mqtt_status.is_empty() && !self.machine.online {
            return "AMS: —".into();
        }
        format_h2c_status_line(&self.machine, &self.ams)
    }

    fn camera_pane(&self) -> Element<'_, Message> {
        let rtsp_disabled = self.machine.ipcam.rtsp_url.eq_ignore_ascii_case("disable");
        let display_note = if self.camera_note.starts_with("connecting JPEG :6000")
            && (serial_prefers_rtsps_or_tutk(&self.serial) || rtsp_disabled)
        {
            initial_camera_note(
                &self.serial,
                &self.host,
                &self.access_code,
                self.device_ext.camera_pref,
                rtsp_disabled,
            )
        } else {
            self.camera_note.as_str()
        };
        let body: Element<'_, Message> = if let Some(handle) = &self.chamber_handle {
            image(handle.clone())
                .width(Fill)
                .height(250)
                .content_fit(ContentFit::Contain)
                .into()
        } else if !display_note.is_empty() {
            text(display_note)
                .size(12)
                .color(theme::TEXT_MUTED)
                .into()
        } else {
            text("Native TUTK 1080p (H2C/X1/P2/A1) or LAN RTSPS :322 (clean stop on tab leave).")
                .size(12)
                .color(theme::TEXT_MUTED)
                .into()
        };
        let size = format_camera_stats_line(
            self.chamber_width,
            self.chamber_height,
            self.camera_live,
            self.device_ext.demo_mode,
            self.camera_fps,
            self.camera_frame_count,
            self.camera_fec_recovered,
        );
        let stats_color = if self.camera_live && self.chamber_width > 0 {
            theme::PREPARE
        } else {
            theme::TEXT_MUTED
        };
        card(
            "Live Camera",
            column![
                container(body)
                    .width(Fill)
                    .height(256)
                    .padding(6)
                    .style(|_| {
                        let p = theme::tokens();
                        container::Style {
                            background: Some(Background::Color(p.header)),
                            border: Border {
                                color: p.card_border,
                                width: 1.0,
                                radius: 4.0.into(),
                            },
                            ..container::Style::default()
                        }
                    }),
                row![
                    text(size).size(11).color(stats_color),
                    Space::new().width(Fill),
                    button(text("Start").size(12))
                        .padding([4, 10])
                        .style(|_, s| theme::slice_plate(s))
                        .on_press(Message::CameraPlay),
                    quiet_btn(text("Stop").size(12)).on_press(Message::CameraStop),
                    quiet_btn(text("Reconnect").size(12)).on_press(Message::CameraReconnect),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
                self.device_ext
                    .view_camera_ext_controls(
                        &self.machine,
                        self.camera_active_transport,
                        self.camera_live,
                    )
                    .map(Message::DeviceExt),
            ]
            .spacing(8),
        )
    }

    fn task_pane(&self) -> Element<'_, Message> {
        let state = if self.machine.gcode_state.is_empty() {
            "IDLE"
        } else {
            self.machine.gcode_state.as_str()
        };
        let job_title = if !self.machine.subtask_name.is_empty() {
            self.machine.subtask_name.as_str()
        } else if !self.machine.gcode_file.is_empty() {
            self.machine.gcode_file.as_str()
        } else {
            "No active job"
        };
        let stage_label = decode_print_stage_label(&self.machine.mc_print_stage, state);
        let remain = if self.machine.mc_remaining_time_min >= 60 {
            format!(
                "{}h {}m",
                self.machine.mc_remaining_time_min / 60,
                self.machine.mc_remaining_time_min % 60
            )
        } else {
            format!("{}m", self.machine.mc_remaining_time_min)
        };

        let mut chips = row![].spacing(6);
        if self.machine.extruders.is_dual() {
            let (ra, rt, la, lt) = h2c_nozzle_temps(&self.machine);
            chips = chips
                .push(temp_chip("Nozzle R", ra, rt))
                .push(temp_chip("Nozzle L", la, lt));
        } else {
            chips = chips.push(temp_chip(
                "Nozzle",
                self.machine.nozzle_temp_c,
                self.machine.nozzle_target_c,
            ));
        }
        chips = chips
            .push(temp_chip(
                "Bed",
                self.machine.bed_temp_c,
                self.machine.bed_target_c,
            ))
            .push(temp_chip(
                "Chamber",
                self.machine.chamber_temp_c,
                self.machine.chamber_target_c,
            ));

        // Active-job cover thumbnail (from job cover / bed preview / clean print-progress plate)
        let cover_box: Element<'_, Message> = if let Some(img) = self
            .device_ext
            .active_job_cover
            .as_ref()
            .or(self.device_ext.files.bed_preview.as_ref())
        {
            container(
                image(img.handle.clone())
                    .width(78)
                    .height(78)
                    .content_fit(ContentFit::Cover),
            )
            .padding(2)
            .style(|_| theme::chip())
            .into()
        } else {
            let accent = match state {
                "RUNNING" => theme::PREPARE,
                "PAUSE" | "PAUSED" => theme::PLATE_ORANGE,
                "FAILED" => Color::from_rgb8(0xE0, 0x6C, 0x69),
                _ => theme::TEXT_MUTED,
            };
            container(
                column![
                    text(format!("{}%", self.machine.mc_percent))
                        .size(16)
                        .color(accent),
                    text(state).size(9).color(theme::TEXT_MUTED),
                ]
                .spacing(2)
                .align_x(Alignment::Center),
            )
            .width(78)
            .height(78)
            .align_x(Alignment::Center)
            .align_y(Alignment::Center)
            .style(move |_| container::Style {
                background: Some(Background::Color(Color { a: 0.12, ..accent })),
                border: Border {
                    color: accent,
                    width: 1.0,
                    radius: 4.0.into(),
                },
                ..container::Style::default()
            })
            .into()
        };

        // Calibration / stage badge + connection summary badge
        let stage_color = if state == "RUNNING" && stage_label != "Printing" {
            theme::PREVIEW
        } else if state == "RUNNING" {
            theme::PREPARE
        } else if matches!(state, "PAUSE" | "PAUSED") {
            theme::PLATE_ORANGE
        } else {
            theme::TEXT_MUTED
        };
        let ip_summary = if !self.host.is_empty() {
            self.host.as_str()
        } else if !self.machine.lan_ip.is_empty() {
            self.machine.lan_ip.as_str()
        } else {
            "Cloud"
        };
        let mode_label = if self.machine.developer_mode {
            "LAN Dev Mode"
        } else if lan_ready(&self.host, &self.access_code) {
            "LAN + Cloud"
        } else {
            "Cloud Mode"
        };
        let access_summary = if !self.access_code.is_empty() {
            "Access code set"
        } else {
            "No LAN code"
        };

        let job_summary = column![
            row![
                text(job_title).size(14).width(Fill),
                monitor_pill(stage_label, stage_color),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            progress_bar(0.0..=100.0, f32::from(self.machine.mc_percent)).girth(8),
            text(format!(
                "{}% · layer {}/{} · remaining {remain} · speed lvl {}",
                self.machine.mc_percent,
                self.machine.layer_num,
                self.machine.total_layer_num,
                self.machine.spd_lvl,
            ))
            .size(12)
            .color(theme::TEXT_MUTED),
            row![
                monitor_pill(format!("IP: {ip_summary}"), theme::PREVIEW),
                monitor_pill(mode_label.into(), theme::TEXT_MUTED),
                monitor_pill(access_summary.into(), theme::TEXT_MUTED),
            ]
            .spacing(6)
            .wrap(),
        ]
        .spacing(6)
        .width(Fill);

        let stop_row: Element<'_, Message> = if self.stop_confirm {
            row![
                text("Stop this print?").size(12).color(theme::PLATE_ORANGE),
                quiet_btn("Cancel").on_press(Message::StopCancel),
                quiet_btn(text("Confirm Stop").color(Color::from_rgb8(0xE0, 0x6C, 0x69)))
                    .on_press(Message::StopConfirm),
            ]
            .spacing(6)
            .align_y(Alignment::Center)
            .into()
        } else {
            row![
                quiet_btn("Pause").on_press(Message::Pause),
                quiet_btn("Resume").on_press(Message::Resume),
                quiet_btn(text("Stop").color(Color::from_rgb8(0xE0, 0x6C, 0x69)))
                    .on_press(Message::Stop),
                Space::new().width(8),
                text("Speed:").size(11).color(theme::TEXT_MUTED),
                speed_btn(self.machine.spd_lvl == 1, "Silent", 1),
                speed_btn(self.machine.spd_lvl == 2, "Std", 2),
                speed_btn(self.machine.spd_lvl == 3, "Sport", 3),
                speed_btn(self.machine.spd_lvl == 4, "Ludicrous", 4),
                Space::new().width(8),
                quiet_btn("Light On").on_press(Message::ChamberLight(true)),
                quiet_btn("Light Off").on_press(Message::ChamberLight(false)),
            ]
            .spacing(4)
            .align_y(Alignment::Center)
            .wrap()
            .into()
        };

        card(
            "Active Job & Telemetry",
            column![
                row![cover_box, job_summary]
                    .spacing(10)
                    .align_y(Alignment::Center),
                chips.wrap(),
                stop_row,
            ]
            .spacing(8),
        )
    }

    #[allow(dead_code)]
    fn controls_pane(&self) -> Element<'_, Message> {
        card(
            "Quick Controls (Legacy)",
            column![
                row![
                    field("bed °C", &self.control_bed, Message::BedSet),
                    quiet_btn("Set bed").on_press(Message::SendBed),
                    field("nozzle °C", &self.control_nozzle, Message::NozzleSet),
                    quiet_btn("Set nozzle").on_press(Message::SendNozzle),
                ]
                .spacing(6),
                row![
                    text(format!("Fan {}", self.control_fan))
                        .size(12)
                        .color(theme::TEXT_MUTED),
                    slider(0.0..=255.0, f64::from(self.control_fan), Message::FanSet)
                        .step(1.0)
                        .style(theme::range),
                    quiet_btn("Set fan").on_press(Message::SendFan),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            ]
            .spacing(8),
        )
    }

    pub(crate) fn ams_pane(&self) -> Element<'_, Message> {
        let units = if self.ams.units.is_empty()
            && (!self.ams.trays.is_empty() || self.ams.humidity.is_some())
        {
            vec![AmsUnit {
                id: 0,
                humidity: self.ams.humidity,
                humidity_percent: None,
                temp: self.ams.unit_temp,
                dry_time_min: None,
                dry_status: 0,
                ..Default::default()
            }]
        } else {
            self.ams.units.clone()
        };
        let mut body = column![].spacing(10);
        if units.is_empty() && self.ams.vt_tray.is_none() && self.ams.vir_slots.is_empty() {
            body = body.push(
                text("AMS has not been initialized. Please initialize it before use.")
                    .size(12)
                    .color(theme::TEXT_MUTED),
            );
        }
        for unit in &units {
            body = body.push(self.ams_unit_card(unit));
        }
        if let Some(vt) = &self.ams.vt_tray {
            let active = tray_active_extruder(&self.machine, &self.ams, vt);
            body = body.push(tray_card(vt, active));
        }
        card(
            "AMS 2 Pro / HT & Trays",
            column![body, self.ams_chips()].spacing(8),
        )
    }

    fn ams_unit_card(&self, unit: &AmsUnit) -> Element<'_, Message> {
        let trays: Vec<_> = self
            .ams
            .trays
            .iter()
            .filter(|t| t.ams_id == unit.id)
            .collect();
        let mut tray_row = row![].spacing(6);
        if trays.is_empty() {
            tray_row = tray_row.push(text("no trays").size(11).color(theme::TEXT_MUTED));
        }
        for tray in &trays {
            let active = tray_active_extruder(&self.machine, &self.ams, tray);
            tray_row = tray_row.push(tray_card(tray, active));
        }
        let summary = ams_unit_summary(unit);
        let open = self.dry_ams == Some(unit.id);
        let mut title_row = row![text(unit.display_name()).size(13)]
            .spacing(6)
            .align_y(Alignment::Center);
        if let Some(route) = ams_nozzle_routing_badge(&self.machine, unit) {
            title_row = title_row.push(monitor_pill(route, theme::PREVIEW));
        }
        title_row = title_row.push(Space::new().width(Fill)).push(
            quiet_btn(text("Unload").size(10)).on_press(Message::DeviceExt(
                DeviceExtMsg::AmsUnloadActive { ams_id: unit.id },
            )),
        );
        let mut col = column![
            row![
                humidity_icon(unit.humidity, unit.is_drying()),
                column![
                    title_row,
                    quiet_btn(text(summary).size(11)).on_press(Message::AmsDryToggle(unit.id)),
                ]
                .spacing(3)
                .width(Fill),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            tray_row.wrap(),
        ]
        .spacing(8);
        if open {
            col = col.push(
                self.ams_dry_popup(
                    unit,
                    trays
                        .first()
                        .map(|t| t.filament_type.as_str())
                        .unwrap_or("PLA"),
                ),
            );
        }
        container(col)
            .padding(8)
            .width(Fill)
            .style(|_| theme::chip())
            .into()
    }

    fn ams_dry_popup(&self, unit: &AmsUnit, filament: &str) -> Element<'_, Message> {
        let remain = unit.dry_time_min.map(|m| {
            if m >= 60 {
                format!("{}h {}m", m / 60, m % 60)
            } else {
                format!("{m} min")
            }
        });
        let humidity = match (unit.humidity, unit.humidity_percent) {
            (_, Some(p)) => format!("{p}%"),
            (Some(h), None) => format!("level {h}"),
            _ => "—".into(),
        };
        let temp = unit
            .temp
            .map(|t| format!("{t:.0}°C"))
            .unwrap_or_else(|| "—".into());
        let mut col = column![
            text("AMS Dryness Control").size(13),
            text(unit.dry_status_label()).size(12),
            text(format!("Humidity  {humidity}"))
                .size(11)
                .color(theme::TEXT_MUTED),
            text(format!("Temperature  {temp}"))
                .size(11)
                .color(theme::TEXT_MUTED),
            text(format!("Left Time  {}", remain.as_deref().unwrap_or("—")))
                .size(11)
                .color(theme::TEXT_MUTED),
        ]
        .spacing(6);
        if unit.supports_drying() {
            col = col.push(
                column![
                    text("Filament Drying Settings").size(12),
                    text(format!("Filament  {filament}"))
                        .size(11)
                        .color(theme::TEXT_MUTED),
                    row![
                        field("Temperature °C", &self.dry_temp, Message::AmsDryTemp),
                        field("Hours", &self.dry_hours, Message::AmsDryHours),
                    ]
                    .spacing(6),
                    checkbox(self.dry_rotate)
                        .label("Rotate spool when drying")
                        .on_toggle(Message::AmsDryRotate)
                        .style(theme::tick),
                    row![
                        quiet_btn(text("Start").size(11)).on_press(Message::AmsDryStart(unit.id)),
                        quiet_btn(text("Stop").size(11)).on_press(Message::AmsDryStop(unit.id)),
                    ]
                    .spacing(6),
                ]
                .spacing(6),
            );
        }
        col.into()
    }

    pub(crate) fn rack_pane(&self) -> Option<Element<'_, Message>> {
        if !self.machine.nozzle_rack.supported {
            return None;
        }
        let rack = &self.machine.nozzle_rack;
        let mut slots = row![].spacing(6);
        for (i, slot) in rack.toolhead.iter().enumerate() {
            let label = if i == 0 { "Head R" } else { "Head L" };
            slots = slots.push(nozzle_slot_card(label, slot));
        }
        for slot in &rack.rack {
            slots = slots.push(nozzle_slot_card(&format!("#{}", slot.id + 1), slot));
        }
        let warn = if self.rack_pending.is_some() {
            column![
                text("Warning").size(13),
                text("The toolhead and hotend rack may move. Please keep your hands away from the chamber.")
                    .size(11)
                    .color(theme::TEXT_MUTED),
                row![
                    quiet_btn(text("OK").size(11)).on_press(Message::RackWarnConfirm),
                    quiet_btn(text("Cancel").size(11)).on_press(Message::RackWarnCancel),
                ]
                .spacing(6),
            ]
            .spacing(6)
        } else {
            column![].spacing(0)
        };
        Some(card(
            "Vortex Induction Hotend Rack",
            column![
                text(format!(
                    "{} · {}",
                    rack.status_label(),
                    rack.position_label()
                ))
                .size(12)
                .color(theme::TEXT_MUTED),
                slots.wrap(),
                row![
                    quiet_btn(text("Refresh Nozzle").size(11))
                        .on_press(Message::DeviceExt(DeviceExtMsg::RefreshNozzle)),
                    quiet_btn(text("Read All").size(11)).on_press(Message::RackReadAll),
                    quiet_btn(text("Go Home").size(11)).on_press(Message::RackMove(0)),
                    quiet_btn(text("Row A").size(11)).on_press(Message::RackMove(1)),
                    quiet_btn(text("Row B").size(11)).on_press(Message::RackMove(2)),
                    quiet_btn(text("Confirm").size(11)).on_press(Message::RackConfirmAll),
                ]
                .spacing(5)
                .wrap(),
                warn,
            ]
            .spacing(8),
        ))
    }

    fn connection_card(&self) -> Element<'_, Message> {
        let device_labels: Vec<String> = self.cloud_devices.iter().map(|d| d.label()).collect();
        let selected_device = self
            .selected_device
            .as_ref()
            .and_then(|id| self.cloud_devices.iter().find(|d| &d.dev_id == id))
            .map(|d| d.label());
        card(
            "Connection, Account & Print Job Defaults",
            column![
                row![
                    checkbox(self.live_monitor)
                        .label("Persistent Live MqttSession")
                        .on_toggle(Message::LiveMonitor)
                        .style(theme::tick),
                    Space::new().width(Fill),
                    quiet_btn("Manual Snapshot").on_press(Message::RefreshStatus),
                    quiet_btn("Refresh HMS Catalog").on_press(Message::RefreshHms),
                ]
                .spacing(8)
                .align_y(Alignment::Center)
                .wrap(),
                text(format!(
                    "region {} · user {} · Bearer {}",
                    if self.cloud_region.is_empty() {
                        "us"
                    } else {
                        self.cloud_region.as_str()
                    },
                    if self.cloud_user.is_empty() {
                        "—"
                    } else {
                        self.cloud_user.as_str()
                    },
                    if self.has_bearer { "present" } else { "missing" }
                ))
                .size(12)
                .color(theme::TEXT_MUTED),
                row![
                    quiet_btn("Import Studio").on_press(Message::ImportStudio),
                    quiet_btn("Extract keys").on_press(Message::ExtractKeys),
                    quiet_btn("Discover LAN").on_press(Message::Discover),
                    quiet_btn("Refresh Cloud Devices").on_press(Message::RefreshDevices),
                ]
                .spacing(6)
                .wrap(),
                row![
                    pick_list(device_labels, selected_device, Message::PickDevice)
                        .placeholder("cloud device")
                        .style(theme::choice)
                        .menu_style(theme::menu),
                    pick_list(
                        vec![SendVia::LanFtps, SendVia::CloudUpload],
                        Some(self.send_via),
                        Message::SendVia
                    )
                    .style(theme::choice)
                    .menu_style(theme::menu),
                ]
                .spacing(8)
                .wrap(),
                row![
                    field("printer IP", &self.host, Message::Host),
                    field("LAN access code", &self.access_code, Message::AccessCode).secure(true),
                    field("serial (optional)", &self.serial, Message::Serial),
                ]
                .spacing(6),
                self.login_fields(),
                row![
                    checkbox(self.project_opts.bed_leveling)
                        .label("Bed level")
                        .on_toggle(Message::ProjectBedLevel)
                        .style(theme::tick),
                    checkbox(self.project_opts.flow_cali)
                        .label("Flow cali")
                        .on_toggle(Message::ProjectFlowCali)
                        .style(theme::tick),
                    checkbox(self.project_opts.vibration_cali)
                        .label("Vibration cali")
                        .on_toggle(Message::ProjectVibrationCali)
                        .style(theme::tick),
                    checkbox(self.project_opts.layer_inspect)
                        .label("Layer inspect")
                        .on_toggle(Message::ProjectLayerInspect)
                        .style(theme::tick),
                    checkbox(self.project_opts.timelapse)
                        .label("Timelapse")
                        .on_toggle(Message::ProjectTimelapse)
                        .style(theme::tick),
                ]
                .spacing(12)
                .wrap(),
            ]
            .spacing(8),
        )
    }

    #[allow(dead_code)]
    pub(crate) fn monitor_controls(&self) -> Element<'_, Message> {
        column![self.task_pane(), self.controls_pane()]
            .spacing(10)
            .into()
    }

    fn device_header_bar(&self) -> Element<'_, Message> {
        // Real printer name: prefer bound CloudDevice name, else machine.name (never job subtask_name), else serial.
        let cloud_dev = self
            .selected_device
            .as_ref()
            .and_then(|id| self.cloud_devices.iter().find(|d| &d.dev_id == id))
            .or_else(|| {
                if self.serial.is_empty() {
                    None
                } else {
                    self.cloud_devices.iter().find(|d| d.dev_id == self.serial)
                }
            });
        let cloud_name = cloud_dev
            .map(|d| {
                if !d.name.is_empty() {
                    d.name.as_str()
                } else {
                    d.dev_name.as_str()
                }
            })
            .unwrap_or("");
        let printer_name = if !cloud_name.is_empty() {
            cloud_name.to_string()
        } else if !self.machine.name.is_empty()
            && self.machine.name != self.machine.subtask_name
            && self.machine.name != self.machine.gcode_file
        {
            self.machine.name.clone()
        } else if !self.serial.is_empty() {
            format!("Printer {}", self.serial)
        } else if !self.machine.serial.is_empty() {
            format!("Printer {}", self.machine.serial)
        } else {
            "Device".into()
        };

        let is_online = self.machine.online
            || self.device_ext.lan_connected
            || self.device_ext.cloud_connected
            || self.device_ext.demo_mode
            || cloud_dev.is_some_and(|d| d.online);

        let device_labels: Vec<String> = self.cloud_devices.iter().map(|d| d.label()).collect();
        let selected_device = cloud_dev.map(|d| d.label());

        let ip_badge_text = if !self.host.is_empty() {
            format!("LAN {}", self.host)
        } else if !self.machine.lan_ip.is_empty() {
            format!("LAN {}", self.machine.lan_ip)
        } else if self.device_ext.cloud_connected || self.has_bearer {
            "Cloud".into()
        } else {
            "No IP".into()
        };

        let state = if self.machine.gcode_state.is_empty() {
            "IDLE"
        } else {
            self.machine.gcode_state.as_str()
        };
        let stage_color = match state {
            "RUNNING" => theme::PREPARE,
            "PAUSE" | "PAUSED" => theme::PLATE_ORANGE,
            "FAILED" => Color::from_rgb8(0xE0, 0x6C, 0x69),
            _ => theme::TEXT_MUTED,
        };
        let stage_text = {
            let decoded = decode_print_stage_label(&self.machine.mc_print_stage, state);
            if decoded.eq_ignore_ascii_case(state) || state == "IDLE" {
                state.to_string()
            } else {
                format!("{state} · {decoded}")
            }
        };

        let mut header_row = row![
            online_dot(is_online),
            text(printer_name).size(18),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        if !device_labels.is_empty() {
            header_row = header_row.push(
                pick_list(device_labels, selected_device, Message::PickDevice)
                    .placeholder("Switch printer…")
                    .text_size(11)
                    .style(theme::choice)
                    .menu_style(theme::menu),
            );
        }

        header_row = header_row
            .push(monitor_pill(
                self.device_ext.transport_badge.label().into(),
                self.device_ext.transport_badge.color(),
            ))
            .push(monitor_pill(ip_badge_text, theme::PREVIEW))
            .push(wifi_bars_widget(&self.machine.wifi_signal))
            .push(monitor_pill(stage_text, stage_color))
            .push(Space::new().width(Fill))
            .push(
                quiet_btn(text("PushAll").size(11))
                    .on_press(Message::DeviceExt(DeviceExtMsg::RequestPushAll)),
            )
            .push(
                quiet_btn(text("Modules").size(11))
                    .on_press(Message::DeviceExt(DeviceExtMsg::RequestVersion)),
            );

        let mut tabs = row![].spacing(6);
        for tab in DeviceSubTab::ALL {
            let active = self.device_ext.subtab == tab;
            tabs = tabs.push(
                button(text(tab.label()).size(12))
                    .padding([5, 12])
                    .style(move |_, s| theme::notebook_tab(active, theme::PREPARE, s))
                    .on_press(Message::DeviceExt(DeviceExtMsg::SelectSubTab(tab))),
            );
        }
        if !self.device_ext.last_feedback.is_empty() {
            tabs = tabs.push(Space::new().width(Fill)).push(
                text(self.device_ext.last_feedback.as_str())
                    .size(11)
                    .color(theme::TEXT_MUTED),
            );
        }

        column![header_row.wrap(), tabs.align_y(Alignment::Center)]
            .spacing(8)
            .width(Fill)
            .into()
    }

    pub(crate) fn device_page(&self) -> Element<'_, Message> {
        let header = self.device_header_bar();

        let body: Element<'_, Message> = match self.device_ext.subtab {
            DeviceSubTab::Status => {
                let left = column![
                    self.camera_pane(),
                    self.task_pane(),
                    self.device_ext
                        .view_h2c_thermal_card(&self.machine)
                        .map(Message::DeviceExt),
                    self.device_ext
                        .view_motion_card(&self.machine)
                        .map(Message::DeviceExt),
                ]
                .spacing(10)
                .width(Fill);

                let mut right = column![].spacing(10);
                right = right.push(
                    self.device_ext
                        .view_hms_31b_card()
                        .map(Message::DeviceExt),
                );
                if let Some(rack) = self.rack_pane() {
                    right = right.push(rack);
                }
                if let Some(hw_mods) = self
                    .device_ext
                    .view_h2c_hardware_modules_card(&self.machine)
                {
                    right = right.push(hw_mods.map(Message::DeviceExt));
                }
                right = right
                    .push(self.ams_pane())
                    .push(
                        self.device_ext
                            .view_ams_ext_card(&self.machine, &self.ams)
                            .map(Message::DeviceExt),
                    )
                    .push(
                        self.device_ext
                            .view_skip_objects_card()
                            .map(Message::DeviceExt),
                    );
                row![left, right.width(440)].spacing(14).into()
            }
            DeviceSubTab::Files => self
                .device_ext
                .files
                .view(&self.machine)
                .map(|m| Message::DeviceExt(DeviceExtMsg::Files(m))),
            DeviceSubTab::Options => column![
                self.device_ext
                    .view_options_subtab(&self.machine)
                    .map(Message::DeviceExt),
                self.connection_card(),
            ]
            .spacing(10)
            .into(),
            DeviceSubTab::FirmwareHistory => self
                .device_ext
                .view_firmware_history_subtab(&self.machine)
                .map(Message::DeviceExt),
        };

        scrollable(
            column![
                header,
                text(self.monitor_line()).size(12).color(theme::TEXT_MUTED),
                body,
            ]
            .spacing(10)
            .padding(14)
            .width(Fill),
        )
        .height(Fill)
        .style(theme::scroll)
        .into()
    }

    fn login_fields(&self) -> Element<'_, Message> {
        if self.has_bearer {
            return text("cloud token on disk")
                .size(11)
                .color(theme::TEXT_MUTED)
                .into();
        }
        column![
            text("Bambu cloud (OAuth)").size(13),
            quiet_btn("Sign in with Bambu").on_press(Message::CloudOAuth),
            text("or email / password")
                .size(12)
                .color(theme::TEXT_MUTED),
            row![
                field("account email", &self.login_account, Message::LoginAccount),
                field("password", &self.login_password, Message::LoginPassword).secure(true),
                field(
                    "email code (if asked)",
                    &self.login_code,
                    Message::LoginCode
                )
                .secure(true),
                quiet_btn("Cloud login").on_press(Message::CloudLogin),
            ]
            .spacing(6),
        ]
        .spacing(6)
        .into()
    }
}

fn card<'a>(title: &'a str, body: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(column![text(title).size(theme::TITLE_SIZE), body.into()].spacing(8))
        .padding(12)
        .width(Fill)
        .style(|_| theme::card())
        .into()
}

fn speed_btn<'a>(active: bool, label: &'a str, level: u8) -> Element<'a, Message> {
    button(text(label).size(11))
        .padding([3, 7])
        .style(move |_, s| theme::notebook_tab(active, theme::PREPARE, s))
        .on_press(Message::PrintSpeed(level))
        .into()
}

fn temp_chip<'a>(label: &str, actual: f32, target: f32) -> Element<'a, Message> {
    let value = if target > 0.0 {
        format!("{label} {actual:.0}/{target:.0}°C")
    } else {
        format!("{label} {actual:.0}°C")
    };
    container(text(value).size(12))
        .padding([4, 8])
        .style(|_| theme::chip())
        .into()
}

fn humidity_icon<'a>(level: Option<u8>, drying: bool) -> Element<'a, Message> {
    let filled = level.unwrap_or(0).min(4);
    let mut bars = column![].spacing(2);
    for i in (0..5).rev() {
        let on = (i as u8) <= filled;
        let color = if on {
            match i {
                0 => Color::from_rgb8(0xD0, 0x1B, 0x1B),
                1 => Color::from_rgb8(0xE6, 0x7E, 0x22),
                2 => Color::from_rgb8(0xF1, 0xC4, 0x0F),
                3 => Color::from_rgb8(0x27, 0xAE, 0x60),
                _ => Color::from_rgb8(0x1A, 0x9B, 0x8A),
            }
        } else {
            Color::from_rgb8(0xC2, 0xC2, 0xC2)
        };
        bars = bars.push(container(Space::new().width(14).height(3)).style(move |_| {
            container::Style {
                background: Some(Background::Color(color)),
                border: Border {
                    radius: 1.0.into(),
                    ..Border::default()
                },
                ..container::Style::default()
            }
        }));
    }
    let mut col = column![bars].spacing(2);
    if drying {
        col = col.push(
            text("Drying")
                .size(9)
                .color(Color::from_rgb8(0xE6, 0x7E, 0x22)),
        );
    }
    col.into()
}

pub(crate) fn ams_unit_summary(unit: &AmsUnit) -> String {
    let rh = unit
        .humidity
        .map(|h| format!("RH{h}"))
        .unwrap_or_else(|| "RH—".into());
    let pct = unit
        .humidity_percent
        .map(|p| format!("{p}%"))
        .unwrap_or_else(|| "—".into());
    let temp = unit
        .temp
        .map(|t| format!("{t:.0}°C"))
        .unwrap_or_else(|| "—".into());
    let dry = if unit.is_drying() {
        match unit.dry_time_min {
            Some(m) => format!(" · {} · {m}m left", unit.dry_status_label()),
            None => format!(" · {}", unit.dry_status_label()),
        }
    } else {
        format!(" · {}", unit.dry_status_label())
    };
    format!("{} · {rh} {pct} {temp}{dry}", unit.display_name())
}

pub(crate) fn drying_preset(filament: &str) -> (u16, u16) {
    match filament.trim().to_ascii_uppercase().as_str() {
        "PETG" => (65, 8),
        "ABS" | "ASA" => (80, 8),
        "TPU" | "TPE" => (55, 8),
        "PA" | "NYLON" | "PA-CF" => (80, 12),
        _ => (55, 8),
    }
}

fn nozzle_slot_card<'a>(label: &str, slot: &NozzleSlot) -> Element<'a, Message> {
    let heading = label.to_string();
    let dia = if slot.empty || slot.diameter <= 0.0 {
        "empty".into()
    } else {
        format!("{:.1} mm", slot.diameter)
    };
    let kind = if slot.empty {
        String::from("Empty")
    } else if slot.nozzle_type.is_empty() {
        String::from("Unknown")
    } else {
        slot.nozzle_type.clone()
    };
    container(
        column![
            text(heading).size(11),
            text(dia).size(11).color(theme::TEXT_MUTED),
            text(kind).size(10).color(theme::TEXT_MUTED),
        ]
        .spacing(2)
        .width(62),
    )
    .padding(6)
    .style(|_| theme::chip())
    .into()
}

fn monitor_pill<'a>(label: String, color: Color) -> Element<'a, Message> {
    container(text(label).size(11).color(color))
        .padding([2, 8])
        .style(move |_| container::Style {
            background: Some(Background::Color(Color { a: 0.14, ..color })),
            border: Border {
                color,
                width: 1.0,
                radius: 10.0.into(),
            },
            ..container::Style::default()
        })
        .into()
}

fn online_dot<'a>(online: bool) -> Element<'a, Message> {
    let color = if online {
        theme::PREPARE
    } else {
        Color::from_rgb8(0xE0, 0x6C, 0x69)
    };
    container(Space::new().width(10).height(10))
        .style(move |_| container::Style {
            background: Some(Background::Color(color)),
            border: Border {
                color,
                width: 1.0,
                radius: 5.0.into(),
            },
            ..container::Style::default()
        })
        .into()
}

fn wifi_bars_widget<'a>(signal: &str) -> Element<'a, Message> {
    let bars_lit = wifi_signal_bars(signal);
    let mut bars = row![].spacing(2).align_y(Alignment::End);
    for i in 1..=4u8 {
        let on = i <= bars_lit;
        let color = if on {
            if bars_lit >= 3 {
                theme::PREPARE
            } else if bars_lit == 2 {
                theme::PLATE_ORANGE
            } else {
                Color::from_rgb8(0xE0, 0x6C, 0x69)
            }
        } else {
            theme::CARD_BORDER
        };
        let height = f32::from(i) * 3.0 + 2.0;
        bars = bars.push(container(Space::new().width(3).height(height)).style(move |_| {
            container::Style {
                background: Some(Background::Color(color)),
                border: Border {
                    radius: 1.0.into(),
                    ..Border::default()
                },
                ..container::Style::default()
            }
        }));
    }
    let label = if signal.is_empty() {
        "—".to_string()
    } else {
        signal.to_string()
    };
    container(
        row![bars, text(label).size(10).color(theme::TEXT_MUTED)]
            .spacing(5)
            .align_y(Alignment::Center),
    )
    .padding([2, 6])
    .style(|_| theme::chip())
    .into()
}

fn tray_card<'a>(tray: &'a AmsTray, active_ext: Option<&'static str>) -> Element<'a, Message> {
    let color = parse_tray_color(&tray.color);
    let active = active_ext.is_some();
    let remain_pct = tray.remain.map(|r| r.min(100));
    let remain_text = remain_pct
        .map(|r| format!("{r}%"))
        .unwrap_or_else(|| "—".into());
    let kind = if tray.filament_type.is_empty() {
        "Empty"
    } else {
        tray.filament_type.as_str()
    };
    let label = format_ams_slot_name(tray.ams_id, tray.id);
    let has_rfid = is_valid_tag_uid(&tray.tray_uuid) || is_valid_tag_uid(&tray.tag_uid);
    let border = if active {
        theme::PREPARE
    } else {
        theme::CARD_BORDER
    };

    let mut top_row = row![text(label).size(11)]
        .spacing(4)
        .align_y(Alignment::Center);
    if let Some(ext_tag) = active_ext {
        top_row = top_row.push(
            container(text(ext_tag).size(9).color(Color::WHITE))
                .padding([1, 4])
                .style(|_| container::Style {
                    background: Some(Background::Color(theme::PREPARE)),
                    border: Border {
                        radius: 3.0.into(),
                        ..Border::default()
                    },
                    ..container::Style::default()
                }),
        );
    }
    if has_rfid {
        top_row = top_row.push(Space::new().width(Fill)).push(
            container(text("RFID").size(8).color(theme::PREVIEW))
                .padding([1, 3])
                .style(|_| container::Style {
                    background: Some(Background::Color(Color {
                        a: 0.16,
                        ..theme::PREVIEW
                    })),
                    border: Border {
                        color: theme::PREVIEW,
                        width: 1.0,
                        radius: 3.0.into(),
                    },
                    ..container::Style::default()
                }),
        );
    }

    let mut col = column![
        top_row,
        container(Space::new().width(Fill).height(18)).style(move |_| container::Style {
            background: Some(Background::Color(color)),
            border: Border {
                color: border,
                width: if active { 2.0 } else { 1.0 },
                radius: 3.0.into(),
            },
            ..container::Style::default()
        }),
        row![
            text(kind).size(11).width(Fill),
            text(remain_text).size(10).color(theme::TEXT_MUTED),
        ]
        .align_y(Alignment::Center),
    ]
    .spacing(4)
    .width(96);

    if let Some(pct) = remain_pct {
        col = col.push(progress_bar(0.0..=100.0, f32::from(pct)).girth(4));
    }

    col = col.push(
        row![
            quiet_btn(text("Load").size(9))
                .padding([2, 5])
                .on_press(Message::DeviceExt(DeviceExtMsg::AmsLoadWithExtruder {
                    ams_id: tray.ams_id,
                    slot_id: tray.id,
                })),
            quiet_btn(text("Edit").size(9))
                .padding([2, 5])
                .on_press(Message::DeviceExt(DeviceExtMsg::OpenTrayEditor {
                    ams_id: tray.ams_id,
                    slot_id: tray.id,
                })),
            quiet_btn(text("ID").size(9))
                .padding([2, 4])
                .on_press(Message::DeviceExt(DeviceExtMsg::AmsRefreshRfid {
                    ams_id: tray.ams_id,
                    slot_id: tray.id,
                })),
        ]
        .spacing(3),
    );

    container(col)
        .padding(6)
        .style(move |_| {
            let p = theme::tokens();
            container::Style {
                background: Some(Background::Color(if active {
                    Color {
                        a: 0.10,
                        ..p.prepare
                    }
                } else {
                    p.inactive
                })),
                border: Border {
                    color: if active { p.prepare } else { p.card_border },
                    width: if active { 1.5 } else { 1.0 },
                    radius: theme::RADIUS.into(),
                },
                ..container::Style::default()
            }
        })
        .into()
}

fn monitor_snapshot(st: MachineState, ams: AmsState) -> MonitorSnapshot {
    let catalog = load_cached_catalog(elysian_protocol::default_config_dir(), "en");
    let hms_lines = st
        .hms
        .iter()
        .map(|h| describe_hms(catalog.as_ref(), *h, "en"))
        .collect::<Vec<_>>();
    MonitorSnapshot {
        line: format_h2c_status_line(&st, &ams),
        machine: st,
        ams,
        hms_lines,
    }
}

pub(crate) fn retain_ams(prev: &AmsState, next: AmsState) -> AmsState {
    if next.reports_hardware() || !prev.reports_hardware() {
        next
    } else {
        prev.clone()
    }
}

pub(crate) fn retain_machine(prev: &MachineState, mut next: MachineState) -> MachineState {
    next.nozzle_rack = retain_nozzle_rack(&prev.nozzle_rack, next.nozzle_rack);
    if next.name.is_empty() && !prev.name.is_empty() {
        next.name = prev.name.clone();
    }
    if next.ota_version.is_empty() && !prev.ota_version.is_empty() {
        next.ota_version = prev.ota_version.clone();
    }
    if next.module_versions.is_empty() && !prev.module_versions.is_empty() {
        next.module_versions = prev.module_versions.clone();
    }
    if next.extruders.extruders.is_empty() && !prev.extruders.extruders.is_empty() {
        next.extruders = prev.extruders.clone();
    }
    if !next.airduct.supported && prev.airduct.supported {
        next.airduct = prev.airduct.clone();
    }
    if next.lan_ip.is_empty() && !prev.lan_ip.is_empty() {
        next.lan_ip = prev.lan_ip.clone();
    }
    if !next.print_options.parsed && prev.print_options.parsed {
        next.print_options = prev.print_options.clone();
    }
    if next.plate_idx.is_none() && prev.plate_idx.is_some() {
        next.plate_idx = prev.plate_idx;
    }
    if next.print_job_filament_mapping.is_empty() && !prev.print_job_filament_mapping.is_empty() {
        next.print_job_filament_mapping = prev.print_job_filament_mapping.clone();
    }
    if !next.fila_switch.installed && prev.fila_switch.installed {
        next.fila_switch = prev.fila_switch.clone();
    }
    if next.ext_tool.tool_type.is_empty()
        && next.ext_tool.mount == 0
        && next.ext_tool.laser_power.is_none()
        && (!prev.ext_tool.tool_type.is_empty()
            || prev.ext_tool.mount != 0
            || prev.ext_tool.laser_power.is_some())
    {
        next.ext_tool = prev.ext_tool.clone();
    }
    next
}

/// Empty `print.device.holder` still sets `supported`; keep the last populated rack.
pub(crate) fn retain_nozzle_rack(
    prev: &NozzleRackState,
    mut next: NozzleRackState,
) -> NozzleRackState {
    if !next.supported {
        return if prev.supported { prev.clone() } else { next };
    }
    if prev.supported {
        if next.toolhead.is_empty() && !prev.toolhead.is_empty() {
            next.toolhead = prev.toolhead.clone();
        }
        if next.rack.is_empty() && !prev.rack.is_empty() {
            next.rack = prev.rack.clone();
        }
        if next.status < 0 && prev.status >= 0 {
            next.status = prev.status;
        }
        if next.position < 0 && prev.position >= 0 {
            next.position = prev.position;
        }
    }
    next
}

pub(crate) async fn fetch_monitor(
    _send_via: SendVia,
    host: String,
    code: String,
    serial: String,
) -> Result<MonitorSnapshot, String> {
    if lan_ready(&host, &code) {
        let (st, ams) = lan_from(host, code, serial)
            .machine_and_ams()
            .await
            .map_err(|e| e.to_string())?;
        return Ok(monitor_snapshot(st, ams));
    }
    let (st, ams) = cloud_backend(&serial)?
        .machine_and_ams()
        .await
        .map_err(|e| e.to_string())?;
    Ok(monitor_snapshot(st, ams))
}

pub(crate) async fn run_cmd(
    _send_via: SendVia,
    host: String,
    code: String,
    serial: String,
    cmd: PrintCmd,
) -> Result<String, String> {
    async fn go<B: PrinterBackend>(backend: B, cmd: PrintCmd) -> Result<String, String> {
        let note = match &cmd {
            PrintCmd::Pause => "pause sent".into(),
            PrintCmd::Resume => "resume sent".into(),
            PrintCmd::Stop => "stop sent".into(),
            PrintCmd::Speed(level) => format!("print_speed {level} sent"),
            PrintCmd::Light(true) => "chamber light on".into(),
            PrintCmd::Light(false) => "chamber light off".into(),
            PrintCmd::Bed(temp) => format!("set_bed_temp {temp} sent"),
            PrintCmd::Nozzle(temp) => format!("set_nozzle_temp {temp} sent"),
            PrintCmd::Fan { index, speed } => format!("set_fan {index}/{speed} sent"),
            PrintCmd::AmsLoad {
                ams_id,
                slot_id,
                old_temp,
                new_temp,
            } => format!("ams load A{ams_id} T{slot_id} {old_temp}/{new_temp} sent"),
            PrintCmd::AmsUnload { ams_id } => format!("ams unload A{ams_id} sent"),
            PrintCmd::AmsDry { ams_id, hours, .. } => format!("ams dry A{ams_id} {hours}h sent"),
            PrintCmd::AmsDryStop { ams_id } => format!("ams dry stop A{ams_id} sent"),
            PrintCmd::RackMove(0) => "rack home sent".into(),
            PrintCmd::RackMove(1) => "rack Row A sent".into(),
            PrintCmd::RackMove(2) => "rack Row B sent".into(),
            PrintCmd::RackMove(action) => format!("rack move {action} sent"),
            PrintCmd::RackRead(_) => "rack read sent".into(),
            PrintCmd::RackConfirm(_) => "rack confirm sent".into(),
            PrintCmd::HmsResume { .. } => "hms resume sent".into(),
            PrintCmd::HmsIgnore { .. } => "hms ignore sent".into(),
        };
        match cmd {
            PrintCmd::Pause => backend.pause().await,
            PrintCmd::Resume => backend.resume().await,
            PrintCmd::Stop => backend.stop().await,
            PrintCmd::Speed(level) => backend.set_print_speed(level).await,
            PrintCmd::Light(on) => backend.set_chamber_light(on).await,
            PrintCmd::Bed(temp) => backend.set_bed_temp(temp).await,
            PrintCmd::Nozzle(temp) => backend.set_nozzle_temp(temp).await,
            PrintCmd::Fan { index, speed } => backend.set_fan(index, speed).await,
            PrintCmd::AmsLoad {
                ams_id,
                slot_id,
                old_temp,
                new_temp,
            } => backend.ams_load(ams_id, slot_id, old_temp, new_temp).await,
            PrintCmd::AmsUnload { ams_id } => backend.ams_unload(ams_id).await,
            PrintCmd::AmsDry {
                ams_id,
                ref filament,
                temp,
                hours,
                rotate,
            } => {
                backend
                    .ams_drying(ams_id, filament, temp, hours, rotate, 30)
                    .await
            }
            PrintCmd::AmsDryStop { ams_id } => backend.ams_drying_stop(ams_id).await,
            PrintCmd::RackMove(action) => backend.nozzle_holder_ctrl(action).await,
            PrintCmd::RackRead(id) => backend.holder_nozzle_refresh(id).await,
            PrintCmd::RackConfirm(id) => backend.nozzle_info_confirm(id).await,
            PrintCmd::HmsResume { ref err, ref job } => backend.hms_resume(err, job).await,
            PrintCmd::HmsIgnore { ref err, ref job } => backend.hms_ignore(err, job).await,
        }
        .map_err(|e| e.to_string())?;
        Ok(note)
    }
    if lan_ready(&host, &code) {
        return go(lan_from(host, code, serial), cmd).await;
    }
    go(cloud_backend(&serial)?, cmd).await
}

pub(crate) fn grab_chamber(host: String, code: String) -> Result<ChamberResult, String> {
    match capture_chamber(&host, &code) {
        Ok(ChamberCapture::Jpeg(jpeg)) => {
            let frame = jpeg_to_frame(&jpeg).map_err(|err| err.to_string())?;
            Ok(ChamberResult::from_frame(jpeg.len(), frame))
        }
        Ok(ChamberCapture::Frame(frame)) => {
            let bytes = frame.rgba.len();
            Ok(ChamberResult::from_frame(bytes, frame))
        }
        Ok(ChamberCapture::Rtsps { url, options }) => {
            let first = options.lines().next().unwrap_or("RTSPS");
            Ok(ChamberResult::Rtsps {
                detail: format!("chamber RTSPS {url} · {first}"),
            })
        }
        Err(err) => Err(err.to_string()),
    }
}

fn cloud_backend(serial: &str) -> Result<CloudBackend, String> {
    let dir = elysian_protocol::default_config_dir();
    let mut session = load_cloud_session(&dir).map_err(|err| err.to_string())?;
    if !serial.trim().is_empty() {
        session.serial = serial.trim().to_string();
    }
    if !session.is_ready() {
        return Err(
            "cloud MQTT needs a login and a bound printer (last device is restored from /bind)"
                .into(),
        );
    }
    Ok(CloudBackend::new(session))
}

pub(crate) fn print_speed_active(state: &str) -> bool {
    matches!(state, "RUNNING" | "PAUSE" | "PAUSED")
}

fn should_stop(stop: &AtomicBool, tx: &iced::futures::channel::mpsc::Sender<Message>) -> bool {
    if stop.load(Ordering::Acquire) || tx.is_closed() {
        stop.store(true, Ordering::Release);
        true
    } else {
        false
    }
}

/// Sleep up to `dur` in 50ms slices, returning `false` immediately if stop is requested or `tx` closes.
fn sleep_interruptible(
    dur: Duration,
    stop: &AtomicBool,
    tx: &iced::futures::channel::mpsc::Sender<Message>,
) -> bool {
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        if should_stop(stop, tx) {
            return false;
        }
        let step = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(50));
        if !step.is_zero() {
            std::thread::sleep(step);
        }
    }
    !should_stop(stop, tx)
}

fn emit_latest(
    tx: &mut iced::futures::channel::mpsc::Sender<Message>,
    msg: Message,
    stop: &AtomicBool,
) -> bool {
    if should_stop(stop, tx) {
        return false;
    }
    match tx.try_send(msg) {
        Ok(()) => true,
        Err(err) if err.is_full() => true,
        Err(_) => {
            stop.store(true, Ordering::Release);
            false
        }
    }
}

/// RAII guard dropped when Iced cancels the camera subscription; wakes & terminates the OS thread.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn camera_worker(
    mut job: CameraJob,
    mut tx: iced::futures::channel::mpsc::Sender<Message>,
    stop: Arc<AtomicBool>,
) {
    loop {
        if should_stop(&stop, &tx) {
            return;
        }
        let lan = lan_ready(&job.host, &job.code);
        let cloud = !job.token.is_empty() && !job.serial.is_empty();
        let skip_mjpeg_6000 = serial_prefers_rtsps_or_tutk(&job.serial);
        let allow_lan = matches!(
            job.pref,
            CameraTransportPref::Auto | CameraTransportPref::RtspsLan
        );
        let allow_cloud = job.pref != CameraTransportPref::RtspsLan;
        let requires_cloud = matches!(
            job.pref,
            CameraTransportPref::Tutk
                | CameraTransportPref::CloudTutk
                | CameraTransportPref::CloudRelay
        );
        tracing::debug!(
            target: "elysian_ui::camera",
            lan,
            cloud,
            pref = ?job.pref,
            rtsp_disabled = job.rtsp_disabled,
            skip_mjpeg_6000,
            serial_len = job.serial.len(),
            firmware_len = job.firmware.len(),
            "camera worker tick"
        );
        if lan && allow_lan {
            if !skip_mjpeg_6000 {
                if let Ok(mut stream) = JpegStream::connect(&job.host, &job.code) {
                    let jpeg_stats = CameraFrameStats {
                        transport: Some(CameraTransport::JpegLan),
                        ..CameraFrameStats::default()
                    };
                    loop {
                        if should_stop(&stop, &tx) {
                            return;
                        }
                        match stream.next_jpeg() {
                            Ok(jpeg) => {
                                let bytes = jpeg.len();
                                match jpeg_to_frame(&jpeg) {
                                    Ok(frame) => {
                                        if !emit_latest(
                                            &mut tx,
                                            Message::ChamberShot(Ok(
                                                ChamberResult::from_frame_with_stats(
                                                    bytes, frame, jpeg_stats,
                                                ),
                                            )),
                                            &stop,
                                        ) {
                                            return;
                                        }
                                    }
                                    Err(err) => {
                                        if !emit_latest(
                                            &mut tx,
                                            Message::ChamberShot(Err(err.to_string())),
                                            &stop,
                                        ) {
                                            return;
                                        }
                                        break;
                                    }
                                }
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
            if should_stop(&stop, &tx) {
                return;
            }
            if job.rtsp_disabled {
                if job.pref == CameraTransportPref::RtspsLan {
                    if !emit_latest(
                        &mut tx,
                        Message::ChamberShot(Err(CAMERA_RTSPS_DISABLED.into())),
                        &stop,
                    ) {
                        return;
                    }
                    if !sleep_interruptible(Duration::from_secs(10), &stop, &tx) {
                        return;
                    }
                    continue;
                }
                tracing::debug!(
                    target: "elysian_ui::camera",
                    "skipping LAN RTSPS :322 because ipcam.rtsp_url == disable"
                );
            } else {
                // LAN RTSPS :322 — returning `false` from callback cleanly emits RTSPS TEARDOWN.
                let rtsps_stats = CameraFrameStats {
                    transport: Some(CameraTransport::RtspsLan),
                    ..CameraFrameStats::default()
                };
                match stream_rtsps_frames(&job.host, &job.code, |frame| {
                    let bytes = frame.rgba.len();
                    emit_latest(
                        &mut tx,
                        Message::ChamberShot(Ok(ChamberResult::from_frame_with_stats(
                            bytes,
                            frame,
                            rtsps_stats,
                        ))),
                        &stop,
                    )
                }) {
                    Ok(()) => return,
                    Err(err) => {
                        if should_stop(&stop, &tx) {
                            return;
                        }
                        tracing::debug!(
                            target: "elysian_ui::camera",
                            error = %err,
                            "LAN RTSPS :322 failed; falling back to native TUTK"
                        );
                    }
                }
            }
        }
        if should_stop(&stop, &tx) {
            return;
        }
        if cloud && allow_cloud {
            if job.firmware.is_empty() {
                job.firmware = mqtt_ota_version(&job);
            }
            if should_stop(&stop, &tx) {
                return;
            }
            match cloud_tutk_loop(&job, &mut tx, &stop) {
                WorkerCtrl::Stop => return,
                WorkerCtrl::Retry => {}
                WorkerCtrl::Wait(delay) => {
                    tracing::debug!(
                        target: "elysian_ui::camera",
                        secs = delay.as_secs(),
                        "cloud camera backoff"
                    );
                    if !sleep_interruptible(delay, &stop, &tx) {
                        return;
                    }
                    continue;
                }
            }
        } else if requires_cloud && !cloud {
            if !emit_latest(
                &mut tx,
                Message::ChamberShot(Err(
                    "Cloud TUTK requires a cloud login token and bound printer serial.".into(),
                )),
                &stop,
            ) {
                return;
            }
            if !sleep_interruptible(Duration::from_secs(10), &stop, &tx) {
                return;
            }
            continue;
        } else if lan {
            if !emit_latest(
                &mut tx,
                Message::ChamberShot(Err("LAN RTSPS :322 and JPEG :6000 both failed".into())),
                &stop,
            ) {
                return;
            }
        } else {
            return;
        }
        if !sleep_interruptible(Duration::from_secs(2), &stop, &tx) {
            return;
        }
    }
}

enum WorkerCtrl {
    Stop,
    Retry,
    Wait(Duration),
}

fn camera_error_backoff(err: &str) -> Duration {
    if cloud_error_is_rate_limited(err) {
        Duration::from_secs(60)
    } else if err.contains("HTTP 403") || err.to_ascii_lowercase().contains("forbidden") {
        Duration::from_secs(30)
    } else {
        Duration::from_secs(2)
    }
}

fn mqtt_ota_version(job: &CameraJob) -> String {
    let session = CloudSession {
        region: job.region.clone(),
        user_id: job.user_id.clone(),
        access_token: job.token.clone(),
        refresh_token: job.refresh.clone(),
        serial: job.serial.clone(),
    };
    if !session.is_ready() {
        return String::new();
    }
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return String::new();
    };
    match rt.block_on(CloudBackend::new(session).status()) {
        Ok(st) => st.ota_version,
        Err(_) => String::new(),
    }
}

fn cloud_tutk_loop(
    job: &CameraJob,
    tx: &mut iced::futures::channel::mpsc::Sender<Message>,
    stop: &Arc<AtomicBool>,
) -> WorkerCtrl {
    if should_stop(stop, tx) {
        return WorkerCtrl::Stop;
    }
    let mut api = CloudApi::new(&job.region, &job.token, &job.refresh).with_user_id(&job.user_id);
    let firmware = if job.firmware.is_empty() {
        None
    } else {
        Some(job.firmware.as_str())
    };
    let path_mode = match job.pref {
        CameraTransportPref::CloudTutk => TutkPathMode::CloudOnly,
        CameraTransportPref::CloudRelay => TutkPathMode::RelayOnly,
        CameraTransportPref::Auto | CameraTransportPref::Tutk | CameraTransportPref::RtspsLan => {
            TutkPathMode::Auto
        }
    };
    let lan_hint: Option<Ipv4Addr> = match path_mode {
        TutkPathMode::Auto => job.host.trim().parse().ok(),
        TutkPathMode::CloudOnly | TutkPathMode::RelayOnly => None,
    };
    let result = stream_ttcode_frames_with_opts(
        &mut api,
        &job.serial,
        &job.code,
        firmware,
        lan_hint,
        path_mode,
        stop,
        None,
        |frame, stats| {
            let bytes = frame.rgba.len();
            emit_latest(
                tx,
                Message::ChamberShot(Ok(ChamberResult::from_frame_with_stats(
                    bytes, frame, stats,
                ))),
                stop,
            )
        },
    );
    persist_refreshed_cloud(&api, job);
    if should_stop(stop, tx) {
        return WorkerCtrl::Stop;
    }
    match result {
        // `Ok(())` means the `on_frame` callback returned `false` (stopped / channel closed).
        // NEVER retry on clean stop — exit the OS thread immediately to avoid zombie 429 loops!
        Ok(()) => WorkerCtrl::Stop,
        Err(err) => {
            let text = err.to_string();
            if !emit_latest(tx, Message::ChamberShot(Err(text.clone())), stop) {
                return WorkerCtrl::Stop;
            }
            if cloud_error_is_rate_limited(&text) || text.contains("HTTP 403") {
                WorkerCtrl::Wait(camera_error_backoff(&text))
            } else {
                WorkerCtrl::Retry
            }
        }
    }
}

fn persist_refreshed_cloud(api: &CloudApi, job: &CameraJob) {
    let token_changed = !api.access_token.is_empty() && api.access_token != job.token;
    let uid_filled = !api.user_id.is_empty() && api.user_id != job.user_id;
    if !token_changed && !uid_filled {
        return;
    }
    let dir = default_config_dir();
    let Ok(mut session) = load_cloud_session(&dir) else {
        return;
    };
    session.access_token = api.access_token.clone();
    if !api.refresh_token.is_empty() {
        session.refresh_token = api.refresh_token.clone();
    }
    if !api.user_id.is_empty() {
        session.user_id = api.user_id.clone();
    }
    let _ = save_cloud_session(&dir, &session);
}

#[derive(Clone)]
pub(crate) struct CameraJob {
    pub host: String,
    pub code: String,
    pub serial: String,
    pub region: String,
    pub token: String,
    pub refresh: String,
    pub user_id: String,
    pub firmware: String,
    pub pref: CameraTransportPref,
    pub rtsp_disabled: bool,
    pub generation: u64,
}

impl CameraJob {
    /// Subscription stability key: ignore volatile `host` / `firmware` when cloud serial is active
    /// (unless user explicitly forced LAN RTSPS) so dynamic `lan_ip`/`ota_version` telemetry never
    /// churn-respawns the camera stream.
    fn identity_key(&self) -> (&str, &str, CameraTransportPref, bool, bool, &str, u64) {
        let stable_host = if self.serial.is_empty()
            || self.token.is_empty()
            || self.pref == CameraTransportPref::RtspsLan
        {
            self.host.as_str()
        } else {
            ""
        };
        (
            self.serial.as_str(),
            stable_host,
            self.pref,
            self.rtsp_disabled,
            !self.token.is_empty(),
            self.code.as_str(),
            self.generation,
        )
    }
}

impl PartialEq for CameraJob {
    fn eq(&self, other: &Self) -> bool {
        self.identity_key() == other.identity_key()
    }
}

impl Eq for CameraJob {}

impl Hash for CameraJob {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.identity_key().hash(state);
    }
}

pub(crate) fn camera_frames(job: CameraJob) -> impl iced::futures::Stream<Item = Message> {
    iced::stream::channel(4, async move |output| {
        let stop = Arc::new(AtomicBool::new(false));
        let _guard = StopOnDrop(Arc::clone(&stop));
        let worker_stop = Arc::clone(&stop);
        let _ = std::thread::Builder::new()
            .name("bambu-camera".into())
            .spawn(move || camera_worker(job, output, worker_stop));
        std::future::pending::<()>().await;
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use elysian_device::{ExtruderInfo, ExtruderSystemState, ModuleVersionInfo};

    #[test]
    fn parse_tray_color_rrggbb() {
        let c = parse_tray_color("00AE42FF");
        assert!((c.r - 0.0).abs() < 0.01);
        assert!(c.g > 0.6);
    }

    #[test]
    fn lan_ready_needs_host_and_code() {
        assert!(lan_ready("192.168.1.9", "12345678"));
        assert!(!lan_ready("", "12345678"));
        assert!(!lan_ready("192.168.1.9", ""));
    }

    #[test]
    fn h2c_serial_skips_legacy_mjpeg_6000() {
        assert!(serial_prefers_rtsps_or_tutk("31B00A000000001"));
        assert!(serial_prefers_rtsps_or_tutk("00M09A000000001"));
        assert!(!serial_prefers_rtsps_or_tutk("01P00A000000001"));
    }

    #[test]
    fn initial_camera_note_never_says_jpeg_6000_on_h2c() {
        let note = initial_camera_note(
            "31B00A000000001",
            "192.168.1.165",
            "12345678",
            CameraTransportPref::Auto,
            true,
        );
        assert!(!note.contains("JPEG :6000"));
        assert!(note.contains("TUTK"));

        let note_rtsp = initial_camera_note(
            "31B00A000000001",
            "192.168.1.165",
            "12345678",
            CameraTransportPref::Auto,
            false,
        );
        assert!(!note_rtsp.contains("JPEG :6000"));
    }

    #[test]
    fn camera_worker_exits_cleanly_when_channel_dropped() {
        let (tx, rx) = iced::futures::channel::mpsc::channel::<Message>(2);
        drop(rx); // Simulate Iced stopping subscription on Stop / tab leave
        let stop = Arc::new(AtomicBool::new(false));
        let job = CameraJob {
            host: "192.168.1.165".into(),
            code: "12345678".into(),
            serial: "31B00A000000001".into(),
            region: "us".into(),
            token: "dummy-token".into(),
            refresh: String::new(),
            user_id: "12345".into(),
            firmware: "01.03.00.00".into(),
            pref: CameraTransportPref::Auto,
            rtsp_disabled: true,
            generation: 0,
        };
        let started = Instant::now();
        let handle = std::thread::spawn(move || camera_worker(job, tx, stop));
        handle.join().expect("camera worker thread panicked");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "camera worker must exit immediately when channel is dropped"
        );
    }

    #[test]
    fn stop_on_drop_interrupts_camera_backoff_immediately() {
        let (tx, _rx) = iced::futures::channel::mpsc::channel::<Message>(2);
        let stop = Arc::new(AtomicBool::new(false));
        let guard = StopOnDrop(Arc::clone(&stop));
        let worker_stop = Arc::clone(&stop);
        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            let still_running = sleep_interruptible(Duration::from_secs(30), &worker_stop, &tx);
            assert!(!still_running);
        });
        std::thread::sleep(Duration::from_millis(30));
        drop(guard);
        handle.join().expect("sleep worker panicked");
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn camera_job_hash_stable_across_lan_ip_and_firmware() {
        let base = CameraJob {
            host: String::new(),
            code: "12345678".into(),
            serial: "31B00A000000001".into(),
            region: "us".into(),
            token: "tok".into(),
            refresh: String::new(),
            user_id: "u_1".into(),
            firmware: String::new(),
            pref: CameraTransportPref::Auto,
            rtsp_disabled: true,
            generation: 0,
        };
        let mut with_telemetry = base.clone();
        with_telemetry.host = "192.168.1.165".into();
        with_telemetry.firmware = "01.03.00.00".into();
        assert!(base == with_telemetry);

        let mut switched_pref = with_telemetry.clone();
        switched_pref.pref = CameraTransportPref::CloudTutk;
        assert!(base != switched_pref);

        let mut reconnected = base.clone();
        reconnected.generation = 1;
        assert!(base != reconnected);
    }

    #[test]
    fn camera_stats_line_and_cloud_notes_format_cleanly() {
        assert_eq!(
            initial_camera_note(
                "31B00A000000001",
                "192.168.1.165",
                "12345678",
                CameraTransportPref::CloudTutk,
                false,
            ),
            CAMERA_CLOUD_P2P
        );
        assert_eq!(
            initial_camera_note(
                "31B00A000000001",
                "192.168.1.165",
                "12345678",
                CameraTransportPref::CloudRelay,
                false,
            ),
            CAMERA_CLOUD_RELAY
        );
        let live_line = format_camera_stats_line(1680, 1080, true, false, 29.8, 120, 2);
        assert_eq!(live_line, "1680×1080 · 29.8 fps · #120 · FEC+2 · live");
        assert_eq!(
            format_camera_stats_line(0, 0, true, false, 0.0, 0, 0),
            "connecting…"
        );
        assert_eq!(
            format_camera_stats_line(0, 0, false, false, 0.0, 0, 0),
            "no frame"
        );
    }

    #[test]
    fn camera_preview_rgba_downscales_1080p_below_iced_sync_threshold() {
        // 1680x1080 = 7.25 MiB > 2 MiB -> 2x2 box filter to 840x540 = 1.81 MiB (< 2 MiB)
        let mut src = vec![0u8; 1680 * 1080 * 4];
        for px in src.chunks_exact_mut(4) {
            px.copy_from_slice(&[80, 160, 240, 255]);
        }
        let (dw, dh, out) = camera_preview_rgba(1680, 1080, src);
        assert_eq!((dw, dh), (840, 540));
        assert!(out.len() < ICED_MAX_SYNC_RGBA_BYTES);
        assert_eq!(&out[0..4], &[80, 160, 240, 255]);

        // Smaller frames pass through untouched.
        let small = vec![12u8; 320 * 240 * 4];
        let (sw, sh, sout) = camera_preview_rgba(320, 240, small);
        assert_eq!((sw, sh), (320, 240));
        assert_eq!(sout.len(), 320 * 240 * 4);
    }

    #[test]
    fn h2c_active_slot_uses_extruder_snow_when_active_slot_is_255() {
        let mut machine = MachineState::default();
        machine.extruders = ExtruderSystemState {
            total_count: 2,
            current_extruder: 0,
            extruders: vec![
                ExtruderInfo {
                    id: 0,
                    snow: 0x0003, // AMS 0, slot 3 (A4)
                    ..Default::default()
                },
                ExtruderInfo {
                    id: 1,
                    snow: 0x0102, // AMS 1, slot 2 (B3)
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let ams = AmsState {
            active_slot: Some(255),
            ..Default::default()
        };
        let tray_a4 = AmsTray {
            ams_id: 0,
            id: 3,
            ..Default::default()
        };
        let tray_b3 = AmsTray {
            ams_id: 1,
            id: 2,
            ..Default::default()
        };
        let tray_a1 = AmsTray {
            ams_id: 0,
            id: 0,
            ..Default::default()
        };
        assert_eq!(tray_active_extruder(&machine, &ams, &tray_a4), Some("R"));
        assert_eq!(tray_active_extruder(&machine, &ams, &tray_b3), Some("L"));
        assert_eq!(tray_active_extruder(&machine, &ams, &tray_a1), None);
    }

    #[test]
    fn unified_ams_slot_names_match_bambu_studio() {
        assert_eq!(format_ams_slot_name(0, 0), "A1");
        assert_eq!(format_ams_slot_name(0, 3), "A4");
        assert_eq!(format_ams_slot_name(1, 0), "B1");
        assert_eq!(format_ams_slot_name(1, 2), "B3");
        assert_eq!(format_ams_slot_name(128, 0), "HT1");
        assert_eq!(format_ams_slot_name(255, 255), "Ext R");
        assert_eq!(format_ams_slot_name(254, 254), "Ext L");
    }

    #[test]
    fn camera_backoff_is_long_on_cloudflare_1015() {
        assert_eq!(
            camera_error_backoff("ttcode: cloud HTTP 429: error code: 1015").as_secs(),
            60
        );
        assert_eq!(
            camera_error_backoff("ttcode: cloud HTTP 403: error code 8: forbidden").as_secs(),
            30
        );
        assert_eq!(camera_error_backoff("LAN JPEG :6000 failed").as_secs(), 2);
    }

    #[test]
    fn print_speed_active_only_while_printing() {
        assert!(print_speed_active("RUNNING"));
        assert!(print_speed_active("PAUSE"));
        assert!(print_speed_active("PAUSED"));
        assert!(!print_speed_active("IDLE"));
        assert!(!print_speed_active("FINISH"));
        assert!(!print_speed_active(""));
    }

    #[test]
    fn ams_unit_summary_shows_two_distinct_readings() {
        let a = AmsUnit {
            id: 0,
            humidity: Some(2),
            humidity_percent: Some(28),
            temp: Some(32.5),
            dry_time_min: Some(90),
            dry_status: 2,
            ams_type: 3,
            ..Default::default()
        };
        let b = AmsUnit {
            id: 1,
            humidity: Some(4),
            humidity_percent: Some(55),
            temp: Some(27.0),
            dry_time_min: None,
            dry_status: 0,
            ams_type: 3,
            ..Default::default()
        };
        let sa = ams_unit_summary(&a);
        let sb = ams_unit_summary(&b);
        assert!(sa.contains("AMS 2 Pro(1)"));
        assert!(sa.contains("RH2"));
        assert!(sa.contains("32°C") || sa.contains("33°C"));
        assert!(sa.contains("Drying"));
        assert!(sb.contains("AMS 2 Pro(2)"));
        assert!(sb.contains("RH4"));
        assert!(sb.contains("27°C"));
        assert!(sb.contains("Idle"));
        assert!(!sb.contains("Drying"));
        assert_ne!(sa, sb);
    }

    #[test]
    fn retain_ams_keeps_last_hardware() {
        let prev = AmsState {
            trays: vec![AmsTray {
                id: 0,
                filament_type: "PLA".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let kept = retain_ams(&prev, AmsState::default());
        assert_eq!(kept.trays.len(), 1);
        let next = AmsState {
            trays: vec![AmsTray {
                id: 1,
                filament_type: "PETG".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let updated = retain_ams(&prev, next);
        assert_eq!(updated.trays[0].filament_type, "PETG");
    }

    #[test]
    fn retain_machine_preserves_h2c_modules_and_extruders() {
        let mut prev = MachineState::default();
        prev.ota_version = "01.01.03.00".into();
        prev.lan_ip = "192.168.1.42".into();
        prev.module_versions.push(ModuleVersionInfo {
            name: "ota".into(),
            sw_ver: "01.01.03.00".into(),
            ..Default::default()
        });
        let kept = retain_machine(&prev, MachineState::default());
        assert_eq!(kept.ota_version, "01.01.03.00");
        assert_eq!(kept.lan_ip, "192.168.1.42");
        assert_eq!(kept.module_versions.len(), 1);
    }

    #[test]
    fn retain_nozzle_rack_keeps_slots_on_empty_holder() {
        let prev = NozzleRackState {
            supported: true,
            status: 0,
            position: 1,
            toolhead: vec![NozzleSlot {
                id: 0,
                diameter: 0.4,
                ..Default::default()
            }],
            rack: vec![NozzleSlot {
                id: 0,
                diameter: 0.2,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut next = NozzleRackState {
            supported: true,
            ..Default::default()
        };
        next.status = -1;
        next.position = -1;
        let kept = retain_nozzle_rack(&prev, next);
        assert_eq!(kept.toolhead.len(), 1);
        assert_eq!(kept.rack.len(), 1);
        assert_eq!(kept.status, 0);
        assert_eq!(kept.position, 1);
        assert!(kept.supported);
        let omitted = retain_nozzle_rack(&prev, NozzleRackState::default());
        assert_eq!(omitted.toolhead.len(), 1);
        assert!(omitted.supported);
    }
}
