//! Native Filament Manager v2: Spoolman-style local inventory + SpoolmanDB catalog
//! paired with Bambu Cloud Filament Manager v2 (`/v1/design-user-service/my/filament/v2*`).

use iced::widget::{
    button, checkbox, column, container, progress_bar, row, scrollable, text, text_input, Space,
};
use iced::{Alignment, Background, Border, Element, Fill};

use elysian_protocol::{remain_percent, remaining_weight, FilamentSpool, Inventory, InventorySpool};

use crate::monitor::{format_ams_slot_name, parse_tray_color};
use crate::theme;
use crate::Message;

/// Merge synced Bambu Cloud Filament v2 spools into the local Spoolman-style [`Inventory`]
/// without duplicating existing spools, populating unified AMS slot locations (`A1`–`D4` / `Shelf`).
pub fn merge_cloud_spools_into_inventory(
    inv: &mut Inventory,
    cloud_spools: &[FilamentSpool],
) -> usize {
    let mut merged = 0usize;
    for cs in cloud_spools {
        let mut flat = cs.clone();
        flat.cloud_synced = true;
        let id = inv.upsert_flat(&flat);
        if let Some(sp) = inv.spool_mut(&id) {
            sp.location = if cs.in_printer && cs.ams_id >= 0 && cs.slot_id >= 0 {
                format_ams_slot_name(cs.ams_id as u8, cs.slot_id as u8)
            } else if sp.location.is_empty() {
                "Shelf".into()
            } else {
                sp.location.clone()
            };
        }
        merged += 1;
    }
    merged
}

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

fn card<'a>(title: &'a str, body: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(column![text(title).size(theme::TITLE_SIZE), body.into()].spacing(8))
        .padding(12)
        .width(Fill)
        .style(|_| theme::card())
        .into()
}

