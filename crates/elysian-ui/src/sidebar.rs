//! Prepare / Preview left-docked compact Bambu Studio sidebar.
//!
//! Designed so Printer + Build Plate Type + 2-column Filaments + Process
//! (Global | Objects) are ALL immediately visible above the 800px fold.

use std::collections::BTreeMap;

use elysian_config::{SeamPosition, TopOneWallType};
use iced::widget::{
    button, checkbox, column, container, keyed_column, pick_list, row, scrollable, slider, text,
    text_input, tooltip, Space,
};
use iced::{Alignment, Background, Border, Color, Element, Fill, Length};

use crate::prefs::format_bed_dims;
use crate::prepare_ext::{ExtPaintMode, PrepareExtMsg, PrepareToolPanel};
use crate::theme;
use crate::{format_eta, role_legend, Message, ProcessTab, SIDEBAR_WIDTH};

const SEAM_LABELS: [&str; 4] = ["aligned", "rear", "nearest", "random"];

/// Standard Bambu Studio build plate types matching `elysian_config::SliceSettings::plate_bed_temps`.
pub const BED_TYPE_CHOICES: &[(&str, &str)] = &[
    ("Cool Plate", "Cool Plate"),
    ("Engineering Plate", "Engineering Plate"),
    ("High Temp Plate", "Smooth PEI / High Temp"),
    ("Textured PEI Plate", "Textured PEI Plate"),
    ("Supertack Plate", "Cool Plate SuperTack"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct BedTypeOption {
    value: String,
    label: String,
}

impl std::fmt::Display for BedTypeOption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.label)
    }
}

fn bed_type_options() -> Vec<BedTypeOption> {
    BED_TYPE_CHOICES
        .iter()
        .map(|(v, l)| BedTypeOption {
            value: (*v).to_string(),
            label: (*l).to_string(),
        })
        .collect()
}

fn with_tip<'a>(
    content: impl Into<Element<'a, Message>>,
    tip: &'static str,
) -> Element<'a, Message> {
    tooltip(
        content,
        container(text(tip).size(11).color(Color::WHITE))
            .padding([4, 8])
            .style(|_| theme::tooltip_box()),
        tooltip::Position::Bottom,
    )
    .gap(4)
    .into()
}

impl crate::App {
    pub(crate) fn prepare_sidebar(&self) -> Element<'_, Message> {
        let tok = theme::tokens();

