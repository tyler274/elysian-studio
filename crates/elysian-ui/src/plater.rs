//! Prepare-tab plate tools: move / rotate / scale / lay-on-face / arrange.

use std::sync::Arc;
use std::time::Duration;

use elysian_config::BedShape;
use elysian_geom::Aabb3;
use elysian_gpu::{BrushCursor, GizmoAxis, PaintStrokePhase, PlaterTool};
use elysian_model::{
    auto_orient_instance, drop_instance_to_bed, lay_instance_on_normal, Instance, Model,
};
use glam::{Mat4, Vec3};
use iced::widget::{
    button, checkbox, column, container, pick_list, row, text, text_input, tooltip, Space,
};
use iced::{Alignment, Color, Element, Fill};

use crate::prefs::{from_display_length, to_display_length, DisplayUnits};
use crate::prepare_ext::{PrepareExtMsg, PrepareToolPanel};
use crate::theme;
use crate::Message;

/// Studio gizmo coordinate dropdown (`World` / `Object` / `Part`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum CoordSpace {
    #[default]
    World,
    Object,
    Part,
}

impl CoordSpace {
    pub(crate) const MOVE: [Self; 2] = [Self::World, Self::Object];
    pub(crate) const SCALE: [Self; 3] = [Self::World, Self::Object, Self::Part];
}

impl std::fmt::Display for CoordSpace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::World => "World coordinates",
            Self::Object => "Object coordinates",
            Self::Part => "Part coordinates",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum XformField {
    Pos(u8),
    RotRel(u8),
    RotAbs(u8),
    ScalePct(u8),
    Size(u8),
}

impl crate::App {
    pub(crate) fn plater_toolbar(&self) -> Element<'_, Message> {
        let tok = theme::tokens();
        let tool = self.scene.tool;
        let active_drawer = self.prepare_ext.active_tool;
        let can_undo = self.prepare_ext.history.can_undo();
        let can_redo = self.prepare_ext.history.can_redo();
        let can_del_plate = self.plate_count() > 1;
        let has_obj = self.model.as_ref().is_some_and(|m| !m.objects.is_empty());

