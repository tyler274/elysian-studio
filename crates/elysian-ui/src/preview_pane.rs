//! Rich Preview Tab UI: Color Schemes, Dynamic Legend, Feature Visibility Toggles,
//! Layer Range & Move Playback, and Slice Summary Card (including H2C L/R breakdown).

use std::time::Duration;

use elysian_config::SliceSettings;
use elysian_gcode::{process_gcode_moves, MoveRole, ProcessedToolpath};
use elysian_gpu::{
    ColorLegend, ColorScheme, ExternalSummaryOverrides, ExtrusionRole, FilamentMeta,
    FilamentUsage as PreviewFilamentUsage, NozzleStats, PreviewVisibility, ProcessedToolpathInput,
    SliceSummary, ToolpathBuffer, ToolpathMove, ViewportScene,
};
use iced::widget::{
    button, checkbox, column, container, pick_list, row, scrollable, slider, text, tooltip, Space,
};
use iced::{Alignment, Background, Border, Color, Element, Fill};

use crate::{format_eta, theme, SIDEBAR_WIDTH};

/// Display wrapper around `ColorScheme` for iced `pick_list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorSchemeOption(pub ColorScheme);

impl ColorSchemeOption {
    pub const ALL: &'static [Self] = &[
        Self(ColorScheme::LineType),
        Self(ColorScheme::Speed),
        Self(ColorScheme::Flow),
        Self(ColorScheme::LayerTime),
        Self(ColorScheme::FanSpeed),
        Self(ColorScheme::Filament),
        Self(ColorScheme::Tool),
    ];
}

impl std::fmt::Display for ColorSchemeOption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.label())
    }
}

#[derive(Debug, Clone)]
pub enum PreviewMsg {
    SetColorScheme(ColorScheme),
    ToggleRole(ExtrusionRole),
    SetAllExtrusions(bool),
    ToggleTravel(bool),
    ToggleMarkers(bool),
    SetMinLayer(u32),
    SetMaxLayer(u32),
    StepLayer(i32),
    SetMoveInLayer(u32),
    StepMove(i32),
    TogglePlayback,
    CyclePlaybackSpeed,
    PlaybackTick,
    SetRealistic(bool),
    SetVolumetricTubes(bool),
}

#[derive(Debug, Clone)]
pub struct PreviewPaneState {
    pub color_scheme: ColorScheme,
    pub visibility: PreviewVisibility,
    pub playing: bool,
    pub playback_speed: u32,
    pub volumetric_tubes: bool,
    /// Raw G-code lines of the active sliced plate for the G-code Line Viewer.
    gcode_lines: Vec<String>,
    /// Maps global motion-move index -> 0-based line index in `gcode_lines`.
    move_to_gcode_line: Vec<usize>,
}

impl Default for PreviewPaneState {
    fn default() -> Self {
        Self {
            color_scheme: ColorScheme::LineType,
            visibility: PreviewVisibility::default(),
            playing: false,
            playback_speed: 4,
            volumetric_tubes: true,
            gcode_lines: Vec::new(),
            move_to_gcode_line: Vec::new(),
        }
    }
}

impl PreviewPaneState {
    /// Index sliced G-code lines so the G-code Line Viewer stays synced with
    /// the Preview horizontal playback slider.
    pub fn set_gcode_source(&mut self, gcode: &str) {
        self.gcode_lines.clear();
        self.move_to_gcode_line.clear();
        for (idx, line) in gcode.lines().enumerate() {
            self.gcode_lines.push(line.to_string());
            if is_gcode_motion_line(line) {
                self.move_to_gcode_line.push(idx);
            }
        }
    }

    /// Return `(active_1based_line, rows)` with ±`radius` surrounding G-code lines
    /// for the current Preview layer & horizontal move slider position.
    pub fn active_gcode_window(
        &self,
        scene: &ViewportScene,
        radius: usize,
    ) -> Option<(usize, Vec<(usize, &str, bool)>)> {
        if self.gcode_lines.is_empty() || self.move_to_gcode_line.is_empty() {
            return None;
        }
        let layer_idx = scene.preview_layer as usize;
        let layer_start = if layer_idx == 0 {
            0
        } else {
            scene
                .toolpaths
                .layer_move_ends
                .get(layer_idx - 1)
                .copied()
                .unwrap_or(0)
        };
        let moves_in_layer = scene.toolpaths.moves_in_layer(layer_idx);
        let cur_in_layer = scene
            .preview_max_move_in_layer
            .map(|m| m as usize)
            .unwrap_or(moves_in_layer)
            .min(moves_in_layer);
        let global_move = layer_start
            .saturating_add(cur_in_layer.saturating_sub(1))
            .min(self.move_to_gcode_line.len() - 1);
        let center_line = self.move_to_gcode_line[global_move];
        let lo = center_line.saturating_sub(radius);
        let hi = (center_line + radius + 1).min(self.gcode_lines.len());
        let rows = (lo..hi)
            .map(|i| (i + 1, self.gcode_lines[i].as_str(), i == center_line))
            .collect();
        Some((center_line + 1, rows))
    }

    pub fn apply_to_scene(&self, scene: &mut ViewportScene) {
        scene.set_preview_color_scheme(self.color_scheme);
        scene.set_preview_visibility(self.visibility);
        scene.volumetric_tubes = self.volumetric_tubes;
        scene.show_toolhead = true;
    }

