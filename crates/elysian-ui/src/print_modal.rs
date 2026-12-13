//! Bambu-style Send Print Job confirmation modal with AMS tray + H2C L/R nozzle mapping,
//! print options, and transport policy selection.

use std::time::Duration;

use elysian_device::{AmsState, MachineState};
use elysian_gpu::SliceSummary;
use elysian_protocol::cloud_print::{AmsSlotPair, PrintTransportPolicy};
use elysian_protocol::mqtt::{
    PHYSICAL_EXTRUDER_LEFT, PHYSICAL_EXTRUDER_RIGHT, VORTEX_RACK_POS_BASE,
};
use elysian_protocol::ProjectFileOpts;
use iced::widget::{
    button, checkbox, column, container, pick_list, row, scrollable, text, tooltip, Space,
};
use iced::{Alignment, Background, Border, Color, Element, Fill};

use crate::preview_pane::parse_hex_rgb;
use crate::theme;

/// Linear index sentinel for External Spool (matches `AmsSlotPair::EXTERNAL`).
pub const EXTERNAL_SPOOL_INDEX: i32 = 254;
/// Linear index sentinel for Auto-match AMS (matches `AmsSlotPair::AUTO`).
pub const AUTO_MATCH_AMS_INDEX: i32 = -1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmsTrayChoice {
    pub index: i32,
    pub label: String,
}

impl std::fmt::Display for AmsTrayChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label)
    }
}

/// Physical H2C / Vortex hotend assignment for `project_file.nozzle_mapping`.
///
/// Wire IDs match BambuStudio `DevDefs.h:98-106` & `DevMappingNozzle.cpp:370-377`:
/// - `Right` -> `0` (`MAIN_EXTRUDER_ID`)
/// - `Left`  -> `1` (`DEPUTY_EXTRUDER_ID`)
/// - `Rack(0..=5)` -> `16..=21` (`0x10 + slot_id`, Vortex Rack R1..R6)
/// - `Auto` -> omitted (never emits `-1`)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NozzleChoice {
    Auto,
    Left,
    Right,
    Rack(u8),
}

impl NozzleChoice {
    pub const ALL: &'static [Self] = &[Self::Auto, Self::Left, Self::Right];
    pub const ALL_VORTEX: &'static [Self] = &[
        Self::Auto,
        Self::Left,
        Self::Right,
        Self::Rack(0),
        Self::Rack(1),
        Self::Rack(2),
        Self::Rack(3),
        Self::Rack(4),
        Self::Rack(5),
    ];

    /// Map a **logical** slicer extruder ID (`LOGIC_L=0`, `LOGIC_R=1`) to physical [`NozzleChoice`].
    pub fn from_logical_extruder(ext_id: i32) -> Self {
        match ext_id {
            0 => Self::Left,
            1 => Self::Right,
            _ => Self::Auto,
        }
    }

    /// Map a **physical** hardware/MQTT nozzle position ID (`0=R, 1=L, 16..=21=R1..R6`).
    pub fn from_physical_id(pos_id: i32) -> Self {
        match pos_id {
            PHYSICAL_EXTRUDER_RIGHT => Self::Right,
            PHYSICAL_EXTRUDER_LEFT => Self::Left,
            p if (VORTEX_RACK_POS_BASE..VORTEX_RACK_POS_BASE + 6).contains(&p) => {
                Self::Rack((p - VORTEX_RACK_POS_BASE) as u8)
            }
            _ => Self::Auto,
        }
    }

    /// Physical wire ID for `project_file.nozzle_mapping` (`None` for `Auto` — never `-1`).
    pub fn to_physical_id(self) -> Option<i32> {
        match self {
            Self::Auto => None,
            Self::Right => Some(PHYSICAL_EXTRUDER_RIGHT),
            Self::Left => Some(PHYSICAL_EXTRUDER_LEFT),
            Self::Rack(slot) => Some(VORTEX_RACK_POS_BASE + i32::from(slot.min(5))),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Left => "Left (L)",
            Self::Right => "Right (R)",
            Self::Rack(0) => "Rack R1",
            Self::Rack(1) => "Rack R2",
            Self::Rack(2) => "Rack R3",
            Self::Rack(3) => "Rack R4",
            Self::Rack(4) => "Rack R5",
            Self::Rack(_) => "Rack R6",
        }
    }
}

