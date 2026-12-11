mod geometry;

use std::{cell::Cell, rc::Rc, time::Duration};

use elite_profiles::SupportLevel;
use gpui::{
    Animation, AnimationExt, Bounds, Context, Div, FontWeight, ObjectFit, PathBuilder, Pixels,
    Point, Size, Stateful, Window, canvas, div, point, prelude::*, px, rgb, rgba,
};

use crate::{
    profile_editor::{Layout, PADDLES as PADDLE_NAMES, PaddleMode},
    tester::ControllerButton,
};

use super::{
    ACCENT, ACCENT_BORDER, ACCENT_BRIGHT, ACCENT_SELECTION, ACCENT_SURFACE, ACCENT_TEXT,
    ButtonStyle, Choice, LINE, MUTED, Studio, WARNING, button, caption, column, dropdown, icon,
    output_label, row, title,
};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Angle {
    Front,
    Top,
    Rear,
}

impl Angle {
    fn label(self) -> &'static str {
        match self {
            Self::Front => "Front",
            Self::Top => "Top",
            Self::Rear => "Rear",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::Front => "front",
            Self::Top => "top",
            Self::Rear => "rear",
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Control {
    A,
    B,
    X,
    Y,
    Lb,
    Rb,
    Ls,
    Rs,
    Up,
    Down,
    Left,
    Right,
    Lt,
    Rt,
    P1,
    P2,
    P3,
    P4,
    View,
    Menu,
    Xbox,
    Profile,
    Pairing,
}

impl Control {
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
            Self::X => "X",
            Self::Y => "Y",
            Self::Lb => "LB",
            Self::Rb => "RB",
            Self::Ls => "LS click",
            Self::Rs => "RS click",
            Self::Up => "D-pad Up",
            Self::Down => "D-pad Down",
            Self::Left => "D-pad Left",
            Self::Right => "D-pad Right",
            Self::Lt => "LT",
            Self::Rt => "RT",
            Self::P1 => "P1",
            Self::P2 => "P2",
            Self::P3 => "P3",
            Self::P4 => "P4",
            Self::View => "View",
            Self::Menu => "Menu",
            Self::Xbox => "Xbox",
            Self::Profile => "Profile",
            Self::Pairing => "Pairing",
        }
    }

    fn mark(self) -> &'static str {
        match self {
            Self::Ls => "LS",
            Self::Rs => "RS",
            Self::Up => "↑",
            Self::Down => "↓",
            Self::Left => "←",
            Self::Right => "→",
            _ => self.id(),
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::A => "A button",
            Self::B => "B button",
            Self::X => "X button",
            Self::Y => "Y button",
            Self::Lb => "Left bumper",
            Self::Rb => "Right bumper",
            Self::Ls => "Left stick click",
            Self::Rs => "Right stick click",
            Self::Up => "D-pad up",
            Self::Down => "D-pad down",
            Self::Left => "D-pad left",
            Self::Right => "D-pad right",
            Self::Lt => "Left trigger",
            Self::Rt => "Right trigger",
            _ => self.id(),
        }
    }

    fn live_name(self) -> &'static str {
        match self {
            Self::Ls | Self::Rs => self.mark(),
            Self::Up => "D-pad ↑",
            Self::Down => "D-pad ↓",
            Self::Left => "D-pad ←",
            Self::Right => "D-pad →",
            _ => self.id(),
        }
    }

    pub(super) fn trigger(self) -> Option<usize> {
        match self {
            Self::Lt => Some(0),
            Self::Rt => Some(1),
            _ => None,
        }
    }
}

const FRONT: [(Control, f32, f32); 12] = [
    (Control::A, 531., 138.),
    (Control::B, 563., 108.),
    (Control::X, 500., 105.),
    (Control::Y, 532., 75.),
    (Control::Lb, 293., 33.),
    (Control::Rb, 529., 33.),
    (Control::Ls, 293., 105.),
    (Control::Rs, 472., 175.),
    (Control::Up, 349., 154.),
    (Control::Down, 349., 208.),
    (Control::Left, 322., 181.),
    (Control::Right, 378., 181.),
];

const REAR_ROWS: [[Control; 2]; 2] = [[Control::P1, Control::P3], [Control::P2, Control::P4]];

pub(super) fn rear_order(input: &str) -> Option<usize> {
    REAR_ROWS
        .iter()
        .flatten()
        .position(|control| control.id() == input)
}

const PADDLES: [Control; 4] = [Control::P1, Control::P2, Control::P3, Control::P4];

#[derive(Clone, Copy)]
enum Shape {
    Ellipse([f32; 4]),
    Rect([f32; 4]),
    Polygon(&'static [[f32; 2]]),
}

impl Shape {
    fn contains(self, [x, y]: [f32; 2]) -> bool {
        match self {
            Self::Ellipse([left, top, w, h]) => {
                (2. * (x - left) / w - 1.).powi(2) + (2. * (y - top) / h - 1.).powi(2) <= 1.
            }
            Self::Rect([left, top, w, h]) => {
                (left..=left + w).contains(&x) && (top..=top + h).contains(&y)
            }
            Self::Polygon(vertices) => {
                let mut inside = false;
                for (&[x0, y0], &[x1, y1]) in vertices.iter().zip(vertices.iter().cycle().skip(1)) {
                    if (y0 > y) != (y1 > y) && x < x0 + (x1 - x0) * (y - y0) / (y1 - y0) {
                        inside = !inside;
                    }
                }
                inside
            }
        }
    }