        let tool_btn =
            |label: &'static str, tip: &'static str, t: PlaterTool| -> Element<'_, Message> {
                let active = tool == t && active_drawer == PrepareToolPanel::None;
                let color = if active { Color::WHITE } else { tok.text };
                let btn = button(text(label).size(10).color(color))
                    .padding([3, 5])
                    .style(move |_, status| theme::process_tab(active, status))
                    .on_press(Message::PlaterTool(t));
                plater_tip(btn.into(), tip)
            };

        let drawer_btn = |label: &'static str,
                          tip: &'static str,
                          panel: PrepareToolPanel|
         -> Element<'_, Message> {
            let active = active_drawer == panel;
            let color = if active { Color::WHITE } else { tok.text };
            let btn = button(text(label).size(10).color(color))
                .padding([3, 5])
                .style(move |_, status| theme::process_tab(active, status))
                .on_press(Message::PrepareExt(PrepareExtMsg::ToggleToolPanel(panel)));
            plater_tip(btn.into(), tip)
        };

        let action_btn =
            |label: &'static str, tip: &'static str, message: Message| -> Element<'_, Message> {
                let btn = button(text(label).size(10).color(tok.text))
                    .padding([3, 5])
                    .style(|_, status| theme::quiet(status))
                    .on_press(message);
                plater_tip(btn.into(), tip)
            };

        let maybe_btn = |label: &'static str,
                         tip: &'static str,
                         message: Option<Message>|
         -> Element<'_, Message> {
            let color = if message.is_some() {
                tok.text
            } else {
                tok.text_muted
            };
            let btn = button(text(label).size(10).color(color))
                .padding([3, 5])
                .style(|_, status| theme::quiet(status))
                .on_press_maybe(message);
            plater_tip(btn.into(), tip)
        };

        let sep = || -> Element<'_, Message> {
            container(Space::new().width(1).height(14))
                .style(move |_| container::Style {
                    background: Some(iced::Background::Color(tok.card_border)),
                    ..container::Style::default()
                })
                .into()
        };

        let axes_on = self.show_axes;
        let axes_btn = plater_tip(
            button(text("Axes").size(10).color(if axes_on {
                Color::WHITE
            } else {
                tok.text_muted
            }))
            .padding([3, 5])
            .style(move |_, status| theme::process_tab(axes_on, status))
            .on_press(Message::ShowAxes(!axes_on))
            .into(),
            "Toggle 3D axis gizmo overlay",
        );

        let cur_plate = self.plate;
        let pill = container(
            row![
                // History
                maybe_btn(
                    "↶",
                    "Undo (Ctrl+Z)",
                    can_undo.then_some(Message::PrepareExt(PrepareExtMsg::Undo))
                ),
                maybe_btn(
                    "↷",
                    "Redo (Ctrl+Y)",
                    can_redo.then_some(Message::PrepareExt(PrepareExtMsg::Redo))
                ),
                sep(),
                // Plates & Add
                action_btn(
                    "+Plt",
                    "Add build plate",
                    Message::PrepareExt(PrepareExtMsg::AddPlate)
                ),
                maybe_btn(
                    "−Plt",
                    "Remove current build plate",
                    can_del_plate
                        .then_some(Message::PrepareExt(PrepareExtMsg::DeletePlate(cur_plate)))
                ),
                drawer_btn(
                    "+Obj",
                    "Add primitive shape (Cube, Cylinder, Sphere…)",
                    PrepareToolPanel::AddPrimitive
                ),
                action_btn("Arr", "Auto-arrange objects on plate (A)", Message::Arrange),
                sep(),
                // 3D Transform gizmos
                tool_btn("Sel", "Select / Orbit camera (Esc)", PlaterTool::Orbit),
                tool_btn("Mov", "Move object (M)", PlaterTool::Move),
                tool_btn("Rot", "Rotate object (R)", PlaterTool::Rotate),
                tool_btn("Scl", "Scale object (S)", PlaterTool::Scale),
                tool_btn(
                    "Lay",
                    "Lay selected face flat on bed (F)",
                    PlaterTool::LayOnFace
                ),
                action_btn(
                    "Ori",
                    "Auto-orient object for minimal support",
                    Message::AutoOrient
                ),
                action_btn("90°", "Rotate 90° around Z", Message::Rotate90),
                action_btn("Mir", "Mirror object across X axis", Message::Mirror(0)),
                sep(),
                // Advanced Bambu Studio tools
                drawer_btn(
                    "Cut",
                    "Planar cut object at Z height (C)",
                    PrepareToolPanel::Cut
                ),
                drawer_btn(
                    "Col",
                    "MMU Color Painting (N)",
                    PrepareToolPanel::ColorPaint
                ),
                drawer_btn(
                    "Pnt",
                    "Support / Seam / Fuzzy Skin Paint (L)",
                    PrepareToolPanel::SupportSeamPaint
                ),
                drawer_btn(
                    "VLH",
                    "Variable / Adaptive Layer Height",
                    PrepareToolPanel::VariableLayerHeight
                ),
                drawer_btn(
                    "Msr",
                    "Measure distance between two points (U)",
                    PrepareToolPanel::Measure
                ),
                sep(),
                // Object actions
                maybe_btn(
                    "Spl",
                    "Split shells to separate objects",
                    has_obj.then_some(Message::PrepareExt(PrepareExtMsg::SplitSelectedToObjects))
                ),
                maybe_btn(
                    "Dup",
                    "Clone selected object (Ctrl+K)",
                    has_obj.then_some(Message::PrepareExt(PrepareExtMsg::CloneSelectedObject))
                ),
                maybe_btn(
                    "Del",
                    "Delete selected object (Delete)",
                    has_obj.then_some(Message::PrepareExt(PrepareExtMsg::DeleteSelectedObject))
                ),
                sep(),
                axes_btn,
            ]
            .spacing(2)
            .align_y(Alignment::Center),
        )
        .padding([3, 6])
        .style(|_| theme::floating_bar());

        let centered_bar = row![Space::new().width(Fill), pill, Space::new().width(Fill)]
            .width(Fill)
            .padding([8, 8]);

        if let Some(drawer) = self.active_prepare_tool_drawer() {
            column![
                centered_bar,
                row![Space::new().width(Fill), drawer, Space::new().width(Fill)].width(Fill),
            ]
            .spacing(6)
            .width(Fill)
            .into()
        } else {
            centered_bar.into()
        }
    }

    pub(crate) fn plate_hint(&self) -> String {
        if let Some((left, _)) = self.scene.bed.extruder_only_rects() {
            if left.w >= 5.0 {
                return format!(
                    "Right-drag orbit · Middle-drag pan · strip = left nozzle only ({:.0} mm)",
                    left.w
                );
            }
        }
        "Right-drag: orbit · Middle-drag: pan · Scroll: zoom · Left-drag: tool".into()
    }

    pub(crate) fn transform_panel(&self) -> Element<'_, Message> {
        let body = match self.scene.tool {
            PlaterTool::Orbit => column![
                text("On plate").size(16),
                text("Select a tool, or click the active tool again to deselect.").size(12),
            ]
            .spacing(4),
            PlaterTool::Move => self.move_panel(),
            PlaterTool::Rotate => self.rotate_panel(),
            PlaterTool::Scale => self.scale_panel(),
            PlaterTool::LayOnFace => column![
                text("Lay on face").size(16),
                text("Click a triangle to put that face on the bed.").size(12),
            ]
            .spacing(4),
        };
        body.into()
    }

    fn move_panel(&self) -> iced::widget::Column<'_, Message> {
        let space = if self.coord_space == CoordSpace::Part {
            CoordSpace::Object
        } else {
            self.coord_space
        };
        let pos_label = if space == CoordSpace::Object {
            "Translate (relative)"
        } else {
            "Position"
        };
        let unit = self.prefs_state.prefs.units.suffix();
        column![
            text("Move").size(16),
            pick_list(
                CoordSpace::MOVE.as_slice(),
                Some(space),
                Message::CoordSpace
            )
            .style(theme::choice)
            .menu_style(theme::menu),
            text(pos_label).size(12),
            axis_input("X", &self.pos_edit[0], XformField::Pos(0), unit),
            axis_input("Y", &self.pos_edit[1], XformField::Pos(1), unit),
            axis_input("Z", &self.pos_edit[2], XformField::Pos(2), unit),
            button(text("Drop to bed").size(12))
                .style(|_, status| theme::quiet(status))
                .on_press(Message::DropToBed),
            text("Enter applies a typed value.").size(11),
        ]
        .spacing(4)
    }

    fn rotate_panel(&self) -> iced::widget::Column<'_, Message> {
        column![
            text("Rotate").size(16),
            text("World coordinates").size(12),
            text("Rotate (relative)").size(12),
            axis_input("X", &self.rot_rel_edit[0], XformField::RotRel(0), "°"),
            axis_input("Y", &self.rot_rel_edit[1], XformField::RotRel(1), "°"),
            axis_input("Z", &self.rot_rel_edit[2], XformField::RotRel(2), "°"),
            text("Rotate (absolute)").size(12),
            axis_input("X", &self.rot_abs_edit[0], XformField::RotAbs(0), "°"),
            axis_input("Y", &self.rot_abs_edit[1], XformField::RotAbs(1), "°"),
            axis_input("Z", &self.rot_abs_edit[2], XformField::RotAbs(2), "°"),
            button(text("Reset rotation").size(12))
                .style(|_, status| theme::quiet(status))
                .on_press(Message::ResetRotation),
            text("Enter applies a typed value.").size(11),
        ]
        .spacing(4)
    }

    fn scale_panel(&self) -> iced::widget::Column<'_, Message> {
        let unit = self.prefs_state.prefs.units.suffix();
        column![
            text("Scale").size(16),
            pick_list(
                CoordSpace::SCALE.as_slice(),
                Some(self.coord_space),
                Message::CoordSpace
            )
            .style(theme::choice)
            .menu_style(theme::menu),
            text("Scale").size(12),
            axis_input("X", &self.scale_pct_edit[0], XformField::ScalePct(0), "%"),
            axis_input("Y", &self.scale_pct_edit[1], XformField::ScalePct(1), "%"),
            axis_input("Z", &self.scale_pct_edit[2], XformField::ScalePct(2), "%"),
            text("Size").size(12),
            axis_input("X", &self.size_edit[0], XformField::Size(0), unit),
            axis_input("Y", &self.size_edit[1], XformField::Size(1), unit),
            axis_input("Z", &self.size_edit[2], XformField::Size(2), unit),
            checkbox(self.uniform_scale)
                .label("uniform scale")
                .on_toggle(Message::UniformScale)
                .style(theme::tick),
            button(text("Reset scale").size(12))
                .style(|_, status| theme::quiet(status))
                .on_press(Message::ResetScale),
            text("Enter applies a typed value.").size(11),
        ]
        .spacing(4)
    }

    pub(crate) fn apply_plater_tool(&mut self, tool: PlaterTool) {
        if tool != PlaterTool::Orbit && self.scene.tool == tool {
            self.scene.tool = PlaterTool::Orbit;
        } else {
            self.scene.tool = tool;
        }
        // Activating any plater tool cleanly closes open Paint/Cut/Measure modes.
        self.close_all_prepare_tools();
        if self.scene.tool == PlaterTool::Move && self.coord_space == CoordSpace::Part {
            self.coord_space = CoordSpace::Object;
        }
        if self.scene.tool == PlaterTool::Rotate {
            self.rotate_open_deg = self
                .model
                .as_ref()
                .and_then(|m| m.selected_instance(self.selected_object))
                .map(|i| i.rotation_deg)
                .unwrap_or(Vec3::ZERO);
        }
        self.status = match self.scene.tool {
            PlaterTool::Orbit => {
                "select: right-drag orbit · middle-drag pan · click Move/Rotate/Scale".into()
            }
            PlaterTool::Move => "move: left-drag on the plate · middle-drag pans".into(),
            PlaterTool::Rotate => "rotate: left-drag (Z) · middle-drag pans".into(),
            PlaterTool::Scale => "scale: left-drag · middle-drag pans".into(),
            PlaterTool::LayOnFace => "click a triangle to lay on the plate".into(),
        };
        self.fill_xform_edits();
    }

    pub(crate) fn handle_viewport(&mut self, event: elysian_gpu::ViewportEvent) {
        use elysian_gpu::ViewportEvent;
        match event {
            ViewportEvent::Orbit { dx, dy } => self.scene.camera.orbit(dx, dy),
            ViewportEvent::Pan { world_x, world_y } => self.scene.camera.pan_xy(world_x, world_y),
            ViewportEvent::PanScreen { dx, dy } => self.scene.camera.pan_screen(dx, dy),
            ViewportEvent::Zoom(delta) => {
                self.scene.camera.zoom(delta);
                self.sync_gizmo();
            }
            ViewportEvent::Click {
                ndc_x,
                ndc_y,
                aspect,
            } => {
                if self.scene.tool == PlaterTool::LayOnFace {
                    self.lay_on_face_pick(ndc_x, ndc_y, aspect);
                } else if self.prepare_ext.is_measure_active() {
                    self.measure_pick(ndc_x, ndc_y, aspect);
                } else if !self.ext_paint_pick(ndc_x, ndc_y, aspect) {
                    self.paint_pick(ndc_x, ndc_y, aspect);
                }
            }
            ViewportEvent::SelectObject {
                hit_object,
                ndc_x,
                ndc_y,
                aspect,
            } => {
                if self.prepare_ext.is_measure_active() {
                    self.measure_pick(ndc_x, ndc_y, aspect);
                } else if self.prepare_ext.color_paint_active || self.paint_kind.is_some() {
                    if !self.ext_paint_pick(ndc_x, ndc_y, aspect) {
                        self.paint_pick(ndc_x, ndc_y, aspect);
                    }
                } else if let Some(solid_idx) = hit_object {
                    self.select_object_by_solid_index(solid_idx);
                }
            }
            ViewportEvent::ContextMenu {
                screen_pos: _,
                hit_object,
            } => {
                if let Some(solid_idx) = hit_object {
                    self.select_object_by_solid_index(solid_idx);
                }
            }
            ViewportEvent::PaintStroke {
                ndc_x,
                ndc_y,
                aspect,
                phase,
            } => match phase {
                PaintStrokePhase::Start => {
                    self.ext_paint_stroke_begin();
                    self.ext_paint_stroke(ndc_x, ndc_y, aspect);
                }
                PaintStrokePhase::Move => {
                    self.ext_paint_stroke(ndc_x, ndc_y, aspect);
                }
                PaintStrokePhase::End => {
                    self.ext_paint_stroke_begin();
                }
            },
            ViewportEvent::DragStart {
                ndc_x,
                ndc_y,
                aspect,
            } => {
                if matches!(
                    self.scene.tool,
                    PlaterTool::Move | PlaterTool::Rotate | PlaterTool::Scale
                ) {
                    self.push_undo_snapshot(format!("{:?}", self.scene.tool));
                    self.capture_drag_start_instance();
                }
                self.drag_last_ndc = Some((ndc_x, ndc_y));
                self.drag_last_bed = self
                    .scene
                    .camera
                    .hit_z0(ndc_x, ndc_y, aspect)
                    .map(|p| (p.x, p.y));
                let tool = self.scene.tool;
                self.drag_axis = self.scene.gizmo.and_then(|gizmo| {
                    let (origin, dir) = self.scene.camera.ray_from_ndc(ndc_x, ndc_y, aspect);
                    gizmo.pick_axis_for_tool(tool, origin, dir)
                });
                self.scene.active_gizmo_axis = self.drag_axis;
                self.sync_gizmo();
            }
            ViewportEvent::Drag {
                ndc_x,
                ndc_y,
                aspect,
            } => self.apply_tool_drag(ndc_x, ndc_y, aspect),
            ViewportEvent::DragEnd => {
                self.drag_last_ndc = None;
                self.drag_last_bed = None;
                self.drag_axis = None;
                self.scene.active_gizmo_axis = None;
                self.prepare_ext.drag_start_instance = None;
                self.scene.clear_solid_transforms();
                if matches!(
                    self.scene.tool,
                    PlaterTool::Move | PlaterTool::Rotate | PlaterTool::Scale
                ) {
                    self.needs_display_pack = true;
                }
                self.sync_gizmo();
            }
            ViewportEvent::CursorMoved {
                ndc_x,
                ndc_y,
                aspect,
                viewport_h,
            } => {
                self.scene.viewport_height = viewport_h.max(1.0);
                self.gizmo_hover = self.cursor_near_selection(ndc_x, ndc_y, aspect);
                if self.drag_axis.is_none() {
                    let tool = self.scene.tool;
                    self.scene.active_gizmo_axis = self.scene.gizmo.and_then(|gizmo| {
                        let (origin, dir) = self.scene.camera.ray_from_ndc(ndc_x, ndc_y, aspect);
                        gizmo.pick_axis_for_tool(tool, origin, dir)
                    });
                }
                self.update_paint_brush_cursor(ndc_x, ndc_y, aspect);
                self.sync_gizmo();
            }
            ViewportEvent::CursorLeft => {
                self.gizmo_hover = false;
                self.scene.paint_brush_cursor = None;
                if self.drag_axis.is_none() {
                    self.scene.active_gizmo_axis = None;
                }
                self.sync_gizmo();
            }
        }
    }

    fn select_object_by_solid_index(&mut self, solid_idx: usize) {
        let hit = {
            let Some(model) = self.model.as_deref() else {
                return;
            };
            let mut cursor = 0usize;
            let mut found = None;
            for oi in model.plate_object_indices(self.plate) {
                let Some(obj) = model.objects.get(oi) else {
                    continue;
                };
                let visible_vols = if obj.volumes.is_empty() {
                    1
                } else {
                    obj.volumes
                        .iter()
                        .filter(|v| !v.hidden && v.volume_type.is_model_part())
                        .count()
                };
                let inst_count = obj.instances.len().max(1);
                let span = visible_vols.saturating_mul(inst_count);
                if solid_idx < cursor + span {
                    found = Some((oi, obj.name.clone()));
                    break;
                }
                cursor += span;
            }
            found
        };
        if let Some((oi, name)) = hit {
            self.selected_object = oi;
            self.selected_volume = 0;
            self.fill_xform_edits();
            self.sync_gizmo();
            if !name.is_empty() {
                self.status = format!("Selected {name}");
            }
        }
    }

    fn capture_drag_start_instance(&mut self) {
        let idx = self.selected_object;
        let baseline = self.model.as_deref().and_then(|m| {
            let obj = m.objects.get(idx)?;
            let inst = obj.instances.first().copied().unwrap_or_default();
            let pivot = self
                .object_aabbs
                .get(idx)
                .copied()
                .or_else(|| obj.printable_mesh().aabb())
                .map(|a| (a.min + a.max) * 0.5)
                .unwrap_or(Vec3::ZERO);
            Some((idx, inst, pivot))
        });
        self.prepare_ext.drag_start_instance = baseline;
    }

    fn apply_live_solid_drag_transform(&mut self) {
        let Some((obj_idx, start_inst, local_pivot)) = self.prepare_ext.drag_start_instance else {
            self.needs_display_pack = true;
            return;
        };
        let Some(cur_inst) = self
            .model
            .as_deref()
            .and_then(|m| m.selected_instance(obj_idx))
            .copied()
        else {
            return;
        };
        let m_start = start_inst.transform_matrix(local_pivot);
        let m_cur = cur_inst.transform_matrix(local_pivot);
        let delta = if m_start.determinant().abs() > 1e-8 {
            m_cur * m_start.inverse()
        } else {
            Mat4::IDENTITY
        };

        let mut solid_indices = Vec::new();
        if let Some(model) = self.model.as_deref() {
            let mut cursor = 0usize;
            for oi in model.plate_object_indices(self.plate) {
                let Some(obj) = model.objects.get(oi) else {
                    continue;
                };
                let visible_vols = if obj.volumes.is_empty() {
                    1
                } else {
                    obj.volumes
                        .iter()
                        .filter(|v| !v.hidden && v.volume_type.is_model_part())
                        .count()
                };
                let inst_count = obj.instances.len().max(1);
                let span = visible_vols.saturating_mul(inst_count);
                if oi == obj_idx {
                    for s in cursor..(cursor + span) {
                        solid_indices.push(s);
                    }
                    break;
                }
                cursor += span;
            }
        }
        if solid_indices.is_empty() || solid_indices.iter().any(|&s| s >= self.scene.solids.len()) {
            self.needs_display_pack = true;
        } else {
            for s in solid_indices {
                self.scene.set_solid_transform(s, delta);
            }
        }
    }

    fn update_paint_brush_cursor(&mut self, ndc_x: f32, ndc_y: f32, aspect: f32) {
        let paint_on = self.prepare_ext.color_paint_active || self.paint_kind.is_some();
        if !paint_on {
            self.scene.paint_brush_cursor = None;
            return;
        }
        let (origin, dir) = self.scene.camera.ray_from_ndc(ndc_x, ndc_y, aspect);
        if let Some(hit_tri) = self.scene.pick_triangle(origin, dir) {
            if let Some(&tri) = self.scene.mesh.indices.get(hit_tri) {
                let [a, b, c] = self.scene.mesh.triangle(tri);
                let center = (a + b + c) / 3.0;
                let normal = (b - a).cross(c - a).normalize_or_zero();
                let color = if self.prepare_ext.color_paint_active {
                    let hex = self
                        .filament_slots
                        .get(self.prepare_ext.paint_color_slot)
                        .map(|s| s.colour.as_str())
                        .unwrap_or("#00AE42");
                    crate::preview_pane::parse_hex_rgb(hex)
                } else if self.paint_blocker {
                    [0.92, 0.22, 0.28]
                } else {
                    [0.22, 0.86, 0.38]
                };
                self.scene.paint_brush_cursor = Some(BrushCursor {
                    center,
                    normal,
                    radius_mm: self.brush_mm.max(0.5),
                    color,
                });
                return;
            }
        }
        self.scene.paint_brush_cursor = None;
    }

    fn apply_tool_drag(&mut self, ndc_x: f32, ndc_y: f32, aspect: f32) {
        match self.scene.tool {
            PlaterTool::Move => {
                if self.drag_axis == Some(GizmoAxis::Z) {
                    let Some((_, ly)) = self.drag_last_ndc else {
                        self.drag_last_ndc = Some((ndc_x, ndc_y));
                        return;
                    };
                    let dz = (ndc_y - ly) * self.scene.camera.distance * 0.25;
                    if let Some(inst) = self.selected_instance_mut() {
                        inst.offset.z += dz;
                    }
                    self.drag_last_ndc = Some((ndc_x, ndc_y));
                    self.apply_live_solid_drag_transform();
                    self.fill_xform_edits();
                    self.sync_gizmo();
                    return;
                }
                let Some(hit) = self.scene.camera.hit_z0(ndc_x, ndc_y, aspect) else {
                    return;
                };
                let Some((lx, ly)) = self.drag_last_bed else {
                    self.drag_last_bed = Some((hit.x, hit.y));
                    return;
                };
                let mut dx = hit.x - lx;
                let mut dy = hit.y - ly;
                match self.drag_axis {
                    Some(GizmoAxis::X) => dy = 0.0,
                    Some(GizmoAxis::Y) => dx = 0.0,
                    Some(GizmoAxis::Z) | None => {}
                }
                if let Some(inst) = self.selected_instance_mut() {
                    inst.offset.x += dx;
                    inst.offset.y += dy;
                }
                self.drag_last_bed = Some((hit.x, hit.y));
                self.apply_live_solid_drag_transform();
                self.fill_xform_edits();
                self.sync_gizmo();
            }
            PlaterTool::Rotate => {
                let Some((lx, ly)) = self.drag_last_ndc else {
                    self.drag_last_ndc = Some((ndc_x, ndc_y));
                    return;
                };
                let delta = match self.drag_axis {
                    Some(GizmoAxis::Y) => (ndc_y - ly) * 90.0,
                    _ => (ndc_x - lx) * 90.0,
                };
                let axis = self.drag_axis;
                if let Some(inst) = self.selected_instance_mut() {
                    match axis {
                        Some(GizmoAxis::X) => inst.rotation_deg.x += delta,
                        Some(GizmoAxis::Y) => inst.rotation_deg.y += delta,
                        Some(GizmoAxis::Z) | None => inst.rotation_deg.z += delta,
                    }
                }
                self.drag_last_ndc = Some((ndc_x, ndc_y));
                self.apply_live_solid_drag_transform();
                self.fill_xform_edits();
                self.sync_gizmo();
            }
            PlaterTool::Scale => {
                let Some((lx, ly)) = self.drag_last_ndc else {
                    self.drag_last_ndc = Some((ndc_x, ndc_y));
                    return;
                };
                let origin = self
                    .scene
                    .gizmo
                    .map(|g| g.origin)
                    .or_else(|| self.selected_world_aabb().map(|a| (a.min + a.max) * 0.5))
                    .unwrap_or(self.scene.camera.target);
                let axis = self.drag_axis;
                let factor = elysian_gpu::scale_drag_factor(
                    &self.scene.camera,
                    origin,
                    axis,
                    (lx, ly),
                    (ndc_x, ndc_y),
                    aspect,
                );
                let uniform = self.uniform_scale && axis.is_none();
                if let Some(inst) = self.selected_instance_mut() {
                    match axis {
                        Some(GizmoAxis::X) => inst.scale.x *= factor,
                        Some(GizmoAxis::Y) => inst.scale.y *= factor,
                        Some(GizmoAxis::Z) => inst.scale.z *= factor,
                        None if uniform => inst.scale *= factor,
                        None => inst.scale.x *= factor,
                    }
                    inst.scale = inst.scale.clamp(Vec3::splat(0.05), Vec3::splat(20.0));
                }
                self.drag_last_ndc = Some((ndc_x, ndc_y));
                self.apply_live_solid_drag_transform();
                self.fill_xform_edits();
                self.sync_gizmo();
            }
            PlaterTool::Orbit | PlaterTool::LayOnFace => {}
        }
    }

    fn lay_on_face_pick(&mut self, ndc_x: f32, ndc_y: f32, aspect: f32) {
        self.ensure_model();
        let (origin, dir) = self.scene.camera.ray_from_ndc(ndc_x, ndc_y, aspect);
        let idx = self.selected_object;
        let picked = self.model.as_deref().and_then(|model| {
            let obj = model.objects.get(idx)?;
            let mesh = obj.printable_mesh();
            let inst = obj.instances.first().copied().unwrap_or_default();
            let world = inst.apply_to_mesh(&mesh);
            let hit = world.pick_triangle(origin, dir)?;
            let [a, b, c] = world.triangle(world.indices[hit]);
            let n = (b - a).cross(c - a).normalize_or_zero();
            Some((mesh, n))
        });
        let Some((mesh, n)) = picked else {
            self.status = "no triangle under cursor".into();
            return;
        };
        self.push_undo_snapshot("Lay on face");
        if let Some(inst) = self.model_mut().and_then(|m| m.selected_instance_mut(idx)) {
            lay_instance_on_normal(&mesh, inst, n);
            self.status = "laid on face".into();
            self.sync_scene_mesh();
        }
    }

    pub(crate) fn arrange_plate(&mut self) {
        self.ensure_model();
        self.push_undo_snapshot("Arrange plate");
        let bed = self.scene.bed.clone();
        let plate = self.plate;
        if let Some(model) = self.model_mut() {
            model.arrange_on_plate(plate, &bed, 8.0);
        }
        self.status = "arranged on plate".into();
        self.sync_scene_mesh();
    }

    pub(crate) fn auto_orient_selected(&mut self) {
        self.ensure_model();
        self.push_undo_snapshot("Auto-orient");
        let idx = self.selected_object;
        let Some(model) = self.model_mut() else {
            return;
        };
        let Some(obj) = model.objects.get_mut(idx) else {
            return;
        };
        if obj.instances.is_empty() {
            obj.instances.push(Instance::default());
        }
        let mesh = obj.printable_mesh();
        if let Some(inst) = obj.instances.first_mut() {
            auto_orient_instance(&mesh, inst);
        }
        self.status = "auto-oriented".into();
        self.sync_scene_mesh();
    }

    pub(crate) fn mirror_selected(&mut self, axis: u8) {
        self.ensure_model();
        self.push_undo_snapshot("Mirror");
        let idx = self.selected_object;
        let Some(model) = self.model_mut() else {
            return;
        };
        let Some(obj) = model.objects.get_mut(idx) else {
            return;
        };
        if obj.instances.is_empty() {
            obj.instances.push(Instance::default());
        }
        let mesh = obj.printable_mesh();
        if let Some(inst) = obj.instances.first_mut() {
            match axis {
                0 => inst.scale.x *= -1.0,
                1 => inst.scale.y *= -1.0,
                _ => inst.scale.z *= -1.0,
            }
            drop_instance_to_bed(&mesh, inst);
        }
        self.status = format!("mirrored {}", ["X", "Y", "Z"][axis.min(2) as usize]);
        self.sync_scene_mesh();
    }

    pub(crate) fn rotate_selected_90(&mut self) {
        self.push_undo_snapshot("Rotate 90°");
        if let Some(inst) = self.selected_instance_mut() {
            inst.rotation_deg.z += 90.0;
            if inst.rotation_deg.z >= 360.0 {
                inst.rotation_deg.z -= 360.0;
            }
        }
        self.sync_scene_mesh();
    }

    pub(crate) fn drop_selected_to_bed(&mut self) {
        self.push_undo_snapshot("Drop to bed");
        let idx = self.selected_object;
        let Some(model) = self.model_mut() else {
            return;
        };
        let Some(obj) = model.objects.get_mut(idx) else {
            return;
        };
        if obj.instances.is_empty() {
            obj.instances.push(Instance::default());
        }
        let mesh = obj.printable_mesh();
        if let Some(inst) = obj.instances.first_mut() {
            drop_instance_to_bed(&mesh, inst);
        }
        self.status = "dropped to bed".into();
        self.sync_scene_mesh();
    }

    pub(crate) fn reset_selected_rotation(&mut self) {
        self.push_undo_snapshot("Reset rotation");
        let rot = self.rotate_open_deg;
        if let Some(inst) = self.selected_instance_mut() {
            inst.rotation_deg = rot;
        }
        self.status = "rotation reset".into();
        self.sync_scene_mesh();
    }

    pub(crate) fn reset_selected_scale(&mut self) {
        self.push_undo_snapshot("Reset scale");
        if let Some(inst) = self.selected_instance_mut() {
            inst.scale = Vec3::ONE;
        }
        self.status = "scale reset".into();
        self.sync_scene_mesh();
    }

    pub(crate) fn set_coord_space(&mut self, space: CoordSpace) {
        self.coord_space = space;
        self.fill_xform_edits();
    }

    pub(crate) fn set_uniform_scale(&mut self, uniform: bool) {
        self.uniform_scale = uniform;
    }

    pub(crate) fn set_xform_draft(&mut self, field: XformField, text: String) {
        *self.xform_draft_mut(field) = text;
    }

    pub(crate) fn commit_xform_field(&mut self, field: XformField) {
        let text = self.xform_draft(field);
        let Ok(value) = text.trim().parse::<f32>() else {
            self.fill_xform_edits();
            return;
        };
        let units = self.prefs_state.prefs.units;
        self.push_undo_snapshot("Transform edit");
        match field {
            XformField::Pos(axis) => {
                self.set_position_axis(axis as usize, from_display_length(value, units))
            }
            XformField::RotRel(axis) => self.set_relative_rotation(axis as usize, value),
            XformField::RotAbs(axis) => {
                if let Some(inst) = self.selected_instance_mut() {
                    inst.rotation_deg[axis as usize] = value;
                }
            }
            XformField::ScalePct(axis) => self.set_scale_percent(axis as usize, value),
            XformField::Size(axis) => {
                self.set_size_mm(axis as usize, from_display_length(value, units))
            }
        }
        self.sync_scene_mesh();
    }

    fn set_position_axis(&mut self, axis: usize, value: f32) {
        let value = value.clamp(-1.0e6, 1.0e6);
        match self.coord_space {
            CoordSpace::World => {
                let center = self
                    .selected_world_aabb()
                    .map(|a| (a.min + a.max) * 0.5)
                    .unwrap_or(Vec3::ZERO);
                if let Some(inst) = self.selected_instance_mut() {
                    inst.offset[axis] += value - center[axis];
                }
            }
            CoordSpace::Object | CoordSpace::Part => {
                if let Some(inst) = self.selected_instance_mut() {
                    inst.offset[axis] = value;
                }
            }
        }
    }

    fn set_relative_rotation(&mut self, axis: usize, value: f32) {
        let new = self.rotate_open_deg[axis] + value;
        if let Some(inst) = self.selected_instance_mut() {
            inst.rotation_deg[axis] = new;
        }
        self.rotate_open_deg[axis] = new;
    }

    fn set_scale_percent(&mut self, axis: usize, percent: f32) {
        let mag = (percent / 100.0).abs().clamp(0.05, 20.0);
        let uniform = self.uniform_scale;
        if let Some(inst) = self.selected_instance_mut() {
            let sign = if inst.scale[axis] < 0.0 { -1.0 } else { 1.0 };
            if uniform {
                let cur = inst.scale[axis].abs().max(1e-6);
                inst.scale *= mag / cur;
            } else {
                inst.scale[axis] = mag * sign;
            }
            inst.scale = inst.scale.clamp(Vec3::splat(-20.0), Vec3::splat(20.0));
            for i in 0..3 {
                if inst.scale[i].abs() < 0.05 {
                    let sign = if inst.scale[i] < 0.0 { -1.0 } else { 1.0 };
                    inst.scale[i] = 0.05 * sign;
                }
            }
        }
    }

    fn set_size_mm(&mut self, axis: usize, size: f32) {
        let size = size.abs().clamp(0.05, 1.0e5);
        let Some(aabb) = self.selected_world_aabb() else {
            return;
        };
        let cur = aabb.size()[axis].abs().max(1e-6);
        let ratio = size / cur;
        let uniform = self.uniform_scale;
        if let Some(inst) = self.selected_instance_mut() {
            if uniform {
                inst.scale *= ratio;
            } else {
                inst.scale[axis] *= ratio;
            }
            inst.scale = inst.scale.clamp(Vec3::splat(-20.0), Vec3::splat(20.0));
        }
    }

    pub(crate) fn selected_instance_mut(&mut self) -> Option<&mut Instance> {
        self.ensure_model();
        let idx = self.selected_object;
        let model = self.model_mut()?;
        let obj = model.objects.get_mut(idx)?;
        if obj.instances.is_empty() {
            obj.instances.push(Instance::default());
        }
        obj.instances.first_mut()
    }

    pub(crate) fn selected_world_aabb(&self) -> Option<Aabb3> {
        let (origin, half) = self.selected_aabb()?;
        Some(Aabb3 {
            min: origin - half,
            max: origin + half,
        })
    }

    pub(crate) fn fill_xform_edits(&mut self) {
        let units = self.prefs_state.prefs.units;
        let inst = self
            .model
            .as_ref()
            .and_then(|m| m.selected_instance(self.selected_object))
            .copied()
            .unwrap_or_default();
        let aabb = self.selected_world_aabb();
        let pos = match self.coord_space {
            CoordSpace::World => aabb.map(|a| (a.min + a.max) * 0.5).unwrap_or(inst.offset),
            CoordSpace::Object | CoordSpace::Part => inst.offset,
        };
        self.pos_edit = fmt3_len(pos, units);
        self.rot_rel_edit = fmt3(inst.rotation_deg - self.rotate_open_deg);
        self.rot_abs_edit = fmt3(inst.rotation_deg);
        self.scale_pct_edit = [
            format!("{:.2}", inst.scale.x.abs() * 100.0),
            format!("{:.2}", inst.scale.y.abs() * 100.0),
            format!("{:.2}", inst.scale.z.abs() * 100.0),
        ];
        self.size_edit = fmt3_len(aabb.map(|a| a.size()).unwrap_or(Vec3::ZERO), units);
    }

    fn xform_draft(&self, field: XformField) -> String {
        match field {
            XformField::Pos(i) => self.pos_edit[i as usize].clone(),
            XformField::RotRel(i) => self.rot_rel_edit[i as usize].clone(),
            XformField::RotAbs(i) => self.rot_abs_edit[i as usize].clone(),
            XformField::ScalePct(i) => self.scale_pct_edit[i as usize].clone(),
            XformField::Size(i) => self.size_edit[i as usize].clone(),
        }
    }

    fn xform_draft_mut(&mut self, field: XformField) -> &mut String {
        match field {
            XformField::Pos(i) => &mut self.pos_edit[i as usize],
            XformField::RotRel(i) => &mut self.rot_rel_edit[i as usize],
            XformField::RotAbs(i) => &mut self.rot_abs_edit[i as usize],
            XformField::ScalePct(i) => &mut self.scale_pct_edit[i as usize],
            XformField::Size(i) => &mut self.size_edit[i as usize],
        }
    }

    pub(crate) fn ensure_model(&mut self) {
        if self.model.is_some() {
            return;
        }
        let mut model = Model::from_mesh("cube", self.scene.mesh.clone());
        model.place_on_bed_if_needed(&self.scene.bed);
        self.model = Some(Arc::new(model));
    }

    pub(crate) fn apply_bed_from_settings(&mut self) {
        let bed: BedShape = self.settings.bed_shape();
        self.scene.set_bed_shape(bed);
    }
}

