//! Prepare-sidebar compact 2-column Bambu Studio filament swatch grid
//! plus the full Edit Filament modal (presets, 16-color swatch picker,
//! multi-nozzle grouping, and all 6 filament parameter tabs).

use iced::widget::{
    button, checkbox, column, container, pick_list, row, scrollable, slider, text, text_input,
    tooltip, Space,
};
use iced::{Alignment, Background, Border, Color, Element, Fill};

use elysian_config::FilamentMapMode;

use crate::prepare_ext::PrepareExtMsg;
use crate::theme;
use crate::{slot_colour_hex, FilamentPage, FilamentSource, Message};

const PALETTE: [&str; 16] = [
    "#FFFFFFFF", // Jade White
    "#212121FF", // Charcoal Black
    "#00AE42FF", // Bambu Green
    "#E53935FF", // Signal Red
    "#1E88E5FF", // Cobalt Blue
    "#FDD835FF", // Lemon Yellow
    "#FB8C00FF", // Pumpkin Orange
    "#8E24AAFF", // Purple
    "#B0BEC5FF", // Silver Gray
    "#D4AF37FF", // Silk Gold
    "#EC407AFF", // Magenta Pink
    "#00ACC1FF", // Cyan
    "#6D4C41FF", // Cocoa Brown
    "#D7CCC8FF", // Beige
    "#90CAF9FF", // Ice Blue
    "#DCE775FF", // Support W / Lime
];

fn quiet_btn<'a>(content: impl Into<Element<'a, Message>>) -> button::Button<'a, Message> {
    button(content)
        .padding([3, 7])
        .style(|_, status| theme::quiet(status))
}

fn tip_wrap<'a>(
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

fn parse_rgb(hex: &str) -> (u8, u8, u8) {
    let parsed = slot_colour_hex(hex);
    let r = u8::from_str_radix(parsed.get(1..3).unwrap_or("FF"), 16).unwrap_or(255);
    let g = u8::from_str_radix(parsed.get(3..5).unwrap_or("FF"), 16).unwrap_or(255);
    let b = u8::from_str_radix(parsed.get(5..7).unwrap_or("FF"), 16).unwrap_or(255);
    (r, g, b)
}

fn contrasting_ink(r: u8, g: u8, b: u8) -> Color {
    let luma = 0.2126 * f32::from(r) + 0.7152 * f32::from(g) + 0.0722 * f32::from(b);
    if luma > 145.0 {
        Color::from_rgb8(0x16, 0x18, 0x1C)
    } else {
        Color::WHITE
    }
}

