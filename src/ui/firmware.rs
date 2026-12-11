use gpui::{Context, Div, Stateful, Window, prelude::*, rgb};

use crate::{
    firmware::{self, Comparison},
    firmware_wire::{Progress, Version},
    input::{Devices, usb_devices},
};

use super::{ButtonStyle, Dialog, ERROR, Studio, WARNING, button, caption, column};

#[derive(Default)]
pub(super) enum State {
    #[default]
    Idle,
    Checking,
    Compared(Comparison),
    Installing {
        socket: std::os::unix::net::UnixDatagram,
        stage: Option<Progress>,
    },
    Installed(Version),
    Failed(String),
    Unverified(String),
}

impl State {
    pub(super) fn poll_progress(&mut self) -> bool {
        let Self::Installing { socket, stage } = self else {
            return false;
        };
        let previous = *stage;
        let mut message = [0; 128];
        for _ in 0..32 {
            let Ok(size) = socket.recv(&mut message) else {
                break;
            };
            if let Ok(update) = serde_json::from_slice::<Progress>(&message[..size]) {
                *stage = Some(update);
            }
        }
        *stage != previous
    }

    pub(super) fn is_busy(&self) -> bool {
        matches!(self, Self::Checking | Self::Installing { .. })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Check,
    Install,
}

impl Studio {
    pub(super) fn firmware_button(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let enabled = !self.debug_mode() && !self.real.is_busy() && !self.firmware.is_busy();
        button(
            "firmware",
            "Controller firmware…",
            ButtonStyle::Normal,
            enabled,
        )
        .when(enabled, |ui| {
            ui.on_click(cx.listener(|studio, _, window, cx| {
                studio.open_dialog(Dialog::Firmware, window, cx);
            }))
        })
    }

    fn firmware_action(&self) -> Option<Action> {
        if self.real.is_busy()
            || self.real.write_unverified().is_some()
            || self.usb_paddles.running()
            || self.debug_mode()
        {
            return None;
        }
        let usb = &self.tester.gamepad().usb;
        let serial = usb
            .serial()
            .filter(|_| matches!(usb.devices, Devices::One(_)))?;
        match &self.firmware {
            State::Idle | State::Failed(_) | State::Unverified(_) => Some(Action::Check),
            State::Compared(comparison) if comparison.serial() != serial => Some(Action::Check),
            State::Compared(comparison)
                if crate::firmware_wire::INSTALL_ENABLED && comparison.can_install() =>
            {
                Some(Action::Install)
            }
            _ => None,
        }
    }

    pub(super) fn firmware_has_action(&self) -> bool {
        self.firmware_action().is_some()
    }

    pub(super) fn firmware_content(&self) -> Div {
        let usb = self.tester.gamepad().usb.clone();
        let mut content = column().gap_3();
        match &self.firmware {
            State::Idle => {
                content = content.child(caption(
                    "Compare installed versions with Microsoft’s catalog. Checking does not install firmware.",
                ));
            }
            State::Checking => {
                content = content.child(caption("Downloading the Microsoft package and reading the controller’s firmware versions…"));
            }
            State::Installing { stage, .. } => {
                let label = match stage {
                    None => "Waiting for authorization and the controller…".to_owned(),
                    Some(Progress::Component { id, done, total }) => {
                        format!("Component {id} · {done} of {total} bytes processed")
                    }
                    Some(Progress::Restarting) => "Waiting for the controller to restart…".into(),
                    Some(Progress::Reconnected) => "Controller reconnected".into(),
                    Some(Progress::CheckingVersions) => "Checking installed versions…".into(),
                    Some(Progress::RetryingRead) => "Retrying a read…".into(),
                    Some(Progress::Verifying) => "Verifying versions after restart…".into(),
                };
                content = content.child(caption(label));
                content = content
                    .child(caption("Installing and verifying the firmware. The controller may restart more than once."))
                    .child(caption("Keep the controller connected and your Mac awake. This can take several minutes.").text_color(rgb(WARNING)));
            }
            State::Installed(version) => {
                content = content
                    .child(caption(format!(
                        "Firmware {} was verified after the controller restarted.",
                        version_text(*version)
                    )))
                    .child(caption("Read from USB to refresh your hardware profiles."));
            }
            State::Unverified(error) => {
                content = content.child(caption("Installation unverified. Reconnect over USB and compare versions before attempting any further update.").text_color(rgb(WARNING)))
                    .child(caption(error.clone()).text_color(rgb(ERROR)));
            }
            State::Failed(error) => {
                content = content.child(caption(error.clone()).text_color(rgb(ERROR)));
            }
            State::Compared(comparison) => {
                let channel = if comparison.beta {
                    "Microsoft beta"
                } else {
                    "Microsoft"
                };
                content = content
                    .child(caption(format!(
                        "Available package {} · {channel}",
                        version_text(comparison.version())
                    )))
                    .child(column().gap_1().children(comparison.components.iter().map(
                        |component| {
                            caption(format!(
                                "Component {} · Installed {} · Available {}",
                                component.id,
                                version_text(component.installed),
                                version_text(component.available)
                            ))
                        },
                    )));
                if comparison.would_downgrade() {
                    content = content.child(
                        caption("This package would downgrade a firmware component.")
                            .text_color(rgb(WARNING)),
                    );
                } else if comparison.can_install() && !crate::firmware_wire::INSTALL_ENABLED {
                    content = content.child(caption("Update available. This build only compares versions. Use Xbox Accessories to install firmware."));
                } else if comparison.can_install() {
                    content = content
                        .child(caption("Installation is experimental on Elite Series 2. An interruption can leave the controller unusable.").text_color(rgb(WARNING)))
                        .child(caption("Keep the controller connected directly by USB and your Mac awake until verification finishes."));
                } else {
                    content = content.child(caption("The controller already has this firmware."));
                }
            }
        }
        if !self.firmware.is_busy() {
            if self.real.write_unverified().is_some() {
                content = content.child(caption("Resolve the interrupted profile write first."));
            } else if self.usb_paddles.running() {
                content = content.child(caption(
                    "Close this dialog and stop the USB test to continue.",
                ));
            } else if !matches!(usb.devices, Devices::One(_)) {
                content = content.child(caption(
                    "Connect one Elite Series 2 with a USB-C data cable.",
                ));
            } else if usb.serial().is_none() {
                content = content.child(caption(
                    "Reconnect the controller so macOS can read its USB serial number.",
                ));
            } else if let State::Compared(comparison) = &self.firmware
                && usb.serial() != Some(comparison.serial())
            {
                content = content.child(caption(
                    "The connected controller has changed. Check its firmware before installing.",
                ));
            }
        }
        content
    }