fn plater_tip<'a>(inner: Element<'a, Message>, tip: &'static str) -> Element<'a, Message> {
    let tok = theme::tokens();
    tooltip(
        inner,
        text(tip).size(11).color(tok.text),
        tooltip::Position::Bottom,
    )
    .gap(6)
    .padding(5)
    .delay(Duration::from_millis(220))
    .style(|_| theme::tooltip_box())
    .into()
}

fn fmt3(v: Vec3) -> [String; 3] {
    [
        format!("{:.2}", v.x),
        format!("{:.2}", v.y),
        format!("{:.2}", v.z),
    ]
}

fn fmt3_len(v: Vec3, units: DisplayUnits) -> [String; 3] {
    let d = |mm: f32| {
        let val = to_display_length(mm, units);
        match units {
            DisplayUnits::Millimeters => format!("{val:.2}"),
            DisplayUnits::Inches => format!("{val:.3}"),
        }
    };
    [d(v.x), d(v.y), d(v.z)]
}

fn axis_input<'a>(
    label: &'static str,
    draft: &'a str,
    field: XformField,
    unit: &'static str,
) -> Element<'a, Message> {
    let tok = theme::tokens();
    row![
        text(label).size(12).color(tok.text_muted).width(18),
        text_input(unit, draft)
            .on_input(move |text| Message::XformDraft { field, text })
            .on_submit(Message::XformCommit(field))
            .style(theme::field)
            .width(Fill),
        text(unit).size(12).color(tok.text_muted).width(28),
    ]
    .spacing(4)
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_drag_factor_projects_vertical_z_and_y_handles() {
        let cam = elysian_gpu::OrbitCamera::looking_at_bed(256.0);
        let origin = Vec3::new(128.0, 128.0, 10.0);
        let f_z_up = elysian_gpu::scale_drag_factor(
            &cam,
            origin,
            Some(GizmoAxis::Z),
            (0.0, 0.0),
            (0.0, 0.25),
            1.6,
        );
        assert!(
            f_z_up > 1.05,
            "dragging up on Z handle should increase Z scale, got {f_z_up}"
        );
        let f_z_down = elysian_gpu::scale_drag_factor(
            &cam,
            origin,
            Some(GizmoAxis::Z),
            (0.0, 0.0),
            (0.0, -0.25),
            1.6,
        );
        assert!(
            f_z_down < 0.95,
            "dragging down on Z handle should decrease Z scale, got {f_z_down}"
        );
        let f_y = elysian_gpu::scale_drag_factor(
            &cam,
            origin,
            Some(GizmoAxis::Y),
            (0.0, 0.0),
            (0.0, 0.25),
            1.6,
        );
        assert!(
            (f_y - 1.0).abs() > 0.05,
            "Y axis drag should respond to vertical pointer motion"
        );
    }
}