    fn label_anchor(self, input: Control) -> [f32; 2] {
        // The lower paddle's bounding-box center is in the empty bend.
        match input {
            Control::P1 => [331., 178.],
            Control::P2 => [331., 201.],
            Control::P3 => [491., 178.],
            Control::P4 => [491., 201.],
            _ => self.center(),
        }
    }

    fn center(self) -> [f32; 2] {
        match self {
            Self::Ellipse([x, y, w, h]) | Self::Rect([x, y, w, h]) => [x + w / 2., y + h / 2.],
            Self::Polygon(points) => {
                let [mut left, mut top] = points[0];
                let (mut right, mut bottom) = (left, top);
                for &[x, y] in &points[1..] {
                    left = left.min(x);
                    top = top.min(y);
                    right = right.max(x);
                    bottom = bottom.max(y);
                }
                [(left + right) / 2., (top + bottom) / 2.]
            }
        }
    }

    fn paint(self, bounds: Bounds<Pixels>, mut path: PathBuilder, color: u32, window: &mut Window) {
        let at = |[x, y]: [f32; 2]| {
            bounds.origin
                + point(
                    bounds.size.width * (x / STAGE_WIDTH),
                    bounds.size.height * (y / STAGE_HEIGHT),
                )
        };
        match self {
            Self::Ellipse([x, y, w, h]) => {
                let radii = point(
                    bounds.size.width * (w / STAGE_WIDTH / 2.),
                    bounds.size.height * (h / STAGE_HEIGHT / 2.),
                );
                let left = at([x, y + h / 2.]);
                let right = at([x + w, y + h / 2.]);
                path.move_to(left);
                path.arc_to(radii, px(0.), false, true, right);
                path.arc_to(radii, px(0.), false, true, left);
            }
            Self::Rect([x, y, w, h]) => {
                path.move_to(at([x, y]));
                path.line_to(at([x + w, y]));
                path.line_to(at([x + w, y + h]));
                path.line_to(at([x, y + h]));
            }
            Self::Polygon(vertices) => {
                path.move_to(at(vertices[0]));
                for &vertex in &vertices[1..] {
                    path.line_to(at(vertex));
                }
            }
        }
        path.close();
        if let Ok(path) = path.build() {
            window.paint_path(path, rgba(color));
        }
    }
}

const STAGE_WIDTH: f32 = 822.34;
const STAGE_HEIGHT: f32 = 351.66;

impl Angle {
    fn controls(self) -> &'static [(Control, Shape)] {
        match self {
            Self::Front => geometry::FRONT,
            Self::Top => geometry::TOP,
            Self::Rear => geometry::REAR,
        }
    }

    fn at(self, bounds: Bounds<Pixels>, position: Point<Pixels>) -> Option<Control> {
        let pos = position - bounds.origin;
        let local = [
            (pos.x / bounds.size.width) * STAGE_WIDTH,
            (pos.y / bounds.size.height) * STAGE_HEIGHT,
        ];
        self.controls()
            .iter()
            .rev()
            .find(|(_, shape)| shape.contains(local))
            .map(|&(input, _)| input)
    }
}

struct Stage {
    width: f32,
    height: f32,
}

impl Stage {
    fn x(&self, value: f32) -> Pixels {
        px(self.width * value / STAGE_WIDTH)
    }
    fn y(&self, value: f32) -> Pixels {
        px(self.height * value / STAGE_HEIGHT)
    }

    fn overlay(&self, x: f32, y: f32, width: f32, height: f32) -> Div {
        div()
            .absolute()
            .left(self.x(x) - px(width / 2.))
            .top(self.y(y) - px(height / 2.))
            .w(px(width))
            .min_h(px(height))
    }
}

impl Studio {
    pub(super) fn profile_panel(
        &self,
        compact: bool,
        size: Size<Pixels>,
        cx: &mut Context<Self>,
    ) -> Div {
        let reserve = if self.angle == Angle::Rear {
            360.
        } else {
            299.
        };
        let drawing_height = (f32::from(size.height) - reserve).max(0.);
        let list_controls = compact || drawing_height < 245. || size.width < px(765.);
        let stage_width = (f32::from(size.width) - 48.)
            .min(drawing_height * 2.33846)
            .min(890.);
        let stage = Stage {
            width: stage_width,
            height: stage_width / 2.33846,
        };
        let body = column()
            .min_h(px(0.))
            .size_full()
            .gap_2()
            .px(px(if compact { 16. } else { 24. }))
            .py_4()
            .child(self.canvas_toolbar(compact, cx))
            .when(
                self.editor().snapshot().is_none() && self.editor().write_unverified().is_none(),
                |ui| {
                    ui.child(
                        caption(if self.editor().usb_present() {
                            "Choose Read from USB to load all three slots. Edit Slot 3 · Standard."
                        } else {
                            "Connect one Elite Series 2 with a USB-C data cable to read profiles."
                        })
                        .text_color(rgb(super::TEXT)),
                    )
                },
            )
            .child(if list_controls {
                column()
                    .gap_2()
                    .items_center()
                    .child(self.compact_controls(cx).w_full())
                    .into_any_element()
            } else {
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(self.diagram(&stage, cx))
                    .into_any_element()
            })
            .child(self.inspector(list_controls, cx));
        column().flex_1().min_h(px(0.)).child(
            div()
                .id("workspace")
                .size_full()
                .when(list_controls, |ui| ui.overflow_y_scroll())
                .child(body.when(list_controls, |ui| ui.h_auto().min_h_full())),
        )
    }