impl crate::App {
    pub(crate) fn inventory_page(&self) -> Element<'_, Message> {
        let q = self.spool_search.to_ascii_lowercase();
        let filtered: Vec<(usize, &InventorySpool)> = self
            .inventory
            .spools
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                if s.archived && !self.show_archived {
                    return false;
                }
                if q.is_empty() {
                    return true;
                }
                let flat = self.inventory.flatten(s);
                flat.label().to_ascii_lowercase().contains(&q)
                    || s.location.to_ascii_lowercase().contains(&q)
                    || s.id.to_ascii_lowercase().contains(&q)
            })
            .collect();
        let catalog_hits = self.catalog.search(&self.catalog_query, 12);

        let mut spool_rows = column![].spacing(6);
        if filtered.is_empty() {
            spool_rows = spool_rows.push(
                text("No local spools match the current filter.")
                    .size(12)
                    .color(theme::TEXT_MUTED),
            );
        }
        for (i, spool) in filtered {
            let filament = self.inventory.filament(&spool.filament_id);
            let pct = remain_percent(spool, filament);
            let remain = remaining_weight(spool, filament);
            let name = filament.map(|f| f.name.as_str()).unwrap_or("spool");
            let vendor = filament
                .and_then(|f| self.inventory.vendor(&f.vendor_id))
                .map(|v| v.name.as_str())
                .unwrap_or("—");
            let flat = self.inventory.flatten(spool);
            let swatch_color = parse_tray_color(&flat.color_code);
            let selected = self.selected_spool == Some(i);
            let arch = if spool.archived { " [arch]" } else { "" };
            let loc = if !spool.location.is_empty() {
                spool.location.clone()
            } else if spool.ams_id >= 0 && spool.slot_id >= 0 {
                format_ams_slot_name(spool.ams_id as u8, spool.slot_id as u8)
            } else {
                "Shelf".to_string()
            };
            let cloud_tag = if spool.cloud_synced { " · Cloud" } else { "" };
            let border_color = if selected {
                theme::PREPARE
            } else {
                theme::CARD_BORDER
            };
            spool_rows = spool_rows.push(
                button(
                    container(
                        row![
                            container(Space::new().width(16).height(26)).style(move |_| {
                                container::Style {
                                    background: Some(Background::Color(swatch_color)),
                                    border: Border {
                                        color: border_color,
                                        width: if selected { 2.0 } else { 1.0 },
                                        radius: 3.0.into(),
                                    },
                                    ..container::Style::default()
                                }
                            }),
                            column![
                                text(format!("{vendor} {name}{arch}")).size(12),
                                text(format!("{remain:.0}g ({pct}%) · {loc}{cloud_tag}"))
                                    .size(10)
                                    .color(theme::TEXT_MUTED),
                                progress_bar(0.0..=100.0, f32::from(pct.clamp(0, 100) as u8))
                                    .girth(4),
                            ]
                            .spacing(2)
                            .width(Fill),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                    )
                    .padding(6)
                    .width(Fill)
                    .style(move |_| {
                        let p = theme::tokens();
                        container::Style {
                            background: Some(Background::Color(p.inactive)),
                            border: Border {
                                color: if selected { p.prepare } else { p.card_border },
                                width: if selected { 1.5 } else { 1.0 },
                                radius: 4.0.into(),
                            },
                            ..container::Style::default()
                        }
                    }),
                )
                .padding(0)
                .style(|_, s| theme::dropdown_item(s))
                .on_press(Message::InventorySelect(i)),
            );
        }

        let mut catalog_col = column![
            field(
                "vendor / material / color",
                &self.catalog_query,
                Message::CatalogQuery
            ),
        ]
        .spacing(4);
        for sku in catalog_hits {
            let id = sku.external_id.clone();
            catalog_col = catalog_col.push(
                quiet_btn(
                    text(format!(
                        "+ {} {} · {}",
                        sku.manufacturer, sku.name, sku.material
                    ))
                    .size(11),
                )
                .on_press(Message::CatalogAdd(id)),
            );
        }

        let local_card = card(
            "Local Spool Inventory (Spoolman-style)",
            column![
                row![
                    field("search spools", &self.spool_search, Message::InventorySearch),
                    checkbox(self.show_archived)
                        .label("Archived")
                        .on_toggle(Message::ShowArchived)
                        .style(theme::tick),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
                row![
                    quiet_btn("New").on_press(Message::InventoryNew),
                    quiet_btn("Save").on_press(Message::InventorySave),
                    quiet_btn("Delete").on_press(Message::InventoryDelete),
                    quiet_btn("Pull Cloud").on_press(Message::InventoryPull),
                    quiet_btn("Push Cloud").on_press(Message::InventoryPush),
                    quiet_btn("Bind to Slot").on_press(Message::BindSpoolToSlot),
                ]
                .spacing(6)
                .wrap(),
                spool_rows,
            ]
            .spacing(8),
        );

        let left_col = column![
            local_card,
            card("Edit Selected Spool", self.inventory_editor()),
            card("Add from SpoolmanDB Catalog", catalog_col),
        ]
        .spacing(10)
        .width(Fill);

        let right_col = column![self
            .device_ext
            .view_filament_v2_cloud_card(&self.ams)
            .map(Message::DeviceExt)]
        .spacing(10)
        .width(Fill);

        scrollable(
            column![
                text("Filament Manager v2").size(18),
                text("Local Spoolman inventory + SpoolmanDB catalog + Bambu Cloud Filament v2 (tray_uuid RFID & AMS slot sync).")
                    .size(12)
                    .color(theme::TEXT_MUTED),
                row![left_col, right_col].spacing(14).width(Fill),
            ]
            .spacing(10)
            .padding(16)
            .width(Fill),
        )
        .height(Fill)
        .style(theme::scroll)
        .into()
    }

    fn inventory_editor(&self) -> Element<'_, Message> {
        let s = &self.draft_spool;
        column![
            row![
                field("brand", &s.brand, Message::SpoolBrand),
                field("material", &s.material_type, Message::SpoolMaterial),
            ]
            .spacing(6),
            row![
                field("series / name", &s.series, Message::SpoolSeries),
                field("color #RRGGBB", &s.color_code, Message::SpoolColor),
            ]
            .spacing(6),
            row![
                field(
                    "setting_id / filament_id",
                    &s.filament_id,
                    Message::SpoolFilamentId
                ),
                field(
                    "location (e.g. A1, B3, Shelf)",
                    &self.draft_location,
                    Message::SpoolLocation
                ),
            ]
            .spacing(6),
            field("note", &s.note, Message::SpoolNote),
            row![
                checkbox(self.draft_archived)
                    .label("Archived")
                    .on_toggle(Message::SpoolArchived)
                    .style(theme::tick),
                Space::new().width(Fill),
                text(format!(
                    "remain {}% · {:.0}g / {:.0}g · cloud {}",
                    s.remain_percent,
                    s.net_weight,
                    s.initial_weight,
                    if s.cloud_synced { "synced" } else { "local" }
                ))
                .size(11)
                .color(theme::TEXT_MUTED),
            ]
            .align_y(Alignment::Center),
            row![
                field("use grams", &self.draft_use, Message::SpoolUseGrams),
                quiet_btn("Use").on_press(Message::ApplySpoolUse),
                field(
                    "measure gross g",
                    &self.draft_measure,
                    Message::SpoolMeasureGross
                ),
                quiet_btn("Measure").on_press(Message::ApplySpoolMeasure),
            ]
            .spacing(6),
        ]
        .spacing(6)
        .into()
    }
}