    pub fn update(&mut self, msg: PreviewMsg, scene: &mut ViewportScene) {
        let last_layer = scene.toolpaths.layer_zs.len().saturating_sub(1) as u32;
        match msg {
            PreviewMsg::SetColorScheme(scheme) => {
                self.color_scheme = scheme;
                scene.set_preview_color_scheme(scheme);
            }
            PreviewMsg::ToggleRole(role) => {
                self.visibility.toggle(role);
                self.apply_to_scene(scene);
            }
            PreviewMsg::SetAllExtrusions(show) => {
                for &role in ExtrusionRole::EXTRUSION_ROLES {
                    self.visibility.set_visible(role, show);
                }
                self.apply_to_scene(scene);
            }
            PreviewMsg::ToggleTravel(show) => {
                self.visibility.set_show_travel(show);
                self.apply_to_scene(scene);
            }
            PreviewMsg::ToggleMarkers(show) => {
                self.visibility.set_show_retractions(show);
                self.visibility.set_show_unretractions(show);
                self.visibility.set_show_wipes(show);
                self.visibility.set_show_seams(show);
                self.apply_to_scene(scene);
            }
            PreviewMsg::SetMinLayer(min_l) => {
                let min_l = min_l.min(last_layer);
                let max_l = scene.preview_layer.max(min_l).min(last_layer);
                scene.set_preview_layer_range(min_l, max_l);
            }
            PreviewMsg::SetMaxLayer(max_l) => {
                let max_l = max_l.min(last_layer);
                let min_l = scene.preview_min_layer.min(max_l);
                scene.set_preview_layer_range(min_l, max_l);
            }
            PreviewMsg::StepLayer(delta) => {
                let cur = scene.preview_layer as i64;
                let next = (cur + i64::from(delta)).clamp(0, i64::from(last_layer)) as u32;
                let min_l = scene.preview_min_layer.min(next);
                scene.set_preview_layer_range(min_l, next);
            }
            PreviewMsg::SetMoveInLayer(mv) => {
                let total = scene
                    .toolpaths
                    .moves_in_layer(scene.preview_layer as usize) as u32;
                if total == 0 || mv >= total {
                    scene.set_preview_move_in_layer(None);
                } else {
                    scene.set_preview_move_in_layer(Some(mv));
                }
            }
            PreviewMsg::StepMove(delta) => {
                let total = scene
                    .toolpaths
                    .moves_in_layer(scene.preview_layer as usize) as u32;
                if total == 0 {
                    return;
                }
                let cur = scene.preview_max_move_in_layer.unwrap_or(total) as i64;
                let next = (cur + i64::from(delta)).clamp(0, i64::from(total)) as u32;
                if next >= total {
                    scene.set_preview_move_in_layer(None);
                } else {
                    scene.set_preview_move_in_layer(Some(next));
                }
            }
            PreviewMsg::TogglePlayback => {
                self.playing = !self.playing;
                if self.playing && scene.preview_max_move_in_layer.is_none() {
                    scene.set_preview_move_in_layer(Some(0));
                }
            }
            PreviewMsg::CyclePlaybackSpeed => {
                self.playback_speed = match self.playback_speed {
                    1 => 4,
                    4 => 16,
                    16 => 64,
                    _ => 1,
                };
            }
            PreviewMsg::PlaybackTick => {
                if !self.playing {
                    return;
                }
                let total = scene
                    .toolpaths
                    .moves_in_layer(scene.preview_layer as usize) as u32;
                if total == 0 {
                    self.playing = false;
                    return;
                }
                let cur = scene.preview_max_move_in_layer.unwrap_or(0);
                let next = cur.saturating_add(self.playback_speed);
                if next >= total {
                    if scene.preview_layer < last_layer {
                        let next_layer = scene.preview_layer + 1;
                        let min_l = scene.preview_min_layer.min(next_layer);
                        scene.set_preview_layer_range(min_l, next_layer);
                        scene.set_preview_move_in_layer(Some(0));
                    } else {
                        scene.set_preview_move_in_layer(None);
                        self.playing = false;
                    }
                } else {
                    scene.set_preview_move_in_layer(Some(next));
                }
            }
            PreviewMsg::SetRealistic(v) => {
                self.volumetric_tubes = v;
                scene.volumetric_tubes = v;
                scene.realistic = v;
            }
            PreviewMsg::SetVolumetricTubes(v) => {
                self.volumetric_tubes = v;
                scene.volumetric_tubes = v;
            }
        }
    }

