mod art;
mod firmware;
mod profile;
mod tester;
mod updates;

use std::time::Duration;

use gpui::{
    App, Background, ClickEvent, Context, Div, FocusHandle, FontWeight, KeyDownEvent, Pixels,
    Point, ScrollHandle, SharedString, Stateful, Task, Window, div, linear_color_stop,
    linear_gradient, prelude::*, px, rgb, rgba,
};

use crate::{
    CloseWindow,
    input::{Devices, usb_devices},
    profile_editor::{Job, Layout, Operation, PaddleMode, ProfileEditor, Status},
    quit_guard::QuitGuard,
    tester::{ControllerPress, Tester},
    updates::Update,
    usb_paddles::UsbPaddles,
};

pub(crate) use art::StudioAssets;
use profile::{Angle, Control};

const BG: u32 = 0x24272a;
const FIELD: u32 = 0x292e34;
const LINE: u32 = 0x41464c;
const TEXT: u32 = 0xe4e7eb;
const MUTED: u32 = 0xa6adb5;
const ACCENT: u32 = 0x79d9c7;
const ACCENT_TEXT: u32 = 0xa4e5d8;
const ACCENT_BRIGHT: u32 = 0xc4eee5;
const ACCENT_SURFACE: u32 = 0x253d3b;
const ACCENT_BORDER: u32 = 0x5d9a90;
const ACCENT_SELECTION: u32 = 0x36524e;
const PRIMARY_INK: u32 = 0x102825;
const STATUS_TEXT: u32 = 0xc7cfd6;
const WARNING: u32 = 0xe0b77e;
const ERROR: u32 = 0xffb4a9;
const COMPACT_WIDTH: f32 = 765.;
const POPUP_ROWS: usize = 7;
const POPUP_ROW_HEIGHT: f32 = 28.;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dialog {
    Help,
    AppUpdates,
    Diagnostics,
    Review,
    Recovery,
    Error,
    Firmware,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProfileSource {
    Usb,
    Bluetooth,
}

#[derive(Clone)]
enum Choice {
    Keep,
    Layer(Layout),
    Mode(PaddleMode),
    Input(Control),
    Output(Control, String),
}

struct Popup {
    position: Point<Pixels>,
    items: Vec<(String, Choice)>,
    selected: usize,
    origin: Option<FocusHandle>,
    scroll: ScrollHandle,
}

pub(crate) struct Studio {
    real: ProfileEditor,
    #[cfg(debug_assertions)]
    demo: Option<ProfileEditor>,
    #[cfg(debug_assertions)]
    demo_active: bool,
    #[cfg(debug_assertions)]
    interrupt_demo: bool,
    quit_guard: QuitGuard,
    tester: Tester,
    usb_paddles: UsbPaddles,
    firmware: firmware::State,
    followed_profile: Option<(ProfileSource, u8)>,
    rendered_press: Option<ControllerPress>,
    active: bool,
    angle: Angle,
    face: Control,
    shoulder: Control,
    paddle: Option<Control>,
    hovered_control: Option<Control>,
    dialog: Option<Dialog>,
    dialog_scroll: ScrollHandle,
    dialog_origin: Option<FocusHandle>,
    dialog_focus: [FocusHandle; 5],
    popup: Option<Popup>,
    focus: FocusHandle,
    diagram_focus: FocusHandle,
    menu_focus: FocusHandle,
    available_update: Option<Update>,
    update_status: Option<String>,
    _input_task: Task<()>,
}

impl Studio {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<Self>, quit_guard: QuitGuard) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window);
        cx.observe_window_activation(window, |studio, window, cx| {
            studio.active = window.is_window_active();
            studio.tester.set_window_active(studio.active);
            cx.notify();
        })
        .detach();
        let entity = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            entity
                .update(cx, |studio, cx| studio.request_close(cx))
                .unwrap_or(true)
        });
        let input_task = cx.spawn(async move |entity, cx| {
            let mut delay = Duration::from_millis(33);
            loop {
                cx.background_executor().timer(delay).await;
                let Ok(next_delay) = entity.update(cx, |studio, cx| {
                    let changes = studio.tester.poll();
                    if changes.registry_scanned
                        && studio.real.set_usb(studio.tester.gamepad().usb.clone())
                        && !studio.debug_mode()
                    {
                        if studio.dialog == Some(Dialog::Review) && studio.real.preview().is_none()
                        {
                            studio.dialog = None;
                        }
                        cx.notify();
                    }
                    let usb_input_changed = studio.poll_usb_paddles();
                    let slot_changed = studio.follow_live_profile();
                    let progress_changed = studio.firmware.poll_progress();
                    if changes.values || usb_input_changed || slot_changed || progress_changed {
                        cx.notify();
                    }
                    if studio.usb_paddles.running()
                        || (studio.active && studio.tester.gamepad().gamepad_available)
                    {
                        Duration::from_millis(33)
                    } else if studio.active && studio.tester.gamepad().bluetooth.present() {
                        Duration::from_millis(50)
                    } else {
                        Duration::from_millis(500)
                    }
                }) else {
                    break;
                };
                delay = next_delay;
            }
        });
        let active = window.is_window_active();
        let tester = Tester::new(active);
        Self::check_for_updates(window, cx);
        let mut real = ProfileEditor::new(tester.gamepad().usb.clone());
        real.restore_pending();
        Self {
            real,
            #[cfg(debug_assertions)]
            demo: None,
            #[cfg(debug_assertions)]
            demo_active: false,
            #[cfg(debug_assertions)]
            interrupt_demo: false,
            quit_guard,
            tester,
            usb_paddles: UsbPaddles::default(),
            firmware: firmware::State::default(),
            followed_profile: None,
            rendered_press: None,
            active,
            angle: Angle::Front,
            face: Control::A,
            shoulder: Control::Lt,
            paddle: None,
            hovered_control: None,
            dialog: None,
            dialog_scroll: ScrollHandle::new(),
            dialog_origin: None,
            dialog_focus: std::array::from_fn(|_| cx.focus_handle()),
            popup: None,
            focus,
            diagram_focus: cx.focus_handle(),
            menu_focus: cx.focus_handle(),
            available_update: None,
            update_status: None,
            _input_task: input_task,
        }
    }

    // An AppKit sheet exposes the selected profile to VoiceOver even though
    // the diagram is drawn on a custom GPUI canvas.
    fn profile_summary(&self, window: &mut Window, cx: &mut Context<Self>) {
        let editor = self.editor();
        let title = format!(
            "Slot {} · {}",
            editor.slot(),
            profile::layer_name(editor.layout())
        );
        let mut lines = Vec::new();
        if let Some(problem) = editor.write_unverified() {
            lines.push(problem.to_owned());
        }
        if editor.needs_read() {
            lines.push("Last USB read. Reconnect and read again.".into());
        }
        if editor.snapshot().is_none() {
            lines.push("Connect one Elite Series 2 and choose Read from USB.".into());
        }
        for item in editor.assignments() {
            let mut line = format!("{} — {}", item.input, output_label(&item.current));
            let draft = editor.setting(item);
            if draft != &item.current {
                line.push_str(&format!(", draft {}", output_label(draft)));
            }
            lines.push(line);
        }
        let _answer = window.prompt(
            gpui::PromptLevel::Info,
            &title,
            Some(&lines.join("\n")),
            &["Close"],
            cx,
        );
    }

    fn dirty(&self) -> bool {
        #[cfg(debug_assertions)]
        if self.demo.as_ref().is_some_and(ProfileEditor::has_draft) {
            return true;
        }
        self.real.has_draft()
    }

    fn request_close(&self, cx: &mut App) -> bool {
        if self.is_busy(cx) {
            return false;
        }
        if self.dirty() {
            crate::quit_guard::set_dirty(true);
            cx.quit();
            return false;
        }
        true
    }

    fn confirm_discard(&mut self, archive: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (question, detail, action) = if archive {
            (
                "Archive this write as unverified?",
                "The backup and recovery record will be kept. Read the controller again before editing. This does not restore any pages.",
                "Archive",
            )
        } else {
            (
                "Revert Slot 3 changes?",
                "Unsaved changes in both paddle modes will be lost.",
                "Revert",
            )
        };
        let answer = window.prompt(
            gpui::PromptLevel::Warning,
            question,
            Some(detail),
            &["Cancel", action],
            cx,
        );
        cx.spawn_in(window, async move |entity, cx| {
            if answer.await != Ok(1) {
                return;
            }
            let _ = entity.update_in(cx, |studio, window, cx| {
                if archive {
                    studio.editor_mut().archive_attempt();
                    if studio.editor().write_unverified().is_none() {
                        studio.close_dialog(window, cx);
                    }
                } else if studio.editor_mut().reset_draft() {
                    studio.paddle = None;
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn is_busy(&self, _: &App) -> bool {
        self.real.is_busy() || self.firmware.is_busy()
    }

    fn debug_mode(&self) -> bool {
        #[cfg(debug_assertions)]
        return self.demo_active;
        #[cfg(not(debug_assertions))]
        false
    }

    fn editor(&self) -> &ProfileEditor {
        #[cfg(debug_assertions)]
        if self.debug_mode() {
            return self
                .demo
                .as_ref()
                .expect("active debug profiles are loaded");
        }
        &self.real
    }

    fn editor_mut(&mut self) -> &mut ProfileEditor {
        #[cfg(debug_assertions)]
        if self.debug_mode() {
            return self
                .demo
                .as_mut()
                .expect("active debug profiles are loaded");
        }
        &mut self.real
    }

    #[cfg(debug_assertions)]
    fn use_demo(&mut self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.real.is_busy() || self.usb_paddles.running() || self.firmware.is_busy() {
            return;
        }
        if enabled {
            self.demo.get_or_insert_with(ProfileEditor::demo);
        }
        self.demo_active = enabled;
        self.paddle = None;
        self.close_dialog(window, cx);
    }

    fn can_read_profiles(&self) -> bool {
        !self.usb_paddles.running()
            && !self.firmware.is_busy()
            && (self.debug_mode() || self.real.can_read())
    }

    fn read_profiles(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_read_profiles() {
            return;
        }
        self.close_dialog(window, cx);
        #[cfg(debug_assertions)]
        if self.debug_mode() {
            self.editor_mut().reread_demo();
            return;
        }
        let job = self.real.start_read();
        self.run_profile_job(job, window, cx);
    }

    fn save_profiles(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.usb_paddles.running()
            || self.firmware.is_busy()
            || !self.editor().is_confirming()
            || !self.editor().can_write()
        {
            return;
        }
        self.close_dialog(window, cx);
        #[cfg(debug_assertions)]
        if self.debug_mode() {
            let interrupted = std::mem::take(&mut self.interrupt_demo);
            self.editor_mut().save_demo(interrupted);
            if self.editor().write_unverified().is_some() {
                self.open_dialog(Dialog::Recovery, window, cx);
            }
            return;
        }
        let job = self.real.start_write();
        self.run_profile_job(job, window, cx);
    }

    fn run_profile_job(&mut self, job: Option<Job>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(job) = job else { return };
        let Some(guard) = self.quit_guard.begin_operation() else {
            self.real.complete(job.rejected(anyhow::anyhow!(
                "Could not prevent the app from closing during the profile operation."
            )));
            if self.real.write_unverified().is_some() {
                self.open_dialog(Dialog::Recovery, window, cx);
            }
            cx.notify();
            return;
        };
        cx.notify();
        let work = cx.background_spawn(async move { (job.run(), guard) });
        cx.spawn_in(window, async move |entity, cx| {
            let (result, _guard) = work.await;
            let _ = entity.update_in(cx, |studio, window, cx| {
                studio.real.set_usb(usb_devices());
                studio.real.complete(result);
                if studio.real.write_unverified().is_some() {
                    studio.open_dialog(Dialog::Recovery, window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_dialog(&mut self, dialog: Dialog, window: &mut Window, cx: &mut Context<Self>) {
        self.close_popup(window, cx);
        if self.dialog.is_none() {
            self.dialog_origin = window.focused(cx);
        }
        self.dialog_focus[0].focus(window);
        self.dialog_scroll = ScrollHandle::new();
        self.dialog = Some(dialog);
        cx.notify();
    }

    fn close_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog.take().is_some() {
            self.dialog_origin
                .take()
                .unwrap_or_else(|| self.focus.clone())
                .focus(window);
        }
        cx.notify();
    }

    fn cancel_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog == Some(Dialog::Firmware) {
            if self.firmware.is_busy() {
                return;
            }
            self.firmware = firmware::State::Idle;
        }
        self.editor_mut().cancel_confirmation();
        self.close_dialog(window, cx);
    }

    fn can_review(&self) -> bool {
        !self.usb_paddles.running() && !self.firmware.is_busy() && self.editor().can_review()
    }

    fn review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_review() {
            return;
        }
        self.editor_mut().select_slot(3);
        self.paddle = None;
        if self.editor_mut().preview_draft() {
            if matches!(self.editor().status(), Status::Failed(_)) {
                self.open_dialog(Dialog::Error, window, cx);
            } else {
                self.editor_mut().confirm_write();
                self.open_dialog(Dialog::Review, window, cx);
            }
        }
        cx.notify();
    }

    fn open_popup(
        &mut self,
        event: &ClickEvent,
        items: Vec<(String, Choice)>,
        selected: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let position = event.position();
        let scroll = ScrollHandle::new();
        // The first layout has no overflow state for ScrollHandle::scroll_to_item yet.
        let first_row = selected.saturating_sub(POPUP_ROWS - 1);
        scroll.set_offset(gpui::point(
            px(0.),
            px(-(first_row as f32 * POPUP_ROW_HEIGHT)),
        ));
        self.popup = Some(Popup {
            position,
            items,
            selected,
            origin: window.focused(cx),
            scroll,
        });
        self.menu_focus.focus(window);
        cx.notify();
    }

    fn close_popup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(menu) = self.popup.take() {
            menu.origin
                .unwrap_or_else(|| self.focus.clone())
                .focus(window);
            cx.notify();
        }
    }

    fn choose(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(choice) = self
            .popup
            .as_ref()
            .and_then(|menu| menu.items.get(index))
            .map(|item| item.1.clone())
        else {
            return;
        };
        self.close_popup(window, cx);
        if matches!(choice, Choice::Mode(_) | Choice::Output(..)) && self.editor().needs_read() {
            return;
        }
        match choice {
            Choice::Keep => return,
            Choice::Input(input) if self.angle == Angle::Top => self.shoulder = input,
            Choice::Layer(layout) => {
                self.editor_mut().set_layout(layout);
            }
            Choice::Mode(mode) => {
                self.editor_mut().set_paddle_mode(mode);
            }
            Choice::Input(input) => self.face = input,
            Choice::Output(input, value) => {
                self.editor_mut().edit(input.id(), &value);
            }
        }
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if let Some(menu) = &mut self.popup {
            match key {
                "escape" => self.close_popup(window, cx),
                "tab" => {
                    self.close_popup(window, cx);
                    if event.keystroke.modifiers.shift {
                        window.focus_prev();
                    } else {
                        window.focus_next();
                    }
                }
                "up" | "down" => {
                    let count = menu.items.len();
                    let step = if key == "down" { 1 } else { count - 1 };
                    menu.selected = (menu.selected + step) % count;
                    menu.scroll.scroll_to_item(menu.selected);
                    cx.notify();
                }
                _ => return,
            }
            cx.stop_propagation();
            return;
        }
        if let Some(dialog) = self.dialog {
            if dialog == Dialog::Diagnostics
                && self
                    .tester
                    .record_key(key, event.is_held, window.is_window_active())
            {
                cx.notify();
                return;
            }
            match key {
                "escape" => self.cancel_dialog(window, cx),
                "pageup" | "pagedown" | "home" | "end" => {
                    let scroll = &self.dialog_scroll;
                    let mut offset = scroll.offset();
                    let page = (scroll.bounds().size.height - px(24.)).max(px(1.));
                    let end = -scroll.max_offset().height;
                    offset.y = match key {
                        "pageup" => offset.y + page,
                        "pagedown" => offset.y - page,
                        "home" => px(0.),
                        _ => end,
                    }
                    .clamp(end, px(0.));
                    scroll.set_offset(offset);
                    cx.notify();
                }
                "tab" => {
                    let diagnostics;
                    let order: &[usize] = match dialog {
                        Dialog::Diagnostics => {
                            diagnostics = self.diagnostics_focus();
                            &diagnostics
                        }
                        Dialog::Help if self.debug_mode() => &[2, 1, 3, 0],
                        #[cfg(debug_assertions)]
                        Dialog::Help if !self.real.is_busy() && !self.usb_paddles.running() => {
                            &[1, 4, 3, 0]
                        }
                        Dialog::Help if !self.is_busy(cx) => &[4, 3, 0],
                        Dialog::Help => &[3, 0],
                        Dialog::Review
                            if self.editor().is_confirming() && self.editor().can_write() =>
                        {
                            &[0, 1]
                        }
                        Dialog::Recovery | Dialog::Error => {
                            let mut order = vec![0];
                            if dialog == Dialog::Recovery && self.can_read_profiles() {
                                order.push(1);
                            }
                            if self.editor().backup().is_some() {
                                order.push(2);
                            }
                            if dialog == Dialog::Recovery && self.editor().can_archive() {
                                order.push(3);
                            }
                            diagnostics = order;
                            &diagnostics
                        }
                        Dialog::Firmware if self.firmware_has_action() => &[0, 1],
                        _ => &[0],
                    };
                    let count = order.len();
                    let current = order
                        .iter()
                        .position(|&index| self.dialog_focus[index].is_focused(window));
                    let step = if event.keystroke.modifiers.shift {
                        count - 1
                    } else {
                        1
                    };
                    let next = current.map_or(0, |index| (index + step) % count);
                    self.dialog_focus[order[next]].focus(window);
                }
                _ => return,
            }
            cx.stop_propagation();
            return;
        }
        if key == "tab" {
            if event.keystroke.modifiers.shift {
                window.focus_prev();
            } else {
                window.focus_next();
            }
            cx.stop_propagation();
        }
    }
}

impl Render for Studio {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::quit_guard::set_dirty(self.dirty());
        let compact = window.viewport_size().width < px(COMPACT_WIDTH);
        if self.dialog.is_none()
            && let Some(origin) = self.dialog_origin.take()
        {
            origin.focus(window);
        }
        if self.dialog == Some(Dialog::Review)
            && !self.editor().is_confirming()
            && self.dialog_focus[1].is_focused(window)
        {
            self.dialog_focus[0].focus(window);
        }
        let update_banner = self.update_banner(cx);
        let mut panel_space = window.viewport_size();
        if update_banner.is_some() {
            panel_space.height -= px(updates::BANNER_HEIGHT);
        }
        let main = self.profile_panel(compact, panel_space, cx);
        div()
            .relative()
            .id("studio")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .when(self.dialog.is_none() && self.popup.is_none(), |ui| {
                ui.when(self.can_read_profiles(), |ui| {
                    ui.on_action(cx.listener(|studio, _: &crate::ReadProfiles, window, cx| {
                        studio.read_profiles(window, cx)
                    }))
                })
                .when(self.can_review(), |ui| {
                    ui.on_action(cx.listener(|studio, _: &crate::ReviewDraft, window, cx| {
                        studio.review(window, cx)
                    }))
                })
                .on_action(
                    cx.listener(|studio, _: &crate::ProfileSummary, window, cx| {
                        studio.profile_summary(window, cx)
                    }),
                )
                .on_action(
                    cx.listener(|studio, _: &crate::CheckAppUpdates, window, cx| {
                        if studio.update_status.take().is_some() {
                            studio.available_update = None;
                            Self::check_for_updates(window, cx);
                        }
                        studio.open_dialog(Dialog::AppUpdates, window, cx);
                    }),
                )
                .on_action(cx.listener(|studio, _: &crate::FirstSlot, _, cx| {
                    if studio.select_viewing_slot(1) {
                        cx.notify();
                    }
                }))
                .on_action(cx.listener(|studio, _: &crate::SecondSlot, _, cx| {
                    if studio.select_viewing_slot(2) {
                        cx.notify();
                    }
                }))
                .on_action(cx.listener(|studio, _: &crate::ThirdSlot, _, cx| {
                    if studio.select_viewing_slot(3) {
                        cx.notify();
                    }
                }))
                .on_action(
                    cx.listener(|studio, _: &crate::ShowDiagnostics, window, cx| {
                        studio.open_dialog(Dialog::Diagnostics, window, cx)
                    }),
                )
                .on_action(cx.listener(|studio, _: &crate::ShowFirmware, window, cx| {
                    if !studio.debug_mode() && !studio.is_busy(cx) {
                        studio.open_dialog(Dialog::Firmware, window, cx);
                    }
                }))
                .on_action(cx.listener(
                    |studio, _: &crate::ShowHelp, window, cx| {
                        studio.open_dialog(Dialog::Help, window, cx)
                    },
                ))
            })
            .on_action(cx.listener(|studio, _: &CloseWindow, window, cx| {
                if studio.request_close(cx) {
                    window.remove_window();
                }
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .font_family("Helvetica Neue")
            .text_size(px(13.))
            .line_height(px(18.))
            .child(self.toolbar(compact, cx))
            .children(update_banner)
            .child(main)
            .child(self.footer(compact, cx))
            .when_some(self.dialog, |root, dialog| {
                root.child(self.dialog_view(dialog, compact, cx))
            })
            .when(self.popup.is_some(), |root| {
                root.child(self.popup_view(window, cx))
            })
    }
}

impl Studio {
    fn toolbar(&self, compact: bool, cx: &mut Context<Self>) -> Div {
        let stop_usb = self.usb_paddles.running();
        let editor = self.editor();
        let primary_read = !stop_usb
            && self.dialog != Some(Dialog::Recovery)
            && (editor.snapshot().is_none()
                || editor.needs_read()
                || editor.write_unverified().is_some());
        let can_read = self.can_read_profiles();
        let read_text = if stop_usb {
            if self.usb_paddles.stopping() {
                "Stopping USB test…"
            } else {
                "Stop USB test"
            }
        } else if matches!(self.editor().status(), Status::Working(Operation::Read)) {
            "Reading USB…"
        } else if self.debug_mode() {
            "Read demo"
        } else {
            "Read from USB"
        };
        row()
            .h(px(if compact { 52. } else { 56. }))
            .flex_none()
            .pl(px(78.))
            .pr(px(if compact { 16. } else { 24. }))
            .gap_2()
            .border_b_1()
            .border_color(rgb(0x191c20))
            .bg(gradient(0x373b40, 0x31353a))
            .child(
                row()
                    .h_full()
                    .flex_1()
                    .gap_2()
                    .window_control_area(gpui::WindowControlArea::Drag)
                    .child(icon("controller", 24., TEXT))
                    .when(!compact, |ui| ui.child(title("Elite Studio", 16.))),
            )
            .child(
                button("diagnostics", "Diagnostics", ButtonStyle::Normal, true).on_click(
                    cx.listener(|studio, _, window, cx| {
                        studio.open_dialog(Dialog::Diagnostics, window, cx)
                    }),
                ),
            )
            .child(
                button(
                    "read-usb",
                    "",
                    if primary_read {
                        ButtonStyle::Primary
                    } else {
                        ButtonStyle::Normal
                    },
                    can_read || (stop_usb && !self.usb_paddles.stopping()),
                )
                .gap_2()
                .when(!compact && !stop_usb, |ui| {
                    ui.child(icon(
                        "read",
                        16.,
                        if primary_read && can_read {
                            PRIMARY_INK
                        } else {
                            TEXT
                        },
                    ))
                })
                .child(read_text)
                .when(stop_usb && !self.usb_paddles.stopping(), |ui| {
                    ui.on_click(cx.listener(|studio, _, _, cx| {
                        studio.usb_paddles.stop();
                        cx.notify();
                    }))
                })
                .when(can_read, |ui| {
                    ui.on_click(
                        cx.listener(|studio, _, window, cx| studio.read_profiles(window, cx)),
                    )
                }),
            )
    }

    fn footer(&self, compact: bool, cx: &mut Context<Self>) -> Div {
        let editor = self.editor();
        let device = if editor.is_demo() {
            "Demo device"
        } else {
            match editor.devices() {
                Devices::None if self.tester.gamepad().bluetooth.present() => "Connected",
                Devices::None if self.tester.gamepad().gamepad_available => "No Elite over USB",
                Devices::None => "Disconnected",
                Devices::One(_) => "Connected",
                Devices::Multiple => "Multiple controllers",
                Devices::Unidentified => "Unidentified controller",
            }
        };
        let bluetooth =
            editor.devices() == Devices::None && self.tester.gamepad().bluetooth.present();
        let transport = if bluetooth { "Bluetooth" } else { "USB-C" };
        let count = editor.change_count();
        let (status, color) = if editor.is_busy() {
            (
                match editor.status() {
                    Status::Working(Operation::Read) => "Reading profiles…",
                    _ => "Writing and verifying Slot 3…",
                }
                .into(),
                STATUS_TEXT,
            )
        } else if editor.write_unverified().is_some() {
            (
                if self.debug_mode() {
                    "Write unverified · Read demo"
                } else {
                    "Write unverified · Read from USB"
                }
                .into(),
                WARNING,
            )
        } else if matches!(editor.status(), Status::Failed(_)) {
            ("Profile operation failed".into(), ERROR)
        } else if self.usb_paddles.running() && count > 0 {
            ("Stop USB test to review".into(), WARNING)
        } else if editor.needs_read() {
            ("Read required".into(), WARNING)
        } else if matches!(editor.status(), Status::ReadReplacedDraft) {
            (
                if editor.has_draft() {
                    "Check both paddle modes"
                } else {
                    "Draft cleared after read"
                }
                .into(),
                WARNING,
            )
        } else if matches!(editor.status(), Status::RecoveryMatched) {
            ("All 12 pages match the planned result".into(), STATUS_TEXT)
        } else if matches!(editor.status(), Status::RecoveryOriginal) {
            ("Original pages intact · Review draft".into(), STATUS_TEXT)
        } else if count > 0 {
            (
                format!(
                    "{count} unsaved {}",
                    if count == 1 { "change" } else { "changes" }
                ),
                STATUS_TEXT,
            )
        } else if editor.has_draft() {
            (
                "Paddle draft retained in the other mode".into(),
                STATUS_TEXT,
            )
        } else {
            (
                match editor.status() {
                    Status::WriteVerified(_) => "Saved to Slot 3",
                    #[cfg(debug_assertions)]
                    Status::DemoSaved => "Saved to Slot 3",
                    Status::ReadComplete => "Profiles read",
                    Status::NoSnapshot if !editor.is_demo() => "Profiles not read",
                    _ => "No changes",
                }
                .into(),
                MUTED,
            )
        };
        let details = match editor.status() {
            Status::WriteVerified(_) | Status::Failed(_) => true,
            _ => editor.write_unverified().is_some(),
        };
        let review_enabled = self.can_review();
        row()
            .min_h(px(if compact { 74. } else { 51. }))
            .flex_none()
            .flex_wrap()
            .gap_x(px(12.))
            .gap_y(px(4.))
            .px(px(if compact { 16. } else { 24. }))
            .py(px(7.))
            .border_t_1()
            .border_color(rgb(0x171a1e))
            .bg(gradient(0x303439, 0x2d3035))
            .child(
                row()
                    .gap_2()
                    .min_w(px(0.))
                    .when(compact, |ui| ui.w_full())
                    .child(icon(
                        if bluetooth || editor.is_demo() {
                            "controller"
                        } else {
                            "usb"
                        },
                        14.,
                        MUTED,
                    ))
                    .child(caption(if editor.is_demo() {
                        device.to_owned()
                    } else {
                        format!("{transport} · {device}")
                    }))
                    .child(div().w(px(1.)).h(px(12.)).bg(rgb(0x4a5158)))
                    .child(
                        div()
                            .id("profile-status")
                            .text_size(px(12.))
                            .text_color(rgb(color))
                            .child(if details {
                                format!("{status} · Details…")
                            } else {
                                status
                            })
                            .when(details, |ui| {
                                ui.tab_index(0)
                                    .underline()
                                    .focus(|style| style.text_color(rgb(ACCENT_BRIGHT)))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|studio, _, window, cx| {
                                        let dialog = if studio.editor().write_unverified().is_some()
                                        {
                                            Dialog::Recovery
                                        } else {
                                            Dialog::Error
                                        };
                                        studio.open_dialog(dialog, window, cx);
                                    }))
                            }),
                    ),
            )
            .child(
                row()
                    .gap_2()
                    .ml_auto()
                    .when(compact, |ui| ui.ml_0().w_full())
                    .child(
                        button(
                            "revert",
                            "Revert Slot 3…",
                            ButtonStyle::Quiet,
                            editor.can_revert(),
                        )
                        .when(editor.can_revert(), |ui| {
                            ui.on_click(cx.listener(|studio, _, window, cx| {
                                studio.confirm_discard(false, window, cx)
                            }))
                        }),
                    )
                    .child(
                        button(
                            "review",
                            "Review Slot 3…",
                            ButtonStyle::Primary,
                            review_enabled,
                        )
                        .when(review_enabled, |ui| {
                            ui.on_click(
                                cx.listener(|studio, _, window, cx| studio.review(window, cx)),
                            )
                        }),
                    )
                    .child(
                        button("help", "?", ButtonStyle::Normal, true)
                            .when(compact, |ui| ui.ml_auto())
                            .w(px(24.))
                            .h(px(24.))
                            .px_0()
                            .rounded_full()
                            .on_click(cx.listener(|studio, _, window, cx| {
                                studio.open_dialog(Dialog::Help, window, cx)
                            })),
                    ),
            )
    }

    fn popup_view(&self, window: &Window, cx: &mut Context<Self>) -> Stateful<Div> {
        let menu = self.popup.as_ref().expect("menu is open");
        let width = px(204.);
        let height = px(menu.items.len().min(POPUP_ROWS) as f32 * POPUP_ROW_HEIGHT + 10.);
        let bounds = window.viewport_size();
        let x = (menu.position.x - px(8.))
            .min(bounds.width - width - px(8.))
            .max(px(8.));
        let y = if menu.position.y + height + px(16.) <= bounds.height {
            menu.position.y + px(12.)
        } else {
            (menu.position.y - height - px(16.)).max(px(8.))
        };
        div()
            .id("menu-scrim")
            .absolute()
            .inset_0()
            .occlude()
            .on_click(cx.listener(|studio, _, window, cx| studio.close_popup(window, cx)))
            .child(
                div()
                    .id("popup")
                    .track_focus(&self.menu_focus)
                    .absolute()
                    .left(x)
                    .top(y)
                    .w(width)
                    .h(height)
                    .p(px(4.))
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(0x636b75))
                    .bg(rgb(0x33383f))
                    .shadow_lg()
                    .occlude()
                    .on_click(cx.listener(|studio, event, window, cx| {
                        cx.stop_propagation();
                        if let ClickEvent::Keyboard(_) = event
                            && let Some(menu) = &studio.popup
                        {
                            studio.choose(menu.selected, window, cx);
                        }
                    }))
                    .child(
                        div()
                            .id("menu-items")
                            .track_scroll(&menu.scroll)
                            .size_full()
                            .overflow_y_scroll()
                            .children(menu.items.iter().enumerate().map(|(index, (label, _))| {
                                row()
                                    .id(index)
                                    .h(px(POPUP_ROW_HEIGHT))
                                    .px_2()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .when(index == menu.selected, |row| {
                                        row.bg(rgb(ACCENT_SELECTION)).text_color(rgb(ACCENT_BRIGHT))
                                    })
                                    .hover(|row| {
                                        row.bg(rgb(ACCENT_SELECTION)).text_color(rgb(ACCENT_BRIGHT))
                                    })
                                    .child(label.clone())
                                    .on_click(cx.listener(move |studio, _, window, cx| {
                                        studio.choose(index, window, cx)
                                    }))
                            })),
                    ),
            )
    }

    fn dialog_view(
        &mut self,
        kind: Dialog,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let diagnostics =
            (kind == Dialog::Diagnostics).then(|| self.input_diagnostics(compact, cx));
        let editor = self.editor();
        let can_save = !self.usb_paddles.running() && editor.is_confirming() && editor.can_write();
        let can_read = self.can_read_profiles();
        let (heading, content) = match kind {
            Dialog::Help => (
                "Xbox Elite Series 2",
                column().gap_3()
                    .child(caption("Connect the controller over USB-C and choose Read from USB to load its saved button and paddle assignments."))
                    .child(caption("Choose a numbered slot to view its assignments. The app follows the controller’s Profile button over Bluetooth or during a USB test."))
                    .child(caption("You can edit the Standard layer in Slot 3. Slots 1 and 2 and all Shift layers are read-only."))
                    .when(self.debug_mode(), |ui| self.debug_help(ui, cx)),
            ),
            Dialog::AppUpdates => ("Elite Studio updates",column().gap_3()
                .child(caption(concat!("Installed · ",env!("CARGO_PKG_VERSION"))))
                .child(caption(self.update_status.clone().unwrap_or_else(||"Checking GitHub Releases…".into())))),
            Dialog::Diagnostics => ("Input diagnostics", diagnostics.expect("diagnostics dialog content")),
            Dialog::Firmware => ("Controller firmware", self.firmware_content()),
            Dialog::Review => ("Review changes", self.review_content()),
            Dialog::Recovery => (
                if self.debug_mode() { "Demo write interrupted" } else { "USB write unverified" },
                column().gap_3()
                    .child(caption(if self.debug_mode() { "Demo device · Slot 3" } else { "USB-C · Slot 3" }))
                    .child(caption(if self.debug_mode() {
                        "Read the demo profile to recover your draft and review it again."
                    } else {
                        "Read the original controller to compare all 12 pages. Editing stays locked until this attempt is resolved or archived."
                    }))
                    .when(!self.debug_mode(), |content| {
                        let failure = editor.write_unverified();
                        content.when_some(failure, |content, message| content.child(caption(message.to_owned())))
                            .when_some(match editor.status() {
                                Status::Failed(message) if Some(message.as_str()) != failure => Some(message),
                                _ => None,
                            }, |content, message| content.child(caption(format!("Read failed · {message}"))))
                    }),
            ),
            Dialog::Error => match editor.status() {
                Status::WriteVerified(path) => ("Saved to Slot 3", column().gap_3()
                    .child(caption("The app verified all three slots after writing."))
                    .child(caption(format!("Backup · {}", path.display())))),
                Status::Failed(message) => ("Profile operation failed", column().child(caption(message.clone()))),
                _ => ("Hardware profiles", column()),
            },
        };
        let close = button(
            "dialog-close",
            match kind {
                Dialog::Review if can_save => "Cancel",
                Dialog::Help => "Done",
                _ => "Close",
            },
            if matches!(kind, Dialog::Help | Dialog::Error) {
                ButtonStyle::Secondary
            } else {
                ButtonStyle::Normal
            },
            kind != Dialog::Firmware || !self.firmware.is_busy(),
        )
        .track_focus(&self.dialog_focus[0])
        .on_click(cx.listener(|studio, _, window, cx| studio.cancel_dialog(window, cx)));
        let destructive = kind == Dialog::Review
            && editor.removes_last_keyboard_reference()
            && !self.debug_mode();
        let actions = row()
            .gap_2()
            .justify_end()
            .flex_wrap()
            .flex_none()
            .when(
                matches!(kind, Dialog::Recovery | Dialog::Error) && editor.backup().is_some(),
                |ui| {
                    ui.child(
                        button(
                            "show-backup",
                            if editor.write_unverified().is_some() && !editor.can_archive() {
                                "Show Backups"
                            } else {
                                "Show backup"
                            },
                            ButtonStyle::Normal,
                            true,
                        )
                        .track_focus(&self.dialog_focus[2])
                        .on_click(cx.listener(|studio, _, _, cx| {
                            if let Some(path) = studio.editor().backup() {
                                cx.reveal_path(&path);
                            }
                        })),
                    )
                },
            )
            .when(kind == Dialog::Recovery && editor.can_archive(), |ui| {
                ui.child(
                    button("archive", "Archive…", ButtonStyle::Quiet, true)
                        .track_focus(&self.dialog_focus[3])
                        .on_click(cx.listener(|studio, _, window, cx| {
                            studio.confirm_discard(true, window, cx)
                        })),
                )
            });
        let actions = match kind {
            Dialog::Help => self
                .help_actions(actions, cx)
                .when(!self.debug_mode(), |ui| {
                    ui.child(self.firmware_button(cx).track_focus(&self.dialog_focus[4]))
                })
                .flex_wrap()
                .child(
                    button(
                        "input-diagnostics",
                        "Input diagnostics",
                        ButtonStyle::Normal,
                        true,
                    )
                    .track_focus(&self.dialog_focus[3])
                    .on_click(cx.listener(|studio, _, window, cx| {
                        studio.open_dialog(Dialog::Diagnostics, window, cx)
                    })),
                )
                .child(close),
            Dialog::Review => actions.child(close).child(
                button(
                    "confirm-save",
                    if destructive {
                        "Remove F-keys & save"
                    } else {
                        "Save to Slot 3"
                    },
                    ButtonStyle::Primary,
                    can_save,
                )
                .when(can_save, |ui| {
                    ui.track_focus(&self.dialog_focus[1]).on_click(
                        cx.listener(|studio, _, window, cx| studio.save_profiles(window, cx)),
                    )
                }),
            ),
            Dialog::Recovery => actions.child(close).child(
                button(
                    "recovery-read",
                    if self.debug_mode() {
                        "Read demo"
                    } else {
                        "Read from USB"
                    },
                    ButtonStyle::Primary,
                    can_read,
                )
                .when(can_read, |ui| {
                    ui.track_focus(&self.dialog_focus[1]).on_click(
                        cx.listener(|studio, _, window, cx| studio.read_profiles(window, cx)),
                    )
                }),
            ),
            Dialog::Firmware => self.firmware_actions(actions.child(close), cx),
            Dialog::Error | Dialog::Diagnostics | Dialog::AppUpdates => actions.child(close),
        };
        div()
            .id("dialog-scrim")
            .absolute()
            .inset_0()
            .occlude()
            .bg(rgba(0x11151ab5))
            .flex()
            .items_center()
            .justify_center()
            .px_4()
            .child(
                column()
                    .w(px(if kind == Dialog::Diagnostics {
                        670.
                    } else {
                        400.
                    }))
                    .max_w_full()
                    .max_h(gpui::relative(0.9))
                    .p(px(if compact { 16. } else { 24. }))
                    .gap(px(if compact { 10. } else { 16. }))
                    .bg(rgb(0x30353a))
                    .border_1()
                    .border_color(rgb(0x5c646d))
                    .rounded_lg()
                    .shadow_xl()
                    .child(
                        title(heading, 20.)
                            .when(kind == Dialog::Recovery, |ui| ui.text_color(rgb(WARNING))),
                    )
                    .child(
                        div()
                            .id("dialog-body")
                            .track_scroll(&self.dialog_scroll)
                            .min_h(px(0.))
                            .overflow_y_scroll()
                            .child(content),
                    )
                    .when(destructive, |ui| ui.child(caption("This removes the last function-key profile. Elite Studio cannot restore it.").text_color(rgb(ERROR)).flex_none()))
                    .child(actions),
            )
    }

    fn debug_help(&self, ui: Div, _cx: &mut Context<Self>) -> Div {
        #[cfg(debug_assertions)]
        let ui = ui
            .child(caption("Local debug profiles last for this app session."))
            .child(
                button(
                    "interrupt-debug",
                    if self.interrupt_demo {
                        "☑  Simulate a USB interruption on the next save"
                    } else {
                        "☐  Simulate a USB interruption on the next save"
                    },
                    ButtonStyle::Quiet,
                    true,
                )
                .track_focus(&self.dialog_focus[2])
                .justify_start()
                .px_0()
                .on_click(_cx.listener(|studio, _, _, cx| {
                    studio.interrupt_demo = !studio.interrupt_demo;
                    cx.notify();
                })),
            );
        ui
    }

    fn help_actions(&self, actions: Div, _cx: &mut Context<Self>) -> Div {
        #[cfg(debug_assertions)]
        let actions = actions.child(
            button(
                "toggle-debug-profiles",
                if self.debug_mode() {
                    "Use USB profiles"
                } else {
                    "Use debug profiles"
                },
                ButtonStyle::Normal,
                !self.real.is_busy() && !self.usb_paddles.running(),
            )
            .when(!self.real.is_busy() && !self.usb_paddles.running(), |ui| {
                ui.track_focus(&self.dialog_focus[1]).on_click(_cx.listener(
                    |studio, _, window, cx| {
                        studio.use_demo(!studio.debug_mode(), window, cx);
                    },
                ))
            }),
        );
        actions
    }

    fn review_content(&self) -> Div {
        let editor = self.editor();
        let conflicts = editor.conflicts();
        let experimental = editor.preview().is_some_and(|preview| {
            preview.support == elite_profiles::SupportLevel::ExperimentalBootstrap
        });
        column()
            .gap_3()
            .child(caption("Slot 3 · Standard layer"))
            .when(!conflicts.is_empty(), |ui| ui.child(
                caption(format!("Changed on the controller since your edit — {}. Saving replaces the newly read values.", conflicts.join(", "))).text_color(rgb(WARNING))))
            .when(editor.needs_read(), |ui| {
                ui.child(
                    caption("This preview uses the last USB read. Read the connected controller to review its current profiles.")
                        .text_color(rgb(WARNING)),
                )
            })
            .when_some(editor.preview(), |ui, preview| {
                ui.child(column().children(preview.changes.iter().map(|change| {
                    row()
                        .gap_2()
                        .py_2()
                        .border_t_1()
                        .border_color(rgb(0x4b5158))
                        .child(div().flex_1().child(change.input.clone()))
                        .child(caption(output_label(&change.before)))
                        .child("→")
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(output_label(&change.after)),
                        )
                })))
                .children(preview.conflicts.iter().filter(|conflict| preview.changes.iter().any(|change| change.after == conflict.output)).map(|conflict| {
                    caption(format!(
                        "{} is assigned to {}.",
                        output_label(&conflict.output),
                        conflict.inputs.join(", ")
                    ))
                }))
                .when(preview.page_flags_changed && (!self.debug_mode() || experimental), |ui| {
                    ui.child(caption(if experimental {
                        "The preview includes the custom profile flag."
                    } else {
                        "This write also enables the custom profile flag."
                    }))
                })
            })
            .when(experimental, |ui| {
                ui.child(caption("Experimental first keyboard profile. Hardware testing is pending, so saving to the controller is disabled.").text_color(rgb(WARNING)))
            })
            .when(!experimental && !editor.needs_read(), |ui| ui.child(caption(if self.usb_paddles.running() {
                "Wait for the USB paddle monitor to release the controller before saving."
            } else if self.debug_mode() {
                "Save these assignments to the demo profile for this session."
            } else {
                "The app backs up all three slots, writes Slot 3 and verifies the result over USB."
            })))
    }
}

#[derive(Clone, Copy)]
enum ButtonStyle {
    Normal,
    Primary,
    Secondary,
    Quiet,
    Selected,
    Draft,
}

fn button(
    id: impl Into<gpui::ElementId>,
    text: impl Into<SharedString>,
    style: ButtonStyle,
    enabled: bool,
) -> Stateful<Div> {
    let quiet = matches!(style, ButtonStyle::Quiet);
    let (top, bottom, border, ink) = match style {
        ButtonStyle::Normal => (0x484d54, 0x3d4249, 0x555b62, TEXT),
        ButtonStyle::Primary => (ACCENT, ACCENT, ACCENT, PRIMARY_INK),
        ButtonStyle::Secondary => (0x41474e, 0x41474e, 0x555b62, TEXT),
        ButtonStyle::Quiet => (0, 0, 0, TEXT),
        ButtonStyle::Selected => (0x515962, 0x454d55, 0x5e6670, 0xf1f3f5),
        ButtonStyle::Draft => (ACCENT_SURFACE, ACCENT_SURFACE, ACCENT_BORDER, ACCENT_BRIGHT),
    };
    let text = text.into();
    row()
        .id(id)
        .h(px(32.))
        .px(px(12.))
        .flex_none()
        .justify_center()
        .rounded(px(4.))
        .border_1()
        .border_color(rgba(0))
        .text_color(rgb(if enabled { ink } else { 0x9299a1 }))
        .when(!quiet, |ui| {
            ui.bg(match (enabled, top == bottom) {
                (false, _) => rgb(0x33373c).into(),
                (true, true) => rgb(top).into(),
                (true, false) => gradient(top, bottom),
            })
            .border_color(rgb(if enabled { border } else { 0x45494e }))
        })
        .when(enabled, |ui| {
            ui.tab_index(0)
                .cursor_pointer()
                .focus(|focus| focus.border_color(rgb(0xffffff)).border_2())
                .hover(|ui| match style {
                    ButtonStyle::Primary => {
                        ui.bg(rgb(ACCENT_TEXT)).border_color(rgb(ACCENT_BRIGHT))
                    }
                    ButtonStyle::Draft => ui.bg(rgb(ACCENT_SELECTION)).border_color(rgb(ACCENT)),
                    _ => ui.bg(rgb(0x535a61)).border_color(rgb(0x737d88)),
                })
        })
        .when(!text.is_empty(), |ui| ui.child(text))
}

fn dropdown(
    id: &'static str,
    value: impl Into<SharedString>,
    width: f32,
    style: ButtonStyle,
) -> Stateful<Div> {
    button(id, "", style, true)
        .w(px(width))
        .px_2()
        .gap_2()
        .justify_between()
        .child(div().min_w(px(0.)).text_ellipsis().child(value.into()))
        .child(div().text_size(px(9.)).text_color(rgb(0xc6cbd2)).child("▾"))
}

fn row() -> Div {
    div().flex().items_center()
}

fn column() -> Div {
    div().flex().flex_col()
}

fn title(text: impl Into<SharedString>, size: f32) -> Div {
    div()
        .text_size(px(size))
        .line_height(px(size + 4.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(text.into())
}

fn caption(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(12.))
        .line_height(px(17.))
        .text_color(rgb(MUTED))
        .child(text.into())
}

fn gradient(top: u32, bottom: u32) -> Background {
    linear_gradient(
        180.,
        linear_color_stop(rgb(top), 0.),
        linear_color_stop(rgb(bottom), 1.),
    )
}

fn icon(name: &'static str, size: f32, color: u32) -> gpui::Svg {
    gpui::svg()
        .path(format!("icon-{name}.svg"))
        .size(px(size))
        .flex_none()
        .text_color(rgb(color))
}

fn output_label(output: &elite_profiles::Output) -> String {
    if output.value == "pad:0" {
        "Unassigned".into()
    } else if let Some(code) = output.value.strip_prefix("unknown:") {
        format!("Unknown (0x{})", code.to_uppercase())
    } else {
        output.label.clone()
    }
}
