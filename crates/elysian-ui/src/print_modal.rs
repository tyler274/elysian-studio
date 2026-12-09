//! Bambu-style Send Print Job confirmation modal with AMS tray + H2C L/R nozzle mapping,
//! print options, and transport policy selection.

use std::time::Duration;

use elysian_device::{AmsState, MachineState};
use elysian_gpu::SliceSummary;
use elysian_protocol::cloud_print::{AmsSlotPair, PrintTransportPolicy};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NozzleChoice {
    Auto,
    Left,
    Right,
}

impl NozzleChoice {
    pub const ALL: &'static [Self] = &[Self::Auto, Self::Left, Self::Right];

    pub fn from_id(id: i32) -> Self {
        match id {
            0 => Self::Left,
            1 => Self::Right,
            _ => Self::Auto,
        }
    }

    pub fn to_id(self) -> i32 {
        match self {
            Self::Auto => -1,
            Self::Left => 0,
            Self::Right => 1,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Left => "Left (T0)",
            Self::Right => "Right (T1)",
        }
    }
}

impl std::fmt::Display for NozzleChoice {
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
    SetUseAms(bool),
    SetFilamentTray { slot: usize, tray_index: i32 },
    SetFilamentNozzle { slot: usize, nozzle: NozzleChoice },
    Export3mf,
    ConfirmSend,
}

#[derive(Debug, Clone)]
pub struct PrintModalState {
    pub open: bool,
    pub transport: PrintTransportPolicy,
    pub use_ams: bool,
    pub rows: Vec<ModalFilamentRow>,
}

impl Default for PrintModalState {
    fn default() -> Self {
        Self {
            open: false,
            transport: PrintTransportPolicy::TryLanFirst,
            use_ams: true,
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
                    nozzle: NozzleChoice::from_id(*ext_id),
                }
            })
            .collect();
        if self.rows.is_empty() {
            self.rows.push(ModalFilamentRow {
                slot_index: 0,
                name: "Bambu PLA Basic".into(),
                material: "PLA".into(),
                color_hex: "#00AE42".into(),
                ams_tray_index: if self.use_ams { 0 } else { EXTERNAL_SPOOL_INDEX },
                nozzle: NozzleChoice::Left,
            });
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

    /// Per-slot H2C dual-nozzle mapping (`0 = Left (T0)`, `1 = Right (T1)`, `-1 = Auto`).
    pub fn nozzle_mapping(&self) -> Vec<i32> {
        self.rows.iter().map(|r| r.nozzle.to_id()).collect()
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
                    format!(
                        "AMS {} · {}{} ({mat})",
                        t.ams_id + 1,
                        unit_letter,
                        t.id + 1
                    )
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
        let mut mapping_col = column![
            row![
                text(if data.is_dual_nozzle {
                    "Filament → AMS Tray & H2C Nozzle Mapping"
                } else {
                    "Filament → AMS Tray Mapping"
                })
                .size(12)
                .color(tok.text),
                Space::new().width(Fill),
                checkbox(self.use_ams)
                    .label("Enable AMS")
                    .on_toggle(PrintModalMsg::SetUseAms)
                    .style(theme::tick),
            ]
            .align_y(Alignment::Center),
        ]
        .spacing(8);

        if data.is_dual_nozzle {
            mapping_col = mapping_col.push(
                text("H2C Nozzles: Left (T0) = primary/left extruder · Right (T1) = secondary/right extruder")
                    .size(10)
                    .color(tok.text_muted),
            );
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

            if data.is_dual_nozzle {
                r = r.push(
                    tooltip(
                        pick_list(NozzleChoice::ALL, Some(frow.nozzle), move |nozzle| {
                            PrintModalMsg::SetFilamentNozzle {
                                slot: slot_idx,
                                nozzle,
                            }
                        })
                        .width(110)
                        .style(theme::choice)
                        .menu_style(theme::menu),
                        text("Assign slicer Left (T0), Right (T1), or Auto nozzle")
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
                    ]
                    .spacing(6)
                    .width(Fill),
                ]
                .spacing(12),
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
            button(text("Export .gcode.3mf").size(12).color(tok.text))
                .padding([7, 12])
                .style(|_, s| theme::quiet(s))
                .on_press(PrintModalMsg::Export3mf),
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
    button(
        text(label)
            .size(12)
            .color(if selected { Color::WHITE } else { tok.text_muted }),
    )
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
                ("Bambu Support W".into(), "PLA-S".into(), "#FFFFFF".into(), 1),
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
                AmsSlotPair { ams_id: 0, slot_id: 0 },
                AmsSlotPair { ams_id: 128, slot_id: 0 },
            ]
        );
        assert_eq!(modal.nozzle_mapping(), vec![0, 1]);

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