    pub(super) fn select_viewing_slot(&mut self, slot: u8) -> bool {
        if self.editor().slot() == slot || !self.editor_mut().select_slot(slot) {
            return false;
        }
        self.paddle = None;
        true
    }

    fn slot_selector(&self, cx: &mut Context<Self>) -> Div {
        let editor = self.editor();
        let live = self
            .live_profile()
            .filter(|_| !editor.is_demo())
            .map(|(_, slot)| slot);
        let saved = editor
            .snapshot()
            .filter(|_| !editor.needs_read())
            .and_then(|read| read.active_slot);
        row()
            .gap_2()
            .child(caption("Slot"))
            .child(segments().children((1..=3).map(|slot| {
                let viewing = editor.slot() == slot;
                let draft = slot == 3 && editor.has_draft();
                button(
                    ("slot", slot as usize),
                    slot.to_string(),
                    if viewing {
                        ButtonStyle::Selected
                    } else {
                        ButtonStyle::Quiet
                    },
                    !editor.is_busy(),
                )
                .relative()
                .px_0()
                .w(px(36.))
                .h(px(26.))
                .when(viewing, |ui| {
                    ui.text_color(rgb(ACCENT_BRIGHT)).bg(rgb(ACCENT_SELECTION))
                })
                .when(draft, |ui| {
                    ui.child(
                        div()
                            .absolute()
                            .right(px(4.))
                            .top(px(4.))
                            .size(px(5.))
                            .rounded_full()
                            .bg(rgb(WARNING)),
                    )
                })
                .when(!editor.is_busy(), |ui| {
                    ui.on_click(cx.listener(move |studio, _, _, cx| {
                        if studio.select_viewing_slot(slot) {
                            cx.notify();
                        }
                    }))
                })
            })))
            .when_some(live.or(saved), |ui, slot| {
                let source = if live.is_some() { "Active" } else { "Last USB" };
                let value = if slot == 0 {
                    "Default".into()
                } else {
                    slot.to_string()
                };
                ui.child(caption(format!("{source} · {value}")))
            })
    }

    fn canvas_toolbar(&self, compact: bool, cx: &mut Context<Self>) -> Div {
        let editor = self.editor();
        let layer = editor.layout();
        let status = if editor.write_unverified().is_some() {
            Some(("Check interrupted write", WARNING))
        } else if editor.needs_read() {
            Some(("Read required", WARNING))
        } else if editor.is_bootstrap_draft() {
            Some(("Experimental · Preview only", WARNING))
        } else if !editor.is_editable_layout()
            || editor
                .assignments()
                .first()
                .is_some_and(|item| item.reason.is_some())
        {
            Some(("View only", MUTED))
        } else {
            None
        };
        row()
            .justify_between()
            .gap_2()
            .flex_wrap()
            .child(
                segments().children([Angle::Front, Angle::Top, Angle::Rear].into_iter().map(
                    |angle| {
                        button(
                            angle.label(),
                            "",
                            if angle == self.angle {
                                ButtonStyle::Selected
                            } else {
                                ButtonStyle::Quiet
                            },
                            true,
                        )
                        .h(px(26.))
                        .px(px(if compact { 6. } else { 8. }))
                        .gap_1()
                        .when(!compact, |ui| ui.child(icon(angle.icon(), 16., MUTED)))
                        .child(angle.label())
                        .on_click(cx.listener(move |studio, _, _, cx| {
                            studio.angle = angle;
                            studio.hovered_control = None;
                            cx.notify();
                        }))
                    },
                )),
            )
            .child(self.slot_selector(cx))
            .child(
                row()
                    .flex_wrap()
                    .gap_2()
                    .child(caption("Layer"))
                    .child(if editor.is_busy() {
                        button("layer-busy", layer_name(layer), ButtonStyle::Normal, false)
                            .w(px(88.))
                    } else {
                        dropdown("layer", layer_name(layer), 88., ButtonStyle::Normal).on_click(
                            cx.listener(move |studio, event, window, cx| {
                                let items = [Layout::Standard, Layout::Shift]
                                    .into_iter()
                                    .map(|value| (layer_name(value).into(), Choice::Layer(value)))
                                    .collect();
                                studio.open_popup(
                                    event,
                                    items,
                                    usize::from(layer == Layout::Shift),
                                    window,
                                    cx,
                                );
                            }),
                        )
                    })
                    .when_some(status, |ui, (text, color)| {
                        ui.child(caption(text).text_color(rgb(color)))
                    }),
            )
    }

    fn live_axes(&self) -> [f32; 6] {
        if self.usb_paddles.ready {
            self.usb_paddles.gamepad.axes
        } else if self.tester.gamepad().is_elite {
            self.tester.gamepad().axes
        } else {
            [0.; 6]
        }
    }

    fn live_control(&self, input: Control) -> bool {
        let name = input.live_name();
        let paddle = PADDLE_NAMES.iter().position(|&paddle| paddle == name);
        let held = if self.usb_paddles.ready {
            if let Some(index) = paddle {
                self.usb_paddles.held & (1 << index) != 0
            } else {
                self.usb_paddles
                    .gamepad
                    .pressed()
                    .any(|button| button == name)
            }
        } else {
            (self.tester.gamepad().is_elite && self.tester.gamepad().pressed.contains(&name))
                || (self
                    .live_profile()
                    .is_some_and(|(source, _)| source == super::ProfileSource::Bluetooth)
                    && paddle.is_some_and(|index| self.tester.hid().paddles & (1 << index) != 0))
        };
        let [ls, rs, lt, rt] = crate::input::active_axes(self.live_axes());
        let moving = match input {
            Control::Ls => ls,
            Control::Rs => rs,
            Control::Lt => lt,
            Control::Rt => rt,
            _ => false,
        };
        let (press, recent) = self.tester.controller_press();
        let flash = recent
            && press.is_some_and(|event| match event.button {
                ControllerButton::UsbPaddle(index) => {
                    self.usb_paddles.ready && crate::profile_editor::PADDLES[index] == name
                }
                ControllerButton::Gamepad(button) => {
                    self.tester.gamepad().is_elite && !self.usb_paddles.ready && button == name
                }
                ControllerButton::UsbButton(button) => self.usb_paddles.ready && button == name,
                ControllerButton::BluetoothKey(_) => false,
            });
        held || moving || flash
    }