fn short_filament_name(name: &str, fallback_type: &str) -> String {
    let trimmed = name
        .split('@')
        .next()
        .unwrap_or(name)
        .trim()
        .trim_start_matches("Bambu ")
        .trim();
    let base = if trimmed.is_empty() {
        fallback_type
    } else {
        trimmed
    };
    let mut out = String::new();
    for (idx, ch) in base.chars().enumerate() {
        if idx >= 11 {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        "PLA".into()
    } else {
        out
    }
}

impl crate::App {
    /// Compact Bambu Studio 2-column numbered filament grid for the Prepare sidebar.
    /// Keeps the Filament section ~95-120px tall so Process settings stay above the fold.
    pub(crate) fn filament_library(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        let mut grid = column![].spacing(4);

        let total = self.filament_slots.len();
        for row_start in (0..total).step_by(2) {
            let mut r = row![].spacing(4).width(Fill);
            for offset in 0..2 {
                let i = row_start + offset;
                if let Some(slot) = self.filament_slots.get(i) {
                    r = r.push(self.compact_filament_tile(i, slot));
                } else {
                    r = r.push(Space::new().width(Fill));
                }
            }
            grid = grid.push(r);
        }

        // Compact 1-line summary + Edit button (opens full Edit Filament Modal)
        let active_idx = self.active_filament.min(total.saturating_sub(1));
        let active_mat = self
            .filament_slots
            .get(active_idx)
            .map(|s| s.filament_type.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.settings.filament_type);

        let mut footer = row![
            text(format!(
                "F{} · {} · {}°C",
                active_idx + 1,
                active_mat,
                self.settings.temperature_c
            ))
            .size(10)
            .color(tok.text_muted),
            Space::new().width(Fill),
        ]
        .spacing(4)
        .align_y(Alignment::Center);

        if self.settings.nozzle_count() > 1 {
            footer = footer.push(
                container(
                    text(format!("{}", self.settings.filament_map_mode))
                        .size(9)
                        .color(tok.preview),
                )
                .padding([1, 4])
                .style(|_| theme::chip()),
            );
        }

        footer = footer.push(tip_wrap(
            button(text("Edit…").size(10).color(tok.text))
                .padding([2, 6])
                .style(|_, s| theme::quiet(s))
                .on_press(Message::PrepareExt(PrepareExtMsg::OpenFilamentModal(
                    active_idx,
                ))),
            "Open Edit Filament modal (presets, color, cooling, PA, flush)",
        ));

        column![grid, footer].spacing(5).into()
    }

    fn compact_filament_tile<'a>(
        &self,
        i: usize,
        slot: &'a crate::FilamentSlot,
    ) -> Element<'a, Message> {
        let tok = theme::tokens();
        let active = i == self.active_filament;
        let (r, g, b) = parse_rgb(&slot.colour);
        let swatch_bg = Color::from_rgb8(r, g, b);
        let ink = contrasting_ink(r, g, b);
        let border_c = if active { tok.prepare } else { tok.card_border };
        let short_name = short_filament_name(&slot.name, &slot.filament_type);
        let ams_tag = match (slot.ams_id, slot.slot_id) {
            (Some(254), _) => " · Ext".to_string(),
            (Some(a), Some(s)) if a >= 128 => format!(" · HT{}", a - 127 + s),
            (Some(a), Some(s)) => format!(" · {}{}", char::from(b'A' + (a % 26)), s + 1),
            _ => String::new(),
        };

        let badge = container(text(format!("{}", i + 1)).size(10).color(ink))
            .width(18)
            .height(18)
            .align_x(iced::alignment::Horizontal::Center)
            .align_y(iced::alignment::Vertical::Center)
            .style(move |_| container::Style {
                background: Some(Background::Color(swatch_bg)),
                border: Border {
                    color: tok.card_border,
                    width: 1.0,
                    radius: 3.0.into(),
                },
                ..container::Style::default()
            });

        let select_btn = button(
            row![
                badge,
                text(format!("{short_name}{ams_tag}"))
                    .size(10)
                    .color(if active { tok.text } else { tok.text_muted }),
            ]
            .spacing(4)
            .align_y(Alignment::Center),
        )
        .width(Fill)
        .padding([3, 4])
        .style(|_, s| theme::dropdown_item(s))
        .on_press(Message::SelectFilamentSlot(i));

        let edit_btn = tip_wrap(
            button(text("✎").size(10).color(tok.text_muted))
                .padding([2, 4])
                .style(|_, s| theme::dropdown_item(s))
                .on_press(Message::PrepareExt(PrepareExtMsg::OpenFilamentModal(i))),
            "Edit filament preset, color & parameters",
        );

        container(
            row![select_btn, edit_btn]
                .spacing(2)
                .align_y(Alignment::Center),
        )
        .padding([1, 2])
        .width(Fill)
        .style(move |_| container::Style {
            background: Some(Background::Color(tok.inactive)),
            border: Border {
                color: border_c,
                width: if active { 1.5 } else { 1.0 },
                radius: theme::RADIUS.into(),
            },
            ..container::Style::default()
        })
        .into()
    }

    /// Full Bambu-style Edit Filament modal overlay (rendered by `App::view()` when open).
    pub(crate) fn filament_edit_modal(&self) -> Option<Element<'_, Message>> {
        let slot_idx = self.prepare_ext.filament_modal_slot?;
        let slot = self.filament_slots.get(slot_idx)?;
        let tok = theme::tokens();
        let picks = self.filament_pick_labels();
        let selected = Some(slot_pick_label(slot));
        let (r, g, b) = parse_rgb(&slot.colour);
        let swatch_bg = Color::from_rgb8(r, g, b);
        let ink = contrasting_ink(r, g, b);

        let header = row![
            container(text(format!("F{}", slot_idx + 1)).size(11).color(ink))
                .padding([3, 7])
                .style(move |_| container::Style {
                    background: Some(Background::Color(swatch_bg)),
                    border: Border {
                        color: tok.card_border,
                        width: 1.0,
                        radius: 4.0.into(),
                    },
                    ..container::Style::default()
                }),
            column![
                text(format!("Edit Filament · {}", slot.name))
                    .size(15)
                    .color(tok.text),
                text(format!(
                    "{} {} · {}°C · ID {}",
                    self.settings.filament_vendor,
                    self.settings.filament_type,
                    self.settings.temperature_c,
                    if self.settings.filament_id.is_empty() {
                        "—"
                    } else {
                        self.settings.filament_id.as_str()
                    }
                ))
                .size(11)
                .color(tok.text_muted),
            ]
            .spacing(2),
            Space::new().width(Fill),
            button(text("✕").size(13).color(tok.text))
                .padding([4, 9])
                .style(|_, s| theme::quiet(s))
                .on_press(Message::PrepareExt(PrepareExtMsg::CloseFilamentModal)),
        ]
        .spacing(10)
        .align_y(Alignment::Center);

        // 1. Preset & Source Card
        let preset_card = container(
            column![
                text("Preset & Source").size(12).color(tok.text),
                pick_list(picks, selected, move |label| {
                    Message::FilamentSlotPreset {
                        slot: slot_idx,
                        label,
                    }
                })
                .placeholder("Select filament preset")
                .width(Fill)
                .padding([4, 8])
                .text_size(12)
                .style(theme::choice)
                .menu_style(theme::menu),
                row![
                    checkbox(self.show_bbl_presets)
                        .label("Bambu system presets")
                        .on_toggle(Message::ShowBblPresets)
                        .style(theme::tick),
                    Space::new().width(Fill),
                    quiet_btn(text("Sync AMS").size(11)).on_press(Message::SyncAms),
                    quiet_btn(text("Sync Cloud").size(11)).on_press(Message::DeviceExt(
                        crate::device_ext::DeviceExtMsg::RefreshPresets
                    )),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
                text_input("Search filament catalog…", &self.catalog_query)
                    .on_input(Message::CatalogQuery)
                    .padding([4, 8])
                    .size(11)
                    .style(theme::field),
            ]
            .spacing(6),
        )
        .padding(10)
        .width(Fill)
        .style(|_| theme::card());

        // 2. Color Swatch Palette + Hex Card
        let current_hex = slot_colour_hex(&slot.colour);
        let mut swatch_rows = column![].spacing(4);
        for chunk in PALETTE.chunks(8) {
            let mut r_sw = row![].spacing(5);
            for &hex in chunk {
                let (sr, sg, sb) = parse_rgb(hex);
                let c = Color::from_rgb8(sr, sg, sb);
                let is_cur = hex.eq_ignore_ascii_case(&current_hex);
                let b_col = if is_cur { tok.prepare } else { tok.card_border };
                r_sw = r_sw.push(
                    button(Space::new().width(24).height(18))
                        .padding(0)
                        .style(move |_, _| button::Style {
                            background: Some(Background::Color(c)),
                            border: Border {
                                color: b_col,
                                width: if is_cur { 2.5 } else { 1.0 },
                                radius: 4.0.into(),
                            },
                            ..button::Style::default()
                        })
                        .on_press(Message::FilamentSlotColour {
                            slot: slot_idx,
                            colour: hex.to_string(),
                        }),
                );
            }
            swatch_rows = swatch_rows.push(r_sw);
        }

        let color_card = container(
            column![
                row![
                    text("Filament Color").size(12).color(tok.text),
                    Space::new().width(Fill),
                    colour_swatch(&slot.colour),
                    text_input("#RRGGBBAA", &slot.colour)
                        .on_input(move |colour| Message::FilamentSlotColour {
                            slot: slot_idx,
                            colour,
                        })
                        .width(120)
                        .padding([3, 6])
                        .size(11)
                        .style(theme::field),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
                swatch_rows,
            ]
            .spacing(6),
        )
        .padding(10)
        .width(Fill)
        .style(|_| theme::card());

        // 3. Filament Parameters Notebook (6 tabs)
        let mut page_tabs = row![].spacing(4);
        for page in [
            FilamentPage::Filament,
            FilamentPage::Cooling,
            FilamentPage::Overrides,
            FilamentPage::Advanced,
            FilamentPage::Notes,
            FilamentPage::Multi,
        ] {
            let active_p = self.filament_page == page;
            page_tabs = page_tabs.push(
                button(text(page.label()).size(11).color(if active_p {
                    Color::WHITE
                } else {
                    tok.text_muted
                }))
                .padding([3, 8])
                .style(move |_, s| theme::notebook_tab(active_p, tok.prepare, s))
                .on_press(Message::FilamentPage(page)),
            );
        }
        let page_body = match self.filament_page {
            FilamentPage::Filament => self.page_filament_basic(),
            FilamentPage::Cooling => self.page_cooling(),
            FilamentPage::Overrides => self.page_overrides(),
            FilamentPage::Advanced => self.page_advanced(),
            FilamentPage::Notes => self.page_notes(),
            FilamentPage::Multi => self.page_multi(),
        };
        let params_card = container(column![page_tabs, page_body].spacing(8))
            .padding(10)
            .width(Fill)
            .style(|_| theme::card());

        // 4. Multi-Nozzle / AMS Grouping Card
        let group_card = container(column![self.filament_group_ui(), self.ams_chips()].spacing(6))
            .padding(10)
            .width(Fill)
            .style(|_| theme::card());

        // 5. Save / Delete User Preset Footer
        let mut footer = row![
            text_input("Save as user preset name…", &self.user_preset_name)
                .on_input(Message::UserPresetName)
                .width(190)
                .padding([4, 8])
                .size(11)
                .style(theme::field),
            quiet_btn(text("Save Preset").size(11)).on_press(Message::SaveUserPreset),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        if slot.source == FilamentSource::User {
            footer = footer.push(
                button(text("Delete").size(11).color(Color::WHITE))
                    .padding([4, 8])
                    .style(|_, s| theme::danger(s))
                    .on_press(Message::DeleteUserPreset),
            );
        }
        footer = footer.push(Space::new().width(Fill));
        footer = footer.push(
            button(text("Done").size(12).color(Color::WHITE))
                .padding([5, 16])
                .style(|_, s| theme::print_plate(s))
                .on_press(Message::PrepareExt(PrepareExtMsg::CloseFilamentModal)),
        );

        let dialog = container(
            column![
                header,
                scrollable(
                    column![preset_card, color_card, params_card, group_card]
                        .spacing(10)
                        .padding([0, 4]),
                )
                .style(theme::scroll)
                .height(Fill),
                footer,
            ]
            .spacing(12),
        )
        .padding(18)
        .width(560)
        .max_height(660)
        .style(|_| theme::modal_dialog());

        Some(
            container(dialog)
                .width(Fill)
                .height(Fill)
                .align_x(iced::alignment::Horizontal::Center)
                .align_y(iced::alignment::Vertical::Center)
                .style(|_| theme::modal_backdrop())
                .into(),
        )
    }

    pub(crate) fn filament_pick_labels(&self) -> Vec<String> {
        let mut out = Vec::new();
        for spool in &self.inventory.spools {
            if spool.archived {
                continue;
            }
            let filament = self.inventory.filament(&spool.filament_id);
            let vendor = filament
                .and_then(|f| self.inventory.vendor(&f.vendor_id))
                .map(|v| v.name.as_str())
                .unwrap_or("—");
            let name = filament.map(|f| f.name.as_str()).unwrap_or("spool");
            out.push(format!("Inventory · {} · {vendor} {name}", spool.id));
        }
        for sku in self.catalog.search(&self.catalog_query, 40) {
            out.push(format!(
                "Catalog · {} · {} {}",
                sku.external_id, sku.manufacturer, sku.name
            ));
        }
        if self.show_bbl_presets {
            for p in &self.filament_profiles {
                out.push(filament_pick_label(FilamentSource::System, &p.name));
            }
        }
        for p in &self.user_filaments {
            out.push(filament_pick_label(FilamentSource::User, &p.name));
        }
        for p in &self.studio_filaments {
            if self.user_filaments.iter().any(|u| u.name == p.name) {
                continue;
            }
            out.push(filament_pick_label(FilamentSource::Studio, &p.name));
        }
        out
    }

    pub(crate) fn filament_group_ui(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        let nozzles = self.settings.nozzle_count();
        let mut col = column![
            text("Filament group & Extruder Mapping")
                .size(12)
                .color(tok.text),
            pick_list(
                vec![
                    FilamentMapMode::AutoForFlush,
                    FilamentMapMode::AutoForMatch,
                    FilamentMapMode::AutoForQuality,
                    FilamentMapMode::Manual,
                ],
                Some(self.settings.filament_map_mode),
                Message::FilamentMapMode
            )
            .width(Fill)
            .style(theme::choice)
            .menu_style(theme::menu),
        ];
        if nozzles <= 1 {
            col = col.push(
                text("Single nozzle — map stays T1 (H2C dual shows Left/Right).")
                    .size(10)
                    .color(tok.text_muted),
            );
        }
        if self.settings.filament_map_mode == FilamentMapMode::Manual {
            for (i, mapped) in self.settings.filament_map.iter().enumerate() {
                let nozzle_tag = if *mapped == 1 { "L (T0)" } else { "R (T1)" };
                col = col.push(
                    row![
                        text(format!("F{} → {nozzle_tag}", i + 1))
                            .size(11)
                            .color(tok.text),
                        Space::new().width(Fill),
                        quiet_btn(text("Left (T0)").size(10)).on_press(
                            Message::AssignSlotExtruder {
                                slot: i,
                                extruder: 1
                            }
                        ),
                        quiet_btn(text("Right (T1)").size(10)).on_press(
                            Message::AssignSlotExtruder {
                                slot: i,
                                extruder: 2
                            }
                        ),
                    ]
                    .spacing(4)
                    .align_y(Alignment::Center),
                );
            }
        }
        col.spacing(5).into()
    }

    #[allow(dead_code)]
    pub(crate) fn filament_params(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        let pages = vec![
            FilamentPage::Filament,
            FilamentPage::Cooling,
            FilamentPage::Overrides,
            FilamentPage::Advanced,
            FilamentPage::Notes,
            FilamentPage::Multi,
        ];
        let mut col = column![
            text("Selected slot").size(13).color(tok.text),
            pick_list(pages, Some(self.filament_page), Message::FilamentPage)
                .style(theme::choice)
                .menu_style(theme::menu),
        ];
        col = col.push(match self.filament_page {
            FilamentPage::Filament => self.page_filament_basic(),
            FilamentPage::Cooling => self.page_cooling(),
            FilamentPage::Overrides => self.page_overrides(),
            FilamentPage::Advanced => self.page_advanced(),
            FilamentPage::Notes => self.page_notes(),
            FilamentPage::Multi => self.page_multi(),
        });
        col.spacing(6).into()
    }

    fn page_filament_basic(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        column![
            row![
                text(format!("Nozzle temp: {}°C", self.settings.temperature_c))
                    .size(11)
                    .color(tok.text),
                Space::new().width(Fill),
                text(format!("Flow {:.2}", self.settings.flow_ratio))
                    .size(11)
                    .color(tok.text_muted),
            ],
            slider(
                160.0..=300.0,
                f64::from(self.settings.temperature_c),
                Message::NozzleTemp
            )
            .step(1.0)
            .style(theme::range),
            row![
                checkbox(self.settings.filament_soluble)
                    .label("Soluble")
                    .on_toggle(Message::ParamSoluble)
                    .style(theme::tick),
                checkbox(self.settings.filament_is_support)
                    .label("Support")
                    .on_toggle(Message::ParamSupport)
                    .style(theme::tick),
                checkbox(self.settings.filament_printable != 0)
                    .label("Printable")
                    .on_toggle(Message::ParamPrintable)
                    .style(theme::tick),
            ]
            .spacing(12),
            checkbox(self.settings.enable_pressure_advance)
                .label("Enable Pressure Advance (K)")
                .on_toggle(Message::ParamPaEnable)
                .style(theme::tick),
            text(format!(
                "Pressure Advance K {:.3}",
                self.settings.pressure_advance
            ))
            .size(11)
            .color(tok.text_muted),
            slider(0.0..=0.1, self.settings.pressure_advance, Message::ParamPa)
                .step(0.001)
                .style(theme::range),
            text(format!(
                "Nozzle temp range: low {}°C · high {}°C",
                self.settings.nozzle_temperature_range_low,
                self.settings.nozzle_temperature_range_high
            ))
            .size(11)
            .color(tok.text_muted),
            slider(
                0.0..=250.0,
                f64::from(self.settings.nozzle_temperature_range_low),
                Message::ParamRangeLow
            )
            .step(1.0)
            .style(theme::range),
            text(format!("Cost ${:.2} / kg", self.settings.filament_cost))
                .size(11)
                .color(tok.text_muted),
            slider(0.0..=80.0, self.settings.filament_cost, Message::ParamCost)
                .step(0.5)
                .style(theme::range),
            checkbox(self.settings.filament_adaptive_volumetric_speed)
                .label("Adaptive volumetric speed")
                .on_toggle(Message::ParamAdaptiveVol)
                .style(theme::tick),
            text(format!(
                "Prime volume {:.1} mm³",
                self.settings.filament_prime_volume
            ))
            .size(11)
            .color(tok.text_muted),
            slider(
                0.0..=80.0,
                self.settings.filament_prime_volume,
                Message::ParamPrime
            )
            .step(0.5)
            .style(theme::range),
        ]
        .spacing(5)
        .into()
    }

    fn page_cooling(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        column![
            text(format!("Fan min {}%", self.settings.fan_min_speed))
                .size(11)
                .color(tok.text),
            slider(
                0.0..=100.0,
                f64::from(self.settings.fan_min_speed),
                Message::CoolingFanMin
            )
            .step(1.0)
            .style(theme::range),
            text(format!("Fan max {}%", self.settings.fan_max_speed))
                .size(11)
                .color(tok.text),
            slider(
                0.0..=100.0,
                f64::from(self.settings.fan_max_speed),
                Message::CoolingFanMax
            )
            .step(1.0)
            .style(theme::range),
            text(format!(
                "Slow down layer time {:.0}s",
                self.settings.slow_down_layer_time_s
            ))
            .size(11)
            .color(tok.text),
            slider(
                0.0..=30.0,
                self.settings.slow_down_layer_time_s,
                Message::CoolingSlowdown
            )
            .step(1.0)
            .style(theme::range),
        ]
        .spacing(5)
        .into()
    }

    fn page_overrides(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        column![
            text(format!(
                "Retract length {:.2} mm",
                self.settings.retraction_length_mm
            ))
            .size(11)
            .color(tok.text),
            slider(
                0.0..=5.0,
                self.settings.retraction_length_mm,
                Message::ParamRetract
            )
            .step(0.05)
            .style(theme::range),
            checkbox(self.settings.wipe)
                .label("Wipe while retracting")
                .on_toggle(Message::ParamWipe)
                .style(theme::tick),
        ]
        .spacing(5)
        .into()
    }

    fn page_advanced(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        column![
            text("Filament start G-code").size(11).color(tok.text_muted),
            text_input("filament start", &self.settings.filament_start_gcode)
                .on_input(Message::ParamStartGcode)
                .style(theme::field),
            text("Filament end G-code").size(11).color(tok.text_muted),
            text_input("filament end", &self.settings.filament_end_gcode)
                .on_input(Message::ParamEndGcode)
                .style(theme::field),
        ]
        .spacing(5)
        .into()
    }

    fn page_notes(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        column![
            text("Filament notes").size(11).color(tok.text_muted),
            text_input("filament notes", &self.settings.filament_notes)
                .on_input(Message::ParamNotes)
                .style(theme::field),
        ]
        .spacing(5)
        .into()
    }

    fn page_multi(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        column![
            text(format!(
                "Flush temp {}°C",
                self.settings.filament_flush_temp
            ))
            .size(11)
            .color(tok.text),
            slider(
                0.0..=280.0,
                f64::from(self.settings.filament_flush_temp.max(0) as u16),
                Message::ParamFlushTemp
            )
            .step(1.0)
            .style(theme::range),
            text(format!(
                "Flush temp fast {}°C",
                self.settings.filament_flush_temp_fast
            ))
            .size(11)
            .color(tok.text),
            slider(
                0.0..=280.0,
                f64::from(self.settings.filament_flush_temp_fast.max(0) as u16),
                Message::ParamFlushTempFast
            )
            .step(1.0)
            .style(theme::range),
            text(format!(
                "Flush volumetric {:.1} mm³/s",
                self.settings.filament_flush_volumetric_speed
            ))
            .size(11)
            .color(tok.text),
            slider(
                0.0..=40.0,
                self.settings.filament_flush_volumetric_speed,
                Message::ParamFlushVol
            )
            .step(0.5)
            .style(theme::range),
            text(format!(
                "Ramming volumetric {:.1} (−1 = max)",
                self.settings.filament_ramming_volumetric_speed
            ))
            .size(11)
            .color(tok.text),
            slider(
                -1.0..=40.0,
                self.settings.filament_ramming_volumetric_speed,
                Message::ParamRammingVol
            )
            .step(0.5)
            .style(theme::range),
            text(format!(
                "Ramming travel {:.2}s",
                self.settings.filament_ramming_travel_time
            ))
            .size(11)
            .color(tok.text),
            slider(
                0.0..=5.0,
                self.settings.filament_ramming_travel_time,
                Message::ParamRammingTravel
            )
            .step(0.05)
            .style(theme::range),
            text(format!(
                "Precool {}°C",
                self.settings.filament_pre_cooling_temperature
            ))
            .size(11)
            .color(tok.text),
            slider(
                0.0..=280.0,
                f64::from(self.settings.filament_pre_cooling_temperature.max(0) as u16),
                Message::ParamPrecool
            )
            .step(1.0)
            .style(theme::range),
            checkbox(self.settings.long_retraction_when_ec)
                .label("Long retraction when EC")
                .on_toggle(Message::ParamLongEc)
                .style(theme::tick),
        ]
        .spacing(5)
        .into()
    }
}

pub(crate) fn slot_pick_label(slot: &crate::FilamentSlot) -> String {
    match slot.source {
        FilamentSource::Inventory if !slot.spool_id.is_empty() => {
            format!("Inventory · {} · {}", slot.spool_id, slot.name)
        }
        FilamentSource::Catalog if !slot.external_id.is_empty() => {
            format!("Catalog · {} · {}", slot.external_id, slot.name)
        }
        _ => filament_pick_label(slot.source, &slot.name),
    }
}

pub(crate) fn filament_pick_label(source: FilamentSource, name: &str) -> String {
    match source {
        FilamentSource::System => format!("System · {name}"),
        FilamentSource::User => format!("User · {name}"),
        FilamentSource::Studio => format!("Studio · {name}"),
        FilamentSource::Catalog => format!("Catalog · {name}"),
        FilamentSource::Inventory => format!("Inventory · {name}"),
    }
}

pub(crate) fn parse_filament_pick(label: &str) -> Option<(FilamentSource, String)> {
    if let Some(rest) = label.strip_prefix("Inventory · ") {
        let id = rest.split(" · ").next().unwrap_or(rest).to_string();
        return Some((FilamentSource::Inventory, id));
    }
    if let Some(rest) = label.strip_prefix("Catalog · ") {
        let id = rest.split(" · ").next().unwrap_or(rest).to_string();
        return Some((FilamentSource::Catalog, id));
    }
    if let Some(name) = label.strip_prefix("System · ") {
        return Some((FilamentSource::System, name.to_string()));
    }
    if let Some(name) = label.strip_prefix("User · ") {
        return Some((FilamentSource::User, name.to_string()));
    }
    if let Some(name) = label.strip_prefix("Studio · ") {
        return Some((FilamentSource::Studio, name.to_string()));
    }
    None
}

pub(crate) fn next_palette_colour(current: &str) -> String {
    let hex = slot_colour_hex(current);
    let idx = PALETTE.iter().position(|c| *c == hex.as_str()).unwrap_or(0);
    PALETTE[(idx + 1) % PALETTE.len()].to_string()
}

fn colour_swatch(hex: &str) -> Element<'static, Message> {
    let tok = theme::tokens();
    let (r, g, b) = parse_rgb(hex);
    container(text(" ").size(10))
        .width(22)
        .height(18)
        .style(move |_| container::Style {
            background: Some(Background::Color(Color::from_rgb8(r, g, b))),
            border: Border {
                color: tok.card_border,
                width: 1.0,
                radius: 3.0.into(),
            },
            ..container::Style::default()
        })
        .into()
}
