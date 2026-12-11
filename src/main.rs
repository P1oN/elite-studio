mod bluetooth_hid;
mod diagnostics;
mod firmware;
mod firmware_wire;
mod input;
mod profile_editor;
mod quit_guard;
mod recovery;
mod tester;
mod transport;
mod ui;
mod updates;
mod usb_paddles;

use gpui::{
    App, AppContext, Application, Bounds, KeyBinding, Menu, MenuItem, TitlebarOptions,
    WindowBounds, WindowOptions, actions, point, px, size,
};

actions!(
    elite_studio,
    [
        Quit,
        CloseWindow,
        ReadProfiles,
        ReviewDraft,
        ProfileSummary,
        FirstSlot,
        SecondSlot,
        ThirdSlot,
        ShowDiagnostics,
        ShowFirmware,
        CheckAppUpdates,
        ShowHelp
    ]
);

fn main() {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--offline-preview")) {
        if let Err(error) = transport::offline_preview() {
            eprintln!("{error:#}");
            std::process::exit(1);
        }
        return;
    }
    let quit_guard = quit_guard::QuitGuard::install();
    Application::new()
        .with_assets(ui::StudioAssets)
        .run(move |cx: &mut App| {
            cx.bind_keys([
                KeyBinding::new("cmd-r", ReadProfiles, None),
                KeyBinding::new("cmd-shift-r", ReviewDraft, None),
                KeyBinding::new("cmd-i", ProfileSummary, None),
                KeyBinding::new("cmd-1", FirstSlot, None),
                KeyBinding::new("cmd-2", SecondSlot, None),
                KeyBinding::new("cmd-3", ThirdSlot, None),
                KeyBinding::new("cmd-d", ShowDiagnostics, None),
                KeyBinding::new("cmd-shift-f", ShowFirmware, None),
                KeyBinding::new("cmd-/", ShowHelp, None),
                KeyBinding::new("cmd-q", Quit, None),
                KeyBinding::new("cmd-w", CloseWindow, None),
            ]);
            let window = cx
                .open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                            None,
                            size(px(1056.), px(681.)),
                            cx,
                        ))),
                        titlebar: Some(TitlebarOptions {
                            title: Some("Elite Studio".into()),
                            appears_transparent: true,
                            traffic_light_position: Some(point(px(16.), px(21.))),
                        }),
                        window_min_size: Some(size(px(390.), px(520.))),
                        ..Default::default()
                    },
                    |window, cx| cx.new(|cx| ui::Studio::new(window, cx, quit_guard)),
                )
                .expect("macOS could not create the Elite Studio window");
            cx.set_menus(vec![
                Menu {
                    name: "Elite Studio".into(),
                    items: vec![
                        MenuItem::action("Check for App Updates…", CheckAppUpdates),
                        MenuItem::action("Close Window", CloseWindow),
                        MenuItem::action("Quit Elite Studio", Quit),
                    ],
                },
                Menu {
                    name: "Controller".into(),
                    items: vec![
                        MenuItem::action("Read from USB", ReadProfiles),
                        MenuItem::action("Review Slot 3…", ReviewDraft),
                        MenuItem::action("Profile Summary…", ProfileSummary),
                        MenuItem::action("View Slot 1", FirstSlot),
                        MenuItem::action("View Slot 2", SecondSlot),
                        MenuItem::action("View Slot 3", ThirdSlot),
                        MenuItem::action("Input Diagnostics…", ShowDiagnostics),
                        MenuItem::action("Controller Firmware…", ShowFirmware),
                        MenuItem::action("Help…", ShowHelp),
                    ],
                },
            ]);
            cx.on_action(move |_: &Quit, cx| {
                let busy = window.read(cx).is_ok_and(|studio| studio.is_busy(cx));
                if !busy {
                    cx.quit();
                }
            });
            cx.on_window_closed(|cx| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            cx.activate(true);
        });
}