    pub(super) fn firmware_actions(&self, actions: Div, cx: &mut Context<Self>) -> Div {
        let Some(action) = self.firmware_action() else {
            return actions;
        };
        actions.child(
            button(
                "firmware-action",
                match (&self.firmware, action) {
                    (_, Action::Check) => "Check for Firmware",
                    (State::Compared(comparison), Action::Install) if comparison.beta => {
                        "Install Beta Firmware"
                    }
                    (_, Action::Install) => "Install Firmware",
                },
                ButtonStyle::Primary,
                true,
            )
            .track_focus(&self.dialog_focus[1])
            .on_click(
                cx.listener(move |studio, _, window, cx| studio.run_firmware(action, window, cx)),
            ),
        )
    }

    fn run_firmware(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if self.firmware_action() != Some(action) {
            return;
        }
        let usb = usb_devices();
        let Some(serial) = usb
            .serial()
            .filter(|_| matches!(usb.devices, Devices::One(_)))
        else {
            self.firmware = State::Failed(
                "Connect one Elite Series 2 via USB and check its firmware again.".into(),
            );
            cx.notify();
            return;
        };
        let Some(guard) = self.quit_guard.begin_operation() else {
            self.firmware = State::Failed(
                "Could not prevent the app from closing during the firmware operation.".into(),
            );
            cx.notify();
            return;
        };
        let serial = serial.to_owned();
        let work = match action {
            Action::Check => {
                self.firmware = State::Checking;
                cx.background_spawn(
                    async move { (firmware::check(serial).map(State::Compared), guard) },
                )
            }
            Action::Install => {
                let State::Compared(comparison) = std::mem::take(&mut self.firmware) else {
                    return;
                };
                if comparison.serial() != serial {
                    self.firmware = State::Failed(
                        "The connected controller has changed. Check its firmware again.".into(),
                    );
                    cx.notify();
                    return;
                }
                let Ok(socket) = comparison.progress_socket() else {
                    self.firmware = State::Failed(
                        "Could not start firmware progress monitoring. No update started.".into(),
                    );
                    cx.notify();
                    return;
                };
                self.firmware = State::Installing {
                    socket,
                    stage: None,
                };
                cx.background_spawn(
                    async move { (comparison.install().map(State::Installed), guard) },
                )
            }
        };
        self.dialog_focus[0].focus(window);
        cx.notify();
        cx.spawn_in(window, async move |entity, cx| {
            let (result, _guard) = work.await;
            let _ = entity.update_in(cx, |studio, _, cx| {
                studio.real.set_usb(usb_devices());
                let cancelled = result
                    .as_ref()
                    .is_err_and(|error| error.is::<crate::transport::AuthorizationCancelled>());
                if action == Action::Install && !cancelled {
                    studio.real.invalidate_usb_snapshot();
                }
                studio.firmware = result.unwrap_or_else(|error| match action {
                    _ if cancelled => {
                        State::Failed("Authorization cancelled. No firmware was installed.".into())
                    }
                    Action::Install => State::Unverified(format!("{error:#}")),
                    Action::Check => State::Failed(format!("{error:#}")),
                });
                cx.notify();
            });
        })
        .detach();
    }
}

fn version_text([major, minor, build, revision]: Version) -> String {
    format!("{major}.{minor}.{build}.{revision}")
}