    fn control_color(&self, input: Control) -> Option<u32> {
        if self.live_control(input) {
            Some((ACCENT << 8) | 0xc7)
        } else if self.hovered_control == Some(input) {
            Some((ACCENT << 8) | 0x91)
        } else {
            None
        }
    }

    fn stick_cap(&self, stage: &Stage, input: Control, center: [f32; 2], axes: [f32; 2]) -> Div {
        let [dx, dy] = stick_offset(axes);
        let size = stage.x(51.77);
        div()
            .absolute()
            .left(stage.x(center[0] + dx) - size / 2.)
            .top(stage.y(center[1] + dy) - size / 2.)
            .size(size)
            .rounded_full()
            .bg(rgb(0x424a53))
            .border_1()
            .border_color(rgb(0x95a0ab))
            .flex()
            .items_center()
            .justify_center()
            .when_some(self.control_color(input), |ui, color| {
                ui.child(div().absolute().inset_0().rounded_full().bg(rgba(color)))
            })
            .child(
                div()
                    .size(stage.x(36.01))
                    .rounded_full()
                    .border_1()
                    .border_color(rgb(0x67737e)),
            )
    }

    fn control_hint(&self, stage: &Stage, input: Control, shape: Shape) -> impl IntoElement {
        let [x, y] = shape.label_anchor(input);
        let anchor = stage.x(x);
        let y = stage.y(y);
        let right = x >= STAGE_WIDTH / 2.;
        let box_width = px(126.);
        let box_left = if right {
            px(stage.width) - box_width
        } else {
            px(0.)
        };
        let end = if right { box_left } else { box_width };
        let label = self.assignment(input).map_or_else(
            || input.label().to_owned(),
            |item| {
                let target = self.editor().setting(item);
                if target != &item.current {
                    format!(
                        "{} · {} → {}",
                        input.id(),
                        output_label(&item.current),
                        output_label(target)
                    )
                } else {
                    format!("{} · {}", input.id(), output_label(target))
                }
            },
        );
        div().absolute().inset_0().with_animation(
            ("control-hint", input as usize),
            Animation::new(Duration::from_millis(205)),
            move |overlay, progress| {
                let dot = (progress * 5.).min(1.);
                let extension = ((progress - 0.16) / 0.44).clamp(0., 1.);
                let reveal = ((progress - 0.55) / 0.45).clamp(0., 1.);
                let line_end = anchor + (end - anchor) * extension;
                overlay
                    .child(
                        div()
                            .absolute()
                            .left(anchor.min(line_end))
                            .top(y)
                            .w((line_end - anchor).abs())
                            .h(px(1.))
                            .bg(rgb(ACCENT_BORDER)),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(anchor - px(2.5))
                            .top(y - px(2.5))
                            .size(px(5.))
                            .rounded_full()
                            .bg(rgb(ACCENT_BRIGHT))
                            .opacity(dot),
                    )
                    .child(
                        row()
                            .absolute()
                            .left(box_left)
                            .top(y - px(13.))
                            .w(box_width)
                            .h(px(26.))
                            .px_2()
                            .justify_center()
                            .rounded_sm()
                            .bg(rgb(ACCENT_SURFACE))
                            .border_1()
                            .border_color(rgb(ACCENT_BORDER))
                            .text_size(px(12.))
                            .text_color(rgb(super::TEXT))
                            .opacity(reveal)
                            .child(div().min_w(px(0.)).text_ellipsis().child(label.clone())),
                    )
            },
        )
    }

