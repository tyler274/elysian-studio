//! Studio notebook header: File · Edit · View · Help · Home · Prepare / Preview /
//! Device / Project / Calibration / Filament Manager · Slice plate / Print plate · Account,
//! plus Home, Project, Calibration, Viewport overlays, 3D Context Menu, and Help modals.

use iced::widget::{
    button, column, container, image, pick_list, progress_bar, row, scrollable, shader, stack,
    text, text_input, vertical_slider, Space,
};
use iced::{Alignment, Background, Border, Color, ContentFit, Element, Fill, Padding};

use crate::prefs::{AppearanceTheme, PrefsMsg};
use crate::prepare_ext::PrepareExtMsg;
use crate::preview_pane::{parse_hex_rgb, PreviewMsg};
use crate::{
    format_eta, theme, CalibrationKind, CalibrationMsg, ContextAction, Message, ProjectMsg,
    Workspace,
};
use elysian_gpu::{CameraView, CudaKernel};

const PROJECT_LICENSES: &[&str] = &[
    "CC BY 4.0",
    "CC BY-SA 4.0",
    "CC BY-NC 4.0",
    "MIT",
    "Apache-2.0",
    "Proprietary / All Rights Reserved",
];

impl crate::App {
    pub(crate) fn top_bar(&self) -> Element<'_, Message> {
        let tabs = row![
            self.menu_header_button("File", self.file_menu_open, Message::ToggleFileMenu),
            self.menu_header_button("Edit", self.edit_menu_open, Message::ToggleEditMenu),
            self.menu_header_button("View", self.view_menu_open, Message::ToggleViewMenu),
            self.menu_header_button("Help", self.help_menu_open, Message::ToggleHelpMenu),
            Space::new().width(6),
            self.workspace_tab("⌂", Workspace::Home, theme::PREPARE),
            self.workspace_tab("Prepare", Workspace::Prepare, theme::PREPARE),
            self.workspace_tab("Preview", Workspace::Preview, theme::PREVIEW),
            self.workspace_tab("Device", Workspace::Device, theme::PREPARE),
            self.workspace_tab("Project", Workspace::Project, theme::PREPARE),
            self.workspace_tab("Calibration", Workspace::Calibration, theme::PREPARE),
            self.workspace_tab("Filament Manager", Workspace::Filament, theme::PREPARE),
        ]
        .spacing(4)
        .align_y(Alignment::Center);

        let show_slice_actions = matches!(
            self.workspace,
            Workspace::Prepare | Workspace::Preview | Workspace::Project
        );

        let mut actions = row![].spacing(6).align_y(Alignment::Center);
        if show_slice_actions {
            actions = actions
                .push(self.slice_header_group())
                .push(self.print_header_group());
        }
        actions = actions.push(self.account_pill());