impl std::fmt::Display for NozzleChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// PA (flow-dynamics) calibration manual mode (`PrintParams::extruder_cali_manual_mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PaCaliMode {
    #[default]
    DefaultOmit,
    Auto,
    Manual,
}

impl PaCaliMode {
    pub const ALL: &'static [Self] = &[Self::DefaultOmit, Self::Auto, Self::Manual];

    pub fn to_wire(self) -> Option<i32> {
        match self {
            Self::DefaultOmit => None,
            Self::Auto => Some(0),
            Self::Manual => Some(1),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::DefaultOmit => "Printer Default",
            Self::Auto => "Auto PA (0)",
            Self::Manual => "Manual PA (1)",
        }
    }
}

impl std::fmt::Display for PaCaliMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Nozzle offset calibration policy (`PrintParams::auto_offset_cali` -> `nozzle_offset_cali`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NozzleOffsetCali {
    Off,
    #[default]
    Auto,
}

impl NozzleOffsetCali {
    pub const ALL: &'static [Self] = &[Self::Auto, Self::Off];

    pub fn to_wire(self) -> i32 {
        match self {
            Self::Off => 0,
            Self::Auto => 2,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Offset Cali: Off (0)",
            Self::Auto => "Offset Cali: Auto (2)",
        }
    }
}

impl std::fmt::Display for NozzleOffsetCali {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone)]
pub struct ModalFilamentRow {
    pub slot_index: usize,
    pub name: String,
    pub material: String,
    pub color_hex: String,
    pub ams_tray_index: i32,
    pub nozzle: NozzleChoice,
}

#[derive(Debug, Clone)]
pub enum PrintModalMsg {
    Close,
    SetTransport(PrintTransportPolicy),
    SetBedLevel(bool),
    SetFlowCali(bool),
    SetVibrationCali(bool),
    SetLayerInspect(bool),
    SetTimelapse(bool),
    SetTimelapseUseInternal(bool),
    SetExtChangeAssist(bool),
    SetNozzleOffsetCali(NozzleOffsetCali),
    SetPaCaliMode(PaCaliMode),
    SetUseAms(bool),
    SetFilamentTray { slot: usize, tray_index: i32 },
    SetFilamentNozzle { slot: usize, nozzle: NozzleChoice },
    AutoMapNozzles,
    AutoMapNozzlesResult(Result<Vec<i32>, String>),
    Export3mf,
    ExportAllPlates3mf,
    ConfirmSend,
}

#[derive(Debug, Clone)]
pub struct PrintModalState {
    pub open: bool,
    pub transport: PrintTransportPolicy,
    pub use_ams: bool,
    pub timelapse_use_internal: bool,
    pub ext_change_assist: bool,
    pub nozzle_offset_cali: NozzleOffsetCali,
    pub pa_cali_mode: PaCaliMode,
    pub auto_nozzle_busy: bool,
    pub auto_nozzle_status: String,
    pub rows: Vec<ModalFilamentRow>,
}

impl Default for PrintModalState {
    fn default() -> Self {
        Self {
            open: false,
            transport: PrintTransportPolicy::TryLanFirst,
            use_ams: true,
            timelapse_use_internal: false,
            ext_change_assist: false,
            nozzle_offset_cali: NozzleOffsetCali::Auto,
            pa_cali_mode: PaCaliMode::DefaultOmit,
            auto_nozzle_busy: false,
            auto_nozzle_status: String::new(),
            rows: Vec::new(),
        }
    }
}

pub struct PrintModalViewData<'a> {
    pub printer_name: &'a str,
    pub serial: &'a str,
    pub host: &'a str,
    pub has_lan_code: bool,
    pub has_bearer: bool,
    pub is_dual_nozzle: bool,
    pub plate_name: String,
    pub plate_index: usize,
    pub summary: &'a SliceSummary,
    pub machine: &'a MachineState,
    pub ams: &'a AmsState,
    pub opts: ProjectFileOpts,
}