    /// Right-hand 300px rich Preview sidebar (Color Scheme, Legend, Feature Toggles,
    /// Layer Range, G-code Line Viewer, and Slice Summary Card).
    pub fn view_sidebar<'a>(&'a self, scene: &'a ViewportScene) -> Element<'a, PreviewMsg> {
        let tok = theme::tokens();
        let summary = scene.preview_summary();
        let legend = scene.preview_legend();
        let total_layers = scene.toolpaths.layer_zs.len();
        let max_idx = total_layers.saturating_sub(1) as u32;
        let preview_z = {
            let z = scene.preview_z();
            if z.is_finite() && z.abs() < 1.0e5 {
                z
            } else {
                0.0
            }
        };

        // 1. Color Scheme & Legend card
        let scheme_picker = pick_list(
            ColorSchemeOption::ALL,
            Some(ColorSchemeOption(self.color_scheme)),
            |opt| PreviewMsg::SetColorScheme(opt.0),
        )
        .width(Fill)
        .style(theme::choice)
        .menu_style(theme::menu);

        let legend_card = container(
            column![
                row![
                    text("Color Scheme").size(12).color(tok.text),
                    Space::new().width(Fill),
                    text(self.color_scheme.unit())
                        .size(11)
                        .color(tok.text_muted),
                ]
                .align_y(Alignment::Center),
                scheme_picker,
                self.view_legend(legend),
            ]
            .spacing(8),
        )
        .padding(10)
        .width(Fill)
        .style(|_| theme::card());

        // 2. Feature Visibility toggles card
        let visibility_card = self.view_visibility_card();

        // 3. Layer Range & Shading card
        let layer_card = container(
            column![
                row![
                    text("Layer Range").size(12).color(tok.text),
                    Space::new().width(Fill),
                    text(format!(
                        "L{}-{} / {}  ({:.2}mm)",
                        scene.preview_min_layer + 1,
                        scene.preview_layer + 1,
                        total_layers.max(1),
                        preview_z
                    ))
                    .size(11)
                    .color(tok.preview),
                ]
                .align_y(Alignment::Center),
                row![
                    text("Top").size(11).color(tok.text_muted).width(30),
                    preview_tip(
                        button(text("−").size(11))
                            .padding([1, 6])
                            .style(|_, s| theme::quiet(s))
                            .on_press(PreviewMsg::StepLayer(-1))
                            .into(),
                        "Previous layer (Down arrow)",
                    ),
                    slider(
                        0.0..=f64::from(max_idx.max(1)),
                        f64::from(scene.preview_layer),
                        |v| PreviewMsg::SetMaxLayer(v.round() as u32),
                    )
                    .step(1.0)
                    .style(theme::range),
                    preview_tip(
                        button(text("+").size(11))
                            .padding([1, 6])
                            .style(|_, s| theme::quiet(s))
                            .on_press(PreviewMsg::StepLayer(1))
                            .into(),
                        "Next layer (Up arrow)",
                    ),
                ]
                .spacing(4)
                .align_y(Alignment::Center),
                row![
                    text("Min").size(11).color(tok.text_muted).width(30),
                    slider(
                        0.0..=f64::from(max_idx.max(1)),
                        f64::from(scene.preview_min_layer),
                        |v| PreviewMsg::SetMinLayer(v.round() as u32),
                    )
                    .step(1.0)
                    .style(theme::range),
                ]
                .spacing(4)
                .align_y(Alignment::Center),
                checkbox(self.volumetric_tubes)
                    .label("Volumetric 3D extrusion tubes")
                    .on_toggle(PreviewMsg::SetVolumetricTubes)
                    .style(theme::tick),
            ]
            .spacing(6),
        )
        .padding(10)
        .width(Fill)
        .style(|_| theme::card());

        // 4. Current Move G-code Line Viewer card
        let gcode_card = self.view_gcode_card(scene);

        // 5. Slice Summary Card
        let summary_card = self.view_summary_card(summary);

        scrollable(
            column![
                summary_card,
                legend_card,
                layer_card,
                gcode_card,
                visibility_card
            ]
            .spacing(8)
            .padding(theme::SIDEBAR_PAD)
            .width(SIDEBAR_WIDTH),
        )
        .style(theme::scroll)
        .height(Fill)
        .into()
    }

    fn view_gcode_card<'a>(&'a self, scene: &'a ViewportScene) -> Element<'a, PreviewMsg> {
        let tok = theme::tokens();
        let mut col = column![].spacing(3);
        if let Some((active_no, rows)) = self.active_gcode_window(scene, 3) {
            col = col.push(
                row![
                    text("G-code Line Viewer").size(12).color(tok.text),
                    Space::new().width(Fill),
                    text(format!("Line {active_no}")).size(10).color(tok.preview),
                ]
                .align_y(Alignment::Center),
            );
            for (line_no, line, is_active) in rows {
                let clipped = truncate_gcode_line(line, 34);
                let line_color = if is_active { tok.text } else { tok.text_muted };
                let row_el = row![
                    text(format!("{line_no:>5}"))
                        .size(10)
                        .color(if is_active { tok.preview } else { tok.text_muted }),
                    text(clipped).size(10).color(line_color),
                ]
                .spacing(6)
                .align_y(Alignment::Center);
                if is_active {
                    col = col.push(
                        container(row_el)
                            .padding([2, 4])
                            .width(Fill)
                            .style(|_| theme::chip()),
                    );
                } else {
                    col = col.push(container(row_el).padding([1, 4]).width(Fill));
                }
            }
        } else {
            col = col.push(text("G-code Line Viewer").size(12).color(tok.text));
            col = col.push(
                text("Slice plate to inspect G-code moves.")
                    .size(10)
                    .color(tok.text_muted),
            );
        }
        container(col)
            .padding(10)
            .width(Fill)
            .style(|_| theme::card())
            .into()
    }

