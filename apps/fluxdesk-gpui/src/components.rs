use gpui::*;

use crate::app::FluxDeskApp;
use crate::state::{EditField, format_with_cursor};
use crate::theme;

pub fn panel() -> Div {
    div()
        .bg(theme::bg_surface())
        .border_1()
        .border_color(theme::border())
        .rounded(px(10.0))
        .p(px(16.0))
        .flex()
        .flex_col()
        .gap(px(10.0))
}

pub fn panel_title(title: &'static str) -> Div {
    div()
        .text_size(px(13.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::text_primary())
        .child(title)
}

pub fn icon(path: &'static str, size_px: f32, color: Hsla) -> Svg {
    svg().path(path).size(px(size_px)).text_color(color)
}

pub fn badge(label: impl Into<SharedString>, bg: Hsla, fg: Hsla) -> Div {
    div()
        .px(px(7.0))
        .py(px(2.0))
        .rounded(px(4.0))
        .bg(bg)
        .text_size(px(11.0))
        .text_color(fg)
        .flex_shrink_0()
        .child(label.into())
}

pub fn info_row(label: &str, value: &str) -> Div {
    div()
        .py(px(6.0))
        .border_t_1()
        .border_color(theme::border())
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .text_size(px(12.5))
                .text_color(theme::text_secondary())
                .flex_shrink_0()
                .child(label.to_string()),
        )
        .child(
            div()
                .text_size(px(12.0))
                .text_color(theme::text_primary())
                .overflow_hidden()
                .child(value.to_string()),
        )
}

pub fn toggle_pill(
    id: &'static str,
    enabled: bool,
    on_label: &'static str,
    off_label: &'static str,
    on_toggle: impl Fn(&mut FluxDeskApp, &ClickEvent, &mut Window, &mut Context<FluxDeskApp>) + 'static,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    div()
        .id(id)
        .cursor_pointer()
        .px(px(10.0))
        .py(px(3.0))
        .rounded(px(99.0))
        .bg(if enabled {
            theme::accent()
        } else {
            theme::border_strong()
        })
        .text_size(px(11.5))
        .text_color(if enabled {
            theme::text_on_accent()
        } else {
            theme::text_primary()
        })
        .flex_shrink_0()
        .on_click(cx.listener(on_toggle))
        .child(if enabled { on_label } else { off_label })
}

pub fn editable_field(
    id: &'static str,
    label: &'static str,
    placeholder: &str,
    value: &str,
    masked: bool,
    field: EditField,
    app: &FluxDeskApp,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let focused = app.drafts.focused == Some(field);
    let display = if value.is_empty() {
        if focused { "|" } else { placeholder }.to_string()
    } else if masked && !focused {
        "*".repeat(value.len().min(16))
    } else if focused {
        format_with_cursor(value, app.drafts.cursor, app.drafts.select_all)
    } else {
        value.to_string()
    };

    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(5.0))
        .child(
            div()
                .text_size(px(12.0))
                .text_color(theme::text_secondary())
                .child(label),
        )
        .child(
            div()
                .id(id)
                .cursor_pointer()
                .px(px(10.0))
                .py(px(7.0))
                .rounded(px(6.0))
                .bg(theme::bg_input())
                .border_1()
                .border_color(if focused {
                    theme::accent()
                } else {
                    theme::border()
                })
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(12.5))
                .text_color(if value.is_empty() && !focused {
                    theme::text_muted()
                } else {
                    theme::text_primary()
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.drafts.focus_field(field);
                    window.focus(&this.focus_handle);
                    cx.notify();
                }))
                .child(display),
        )
}