impl PrintModalState {
    pub fn open_with(
        &mut self,
        transport: PrintTransportPolicy,
        slots: &[(String, String, String, i32)], // (name, material, colour_hex, extruder_id)
        filament_map: &[i32],
        ams: &AmsState,
    ) {
        self.open = true;
        self.transport = transport;
        self.use_ams = !ams.trays.is_empty();
        self.auto_nozzle_busy = false;
        self.auto_nozzle_status.clear();
        self.rows = slots
            .iter()
            .enumerate()
            .map(|(i, (name, material, color_hex, ext_id))| {
                let default_tray = if self.use_ams {
                    i as i32
                } else {
                    EXTERNAL_SPOOL_INDEX
                };
                let tray = filament_map.get(i).copied().unwrap_or(default_tray);
                ModalFilamentRow {
                    slot_index: i,
                    name: name.clone(),
                    material: material.clone(),
                    color_hex: color_hex.clone(),
                    ams_tray_index: tray,
                    nozzle: NozzleChoice::from_logical_extruder(*ext_id),
                }
            })
            .collect();
        if self.rows.is_empty() {
            self.rows.push(ModalFilamentRow {
                slot_index: 0,
                name: "Bambu PLA Basic".into(),
                material: "PLA".into(),
                color_hex: "#00AE42".into(),
                ams_tray_index: if self.use_ams {
                    0
                } else {
                    EXTERNAL_SPOOL_INDEX
                },
                nozzle: NozzleChoice::Right,
            });
        }
    }

    /// Apply a physical nozzle mapping returned by `print.get_auto_nozzle_mapping`
    /// (`0 = Right`, `1 = Left`, `16..=21 = Rack R1..R6`).
    pub fn apply_auto_nozzle_mapping(&mut self, mapping: &[i32]) {
        for (row, &pos) in self.rows.iter_mut().zip(mapping.iter()) {
            row.nozzle = NozzleChoice::from_physical_id(pos);
        }
    }

    /// Linear AMS tray mapping aligned with `AmsSlotPair::from_linear_index`:
    /// - `-1` -> Auto-match (`{amsId:255, slotId:255}`)
    /// - `0..15` -> AMS 1..4 slots
    /// - `512+` (`ams_id >= 128`) -> AMS HT units
    /// - `254` -> External Spool (`{amsId:255, slotId:0}`, forced when `use_ams == false`)
    pub fn ams_mapping(&self) -> Vec<i32> {
        if !self.use_ams {
            return vec![EXTERNAL_SPOOL_INDEX; self.rows.len()];
        }
        self.rows.iter().map(|r| r.ams_tray_index).collect()
    }

    /// Structured `ams_mapping2` pairs matching `ams_mapping()`.
    pub fn ams_mapping2(&self) -> Vec<AmsSlotPair> {
        self.ams_mapping()
            .into_iter()
            .map(AmsSlotPair::from_linear_index)
            .collect()
    }

    /// Per-slot physical H2C/Vortex nozzle mapping (`0 = Right`, `1 = Left`, `16..=21 = R1..R6`).
    ///
    /// Never emits `-1` sentinels (matches BambuStudio `DevMappingNozzle.cpp` / OBN §8.8.1).
    /// Returns empty when `supports_nozzle_rack` is false or any slot is unresolved `Auto`.
    pub fn nozzle_mapping_for_machine(&self, supports_nozzle_rack: bool) -> Vec<i32> {
        if !supports_nozzle_rack {
            return Vec::new();
        }
        self.nozzle_mapping()
    }

    /// Physical nozzle mapping for all rows if every row has a resolved physical ID (`0=R, 1=L, 16..=21=R1..R6`).
    /// Never emits `-1`.
    pub fn nozzle_mapping(&self) -> Vec<i32> {
        let mut out = Vec::with_capacity(self.rows.len());
        for r in &self.rows {
            match r.nozzle.to_physical_id() {
                Some(id) => out.push(id),
                None => return Vec::new(),
            }
        }
        out
    }

    pub fn build_tray_choices(ams: &AmsState) -> Vec<AmsTrayChoice> {
        let mut out = vec![AmsTrayChoice {
            index: AUTO_MATCH_AMS_INDEX,
            label: "Auto-match AMS".into(),
        }];
        if ams.trays.is_empty() {
            for slot in 0..4i32 {
                out.push(AmsTrayChoice {
                    index: slot,
                    label: format!("AMS 1 · A{}", slot + 1),
                });
            }
        } else {
            for t in &ams.trays {
                let linear = i32::from(t.ams_id) * 4 + i32::from(t.id);
                let mat = if t.filament_type.is_empty() {
                    "Empty"
                } else {
                    &t.filament_type
                };
                let label = if t.ams_id >= 128 {
                    format!("AMS HT {} ({mat})", t.ams_id - 127)
                } else {
                    let unit_letter = char::from(b'A' + (t.ams_id % 26));
                    format!("AMS {} · {}{} ({mat})", t.ams_id + 1, unit_letter, t.id + 1)
                };
                out.push(AmsTrayChoice {
                    index: linear,
                    label,
                });
            }
        }
        out.push(AmsTrayChoice {
            index: EXTERNAL_SPOOL_INDEX,
            label: "External Spool".into(),
        });
        out
    }