    fn diagram(&self, stage: &Stage, cx: &mut Context<Self>) -> Stateful<Div> {
        let angle = self.angle;
        let art = match angle {
            Angle::Front => "front.png",
            Angle::Rear => "rear.png",
            Angle::Top => "top.png",
        };
        let controls = angle.controls();
        let highlights: Vec<_> = controls
            .iter()
            .filter_map(|&(input, shape)| {
                if matches!(input, Control::Ls | Control::Rs) {
                    return None;
                }
                let selected = match angle {
                    Angle::Front => self.face == input,
                    Angle::Top => self.shoulder == input,
                    Angle::Rear => self.paddle == Some(input),
                };
                let draft = angle == Angle::Rear && self.has_paddle_override(input);
                let color = self
                    .control_color(input)
                    .or(draft.then_some((ACCENT << 8) | 0x2e))
                    .or(selected.then_some(0xffffff14))?;
                Some((shape, color, selected))
            })
            .collect();
        let hint = controls
            .iter()
            .find(|(input, _)| self.hovered_control == Some(*input))
            .or_else(|| controls.iter().find(|(input, _)| self.live_control(*input)))
            .copied();
        let bounds = Rc::new(Cell::new(Bounds::default()));
        let measure = Rc::clone(&bounds);
        let hit = Rc::clone(&bounds);
        let figure = div()
            .id("diagram")
            .relative()
            .w(px(stage.width))
            .h(px(stage.height))
            .flex_none()
            .child(
                super::art::image(art)
                    .object_fit(ObjectFit::Fill)
                    .absolute()
                    .inset_0()
                    .size_full(),
            )
            .child(
                canvas(
                    move |box_, _, _| measure.set(box_),
                    move |box_, (), window, _| {
                        for (shape, color, selected) in highlights {
                            shape.paint(box_, PathBuilder::fill(), color, window);
                            if selected {
                                shape.paint(box_, PathBuilder::stroke(px(2.)), 0xffffffef, window);
                            }
                        }
                    },
                )
                .absolute()
                .inset_0()
                .size_full(),
            )
            .when(
                self.hovered_control.is_some_and(|input| {
                    !matches!(
                        input,
                        Control::View
                            | Control::Menu
                            | Control::Xbox
                            | Control::Profile
                            | Control::Pairing
                    )
                }),
                |ui| ui.cursor_pointer(),
            )
            .on_hover(cx.listener(move |studio, entered: &bool, _, cx| {
                if !entered && studio.hovered_control.take().is_some() {
                    cx.notify();
                }
            }))
            .on_mouse_move(
                cx.listener(move |studio, event: &gpui::MouseMoveEvent, _, cx| {
                    let next = angle.at(bounds.get(), event.position);
                    if studio.hovered_control != next {
                        studio.hovered_control = next;
                        cx.notify();
                    }
                }),
            )
            .on_click(
                cx.listener(move |studio, event: &gpui::ClickEvent, window, cx| {
                    let Some(input) = angle.at(hit.get(), event.position()) else {
                        return;
                    };
                    match angle {
                        Angle::Front if FRONT.iter().any(|item| item.0 == input) => {
                            studio.face = input;
                            studio.diagram_focus.focus(window);
                        }
                        Angle::Rear
                            if matches!(
                                input,
                                Control::P1 | Control::P2 | Control::P3 | Control::P4
                            ) =>
                        {
                            studio.paddle = Some(input);
                            studio.open_assignment(input, event, window, cx);
                        }
                        Angle::Rear if input.trigger().is_some() => {
                            studio.angle = Angle::Top;
                            studio.shoulder = input;
                            studio.hovered_control = None;
                        }
                        Angle::Top if input != Control::Pairing => studio.shoulder = input,
                        _ => return,
                    }
                    cx.notify();
                }),
            );
        let figure = if angle == Angle::Front {
            let [lx, ly, rx, ry, _, _] = self.live_axes();
            self.front_controls(figure, false, cx)
                .child(self.stick_cap(stage, Control::Ls, [292.16, 105.18], [lx, ly]))
                .child(self.stick_cap(stage, Control::Rs, [471.10, 174.96], [rx, ry]))
        } else {
            figure
        };
        figure
            .children(controls.iter().filter_map(|&(input, shape)| {
                if !matches!(input, Control::A | Control::B | Control::X | Control::Y)
                    && !PADDLES.contains(&input)
                {
                    return None;
                }
                let [x, y] = shape.label_anchor(input);
                Some(
                    stage
                        .overlay(x, y, 22., 16.)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.))
                        .line_height(px(16.))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(if self.live_control(input) {
                            super::PRIMARY_INK
                        } else {
                            0xffffff
                        }))
                        .child(input.id()),
                )
            }))
            .when(angle != Angle::Rear, |ui| {
                let y = if angle == Angle::Front { 180. } else { 214. };
                let active = self.live_profile().map(|(_, slot)| slot);
                ui.child(
                    stage
                        .overlay(STAGE_WIDTH / 2., y, 32., 28.)
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap_1()
                        .children((1..=3).map(|slot| {
                            let (width, color) = slot_strip_style(slot, active);
                            div().w(px(width)).h(px(3.)).rounded_full().bg(rgb(color))
                        })),
                )
            })
            .when_some(hint, |ui, (input, shape)| {
                ui.child(self.control_hint(stage, input, shape))
            })
    }

    fn compact_controls(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let controls = div().id("compact-controls").pt_3().px(px(4.));
        match self.angle {
            Angle::Front => self.front_controls(controls, true, cx),
            Angle::Rear => controls
                .child(
                    row()
                        .justify_between()
                        .pb_2()
                        .child(self.shoulder_button(Control::Rt, true, cx))
                        .child(self.shoulder_button(Control::Lt, true, cx)),
                )
                .children(REAR_ROWS.into_iter().map(|pair| {
                    row().items_start().gap_3().pb_2().children(
                        pair.into_iter()
                            .map(|input| div().flex_1().child(self.paddle_field(input, cx))),
                    )
                })),
            Angle::Top => controls.children(
                [[Control::Lt, Control::Rt], [Control::Lb, Control::Rb]]
                    .into_iter()
                    .map(|pair| {
                        row().gap_2().pb_2().children(
                            pair.into_iter()
                                .map(|input| self.shoulder_button(input, false, cx).flex_1()),
                        )
                    }),
            ),
        }
    }

    fn front_controls(
        &self,
        figure: Stateful<Div>,
        list_controls: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let figure = figure
            .track_focus(&self.diagram_focus)
            .tab_index(0)
            .on_key_down(
                cx.listener(move |studio, event: &gpui::KeyDownEvent, _, cx| {
                    let key = event.keystroke.key.as_str();
                    if let Some(next) = front_neighbor(studio.face, key, list_controls) {
                        studio.face = next;
                        cx.stop_propagation();
                        cx.notify();
                    }
                }),
            );
        figure.when(list_controls, |ui| {
            ui.children(FRONT.chunks(2).map(|pair| {
                row().gap_2().pb_2().children(
                    pair.iter()
                        .map(|&(input, _, _)| self.face_target(input, cx).flex_1().h(px(32.))),
                )
            }))
        })
    }

    fn face_target(&self, input: Control, cx: &mut Context<Self>) -> Stateful<Div> {
        let selected = self.face == input;
        let live = self.live_control(input);
        let pending = self
            .assignment(input)
            .is_some_and(|item| self.editor().setting(item) != &item.current);
        row()
            .id(("front-input", input as usize))
            .justify_center()
            .cursor_pointer()
            .border_1()
            .rounded(px(4.))
            .text_size(px(13.))
            .font_weight(FontWeight::SEMIBOLD)
            .border_color(rgb(if selected || pending || live {
                ACCENT_BORDER
            } else {
                0x454c54
            }))
            .bg(rgb(if live {
                ACCENT_SELECTION
            } else if selected {
                ACCENT_SURFACE
            } else {
                0x30363c
            }))
            .hover(|ui| ui.bg(rgb(ACCENT_SURFACE)).border_color(rgb(ACCENT)))
            .child(
                if matches!(input, Control::A | Control::B | Control::X | Control::Y) {
                    input.mark()
                } else {
                    input.label()
                },
            )
            .on_click(cx.listener(move |studio, _, window, cx| {
                studio.face = input;
                studio.diagram_focus.focus(window);
                cx.notify();
            }))
    }

    fn shoulder_button(&self, input: Control, rear: bool, cx: &mut Context<Self>) -> Stateful<Div> {
        let selected = !rear && self.shoulder == input;
        let live = self.live_control(input);
        button(("shoulder", input as usize), "", ButtonStyle::Normal, true)
            .h(px(if rear { 28. } else { 32. }))
            .px_2()
            .gap_1()
            .text_size(px(12.))
            .bg(rgb(if live {
                ACCENT_SELECTION
            } else if selected {
                ACCENT_SURFACE
            } else {
                0x282d32
            }))
            .border_color(rgb(if selected || live {
                ACCENT_BORDER
            } else {
                0x505861
            }))
            .child(div().font_weight(FontWeight::SEMIBOLD).child(input.id()))
            .child(caption(if input.trigger().is_some() {
                "Trigger"
            } else {
                "Bumper"
            }))
            .on_click(cx.listener(move |studio, _, _, cx| {
                studio.angle = Angle::Top;
                studio.shoulder = input;
                studio.hovered_control = None;
                cx.notify();
            }))
    }

    fn paddle_field(&self, input: Control, cx: &mut Context<Self>) -> Div {
        let editor = self.editor();
        let changed = self.assignment(input).and_then(|item| {
            let current = editor.setting(item);
            (current != &item.current).then(|| {
                format!(
                    "{} → {}",
                    output_label(&item.current),
                    output_label(current)
                )
            })
        });
        column()
            .gap_1()
            .child(
                row()
                    .gap_2()
                    .child(caption(input.id()).when(
                        self.live_control(input) || self.paddle == Some(input),
                        |ui| ui.text_color(rgb(ACCENT_TEXT)),
                    ))
                    .child(self.assignment_field(input, 95., cx)),
            )
            .min_h(px(54.))
            .min_w(px(136.))
            .when_some(changed, |ui, label| {
                ui.child(
                    caption(label).when(!editor.is_busy() && !editor.needs_read(), |ui| {
                        ui.text_color(rgb(ACCENT_TEXT))
                    }),
                )
            })
    }

    fn inspector(&self, compact: bool, cx: &mut Context<Self>) -> Div {
        let base = row().min_h(px(32.)).flex_wrap().gap_2().justify_center();
        match self.angle {
            Angle::Rear => {
                let editor = self.editor();
                let mode = editor.paddle_mode();
                let mode_row = base.child(caption("Output for all paddles")).child(
                    if !editor.needs_read()
                        && editor.write_unverified().is_none()
                        && !editor.is_busy()
                        && editor.paddle_keyboard_support() != SupportLevel::Unsupported
                    {
                        dropdown("paddle-mode", mode_name(mode), 120., ButtonStyle::Normal)
                            .on_click(cx.listener(move |studio, event, window, cx| {
                                let items = [PaddleMode::Gamepad, PaddleMode::Keyboard]
                                    .into_iter()
                                    .map(|value| {
                                        if value == PaddleMode::Keyboard
                                            && studio.editor().paddle_keyboard_support()
                                                == SupportLevel::ExperimentalBootstrap
                                        {
                                            if studio.editor().has_non_paddle_edits() {
                                                return (
                                                    "Save other edits first".into(),
                                                    Choice::Keep,
                                                );
                                            }
                                            return (
                                                "F-keys · Preview only".into(),
                                                Choice::Mode(value),
                                            );
                                        }
                                        (mode_name(value).into(), Choice::Mode(value))
                                    })
                                    .collect();
                                studio.open_popup(
                                    event,
                                    items,
                                    usize::from(mode == PaddleMode::Keyboard),
                                    window,
                                    cx,
                                );
                            }))
                            .into_any_element()
                    } else {
                        let label = if editor.assignments().is_empty() {
                            "—"
                        } else if editor.unknown_paddles() {
                            "Unknown · View only"
                        } else {
                            mode_name(mode)
                        };
                        div().child(label).into_any_element()
                    },
                );
                column()
                    .items_center()
                    .gap_3()
                    .when(!compact && editor.snapshot().is_some(), |ui| {
                        ui.child(column().gap_1().children(REAR_ROWS.into_iter().map(|pair| {
                            row().items_start().gap_8().children(
                                pair.into_iter().map(|input| self.paddle_field(input, cx)),
                            )
                        })))
                    })
                    .child(mode_row)
            }
            Angle::Front => base
                .when(!compact, |ui| {
                    ui.child(caption("Input"))
                        .child(
                            dropdown("front-choice", self.face.label(), 140., ButtonStyle::Normal)
                                .on_click(cx.listener(move |studio, event, window, cx| {
                                    let index = FRONT
                                        .iter()
                                        .position(|item| item.0 == studio.face)
                                        .unwrap_or(0);
                                    let items = FRONT
                                        .iter()
                                        .map(|&(input, ..)| {
                                            (input.label().into(), Choice::Input(input))
                                        })
                                        .collect();
                                    studio.open_popup(event, items, index, window, cx);
                                })),
                        )
                        .child(caption("→"))
                })
                .child(caption("Output"))
                .child(self.assignment_field(self.face, 100., cx))
                .when_some(self.assignment(self.face), |ui, item| {
                    let current = self.editor().setting(item);
                    ui.when(current != &item.current, |ui| {
                        ui.child(
                            caption(format!(
                                "{} → {}",
                                output_label(&item.current),
                                output_label(current)
                            ))
                            .text_color(rgb(ACCENT_TEXT)),
                        )
                    })
                }),
            Angle::Top => {
                let input = self.shoulder;
                let row = if compact {
                    base.child(title(input.label(), 14.))
                } else {
                    base.child(
                        dropdown("top-choice", input.label(), 144., ButtonStyle::Normal).on_click(
                            cx.listener(move |studio, event, window, cx| {
                                let controls = [Control::Lt, Control::Rt, Control::Lb, Control::Rb];
                                let index =
                                    controls.iter().position(|&item| item == input).unwrap_or(0);
                                let choices = controls
                                    .into_iter()
                                    .map(|item| (item.label().into(), Choice::Input(item)))
                                    .collect();
                                studio.open_popup(event, choices, index, window, cx);
                            }),
                        ),
                    )
                };
                if let Some(axis) = input.trigger() {
                    let percent = (self.live_axes()[axis + 4] * 100.).round() as u8;
                    row.child(caption("Live pull"))
                        .child(title(format!("{percent}%"), 13.))
                } else {
                    row.child(caption("Output"))
                        .child(self.assignment_field(input, 100., cx))
                }
            }
        }
    }

    fn assignment(&self, input: Control) -> Option<&elite_profiles::Assignment> {
        self.editor()
            .assignments()
            .iter()
            .find(|assignment| assignment.input == input.id())
    }

    fn assignment_is_editable(&self, input: Control) -> bool {
        let editor = self.editor();
        !editor.is_busy()
            && editor.write_unverified().is_none()
            && (!editor.is_bootstrap_draft() || PADDLES.contains(&input))
            && !editor.needs_read()
            && self
                .assignment(input)
                .is_some_and(|item| editor.options(item).next().is_some())
    }

    fn has_paddle_override(&self, input: Control) -> bool {
        let editor = self.editor();
        !editor.is_busy()
            && !editor.needs_read()
            && self
                .assignment(input)
                .is_some_and(|item| editor.is_paddle_override(item))
    }

    fn assignment_field(
        &self,
        input: Control,
        width: f32,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let editor = self.editor();
        let Some(assignment) = self.assignment(input) else {
            return caption("—").into_any_element();
        };
        let setting = editor.setting(assignment);
        let label = output_label(setting);
        let shared = setting != &assignment.current
            && setting.value != "pad:0"
            && editor
                .assignments()
                .iter()
                .any(|other| other.input != assignment.input && editor.setting(other) == setting);
        if !self.assignment_is_editable(input) {
            return div()
                .min_h(px(26.))
                .text_size(px(14.))
                .child(label)
                .into_any_element();
        }
        let style = if setting != &assignment.current {
            ButtonStyle::Draft
        } else {
            ButtonStyle::Normal
        };
        dropdown(input.id(), label, width, style)
            .when(shared, |ui| {
                ui.border_color(rgb(WARNING))
                    .tooltip(|_, cx| cx.new(|_| SharedOutput).into())
            })
            .on_click(cx.listener(move |studio, event, window, cx| {
                if matches!(input, Control::P1 | Control::P2 | Control::P3 | Control::P4) {
                    studio.paddle = Some(input);
                }
                studio.open_assignment(input, event, window, cx);
            }))
            .into_any_element()
    }

    fn open_assignment(
        &mut self,
        input: Control,
        event: &gpui::ClickEvent,
        window: &mut gpui::Window,
        cx: &mut Context<Self>,
    ) {
        if !self.assignment_is_editable(input) {
            return;
        }
        let Some(assignment) = self.assignment(input) else {
            return;
        };
        let editor = self.editor();
        let selected = &editor.setting(assignment).value;
        let options: Vec<_> = editor.options(assignment).collect();
        if options.is_empty() {
            return;
        }
        let index = options.iter().position(|option| &option.value == selected);
        let mut items: Vec<_> = options
            .into_iter()
            .map(|option| {
                (
                    output_label(option),
                    Choice::Output(input, option.value.clone()),
                )
            })
            .collect();
        if index.is_none() {
            items.insert(
                0,
                (
                    format!("Keep {}", output_label(&assignment.current)),
                    Choice::Keep,
                ),
            );
        }
        self.open_popup(event, items, index.unwrap_or(0), window, cx);
    }
}