        // Compact Printer header actions: Sync AMS (real action, replaces dead placeholder!)
        let printer_actions: Element<'_, Message> = with_tip(
            button(text("Sync").size(10).color(tok.text))
                .padding([2, 6])
                .style(|_, s| theme::quiet(s))
                .on_press(Message::SyncAms),
            "Sync filaments from connected printer AMS",
        );

        // Compact Filament header actions: + / - / Sync / Cloud
        let cloud_label = if self.device_ext.presets.is_empty() {
            "Cloud".to_string()
        } else {
            format!("Cloud ({})", self.device_ext.presets.len())
        };
        let filament_actions: Element<'_, Message> = row![
            with_tip(
                button(text("+").size(11).color(tok.text))
                    .padding([1, 6])
                    .style(|_, s| theme::quiet(s))
                    .on_press(Message::AddFilamentSlot),
                "Add filament slot",
            ),
            with_tip(
                button(text("−").size(11).color(tok.text))
                    .padding([1, 6])
                    .style(|_, s| theme::quiet(s))
                    .on_press(Message::RemoveFilamentSlot),
                "Remove last filament slot",
            ),
            with_tip(
                button(text("AMS").size(10).color(tok.text))
                    .padding([2, 5])
                    .style(|_, s| theme::quiet(s))
                    .on_press(Message::SyncAms),
                "Sync filament slots from AMS",
            ),
            with_tip(
                button(text(cloud_label).size(10).color(tok.text))
                    .padding([2, 5])
                    .style(|_, s| theme::quiet(s))
                    .on_press(Message::DeviceExt(
                        crate::device_ext::DeviceExtMsg::RefreshPresets
                    )),
                "Sync cloud user presets",
            ),
        ]
        .spacing(3)
        .align_y(Alignment::Center)
        .into();

        // Compact Process header actions: inline Global | Objects pill toggle (Bambu Studio style)
        let process_actions: Element<'_, Message> = row![
            button(text("Global").size(10).color(if !self.process_objects {
                Color::WHITE
            } else {
                tok.text_muted
            }))
            .padding([2, 7])
            .style(move |_, status| theme::notebook_tab(
                !self.process_objects,
                tok.prepare,
                status
            ))
            .on_press(Message::ProcessObjects(false)),
            button(text("Objects").size(10).color(if self.process_objects {
                Color::WHITE
            } else {
                tok.text_muted
            }))
            .padding([2, 7])
            .style(move |_, status| theme::notebook_tab(
                self.process_objects,
                tok.prepare,
                status
            ))
            .on_press(Message::ProcessObjects(true)),
        ]
        .spacing(2)
        .align_y(Alignment::Center)
        .into();

        scrollable(
            keyed_column([
                (
                    0u8,
                    self.section_with_actions(
                        "Printer",
                        self.printer_open,
                        Message::TogglePrinterSection,
                        Some(printer_actions),
                        self.printer_body(true),
                    ),
                ),
                (
                    1u8,
                    self.section_with_actions(
                        "Filament",
                        self.filament_open,
                        Message::ToggleFilamentSection,
                        Some(filament_actions),
                        self.filament_library(),
                    ),
                ),
                (
                    2u8,
                    self.section_with_actions(
                        "Process",
                        self.process_open,
                        Message::ToggleProcessSection,
                        Some(process_actions),
                        self.process_pane(true),
                    ),
                ),
            ])
            .spacing(6)
            .padding(theme::SIDEBAR_PAD)
            .width(SIDEBAR_WIDTH),
        )
        .style(theme::scroll)
        .height(Fill)
        .into()
    }

    #[allow(dead_code)]
    pub(crate) fn preview_sidebar(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        let max_layer = self.scene.toolpaths.layer_zs.len().saturating_sub(1) as f64;
        let max_move = self.scene.toolpaths.vertices.len().saturating_sub(1) as f64;
        let preview_z = self.scene.preview_z();
        let preview_z = if preview_z.is_finite() && preview_z.abs() < 1.0e5 {
            preview_z
        } else {
            0.0
        };
        let layer_frac = if max_layer <= 0.0 {
            1.0
        } else {
            f64::from(self.scene.preview_layer) / max_layer
        };
        let eta = self
            .estimated_seconds
            .map(|s| format_eta(s * layer_frac))
            .unwrap_or_else(|| "—".into());
        scrollable(
            column![
                keyed_column([
                    (
                        0u8,
                        self.section_with_actions(
                            "Printer",
                            self.printer_open,
                            Message::TogglePrinterSection,
                            None,
                            self.printer_body(false),
                        ),
                    ),
                    (
                        1u8,
                        self.section_with_actions(
                            "Filament",
                            self.filament_open,
                            Message::ToggleFilamentSection,
                            None,
                            self.preview_filament_chips(),
                        ),
                    ),
                    (
                        2u8,
                        self.section_with_actions(
                            "Process",
                            self.process_open,
                            Message::ToggleProcessSection,
                            None,
                            self.process_pane(false),
                        ),
                    ),
                ])
                .spacing(6),
                text(format!(
                    "Layer {}  Z {:.2} mm  ~{eta}",
                    self.scene.preview_layer + 1,
                    preview_z
                ))
                .size(12)
                .color(tok.text_muted),
                slider(
                    0.0..=max_layer.max(1.0),
                    f64::from(self.scene.preview_layer),
                    |v| Message::PreviewLayer(v as u32)
                )
                .step(1.0)
                .style(theme::range),
                slider(
                    0.0..=max_move.max(1.0),
                    f64::from(self.scene.preview_vertices),
                    |v| Message::PreviewMove(v as u32)
                )
                .step(1.0)
                .style(theme::range),
                text(role_legend()).size(11).color(tok.text_muted),
                checkbox(self.scene.hide_infill)
                    .label("Hide infill")
                    .on_toggle(Message::HideInfill)
                    .style(theme::tick),
                checkbox(self.scene.hide_support)
                    .label("Hide support")
                    .on_toggle(Message::HideSupport)
                    .style(theme::tick),
                checkbox(self.scene.realistic)
                    .label("Realistic")
                    .on_toggle(Message::Realistic)
                    .style(theme::tick),
            ]
            .spacing(8)
            .padding(theme::SIDEBAR_PAD)
            .width(SIDEBAR_WIDTH),
        )
        .style(theme::scroll)
        .height(Fill)
        .into()
    }

    fn section_with_actions<'a>(
        &self,
        title: &'static str,
        open: bool,
        toggle: Message,
        trailing: Option<Element<'a, Message>>,
        body: Element<'a, Message>,
    ) -> Element<'a, Message> {
        let tok = theme::tokens();
        let chevron = if open { "▾" } else { "▸" };
        let mut hdr = row![
            button(
                row![
                    text(chevron).size(12).color(tok.text_muted),
                    text(title).size(13).color(tok.text),
                ]
                .spacing(5)
                .align_y(Alignment::Center),
            )
            .padding([2, 4])
            .style(|_, status| theme::dropdown_item(status))
            .on_press(toggle),
            Space::new().width(Fill),
        ]
        .align_y(Alignment::Center)
        .spacing(4);
        if let Some(actions) = trailing {
            hdr = hdr.push(actions);
        }

        let body = container(body).width(Fill).clip(true);
        let body = if open {
            body
        } else {
            body.height(Length::Fixed(0.0))
        };
        container(column![hdr, body].spacing(5))
            .padding([6, 8])
            .width(Fill)
            .style(|_| theme::card())
            .into()
    }

    fn inferred_machine_display(&self) -> Option<String> {
        if let Some(name) = &self.machine_name {
            if !name.trim().is_empty() {
                return Some(name.clone());
            }
        }
        if let Some(first) = self.machine_profiles.first() {
            return Some(first.name.clone());
        }
        let noz = self
            .settings
            .nozzle_diameters_mm
            .first()
            .copied()
            .unwrap_or(0.4);
        Some(format!("Bambu Lab Printer ({noz:.1} nozzle)"))
    }

    fn printer_body(&self, with_ams: bool) -> Element<'_, Message> {
        let tok = theme::tokens();
        let units = self.prefs_state.prefs.units;
        let machine_names: Vec<String> = self
            .machine_profiles
            .iter()
            .map(|p| p.name.clone())
            .collect();
        let selected_machine = self.inferred_machine_display();

        let bed_opts = bed_type_options();
        let selected_bed = bed_opts
            .iter()
            .find(|o| o.value.eq_ignore_ascii_case(&self.settings.curr_bed_type))
            .cloned()
            .unwrap_or_else(|| BedTypeOption {
                value: self.settings.curr_bed_type.clone(),
                label: if self.settings.curr_bed_type.is_empty() {
                    "Cool Plate".into()
                } else {
                    self.settings.curr_bed_type.clone()
                },
            });

        let bed_dims = format_bed_dims(self.scene.bed.width(), self.scene.bed.height(), units);
        let nozzle_tag = if self.settings.nozzle_count() > 1 {
            "Dual"
        } else {
            "1×"
        };

        let mut col = column![
            pick_list(machine_names, selected_machine, Message::MachineProfile)
                .placeholder("Select printer preset")
                .width(Fill)
                .padding([3, 7])
                .text_size(12)
                .style(theme::choice)
                .menu_style(theme::menu),
            row![
                pick_list(bed_opts, Some(selected_bed), |opt| {
                    Message::PrepareExt(PrepareExtMsg::SetBedType(opt.value))
                })
                .width(Fill)
                .padding([2, 6])
                .text_size(11)
                .style(theme::choice)
                .menu_style(theme::menu),
                container(
                    text(format!("{bed_dims} · {nozzle_tag}"))
                        .size(10)
                        .color(tok.text_muted),
                )
                .padding([3, 5])
                .style(|_| theme::chip()),
            ]
            .spacing(4)
            .align_y(Alignment::Center),
            row![
                self.styled_plate_buttons(),
                with_tip(
                    button(text("+").size(11).color(tok.text))
                        .padding([2, 6])
                        .style(|_, status| theme::quiet(status))
                        .on_press(Message::PrepareExt(PrepareExtMsg::AddPlate)),
                    "Add new build plate",
                ),
            ]
            .spacing(4)
            .align_y(Alignment::Center),
        ]
        .spacing(5);

        if with_ams {
            col = col.push(self.compact_ams_summary());
        }
        col.into()
    }

    fn styled_plate_buttons(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        let n = self.plate_count();
        let mut r = row![].spacing(3).align_y(Alignment::Center);
        for i in 0..n {
            let active = i == self.plate;
            let name = self
                .model
                .as_ref()
                .and_then(|m| m.plates.get(i))
                .map(|p| p.name.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("P{}", i + 1));
            let label_color = if active { Color::WHITE } else { tok.text_muted };
            r = r.push(
                button(text(name).size(10).color(label_color))
                    .padding([2, 7])
                    .style(move |_, status| {
                        if active {
                            theme::process_tab(true, status)
                        } else {
                            theme::quiet(status)
                        }
                    })
                    .on_press(Message::Plate(i)),
            );
        }
        r.into()
    }

    /// Dynamic multi-AMS compact summary strip supporting AMS 1..4, AMS HT (`>=128`),
    /// and External Spool (`vt_tray`) without wasting vertical space.
    fn compact_ams_summary(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        let mut by_unit: BTreeMap<u8, Vec<&elysian_device::AmsTray>> = BTreeMap::new();
        for tray in &self.ams.trays {
            by_unit.entry(tray.ams_id).or_default().push(tray);
        }

        if by_unit.is_empty() && self.ams.vt_tray.is_none() {
            return container(
                row![
                    text("AMS: Idle").size(10).color(tok.text_muted),
                    Space::new().width(Fill),
                    text(format!(
                        "Ø {:.2} · flow {:.2}",
                        self.settings.filament_diameter_mm, self.settings.flow_ratio
                    ))
                    .size(10)
                    .color(tok.text_muted),
                ]
                .align_y(Alignment::Center),
            )
            .padding([3, 6])
            .width(Fill)
            .style(|_| theme::chip())
            .into();
        }

        let mut units_row = row![].spacing(4).align_y(Alignment::Center);
        for (ams_id, trays) in by_unit {
            let label = if ams_id >= 128 {
                format!("HT{}", ams_id - 127)
            } else {
                format!("AMS{}", ams_id + 1)
            };
            let mut dots = row![text(label).size(9).color(tok.text_muted)]
                .spacing(3)
                .align_y(Alignment::Center);
            for tray in trays.into_iter().take(4) {
                let color = if tray.color.is_empty() && tray.filament_type.is_empty() {
                    tok.inactive_hover
                } else {
                    crate::monitor::parse_tray_color(&tray.color)
                };
                let border_c = tok.card_border;
                dots = dots.push(
                    container(Space::new())
                        .width(9)
                        .height(9)
                        .style(move |_| container::Style {
                            background: Some(Background::Color(color)),
                            border: Border {
                                color: border_c,
                                width: 1.0,
                                radius: 2.0.into(),
                            },
                            ..container::Style::default()
                        }),
                );
            }
            units_row = units_row.push(
                container(dots)
                    .padding([3, 5])
                    .style(|_| theme::chip()),
            );
        }

        if let Some(vt) = &self.ams.vt_tray {
            if !vt.filament_type.is_empty() || !vt.color.is_empty() {
                let color = crate::monitor::parse_tray_color(&vt.color);
                let border_c = tok.card_border;
                units_row = units_row.push(
                    container(
                        row![
                            text("Ext").size(9).color(tok.text_muted),
                            container(Space::new())
                                .width(9)
                                .height(9)
                                .style(move |_| container::Style {
                                    background: Some(Background::Color(color)),
                                    border: Border {
                                        color: border_c,
                                        width: 1.0,
                                        radius: 2.0.into(),
                                    },
                                    ..container::Style::default()
                                }),
                        ]
                        .spacing(3)
                        .align_y(Alignment::Center),
                    )
                    .padding([3, 5])
                    .style(|_| theme::chip()),
                );
            }
        }

        units_row.into()
    }

    #[allow(dead_code)]
    fn preview_filament_chips(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        let mut chips = row![].spacing(6);
        for i in 0..self.filament_slots.len().clamp(1, 4) {
            let colour = self
                .filament_slots
                .get(i)
                .map(|s| s.colour.as_str())
                .unwrap_or("#2A2A2AFF");
            let parsed = crate::slot_colour_hex(colour);
            let r = u8::from_str_radix(parsed.get(1..3).unwrap_or("40"), 16).unwrap_or(40);
            let g = u8::from_str_radix(parsed.get(3..5).unwrap_or("40"), 16).unwrap_or(40);
            let b = u8::from_str_radix(parsed.get(5..7).unwrap_or("40"), 16).unwrap_or(40);
            let border_c = tok.card_border;
            chips = chips.push(
                container(
                    column![
                        container(text(" ").size(8))
                            .width(26)
                            .height(14)
                            .style(move |_| container::Style {
                                background: Some(Background::Color(Color::from_rgb8(r, g, b))),
                                border: Border {
                                    color: border_c,
                                    width: 1.0,
                                    radius: 3.0.into(),
                                },
                                ..container::Style::default()
                            }),
                        text(format!("{}", i + 1)).size(10).color(tok.text_muted),
                    ]
                    .spacing(2),
                )
                .padding(3)
                .style(|_| theme::chip()),
            );
        }
        chips.into()
    }

    fn process_pane(&self, full_notebook: bool) -> Element<'_, Message> {
        let process_names: Vec<String> = self
            .process_profiles
            .iter()
            .filter(|p| {
                self.process_search.is_empty()
                    || p.name
                        .to_ascii_lowercase()
                        .contains(&self.process_search.to_ascii_lowercase())
            })
            .map(|p| p.name.clone())
            .collect();
        let selected_process = self
            .process_name
            .clone()
            .or_else(|| process_names.first().cloned());

        let mut col = column![
            pick_list(process_names, selected_process, Message::ProcessProfile)
                .placeholder("Select process preset")
                .width(Fill)
                .padding([3, 7])
                .text_size(12)
                .style(theme::choice)
                .menu_style(theme::menu),
            text_input("Search settings or preset…", &self.process_search)
                .on_input(Message::ProcessSearch)
                .padding([3, 7])
                .size(11)
                .style(theme::field),
        ]
        .spacing(5);

        if full_notebook {
            if self.process_objects {
                col = col.push(self.objects_tree_and_overrides());
                col = col.push(self.transform_panel());
                col = col.push(self.paint_panel());
            } else {
                if self.process_search.trim().is_empty() {
                    col = col.push(self.compact_process_tabs());
                }
                col = col.push(self.process_global_body());
            }
        } else {
            col = col.push(self.preview_quality());
        }
        col.into()
    }

    fn compact_process_tabs(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        let tab = |label: &'static str, t: ProcessTab| -> Element<'_, Message> {
            let active = self.quality_tab == t;
            let color = if active { Color::WHITE } else { tok.text_muted };
            button(
                text(label)
                    .size(10)
                    .color(color)
                    .align_x(iced::alignment::Horizontal::Center)
                    .width(Fill),
            )
            .width(Fill)
            .padding([3, 2])
            .style(move |_, status| theme::process_tab(active, status))
            .on_press(Message::ProcessTab(t))
            .into()
        };
        row![
            tab("Quality", ProcessTab::Quality),
            tab("Strength", ProcessTab::Strength),
            tab("Speed", ProcessTab::Speed),
            tab("Support", ProcessTab::Support),
            tab("Others", ProcessTab::Others),
        ]
        .spacing(2)
        .width(Fill)
        .into()
    }

    fn paint_panel(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        column![
            text("Paint").size(13).color(tok.text),
            pick_list(
                ExtPaintMode::ALL.to_vec(),
                Some(self.prepare_ext.paint_mode),
                |m| Message::PrepareExt(PrepareExtMsg::SetExtPaintMode(m))
            )
            .width(Fill)
            .padding([3, 6])
            .text_size(11)
            .style(theme::choice)
            .menu_style(theme::menu),
            checkbox(self.prepare_ext.paint_smart_fill)
                .label("Smart fill (angle)")
                .on_toggle(|v| Message::PrepareExt(PrepareExtMsg::SetSmartFill(v)))
                .style(theme::tick),
            text(format!("Brush {:.1} mm", self.brush_mm))
                .size(11)
                .color(tok.text_muted),
            slider(0.5..=12.0, f64::from(self.brush_mm), |v| {
                Message::BrushRadius(v as f32)
            })
            .step(0.5)
            .style(theme::range),
            row![
                button(text("Support").size(11))
                    .padding([3, 6])
                    .style(|_, status| theme::quiet(status))
                    .on_press(Message::PaintSupport),
                button(text("Seam").size(11))
                    .padding([3, 6])
                    .style(|_, status| theme::quiet(status))
                    .on_press(Message::PaintSeam),
                button(text("Color").size(11))
                    .padding([3, 6])
                    .style(|_, status| theme::quiet(status))
                    .on_press(Message::PrepareExt(PrepareExtMsg::ToggleToolPanel(
                        PrepareToolPanel::ColorPaint
                    ))),
                button(text("Off").size(11))
                    .padding([3, 6])
                    .style(|_, status| theme::quiet(status))
                    .on_press(Message::PaintClear),
            ]
            .spacing(4),
        ]
        .spacing(4)
        .into()
    }

    fn preview_quality(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        column![
            text("Quality").size(13).color(tok.text),
            text(format!("Layer {:.2} mm", self.settings.layer_height_mm))
                .size(12)
                .color(tok.text),
            slider(
                0.08..=0.32,
                self.settings.layer_height_mm,
                Message::LayerHeight
            )
            .step(0.01)
            .style(theme::range),
            text(format!(
                "First layer {:.2} mm",
                self.settings.first_layer_height_mm
            ))
            .size(12)
            .color(tok.text),
            slider(
                0.08..=0.4,
                self.settings.first_layer_height_mm,
                Message::FirstLayerHeight
            )
            .step(0.01)
            .style(theme::range),
            self.seam_pick(),
            checkbox(self.settings.precise_outer_wall)
                .label("Precise wall")
                .on_toggle(Message::PreciseOuterWall)
                .style(theme::tick),
            checkbox(self.settings.only_one_wall_first_layer)
                .label("Only one wall first layer")
                .on_toggle(Message::OnlyOneWallFirst)
                .style(theme::tick),
            checkbox(self.settings.top_one_wall == TopOneWallType::AllTop)
                .label("Only one wall top")
                .on_toggle(Message::OnlyOneWallTop)
                .style(theme::tick),
        ]
        .spacing(6)
        .into()
    }

    fn seam_pick(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        column![
            text("Seam position").size(11).color(tok.text_muted),
            pick_list(
                SEAM_LABELS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect::<Vec<_>>(),
                Some(self.settings.seam.as_str().to_string()),
                |label| {
                    Message::Seam(SeamPosition::from_name(&label).unwrap_or(SeamPosition::Aligned))
                }
            )
            .padding([3, 8])
            .text_size(12)
            .style(theme::choice)
            .menu_style(theme::menu),
        ]
        .spacing(4)
        .into()
    }
}
