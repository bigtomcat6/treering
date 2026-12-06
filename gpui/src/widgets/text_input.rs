//! Shared single-line and multi-line text input.
//!
//! GPUI exposes platform text input through `EntityInputHandler`; this module
//! owns the field entity, selection, cursor and IME marked range. It also backs
//! [`crate::widgets::SecretInput`]: masked content keeps the same editing model
//! but paints bullets, never renders the cleartext, and zeroes its byte buffer
//! when the value is taken or the widget is dropped.
//!
//! The actions feature keeps its existing behavior through a local import
//! alias; the widget itself is public so future panels can reuse it.

use std::ops::Range;
use std::sync::atomic::{Ordering, compiler_fence};

use gpui::{
    App, Bounds, Context, ElementId, ElementInputHandler, Entity, EntityInputHandler, FocusHandle,
    Focusable, GlobalElementId, IntoElement, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PaintQuad, Pixels, Point, SharedString, Style, TextRun, UTF16Selection, Window,
    div, fill, point, prelude::*, px, relative, rgb, rgba, size,
};

const BULLET: &str = "•";
const BULLET_LEN: usize = 3;

pub struct TextInput {
    focus_handle: FocusHandle,
    content: Vec<u8>,
    /// Number of Unicode scalar values in `content`, cached so masked paint
    /// never has to walk (or copy) the cleartext to size the bullet run.
    char_count: usize,
    placeholder: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_lines: Vec<gpui::ShapedLine>,
    last_line_starts: Vec<usize>,
    last_line_height: Pixels,
    last_bounds: Option<Bounds<Pixels>>,
    is_selecting: bool,
    multiline: bool,
    masked: bool,
    selector: &'static str,
    zeroized_capacity: usize,
}

impl TextInput {
    pub fn new(
        initial: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(
            initial,
            placeholder,
            "treering-action-text",
            false,
            false,
            cx,
        )
    }

    pub fn with_selector(
        initial: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        selector: &'static str,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(initial, placeholder, selector, false, false, cx)
    }

    pub fn new_multiline(
        initial: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        selector: &'static str,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(initial, placeholder, selector, true, false, cx)
    }

    pub fn new_secret(
        initial: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        selector: &'static str,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(initial, placeholder, selector, false, true, cx)
    }

    fn build(
        initial: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        selector: &'static str,
        multiline: bool,
        masked: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let content = initial.into().to_string().into_bytes();
        let end = content.len();
        let char_count = std::str::from_utf8(&content)
            .expect("initial text input content is valid UTF-8")
            .chars()
            .count();
        Self {
            focus_handle: cx.focus_handle(),
            content,
            char_count,
            placeholder: placeholder.into(),
            selected_range: end..end,
            selection_reversed: false,
            marked_range: None,
            last_lines: Vec::new(),
            last_line_starts: vec![0],
            last_line_height: px(20.0),
            last_bounds: None,
            is_selecting: false,
            multiline,
            masked,
            selector,
            zeroized_capacity: 0,
        }
    }

    fn text(&self) -> &str {
        std::str::from_utf8(&self.content).expect("text input content is always valid UTF-8")
    }

    /// Copy a plain field's value. Masked fields return an empty string;
    /// [`Self::take_secret`] is the only way to extract their cleartext.
    pub fn value(&self) -> String {
        if self.masked {
            String::new()
        } else {
            self.text().to_string()
        }
    }

