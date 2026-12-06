use gpui::{Context, Div, Window, div, prelude::*, px, rgb};

use crate::updates;

use super::{ACCENT_BORDER, ACCENT_BRIGHT, ACCENT_SURFACE, ButtonStyle, Studio, button, row};

pub(super) const BANNER_HEIGHT: f32 = 44.;

impl Studio {
    pub(super) fn check_for_updates(window: &Window, cx: &Context<Self>) {
        let work = cx.background_spawn(async { updates::check() });
        cx.spawn_in(window, async move |entity, cx| {
            if let Ok(Some(update)) = work.await {
                let _ = entity.update_in(cx, |studio, window, _| {
                    studio.available_update = Some(update);
                    window.refresh();
                });
            }
        })
        .detach();
    }

    pub(super) fn update_banner(&self, cx: &mut Context<Self>) -> Option<Div> {
        let update = self.available_update.as_ref()?;
        let download_url = update.download_url.clone();
        Some(
            row()
                .h(px(BANNER_HEIGHT))
                .flex_none()
                .gap_2()
                .px_4()
                .border_b_1()
                .border_color(rgb(ACCENT_BORDER))
                .bg(rgb(ACCENT_SURFACE))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .text_ellipsis()
                        .text_color(rgb(ACCENT_BRIGHT))
                        .child(format!("Elite Studio {} is available", update.version)),
                )
                .child(
                    button("download-update", "Download", ButtonStyle::Primary, true)
                        .on_click(move |_, _, cx| cx.open_url(&download_url)),
                )
                .child(
                    button("dismiss-update", "Later", ButtonStyle::Quiet, true).on_click(
                        cx.listener(|studio, _, window, _| {
                            studio.available_update = None;
                            studio.focus.focus(window);
                            window.refresh();
                        }),
                    ),
                ),
        )
    }
}