    /// Compact horizontal single-layer move playback bar rendered at the bottom of the Preview viewport.
    pub fn view_playback_bar<'a>(&'a self, scene: &'a ViewportScene) -> Element<'a, PreviewMsg> {
        let tok = theme::tokens();
        let layer_idx = scene.preview_layer as usize;
        let moves_in_layer = scene.toolpaths.moves_in_layer(layer_idx) as u32;
        let cur_move = scene
            .preview_max_move_in_layer
            .unwrap_or(moves_in_layer)
            .min(moves_in_layer);
        let play_icon = if self.playing { "⏸" } else { "▶" };
        let active_cmd = self
            .active_gcode_window(scene, 0)
            .and_then(|(ln, rows)| {
                rows.into_iter()
                    .next()
                    .map(|(_, s, _)| format!("L{ln}: {}", truncate_gcode_line(s.trim(), 28)))
            })
            .unwrap_or_default();

        let mut bar_row = row![
            preview_tip(
                button(text(play_icon).size(12).color(Color::WHITE))
                    .padding([3, 9])
                    .style(move |_, s| theme::notebook_tab(true, tok.preview, s))
                    .on_press(PreviewMsg::TogglePlayback)
                    .into(),
                if self.playing { "Pause playback" } else { "Play layer moves" },
            ),
            preview_tip(
                button(text("‹").size(12))
                    .padding([3, 7])
                    .style(|_, s| theme::quiet(s))
                    .on_press(PreviewMsg::StepMove(-1))
                    .into(),
                "Previous move",
            ),
            slider(
                0.0..=f64::from(moves_in_layer.max(1)),
                f64::from(cur_move),
                |v| PreviewMsg::SetMoveInLayer(v.round() as u32),
            )
            .step(1.0)
            .style(theme::range),
            preview_tip(
                button(text("›").size(12))
                    .padding([3, 7])
                    .style(|_, s| theme::quiet(s))
                    .on_press(PreviewMsg::StepMove(1))
                    .into(),
                "Next move",
            ),
            preview_tip(
                button(
                    text(format!("{}×", self.playback_speed))
                        .size(11)
                        .color(tok.text),
                )
                .padding([3, 7])
                .style(|_, s| theme::quiet(s))
                .on_press(PreviewMsg::CyclePlaybackSpeed)
                .into(),
                "Cycle playback speed (1× / 4× / 16× / 64×)",
            ),
            text(format!("Move {cur_move}/{moves_in_layer}"))
                .size(11)
                .color(tok.text_muted),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        if !active_cmd.is_empty() {
            bar_row = bar_row.push(
                container(text(active_cmd).size(10).color(tok.preview))
                    .padding([2, 6])
                    .style(|_| theme::chip()),
            );
        }

        container(bar_row)
            .padding([6, 10])
            .width(Fill)
            .style(|_| theme::floating_bar())
            .into()
    }

    fn view_legend<'a>(&'a self, legend: ColorLegend) -> Element<'a, PreviewMsg> {
        let tok = theme::tokens();
        match legend {
            ColorLegend::Continuous {
                min,
                max,
                unit,
                stops,
                ..
            } => {
                let mut bar = row![].spacing(0).height(12).width(Fill);
                if stops.is_empty() {
                    bar = bar.push(
                        container(Space::new())
                            .width(Fill)
                            .height(12)
                            .style(move |_| container::Style {
                                background: Some(Background::Color(tok.preview)),
                                ..container::Style::default()
                            }),
                    );
                } else {
                    for stop in stops {
                        let c = Color::from_rgb(stop.color[0], stop.color[1], stop.color[2]);
                        bar = bar.push(
                            container(Space::new())
                                .width(Fill)
                                .height(12)
                                .style(move |_| container::Style {
                                    background: Some(Background::Color(c)),
                                    ..container::Style::default()
                                }),
                        );
                    }
                }
                let mid = (min + max) * 0.5;
                column![
                    container(bar).style(move |_| container::Style {
                        border: Border {
                            color: tok.card_border,
                            width: 1.0,
                            radius: 3.0.into(),
                        },
                        ..container::Style::default()
                    }),
                    row![
                        text(format!("{min:.1} {unit}"))
                            .size(10)
                            .color(tok.text_muted),
                        Space::new().width(Fill),
                        text(format!("{mid:.1}")).size(10).color(tok.text_muted),
                        Space::new().width(Fill),
                        text(format!("{max:.1} {unit}"))
                            .size(10)
                            .color(tok.text_muted),
                    ],
                ]
                .spacing(4)
                .into()
            }
            ColorLegend::Discrete { entries, .. } => {
                if entries.is_empty() {
                    return text("Slice plate to populate legend.")
                        .size(11)
                        .color(tok.text_muted)
                        .into();
                }
                let mut col = column![].spacing(3);
                for entry in entries {
                    let c = Color::from_rgb(entry.color[0], entry.color[1], entry.color[2]);
                    let swatch = container(Space::new())
                        .width(10)
                        .height(10)
                        .style(move |_| container::Style {
                            background: Some(Background::Color(c)),
                            border: Border {
                                radius: 2.0.into(),
                                ..Border::default()
                            },
                            ..container::Style::default()
                        });
                    let row_content = row![
                        swatch,
                        text(entry.label).size(11).color(tok.text),
                        Space::new().width(Fill),
                        text(entry.detail).size(10).color(tok.text_muted),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center);

                    if let Some(role) = entry.role {
                        let visible = self.visibility.is_visible(role);
                        col = col.push(
                            button(row_content)
                                .padding([2, 4])
                                .width(Fill)
                                .style(move |_, s| {
                                    let mut st = theme::dropdown_item(s);
                                    if !visible {
                                        st.text_color = tok.text_muted;
                                    }
                                    st
                                })
                                .on_press(PreviewMsg::ToggleRole(role)),
                        );
                    } else {
                        col = col.push(container(row_content).padding([2, 4]).width(Fill));
                    }
                }
                col.into()
            }
        }
    }

    fn view_visibility_card(&self) -> Element<'_, PreviewMsg> {
        let tok = theme::tokens();
        const TOGGLE_ROLES: &[(&str, ExtrusionRole)] = &[
            ("Outer Wall", ExtrusionRole::OuterWall),
            ("Inner Wall", ExtrusionRole::InnerWall),
            ("Overhang Wall", ExtrusionRole::OverhangWall),
            ("Floating Shell", ExtrusionRole::FloatingVerticalShell),
            ("Sparse Infill", ExtrusionRole::SparseInfill),
            ("Solid Infill", ExtrusionRole::SolidInfill),
            ("Top Surface", ExtrusionRole::TopSurface),
            ("Bottom Surf", ExtrusionRole::BottomSurface),
            ("Bridge", ExtrusionRole::Bridge),
            ("Gap Infill", ExtrusionRole::GapInfill),
            ("Support", ExtrusionRole::Support),
            ("Support Iface", ExtrusionRole::SupportInterface),
            ("Support Iron", ExtrusionRole::SupportIroning),
            ("Brim", ExtrusionRole::Brim),
            ("Skirt", ExtrusionRole::Skirt),
            ("Prime Tower", ExtrusionRole::PrimeTower),
            ("Ironing", ExtrusionRole::Ironing),
            ("Flush", ExtrusionRole::Flush),
            ("Travel", ExtrusionRole::Travel),
            ("Retract", ExtrusionRole::Retract),
            ("Unretract", ExtrusionRole::Unretract),
            ("Wipe", ExtrusionRole::Wipe),
            ("Seam", ExtrusionRole::Seam),
        ];

        let mut grid = column![].spacing(4);
        for pair in TOGGLE_ROLES.chunks(2) {
            let mut r = row![].spacing(4).width(Fill);
            for &(label, role) in pair {
                let on = self.visibility.is_visible(role);
                let rgb = role.line_type_color();
                let dot_color = if on {
                    Color::from_rgb(rgb[0], rgb[1], rgb[2])
                } else {
                    tok.card_border
                };
                let dot = container(Space::new())
                    .width(8)
                    .height(8)
                    .style(move |_| container::Style {
                        background: Some(Background::Color(dot_color)),
                        border: Border {
                            radius: 4.0.into(),
                            ..Border::default()
                        },
                        ..container::Style::default()
                    });
                let txt_color = if on { tok.text } else { tok.text_muted };
                let chip = button(
                    row![dot, text(label).size(10).color(txt_color)]
                        .spacing(5)
                        .align_y(Alignment::Center),
                )
                .padding([3, 6])
                .width(Fill)
                .style(move |_, status| {
                    let mut st = theme::quiet(status);
                    if !on {
                        st.background = Some(Background::Color(tok.header));
                    }
                    st
                })
                .on_press(PreviewMsg::ToggleRole(role));
                r = r.push(chip);
            }
            if pair.len() == 1 {
                r = r.push(Space::new().width(Fill));
            }
            grid = grid.push(r);
        }

        let travel_on = self.visibility.is_visible(ExtrusionRole::Travel);
        let markers_on = self.visibility.is_visible(ExtrusionRole::Retract)
            || self.visibility.is_visible(ExtrusionRole::Unretract)
            || self.visibility.is_visible(ExtrusionRole::Wipe)
            || self.visibility.is_visible(ExtrusionRole::Seam);

        container(
            column![
                row![
                    text("Feature Filters").size(12).color(tok.text),
                    Space::new().width(Fill),
                    button(text("All").size(10))
                        .padding([2, 6])
                        .style(|_, s| theme::quiet(s))
                        .on_press(PreviewMsg::SetAllExtrusions(true)),
                    button(text(if travel_on { "Travel ✓" } else { "Travel" }).size(10))
                        .padding([2, 6])
                        .style(|_, s| theme::quiet(s))
                        .on_press(PreviewMsg::ToggleTravel(!travel_on)),
                    button(text(if markers_on { "Marks ✓" } else { "Marks" }).size(10))
                        .padding([2, 6])
                        .style(|_, s| theme::quiet(s))
                        .on_press(PreviewMsg::ToggleMarkers(!markers_on)),
                ]
                .spacing(4)
                .align_y(Alignment::Center),
                grid,
            ]
            .spacing(6),
        )
        .padding(10)
        .width(Fill)
        .style(|_| theme::card())
        .into()
    }

    fn view_summary_card<'a>(&'a self, summary: &'a SliceSummary) -> Element<'a, PreviewMsg> {
        let tok = theme::tokens();
        let time_str = if summary.total_time_s > 0.0 {
            format_eta(summary.total_time_s)
        } else {
            "—".into()
        };
        let mut body = column![
            row![
                text("Slice Summary").size(12).color(tok.text),
                Space::new().width(Fill),
                container(text(time_str).size(12).color(Color::WHITE))
                    .padding([2, 8])
                    .style(move |_| container::Style {
                        background: Some(Background::Color(tok.preview)),
                        border: Border {
                            radius: 4.0.into(),
                            ..Border::default()
                        },
                        ..container::Style::default()
                    }),
            ]
            .align_y(Alignment::Center),
            row![
                metric_pill("Layers", format!("{}", summary.layer_count)),
                metric_pill(
                    "Filament",
                    format!("{:.1}g", summary.total_filament_g),
                ),
                metric_pill("Cost", format!("${:.2}", summary.total_cost)),
            ]
            .spacing(4)
            .width(Fill),
            row![
                text(format!(
                    "Length {:.2} m · {:.1} cm³",
                    summary.total_filament_mm / 1000.0,
                    summary.total_filament_cm3
                ))
                .size(10)
                .color(tok.text_muted),
                Space::new().width(Fill),
                text(format!("{} moves", summary.total_moves))
                    .size(10)
                    .color(tok.text_muted),
            ],
        ]
        .spacing(6);

        // Flush & Prime Tower waste
        if summary.total_waste_g > 0.001 || summary.toolchange_count > 0 {
            body = body.push(
                container(
                    row![
                        text(format!(
                            "Waste {:.1}g (Flush {:.1}g · Tower {:.1}g)",
                            summary.total_waste_g,
                            summary.flush_waste_g,
                            summary.prime_tower_waste_g
                        ))
                        .size(10)
                        .color(tok.warn),
                        Space::new().width(Fill),
                        text(format!("{} swaps", summary.toolchange_count))
                            .size(10)
                            .color(tok.text),
                    ]
                    .align_y(Alignment::Center),
                )
                .padding([4, 6])
                .width(Fill)
                .style(|_| theme::chip()),
            );
        }

        // H2C L/R Dual-Nozzle breakdown
        if !summary.nozzle_stats.is_empty() {
            let mut n_col = column![
                text("Nozzle Breakdown (H2C L/R)")
                    .size(11)
                    .color(tok.text_muted),
            ]
            .spacing(3);
            for ns in &summary.nozzle_stats {
                let badge_col = if ns.extruder_id == 0 {
                    tok.preview
                } else {
                    tok.warn
                };
                n_col = n_col.push(
                    row![
                        container(text(&ns.label).size(10).color(Color::WHITE))
                            .padding([1, 5])
                            .style(move |_| container::Style {
                                background: Some(Background::Color(badge_col)),
                                border: Border {
                                    radius: 3.0.into(),
                                    ..Border::default()
                                },
                                ..container::Style::default()
                            }),
                        Space::new().width(Fill),
                        text(format!(
                            "{} · {:.1}g",
                            format_eta(ns.time_s),
                            ns.filament_g
                        ))
                        .size(10)
                        .color(tok.text),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                );
            }
            body = body.push(n_col);
        }

        // Per-filament usage rows
        if !summary.filament_usage.is_empty() {
            let mut f_col = column![text("Filament Usage").size(11).color(tok.text_muted)].spacing(3);
            for u in &summary.filament_usage {
                let c = Color::from_rgb(u.color[0], u.color[1], u.color[2]);
                f_col = f_col.push(
                    row![
                        container(Space::new())
                            .width(10)
                            .height(10)
                            .style(move |_| container::Style {
                                background: Some(Background::Color(c)),
                                border: Border {
                                    radius: 2.0.into(),
                                    ..Border::default()
                                },
                                ..container::Style::default()
                            }),
                        text(format!("F{}", u.filament_id + 1))
                            .size(10)
                            .color(tok.text),
                        Space::new().width(Fill),
                        text(format!(
                            "{:.2}m · {:.1}g · ${:.2}",
                            u.length_mm / 1000.0,
                            u.weight_g,
                            u.cost
                        ))
                        .size(10)
                        .color(tok.text_muted),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                );
            }
            body = body.push(f_col);
        }

        // Top feature time percentages
        if !summary.feature_breakdown.is_empty() {
            let mut feat_col = column![text("Time by Feature").size(11).color(tok.text_muted)].spacing(3);
            for feat in summary.feature_breakdown.iter().take(6) {
                let rgb = feat.role.line_type_color();
                let c = Color::from_rgb(rgb[0], rgb[1], rgb[2]);
                feat_col = feat_col.push(
                    row![
                        container(Space::new())
                            .width(8)
                            .height(8)
                            .style(move |_| container::Style {
                                background: Some(Background::Color(c)),
                                border: Border {
                                    radius: 2.0.into(),
                                    ..Border::default()
                                },
                                ..container::Style::default()
                            }),
                        text(feat.role.label()).size(10).color(tok.text),
                        Space::new().width(Fill),
                        text(format!("{} ({:.0}%)", format_eta(feat.time_s), feat.percent))
                            .size(10)
                            .color(tok.text_muted),
                    ]
                    .spacing(5)
                    .align_y(Alignment::Center),
                );
            }
            body = body.push(feat_col);
        }

        container(body)
            .padding(10)
            .width(Fill)
            .style(|_| theme::card())
            .into()
    }
}

fn preview_tip<'a>(inner: Element<'a, PreviewMsg>, tip: &'static str) -> Element<'a, PreviewMsg> {
    let tok = theme::tokens();
    tooltip(
        inner,
        text(tip).size(11).color(tok.text),
        tooltip::Position::Top,
    )
    .gap(5)
    .padding(5)
    .delay(Duration::from_millis(240))
    .style(|_| theme::tooltip_box())
    .into()
}

fn is_gcode_motion_line(line: &str) -> bool {
    let code = line.split(';').next().unwrap_or("").trim();
    if code.len() < 3 {
        return false;
    }
    let bytes = code.as_bytes();
    let is_g = bytes[0] == b'G' || bytes[0] == b'g';
    let is_move = matches!(bytes[1], b'0' | b'1' | b'2' | b'3');
    let sep = bytes[2].is_ascii_whitespace();
    if !(is_g && is_move && sep) {
        return false;
    }
    code[3..].bytes().any(|b| {
        matches!(
            b,
            b'X' | b'x' | b'Y' | b'y' | b'Z' | b'z' | b'E' | b'e'
        )
    })
}

fn truncate_gcode_line(line: &str, max_chars: usize) -> String {
    let trimmed = line.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut s: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

fn metric_pill<'a>(label: &'static str, value: String) -> Element<'a, PreviewMsg> {
    let tok = theme::tokens();
    container(
        column![
            text(label).size(9).color(tok.text_muted),
            text(value).size(12).color(tok.text),
        ]
        .spacing(1),
    )
    .padding([4, 6])
    .width(Fill)
    .style(|_| theme::chip())
    .into()
}

