use gpui::*;

use crate::app::FluxDeskApp;
use crate::state::EditField;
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
    window: &Window,
    cx: &mut Context<FluxDeskApp>,
) -> impl IntoElement {
    let input = app.input_for(field, value, placeholder, masked, cx);
    let focused = input.read(cx).focus_handle(cx).is_focused(window);
    let input_for_focus = input.clone();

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
                .cursor(CursorStyle::IBeam)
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
                .flex()
                .items_center()
                .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                    cx.stop_propagation();
                    input_for_focus.update(cx, |ti, cx| {
                        ti.handle_container_mouse_down(event, window, cx);
                    });
                })
                .child(input),
        )
}