        row![tabs, Space::new().width(Fill), actions]
            .spacing(8)
            .padding(theme::HEADER_PAD)
            .align_y(Alignment::Center)
            .into()
    }

    fn menu_header_button(
        &self,
        label: &'static str,
        open: bool,
        message: Message,
    ) -> Element<'_, Message> {
        let fg = theme::text_color();
        button(text(label).size(theme::BODY_SIZE).color(fg))
            .padding([4, 8])
            .style(move |_, status| theme::menubar(open, status))
            .on_press(message)
            .into()
    }

    fn account_pill(&self) -> Element<'_, Message> {
        let (dot_color, label) = if self.has_bearer {
            let short_id = if self.cloud_user.is_empty() {
                "Cloud".to_string()
            } else if self.cloud_user.len() > 8 {
                format!("{}…", &self.cloud_user[..6])
            } else {
                self.cloud_user.clone()
            };
            let region = if self.cloud_region.is_empty() {
                "us"
            } else {
                self.cloud_region.as_str()
            };
            (theme::PREPARE, format!("{short_id} ({region})"))
        } else {
            (theme::text_muted_color(), "Sign In".to_string())
        };
        let fg = theme::text_color();
        button(
            row![
                container(Space::new())
                    .width(8)
                    .height(8)
                    .style(move |_| container::Style {
                        background: Some(Background::Color(dot_color)),
                        border: Border {
                            radius: 4.0.into(),
                            ..Border::default()
                        },
                        ..container::Style::default()
                    }),
                text(label).size(11).color(fg),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        )
        .padding([4, 10])
        .style(|_, status| theme::quiet(status))
        .on_press(Message::AccountPillClick)
        .into()
    }

    pub(crate) fn header_menu_overlay(&self) -> Option<Element<'_, Message>> {
        let (menu, align_end, left_offset) = if self.file_menu_open {
            (self.file_dropdown(), false, theme::HEADER_PAD[1] as f32)
        } else if self.edit_menu_open {
            (self.edit_dropdown(), false, 54.0)
        } else if self.view_menu_open {
            (self.view_dropdown(), false, 100.0)
        } else if self.help_menu_open {
            (self.help_dropdown(), false, 148.0)
        } else if self.slice_menu_open {
            (self.slice_dropdown(), true, 0.0)
        } else if self.print_menu_open {
            (
                self.split_dropdown(&[
                    ("Print plate", Message::PrintExport(false)),
                    (
                        "Export Current Plate (.gcode.3mf)",
                        Message::PrintExport(true),
                    ),
                    (
                        "Export All Sliced Plates (.gcode.3mf)",
                        Message::ExportAllPlatesGcode3mf,
                    ),
                ]),
                true,
                0.0,
            )
        } else {
            return None;
        };
        let pad = if align_end {
            Padding {
                top: theme::HEADER_DROPDOWN_TOP,
                right: theme::HEADER_PAD[1] as f32,
                bottom: 0.0,
                left: 0.0,
            }
        } else {
            Padding {
                top: theme::HEADER_DROPDOWN_TOP,
                right: 0.0,
                bottom: 0.0,
                left: left_offset,
            }
        };
        Some(if align_end {
            container(row![Space::new().width(Fill), menu])
                .width(Fill)
                .padding(pad)
                .into()
        } else {
            container(menu).padding(pad).into()
        })
    }

    fn file_dropdown(&self) -> Element<'_, Message> {
        let muted = theme::text_muted_color();
        let mut menu = column![].spacing(2);
        for (label, message) in [
            ("New Project (Ctrl+N)", Message::NewProject),
            ("Open Project… (Ctrl+O)", Message::OpenModel),
            ("Import Model… (Ctrl+I)", Message::ImportModel),
            ("Save Project (Ctrl+S)", Message::SaveProject),
            ("Save Project As… (Ctrl+Shift+S)", Message::SaveProjectAs),
        ] {
            menu = menu.push(dropdown_item(label, message));
        }
        menu = menu.push(menu_divider());
        for (label, message) in [
            (
                "Export Current Plate (.gcode.3mf)…",
                Message::ExportGcode3mf,
            ),
            (
                "Export All Sliced Plates (.gcode.3mf)…",
                Message::ExportAllPlatesGcode3mf,
            ),
            ("Export STL…", Message::ExportStl),
            ("Export G-code…", Message::ExportGcode),
        ] {
            menu = menu.push(dropdown_item(label, message));
        }
        menu = menu.push(menu_divider());
        menu = menu.push(dropdown_item(
            "Preferences… (Ctrl+,)",
            Message::Prefs(PrefsMsg::Open),
        ));
        if !self.recent_models.is_empty() {
            menu = menu.push(menu_divider());
            menu = menu
                .push(container(text("Recent Projects").size(10).color(muted)).padding([2, 10]));
            for path in self.recent_models.iter().take(6) {
                let label = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("model")
                    .to_string();
                menu = menu.push(dropdown_item(label, Message::OpenRecent(path.clone())));
            }
        }
        container(menu)
            .padding(4)
            .width(240)
            .style(|_| theme::dropdown())
            .into()
    }

    fn edit_dropdown(&self) -> Element<'_, Message> {
        let mut menu = column![].spacing(2);
        for (label, message) in [
            ("Undo (Ctrl+Z)", Message::PrepareExt(PrepareExtMsg::Undo)),
            (
                "Redo (Ctrl+Shift+Z)",
                Message::PrepareExt(PrepareExtMsg::Redo),
            ),
        ] {
            menu = menu.push(dropdown_item(label, message));
        }
        menu = menu.push(menu_divider());
        for (label, message) in [
            ("Copy (Ctrl+C)", Message::CopySelected),
            ("Paste (Ctrl+V)", Message::PasteSelected),
            ("Select All (Ctrl+A)", Message::SelectAllObjects),
            (
                "Delete Selected (Del)",
                Message::PrepareExt(PrepareExtMsg::DeleteSelectedObject),
            ),
        ] {
            menu = menu.push(dropdown_item(label, message));
        }
        menu = menu.push(menu_divider());
        for (label, message) in [
            ("Center on Bed", Message::CenterSelected),
            ("Arrange All (A)", Message::Arrange),
            ("Preferences… (Ctrl+,)", Message::Prefs(PrefsMsg::Open)),
        ] {
            menu = menu.push(dropdown_item(label, message));
        }
        container(menu)
            .padding(4)
            .width(220)
            .style(|_| theme::dropdown())
            .into()
    }

    fn view_dropdown(&self) -> Element<'_, Message> {
        let muted = theme::text_muted_color();
        let mut menu =
            column![container(text("Camera").size(10).color(muted)).padding([2, 10]),].spacing(2);
        for (label, message) in [
            ("Isometric (Ctrl+0)", Message::CameraView(CameraView::Iso)),
            ("Top (Ctrl+1)", Message::CameraView(CameraView::Top)),
            ("Bottom (Ctrl+2)", Message::CameraBottom),
            ("Front (Ctrl+3)", Message::CameraView(CameraView::Front)),
            ("Back (Ctrl+4)", Message::CameraView(CameraView::Back)),
            ("Left (Ctrl+5)", Message::CameraView(CameraView::Left)),
            ("Right (Ctrl+6)", Message::CameraView(CameraView::Right)),
            ("Zoom to Fit (Z)", Message::CameraView(CameraView::Fit)),
        ] {
            menu = menu.push(dropdown_item(label, message));
        }
        menu = menu.push(menu_divider());
        let axes_label = if self.show_axes {
            "✓ Show Axes"
        } else {
            "  Show Axes"
        };
        let grid_label = if self.prefs_state.prefs.show_grid {
            "✓ Show Build Plate Grid"
        } else {
            "  Show Build Plate Grid"
        };
        menu = menu
            .push(dropdown_item(
                axes_label,
                Message::ShowAxes(!self.show_axes),
            ))
            .push(dropdown_item(
                grid_label,
                Message::Prefs(PrefsMsg::ShowGrid(!self.prefs_state.prefs.show_grid)),
            ));
        menu = menu.push(menu_divider());
        menu = menu.push(container(text("Theme").size(10).color(muted)).padding([2, 10]));
        for &theme_opt in AppearanceTheme::ALL {
            let check = if self.prefs_state.prefs.appearance == theme_opt {
                "✓ "
            } else {
                "  "
            };
            menu = menu.push(dropdown_item(
                format!("{check}{}", theme_opt.label()),
                Message::Prefs(PrefsMsg::Appearance(theme_opt)),
            ));
        }
        container(menu)
            .padding(4)
            .width(235)
            .style(|_| theme::dropdown())
            .into()
    }

    fn help_dropdown(&self) -> Element<'_, Message> {
        let menu = column![
            dropdown_item("Keyboard Shortcuts", Message::ShowShortcutsModal(true)),
            dropdown_item("About Elysian Studio", Message::ShowAboutModal(true)),
        ]
        .spacing(2);
        container(menu)
            .padding(4)
            .width(210)
            .style(|_| theme::dropdown())
            .into()
    }

    fn slice_dropdown(&self) -> Element<'_, Message> {
        let muted = theme::text_muted_color();
        let mut menu = column![
            dropdown_item("Slice plate", Message::SliceAll(false)),
            dropdown_item("Slice all", Message::SliceAll(true)),
            menu_divider(),
            container(text("Backend (this session)").size(10).color(muted)).padding([2, 10]),
        ]
        .spacing(2);
        for choice in [None, Some(CudaKernel::Simt), Some(CudaKernel::Tile)] {
            let check = if self.slice_cuda == choice {
                "✓ "
            } else {
                "  "
            };
            let label = choice.map_or("Default", CudaKernel::label);
            menu = menu.push(dropdown_item(
                format!("{check}{label}"),
                Message::SliceCuda(choice),
            ));
        }
        container(menu)
            .padding(4)
            .width(220)
            .style(|_| theme::dropdown())
            .into()
    }

    fn split_dropdown(&self, options: &[(&'static str, Message)]) -> Element<'_, Message> {
        let mut menu = column![].spacing(2);
        for (label, message) in options {
            menu = menu.push(dropdown_item(*label, message.clone()));
        }
        container(menu)
            .padding(4)
            .width(220)
            .style(|_| theme::dropdown())
            .into()
    }

    fn slice_header_group(&self) -> Element<'_, Message> {
        let label = if self.slice_all {
            "Slice all"
        } else {
            "Slice plate"
        };
        let main = container(
            button(text(label).size(theme::BODY_SIZE).color(theme::PREPARE))
                .padding([4, 10])
                .style(|_, status| theme::slice_plate(status))
                .on_press(Message::Slice),
        )
        .style(|_| container::Style {
            border: iced::Border {
                color: theme::PREPARE,
                width: 1.0,
                radius: theme::RADIUS.into(),
            },
            ..container::Style::default()
        });
        self.header_split(Message::ToggleSliceMenu, main.into(), true)
    }

    fn print_header_group(&self) -> Element<'_, Message> {
        let label = if self.print_export {
            "Export plate sliced file"
        } else {
            "Print plate"
        };
        let main = container(
            button(text(label).size(theme::BODY_SIZE).color(iced::Color::WHITE))
                .padding([4, 10])
                .style(|_, status| theme::print_plate(status))
                .on_press(Message::Send),
        )
        .style(|_| container::Style {
            background: Some(iced::Background::Color(theme::PREPARE)),
            border: iced::Border {
                color: theme::PREPARE,
                width: 1.0,
                radius: theme::RADIUS.into(),
            },
            ..container::Style::default()
        });
        self.header_split(Message::TogglePrintMenu, main.into(), false)
    }

    fn header_split<'a>(
        &self,
        toggle: Message,
        main: Element<'a, Message>,
        outlined: bool,
    ) -> Element<'a, Message> {
        let chevron_color = if outlined {
            theme::PREPARE
        } else {
            Color::WHITE
        };
        let chevron = container(
            button(text("▾").size(theme::BODY_SIZE).color(chevron_color))
                .padding([4, 6])
                .style(move |_, status| {
                    if outlined {
                        theme::slice_plate(status)
                    } else {
                        theme::print_plate(status)
                    }
                })
                .on_press(toggle),
        )
        .style(move |_| container::Style {
            background: if outlined {
                None
            } else {
                Some(Background::Color(theme::PREPARE))
            },
            border: Border {
                color: theme::PREPARE,
                width: 1.0,
                radius: theme::RADIUS.into(),
            },
            ..container::Style::default()
        });
        // Bambu Studio split button places the dropdown chevron on the RIGHT.
        row![main, chevron]
            .spacing(1)
            .align_y(Alignment::Center)
            .into()
    }

    fn workspace_tab(
        &self,
        label: &'static str,
        workspace: Workspace,
        fill: iced::Color,
    ) -> Element<'_, Message> {
        let active = self.workspace == workspace;
        let label_color = if active {
            iced::Color::WHITE
        } else {
            theme::text_muted_color()
        };
        container(
            button(text(label).size(theme::BODY_SIZE).color(label_color))
                .padding([4, 11])
                .style(move |_, status| theme::notebook_tab(active, fill, status))
                .on_press(Message::Workspace(workspace)),
        )
        .style(move |_| {
            if active {
                container::Style {
                    background: Some(iced::Background::Color(fill)),
                    border: iced::Border {
                        color: fill,
                        width: 1.0,
                        radius: theme::RADIUS.into(),
                    },
                    ..container::Style::default()
                }
            } else {
                container::Style::default()
            }
        })
        .into()
    }

    pub(crate) fn home_page(&self) -> Element<'_, Message> {
        let fg = theme::text_color();
        let muted = theme::text_muted_color();

        // Left navigation & account rail (Bambu Studio Home layout)
        let active_printer = self.machine_name.as_deref().unwrap_or("Bambu Lab Printer");
        let account_title = if self.has_bearer {
            if self.cloud_user.is_empty() {
                "Bambu Cloud Connected".to_string()
            } else {
                format!("User {}", self.cloud_user)
            }
        } else {
            "Local Workspace".to_string()
        };
        let account_sub = if self.has_bearer {
            let region = if self.cloud_region.is_empty() {
                "us"
            } else {
                self.cloud_region.as_str()
            };
            format!(
                "Region: {} · {} device(s)",
                region.to_uppercase(),
                self.cloud_devices.len().max(self.imported_printers.len())
            )
        } else {
            "Import from Bambu Studio or sign in".to_string()
        };

        let avatar = container(
            text(if self.has_bearer { "B" } else { "E" })
                .size(16)
                .color(Color::WHITE),
        )
        .width(36)
        .height(36)
        .align_x(iced::alignment::Horizontal::Center)
        .align_y(iced::alignment::Vertical::Center)
        .style(|_| container::Style {
            background: Some(Background::Color(theme::PREPARE)),
            border: Border {
                radius: 18.0.into(),
                ..Border::default()
            },
            ..container::Style::default()
        });

        let account_card = container(
            column![
                row![
                    avatar,
                    column![
                        text(account_title).size(13).color(fg),
                        text(account_sub).size(11).color(muted),
                    ]
                    .spacing(2),
                ]
                .spacing(10)
                .align_y(Alignment::Center),
                row![
                    button(
                        text(if self.has_bearer {
                            "Device & Account"
                        } else {
                            "Sign In"
                        })
                        .size(11)
                        .color(fg)
                    )
                    .padding([5, 10])
                    .width(Fill)
                    .style(|_, s| theme::quiet(s))
                    .on_press(Message::Workspace(Workspace::Device)),
                    button(text("Import Studio").size(11).color(fg))
                        .padding([5, 10])
                        .style(|_, s| theme::quiet(s))
                        .on_press(Message::ImportStudio),
                ]
                .spacing(6),
            ]
            .spacing(10),
        )
        .padding(12)
        .width(Fill)
        .style(|_| theme::card());

        let left_rail = container(
            column![
                column![
                    text("Elysian Studio").size(18).color(fg),
                    text(active_printer).size(11).color(theme::PREPARE),
                ]
                .spacing(2),
                account_card,
                text("WORKSPACES").size(10).color(muted),
                rail_nav_button(
                    "Prepare Build Plate",
                    Message::Workspace(Workspace::Prepare)
                ),
                rail_nav_button("Device Monitor", Message::Workspace(Workspace::Device)),
                rail_nav_button(
                    "Calibration Suite",
                    Message::Workspace(Workspace::Calibration),
                ),
                rail_nav_button("Filament Manager", Message::Workspace(Workspace::Filament),),
                rail_nav_button("Project Overview", Message::Workspace(Workspace::Project)),
                Space::new().height(Fill),
                rail_nav_button("Preferences (Ctrl+,)", Message::Prefs(PrefsMsg::Open)),
                rail_nav_button("Keyboard Shortcuts", Message::ShowShortcutsModal(true)),
            ]
            .spacing(8)
            .padding(16),
        )
        .width(248)
        .height(Fill)
        .style(|_| theme::sidebar_pane());

        // Main content: Hero action cards + Recent Projects grid
        let hero_actions = row![
            home_action_card(
                "+ New Project",
                "Start with a fresh build plate",
                true,
                Message::NewProject,
            ),
            home_action_card(
                "Open Project",
                "Open a .3mf project with full settings",
                false,
                Message::OpenModel,
            ),
            home_action_card(
                "Import 3D Model",
                "Append .stl, .3mf, .obj, or .svg onto plate",
                false,
                Message::ImportModel,
            ),
        ]
        .spacing(12);

        let mut recent_section = column![row![
            text("Recently Opened").size(15).color(fg),
            Space::new().width(8),
            container(
                text(format!("{}", self.recent_models.len()))
                    .size(11)
                    .color(muted)
            )
            .padding([2, 8])
            .style(|_| theme::chip()),
        ]
        .align_y(Alignment::Center),]
        .spacing(12);

        if self.recent_models.is_empty() {
            recent_section = recent_section.push(
                container(
                    column![
                        text("No recent projects yet").size(14).color(fg),
                        text("Open a .3mf project or import an .stl / .obj / .svg mesh to see your recent models here.")
                            .size(12)
                            .color(muted),
                    ]
                    .spacing(6),
                )
                .padding(24)
                .width(Fill)
                .style(|_| theme::card()),
            );
        } else {
            let cards_per_row = 3usize;
            for chunk in self.recent_models.chunks(cards_per_row) {
                let mut grid_row = row![].spacing(12);
                for path in chunk {
                    let filename = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("project.3mf")
                        .to_string();
                    let parent = path
                        .parent()
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or("")
                        .to_string();
                    let ext_badge = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("3MF")
                        .to_ascii_uppercase();
                    let thumb_area: Element<'_, Message> =
                        if let Some(handle) = self.recent_thumb(path) {
                            container(
                                image(handle)
                                    .width(Fill)
                                    .height(112)
                                    .content_fit(ContentFit::Contain),
                            )
                            .width(Fill)
                            .height(118)
                            .align_x(iced::alignment::Horizontal::Center)
                            .align_y(iced::alignment::Vertical::Center)
                            .style(|_| theme::chip())
                            .into()
                        } else {
                            container(
                                column![
                                    text(ext_badge).size(16).color(theme::PREPARE),
                                    text("3D Model").size(10).color(muted),
                                ]
                                .spacing(2)
                                .align_x(Alignment::Center),
                            )
                            .width(Fill)
                            .height(118)
                            .align_x(iced::alignment::Horizontal::Center)
                            .align_y(iced::alignment::Vertical::Center)
                            .style(|_| theme::chip())
                            .into()
                        };
                    let card_content = column![
                        thumb_area,
                        text(filename).size(12).color(fg),
                        text(if parent.is_empty() {
                            "Local file".to_string()
                        } else {
                            parent
                        })
                        .size(10)
                        .color(muted),
                    ]
                    .spacing(6);
                    grid_row = grid_row.push(
                        button(container(card_content).padding(10).width(Fill))
                            .width(Fill)
                            .padding(0)
                            .style(|_, s| theme::quiet(s))
                            .on_press(Message::OpenRecent(path.clone())),
                    );
                }
                for _ in chunk.len()..cards_per_row {
                    grid_row = grid_row.push(Space::new().width(Fill));
                }
                recent_section = recent_section.push(grid_row);
            }
        }

        let main_content = scrollable(
            container(
                column![
                    column![
                        text("Welcome back").size(20).color(fg),
                        text("Start a new multi-plate project or resume a recent print.")
                            .size(12)
                            .color(muted),
                    ]
                    .spacing(4),
                    hero_actions,
                    recent_section,
                ]
                .spacing(18)
                .padding(24),
            )
            .width(Fill),
        )
        .style(theme::scroll)
        .width(Fill)
        .height(Fill);

        container(row![left_rail, main_content].height(Fill).width(Fill))
            .width(Fill)
            .height(Fill)
            .style(|_| theme::header_bar())
            .into()
    }

    pub(crate) fn project_page(&self) -> Element<'_, Message> {
        let fg = theme::text_color();
        let muted = theme::text_muted_color();
        let tokens = theme::tokens();

        let file_badge = self
            .project_file
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(String::from)
            .unwrap_or_else(|| "Unsaved project".into());

        let header = row![
            column![
                text("Project Overview").size(18).color(fg),
                text(file_badge).size(12).color(muted),
            ]
            .spacing(2),
            Space::new().width(Fill),
            button(text("Save Project").size(12).color(Color::WHITE))
                .padding([6, 12])
                .style(|_, s| theme::print_plate(s))
                .on_press(Message::SaveProject),
            button(text("Save As…").size(12).color(fg))
                .padding([6, 12])
                .style(|_, s| theme::quiet(s))
                .on_press(Message::SaveProjectAs),
            button(text("Slice All Plates").size(12).color(theme::PREPARE))
                .padding([6, 12])
                .style(|_, s| theme::slice_plate(s))
                .on_press(Message::SliceAllNow),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let license_options: Vec<String> =
            PROJECT_LICENSES.iter().map(|s| (*s).to_string()).collect();
        let meta_card = container(
            column![
                text("Project Metadata").size(14).color(fg),
                field_group(
                    "Title",
                    text_input("Project title", &self.project_meta.title)
                        .on_input(|s| Message::Project(ProjectMsg::Title(s)))
                        .style(theme::field)
                        .into(),
                ),
                field_group(
                    "Author / Designer",
                    text_input("Author name", &self.project_meta.author)
                        .on_input(|s| Message::Project(ProjectMsg::Author(s)))
                        .style(theme::field)
                        .into(),
                ),
                field_group(
                    "License",
                    pick_list(
                        license_options,
                        Some(self.project_meta.license.clone()),
                        |s| Message::Project(ProjectMsg::License(s)),
                    )
                    .width(Fill)
                    .style(theme::choice)
                    .menu_style(theme::menu)
                    .into(),
                ),
                field_group(
                    "Description",
                    text_input(
                        "Short print description & assembly notes",
                        &self.project_meta.description
                    )
                    .on_input(|s| Message::Project(ProjectMsg::Description(s)))
                    .style(theme::field)
                    .into(),
                ),
                field_group(
                    "Build Notes",
                    text_input(
                        "Recommended supports, bed adhesion, hardware BOM…",
                        &self.project_meta.notes
                    )
                    .on_input(|s| Message::Project(ProjectMsg::Notes(s)))
                    .style(theme::field)
                    .into(),
                ),
            ]
            .spacing(10),
        )
        .padding(14)
        .width(Fill)
        .style(|_| theme::card());

        let mut recent_col = column![text("Recent Projects").size(14).color(fg)].spacing(6);
        if self.recent_models.is_empty() {
            recent_col = recent_col.push(
                text("No recent projects recorded yet.")
                    .size(12)
                    .color(muted),
            );
        } else {
            for path in self.recent_models.iter().take(6) {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("project.3mf")
                    .to_string();
                let item_row: Element<'_, Message> = if let Some(h) = self.recent_thumb(path) {
                    row![
                        image(h)
                            .width(36)
                            .height(36)
                            .content_fit(ContentFit::Contain),
                        text(name).size(12).color(fg),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center)
                    .into()
                } else {
                    text(name).size(12).color(fg).into()
                };
                recent_col = recent_col.push(
                    button(item_row)
                        .padding([6, 10])
                        .width(Fill)
                        .style(|_, s| theme::quiet(s))
                        .on_press(Message::OpenRecent(path.clone())),
                );
            }
        }
        let recents_card = container(recent_col)
            .padding(14)
            .width(Fill)
            .style(|_| theme::card());

        let mut total_time_s = 0.0f64;
        let mut total_g = 0.0f64;
        let mut total_cost = 0.0f64;
        let mut total_waste_g = 0.0f64;
        for cached in self.plate_slice_cache.values() {
            let s = cached.toolpaths.summary();
            total_time_s += s.total_time_s;
            total_g += s.total_filament_g;
            total_cost += s.total_cost;
            total_waste_g += s.total_waste_g;
        }
        if self.plate_slice_cache.is_empty() {
            let s = self.scene.preview_summary();
            total_time_s = s.total_time_s;
            total_g = s.total_filament_g;
            total_cost = s.total_cost;
            total_waste_g = s.total_waste_g;
        }

        let mut bom_rows = column![row![
            text("Bill of Materials (BOM)").size(14).color(fg),
            Space::new().width(Fill),
            text(format!(
                "{} · {:.1}g · ${:.2} (waste {:.1}g)",
                if total_time_s > 0.0 {
                    format_eta(total_time_s)
                } else {
                    "Unsliced".into()
                },
                total_g,
                total_cost,
                total_waste_g
            ))
            .size(11)
            .color(theme::PREVIEW),
        ]
        .align_y(Alignment::Center),]
        .spacing(6);

        let card_border = tokens.card_border;
        for (idx, slot) in self.filament_slots.iter().enumerate() {
            let rgb = parse_hex_rgb(&slot.colour);
            let swatch_c = Color::from_rgb(rgb[0], rgb[1], rgb[2]);
            let mapped = self.settings.filament_map.get(idx).copied().unwrap_or(1);
            let ext_tag = match mapped {
                1 => "Left (T0)",
                2 => "Right (T1)",
                _ => "Auto",
            };
            bom_rows = bom_rows.push(
                container(
                    row![
                        container(Space::new())
                            .width(12)
                            .height(12)
                            .style(move |_| container::Style {
                                background: Some(Background::Color(swatch_c)),
                                border: Border {
                                    radius: 3.0.into(),
                                    color: card_border,
                                    width: 1.0,
                                },
                                ..container::Style::default()
                            }),
                        text(format!("F{} · {}", idx + 1, slot.name))
                            .size(12)
                            .color(fg),
                        Space::new().width(Fill),
                        text(format!("{} · {ext_tag}", slot.filament_type))
                            .size(11)
                            .color(muted),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .padding([6, 10])
                .width(Fill)
                .style(|_| theme::chip()),
            );
        }
        let bom_card = container(bom_rows)
            .padding(14)
            .width(Fill)
            .style(|_| theme::card());

        let plate_count = self.plate_count();
        let mut plates_col = column![row![
            text("Plates Overview").size(14).color(fg),
            Space::new().width(Fill),
            text(format!(
                "{plate_count} plate(s) · {} cached",
                self.plate_slice_cache.len()
            ))
            .size(11)
            .color(muted),
        ]
        .align_y(Alignment::Center),]
        .spacing(6);

        for i in 0..plate_count {
            let pname = self
                .model
                .as_ref()
                .and_then(|m| m.plates.get(i))
                .map(|p| p.name.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("Plate {}", i + 1));
            let obj_count = self
                .model
                .as_ref()
                .map(|m| m.plate_object_indices(i).len())
                .unwrap_or(0);
            let cached = self.plate_slice_cache.get(&i);
            let fresh = self.plate_is_fresh(i);
            let (status_txt, status_col, stats_txt) = match cached {
                Some(c) => {
                    let s = c.toolpaths.summary();
                    (
                        if fresh { "Sliced" } else { "Stale" },
                        if fresh {
                            theme::PREPARE
                        } else {
                            theme::PLATE_ORANGE
                        },
                        format!(
                            "{} layers · {} · {:.1}g",
                            s.layer_count,
                            format_eta(s.total_time_s),
                            s.total_filament_g
                        ),
                    )
                }
                None => ("Unsliced", tokens.inactive_hover, "Not sliced yet".into()),
            };

            let active_plate = i == self.plate;
            let inactive_bg = tokens.inactive_hover;
            plates_col = plates_col.push(
                container(
                    row![
                        container(text(format!("{:02}", i + 1)).size(12).color(Color::WHITE))
                            .padding([4, 8])
                            .style(move |_| container::Style {
                                background: Some(Background::Color(if active_plate {
                                    theme::PREPARE
                                } else {
                                    inactive_bg
                                })),
                                border: Border {
                                    radius: 4.0.into(),
                                    ..Border::default()
                                },
                                ..container::Style::default()
                            }),
                        column![
                            row![
                                text(pname).size(13).color(fg),
                                container(text(status_txt).size(10).color(Color::WHITE))
                                    .padding([1, 6])
                                    .style(move |_| container::Style {
                                        background: Some(Background::Color(status_col)),
                                        border: Border {
                                            radius: 3.0.into(),
                                            ..Border::default()
                                        },
                                        ..container::Style::default()
                                    }),
                            ]
                            .spacing(8)
                            .align_y(Alignment::Center),
                            text(format!("{obj_count} object(s) · {stats_txt}"))
                                .size(11)
                                .color(muted),
                        ]
                        .spacing(2),
                        Space::new().width(Fill),
                        button(text("Prepare").size(11).color(fg))
                            .padding([4, 8])
                            .style(|_, s| theme::quiet(s))
                            .on_press(Message::Project(ProjectMsg::OpenPlatePrepare(i))),
                        button(text("Preview").size(11).color(fg))
                            .padding([4, 8])
                            .style(|_, s| theme::quiet(s))
                            .on_press(Message::Project(ProjectMsg::OpenPlatePreview(i))),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .padding([8, 10])
                .width(Fill)
                .style(|_| theme::chip()),
            );
        }

        let plates_card = container(plates_col)
            .padding(14)
            .width(Fill)
            .style(|_| theme::card());

        let columns_layout = row![
            column![meta_card, recents_card].spacing(12).width(Fill),
            column![bom_card, plates_card].spacing(12).width(Fill),
        ]
        .spacing(16);

        scrollable(
            container(column![header, columns_layout].spacing(16).padding(20))
                .width(Fill)
                .style(|_| theme::sidebar_pane()),
        )
        .style(theme::scroll)
        .height(Fill)
        .width(Fill)
        .into()
    }

    pub(crate) fn calibration_page(&self) -> Element<'_, Message> {
        let fg = theme::text_color();
        let muted = theme::text_muted_color();
        let cal = &self.calibration;

        let header = row![
            column![
                text("Calibration Suite").size(18).color(fg),
                text("Procedural multi-coupon & Z-band G-code calibration generators + on-device printer routines")
                    .size(12)
                    .color(muted),
            ]
            .spacing(2),
            Space::new().width(Fill),
            container(text(&cal.status_note).size(11).color(muted))
                .padding([5, 10])
                .style(|_| theme::chip()),
        ]
        .align_y(Alignment::Center);

        let mut tool_strip = row![].spacing(6);
        for &kind in CalibrationKind::ALL {
            let active = cal.active_kind == kind;
            tool_strip = tool_strip.push(
                button(text(kind.short_label()).size(12).color(if active {
                    Color::WHITE
                } else {
                    muted
                }))
                .padding([6, 11])
                .style(move |_, s| theme::notebook_tab(active, theme::PREPARE, s))
                .on_press(Message::CalibrationTool(CalibrationMsg::SelectKind(kind))),
            );
        }

        let params_body: Element<'_, Message> = match cal.active_kind {
            CalibrationKind::FlowDynamics => column![
                text("Flow Dynamics (Pressure Advance / K-Factor)")
                    .size(14)
                    .color(fg),
                text("Generates a stepped chevron PA pattern plate with automatic per-band M900 K{value} G-code overrides.")
                    .size(12)
                    .color(muted),
                row![
                    field_group(
                        "Start K",
                        text_input("0.00", &cal.pa_start)
                            .on_input(|s| Message::CalibrationTool(CalibrationMsg::PaStart(s)))
                            .style(theme::field)
                            .into(),
                    ),
                    field_group(
                        "End K",
                        text_input("0.08", &cal.pa_end)
                            .on_input(|s| Message::CalibrationTool(CalibrationMsg::PaEnd(s)))
                            .style(theme::field)
                            .into(),
                    ),
                    field_group(
                        "Step K",
                        text_input("0.005", &cal.pa_step)
                            .on_input(|s| Message::CalibrationTool(CalibrationMsg::PaStep(s)))
                            .style(theme::field)
                            .into(),
                    ),
                ]
                .spacing(10),
            ]
            .spacing(10)
            .into(),
            CalibrationKind::FlowRatePass1 => column![
                text("Flow Rate Calibration — Pass 1 (Coarse)")
                    .size(14)
                    .color(fg),
                text("Generates 9 individual test coupons spanning -20% to +20% flow ratio in 5% steps with per-object flow_ratio overrides.")
                    .size(12)
                    .color(muted),
                field_group(
                    "Base Flow Ratio",
                    text_input("0.98", &cal.flow_ratio)
                        .on_input(|s| Message::CalibrationTool(CalibrationMsg::FlowRatio(s)))
                        .style(theme::field)
                        .into(),
                ),
            ]
            .spacing(10)
            .into(),
            CalibrationKind::FlowRatePass2 => column![
                text("Flow Rate Calibration — Pass 2 (Fine)")
                    .size(14)
                    .color(fg),
                text("Generates 10 fine-tuning coupons spanning -9% to 0% in 1% steps with per-object flow_ratio overrides.")
                    .size(12)
                    .color(muted),
                field_group(
                    "Pass 1 Flow Ratio",
                    text_input("0.98", &cal.flow_ratio)
                        .on_input(|s| Message::CalibrationTool(CalibrationMsg::FlowRatio(s)))
                        .style(theme::field)
                        .into(),
                ),
            ]
            .spacing(10)
            .into(),
            CalibrationKind::MaxVolumetric => column![
                text("Max Volumetric Speed Test").size(14).color(fg),
                text("Generates a stepped thin-wall volumetric flow tower increasing flow across Z height bands.")
                    .size(12)
                    .color(muted),
                row![
                    field_group(
                        "Start Flow (mm³/s)",
                        text_input("5", &cal.vol_start)
                            .on_input(|s| Message::CalibrationTool(CalibrationMsg::VolStart(s)))
                            .style(theme::field)
                            .into(),
                    ),
                    field_group(
                        "End Flow (mm³/s)",
                        text_input("25", &cal.vol_end)
                            .on_input(|s| Message::CalibrationTool(CalibrationMsg::VolEnd(s)))
                            .style(theme::field)
                            .into(),
                    ),
                    field_group(
                        "Step (mm³/s)",
                        text_input("1.0", &cal.vol_step)
                            .on_input(|s| Message::CalibrationTool(CalibrationMsg::VolStep(s)))
                            .style(theme::field)
                            .into(),
                    ),
                ]
                .spacing(10),
            ]
            .spacing(10)
            .into(),
            CalibrationKind::TempTower => column![
                text("Temperature Tower").size(14).color(fg),
                text("Generates a stacked bridge & overhang tower with automatic per-Z-band M104 S{temp} nozzle temperature changes.")
                    .size(12)
                    .color(muted),
                row![
                    field_group(
                        "Start Temp (°C)",
                        text_input("230", &cal.temp_start)
                            .on_input(|s| Message::CalibrationTool(CalibrationMsg::TempStart(s)))
                            .style(theme::field)
                            .into(),
                    ),
                    field_group(
                        "End Temp (°C)",
                        text_input("190", &cal.temp_end)
                            .on_input(|s| Message::CalibrationTool(CalibrationMsg::TempEnd(s)))
                            .style(theme::field)
                            .into(),
                    ),
                    field_group(
                        "Step (°C)",
                        text_input("5", &cal.temp_step)
                            .on_input(|s| Message::CalibrationTool(CalibrationMsg::TempStep(s)))
                            .style(theme::field)
                            .into(),
                    ),
                ]
                .spacing(10),
            ]
            .spacing(10)
            .into(),
            CalibrationKind::Retraction => column![
                text("Retraction Stringing Tower").size(14).color(fg),
                text("Generates twin tapered stringing towers with stepped retraction distance across Z bands.")
                    .size(12)
                    .color(muted),
                row![
                    field_group(
                        "Start Retraction (mm)",
                        text_input("0.2", &cal.retract_start)
                            .on_input(|s| Message::CalibrationTool(CalibrationMsg::RetractStart(s)))
                            .style(theme::field)
                            .into(),
                    ),
                    field_group(
                        "End Retraction (mm)",
                        text_input("2.0", &cal.retract_end)
                            .on_input(|s| Message::CalibrationTool(CalibrationMsg::RetractEnd(s)))
                            .style(theme::field)
                            .into(),
                    ),
                    field_group(
                        "Step (mm)",
                        text_input("0.2", &cal.retract_step)
                            .on_input(|s| Message::CalibrationTool(CalibrationMsg::RetractStep(s)))
                            .style(theme::field)
                            .into(),
                    ),
                ]
                .spacing(10),
            ]
            .spacing(10)
            .into(),
        };

        let generator_card = container(
            column![
                tool_strip,
                params_body,
                row![
                    button(
                        text("Generate Test Model in Prepare")
                            .size(12)
                            .color(Color::WHITE)
                    )
                    .padding([7, 14])
                    .style(|_, s| theme::print_plate(s))
                    .on_press(Message::CalibrationTool(CalibrationMsg::GeneratePlate)),
                    button(text("Load Calibration Block").size(12).color(fg))
                        .padding([7, 12])
                        .style(|_, s| theme::quiet(s))
                        .on_press(Message::Calibration),
                ]
                .spacing(8),
            ]
            .spacing(14),
        )
        .padding(16)
        .width(Fill)
        .style(|_| theme::card());

        let printer_label = self.machine_name.as_deref().unwrap_or("Bambu Lab Printer");
        let conn_status = if !self.host.is_empty() && !self.access_code.is_empty() {
            format!("LAN Ready ({})", self.host)
        } else if self.has_bearer && !self.serial.is_empty() {
            format!("Cloud Ready ({})", self.serial)
        } else {
            "No Printer Connected".into()
        };
        let printer_busy = self.is_printer_actively_printing();

        let mut device_col = column![row![
            column![
                text("Printer On-Device Calibration").size(14).color(fg),
                text(format!("{printer_label} · {conn_status}"))
                    .size(11)
                    .color(muted),
            ]
            .spacing(2),
            Space::new().width(Fill),
            container(
                text("MQTT print.calibration")
                    .size(10)
                    .color(theme::PREVIEW)
            )
            .padding([3, 8])
            .style(|_| theme::chip()),
        ]
        .align_y(Alignment::Center),]
        .spacing(12);

        if printer_busy {
            device_col = device_col.push(
                container(
                    text(format!(
                        "Safety Lock: Printer is currently {} — on-device calibration is blocked until idle.",
                        self.machine.gcode_state
                    ))
                    .size(11)
                    .color(theme::PLATE_ORANGE),
                )
                .padding([8, 12])
                .width(Fill)
                .style(|_| theme::chip()),
            );
        }

        device_col = device_col
            .push(
                row![
                    printer_cal_card(
                        "Auto Bed Leveling",
                        "Full mesh bed probing before prints (bit 1)",
                        "Run Bed Level",
                        Message::CalibrationTool(CalibrationMsg::RequestPrinterCalibration {
                            bitmask: 0x02,
                            label: "Auto Bed Leveling",
                        }),
                    ),
                    printer_cal_card(
                        "Vibration Compensation",
                        "Input shaper XY resonance sweep (bit 2)",
                        "Run Vibration",
                        Message::CalibrationTool(CalibrationMsg::RequestPrinterCalibration {
                            bitmask: 0x04,
                            label: "Vibration Compensation",
                        }),
                    ),
                    printer_cal_card(
                        "Motor Noise Cancellation",
                        "Stepper acoustic phase calibration (bit 3)",
                        "Run Motor Noise",
                        Message::CalibrationTool(CalibrationMsg::RequestPrinterCalibration {
                            bitmask: 0x08,
                            label: "Motor Noise Cancellation",
                        }),
                    ),
                ]
                .spacing(10),
            )
            .push(
                row![
                    printer_cal_card(
                        "Dynamic Flow (Lidar/Eddy)",
                        "On-printer extrusion pressure calibration (bit 0)",
                        "Run Flow Cal",
                        Message::CalibrationTool(CalibrationMsg::RequestPrinterCalibration {
                            bitmask: 0x01,
                            label: "Dynamic Flow Calibration",
                        }),
                    ),
                    printer_cal_card(
                        "H2C Dual-Nozzle Offset",
                        "Align Left (T0) & Right (T1) XY/Z offsets (bit 4)",
                        "Run Nozzle Offset",
                        Message::CalibrationTool(CalibrationMsg::RequestPrinterCalibration {
                            bitmask: 0x10,
                            label: "H2C Dual-Nozzle Offset Calibration",
                        }),
                    ),
                    printer_cal_card(
                        "Full Calibration Routine",
                        "Bed leveling + vibration + motor noise (0x0E)",
                        "Run All",
                        Message::CalibrationTool(CalibrationMsg::RequestPrinterCalibration {
                            bitmask: 0x0E,
                            label: "Full Calibration Routine",
                        }),
                    ),
                ]
                .spacing(10),
            );

        let device_card = container(device_col)
            .padding(16)
            .width(Fill)
            .style(|_| theme::card());

        scrollable(
            container(
                column![header, generator_card, device_card]
                    .spacing(16)
                    .padding(20),
            )
            .width(Fill)
            .style(|_| theme::sidebar_pane()),
        )
        .style(theme::scroll)
        .height(Fill)
        .width(Fill)
        .into()
    }

    pub(crate) fn viewport_stage(&self) -> Element<'_, Message> {
        let viewport = shader(&self.scene).width(Fill).height(Fill);
        let overlays = self.viewport_overlays();
        if self.load_progress.is_some() {
            stack![viewport, overlays, self.load_progress_overlay()]
                .width(Fill)
                .height(Fill)
                .into()
        } else if self.slice_progress.is_some() {
            stack![viewport, overlays, self.slice_progress_overlay()]
                .width(Fill)
                .height(Fill)
                .into()
        } else {
            stack![viewport, overlays].width(Fill).height(Fill).into()
        }
    }

    fn load_progress_overlay(&self) -> Element<'_, Message> {
        let fg = theme::text_color();
        let muted = theme::text_muted_color();
        let (label, fraction) = self
            .load_progress
            .as_ref()
            .map(|p| (p.label.clone(), p.fraction))
            .unwrap_or_else(|| (String::new(), 0.0));
        let card = container(
            column![
                text("Opening project").size(theme::TITLE_SIZE).color(fg),
                text(label).size(theme::BODY_SIZE).color(muted),
                progress_bar(0.0..=1.0, fraction).girth(8),
            ]
            .spacing(10),
        )
        .padding(18)
        .width(320)
        .style(|_| theme::card());
        container(card)
            .width(Fill)
            .height(Fill)
            .align_x(iced::alignment::Horizontal::Center)
            .align_y(iced::alignment::Vertical::Center)
            .into()
    }

    fn slice_progress_overlay(&self) -> Element<'_, Message> {
        let fg = theme::text_color();
        let muted = theme::text_muted_color();
        let (title, label, fraction) = self
            .slice_progress
            .as_ref()
            .map(|p| (p.title.clone(), p.label.clone(), p.fraction))
            .unwrap_or_else(|| ("Slicing plate".into(), String::new(), 0.0));
        let card = container(
            column![
                row![
                    text(title).size(theme::TITLE_SIZE).color(fg),
                    Space::new().width(Fill),
                    text(format!("{:.0}%", (fraction * 100.0).clamp(0.0, 100.0)))
                        .size(12)
                        .color(theme::PREPARE),
                ]
                .align_y(Alignment::Center),
                text(label).size(theme::BODY_SIZE).color(muted),
                progress_bar(0.0..=1.0, fraction).girth(8),
                row![
                    Space::new().width(Fill),
                    button(text("Cancel").size(12).color(Color::WHITE))
                        .padding([5, 14])
                        .style(|_, s| theme::danger(s))
                        .on_press(Message::CancelSlice),
                ],
            ]
            .spacing(10),
        )
        .padding(18)
        .width(360)
        .style(|_| theme::card());
        container(card)
            .width(Fill)
            .height(Fill)
            .align_x(iced::alignment::Horizontal::Center)
            .align_y(iced::alignment::Vertical::Center)
            .into()
    }

    fn viewport_overlays(&self) -> Element<'_, Message> {
        // The 3D wgpu viewport background stays dark across all themes, so HUD text
        // painted directly over the canvas uses fixed high-contrast light ink.
        let hud_fg = Color::from_rgb8(0xEA, 0xEE, 0xF4);
        let hud_muted = Color::from_rgb8(0xA6, 0xAE, 0xBA);
        let fg = theme::text_color();

        let plate_name = text(self.plate_label())
            .size(theme::BODY_SIZE)
            .color(theme::PLATE_ORANGE);
        let badge = text(format!("{:02}", self.plate + 1))
            .size(18)
            .color(hud_fg);
        let mut meta_col = column![row![plate_name, badge].spacing(8)].spacing(2);
        for toast in self.toasts.iter().rev().take(3) {
            meta_col = meta_col.push(text(toast).size(12).color(hud_fg));
        }
        meta_col = meta_col.push(text(self.plate_hint()).size(11).color(hud_muted));
        let meta = container(meta_col)
            .padding([6, 10])
            .style(|_| container::Style {
                background: Some(Background::Color(Color::from_rgba8(18, 20, 24, 0.72))),
                border: Border {
                    color: Color::from_rgba8(255, 255, 255, 0.08),
                    width: 1.0,
                    radius: 6.0.into(),
                },
                ..container::Style::default()
            });

        let top: Element<'_, Message> = if self.workspace == Workspace::Preview {
            row![
                self.plate_switcher(),
                container(
                    text(format!(
                        "Scheme: {}",
                        self.preview_pane.color_scheme.label()
                    ))
                    .size(11)
                    .color(fg),
                )
                .padding([3, 8])
                .style(|_| theme::chip()),
                Space::new().width(Fill),
                text(format!("{:.0} FPS", self.fps)).size(12).color(hud_fg),
            ]
            .spacing(8)
            .align_y(Alignment::Center)
            .into()
        } else {
            // Bambu Studio Prepare top-center horizontal toolbar (already self-centered via Fill spaces).
            self.plater_toolbar()
        };

        let mut bottom = column![self.view_cube(), meta].spacing(8);
        if self.workspace == Workspace::Preview {
            bottom = bottom.push(
                self.preview_pane
                    .view_playback_bar(&self.scene)
                    .map(Message::Preview),
            );
        }

        let chrome: Element<'_, Message> =
            column![top, Space::new().width(Fill).height(Fill), bottom]
                .padding(8)
                .width(Fill)
                .height(Fill)
                .into();

        // Sidebar is docked on the LEFT, so the collapse chevron sits on the LEFT edge of the stage.
        let left_edge = row![self.collapse_chevron(), self.plate_thumb_strip()].spacing(2);

        if self.workspace == Workspace::Preview {
            let max_layer = self.scene.toolpaths.layer_zs.len().saturating_sub(1) as f64;
            let layer = vertical_slider(
                0.0..=max_layer.max(1.0),
                f64::from(self.scene.preview_layer),
                |v| Message::Preview(PreviewMsg::SetMaxLayer(v.round() as u32)),
            )
            .step(1.0)
            .style(theme::range);
            let right_slider = container(layer)
                .padding(iced::Padding {
                    top: 48.0,
                    right: 6.0,
                    bottom: 72.0,
                    left: 4.0,
                })
                .height(Fill)
                .width(30);
            row![left_edge, chrome, right_slider]
                .width(Fill)
                .height(Fill)
                .into()
        } else {
            row![left_edge, chrome].width(Fill).height(Fill).into()
        }
    }

    fn plate_thumb_strip(&self) -> Element<'_, Message> {
        let n = self.plate_count();
        let muted = theme::text_muted_color();
        let mut col = column![].spacing(4);
        for i in 0..n.max(1) {
            let active = i == self.plate;
            let color = if active { iced::Color::WHITE } else { muted };
            col = col.push(
                container(
                    button(text(format!("{}", i + 1)).size(12).color(color))
                        .padding([5, 9])
                        .style(move |_, status| theme::process_tab(active, status))
                        .on_press(Message::Plate(i)),
                )
                .style(move |_| {
                    if active {
                        container::Style {
                            background: Some(iced::Background::Color(theme::PREPARE)),
                            border: iced::Border {
                                radius: theme::RADIUS.into(),
                                width: 0.0,
                                color: iced::Color::TRANSPARENT,
                            },
                            ..container::Style::default()
                        }
                    } else {
                        theme::chip()
                    }
                }),
            );
        }
        col.padding([8, 4]).into()
    }

    fn view_cube(&self) -> Element<'_, Message> {
        let fg = theme::text_color();
        let face = |label: &'static str, msg: Message| {
            button(text(label).size(11).color(fg))
                .padding([2, 6])
                .style(|_, status| theme::quiet(status))
                .on_press(msg)
        };
        column![
            row![
                face("Iso", Message::CameraView(CameraView::Iso)),
                face("Top", Message::CameraView(CameraView::Top)),
                face("Bot", Message::CameraBottom),
                face("Fit", Message::CameraView(CameraView::Fit)),
            ]
            .spacing(2),
            row![
                face("Front", Message::CameraView(CameraView::Front)),
                face("Back", Message::CameraView(CameraView::Back)),
                face("Left", Message::CameraView(CameraView::Left)),
                face("Right", Message::CameraView(CameraView::Right)),
            ]
            .spacing(2),
        ]
        .spacing(2)
        .into()
    }

    fn collapse_chevron(&self) -> Element<'_, Message> {
        let label = if self.sidebar_collapsed { "›" } else { "‹" };
        let fg = theme::text_color();
        container(
            button(text(label).size(16).color(fg))
                .padding([8, 5])
                .style(|_, status| theme::quiet(status))
                .on_press(Message::CollapseSidebar),
        )
        .height(Fill)
        .align_y(Alignment::Center)
        .into()
    }

    fn plate_switcher(&self) -> Element<'_, Message> {
        let fg = theme::text_color();
        row![
            button(text("<").size(12).color(fg))
                .padding([2, 8])
                .style(|_, status| theme::quiet(status))
                .on_press(Message::PlatePrev),
            container(text(format!("{}", self.plate + 1)).size(12).color(fg))
                .padding([4, 10])
                .style(|_| theme::chip()),
            button(text(">").size(12).color(fg))
                .padding([2, 8])
                .style(|_, status| theme::quiet(status))
                .on_press(Message::PlateNext),
        ]
        .spacing(4)
        .align_y(Alignment::Center)
        .into()
    }

    pub(crate) fn context_menu_overlay(&self) -> Option<Element<'_, Message>> {
        let ctx = self.context_menu?;
        let muted = theme::text_muted_color();
        let header_label = match ctx.hit_object {
            Some(i) => format!("Object #{}", i + 1),
            None => "Build Plate".to_string(),
        };
        let mut menu =
            column![container(text(header_label).size(10).color(muted)).padding([3, 10]),]
                .spacing(2);
        if ctx.hit_object.is_some() {
            for (label, act) in [
                ("Clone", ContextAction::Clone),
                ("Center on Bed", ContextAction::Center),
                ("Lay on Face (F)", ContextAction::LayOnFace),
                ("Cut… (C)", ContextAction::Cut),
                ("Split to Objects", ContextAction::Split),
                ("Add Modifier", ContextAction::AddModifier),
                ("Add Negative Volume", ContextAction::AddNegative),
                ("Delete (Del)", ContextAction::Delete),
            ] {
                menu = menu.push(dropdown_item(label, Message::ContextMenuAction(act)));
            }
            menu = menu.push(menu_divider());
        }
        menu = menu.push(dropdown_item(
            "Arrange Plate (A)",
            Message::ContextMenuAction(ContextAction::Arrange),
        ));
        menu = menu.push(dropdown_item("Close Menu", Message::CloseContextMenu));

        let left = ctx.x.clamp(12.0, 960.0);
        let top = ctx.y.clamp(38.0, 480.0);
        Some(
            container(
                container(menu)
                    .padding(4)
                    .width(205)
                    .style(|_| theme::dropdown()),
            )
            .padding(Padding {
                top,
                right: 0.0,
                bottom: 0.0,
                left,
            })
            .width(Fill)
            .height(Fill)
            .into(),
        )
    }

    pub(crate) fn shortcuts_modal_overlay(&self) -> Option<Element<'_, Message>> {
        if !self.show_shortcuts_modal {
            return None;
        }
        let fg = theme::text_color();
        let muted = theme::text_muted_color();
        let rows: &[(&str, &str)] = &[
            (
                "Ctrl+N / Ctrl+O / Ctrl+I",
                "New / Open Project / Import Model",
            ),
            ("Ctrl+S / Ctrl+Shift+S", "Save / Save Project As"),
            ("Ctrl+R", "Slice current plate"),
            ("Ctrl+Z / Ctrl+Shift+Z", "Undo / Redo"),
            ("Ctrl+C / Ctrl+V / Ctrl+A", "Copy / Paste / Select All"),
            ("Delete", "Delete selected object"),
            ("M / R / S", "Move / Rotate / Scale gizmo"),
            ("F", "Lay on Face"),
            ("C", "Cut object"),
            ("N / L / P", "Color Paint / Support Paint / Seam Paint"),
            ("A / U", "Auto-Arrange plate / Measure tool"),
            (
                "Ctrl+0..6 / Z",
                "Camera Iso, Top, Bottom, Front, Back, Left, Right / Fit",
            ),
            ("Up / Down / Left / Right", "Preview step layer / step move"),
            ("Space", "Preview play / pause"),
            ("Esc", "Close active tool, menu, or modal"),
        ];
        let mut body = column![row![
            text("Keyboard Shortcuts").size(16).color(fg),
            Space::new().width(Fill),
            button(text("Close").size(11).color(fg))
                .padding([4, 10])
                .style(|_, s| theme::quiet(s))
                .on_press(Message::ShowShortcutsModal(false)),
        ]
        .align_y(Alignment::Center),]
        .spacing(6);
        for (keys, desc) in rows {
            body = body.push(
                row![
                    container(text(*keys).size(11).color(theme::PREPARE))
                        .padding([2, 8])
                        .width(190)
                        .style(|_| theme::chip()),
                    text(*desc).size(12).color(muted),
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            );
        }
        Some(modal_backdrop(
            container(body)
                .padding(18)
                .width(520)
                .style(|_| theme::card())
                .into(),
        ))
    }

    pub(crate) fn about_modal_overlay(&self) -> Option<Element<'_, Message>> {
        if !self.show_about_modal {
            return None;
        }
        let fg = theme::text_color();
        let muted = theme::text_muted_color();
        let body = column![
            text("Elysian Studio").size(18).color(fg),
            text(format!(
                "Pure-Rust drop-in Bambu Studio replacement · v{}",
                env!("CARGO_PKG_VERSION")
            ))
            .size(12)
            .color(theme::PREPARE),
            text("Vulkan 3D viewport, multi-plate & by-object parallel slicer, Bambu Lab H2C / AMS 2 Pro telemetry, TUTK live camera, and native .gcode.3mf packaging.")
                .size(12)
                .color(muted),
            row![
                Space::new().width(Fill),
                button(text("Close").size(12).color(Color::WHITE))
                    .padding([6, 16])
                    .style(|_, s| theme::print_plate(s))
                    .on_press(Message::ShowAboutModal(false)),
            ],
        ]
        .spacing(12);
        Some(modal_backdrop(
            container(body)
                .padding(20)
                .width(440)
                .style(|_| theme::card())
                .into(),
        ))
    }

    pub(crate) fn calibration_confirm_overlay(&self) -> Option<Element<'_, Message>> {
        let (bitmask, label) = self.calibration_confirm?;
        let fg = theme::text_color();
        let muted = theme::text_muted_color();
        let printer = self.machine_name.as_deref().unwrap_or("Connected Printer");
        let body = column![
            text("Confirm On-Device Calibration").size(16).color(fg),
            text(format!(
                "Start \"{label}\" (bitmask 0x{bitmask:02X}) on {printer}?"
            ))
            .size(13)
            .color(fg),
            text(
                "This moves printer axes and heats components. Make sure the build plate is clear."
            )
            .size(12)
            .color(muted),
            row![
                Space::new().width(Fill),
                button(text("Cancel").size(12).color(fg))
                    .padding([6, 14])
                    .style(|_, s| theme::quiet(s))
                    .on_press(Message::CalibrationTool(
                        CalibrationMsg::CancelPrinterCalibration
                    )),
                button(text("Run Calibration").size(12).color(Color::WHITE))
                    .padding([6, 14])
                    .style(|_, s| theme::print_plate(s))
                    .on_press(Message::CalibrationTool(
                        CalibrationMsg::ConfirmPrinterCalibration
                    )),
            ]
            .spacing(8),
        ]
        .spacing(12);
        Some(modal_backdrop(
            container(body)
                .padding(20)
                .width(440)
                .style(|_| theme::card())
                .into(),
        ))
    }
}