fn stick_offset([x, y]: [f32; 2]) -> [f32; 2] {
    const DEAD_ZONE: f32 = 0.04;
    const TRAVEL: f32 = 8.;
    let magnitude = x.hypot(y);
    if magnitude <= DEAD_ZONE {
        return [0., 0.];
    }
    let distance = (magnitude.min(1.) - DEAD_ZONE) / (1. - DEAD_ZONE) * TRAVEL;
    [x / magnitude * distance, -y / magnitude * distance]
}

fn slot_strip_style(slot: u8, active: Option<u8>) -> (f32, u32) {
    if active == Some(slot) {
        (16., ACCENT_TEXT)
    } else {
        (12., 0x707b85)
    }
}

struct SharedOutput;
impl Render for SharedOutput {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .p_2()
            .bg(rgb(super::FIELD))
            .rounded_md()
            .child(caption(
                "Another input uses this output. See Review for details.",
            ))
    }
}

fn segments() -> Div {
    row()
        .p(px(2.))
        .bg(rgb(0x202328))
        .rounded(px(6.))
        .border_1()
        .border_color(rgb(LINE))
}

pub(super) fn layer_name(layer: Layout) -> &'static str {
    match layer {
        Layout::Standard => "Standard",
        Layout::Shift => "Shift",
    }
}

