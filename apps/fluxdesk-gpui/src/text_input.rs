use std::ops::Range;
use std::time::Duration;

use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, DispatchPhase, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable,
    GlobalElementId, IntoElement, KeyBinding, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, ShapedLine, SharedString, Style,
    Subscription, Task, TextRun, UTF16Selection, UnderlineStyle, Window, actions, div, fill,
    point, prelude::*, px, relative, size,
};

use crate::theme;

actions!(
    flux_text_input,
    [
        Backspace,
        Delete,
        ClearAll,
        Left,
        Right,
        SelectLeft,
        SelectRight,
        SelectAll,
        Home,
        End,
        SelectHome,
        SelectEnd,
        Paste,
        Cut,
        Copy,
        Blur,
    ]
);

pub fn register_key_bindings(cx: &mut App) {
    let ctx = Some("TextInput");
    let mut bindings = vec![
        KeyBinding::new("backspace", Backspace, ctx),
        KeyBinding::new("delete", Delete, ctx),
        KeyBinding::new("left", Left, ctx),
        KeyBinding::new("right", Right, ctx),
        KeyBinding::new("shift-left", SelectLeft, ctx),
        KeyBinding::new("shift-right", SelectRight, ctx),
        KeyBinding::new("home", Home, ctx),
        KeyBinding::new("end", End, ctx),
        KeyBinding::new("shift-home", SelectHome, ctx),
        KeyBinding::new("shift-end", SelectEnd, ctx),
        KeyBinding::new("escape", Blur, ctx),
        KeyBinding::new("enter", Blur, ctx),
    ];

    #[cfg(target_os = "macos")]
    bindings.extend([
        KeyBinding::new("cmd-a", SelectAll, ctx),
        KeyBinding::new("cmd-c", Copy, ctx),
        KeyBinding::new("cmd-v", Paste, ctx),
        KeyBinding::new("cmd-x", Cut, ctx),
        KeyBinding::new("cmd-backspace", ClearAll, ctx),
        KeyBinding::new("cmd-left", Home, ctx),
        KeyBinding::new("cmd-right", End, ctx),
        KeyBinding::new("cmd-shift-left", SelectHome, ctx),
        KeyBinding::new("cmd-shift-right", SelectEnd, ctx),
    ]);

    #[cfg(not(target_os = "macos"))]
    bindings.extend([
        KeyBinding::new("ctrl-a", SelectAll, ctx),
        KeyBinding::new("ctrl-c", Copy, ctx),
        KeyBinding::new("ctrl-v", Paste, ctx),
        KeyBinding::new("ctrl-x", Cut, ctx),
        KeyBinding::new("ctrl-backspace", ClearAll, ctx),
    ]);

    cx.bind_keys(bindings);
}

pub enum TextInputEvent {
    Changed(String),
    BlurRequested,
}

pub struct TextInput {
    focus_handle: FocusHandle,
    content: String,
    placeholder: SharedString,
    masked: bool,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    scroll_offset: Pixels,
    is_selecting: bool,
    blink_visible: bool,
    blink_epoch: usize,
    blink_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<TextInputEvent> for TextInput {}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TextInput {
    pub fn new(
        initial: String,
        placeholder: impl Into<SharedString>,
        masked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let end = initial.len();
        let on_focus = cx.on_focus(&focus_handle, window, |this, _window, cx| {
            this.reset_blink(cx);
            cx.notify();
        });
        let on_blur = cx.on_blur(&focus_handle, window, |this, _window, cx| {
            this.stop_blink();
            this.is_selecting = false;
            this.marked_range = None;
            let cursor = this.cursor_offset();
            this.selected_range = cursor..cursor;
            this.scroll_offset = px(0.0);
            cx.notify();
        });

        Self {
            focus_handle,
            content: initial,
            placeholder: placeholder.into(),
            masked,
            selected_range: end..end,
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            scroll_offset: px(0.0),
            is_selecting: false,
            blink_visible: false,
            blink_epoch: 0,
            blink_task: None,
            _subscriptions: vec![on_focus, on_blur],
        }
    }

    pub fn sync_external(&mut self, value: &str, placeholder: &str, masked: bool) {
        if self.placeholder.as_ref() != placeholder {
            self.placeholder = placeholder.to_string().into();
        }
        self.masked = masked;
        if self.content != value {
            self.content.clear();
            self.content.push_str(value);
            let end = self.content.len();
            self.selected_range = end..end;
            self.selection_reversed = false;
            self.marked_range = None;
            self.scroll_offset = px(0.0);
        }
    }

    pub fn handle_container_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.on_mouse_down(event, window, cx);
    }