fn modal_backdrop<'a>(content: Element<'a, Message>) -> Element<'a, Message> {
    container(content)
        .width(Fill)
        .height(Fill)
        .align_x(iced::alignment::Horizontal::Center)
        .align_y(iced::alignment::Vertical::Center)
        .style(|_| container::Style {
            background: Some(Background::Color(Color::from_rgba(0.0, 0.0, 0.0, 0.55))),
            ..container::Style::default()
        })
        .into()
}

fn menu_divider<'a>() -> Element<'a, Message> {
    let border_c = theme::tokens().card_border;
    container(Space::new().height(1).width(Fill))
        .padding([2, 6])
        .style(move |_| container::Style {
            background: Some(Background::Color(border_c)),
            ..container::Style::default()
        })
        .into()
}

fn dropdown_item<'a>(label: impl Into<String>, message: Message) -> Element<'a, Message> {
    let fg = theme::text_color();
    button(text(label.into()).size(12).color(fg))
        .padding([6, 12])
        .width(Fill)
        .style(|_, status| theme::dropdown_item(status))
        .on_press(message)
        .into()
}

fn rail_nav_button<'a>(label: &'static str, message: Message) -> Element<'a, Message> {
    let fg = theme::text_color();
    button(text(label).size(12).color(fg))
        .padding([7, 12])
        .width(Fill)
        .style(|_, s| theme::quiet(s))
        .on_press(message)
        .into()
}