pub fn move_role_to_extrusion_role(role: MoveRole) -> ExtrusionRole {
    match role {
        MoveRole::OuterWall => ExtrusionRole::OuterWall,
        MoveRole::InnerWall => ExtrusionRole::InnerWall,
        MoveRole::OverhangWall => ExtrusionRole::OverhangWall,
        MoveRole::SparseInfill => ExtrusionRole::SparseInfill,
        MoveRole::SolidInfill => ExtrusionRole::SolidInfill,
        MoveRole::FloatingVerticalShell => ExtrusionRole::FloatingVerticalShell,
        MoveRole::TopSurface => ExtrusionRole::TopSurface,
        MoveRole::BottomSurface => ExtrusionRole::BottomSurface,
        MoveRole::Bridge => ExtrusionRole::Bridge,
        MoveRole::GapInfill => ExtrusionRole::GapInfill,
        MoveRole::Support => ExtrusionRole::Support,
        MoveRole::SupportInterface => ExtrusionRole::SupportInterface,
        MoveRole::SupportIroning => ExtrusionRole::SupportIroning,
        MoveRole::Skirt => ExtrusionRole::Skirt,
        MoveRole::Brim => ExtrusionRole::Brim,
        MoveRole::PrimeTower => ExtrusionRole::PrimeTower,
        MoveRole::Ironing => ExtrusionRole::Ironing,
        MoveRole::Travel => ExtrusionRole::Travel,
        MoveRole::Retract => ExtrusionRole::Retract,
        MoveRole::Unretract => ExtrusionRole::Unretract,
        MoveRole::Wipe => ExtrusionRole::Wipe,
        MoveRole::Seam => ExtrusionRole::Seam,
        MoveRole::Custom => ExtrusionRole::Custom,
    }
}

