mod bluetooth_hid;
mod diagnostics;
mod firmware;
mod firmware_wire;
mod input;
mod profile_editor;
mod quit_guard;
mod tester;
mod transport;
mod ui;
mod updates;
mod usb_paddles;

use gpui::{
    App, AppContext, Application, Bounds, KeyBinding, Menu, MenuItem, TitlebarOptions,
    WindowBounds, WindowOptions, actions, point, px, size,
};

actions!(elite_studio, [Quit, CloseWindow]);

fn main() {
    let quit_guard = quit_guard::QuitGuard::install();
    Application::new()
        .with_assets(ui::StudioAssets)
        .run(move |cx: &mut App| {
            cx.bind_keys([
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
            cx.set_menus(vec![Menu {
                name: "Elite Studio".into(),
                items: vec![
                    MenuItem::action("Закрыть окно", CloseWindow),
                    MenuItem::action("Выйти из Elite Studio", Quit),
                ],
            }]);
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