    pub fn set_value(&mut self, value: impl AsRef<str>, cx: &mut Context<Self>) {
        self.zeroize_content();
        let value = value.as_ref();
        self.content = value.as_bytes().to_vec();
        self.char_count = value.chars().count();
        let end = self.content.len();
        self.selected_range = end..end;
        self.selection_reversed = false;
        self.marked_range = None;
        self.zeroized_capacity = 0;
        cx.notify();
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn is_masked(&self) -> bool {
        self.masked
    }

    /// What the field paints. Masked non-empty values become bullets; the
    /// cleartext never leaves the buffer through this method.
    pub fn display_text(&self) -> String {
        if self.content.is_empty() {
            self.placeholder.to_string()
        } else if self.masked {
            BULLET.repeat(self.char_count)
        } else {
            self.text().to_string()
        }
    }

    /// Take a secret value and zero the backing allocation. Only the returned
    /// `String` intentionally contains the cleartext.
    pub fn take_secret(&mut self, cx: &mut Context<Self>) -> String {
        let value = self.text().to_string();
        self.zeroize_content();
        self.char_count = 0;
        self.selected_range = 0..0;
        self.selection_reversed = false;
        self.marked_range = None;
        self.last_lines.clear();
        self.last_line_starts = vec![0];
        cx.notify();
        value
    }

    /// True when the widget currently holds no cleartext and every byte of the
    /// allocation it last zeroed is zero. Used by the shared-widget tests.
    pub fn buffer_is_zeroed(&self) -> bool {
        if !self.content.is_empty() {
            return false;
        }
        if self.zeroized_capacity == 0 {
            return true;
        }
        // `zeroize_content` wrote zeros across the whole capacity, so reading
        // those initialized bytes is well-defined even though the length is 0.
        unsafe { (0..self.zeroized_capacity).all(|index| *self.content.as_ptr().add(index) == 0) }
    }

    fn zeroize_content(&mut self) {
        let capacity = self.content.capacity();
        if capacity > 0 {
            // Overwrite the whole allocation, not just the live bytes. Volatile
            // writes and a compiler fence keep the erase from being optimized
            // away as a dead store when the buffer is dropped immediately
            // afterwards.
            unsafe {
                let bytes = self.content.as_mut_ptr();
                for index in 0..capacity {
                    std::ptr::write_volatile(bytes.add(index), 0u8);
                }
            }
            compiler_fence(Ordering::SeqCst);
            self.zeroized_capacity = capacity;
        }
        self.content.clear();
    }

    fn line_starts(content: &str) -> Vec<usize> {
        let mut starts = vec![0];
        for (index, byte) in content.bytes().enumerate() {
            if byte == b'\n' {
                starts.push(index + 1);
            }
        }
        starts
    }

    fn line_for_offset(starts: &[usize], offset: usize) -> usize {
        starts
            .partition_point(|start| *start <= offset)
            .saturating_sub(1)
    }

    fn line_bounds(&self, index: usize) -> Option<(usize, usize)> {
        let start = *self.last_line_starts.get(index)?;
        let end = self
            .last_line_starts
            .get(index + 1)
            .map(|next| next.saturating_sub(1))
            .or_else(|| self.last_lines.get(index).map(|line| start + line.len()))?;
        Some((start, end))
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        cx.notify();
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        cx.notify();
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.text()[..offset]
            .char_indices()
            .next_back()
            .map(|(index, _)| index)
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.text()[offset..]
            .chars()
            .next()
            .map(|character| offset + character.len_utf8())
            .unwrap_or(self.content.len())
    }

    fn backspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let start = self.previous_boundary(self.cursor_offset());
            self.select_to(start, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let end = self.next_boundary(self.selected_range.end);
            self.select_to(end, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn on_key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event.keystroke.key.as_str() {
            "backspace" => {
                self.backspace(window, cx);
                cx.stop_propagation();
            }
            "delete" => {
                self.delete(window, cx);
                cx.stop_propagation();
            }
            "left" => {
                if event.keystroke.modifiers.shift {
                    let offset = self.previous_boundary(self.cursor_offset());
                    self.select_to(offset, cx);
                } else if self.selected_range.is_empty() {
                    let offset = self.previous_boundary(self.cursor_offset());
                    self.move_to(offset, cx);
                } else {
                    self.move_to(self.selected_range.start, cx);
                }
                cx.stop_propagation();
            }
            "right" => {
                if event.keystroke.modifiers.shift {
                    let offset = self.next_boundary(self.cursor_offset());
                    self.select_to(offset, cx);
                } else if self.selected_range.is_empty() {
                    let offset = self.next_boundary(self.selected_range.end);
                    self.move_to(offset, cx);
                } else {
                    self.move_to(self.selected_range.end, cx);
                }
                cx.stop_propagation();
            }
            "home" => {
                if event.keystroke.modifiers.shift {
                    self.select_to(0, cx);
                } else {
                    self.move_to(0, cx);
                }
                cx.stop_propagation();
            }
            "end" => {
                if event.keystroke.modifiers.shift {
                    self.select_to(self.content.len(), cx);
                } else {
                    self.move_to(self.content.len(), cx);
                }
                cx.stop_propagation();
            }
            "enter" if self.multiline => {
                self.replace_text_in_range(None, "\n", window, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle);
        self.is_selecting = true;
        let offset = self.index_for_mouse_position(event.position);
        if event.modifiers.shift {
            self.select_to(offset, cx);
        } else {
            self.move_to(offset, cx);
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting {
            let offset = self.index_for_mouse_position(event.position);
            self.select_to(offset, cx);
        }
    }

    fn display_offset(&self, content_offset: usize) -> usize {
        if self.masked {
            let text = self.text();
            let mut clamped = content_offset.min(text.len());
            // A selection produced by an older/buggy IME conversion must never
            // make masked rendering slice through a multi-byte scalar.
            while !text.is_char_boundary(clamped) {
                clamped -= 1;
            }
            text[..clamped].chars().count() * BULLET_LEN
        } else {
            content_offset
        }
    }

    fn content_offset(&self, display_offset: usize) -> usize {
        if !self.masked {
            return display_offset.min(self.content.len());
        }
        let characters = display_offset / BULLET_LEN;
        self.text()
            .char_indices()
            .nth(characters)
            .map(|(index, _)| index)
            .unwrap_or(self.content.len())
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() || self.last_lines.is_empty() {
            return 0;
        }
        let Some(bounds) = self.last_bounds.as_ref() else {
            return 0;
        };
        if position.y < bounds.top() {
            return *self.last_line_starts.first().unwrap_or(&0);
        }
        if position.y > bounds.bottom() {
            return self.content.len();
        }
        let line_height = f32::from(self.last_line_height).max(1.0);
        let y = f32::from(position.y - bounds.top()).max(0.0);
        let index = ((y / line_height) as usize).min(self.last_lines.len().saturating_sub(1));
        let start = self.last_line_starts.get(index).copied().unwrap_or(0);
        let (_, end) = self.line_bounds(index).unwrap_or((start, start));
        // `last_line_starts`, `line_bounds` and the shaped line are all in
        // display (masked bullet) bytes. Clamp there before mapping back to a
        // cleartext byte offset, so a click past the last bullet reaches the
        // end of the value instead of landing in the middle of it.
        let display_index = start
            + self.last_lines[index]
                .closest_index_for_x(position.x - bounds.left())
                .min(end.saturating_sub(start));
        self.content_offset(display_index)
    }

    /// Convert a UTF-16 offset inside `text` to a UTF-8 byte offset. An offset
    /// that falls inside a surrogate pair advances to the end of that char so
    /// the result is always a valid UTF-8 boundary.
    fn utf16_offset_to_utf8(text: &str, offset_utf16: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for character in text.chars() {
            if utf16_count >= offset_utf16 {
                break;
            }
            utf16_count += character.len_utf16();
            utf8_offset += character.len_utf8();
        }
        utf8_offset
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        Self::utf16_offset_to_utf8(self.text(), offset)
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for character in self.text().chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += character.len_utf8();
            utf16_offset += character.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range.start)..self.offset_from_utf16(range.end)
    }

    fn replace_content(&mut self, range: Range<usize>, new_text: &str) {
        let mut next =
            Vec::with_capacity(self.content.len() - (range.end - range.start) + new_text.len());
        next.extend_from_slice(&self.content[..range.start]);
        next.extend_from_slice(new_text.as_bytes());
        next.extend_from_slice(&self.content[range.end..]);
        self.zeroize_content();
        self.content = next;
        self.char_count = self.text().chars().count();
        self.zeroized_capacity = 0;
    }
}

impl Drop for TextInput {
    fn drop(&mut self) {
        self.zeroize_content();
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
        if self.masked {
            // The platform may ask for surrounding text to drive IME context
            // and candidate placement. Answer with one bullet per UTF-16 unit
            // so the redacted string has exactly the length `actual_range`
            // describes; the cleartext never leaves this entity.
            let units = self.text()[range].encode_utf16().count();
            Some(BULLET.repeat(units))
        } else {
            Some(self.text()[range].to_string())
        }
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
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
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range| self.range_from_utf16(range))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        self.replace_content(range.clone(), new_text);
        let cursor = range.start + new_text.len();
        self.selected_range = cursor..cursor;
        self.marked_range.take();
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
            .map(|range| self.range_from_utf16(range))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        self.replace_content(range.clone(), new_text);
        self.marked_range = if new_text.is_empty() {
            None
        } else {
            Some(range.start..range.start + new_text.len())
        };
        // `new_selected_range_utf16` is relative to `new_text`, not to the
        // whole document. Convert it against the committed replacement (which
        // may itself follow a non-ASCII prefix) before offsetting it into the
        // buffer, so Japanese composition keeps valid UTF-8 boundaries.
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|selected| {
                let start = range.start + Self::utf16_offset_to_utf8(new_text, selected.start);
                let end = range.start + Self::utf16_offset_to_utf8(new_text, selected.end);
                start..end.max(start)
            })
            .unwrap_or_else(|| {
                let cursor = range.start + new_text.len();
                cursor..cursor
            });
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        // `last_line_starts`, `last_lines` and the shaped text are all in
        // display bytes, so resolve the line through the display (bullet)
        // offset for masked fields too.
        let start_display_offset = self.display_offset(range.start);
        let line_index = Self::line_for_offset(&self.last_line_starts, start_display_offset);
        let line = self.last_lines.get(line_index)?;
        let (start, _) = self.line_bounds(line_index)?;
        let start_display = start_display_offset.saturating_sub(start);
        let end_display = self.display_offset(range.end).saturating_sub(start);
        let line_height = px(20.0);
        let top = bounds.top() + line_height * line_index as f32;
        Some(Bounds::from_corners(
            point(bounds.left() + line.x_for_index(start_display), top),
            point(
                bounds.left() + line.x_for_index(end_display.min(line.len())),
                top + line_height,
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        position: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let bounds = *self.last_bounds.as_ref()?;
        if self.last_lines.is_empty() {
            return None;
        }
        let line_height = f32::from(self.last_line_height).max(1.0);
        let y = f32::from(position.y - bounds.top()).max(0.0);
        let index = ((y / line_height) as usize).min(self.last_lines.len().saturating_sub(1));
        let start = *self.last_line_starts.get(index)?;
        let display_index = self
            .last_lines
            .get(index)?
            .index_for_x(position.x - bounds.left())?;
        let content_index = self.content_offset(start + display_index);
        Some(self.offset_to_utf16(content_index))
    }
}

struct TextInputElement {
    input: Entity<TextInput>,
}

struct TextInputPrepaint {
    lines: Vec<gpui::ShapedLine>,
    line_starts: Vec<usize>,
    cursor: Option<PaintQuad>,
    selection: Vec<PaintQuad>,
}

impl IntoElement for TextInputElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl gpui::Element for TextInputElement {
    type RequestLayoutState = ();
    type PrepaintState = TextInputPrepaint;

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
        let multiline = self.input.read(cx).multiline;
        style.size.height = if multiline {
            (window.line_height() * 5.0).into()
        } else {
            window.line_height().into()
        };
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
        let selected_range = input.selected_range.clone();
        let cursor = input.cursor_offset();
        let style = window.text_style();
        let empty = input.content.is_empty();
        // Render bullets for masked values without copying the cleartext. The
        // IME-facing range handlers stay in document coordinates and the paint
        // path below never allocates from `content`.
        let masked = input.masked;
        let char_count = input.char_count;
        let (display_text, text_color) = if empty {
            (
                input.placeholder.to_string(),
                gpui::hsla(0.0, 0.0, 0.58, 1.0),
            )
        } else if masked {
            (BULLET.repeat(char_count), style.color)
        } else {
            (input.text().to_string(), style.color)
        };
        let line_starts = TextInput::line_starts(&display_text);
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = window.line_height();
        let selection_start = input.display_offset(selected_range.start);
        let selection_end = input.display_offset(selected_range.end);
        let cursor_display = input.display_offset(cursor);
        let mut lines = Vec::with_capacity(line_starts.len());
        let mut cursor_quad = None;
        let mut selection = Vec::new();
        for (index, start) in line_starts.iter().copied().enumerate() {
            let end = line_starts
                .get(index + 1)
                .map(|next| next.saturating_sub(1))
                .unwrap_or(display_text.len());
            let text: SharedString = display_text[start..end].to_string().into();
            let run = TextRun {
                len: text.len(),
                font: style.font(),
                color: text_color,
                background_color: None,
                underline: (!input.masked)
                    .then(|| input.marked_range.as_ref())
                    .flatten()
                    .and_then(|marked| {
                        if marked.start >= start && marked.end <= end {
                            Some(gpui::UnderlineStyle {
                                color: Some(text_color),
                                thickness: px(1.0),
                                wavy: false,
                            })
                        } else {
                            None
                        }
                    }),
                strikethrough: None,
            };
            let line = window
                .text_system()
                .shape_line(text, font_size, &[run], None);
            let top = bounds.top() + line_height * index as f32;
            if selected_range.is_empty() {
                if index == TextInput::line_for_offset(&line_starts, cursor_display) {
                    let x = bounds.left()
                        + line.x_for_index(cursor_display.saturating_sub(start).min(line.len()));
                    cursor_quad = Some(fill(
                        Bounds::new(point(x, top), size(px(1.0), line_height)),
                        rgb(0x9bb7ff),
                    ));
                }
            } else {
                let from = selection_start.max(start);
                let to = selection_end.min(end);
                if from < to {
                    selection.push(fill(
                        Bounds::from_corners(
                            point(bounds.left() + line.x_for_index(from - start), top),
                            point(
                                bounds.left() + line.x_for_index(to - start),
                                top + line_height,
                            ),
                        ),
                        rgba(0x3b4d6eaa),
                    ));
                }
            }
            lines.push(line);
        }
        TextInputPrepaint {
            lines,
            line_starts,
            cursor: cursor_quad,
            selection,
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
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        for selection in prepaint.selection.drain(..) {
            window.paint_quad(selection);
        }
        let line_height = window.line_height();
        let lines = std::mem::take(&mut prepaint.lines);
        for (index, line) in lines.iter().enumerate() {
            let origin = point(bounds.left(), bounds.top() + line_height * index as f32);
            let _ = line.paint(origin, line_height, window, cx);
        }
        if focus_handle.is_focused(window) {
            if let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        }
        self.input.update(cx, |input, _cx| {
            input.last_lines = lines;
            input.last_line_starts = std::mem::take(&mut prepaint.line_starts);
            input.last_line_height = line_height;
            input.last_bounds = Some(bounds);
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let selector = self.selector;
        let height = if self.multiline { 112.0 } else { 28.0 };
        div()
            .flex()
            .debug_selector(move || selector.to_string())
            .key_context("TextField")
            .track_focus(&self.focus_handle)
            .cursor_text()
            .w_full()
            .overflow_hidden()
            .h(px(height))
            .px_2()
            .py_1()
            .bg(rgb(0x24282e))
            .border_1()
            .border_color(rgb(0x3b414a))
            .rounded_md()
            .text_size(px(13.0))
            .line_height(px(20.0))
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .child(TextInputElement { input: cx.entity() })
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn masked_display_offset_clamps_inside_multibyte_character(cx: &mut gpui::TestAppContext) {
        let input = cx.new(|cx| TextInput::new_secret("a日🔑", "Secret", "test-masked-offset", cx));
        cx.read(|cx| {
            let input = input.read(cx);
            assert_eq!(input.display_offset(2), 3);
            assert_eq!(input.display_offset(7), 6);
            assert_eq!(input.display_offset(usize::MAX), 9);
        });
    }
}