/// Convert `elysian_gcode::ProcessedToolpath` into a GPU-ready `ToolpathBuffer`
/// with full per-move speed/flow/layer-time/fan/filament/tool metadata and authoritative summary.
pub fn toolpath_from_processed(
    processed: &ProcessedToolpath,
    filaments: Vec<FilamentMeta>,
) -> ToolpathBuffer {
    let moves: Vec<ToolpathMove> = processed
        .moves
        .iter()
        .map(|m| {
            ToolpathMove::from_processed(
                m.from,
                m.to,
                move_role_to_extrusion_role(m.role),
                m.speed_mm_s,
                m.volumetric_flow_mm3_s,
                m.layer_index,
                m.layer_z,
                m.layer_time_s,
                m.fan_percent,
                m.extruder_id,
                m.filament_id,
                m.line_width_mm,
                m.layer_height_mm,
                m.e_delta_mm,
                m.time_s,
            )
        })
        .collect();

    let colors: Vec<[f32; 3]> = filaments.iter().map(|f| f.color).collect();

    let filament_usage: Vec<PreviewFilamentUsage> = processed
        .filament_usage
        .iter()
        .map(|u| {
            let color = colors
                .get(u.filament_id as usize)
                .copied()
                .unwrap_or([0.00, 0.68, 0.26]);
            let flush_g = (u.flush_volume_mm3 / 1000.0) * 1.24;
            PreviewFilamentUsage {
                filament_id: u.filament_id,
                extruder_id: u.extruder_id,
                color,
                length_mm: u.length_mm,
                volume_cm3: u.volume_cm3,
                weight_g: u.weight_g,
                cost: u.cost,
                flush_volume_mm3: u.flush_volume_mm3,
                flush_g,
                prime_tower_mm: 0.0,
                prime_tower_g: u.prime_tower_g,
            }
        })
        .collect();

    let nozzle_stats: Vec<NozzleStats> = processed
        .extruder_usage
        .iter()
        .map(|e| NozzleStats {
            extruder_id: e.extruder_id,
            label: match e.extruder_id {
                0 => "Left (T0)".into(),
                1 => "Right (T1)".into(),
                n => format!("T{n}"),
            },
            time_s: e.time_s,
            filament_mm: e.filament_mm,
            filament_g: e.filament_g,
            move_count: e.move_count,
        })
        .collect();

    let feature_times = processed
        .feature_times
        .iter()
        .map(|f| (move_role_to_extrusion_role(f.role), f.time_s, f.fraction))
        .collect();

    let overrides = ExternalSummaryOverrides {
        total_time_s: (processed.summary.time_s > 0.0).then_some(processed.summary.time_s),
        toolchange_count: Some(processed.toolchange_count as u32),
        total_flush_volume_mm3: Some(processed.total_flush_volume_mm3),
        total_cost: (processed.total_cost > 0.0).then_some(processed.total_cost),
        filament_usage,
        nozzle_stats,
        feature_times,
    };

    ToolpathBuffer::from_processed_toolpath(ProcessedToolpathInput {
        moves,
        layer_zs: processed.layer_zs.clone(),
        layer_times_s: processed.layer_times_s.clone(),
        layer_move_ends: processed.layer_move_ends.clone(),
        filaments,
        overrides: Some(overrides),
    })
}

