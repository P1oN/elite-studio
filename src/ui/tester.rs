use gpui::{Context, Div, FontWeight, div, prelude::*, px, relative, rgb};

use crate::{
    bluetooth_hid::Status as HidStatus, input::AXIS_NAMES, profile_editor::PADDLES,
    tester::ControllerButton,
};

use super::{
    ACCENT, ACCENT_BORDER, ACCENT_SURFACE, ACCENT_TEXT, ButtonStyle, FIELD, LINE, ProfileSource,
    STATUS_TEXT, Studio, button, caption, column, output_label, profile::layer_name, row, title,
};

const INPUT_MONITORING: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent";

impl Studio {
    pub(super) fn start_usb_paddles(&mut self, cx: &mut Context<Self>) {
        if self.debug_mode()
            || self.real.is_busy()
            || self.firmware.is_busy()
            || !self.real.usb_present()
            || self.usb_paddles.running()
        {
            return;
        }
        self.followed_profile = None;
        self.tester.begin_usb_test();
        let job = self.usb_paddles.start();
        let work = cx.background_spawn(async move { job() });
        cx.spawn(async move |entity, cx| {
            let result = work.await;
            let _ = entity.update(cx, |studio, cx| {
                studio.poll_usb_paddles();
                studio.usb_paddles.complete(result);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn poll_usb_paddles(&mut self) -> bool {
        let (changed, last) = self.usb_paddles.poll();
        if changed && let Some(slot) = self.usb_paddles.profile_slot {
            self.real.note_usb_slot(slot);
        }
        if let Some(press) = last {
            self.tester.record_usb_press(press);
        }
        changed
    }

    pub(super) fn live_profile(&self) -> Option<(ProfileSource, u8)> {
        if self.usb_paddles.running() || self.tester.gamepad().usb.devices.present() {
            return self
                .usb_paddles
                .profile_slot
                .map(|slot| (ProfileSource::Usb, slot));
        }
        self.tester
            .hid()
            .profile_slot
            .map(|slot| (ProfileSource::Bluetooth, slot))
    }

    pub(super) fn follow_live_profile(&mut self) -> bool {
        let profile = self.live_profile();
        if profile == self.followed_profile
            || self.debug_mode()
            || self.dialog.is_some()
            || self.popup.is_some()
            || self.real.is_busy()
        {
            return false;
        }
        self.followed_profile = profile;
        let Some((source, slot @ 1..=3)) = profile else {
            return false;
        };
        if self.select_viewing_slot(slot) {
            crate::diagnostics::event(
                "gui.profile_slot",
                match source {
                    ProfileSource::Usb => "followed_usb",
                    ProfileSource::Bluetooth => "followed_bluetooth",
                },
                std::time::Duration::ZERO,
                usize::from(slot),
            );
            true
        } else {
            false
        }
    }

    pub(super) fn input_diagnostics(&mut self, compact: bool, cx: &mut Context<Self>) -> Div {
        column()
            .child(self.controller_input(compact, cx))
            .child(self.keyboard(compact, cx))
    }

    pub(super) fn diagnostics_focus(&self) -> Vec<usize> {
        let mut order = vec![0];
        if self.can_control_usb_test() {
            order.push(1);
        }
        let hid = self.tester.hid();
        if matches!(
            hid.status,
            HidStatus::PermissionNeeded
                | HidStatus::PermissionDenied
                | HidStatus::PermissionPending
        ) {
            order.push(2);
        }
        if (1..=12).any(|key| hid.keys.count(key) > 0) {
            order.push(3);
        }
        if self.tester.keys().last.is_some() {
            order.push(4);
        }
        order
    }

    fn can_control_usb_test(&self) -> bool {
        if self.usb_paddles.running() {
            return !self.usb_paddles.stopping();
        }
        !self.debug_mode()
            && !self.real.is_busy()
            && !self.firmware.is_busy()
            && self.real.usb_present()
    }

    fn controller_input(&mut self, compact: bool, cx: &mut Context<Self>) -> Div {
        let hid = self.tester.hid();
        let input = self.tester.gamepad();
        let raw_usb = self.usb_paddles.ready;
        let wired_gamepad = &self.usb_paddles.gamepad;
        let connected = raw_usb
            || input.gamepad_available
            || input.usb.devices.present()
            || input.bluetooth.present();
        let (press, highlighted) = self.tester.controller_press();
        if press != self.rendered_press {
            self.rendered_press = press;
            if let Some(event) = press {
                let source = match event.button {
                    ControllerButton::Gamepad(_) => "gamecontroller",
                    ControllerButton::BluetoothKey(_) => "bluetooth_hid",
                    ControllerButton::UsbPaddle(_) | ControllerButton::UsbButton(_) => "usb_raw",
                };
                crate::diagnostics::event(
                    "gui.input_indicator",
                    source,
                    std::time::Duration::ZERO,
                    event.count as usize,
                );
            }
        }
        let hid_count: u64 = (1..=12).map(|key| u64::from(hid.keys.count(key))).sum();
        let report = press.map(|event| match event.button {
            ControllerButton::Gamepad(name) => format!("{name} received · GameController"),
            ControllerButton::BluetoothKey(key) => format!("F{key} received · Bluetooth HID"),
            ControllerButton::UsbPaddle(index) => format!("{} pressed · Raw USB", PADDLES[index]),
            ControllerButton::UsbButton(name) => format!("{name} pressed · Raw USB"),
        });
        let editor = self.editor();
        let slot = self
            .live_profile()
            .filter(|_| !editor.is_demo())
            .map_or(editor.slot(), |(_, slot)| slot);
        let mut mappings: Vec<_> = editor.saved_paddles_for(slot).collect();
        if compact {
            // Match the two rows on the rear view.
            mappings.sort_by_key(|(item, _)| super::profile::rear_order(&item.input));
        }
        let mut pane = section()
            .when(compact, |ui| ui.pb_2().mb_2())
            .child(
                row()
                    .justify_between()
                    .gap_2()
                    .child(title("Controller input", 16.))
                    .child(caption(if connected {
                        "Connected"
                    } else {
                        "Disconnected"
                    })),
            )
            .child(
                row()
                    .flex_wrap()
                    .gap_x(px(24.))
                    .gap_y(px(4.))
                    .child(source_count("Bluetooth HID", hid_count))
                    .child(if raw_usb {
                        source_count("Raw USB buttons", wired_gamepad.count)
                    } else {
                        source_count("GameController", input.press_count)
                    }),
            )
            .when_some(input.gamepad_name.as_ref(), |ui, name| {
                ui.child(caption(format!("GameController · {name}")))
            })
            .when_some(report, |ui, report| {
                ui.child(
                    div()
                        .text_color(rgb(ACCENT_TEXT))
                        .font_weight(FontWeight::SEMIBOLD)
                        .px_2()
                        .py_1()
                        .when(highlighted, |ui| ui.bg(rgb(ACCENT_SURFACE)).rounded_sm())
                        .child(report),
                )
            })
            .when_some(
                self.live_profile().and_then(|(source, slot)| {
                    (source == ProfileSource::Bluetooth).then_some(slot)
                }),
                |ui, slot| {
                    let label = if slot == 0 {
                        "Default".into()
                    } else {
                        format!("Slot {slot}")
                    };
                    ui.child(
                        caption(format!("Bluetooth profile · {label}"))
                            .text_color(rgb(STATUS_TEXT)),
                    )
                },
            )
            .when(
                input.usb.devices.present()
                    || self.usb_paddles.running()
                    || self.usb_paddles.reports_seen
                    || self.usb_paddles.error.is_some(),
                |ui| ui.child(self.usb_paddle_panel(cx)),
            )
            .when(hid_count > 0, |ui| {
                ui.child(
                    row()
                        .gap_2()
                        .flex_wrap()
                        .children((1..=12).filter_map(|key| {
                            let count = hid.keys.count(key);
                            (count > 0).then(|| {
                                caption(format!("F{key} × {count}"))
                                    .when(hid.keys.last == Some(key), |ui| {
                                        ui.text_color(rgb(ACCENT_TEXT))
                                    })
                            })
                        })),
                )
                .child(caption(
                    "Bluetooth key events do not identify a physical paddle.",
                ))
            });

        let message = match hid.status {
            HidStatus::Disconnected | HidStatus::Listening => None,
            HidStatus::Paused => Some("Activate this window to resume Bluetooth HID.".into()),
            HidStatus::PermissionNeeded => Some(
                "Allow Input Monitoring to read the active profile and paddle keys over Bluetooth."
                    .into(),
            ),
            HidStatus::PermissionPending => {
                Some("Waiting for the macOS Input Monitoring request.".into())
            }
            HidStatus::PermissionDenied => Some(
                "Enable Elite Studio in macOS Input Monitoring. Reopen the app if macOS asks."
                    .into(),
            ),
            HidStatus::PermissionGrantedButBlocked => Some(
                "macOS denied the Bluetooth connection. Reopen the app and check the controller."
                    .into(),
            ),
            HidStatus::Synchronizing => {
                Some("Release the paddles to establish the initial Bluetooth state.".into())
            }
            HidStatus::MultipleDevices => {
                Some("Leave one Elite connected to check Bluetooth HID.".into())
            }
            HidStatus::Unavailable => Some("Waiting for Bluetooth HID to become available.".into()),
            HidStatus::OpenFailed(code) => Some(format!(
                "macOS could not open Bluetooth HID (0x{:08x}).",
                code as u32
            )),
        };
        if let Some(message) = message {
            pane = pane.child(
                row()
                    .gap_2()
                    .flex_wrap()
                    .child(caption(message))
                    .when(hid.status == HidStatus::PermissionNeeded, |ui| {
                        ui.child(
                            button("hid-enable", "Enable HID", ButtonStyle::Primary, true)
                                .track_focus(&self.dialog_focus[2])
                                .on_click(cx.listener(|studio, _, window, cx| {
                                    studio.tester.request_hid_access(window.is_window_active());
                                    cx.notify();
                                })),
                        )
                    })
                    .when(
                        matches!(
                            hid.status,
                            HidStatus::PermissionDenied | HidStatus::PermissionPending
                        ),
                        |ui| {
                            ui.child(
                                button("hid-settings", "Open Settings", ButtonStyle::Normal, true)
                                    .track_focus(&self.dialog_focus[2])
                                    .on_click(
                                        cx.listener(|_, _, _, cx| cx.open_url(INPUT_MONITORING)),
                                    ),
                            )
                        },
                    ),
            );
        }
        if hid_count > 0 {
            pane = pane.child(
                button("clear-hid", "Clear HID counts", ButtonStyle::Quiet, true)
                    .track_focus(&self.dialog_focus[3])
                    .mr_auto()
                    .px_1()
                    .on_click(cx.listener(|studio, _, _, cx| {
                        studio.tester.reset_hid();
                        cx.notify();
                    })),
            );
        }
        if raw_usb || input.gamepad_available {
            let wired_buttons = raw_usb.then(|| wired_gamepad.pressed().collect::<Vec<_>>());
            let pressed = wired_buttons.as_deref().unwrap_or(&input.pressed);
            let axes = if raw_usb {
                wired_gamepad.axes
            } else {
                input.axes
            };
            pane = pane
                .child(
                    row()
                        .gap_1()
                        .flex_wrap()
                        .when(pressed.is_empty(), |ui| {
                            ui.child(caption("Buttons released"))
                        })
                        .children(pressed.iter().map(|name| {
                            row()
                                .px_2()
                                .rounded_sm()
                                .bg(rgb(ACCENT_SURFACE))
                                .child(*name)
                        })),
                )
                .child(
                    row().gap_x(px(16.)).gap_y(px(8.)).flex_wrap().children(
                        AXIS_NAMES.into_iter().zip(axes).enumerate().map(
                            |(index, (label, value))| {
                                let (left, width) = axis_bar(index, value);
                                column()
                                    .min_w(px(92.))
                                    .gap_1()
                                    .child(
                                        row()
                                            .justify_between()
                                            .child(caption(label))
                                            .child(caption(format!("{value:.2}"))),
                                    )
                                    .child(
                                        div()
                                            .relative()
                                            .h(px(4.))
                                            .rounded_full()
                                            .bg(rgb(0x515b65))
                                            .when(index < 4, |ui| {
                                                ui.child(
                                                    div()
                                                        .absolute()
                                                        .left(relative(0.5))
                                                        .w(px(1.))
                                                        .h_full()
                                                        .bg(rgb(STATUS_TEXT)),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .h_full()
                                                    .absolute()
                                                    .left(relative(left))
                                                    .w(relative(width))
                                                    .bg(rgb(ACCENT))
                                                    .rounded_full(),
                                            ),
                                    )
                            },
                        ),
                    ),
                );
        }
        if editor.snapshot().is_none() {
            return pane.child(caption(
                "Read the controller profiles over USB to see saved paddle mappings.",
            ));
        }
        if slot == 0 {
            return pane.child(caption(
                "Default profile active · No saved slot selected on the controller.",
            ));
        }
        let columns = if compact { 2 } else { 4 };
        pane.child(
            column()
                .mt_2()
                .gap_2()
                .child(caption(format!(
                    "{} · Slot {slot} · {}",
                    if editor.is_demo() {
                        "Demo"
                    } else {
                        "Last USB read"
                    },
                    layer_name(editor.layout())
                )))
                .child(
                    column()
                        .rounded_lg()
                        .border_1()
                        .border_color(rgb(LINE))
                        .overflow_hidden()
                        .bg(rgb(FIELD))
                        .children(mappings.chunks(columns).enumerate().map(|(line, items)| {
                            row()
                                .when(line > 0, |ui| ui.border_t_1().border_color(rgb(LINE)))
                                .children(items.iter().enumerate().map(|(col, (item, pending))| {
                                    let item = *item;
                                    row()
                                        .gap_2()
                                        .flex_1()
                                        .min_h(px(if compact { 36. } else { 44. }))
                                        .flex_wrap()
                                        .px(px(if compact { 10. } else { 16. }))
                                        .py_2()
                                        .when(col > 0, |ui| ui.border_l_1().border_color(rgb(LINE)))
                                        .child(caption(item.input.clone()))
                                        .child(title(output_label(&item.current), 14.))
                                        .when_some(*pending, |ui, output| {
                                            ui.child(
                                                caption(format!(
                                                    "Pending {}",
                                                    output_label(output)
                                                ))
                                                .text_color(rgb(ACCENT_TEXT)),
                                            )
                                        })
                                }))
                        })),
                )
                .when(editor.needs_read(), |ui| {
                    ui.child(
                        caption(
                            "This snapshot may belong to another controller. Read again over USB.",
                        )
                        .text_color(rgb(super::WARNING)),
                    )
                }),
        )
    }

    fn usb_paddle_panel(&self, cx: &mut Context<Self>) -> Div {
        let input = &self.usb_paddles;
        let can_start = self.can_control_usb_test();
        let action = if input.running() {
            button(
                "stop-usb-paddles",
                "Stop USB test",
                ButtonStyle::Normal,
                !input.stopping(),
            )
            .when(!input.stopping(), |ui| {
                ui.track_focus(&self.dialog_focus[1])
                    .on_click(cx.listener(|studio, _, _, cx| {
                        studio.usb_paddles.stop();
                        cx.notify();
                    }))
            })
        } else {
            button(
                "start-usb-paddles",
                "Start USB test",
                ButtonStyle::Primary,
                can_start,
            )
            .when(can_start, |ui| {
                ui.track_focus(&self.dialog_focus[1])
                    .on_click(cx.listener(|studio, _, _, cx| studio.start_usb_paddles(cx)))
            })
        };
        let status = if input.stopping() {
            "Returning the controller to macOS…"
        } else if input.ready && !input.reports_seen {
            "Waiting for input. Press Profile, press a button or move a stick."
        } else if input.ready {
            "Listening to raw USB reports."
        } else if input.running() {
            "Waiting for macOS authorization and USB connection…"
        } else if !self.real.usb_present() {
            "Connect one Elite Series 2 over USB."
        } else {
            "The test temporarily takes over the controller from macOS."
        };
        column()
            .gap_2()
            .child(
                row()
                    .gap_2()
                    .justify_between()
                    .flex_wrap()
                    .child(title("USB paddles", 14.))
                    .child(action),
            )
            .child(row().gap_2().flex_wrap().child(caption(status)).when_some(
                input.profile_slot,
                |ui, slot| {
                    ui.child(
                        caption(if slot == 0 {
                            "Controller profile · Default".into()
                        } else {
                            format!("Controller profile · Slot {slot}")
                        })
                        .text_color(rgb(STATUS_TEXT)),
                    )
                },
            ))
            .when(!input.initial_holds().is_empty(), |ui| {
                ui.child(caption(format!(
                    "Down on first report · {}. Release and press again to count.",
                    input.initial_holds().join(", ")
                )))
            })
            .when_some(input.error.as_ref(), |ui, error| {
                ui.child(caption(error.clone()).text_color(rgb(super::ERROR)))
            })
            .child(
                row()
                    .gap_1()
                    .children(PADDLES.into_iter().enumerate().map(|(index, name)| {
                        let held = input.held & (1 << index) != 0;
                        row()
                            .flex_1()
                            .min_w(px(0.))
                            .h(px(32.))
                            .px_2()
                            .gap_1()
                            .justify_between()
                            .rounded_sm()
                            .border_1()
                            .border_color(rgb(if held { ACCENT_BORDER } else { LINE }))
                            .bg(rgb(if held { ACCENT_SURFACE } else { FIELD }))
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(name))
                            .child(caption(input.counts[index].to_string()))
                    })),
            )
    }

    fn keyboard(&self, compact: bool, cx: &mut Context<Self>) -> Div {
        let keys = self.tester.keys();
        let columns = if compact { 6 } else { 12 };
        column()
            .gap_2()
            .child(
                row()
                    .justify_between()
                    .child(title("Window keyboard", 16.))
                    .child(
                        button(
                            "clear-keyboard",
                            "Clear counts",
                            ButtonStyle::Normal,
                            keys.last.is_some(),
                        )
                        .when(keys.last.is_some(), |ui| {
                            ui.track_focus(&self.dialog_focus[4]).on_click(cx.listener(
                                |studio, _, _, cx| {
                                    studio.tester.reset_keys();
                                    cx.notify();
                                },
                            ))
                        }),
                    ),
            )
            .child(column().gap_1().children((0..12 / columns).map(|line| {
                row()
                    .gap_1()
                    .children((1 + line * columns..=columns + line * columns).map(|key| {
                        let recent = keys.last == Some(key);
                        row()
                            .flex_1()
                            .min_w(px(0.))
                            .min_h(px(if compact { 32. } else { 37. }))
                            .px(px(if compact { 5. } else { 8. }))
                            .gap_1()
                            .justify_between()
                            .rounded(px(4.))
                            .border_1()
                            .bg(rgb(if recent { ACCENT_SURFACE } else { FIELD }))
                            .border_color(rgb(if recent { ACCENT_BORDER } else { LINE }))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(format!("F{key}")),
                            )
                            .child(caption(keys.count(key).to_string()))
                    }))
            })))
            .child(caption(if !self.active {
                "Activate this window to check function keys.".into()
            } else if let Some(key) = keys.last {
                format!("F{key} received · Window keyboard")
            } else {
                "Waiting for a function key.".into()
            }))
    }
}

fn section() -> Div {
    column()
        .gap_2()
        .pb_4()
        .mb_4()
        .border_b_1()
        .border_color(rgb(LINE))
}

fn source_count(source: &str, count: u64) -> Div {
    row()
        .flex_1()
        .min_w(px(145.))
        .gap_1()
        .child(caption(source.to_owned()))
        .child(format!("{count} events"))
}

fn axis_bar(index: usize, value: f32) -> (f32, f32) {
    if index >= 4 {
        return (0., value.clamp(0., 1.));
    }
    let delta = value.clamp(-1., 1.) * 0.5;
    (0.5 + delta.min(0.), delta.abs())
}

#[test]
fn sticks_have_a_center_and_triggers_start_at_zero() {
    assert_eq!(axis_bar(0, -1.), (0., 0.5));
    assert_eq!(axis_bar(1, 0.), (0.5, 0.));
    assert_eq!(axis_bar(2, 0.5), (0.5, 0.25));
    assert_eq!(axis_bar(5, 1.), (0., 1.));
}