    pub fn view<'a>(&'a self, data: PrintModalViewData<'a>) -> Element<'a, PrintModalMsg> {
        let tok = theme::tokens();
        let lan_ready = !data.host.is_empty() && data.has_lan_code;
        let cloud_ready = data.has_bearer && !data.serial.is_empty();
        let online_label = if lan_ready && cloud_ready {
            "LAN + Cloud Ready"
        } else if lan_ready {
            "LAN Ready"
        } else if cloud_ready {
            "Cloud Ready"
        } else {
            "Printer Not Configured"
        };
        let online_color = if lan_ready || cloud_ready {
            tok.accent
        } else {
            tok.warn
        };

        let header = row![
            column![
                text("Send Print Job").size(17).color(tok.text),
                text(format!(
                    "{} · Plate {:02}",
                    data.plate_name,
                    data.plate_index + 1
                ))
                .size(11)
                .color(tok.text_muted),
            ]
            .spacing(2),
            Space::new().width(Fill),
            button(text("✕").size(13).color(tok.text))
                .padding([4, 9])
                .style(|_, s| theme::quiet(s))
                .on_press(PrintModalMsg::Close),
        ]
        .align_y(Alignment::Center);

        // Target printer card
        let mut badges = row![badge(online_label, online_color)].spacing(6);
        if data.is_dual_nozzle {
            badges = badges.push(badge("H2C Dual-Nozzle", tok.preview));
        }
        if !data.machine.gcode_state.is_empty() {
            badges = badges.push(badge(data.machine.gcode_state.as_str(), tok.inactive_hover));
        }

        let target_card = container(
            row![
                column![
                    text(data.printer_name).size(14).color(tok.text),
                    text(if data.serial.is_empty() {
                        format!(
                            "LAN IP: {}",
                            if data.host.is_empty() {
                                "unset"
                            } else {
                                data.host
                            }
                        )
                    } else {
                        format!(
                            "Serial {} · IP {}",
                            data.serial,
                            if data.host.is_empty() {
                                "auto"
                            } else {
                                data.host
                            }
                        )
                    })
                    .size(11)
                    .color(tok.text_muted),
                ]
                .spacing(2),
                Space::new().width(Fill),
                badges,
            ]
            .align_y(Alignment::Center),
        )
        .padding(12)
        .width(Fill)
        .style(|_| theme::card());

        // Plate summary strip
        let eta_str = if data.summary.total_time_s > 0.0 {
            crate::format_eta(data.summary.total_time_s)
        } else {
            "—".into()
        };
        let summary_strip = container(
            row![
                stat_cell("Est. Time", eta_str, tok.preview),
                stat_cell("Layers", format!("{}", data.summary.layer_count), tok.text),
                stat_cell(
                    "Filament",
                    format!("{:.1} g", data.summary.total_filament_g),
                    tok.text,
                ),
                stat_cell(
                    "Waste",
                    format!("{:.1} g", data.summary.total_waste_g),
                    tok.warn
                ),
                stat_cell("Cost", format!("${:.2}", data.summary.total_cost), tok.text),
            ]
            .spacing(10)
            .width(Fill),
        )
        .padding([8, 12])
        .width(Fill)
        .style(|_| theme::card());

        // AMS & H2C Nozzle mapping
        let tray_choices = Self::build_tray_choices(data.ams);
        let has_rack = data.machine.supports_nozzle_rack();
        let show_nozzles = data.is_dual_nozzle || has_rack;
        let nozzle_options: &'static [NozzleChoice] = if has_rack || data.is_dual_nozzle {
            NozzleChoice::ALL_VORTEX
        } else {
            NozzleChoice::ALL
        };
        let mut mapping_hdr = row![
            text(if has_rack {
                "Filament → AMS Tray & H2C Vortex Nozzle Mapping"
            } else if data.is_dual_nozzle {
                "Filament → AMS Tray & H2C Nozzle Mapping"
            } else {
                "Filament → AMS Tray Mapping"
            })
            .size(12)
            .color(tok.text),
            Space::new().width(Fill),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        if show_nozzles {
            let mut auto_btn = button(
                text(if self.auto_nozzle_busy {
                    "Mapping…"
                } else {
                    "Auto-Map Nozzles"
                })
                .size(11)
                .color(tok.text),
            )
            .padding([3, 8])
            .style(|_, s| theme::quiet(s));
            if !self.auto_nozzle_busy {
                auto_btn = auto_btn.on_press(PrintModalMsg::AutoMapNozzles);
            }
            mapping_hdr = mapping_hdr.push(auto_btn);
        }

        mapping_hdr = mapping_hdr.push(
            checkbox(self.use_ams)
                .label("Enable AMS")
                .on_toggle(PrintModalMsg::SetUseAms)
                .style(theme::tick),
        );

        let mut mapping_col = column![mapping_hdr].spacing(8);

        if show_nozzles {
            mapping_col = mapping_col.push(
                text("H2C Physical Nozzle IDs: Right (R) = 0 · Left (L) = 1 · Vortex Rack R1–R6 = 16–21")
                    .size(10)
                    .color(tok.text_muted),
            );
            if !self.auto_nozzle_status.is_empty() {
                mapping_col =
                    mapping_col.push(text(&self.auto_nozzle_status).size(10).color(tok.preview));
            }
        }

        for frow in &self.rows {
            let rgb = parse_hex_rgb(&frow.color_hex);
            let swatch_color = Color::from_rgb(rgb[0], rgb[1], rgb[2]);
            let selected_tray = tray_choices
                .iter()
                .find(|c| c.index == frow.ams_tray_index)
                .cloned()
                .or_else(|| tray_choices.first().cloned());
            let slot_idx = frow.slot_index;

            let tray_control: Element<'_, PrintModalMsg> = if self.use_ams {
                pick_list(tray_choices.clone(), selected_tray, move |choice| {
                    PrintModalMsg::SetFilamentTray {
                        slot: slot_idx,
                        tray_index: choice.index,
                    }
                })
                .width(Fill)
                .style(theme::choice)
                .menu_style(theme::menu)
                .into()
            } else {
                container(
                    text("External Spool (AMS disabled)")
                        .size(11)
                        .color(tok.text_muted),
                )
                .padding([5, 8])
                .width(Fill)
                .style(|_| theme::chip())
                .into()
            };

            let mut r = row![
                container(Space::new())
                    .width(14)
                    .height(14)
                    .style(move |_| container::Style {
                        background: Some(Background::Color(swatch_color)),
                        border: Border {
                            color: tok.card_border,
                            width: 1.0,
                            radius: 3.0.into(),
                        },
                        ..container::Style::default()
                    }),
                column![
                    text(format!("Slot {} · {}", slot_idx + 1, frow.name))
                        .size(12)
                        .color(tok.text),
                    text(&frow.material).size(10).color(tok.text_muted),
                ]
                .width(155),
                tray_control,
            ]
            .spacing(8)
            .align_y(Alignment::Center);

            if show_nozzles {
                r = r.push(
                    tooltip(
                        pick_list(nozzle_options, Some(frow.nozzle), move |nozzle| {
                            PrintModalMsg::SetFilamentNozzle {
                                slot: slot_idx,
                                nozzle,
                            }
                        })
                        .width(110)
                        .style(theme::choice)
                        .menu_style(theme::menu),
                        text("Assign physical nozzle: Right (0), Left (1), Vortex Rack R1–R6 (16–21), or Auto")
                            .size(11)
                            .color(tok.text),
                        tooltip::Position::Top,
                    )
                    .gap(4)
                    .padding(4)
                    .delay(Duration::from_millis(220))
                    .style(|_| theme::tooltip_box()),
                );
            }
            mapping_col = mapping_col.push(r);
        }