fn mode_name(mode: PaddleMode) -> &'static str {
    match mode {
        PaddleMode::Gamepad => "Gamepad",
        PaddleMode::Keyboard => "Function Keys",
    }
}

fn front_neighbor(current: Control, key: &str, compact: bool) -> Option<Control> {
    let (dx, dy): (f32, f32) = match key {
        "left" => (-1., 0.),
        "right" => (1., 0.),
        "up" => (0., -1.),
        "down" => (0., 1.),
        _ => return None,
    };
    let index = FRONT.iter().position(|item| item.0 == current)?;
    if compact {
        let col = index % 2;
        let row = index / 2;
        let col = (col as i32 + dx as i32).clamp(0, 1) as usize;
        let row = (row as i32 + dy as i32).clamp(0, 5) as usize;
        return Some(FRONT[row * 2 + col].0);
    }
    let (_, x, y) = FRONT[index];
    FRONT
        .iter()
        .filter_map(|&(input, target_x, target_y)| {
            let (x, y) = (target_x - x, target_y - y);
            let along = dx * x + dy * y;
            (along > 1.).then_some((input, along + (dy * x - dx * y).abs() * 2.5))
        })
        .min_by(|left, right| left.1.total_cmp(&right.1))
        .map(|item| item.0)
        .or(Some(current))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stick_display_preserves_direction_and_limits_radial_travel() {
        assert_eq!(stick_offset([-0.01, 0.02]), [0., 0.]);
        assert_eq!(stick_offset([1., 0.]), [8., 0.]);
        assert_eq!(stick_offset([0., 1.]), [0., -8.]);
        let [x, y] = stick_offset([1., 1.]);
        assert!(x > 0. && y < 0.);
        assert!((x.hypot(y) - 8.).abs() < 0.001);
        assert!(stick_offset([0.5, 0.])[0] < 4.);
    }

    #[test]
    fn diagram_strips_show_only_the_live_controller_slot() {
        for slot in 1..=3 {
            assert_eq!(slot_strip_style(slot, Some(0)), (12., 0x707b85));
            assert_eq!(slot_strip_style(slot, None), (12., 0x707b85));
            assert_eq!(slot_strip_style(slot, Some(slot)), (16., ACCENT_TEXT));
        }
    }

    #[test]
    fn all_four_rear_labels_are_inside_their_hit_regions() {
        for input in PADDLES {
            let shape = Angle::Rear
                .controls()
                .iter()
                .find(|(id, _)| *id == input)
                .unwrap()
                .1;
            assert!(shape.contains(shape.label_anchor(input)), "{}", input.id());
        }
    }

    #[test]
    fn scaled_controller_hit_testing_follows_the_parts() {
        let bounds = Bounds::new(point(px(40.), px(80.)), Size::new(px(411.17), px(175.83)));
        let hit = |angle: Angle, x: f32, y: f32| {
            angle.at(bounds, bounds.origin + point(px(x / 2.), px(y / 2.)))
        };
        for (angle, x, y, control) in [
            (Angle::Front, 530., 138., Some(Control::A)),
            (Angle::Front, 516., 123., None),
            (Angle::Front, 292., 106., Some(Control::Ls)),
            (Angle::Front, 349., 154., Some(Control::Up)),
            (Angle::Front, 376., 181., Some(Control::Right)),
            (Angle::Front, 349., 208., Some(Control::Down)),
            (Angle::Front, 322., 181., Some(Control::Left)),
            (Angle::Front, 411., 129., Some(Control::Profile)),
            (Angle::Front, 447., 105., Some(Control::Menu)),
            (Angle::Top, 214., 106., Some(Control::Lt)),
            (Angle::Top, 217., 162., Some(Control::Lb)),
            (Angle::Top, 361., 132., Some(Control::Pairing)),
            (Angle::Rear, 330., 180., Some(Control::P1)),
            (Angle::Rear, 317., 214., Some(Control::P2)),
            (Angle::Rear, 542., 42., Some(Control::Lt)),
        ] {
            assert_eq!(
                hit(angle, x, y).map(Control::id),
                control.map(Control::id),
                "at ({x}, {y})"
            );
        }
    }
}