fn home_action_card<'a>(
    title: &'static str,
    subtitle: &'static str,
    primary: bool,
    message: Message,
) -> Element<'a, Message> {
    let fg = if primary {
        Color::WHITE
    } else {
        theme::text_color()
    };
    let sub_c = if primary {
        Color::from_rgba(1.0, 1.0, 1.0, 0.85)
    } else {
        theme::text_muted_color()
    };
    button(
        column![
            text(title).size(14).color(fg),
            text(subtitle).size(11).color(sub_c),
        ]
        .spacing(4)
        .padding([10, 14]),
    )
    .width(Fill)
    .style(move |_, s| {
        if primary {
            theme::print_plate(s)
        } else {
            theme::quiet(s)
        }
    })
    .on_press(message)
    .into()
}

fn field_group<'a>(label: &'static str, input: Element<'a, Message>) -> Element<'a, Message> {
    let muted = theme::text_muted_color();
    column![text(label).size(11).color(muted), input]
        .spacing(4)
        .width(Fill)
        .into()
}

fn printer_cal_card<'a>(
    title: &'static str,
    desc: &'static str,
    btn_label: &'static str,
    msg: Message,
) -> Element<'a, Message> {
    let fg = theme::text_color();
    let muted = theme::text_muted_color();
    container(
        column![
            text(title).size(13).color(fg),
            text(desc).size(11).color(muted),
            Space::new().height(4),
            button(text(btn_label).size(11).color(fg))
                .padding([5, 10])
                .style(|_, s| theme::quiet(s))
                .on_press(msg),
        ]
        .spacing(4),
    )
    .padding(12)
    .width(Fill)
    .style(|_| theme::chip())
    .into()
}