        let mapping_card = container(mapping_col)
            .padding(12)
            .width(Fill)
            .style(|_| theme::card());

        // Print options + Transport policy
        let options_card = container(
            column![
                text("Print Options").size(12).color(tok.text),
                row![
                    column![
                        checkbox(data.opts.bed_leveling)
                            .label("Bed Leveling")
                            .on_toggle(PrintModalMsg::SetBedLevel)
                            .style(theme::tick),
                        checkbox(data.opts.flow_cali)
                            .label("Flow Dynamics Calibration")
                            .on_toggle(PrintModalMsg::SetFlowCali)
                            .style(theme::tick),
                        checkbox(data.opts.vibration_cali)
                            .label("Vibration Compensation")
                            .on_toggle(PrintModalMsg::SetVibrationCali)
                            .style(theme::tick),
                    ]
                    .spacing(6)
                    .width(Fill),
                    column![
                        checkbox(data.opts.layer_inspect)
                            .label("First-Layer Inspection")
                            .on_toggle(PrintModalMsg::SetLayerInspect)
                            .style(theme::tick),
                        checkbox(data.opts.timelapse)
                            .label("Timelapse Recording")
                            .on_toggle(PrintModalMsg::SetTimelapse)
                            .style(theme::tick),
                        checkbox(self.timelapse_use_internal)
                            .label("Timelapse → Internal Storage (cfg 0x4)")
                            .on_toggle(PrintModalMsg::SetTimelapseUseInternal)
                            .style(theme::tick),
                        checkbox(self.ext_change_assist)
                            .label("Ext Spool Change Assist (cfg 0x1)")
                            .on_toggle(PrintModalMsg::SetExtChangeAssist)
                            .style(theme::tick),
                    ]
                    .spacing(6)
                    .width(Fill),
                ]
                .spacing(12),
                row![
                    pick_list(
                        NozzleOffsetCali::ALL,
                        Some(self.nozzle_offset_cali),
                        PrintModalMsg::SetNozzleOffsetCali,
                    )
                    .width(Fill)
                    .style(theme::choice)
                    .menu_style(theme::menu),
                    pick_list(
                        PaCaliMode::ALL,
                        Some(self.pa_cali_mode),
                        PrintModalMsg::SetPaCaliMode,
                    )
                    .width(Fill)
                    .style(theme::choice)
                    .menu_style(theme::menu),
                ]
                .spacing(8),
                text("Transport Policy").size(12).color(tok.text),
                row![
                    transport_btn(
                        "Try LAN First",
                        PrintTransportPolicy::TryLanFirst,
                        self.transport,
                    ),
                    transport_btn("LAN Only", PrintTransportPolicy::LanOnly, self.transport),
                    transport_btn(
                        "Cloud Only",
                        PrintTransportPolicy::CloudOnly,
                        self.transport,
                    ),
                ]
                .spacing(6),
            ]
            .spacing(8),
        )
        .padding(12)
        .width(Fill)
        .style(|_| theme::card());