/// Process a G-code string off the UI thread and construct a volumetric `ToolpathBuffer`.
pub fn build_toolpath_from_gcode(
    gcode: &str,
    settings: &SliceSettings,
    filaments: Vec<FilamentMeta>,
) -> (ToolpathBuffer, ProcessedToolpath) {
    let processed = process_gcode_moves(gcode, settings);
    let buffer = toolpath_from_processed(&processed, filaments);
    (buffer, processed)
}

/// Parse a `#RRGGBB` or `#RRGGBBAA` hex color into linear/sRGB `[f32; 3]`.
pub fn parse_hex_rgb(hex: &str) -> [f32; 3] {
    let clean = hex.trim().trim_start_matches('#');
    if clean.len() >= 6 {
        let r = u8::from_str_radix(&clean[0..2], 16).unwrap_or(0) as f32 / 255.0;
        let g = u8::from_str_radix(&clean[2..4], 16).unwrap_or(174) as f32 / 255.0;
        let b = u8::from_str_radix(&clean[4..6], 16).unwrap_or(66) as f32 / 255.0;
        [r, g, b]
    } else {
        [0.0, 0.68, 0.26]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_state_color_scheme_and_visibility_sync() {
        let mut scene = ViewportScene::with_cube("test".into());
        let mut pane = PreviewPaneState::default();
        pane.update(PreviewMsg::SetColorScheme(ColorScheme::Speed), &mut scene);
        assert_eq!(pane.color_scheme, ColorScheme::Speed);
        assert_eq!(scene.preview_color_scheme, ColorScheme::Speed);

        pane.update(PreviewMsg::ToggleRole(ExtrusionRole::SparseInfill), &mut scene);
        assert!(!pane.visibility.is_visible(ExtrusionRole::SparseInfill));
        assert!(!scene.preview_visibility.is_visible(ExtrusionRole::SparseInfill));
        // Legacy hide_infill flag must NOT be clobbered by PreviewPaneState::apply_to_scene
        assert!(!scene.hide_infill);

        pane.update(PreviewMsg::ToggleTravel(true), &mut scene);
        assert!(pane.visibility.is_visible(ExtrusionRole::Travel));

        pane.update(PreviewMsg::ToggleRole(ExtrusionRole::OverhangWall), &mut scene);
        assert!(!pane.visibility.is_visible(ExtrusionRole::OverhangWall));
    }

    #[test]
    fn build_toolpath_from_gcode_populates_summary_and_layers() {
        let settings = SliceSettings::bbl_0_20();
        let gcode = "\
; CHANGE_LAYER\n\
; Z_HEIGHT: 0.20\n\
; FEATURE: Outer wall\n\
G1 X10 Y10 Z0.2 F3000\n\
G1 X30 Y10 E1.2 F1800\n\
; FEATURE: Sparse infill\n\
G1 X30 Y30 E2.4 F3600\n";
        let (buf, proc_tp) = build_toolpath_from_gcode(gcode, &settings, Vec::new());
        assert!(!buf.is_empty());
        assert!(proc_tp.moves.len() >= 2);
        assert!(buf.summary().total_moves >= 2);

        let mut scene = ViewportScene::with_cube("test".into());
        scene.set_toolpaths(buf);
        let mut pane = PreviewPaneState::default();
        pane.set_gcode_source(gcode);
        let (active_ln, rows) = pane
            .active_gcode_window(&scene, 2)
            .expect("G-code line viewer should locate active move");
        assert!(active_ln >= 4);
        assert!(rows.iter().any(|&(_, _, active)| active));
    }
}