    fn reset_blink(&mut self, cx: &mut Context<Self>) {
        self.blink_visible = true;
        self.blink_epoch = self.blink_epoch.wrapping_add(1);
        let epoch = self.blink_epoch;
        self.blink_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(530))
                    .await;
                let keep_going = this.update(cx, |input, cx| {
                    if input.blink_epoch != epoch {
                        return false;
                    }
                    input.blink_visible = !input.blink_visible;
                    cx.notify();
                    true
                });
                if !matches!(keep_going, Ok(true)) {
                    break;
                }
            }
        }));
    }

    fn stop_blink(&mut self) {
        self.blink_epoch = self.blink_epoch.wrapping_add(1);
        self.blink_task = None;
        self.blink_visible = false;
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.start, cx);
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), cx);
        } else {
            self.move_to(self.selected_range.end, cx);
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.selected_range = 0..self.content.len();
        self.selection_reversed = false;
        self.reset_blink(cx);
        cx.notify();
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn select_home(&mut self, _: &SelectHome, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(0, cx);
    }

    fn select_end(&mut self, _: &SelectEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.content.len(), cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.previous_boundary(self.cursor_offset()), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.next_boundary(self.cursor_offset()), cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn clear_all(&mut self, _: &ClearAll, window: &mut Window, cx: &mut Context<Self>) {
        self.selected_range = 0..self.content.len();
        self.selection_reversed = false;
        self.replace_text_in_range(None, "", window, cx);
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let clean = text.replace(['\r', '\n'], "");
            self.replace_text_in_range(None, &clean, window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let range = self.clamped_selected_range();
        let text = if !range.is_empty() {
            &self.content[range]
        } else if !self.content.is_empty() {
            &self.content
        } else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        let range = self.clamped_selected_range();
        if !range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(self.content[range].to_string()));
            self.replace_text_in_range(None, "", window, cx);
        }
    }

    fn blur_action(&mut self, _: &Blur, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(TextInputEvent::BlurRequested);
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let was_focused = self.focus_handle.is_focused(window);
        window.focus(&self.focus_handle);
        self.reset_blink(cx);

        if self.masked && !was_focused {
            self.is_selecting = false;
            self.move_to(self.content.len(), cx);
            return;
        }

        if event.click_count >= 3 {
            self.is_selecting = false;
            self.selected_range = 0..self.content.len();
            self.selection_reversed = false;
            cx.notify();
            return;
        }

        let idx = self.index_for_mouse_position(event.position);
        if event.click_count == 2 {
            self.is_selecting = false;
            self.selected_range = self.word_range_at(idx);
            self.selection_reversed = false;
            cx.notify();
            return;
        }

        self.is_selecting = true;
        if event.modifiers.shift {
            self.select_to(idx, cx);
        } else {
            self.move_to(idx, cx);
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        }
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = clamp_char_boundary(&self.content, offset);
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.reset_blink(cx);
        cx.notify();
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = clamp_char_boundary(&self.content, offset);
        let prev_range = self.selected_range.clone();
        let prev_reversed = self.selection_reversed;
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        if self.selected_range != prev_range || self.selection_reversed != prev_reversed {
            self.reset_blink(cx);
            cx.notify();
        }
    }

    fn clamped_selected_range(&self) -> Range<usize> {
        let start = clamp_char_boundary(&self.content, self.selected_range.start);
        let end = clamp_char_boundary(&self.content, self.selected_range.end);
        start.min(end)..start.max(end)
    }

    fn cursor_offset(&self) -> usize {
        let range = self.clamped_selected_range();
        if self.selection_reversed {
            range.start
        } else {
            range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return self.content.len();
        };
        let x = position.x - bounds.left() + self.scroll_offset;
        if x <= px(0.0) {
            return 0;
        }
        clamp_char_boundary(&self.content, line.closest_index_for_x(x))
    }

    fn word_range_at(&self, offset: usize) -> Range<usize> {
        if self.content.is_empty() {
            return 0..0;
        }
        let offset = clamp_char_boundary(&self.content, offset);
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let pivot = self.content[offset..]
            .chars()
            .next()
            .or_else(|| self.content[..offset].chars().next_back());
        let Some(pivot) = pivot else {
            return 0..0;
        };
        let target_is_word = is_word(pivot);

        let mut start = offset;
        for (idx, ch) in self.content[..offset].char_indices().rev() {
            if is_word(ch) == target_is_word && !ch.is_whitespace() {
                start = idx;
            } else {
                break;
            }
        }
        let mut end = offset;
        for (rel_idx, ch) in self.content[offset..].char_indices() {
            if is_word(ch) == target_is_word && !ch.is_whitespace() {
                end = offset + rel_idx + ch.len_utf8();
            } else {
                break;
            }
        }
        start..end
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let offset = clamp_char_boundary(&self.content, offset);
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        let offset = clamp_char_boundary(&self.content, offset);
        self.content[..offset]
            .char_indices()
            .next_back()
            .map(|(idx, _)| idx)
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        let offset = clamp_char_boundary(&self.content, offset);
        self.content[offset..]
            .chars()
            .next()
            .map(|ch| offset + ch.len_utf8())
            .unwrap_or(self.content.len())
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let range = self.clamped_selected_range();
        Some(UTF16Selection {
            range: self.range_to_utf16(&range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let filtered: String = new_text.chars().filter(|c| !c.is_control()).collect();
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.clamped_selected_range());
        let start = clamp_char_boundary(&self.content, range.start);
        let end = clamp_char_boundary(&self.content, range.end).max(start);

        self.content.replace_range(start..end, &filtered);
        let next_pos = start + filtered.len();
        self.selected_range = next_pos..next_pos;
        self.selection_reversed = false;
        self.marked_range = None;
        self.reset_blink(cx);
        cx.emit(TextInputEvent::Changed(self.content.clone()));
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.clamped_selected_range());
        let start = clamp_char_boundary(&self.content, range.start);
        let end = clamp_char_boundary(&self.content, range.end).max(start);

        self.content.replace_range(start..end, new_text);
        if !new_text.is_empty() {
            self.marked_range = Some(start..start + new_text.len());
        } else {
            self.marked_range = None;
        }
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .map(|r| {
                let s = clamp_char_boundary(&self.content, start + r.start);
                let e = clamp_char_boundary(&self.content, start + r.end);
                s.min(e)..s.max(e)
            })
            .unwrap_or_else(|| {
                let pos = start + new_text.len();
                pos..pos
            });
        self.selection_reversed = false;
        self.reset_blink(cx);
        cx.emit(TextInputEvent::Changed(self.content.clone()));
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let last_layout = self.last_layout.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        Some(Bounds::from_corners(
            point(
                bounds.left() + last_layout.x_for_index(range.start) - self.scroll_offset,
                bounds.top(),
            ),
            point(
                bounds.left() + last_layout.x_for_index(range.end) - self.scroll_offset,
                bounds.bottom(),
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        pt: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&pt)?;
        let last_layout = self.last_layout.as_ref()?;
        let utf8_index = last_layout.index_for_x(pt.x - line_point.x + self.scroll_offset)?;
        Some(self.offset_to_utf16(utf8_index))
    }
}

struct TextElement {
    input: Entity<TextInput>,
}

struct PrepaintState {
    line: Option<ShapedLine>,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
    scroll_offset: Pixels,
    is_masked_view: bool,
}

impl IntoElement for TextElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let focused = input.focus_handle.is_focused(window);
        let window_active = window.is_window_active();
        let selected_range = input.clamped_selected_range();
        let cursor_idx = input.cursor_offset();
        let style = window.text_style();

        let is_masked_view = input.masked && !focused && !input.content.is_empty();
        let (display_text, text_color): (SharedString, _) = if input.content.is_empty() {
            (input.placeholder.clone(), theme::text_muted())
        } else if is_masked_view {
            (
                "*".repeat(input.content.chars().count().min(16)).into(),
                theme::text_primary(),
            )
        } else {
            (input.content.clone().into(), theme::text_primary())
        };

        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = if !is_masked_view
            && let Some(marked) = input.marked_range.as_ref()
            && !input.content.is_empty()
        {
            let m_start = marked.start.min(display_text.len());
            let m_end = marked.end.min(display_text.len()).max(m_start);
            vec![
                TextRun {
                    len: m_start,
                    ..run.clone()
                },
                TextRun {
                    len: m_end - m_start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun {
                    len: display_text.len() - m_end,
                    ..run
                },
            ]
            .into_iter()
            .filter(|r| r.len > 0)
            .collect()
        } else {
            vec![run]
        };

        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);

        let mut scroll_offset = if focused {
            input.scroll_offset
        } else {
            px(0.0)
        };
        let caret_x = if input.content.is_empty() {
            px(0.0)
        } else {
            line.x_for_index(cursor_idx)
        };
        let visible_w = bounds.size.width;
        if focused && visible_w > px(4.0) {
            let caret_pad = px(2.0);
            if caret_x - scroll_offset > visible_w - caret_pad {
                scroll_offset = caret_x - visible_w + caret_pad;
            } else if caret_x < scroll_offset {
                scroll_offset = caret_x;
            }
            let max_scroll = (line.width - visible_w + caret_pad).max(px(0.0));
            scroll_offset = scroll_offset.clamp(px(0.0), max_scroll);
        } else {
            scroll_offset = px(0.0);
        }

        let (selection, cursor) = if !focused {
            (None, None)
        } else if !selected_range.is_empty() && !input.content.is_empty() {
            let sel_start_x = line.x_for_index(selected_range.start) - scroll_offset;
            let sel_end_x = line.x_for_index(selected_range.end) - scroll_offset;
            (
                Some(fill(
                    Bounds::from_corners(
                        point(bounds.left() + sel_start_x, bounds.top()),
                        point(bounds.left() + sel_end_x, bounds.bottom()),
                    ),
                    theme::accent().opacity(0.28),
                )),
                None,
            )
        } else if window_active && input.blink_visible {
            (
                None,
                Some(fill(
                    Bounds::new(
                        point(bounds.left() + caret_x - scroll_offset, bounds.top() + px(1.0)),
                        size(px(1.5), (bounds.bottom() - bounds.top() - px(2.0)).max(px(2.0))),
                    ),
                    theme::accent(),
                )),
            )
        } else {
            (None, None)
        };

        PrepaintState {
            line: Some(line),
            cursor,
            selection,
            scroll_offset,
            is_masked_view,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (focus_handle, is_selecting) = {
            let input = self.input.read(cx);
            (input.focus_handle.clone(), input.is_selecting)
        };
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );

        if is_selecting {
            let input_move = self.input.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
                if phase == DispatchPhase::Bubble {
                    input_move.update(cx, |input, cx| {
                        if input.is_selecting {
                            if event.pressed_button != Some(MouseButton::Left) {
                                input.is_selecting = false;
                                return;
                            }
                            input.select_to(input.index_for_mouse_position(event.position), cx);
                        }
                    });
                }
            });

            let input_up = self.input.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
                if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                    input_up.update(cx, |input, _cx| {
                        input.is_selecting = false;
                    });
                }
            });
        }

        if let Some(selection) = prepaint.selection.take() {
            window.paint_quad(selection);
        }

        let line = prepaint.line.take().unwrap();
        let origin = point(bounds.left() - prepaint.scroll_offset, bounds.top());
        let _ = line.paint(origin, window.line_height(), window, cx);

        if let Some(cursor) = prepaint.cursor.take() {
            window.paint_quad(cursor);
        }

        let scroll_offset = prepaint.scroll_offset;
        let is_masked_view = prepaint.is_masked_view;
        self.input.update(cx, |input, _cx| {
            input.scroll_offset = scroll_offset;
            input.last_bounds = Some(bounds);
            if !is_masked_view {
                input.last_layout = Some(line);
            } else {
                input.last_layout = None;
            }
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .key_context("TextInput")
            .track_focus(&self.focus_handle)
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::clear_all))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::select_home))
            .on_action(cx.listener(Self::select_end))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::blur_action))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .text_size(px(12.5))
            .line_height(px(18.0))
            .child(TextElement { input: cx.entity() })
    }
}

fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}