        let can_send = match self.transport {
            PrintTransportPolicy::LanOnly => lan_ready,
            PrintTransportPolicy::CloudOnly => cloud_ready,
            PrintTransportPolicy::TryLanFirst => lan_ready || cloud_ready,
        };

        let mut send_btn = button(text("Send to Printer").size(13).color(Color::WHITE))
            .padding([7, 18])
            .style(|_, s| theme::print_plate(s));
        if can_send {
            send_btn = send_btn.on_press(PrintModalMsg::ConfirmSend);
        }

        let footer = row![
            button(
                text("Export Current Plate (.gcode.3mf)")
                    .size(11)
                    .color(tok.text)
            )
            .padding([7, 10])
            .style(|_, s| theme::quiet(s))
            .on_press(PrintModalMsg::Export3mf),
            button(
                text("Export All Sliced Plates (.gcode.3mf)")
                    .size(11)
                    .color(tok.text)
            )
            .padding([7, 10])
            .style(|_, s| theme::quiet(s))
            .on_press(PrintModalMsg::ExportAllPlates3mf),
            Space::new().width(Fill),
            button(text("Cancel").size(12).color(tok.text))
                .padding([7, 14])
                .style(|_, s| theme::quiet(s))
                .on_press(PrintModalMsg::Close),
            send_btn,
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let dialog = container(
            column![
                header,
                scrollable(
                    column![target_card, summary_strip, mapping_card, options_card]
                        .spacing(10)
                        .padding([0, 4]),
                )
                .style(theme::scroll)
                .height(Fill),
                footer,
            ]
            .spacing(12),
        )
        .padding(20)
        .width(640)
        .max_height(680)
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

fn badge<'a>(label: &'a str, bg: Color) -> Element<'a, PrintModalMsg> {
    container(text(label).size(10).color(Color::WHITE))
        .padding([3, 7])
        .style(move |_| container::Style {
            background: Some(Background::Color(bg)),
            border: Border {
                radius: 4.0.into(),
                ..Border::default()
            },
            ..container::Style::default()
        })
        .into()
}

fn stat_cell<'a>(label: &'static str, value: String, color: Color) -> Element<'a, PrintModalMsg> {
    let tok = theme::tokens();
    column![
        text(label).size(10).color(tok.text_muted),
        text(value).size(13).color(color),
    ]
    .spacing(1)
    .width(Fill)
    .into()
}

fn transport_btn<'a>(
    label: &'static str,
    policy: PrintTransportPolicy,
    active: PrintTransportPolicy,
) -> Element<'a, PrintModalMsg> {
    let tok = theme::tokens();
    let selected = policy == active;
    button(text(label).size(12).color(if selected {
        Color::WHITE
    } else {
        tok.text_muted
    }))
    .padding([5, 12])
    .width(Fill)
    .style(move |_, s| theme::notebook_tab(selected, tok.accent, s))
    .on_press(PrintModalMsg::SetTransport(policy))
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn print_modal_builds_ams_and_nozzle_mappings() {
        let mut modal = PrintModalState::default();
        let mut ams = AmsState::default();
        ams.trays.push(elysian_device::AmsTray {
            ams_id: 0,
            id: 0,
            filament_type: "PLA".into(),
            ..Default::default()
        });
        ams.trays.push(elysian_device::AmsTray {
            ams_id: 128,
            id: 0,
            filament_type: "PETG".into(),
            ..Default::default()
        });
        modal.open_with(
            PrintTransportPolicy::TryLanFirst,
            &[
                ("Bambu PLA Basic".into(), "PLA".into(), "#00AE42".into(), 0),
                (
                    "Bambu Support W".into(),
                    "PLA-S".into(),
                    "#FFFFFF".into(),
                    1,
                ),
            ],
            &[0, 512],
            &ams,
        );
        assert!(modal.open);
        assert!(modal.use_ams);
        assert_eq!(modal.ams_mapping(), vec![0, 512]);
        assert_eq!(
            modal.ams_mapping2(),
            vec![
                AmsSlotPair {
                    ams_id: 0,
                    slot_id: 0
                },
                AmsSlotPair {
                    ams_id: 128,
                    slot_id: 0
                },
            ]
        );
        // Logical extruder 0 -> Physical Left (1), Logical extruder 1 -> Physical Right (0)
        assert_eq!(modal.nozzle_mapping(), vec![1, 0]);
        assert_eq!(modal.nozzle_mapping_for_machine(true), vec![1, 0]);
        assert!(modal.nozzle_mapping_for_machine(false).is_empty());

        // Vortex rack hotends R1..R6 map to 16..=21 (`0x10 + slot`)
        modal.apply_auto_nozzle_mapping(&[16, 21]);
        assert_eq!(modal.rows[0].nozzle, NozzleChoice::Rack(0));
        assert_eq!(modal.rows[1].nozzle, NozzleChoice::Rack(5));
        assert_eq!(modal.nozzle_mapping_for_machine(true), vec![16, 21]);

        // Auto never emits `-1` sentinel
        modal.rows[0].nozzle = NozzleChoice::Auto;
        assert!(modal.nozzle_mapping_for_machine(true).is_empty());

        let choices = PrintModalState::build_tray_choices(&ams);
        assert!(choices.iter().any(|c| c.index == AUTO_MATCH_AMS_INDEX));
        assert!(choices.iter().any(|c| c.label.contains("AMS HT 1")));
        assert!(choices.iter().any(|c| c.index == EXTERNAL_SPOOL_INDEX));

        // Disabling AMS maps all slots to External Spool sentinel (254 -> AmsSlotPair::EXTERNAL)
        modal.use_ams = false;
        assert_eq!(modal.ams_mapping(), vec![254, 254]);
        assert_eq!(
            modal.ams_mapping2(),
            vec![AmsSlotPair::EXTERNAL, AmsSlotPair::EXTERNAL]
        );
    }
}
