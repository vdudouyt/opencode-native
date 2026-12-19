//! Self-drawn, virtualized conversation widget.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use rsfusion::canvas::{Canvas, SelfDrawn};
use rsfusion::core::{EventCallback, Widget};
use rsfusion::input::KeyEvent;
use rsfusion::shortcut::Key;

use crate::layout::{
    ControlKind, Decor, LayoutOptions, MessageLayout, Rect, SelPos, SelectionPoint, layout_message,
    line_char_offset_at_x, line_x_for_char, normalize_selection, selected_range_on_line,
};
use crate::paint::{
    fill_rect, fill_round_rect, paint_dot, paint_image, paint_line, paint_panel, stroke_round_rect,
};
use crate::state::{DocRef, WidgetAction};
use crate::text::{CanvasMeasurer, FontSet, FontStyle, StyledText, TextMetrics, wrap_styled};
use crate::theme::{Palette, PaletteRole};

const DOC_TOP_PAD: i32 = 14;
const MESSAGE_GAP: i32 = 14;
const SCROLLBAR_W: i32 = 10;
/// Visible scrollbar thumb width; the 10px track around it remains an
/// invisible, generous drag/hover target.
const SCROLLBAR_VISUAL_W: i32 = 4;
/// Thumb sits just inside the card's right edge so card fills cover it and it
/// only peeks through the transcript's gaps like the redesign mock.
const SCROLLBAR_CARD_INSET: i32 = 10;
const WHEEL_STEP: i32 = 64;
const TOAST_DURATION: Duration = Duration::from_millis(1800);
const MAX_ERROR_BODY_CHARS: usize = 1200;

#[derive(Clone, Debug, Default)]
pub enum ConversationViewState {
    #[default]
    Loading,
    LoadingLabel {
        label: String,
    },
    Empty {
        message: String,
    },
    Error {
        message: String,
    },
    Ready,
}

/// Shared state between the view controller and the self-drawn widget.
/// Widget-local UI state (scroll, folds, selection) stays inside the widget.
pub struct ConversationBridge {
    pub doc: Option<DocRef>,
    pub session_id: String,
    pub view: ConversationViewState,
    pub palette: Palette,
    pub theme: rsfusion::theme::Theme,
    pub status: String,
    /// App-level request (native "Jump to latest" button) consumed on next draw.
    pub jump_to_latest: bool,
}

impl Default for ConversationBridge {
    fn default() -> Self {
        Self {
            doc: None,
            session_id: String::new(),
            view: ConversationViewState::Loading,
            palette: Palette::default(),
            theme: rsfusion::theme::Theme::light(),
            status: String::new(),
            jump_to_latest: false,
        }
    }
}

struct CachedMessage {
    version: u64,
    width: i32,
    layout: Rc<MessageLayout>,
}

struct PositionedMessage {
    id: String,
    index: usize,
    top: i32,
    height: i32,
    layout: Rc<MessageLayout>,
}

#[derive(Clone, Debug)]
struct Selection {
    anchor: SelectionPoint,
    cursor: SelectionPoint,
}

#[derive(Clone, Debug)]
struct Toast {
    text: String,
    until: Instant,
}

enum Pick {
    Control { msg_id: String, kind: ControlKind },
    Selectable(SelectionPoint),
    None,
}

/// The native self-drawn conversation viewport.
#[derive(Widget)]
#[widget(draw)]
pub struct ConversationWidget {
    #[prop(state)]
    document: Rc<RefCell<ConversationBridge>>,
    #[event]
    onaction: EventCallback<WidgetAction>,

    // Cached layout state (message-local layouts reused across frames).
    current_doc: Option<DocRef>,
    session_id: String,
    cache: HashMap<String, CachedMessage>,
    cache_width: i32,
    cache_doc_rev: u64,
    cache_local_rev: u64,
    cache_fonts: Option<FontSet>,
    local_rev: u64,
    messages: Vec<PositionedMessage>,
    order: HashMap<String, usize>,
    content_height: i32,

    // Scroll/session/viewport state.
    viewport_w: i32,
    viewport_h: i32,
    scroll_y: i32,
    follow_bottom: bool,
    scrollbar_drag: Option<i32>,
    hover_control: Option<(String, usize)>,
    hover_scrollbar: bool,
    scrollbar_track: Rect,
    scrollbar_thumb: Rect,
    reported_follow_bottom: bool,

    // Fold/selection/clipboard UI state.
    expanded: HashSet<String>,
    selection: Option<Selection>,
    selecting: bool,
    toast: Option<Toast>,
    reload_rect: Rect,
}

impl Default for ConversationWidget {
    fn default() -> Self {
        Self {
            document: Rc::new(RefCell::new(ConversationBridge::default())),
            onaction: EventCallback::default(),
            current_doc: None,
            session_id: String::new(),
            cache: HashMap::new(),
            cache_width: -1,
            cache_doc_rev: u64::MAX,
            cache_local_rev: u64::MAX,
            cache_fonts: None,
            local_rev: 0,
            messages: Vec::new(),
            order: HashMap::new(),
            content_height: 0,
            viewport_w: 0,
            viewport_h: 0,
            scroll_y: 0,
            follow_bottom: true,
            scrollbar_drag: None,
            hover_control: None,
            hover_scrollbar: false,
            scrollbar_track: Rect::default(),
            scrollbar_thumb: Rect::default(),
            reported_follow_bottom: true,
            expanded: HashSet::new(),
            selection: None,
            selecting: false,
            toast: None,
            reload_rect: Rect::default(),
        }
    }
}

impl ConversationWidget {
    pub fn new(document: Rc<RefCell<ConversationBridge>>) -> Self {
        Self {
            document,
            ..Self::default()
        }
    }

    fn max_scroll(&self) -> i32 {
        self.content_height.saturating_sub(self.viewport_h).max(0)
    }

    fn report_follow_state(&mut self) {
        if self.reported_follow_bottom == self.follow_bottom {
            return;
        }
        self.reported_follow_bottom = self.follow_bottom;
        self.onaction.emit(WidgetAction::FollowBottomChanged {
            follow_bottom: self.follow_bottom,
        });
    }

    fn set_toast(&mut self, text: impl Into<String>) {
        self.toast = Some(Toast {
            text: text.into(),
            until: Instant::now() + TOAST_DURATION,
        });
    }

    fn clear_layout(&mut self) {
        self.current_doc = None;
        self.cache.clear();
        self.messages.clear();
        self.order.clear();
        self.content_height = 0;
        self.cache_width = -1;
        self.cache_doc_rev = u64::MAX;
        self.cache_local_rev = u64::MAX;
        self.cache_fonts = None;
        self.hover_control = None;
        self.selection = None;
        self.selecting = false;
    }

    fn sync_layout_with(
        &mut self,
        bridge: &ConversationBridge,
        metrics: &mut dyn TextMetrics,
        width: i32,
    ) {
        let Some(doc_rc) = bridge.doc.as_ref() else {
            self.clear_layout();
            return;
        };
        let width = width.max(1);
        let doc = doc_rc.borrow();
        let doc_changed = self
            .current_doc
            .as_ref()
            .is_none_or(|prev| !Rc::ptr_eq(prev, doc_rc));
        if doc_changed {
            self.current_doc = Some(Rc::clone(doc_rc));
            self.session_id = bridge.session_id.clone();
            self.cache.clear();
            self.expanded.clear();
            self.selection = None;
            self.selecting = false;
            self.scrollbar_drag = None;
            self.hover_control = None;
            self.hover_scrollbar = false;
            self.toast = None;
            self.scroll_y = 0;
            self.follow_bottom = true;
            self.cache_width = -1;
            self.cache_doc_rev = u64::MAX;
            self.cache_local_rev = u64::MAX;
            self.cache_fonts = None;
        }
        let fonts = FontSet::from_theme(&bridge.theme);
        let doc_rev_changed = self.cache_doc_rev != doc.revision;
        let local_changed = self.cache_local_rev != self.local_rev;
        let width_changed = self.cache_width != width;
        let fonts_changed = self.cache_fonts.as_ref() != Some(&fonts);
        if !doc_changed && !doc_rev_changed && !local_changed && !width_changed && !fonts_changed {
            return;
        }
        // Any document/layout revision invalidates the old text selection so a
        // later Ctrl+C can never copy stale line ranges.
        if doc_rev_changed || local_changed || width_changed || fonts_changed {
            self.selection = None;
            self.selecting = false;
            self.scrollbar_drag = None;
        }
        if fonts_changed || width_changed {
            self.cache.clear();
        }

        let mut y = DOC_TOP_PAD;
        let mut positioned: Vec<PositionedMessage> = Vec::with_capacity(doc.messages().len());
        let mut order: HashMap<String, usize> = HashMap::with_capacity(doc.messages().len());
        let mut seen: HashSet<String> = HashSet::with_capacity(doc.messages().len());

        for (idx, msg) in doc.messages().iter().enumerate() {
            let raw_id = msg.id();
            let id = if raw_id.is_empty() {
                format!("__anon_{idx}")
            } else if seen.contains(raw_id) {
                format!("{raw_id}#{idx}")
            } else {
                raw_id.to_string()
            };
            seen.insert(id.clone());
            let version = doc.message_version(raw_id, idx);
            let cached = self
                .cache
                .get(&id)
                .filter(|c| c.version == version && c.width == width)
                .map(|c| Rc::clone(&c.layout));
            let layout = match cached {
                Some(layout) => layout,
                None => {
                    let layout = Rc::new(layout_message(
                        msg,
                        &LayoutOptions {
                            width,
                            expanded: &self.expanded,
                            attachments: Some(doc.attachments()),
                        },
                        metrics,
                    ));
                    self.cache.insert(
                        id.clone(),
                        CachedMessage {
                            version,
                            width,
                            layout: Rc::clone(&layout),
                        },
                    );
                    layout
                }
            };
            if layout.height <= 0 {
                continue;
            }
            let pos_idx = positioned.len();
            let height = layout.height;
            order.insert(id.clone(), pos_idx);
            positioned.push(PositionedMessage {
                id,
                index: pos_idx,
                top: y,
                height,
                layout,
            });
            y = y.saturating_add(height).saturating_add(MESSAGE_GAP);
        }
        self.cache.retain(|id, _| seen.contains(id));
        self.content_height = if positioned.is_empty() {
            0
        } else {
            y.min(i32::MAX - MESSAGE_GAP)
        };
        self.messages = positioned;
        self.order = order;
        self.cache_width = width;
        self.cache_doc_rev = doc.revision;
        self.cache_local_rev = self.local_rev;
        self.cache_fonts = Some(fonts);
        self.hover_control = None;
    }

    fn scroll_geometry(&self) -> Option<(Rect, Rect, i32)> {
        if self.viewport_h <= 0 || self.viewport_w <= 0 {
            return None;
        }
        let max_scroll = self.max_scroll();
        if max_scroll <= 0 || self.content_height <= self.viewport_h {
            return None;
        }
        let avail_h = self.viewport_h.max(1);
        if avail_h < 16 {
            return None;
        }
        let track_y = 4.min(avail_h / 4);
        let track_h = avail_h.saturating_sub(track_y * 2);
        if track_h < 8 {
            return None;
        }
        let track_w = SCROLLBAR_W.min(self.viewport_w.max(1));
        let visual_w = SCROLLBAR_VISUAL_W.min(self.viewport_w.max(1));
        let card_right = (self.viewport_w - crate::layout::CARD_MARGIN).max(0);
        let visual_x = (card_right - SCROLLBAR_CARD_INSET)
            .clamp(0, (self.viewport_w - visual_w).max(0));
        let visual_center = visual_x + visual_w / 2;
        let track_x = (visual_center - track_w / 2)
            .clamp(0, (self.viewport_w - track_w).max(0));
        let track = Rect::new(track_x, track_y, track_w, track_h);
        let content = self.content_height.max(1) as i64;
        let viewport = self.viewport_h.max(1) as i64;
        let track_i = track.height as i64;
        let min_thumb = 28i64.min(track_i).max(1);
        let thumb_h =
            ((track_i.saturating_mul(viewport)) / content).clamp(min_thumb, track_i) as i32;
        let thumb_h = thumb_h.clamp(1, track.height);
        let thumb_y = if track.height > thumb_h && max_scroll > 0 {
            let travel = (track.height - thumb_h) as i64;
            let frac = self.scroll_y.clamp(0, max_scroll) as i64;
            track.y + ((frac.saturating_mul(travel)) / max_scroll as i64) as i32
        } else {
            track.y
        };
        let max_y = track.bottom().saturating_sub(thumb_h).max(track.y);
        let thumb_y = thumb_y.clamp(track.y, max_y);
        Some((
            track,
            Rect::new(track.x, thumb_y, track.width, thumb_h),
            max_scroll,
        ))
    }

    /// Slim visual thumb rect aligned with the larger invisible hit track.
    fn scrollbar_visual_rect(&self, thumb: Rect) -> Rect {
        let visual_w = SCROLLBAR_VISUAL_W.min(self.viewport_w.max(1));
        let card_right = (self.viewport_w - crate::layout::CARD_MARGIN).max(0);
        let visual_x = (card_right - SCROLLBAR_CARD_INSET)
            .clamp(0, (self.viewport_w - visual_w).max(0));
        Rect::new(visual_x, thumb.y, visual_w, thumb.height)
    }

    fn message_at_doc_y(&self, doc_y: i32) -> Option<&PositionedMessage> {
        if self.messages.is_empty() {
            return None;
        }
        let idx = self.messages.partition_point(|m| m.top <= doc_y);
        if idx == 0 {
            return None;
        }
        let msg = &self.messages[idx - 1];
        (doc_y < msg.top.saturating_add(msg.height)).then_some(msg)
    }

    fn control_at(&self, x: i32, doc_y: i32) -> Option<(String, usize)> {
        let msg = self.message_at_doc_y(doc_y)?;
        let local_y = doc_y - msg.top;
        msg.layout
            .controls
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, c)| c.rect.contains(x, local_y).then(|| (msg.id.clone(), i)))
    }

    fn control_pick_at(&self, x: i32, y: i32) -> Option<(String, ControlKind)> {
        let doc_y = y.saturating_add(self.scroll_y);
        let msg = self.message_at_doc_y(doc_y)?;
        let local_y = doc_y - msg.top;
        msg.layout
            .controls
            .iter()
            .rev()
            .find(|c| c.rect.contains(x, local_y))
            .map(|c| (msg.id.clone(), c.kind.clone()))
    }

    fn pick_at(&self, x: i32, y: i32, metrics: &mut dyn TextMetrics) -> Pick {
        let doc_y = y + self.scroll_y;
        let Some(msg) = self.message_at_doc_y(doc_y) else {
            return Pick::None;
        };
        let local_y = doc_y - msg.top;
        if let Some(ctrl) = msg
            .layout
            .controls
            .iter()
            .rev()
            .find(|c| c.rect.contains(x, local_y))
        {
            return Pick::Control {
                msg_id: msg.id.clone(),
                kind: ctrl.kind.clone(),
            };
        }
        if let Some(line) = msg.layout.hit_selectable_line(local_y)
            && let Some(sel) = line.selectable
        {
            let rel_x = x - line.x;
            let ch = line_char_offset_at_x(line, rel_x, metrics);
            return Pick::Selectable(SelectionPoint {
                msg_id: msg.id.clone(),
                block: sel.block,
                line: sel.line,
                ch,
            });
        }
        Pick::None
    }

    fn selection_point_at(
        &self,
        x: i32,
        y: i32,
        metrics: &mut dyn TextMetrics,
    ) -> Option<SelectionPoint> {
        if self.messages.is_empty() {
            return None;
        }
        let doc_y = y.saturating_add(self.scroll_y);
        // Binary-search the only message that can own this y, then inspect only
        // that message's lines (O(lines in one message), not the whole document).
        let idx = self.messages.partition_point(|m| m.top <= doc_y);
        let msg = if idx == 0 {
            &self.messages[0]
        } else if idx >= self.messages.len() {
            self.messages.last().expect("non-empty")
        } else {
            let prev = &self.messages[idx - 1];
            if doc_y < prev.top.saturating_add(prev.height) {
                prev
            } else {
                &self.messages[idx]
            }
        };
        let local_y = doc_y.saturating_sub(msg.top);
        let mut below: Option<SelectionPoint> = None;
        let mut last_end: Option<SelectionPoint> = None;
        for line in &msg.layout.lines {
            let Some(sel) = line.selectable else {
                continue;
            };
            let point = |ch: usize| SelectionPoint {
                msg_id: msg.id.clone(),
                block: sel.block,
                line: sel.line,
                ch,
            };
            if local_y >= line.y && local_y < line.y.saturating_add(line.height) {
                let rel_x = x.saturating_sub(line.x);
                let ch = line_char_offset_at_x(line, rel_x, metrics);
                return Some(point(ch.min(line.char_count())));
            }
            if local_y < line.y && below.is_none() {
                below = Some(point(0));
            }
            last_end = Some(point(line.char_count()));
        }
        below.or(last_end)
    }

    /// A selection is valid only while both endpoints still exist and their
    /// character offsets are in range for the current cached layout.
    fn validate_selection(&self) -> bool {
        let Some(selection) = &self.selection else {
            return false;
        };
        let point_valid = |point: &SelectionPoint| -> bool {
            let Some(&idx) = self.order.get(&point.msg_id) else {
                return false;
            };
            let Some(msg) = self.messages.get(idx) else {
                return false;
            };
            msg.layout.lines.iter().any(|line| {
                line.selectable
                    .is_some_and(|sel| sel.block == point.block && sel.line == point.line)
                    && point.ch <= line.char_count()
            })
        };
        point_valid(&selection.anchor) && point_valid(&selection.cursor)
    }

    fn copy_selection_text(&self) -> Option<String> {
        if !self.validate_selection() {
            return None;
        }
        let selection = self.selection.as_ref()?;
        let (start, end) = normalize_selection(&selection.anchor, &selection.cursor, &self.order)?;
        let mut out = String::new();
        let mut prev_key: Option<(usize, usize, usize)> = None;
        // Early-out for messages outside the selected document-order range.
        for msg in &self.messages {
            if msg.index < start.msg_idx || msg.index > end.msg_idx {
                continue;
            }
            for line in &msg.layout.lines {
                let Some(sel) = line.selectable else {
                    continue;
                };
                let line_pos = SelPos {
                    msg_idx: msg.index,
                    block: sel.block,
                    line: sel.line,
                    ch: 0,
                };
                let Some((a, b)) = selected_range_on_line(line_pos, line, start, end) else {
                    continue;
                };
                let piece = line.substring(a, b);
                let key = line_pos.line_key();
                if !out.is_empty() {
                    let contiguous_wrap = line.wraps_from_prev
                        && prev_key == Some((msg.index, sel.block, sel.line.saturating_sub(1)));
                    if !contiguous_wrap {
                        out.push('\n');
                    }
                }
                out.push_str(&piece);
                prev_key = Some(key);
            }
        }
        (!out.is_empty()).then_some(out)
    }

    fn clamp_scroll_and_follow(&mut self) {
        let max = self.max_scroll();
        if max <= 0 {
            // Content fits the viewport: there is nowhere to jump to, so
            // follow state is true and any detached indicator must clear.
            self.scroll_y = 0;
            self.follow_bottom = true;
        } else if self.follow_bottom {
            self.scroll_y = max;
        } else {
            self.scroll_y = self.scroll_y.clamp(0, max);
            if self.scroll_y >= max.saturating_sub(1) {
                self.follow_bottom = true;
                self.scroll_y = max;
            }
        }
        self.report_follow_state();
    }

    fn follow_full_bottom(&mut self) {
        self.follow_bottom = true;
        self.scroll_y = self.max_scroll();
    }

    fn refresh_layout_for_input(&mut self) {
        let width = self.viewport_w.max(1);
        if width <= 1 {
            return;
        }
        let bridge_rc = Rc::clone(&self.document);
        let bridge = bridge_rc.borrow();
        if matches!(bridge.view, ConversationViewState::Ready) {
            let mut metrics = CanvasMeasurer::from_theme(&bridge.theme);
            self.sync_layout_with(&bridge, &mut metrics, width);
        }
    }

    fn handle_control(&mut self, msg_id: String, kind: ControlKind) -> bool {
        match kind {
            ControlKind::Toggle { key } => {
                if !self.expanded.remove(&key) {
                    self.expanded.insert(key);
                }
                self.local_rev = self.local_rev.wrapping_add(1);
                self.cache.remove(&msg_id);
                self.selection = None;
                self.selecting = false;
                self.hover_control = None;
                self.toast = None;
                // Refresh layout immediately so height/scrollbar geometry is current.
                self.refresh_layout_for_input();
                self.clamp_scroll_and_follow();
                true
            }
            ControlKind::Copy { text, what } => {
                rsfusion::clipboard::set_text(&text);
                self.set_toast(format!("Copied {what}"));
                true
            }
            ControlKind::EditPrompt { text } => {
                self.onaction.emit(WidgetAction::EditPrompt {
                    text: text.to_string(),
                });
                self.set_toast("Loaded prompt into the composer");
                true
            }
            ControlKind::Reload => {
                self.onaction.emit(WidgetAction::Reload);
                self.set_toast("Reloading…");
                true
            }
        }
    }

    fn handle_error_reload(&mut self, x: i32, y: i32) -> bool {
        if self.reload_rect.contains(x, y) {
            self.onaction.emit(WidgetAction::Reload);
            self.set_toast("Reloading…");
            true
        } else {
            false
        }
    }

    fn scroll_by(&mut self, delta: i32) {
        let max = self.max_scroll();
        if max <= 0 {
            self.follow_bottom = true;
            self.scroll_y = 0;
            self.report_follow_state();
            return;
        }
        let next = self.scroll_y.saturating_add(delta).clamp(0, max);
        self.scroll_y = next;
        self.follow_bottom = next >= max.saturating_sub(1);
        self.report_follow_state();
    }

    fn paint_state_view(
        &mut self,
        c: &mut Canvas,
        palette: &Palette,
        view: &ConversationViewState,
        metrics: &mut CanvasMeasurer,
    ) {
        let w = self.viewport_w.max(1);
        let h = self.viewport_h.max(1);
        self.reload_rect = Rect::default();
        self.scrollbar_track = Rect::default();
        self.scrollbar_thumb = Rect::default();
        let (title, body, is_error, is_loading) = match view {
            ConversationViewState::Loading | ConversationViewState::LoadingLabel { .. } => {
                let label = match view {
                    ConversationViewState::LoadingLabel { label } => label.clone(),
                    _ => "Loading conversation…".into(),
                };
                ("OpenCode", label, false, true)
            }
            ConversationViewState::Empty { message } => (
                "No conversation yet",
                if message.trim().is_empty() {
                    "Choose a session from the sidebar or send a prompt below.".into()
                } else {
                    message.clone()
                },
                false,
                false,
            ),
            ConversationViewState::Error { message } => (
                "Can't reach the session",
                if message.trim().is_empty() {
                    "The data source returned an error.".into()
                } else {
                    message.clone()
                },
                true,
                false,
            ),
            ConversationViewState::Ready => return,
        };

        let pad = if w >= 280 { 20 } else { 6.min(w / 8) };
        let panel_w = if w > pad * 2 + 16 {
            (w - 48).clamp(180, 500).min(w - pad * 2 - 8)
        } else {
            w.saturating_sub(2).max(1)
        };
        let state_icon = if is_error {
            Some((crate::icons::Icon::AlertCircle, PaletteRole::ErrorIcon))
        } else if is_loading {
            Some((crate::icons::Icon::InfoCircle, PaletteRole::Accent))
        } else {
            None
        };
        let icon_offset = if state_icon.is_some() {
            crate::layout::ICON_STATE + 8
        } else {
            0
        };
        let inner_w = panel_w.saturating_sub(pad * 2 + icon_offset).max(1);
        let title_font = FontStyle::H3;
        let body_font = FontStyle::Body;
        let body_role = if is_error {
            PaletteRole::ErrorText
        } else {
            PaletteRole::TextMuted
        };
        // Bound huge server/error strings before wrapping and cap the visual
        // body lines to the available height so Retry always stays reachable.
        let body = cap_chars(&body, MAX_ERROR_BODY_CHARS);
        let tfm = metrics.font_metrics(title_font);
        let bfm = metrics.font_metrics(body_font);
        let max_body_lines =
            ((h.saturating_sub(110).max(1)) / bfm.height.max(1)).clamp(1, 10) as usize;
        let mut wrapped = wrap_styled(
            &[StyledText::new(body, body_font, body_role)],
            inner_w,
            metrics,
        );
        if wrapped.len() > max_body_lines {
            let hidden = wrapped.len() - max_body_lines;
            wrapped.truncate(max_body_lines);
            if let Some(last) = wrapped.last_mut() {
                let marker = format!("… {hidden} more line(s) truncated");
                if let Some(marker_line) = wrap_styled(
                    &[StyledText::new(marker, body_font, body_role)],
                    inner_w,
                    metrics,
                )
                .into_iter()
                .next()
                {
                    *last = marker_line;
                }
            }
        }
        let body_h = wrapped.len() as i32 * bfm.height;
        let button_h = 30;
        let button_zone = if is_error { button_h + 12 } else { 0 };
        let panel_h =
            (22 + tfm.height + 8 + body_h + 16 + button_zone + 18).min(h.saturating_sub(16).max(1));
        let panel_x = ((w - panel_w) / 2).clamp(0, (w - panel_w).max(0));
        let panel_y = ((h - panel_h) / 2)
            .max(8)
            .min((h - panel_h).saturating_sub(8).max(0));
        let rect = Rect::new(panel_x, panel_y, panel_w.max(1), panel_h.max(1));
        let border = if is_error {
            PaletteRole::ErrorBorder
        } else {
            PaletteRole::AssistantBorder
        };
        paint_panel(
            c,
            palette,
            rect,
            10,
            Some(if is_error {
                PaletteRole::ErrorBg
            } else {
                PaletteRole::Surface
            }),
            Some(border),
        );
        if let Some((icon, role)) = state_icon {
            let irect = Rect::new(
                panel_x + pad,
                panel_y + 18 + (tfm.height - crate::layout::ICON_STATE).max(0) / 2,
                crate::layout::ICON_STATE,
                crate::layout::ICON_STATE,
            );
            if let Some(image) =
                crate::icons::icon_image(icon, role, palette.color(role), irect.width, irect.height)
            {
                paint_image(c, &irect, &image);
            }
        }
        let title_x = panel_x + pad + icon_offset;
        let title_role = if is_error {
            PaletteRole::ErrorText
        } else {
            PaletteRole::Text
        };
        let title_spec = title_font.font_spec(metrics.fonts());
        c.set_color(palette.color(title_role));
        c.set_font_spec(&title_spec);
        c.draw_text(title_x, panel_y + 18 + tfm.ascent, title);

        let mut y = panel_y + 22 + tfm.height + 8;
        let body_spec = body_font.font_spec(metrics.fonts());
        for line in &wrapped {
            if y + bfm.height > panel_y + panel_h {
                break;
            }
            c.set_color(palette.color(body_role));
            c.set_font_spec(&body_spec);
            c.draw_text(
                panel_x + pad + icon_offset,
                y + bfm.ascent,
                &line.plain_text(),
            );
            y += bfm.height;
        }
        if is_error {
            let label = "Retry";
            let tw = metrics.width(FontStyle::SmallBold, label);
            let bw = (tw + 24).min(panel_w.saturating_sub(pad * 2).max(1));
            let bx = (panel_x + pad + icon_offset).clamp(0, (w - bw).max(0));
            let by = (panel_y + panel_h.saturating_sub(18 + button_h))
                .max(panel_y + 4)
                .min((h - button_h - 4).max(0));
            let brect = Rect::new(bx, by, bw, button_h);
            fill_round_rect(c, palette, brect, 7, PaletteRole::ControlBg);
            stroke_round_rect(c, palette, brect, 7, PaletteRole::ErrorBorder);
            let sf = metrics.font_metrics(FontStyle::SmallBold);
            c.set_color(palette.color(PaletteRole::ErrorText));
            let spec = FontStyle::SmallBold.font_spec(metrics.fonts());
            c.set_font_spec(&spec);
            c.draw_text(
                bx + 12,
                by + (button_h - sf.height.max(1)) / 2 + sf.ascent,
                label,
            );
            self.reload_rect = brect;
        }
    }

    fn paint_messages(&mut self, c: &mut Canvas, palette: &Palette, metrics: &mut CanvasMeasurer) {
        if self.messages.is_empty() {
            let w = self.viewport_w.max(1);
            let h = self.viewport_h.max(1);
            let msg = "No messages in this session yet — send a prompt below.";
            let fm = metrics.font_metrics(FontStyle::BodyItalic);
            let tw = metrics.width(FontStyle::BodyItalic, msg);
            let x = ((w - tw) / 2).max(12);
            let y = h / 2;
            c.set_color(palette.color(PaletteRole::TextMuted));
            let spec = FontStyle::BodyItalic.font_spec(metrics.fonts());
            c.set_font_spec(&spec);
            c.draw_text(x, y, msg);
            let _ = fm;
            return;
        }

        let selection = self
            .selection
            .as_ref()
            .and_then(|s| normalize_selection(&s.anchor, &s.cursor, &self.order));
        let top = self.scroll_y;
        let viewport_bottom = self.viewport_h.max(1);
        let bottom = self.scroll_y.saturating_add(viewport_bottom);
        let first = self
            .messages
            .partition_point(|m| m.top.saturating_add(m.height) < top);
        let scroll = self.scroll_y;
        let hover = self.hover_control.clone();

        for msg in self.messages.iter().skip(first) {
            if msg.top >= bottom {
                break;
            }
            let oy = msg.top - scroll;
            let layout = &msg.layout;
            let clip_top = oy.max(0);
            // Panel borders are stroked on the layout boundary (the bottom
            // edge at `oy + msg.height`), so include one extra pixel row;
            // otherwise the bottom outline of the message's last panel is
            // clipped away.
            let clip_bottom = oy
                .saturating_add(msg.height)
                .saturating_add(1)
                .min(viewport_bottom);
            if clip_bottom <= clip_top {
                continue;
            }
            c.push_clip(0, clip_top, self.viewport_w, clip_bottom - clip_top);

            // 1. Backgrounds, borders, dividers and diff fills.
            for decor in &layout.decor {
                match decor {
                    Decor::Panel {
                        rect,
                        radius,
                        fill,
                        border,
                    } => {
                        let screen = Rect::new(rect.x, oy + rect.y, rect.width, rect.height);
                        if screen.bottom() <= 0 || screen.y >= viewport_bottom {
                            continue;
                        }
                        paint_panel(c, palette, screen, *radius, *fill, *border);
                    }
                    Decor::Fill { rect, role } => {
                        let screen = Rect::new(rect.x, oy + rect.y, rect.width, rect.height);
                        if screen.bottom() <= 0 || screen.y >= viewport_bottom {
                            continue;
                        }
                        fill_rect(c, palette, screen, *role);
                    }
                    Decor::Image { rect, image } => {
                        let screen = Rect::new(rect.x, oy + rect.y, rect.width, rect.height);
                        if screen.bottom() <= 0 || screen.y >= viewport_bottom {
                            continue;
                        }
                        paint_image(c, &screen, image);
                    }
                    Decor::Line {
                        x1,
                        y1,
                        x2,
                        y2,
                        role,
                    } => {
                        let sy1 = oy + y1;
                        let sy2 = oy + y2;
                        if (sy1 < 0 && sy2 < 0)
                            || (sy1 >= viewport_bottom && sy2 >= viewport_bottom)
                        {
                            continue;
                        }
                        paint_line(c, palette, *x1, sy1, *x2, sy2, *role);
                    }
                    Decor::Dot { .. } | Decor::Icon { .. } => {
                        // Painted after the control hover tint so hover states
                        // never cover status dots or icons.
                    }
                }
            }

            // 2. Selection highlight (over panels/diff fills, under glyphs).
            if let Some((start, end)) = selection {
                for line in &layout.lines {
                    let Some(sel) = line.selectable else {
                        continue;
                    };
                    let line_y = oy.saturating_add(line.y);
                    if line_y.saturating_add(line.height) <= 0 || line_y >= viewport_bottom {
                        continue;
                    }
                    let line_pos = SelPos {
                        msg_idx: msg.index,
                        block: sel.block,
                        line: sel.line,
                        ch: 0,
                    };
                    if let Some((a, b)) = selected_range_on_line(line_pos, line, start, end) {
                        let x0 = line.x + line_x_for_char(line, a, metrics);
                        let x1 = line.x + line_x_for_char(line, b, metrics);
                        let x0 = x0.clamp(0, self.viewport_w);
                        let x1 = x1.clamp(0, self.viewport_w);
                        if x1 > x0 {
                            fill_rect(
                                c,
                                palette,
                                Rect::new(x0, line_y, x1 - x0, line.height),
                                PaletteRole::SelectionBg,
                            );
                        }
                    }
                }
            }

            // 3. Hover tint on clickable controls.
            if let Some((hover_id, hover_idx)) = &hover
                && hover_id == &msg.id
                && let Some(ctrl) = layout.controls.get(*hover_idx)
            {
                let screen = Rect::new(
                    ctrl.rect.x,
                    oy + ctrl.rect.y,
                    ctrl.rect.width,
                    ctrl.rect.height,
                );
                if screen.bottom() > 0 && screen.y < viewport_bottom {
                    fill_round_rect(c, palette, screen, 7, PaletteRole::ControlBgHover);
                }
            }

            // 3b. Decor dots/icons stay above any hover tint.
            for decor in &layout.decor {
                match decor {
                    Decor::Dot { rect, role } => {
                        let screen = Rect::new(rect.x, oy + rect.y, rect.width, rect.height);
                        if screen.bottom() <= 0 || screen.y >= viewport_bottom {
                            continue;
                        }
                        paint_dot(c, palette, screen, *role);
                    }
                    Decor::Icon { rect, icon, role } => {
                        let screen = Rect::new(rect.x, oy + rect.y, rect.width, rect.height);
                        if screen.bottom() <= 0 || screen.y >= viewport_bottom {
                            continue;
                        }
                        if let Some(image) = crate::icons::icon_image(
                            *icon,
                            *role,
                            palette.color(*role),
                            screen.width,
                            screen.height,
                        ) {
                            paint_image(c, &screen, &image);
                        }
                    }
                    _ => {}
                }
            }

            // 4. Text runs.
            for line in &layout.lines {
                let line_y = oy.saturating_add(line.y);
                if line_y.saturating_add(line.height) <= 0 || line_y >= viewport_bottom {
                    continue;
                }
                for run in &line.runs {
                    if run.text.is_empty() {
                        continue;
                    }
                    if let Some(bg) = run.background {
                        if bg == PaletteRole::InlineCodeBg && line.height >= 8 {
                            // Compact inline-code pill: cap at the mock's 15px
                            // body-chip height (14px footer line chip) and let
                            // the 11px mono run's glyph bearings supply the
                            // slim horizontal inset (no extra width expansion).
                            let chip_h = line.height.saturating_sub(2).clamp(4, 15);
                            let chip_y = line_y + (line.height - chip_h).max(0) / 2;
                            let chip = Rect::new(
                                run.x,
                                chip_y,
                                run.width.max(2),
                                chip_h,
                            );
                            fill_round_rect(c, palette, chip, 4, bg);
                        } else {
                            fill_rect(
                                c,
                                palette,
                                Rect::new(run.x, line_y, run.width.max(2), line.height),
                                bg,
                            );
                        }
                    }
                    c.set_color(palette.color(run.role));
                    let mut spec = run.font.font_spec(metrics.fonts());
                    spec.underline = run.underline;
                    c.set_font_spec(&spec);
                    c.draw_text(run.x, line_y + line.ascent, &run.text);
                }
            }
            c.pop_clip();
        }
    }

    fn paint_scrollbar(&mut self, c: &mut Canvas, palette: &Palette) {
        self.scrollbar_track = Rect::default();
        self.scrollbar_thumb = Rect::default();
        if let Some((track, thumb, _max_scroll)) = self.scroll_geometry() {
            self.scrollbar_track = track;
            self.scrollbar_thumb = thumb;
            // Painted before the message cards and viewport-clipped so cards
            // cover the thumb and it only peeks through gaps, like the mock.
            // No continuous gutter/track pill is painted.
            let visual = self.scrollbar_visual_rect(thumb);
            let thumb_role = if self.scrollbar_drag.is_some() || self.hover_scrollbar {
                PaletteRole::ScrollbarThumbHover
            } else {
                PaletteRole::ScrollbarThumb
            };
            fill_round_rect(c, palette, visual, 2, thumb_role);
        }
    }

    fn paint_overlays(&mut self, c: &mut Canvas, palette: &Palette, metrics: &mut CanvasMeasurer) {
        let w = self.viewport_w.max(1);
        let h = self.viewport_h.max(1);

        if self
            .toast
            .as_ref()
            .is_some_and(|t| Instant::now() >= t.until)
        {
            self.toast = None;
        }
        if let Some(toast) = self.toast.clone() {
            let fm = metrics.font_metrics(FontStyle::SmallBold);
            let tw = metrics.width(FontStyle::SmallBold, &toast.text);
            let pw = (tw + 26).min(w.saturating_sub(16).max(1));
            let ph = fm.height + 14;
            let rect = Rect::new(((w - pw) / 2).max(8), (h - ph - 14).max(8), pw, ph);
            fill_round_rect(c, palette, rect, 10, PaletteRole::ToastBg);
            stroke_round_rect(c, palette, rect, 10, PaletteRole::ControlBorder);
            c.set_color(palette.color(PaletteRole::ToastText));
            let spec = FontStyle::SmallBold.font_spec(metrics.fonts());
            c.set_font_spec(&spec);
            c.draw_text(
                rect.x + 13,
                rect.y + (rect.height - fm.height.max(1)) / 2 + fm.ascent,
                &toast.text,
            );
        }
    }
}

fn cap_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let mut out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        out.push_str(" … [truncated]");
    }
    out
}

impl SelfDrawn for ConversationWidget {
    fn size(&self) -> (i32, i32) {
        (760, 520)
    }

    fn draw(&mut self, c: &mut Canvas) {
        self.viewport_w = c.width().max(1);
        self.viewport_h = c.height().max(1);
        let jump_request = {
            let mut bridge = self.document.borrow_mut();
            let jump = bridge.jump_to_latest;
            bridge.jump_to_latest = false;
            jump
        };
        if jump_request {
            self.follow_bottom = true;
        }
        let bridge_rc = Rc::clone(&self.document);
        let bridge = bridge_rc.borrow();
        let palette = bridge.palette;
        let view = bridge.view.clone();
        // Single authoritative theme source for draw and hit-testing/layout:
        // the bridge snapshot applied by the app from theme::current().
        let layout_theme = bridge.theme.clone();
        c.clear(palette.color(PaletteRole::CanvasBg));
        let mut metrics = CanvasMeasurer::from_theme(&layout_theme);

        if matches!(view, ConversationViewState::Ready) {
            self.sync_layout_with(&bridge, &mut metrics, self.viewport_w);
            self.clamp_scroll_and_follow();
            c.push_clip(0, 0, self.viewport_w, self.viewport_h);
            self.paint_scrollbar(c, &palette);
            self.paint_messages(c, &palette, &mut metrics);
            c.pop_clip();
            self.paint_overlays(c, &palette, &mut metrics);
        } else {
            // Leaving Ready for Loading/Error/Empty: state screens are not
            // scrollable, so clear any detached follow state before painting.
            self.follow_bottom = true;
            self.scroll_y = 0;
            self.paint_state_view(c, &palette, &view, &mut metrics);
        }
        drop(bridge);
        self.report_follow_state();
    }

    fn on_key(&mut self, event: &KeyEvent) -> bool {
        let ctrl = event.modifiers.ctrl || event.modifiers.meta;
        match event.key {
            Key::Escape => {
                self.selection = None;
                self.selecting = false;
                self.scrollbar_drag = None;
                self.toast = None;
                true
            }
            Key::Char(ch) if ctrl && ch.eq_ignore_ascii_case(&'c') => {
                if let Some(text) = self.copy_selection_text() {
                    rsfusion::clipboard::set_text(&text);
                    self.set_toast("Copied selection");
                }
                true
            }
            Key::Char(ch) if ctrl && ch.eq_ignore_ascii_case(&'a') => {
                let mut first: Option<SelectionPoint> = None;
                let mut last: Option<SelectionPoint> = None;
                for msg in &self.messages {
                    for line in &msg.layout.lines {
                        let Some(sel) = line.selectable else {
                            continue;
                        };
                        let start = SelectionPoint {
                            msg_id: msg.id.clone(),
                            block: sel.block,
                            line: sel.line,
                            ch: 0,
                        };
                        let end = SelectionPoint {
                            msg_id: msg.id.clone(),
                            block: sel.block,
                            line: sel.line,
                            ch: line.char_count(),
                        };
                        if first.is_none() {
                            first = Some(start);
                        }
                        last = Some(end);
                    }
                }
                if let (Some(anchor), Some(cursor)) = (first, last) {
                    self.selection = Some(Selection { anchor, cursor });
                }
                true
            }
            Key::Up => {
                self.scroll_by(-48);
                self.toast = None;
                true
            }
            Key::Down => {
                self.scroll_by(48);
                self.toast = None;
                true
            }
            Key::PageUp => {
                let step = (self.viewport_h.max(1).saturating_mul(4) / 5).max(48);
                self.scroll_by(step.saturating_neg());
                self.toast = None;
                true
            }
            Key::PageDown => {
                let step = (self.viewport_h.max(1).saturating_mul(4) / 5).max(48);
                self.scroll_by(step);
                self.toast = None;
                true
            }
            Key::Home => {
                self.scroll_by(self.max_scroll().saturating_neg());
                self.toast = None;
                true
            }
            Key::End => {
                self.follow_bottom = true;
                self.scroll_y = self.max_scroll();
                self.toast = None;
                true
            }
            _ => false,
        }
    }

    fn on_mouse_down(&mut self, x: i32, y: i32) {
        self.toast = None;
        let bridge_rc = Rc::clone(&self.document);
        let view = bridge_rc.borrow().view.clone();
        if !matches!(view, ConversationViewState::Ready) {
            self.handle_error_reload(x, y);
            return;
        }
        self.refresh_layout_for_input();
        self.clamp_scroll_and_follow();

        // Visible controls win on shared pixels even when the larger
        // invisible scrollbar hit strip extends under a card control.
        if let Some((msg_id, kind)) = self.control_pick_at(x, y) {
            self.handle_control(msg_id, kind);
            return;
        }

        if let Some((track, thumb, max_scroll)) = self.scroll_geometry()
            && track.contains(x, y)
        {
            if thumb.contains(x, y) {
                self.scrollbar_drag = Some(y - thumb.y);
            } else {
                let offset = thumb.height / 2;
                let usable = (track.height - thumb.height).max(1);
                let frac = ((y - track.y - offset) as f64 / usable as f64).clamp(0.0, 1.0);
                let target = (frac * max_scroll as f64).round() as i32;
                self.scroll_y = target.clamp(0, max_scroll);
                self.follow_bottom = self.scroll_y >= max_scroll.saturating_sub(1);
                self.scrollbar_drag = Some(offset);
                self.report_follow_state();
            }
            return;
        }

        let mut metrics = CanvasMeasurer::from_theme(&self.document.borrow().theme);
        match self.pick_at(x, y, &mut metrics) {
            Pick::Control { msg_id, kind } => {
                self.handle_control(msg_id, kind);
            }
            Pick::Selectable(point) => {
                self.selection = Some(Selection {
                    anchor: point.clone(),
                    cursor: point,
                });
                self.selecting = true;
            }
            Pick::None => {
                self.selection = None;
                self.selecting = false;
            }
        }
    }

    fn on_mouse_up(&mut self, x: i32, y: i32) {
        if self.scrollbar_drag.take().is_some() {
            return;
        }
        if self.selecting {
            self.selecting = false;
            let mut metrics = CanvasMeasurer::from_theme(&self.document.borrow().theme);
            if let Some(point) = self.selection_point_at(x, y, &mut metrics)
                && let Some(selection) = self.selection.as_mut()
            {
                selection.cursor = point;
            }
            if let Some(selection) = &self.selection
                && selection.anchor == selection.cursor
            {
                self.selection = None;
            }
        }
    }

    fn on_mouse_move(&mut self, x: i32, y: i32) {
        if let Some(offset) = self.scrollbar_drag {
            if let Some((track, thumb, max_scroll)) = self.scroll_geometry() {
                let usable = (track.height - thumb.height).max(1);
                let frac = ((y - offset - track.y) as f64 / usable as f64).clamp(0.0, 1.0);
                let target = (frac * max_scroll as f64).round() as i32;
                self.scroll_y = target.clamp(0, max_scroll);
                self.follow_bottom = self.scroll_y >= max_scroll.saturating_sub(1);
                self.report_follow_state();
            }
            return;
        }
        if self.selecting {
            let max = self.max_scroll();
            if y < 0 && self.scroll_y > 0 {
                self.scroll_y = (self.scroll_y - 18).max(0);
                self.follow_bottom = false;
            } else if y >= self.viewport_h && self.scroll_y < max {
                let next = (self.scroll_y + 18).min(max);
                if next >= max.saturating_sub(1) {
                    self.follow_full_bottom();
                } else {
                    self.follow_bottom = false;
                    self.scroll_y = next;
                }
            }
            let clamped_y = y.clamp(0, (self.viewport_h.max(1) - 1).max(0));
            let mut metrics = CanvasMeasurer::from_theme(&self.document.borrow().theme);
            if let Some(point) = self.selection_point_at(x, clamped_y, &mut metrics)
                && let Some(selection) = self.selection.as_mut()
            {
                selection.cursor = point;
            }
            return;
        }
        // Hover targets for controls and scrollbar thumb; controls win when
        // they overlap the scrollbar's invisible hit strip.
        let doc_y = y.saturating_add(self.scroll_y);
        self.hover_control = self.control_at(x, doc_y);
        self.hover_scrollbar = self.hover_control.is_none()
            && self
                .scroll_geometry()
                .map(|(track, _, _)| track.contains(x, y))
                .unwrap_or(false);
    }

    fn on_mouse_leave(&mut self) {
        self.hover_control = None;
        self.hover_scrollbar = false;
    }

    fn on_mouse_wheel(&mut self, _x: i32, _y: i32, _dx: i32, dy: i32) {
        self.toast = None;
        if dy == 0 {
            return;
        }
        let max = self.max_scroll();
        if max <= 0 {
            self.follow_bottom = true;
            self.scroll_y = 0;
            self.report_follow_state();
            return;
        }
        // Positive delta_y scrolls up (content moves down).
        let delta = dy.saturating_mul(WHEEL_STEP);
        let next = self.scroll_y.saturating_sub(delta).clamp(0, max);
        self.scroll_y = next;
        self.follow_bottom = next >= max.saturating_sub(1);
        self.report_follow_state();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{SessionDoc, SessionSeed, SourceMode};
    use crate::text::FixedMetrics;
    use opencode_kit::model::Message;

    fn demo_seed(id: &str) -> SessionSeed {
        crate::source::demo_sessions()
            .unwrap()
            .into_iter()
            .find(|s| s.id == id)
            .unwrap_or_else(|| panic!("missing demo session {id}"))
    }

    fn make_widget(messages: Vec<Message>) -> ConversationWidget {
        let bridge = ConversationBridge {
            doc: Some(Rc::new(RefCell::new(SessionDoc::from_messages(
                "s", messages,
            )))),
            session_id: "s".into(),
            view: ConversationViewState::Ready,
            palette: Palette::default(),
            theme: rsfusion::theme::Theme::light(),
            status: String::new(),
            jump_to_latest: false,
        };
        ConversationWidget::new(Rc::new(RefCell::new(bridge)))
    }

    /// Bind the widget's typed `#[event]` callback to an inspectable sink.
    /// Outside an active runner queue `emit` delivers directly, so tests can
    /// assert exact action sequences without any mpsc channel.
    fn capture_actions(widget: &mut ConversationWidget) -> Rc<RefCell<Vec<WidgetAction>>> {
        let actions = Rc::new(RefCell::new(Vec::new()));
        let sink = Rc::clone(&actions);
        widget.onaction = EventCallback::new(move |action| sink.borrow_mut().push(action));
        actions
    }

    #[test]
    fn conversation_widget_exposes_typed_onaction_event_field() {
        use rsfusion::decl::FromAttrs;
        assert!(ConversationWidget::EVENT_NAMES.contains(&"onaction"));
        assert!(!ConversationWidget::STATE_PROP_NAMES.contains(&"onaction"));
    }

    #[test]
    fn layout_sync_is_incremental_and_skips_blank_messages() {
        let widget = make_widget(Vec::new());
        let _ = widget;
        let seed = SessionSeed {
            id: "s".into(),
            title: "t".into(),
            project: "p".into(),
            directory: "d".into(),
            model: "m".into(),
            updated_label: "now".into(),
            updated_ms: 0,
            messages: demo_seed(crate::source::DEMO_RICH_SESSION_ID).messages,
            loaded: true,
            live: false,
            snapshots: None,
        };
        let mut widget = make_widget(seed.messages);
        let bridge_rc = Rc::clone(&widget.document);
        let bridge = bridge_rc.borrow();
        let mut metrics = FixedMetrics::new();
        widget.sync_layout_with(&bridge, &mut metrics, 640);
        let first_count = widget.messages.len();
        let first_rev = widget.cache_doc_rev;
        assert!(first_count > 5);
        assert!(widget.content_height > 500);
        // Same doc revision: no rebuild, same cache.
        widget.sync_layout_with(&bridge, &mut metrics, 640);
        assert_eq!(widget.cache_doc_rev, first_rev);
        assert_eq!(widget.messages.len(), first_count);
    }

    #[test]
    fn scrollbar_geometry_and_follow_bottom_work() {
        let mut widget = make_widget(Vec::new());
        widget.viewport_w = 600;
        widget.viewport_h = 300;
        widget.content_height = 1200;
        widget.scroll_y = 900;
        widget.follow_bottom = true;
        widget.clamp_scroll_and_follow();
        assert_eq!(widget.scroll_y, 900);
        let (track, thumb, max_scroll) = widget.scroll_geometry().unwrap();
        assert_eq!(max_scroll, 900);
        assert!(track.contains(track.x + 2, track.y + 20));
        assert!(thumb.height >= 28);
        assert!(thumb.bottom() <= track.bottom());

        widget.follow_bottom = false;
        widget.scroll_y = 100;
        widget.scroll_by(50);
        assert_eq!(widget.scroll_y, 150);
        assert!(!widget.follow_bottom);
        widget.scroll_by(10000);
        assert!(widget.follow_bottom);
        assert_eq!(widget.scroll_y, 900);
    }

    #[test]
    fn copy_selection_text_concatenates_wrapped_and_separate_lines() {
        let messages = vec![
            Message::User {
                id: "u".into(),
                text: opencode_kit::model::ProseText::live("hello world".into()),
            },
            Message::Assistant(opencode_kit::model::Assistant {
                id: "a".into(),
                parts: vec![opencode_kit::model::Part::Text {
                    text: opencode_kit::model::ProseText::live(
                        "first paragraph line\nsecond paragraph".into(),
                    ),
                }]
                .into(),
                ..Default::default()
            }),
        ];
        let mut widget = make_widget(messages);
        let bridge_rc = Rc::clone(&widget.document);
        let bridge = bridge_rc.borrow();
        let mut metrics = FixedMetrics::new();
        widget.viewport_w = 320;
        widget.viewport_h = 400;
        widget.sync_layout_with(&bridge, &mut metrics, 320);
        // Select everything from the first user line to the end of the assistant text.
        let mut first: Option<SelectionPoint> = None;
        let mut last: Option<SelectionPoint> = None;
        for msg in &widget.messages {
            for line in &msg.layout.lines {
                let Some(sel) = line.selectable else { continue };
                let start = SelectionPoint {
                    msg_id: msg.id.clone(),
                    block: sel.block,
                    line: sel.line,
                    ch: 0,
                };
                let end = SelectionPoint {
                    msg_id: msg.id.clone(),
                    block: sel.block,
                    line: sel.line,
                    ch: line.char_count(),
                };
                if first.is_none() {
                    first = Some(start);
                }
                last = Some(end);
            }
        }
        widget.selection = Some(Selection {
            anchor: first.unwrap(),
            cursor: last.unwrap(),
        });
        let copied = widget.copy_selection_text().expect("selection text");
        assert!(copied.contains("hello world"));
        assert!(copied.contains("first paragraph line"));
        assert!(copied.contains("second paragraph"));
    }

    #[test]
    fn state_view_paints_without_panicking() {
        let mut widget = ConversationWidget::default();
        let theme = rsfusion::theme::Theme::light();
        for view in [
            ConversationViewState::Loading,
            ConversationViewState::LoadingLabel {
                label: "Connecting…".into(),
            },
            ConversationViewState::Empty {
                message: String::new(),
            },
            ConversationViewState::Error {
                message: "No server at 127.0.0.1:4096".into(),
            },
        ] {
            widget.document.borrow_mut().view = view;
            widget.document.borrow_mut().theme = theme.clone();
            let mut canvas = Canvas::with_theme(640, 420, theme.clone());
            widget.viewport_w = 640;
            widget.viewport_h = 420;
            let palette = Palette::default();
            let mut metrics = CanvasMeasurer::from_theme(&theme);
            let v = widget.document.borrow().view.clone();
            widget.paint_state_view(&mut canvas, &palette, &v, &mut metrics);
            assert!(!canvas.commands.is_empty());
        }
    }

    #[test]
    fn message_clip_includes_bottom_border_row() {
        use rsfusion::canvas::DrawCommand;
        let seed = demo_seed(crate::source::DEMO_SESSION_ID);
        let mut widget = make_widget(seed.messages);
        widget.document.borrow_mut().view = ConversationViewState::Ready;
        let theme = widget.document.borrow().theme.clone();
        let mut canvas = Canvas::with_theme(900, 2000, theme);
        widget.draw(&mut canvas);
        assert!(!widget.messages.is_empty());
        for msg in &widget.messages {
            let expected_height = msg.height.saturating_add(1);
            assert!(
                canvas.commands.iter().any(|cmd| matches!(
                    cmd,
                    DrawCommand::PushClip { x, y, w, h }
                        if *x == 0
                            && *y == msg.top
                            && *w == 900
                            && *h == expected_height
                )),
                "message {} clip should include its bottom border row",
                msg.id
            );
        }
    }

    #[test]
    fn draw_uses_theme_clip_round_rects_and_image_commands() {
        use rsfusion::canvas::DrawCommand;
        let seed = demo_seed(crate::source::DEMO_RICH_SESSION_ID);
        let mut widget = make_widget(seed.messages);
        widget.document.borrow_mut().view = ConversationViewState::Ready;
        let mut theme = rsfusion::theme::Theme::dark();
        theme.ui_font.family = "Theme UI".into();
        theme.monospace_font.family = "Theme Mono".into();
        theme.ui_font.size = 14;
        theme.monospace_font.size = 13;
        widget.document.borrow_mut().theme = theme.clone();
        widget.document.borrow_mut().palette =
            crate::theme::Palette::from_rsfusion(&theme.palette, crate::theme::ThemeMode::Dark);
        let mut canvas = Canvas::with_theme(900, 680, theme.clone());
        widget.draw(&mut canvas);

        let pushes = canvas
            .commands
            .iter()
            .filter(|c| matches!(c, DrawCommand::PushClip { .. }))
            .count();
        let pops = canvas
            .commands
            .iter()
            .filter(|c| matches!(c, DrawCommand::PopClip))
            .count();
        assert!(pushes >= 2, "expected viewport + message clips");
        assert_eq!(pushes, pops, "clip push/pop must stay balanced");
        assert!(
            canvas
                .commands
                .iter()
                .any(|c| matches!(c, DrawCommand::RoundRect { fill: true, .. }))
        );
        let expected_ui_family = FontSet::from_theme(&theme)
            .font_spec(FontStyle::Body)
            .family;
        assert!(
            canvas.commands.iter().any(|c| matches!(
                c,
                DrawCommand::SetFont(font) if font.family == expected_ui_family
            )),
            "expected design UI font family {expected_ui_family:?} in canvas commands"
        );
        // Scroll to the top so the fixture's user image attachment is visible;
        // the second draw reuses the layout cache but paints the image command.
        widget.follow_bottom = false;
        widget.scroll_y = 0;
        let mut canvas2 = Canvas::with_theme(900, 680, theme);
        widget.draw(&mut canvas2);
        assert!(
            canvas2
                .commands
                .iter()
                .any(|c| matches!(c, DrawCommand::Image { .. }))
        );
        assert!(
            canvas2
                .commands
                .iter()
                .any(|c| matches!(c, DrawCommand::PopClip))
        );
    }

    #[test]
    fn clicking_toggle_and_dragging_selection_work_end_to_end() {
        use opencode_kit::model::{Assistant, Part, ProseText, ReasoningText};
        let messages = vec![Message::Assistant(Assistant {
            id: "a_click".into(),
            completed: opencode_kit::model::OptTimestamp::some(10),
            parts: vec![
                Part::Reasoning {
                    text: ReasoningText::settled("A short thought to fold."),
                    started: 1,
                    completed: opencode_kit::model::OptTimestamp::some(2),
                },
                Part::Text {
                    text: ProseText::live("selectable assistant text that is long enough".into()),
                },
            ]
            .into(),
            ..Default::default()
        })];
        let mut widget = make_widget(messages);
        widget.viewport_w = 520;
        widget.viewport_h = 360;
        let bridge_rc = Rc::clone(&widget.document);
        {
            let bridge = bridge_rc.borrow();
            let mut metrics = CanvasMeasurer::new();
            widget.sync_layout_with(&bridge, &mut metrics, 520);
        }
        widget.follow_bottom = false;
        widget.scroll_y = 0;
        widget.clamp_scroll_and_follow();
        assert_eq!(widget.scroll_y, 0);

        // Click the reasoning header fold control.
        let first = &widget.messages[0];
        let toggle = first
            .layout
            .controls
            .iter()
            .find(|c| matches!(c.kind, ControlKind::Toggle { .. }))
            .expect("reasoning toggle")
            .clone();
        let tx = toggle.rect.x + toggle.rect.width / 2;
        let ty = first.top - widget.scroll_y + toggle.rect.y + toggle.rect.height / 2;
        widget.on_mouse_down(tx, ty);
        widget.on_mouse_up(tx, ty);
        assert!(widget.expanded.contains("a_click:r0"));
        assert_eq!(widget.cache_local_rev, widget.local_rev);

        // Click again to collapse.
        let first = &widget.messages[0];
        let toggle = first
            .layout
            .controls
            .iter()
            .find(|c| matches!(c.kind, ControlKind::Toggle { .. }))
            .expect("reasoning toggle")
            .clone();
        let tx = toggle.rect.x + toggle.rect.width / 2;
        let ty = first.top - widget.scroll_y + toggle.rect.y + toggle.rect.height / 2;
        widget.on_mouse_down(tx, ty);
        widget.on_mouse_up(tx, ty);
        assert!(widget.expanded.is_empty());

        // Drag across the selectable text line.
        let first = &widget.messages[0];
        let line = first
            .layout
            .lines
            .iter()
            .find(|l| l.selectable.is_some() && l.text().contains("selectable"))
            .expect("text line")
            .clone();
        let sx = line.x + 2;
        let ex = (line.x + line.width - 2).max(sx + 8);
        let sy = first.top - widget.scroll_y + line.y + line.height / 2;
        widget.on_mouse_down(sx, sy);
        widget.on_mouse_move(ex, sy);
        widget.on_mouse_up(ex, sy);
        let copied = widget
            .copy_selection_text()
            .expect("selection should exist");
        assert!(!copied.is_empty());
        assert!(copied.contains("selectable"));
    }

    #[test]
    fn mode_labels_are_informative() {
        assert!(SourceMode::Demo.label().contains("DEMO"));
        let live = SourceMode::Live {
            base: "http://127.0.0.1:4096".into(),
        };
        assert!(live.label().contains("127.0.0.1"));
    }

    #[test]
    fn scrollbar_geometry_never_panics_for_small_heights_or_huge_overflow() {
        let mut widget = make_widget(Vec::new());
        widget.viewport_w = 120;
        widget.content_height = 1000;
        widget.follow_bottom = false;
        for h in 1..=40 {
            widget.viewport_h = h;
            widget.scroll_y = 10_000;
            if let Some((track, thumb, max_scroll)) = widget.scroll_geometry() {
                assert!(track.x >= 0 && track.right() <= 120);
                assert!(track.y >= 0 && track.bottom() <= h, "h={h} track={track:?}");
                assert!(track.height >= 8);
                assert!(thumb.x >= 0 && thumb.right() <= 120);
                assert!(thumb.y >= track.y);
                assert!(
                    thumb.bottom() <= track.bottom(),
                    "h={h} track={track:?} thumb={thumb:?}"
                );
                assert!(thumb.height >= 1 && thumb.height <= track.height);
                assert!(max_scroll >= 0);
            }
        }
        // Saturating arithmetic for extreme content/scroll/viewport values.
        widget.viewport_w = i32::MAX;
        widget.viewport_h = 30;
        widget.content_height = i32::MAX;
        widget.scroll_y = i32::MAX;
        widget.follow_bottom = false;
        let _ = widget.scroll_geometry();
        widget.scroll_y = widget.scroll_y.saturating_add(100);
        widget.clamp_scroll_and_follow();
        widget.scroll_by(i32::MAX);
        widget.scroll_by(i32::MIN + 1);
        assert!(widget.scroll_y >= 0);
    }

    #[test]
    fn font_and_theme_change_invalidates_layout_cache_and_draw_uses_bridge_theme() {
        use rsfusion::canvas::DrawCommand;
        let seed = demo_seed(crate::source::DEMO_SESSION_ID);
        let mut widget = make_widget(seed.messages);
        widget.viewport_w = 900;
        widget.viewport_h = 700;
        let bridge_rc = Rc::clone(&widget.document);
        {
            let bridge = bridge_rc.borrow();
            let mut metrics = CanvasMeasurer::from_theme(&bridge.theme);
            widget.sync_layout_with(&bridge, &mut metrics, 640);
        }
        let old_fonts = widget.cache_fonts.clone().expect("font cache key");
        // Change font families/metrics in the bridge theme (same doc revision).
        // The mono family always comes from the theme, and non-Linux UI keeps
        // the theme UI family, so the layout font key must update.
        let new_theme = {
            let mut bridge = bridge_rc.borrow_mut();
            bridge.theme.ui_font.family = "Switched UI Font".into();
            bridge.theme.ui_font.size = 17;
            bridge.theme.monospace_font.family = "Switched Mono".into();
            bridge.theme.monospace_font.size = 15;
            bridge.theme.clone()
        };
        {
            let bridge = bridge_rc.borrow();
            let mut metrics = CanvasMeasurer::from_theme(&bridge.theme);
            widget.sync_layout_with(&bridge, &mut metrics, 640);
        }
        let new_fonts = widget.cache_fonts.clone().expect("updated font cache key");
        assert_ne!(old_fonts, new_fonts);
        assert_eq!(new_fonts.mono_family, "Switched Mono");
        assert_eq!(
            FontSet::from_theme(&new_theme)
                .font_spec(FontStyle::Code)
                .family,
            "Switched Mono"
        );

        // Draw must use the bridge theme snapshot even when the canvas was
        // constructed with a different theme (single source for layout+hit).
        let expected_ui_family = new_fonts.ui_family.clone();
        let canvas_theme = rsfusion::theme::Theme::light();
        let mut canvas = Canvas::with_theme(900, 700, canvas_theme);
        widget.draw(&mut canvas);
        assert!(canvas.commands.iter().any(|cmd| matches!(
            cmd,
            DrawCommand::SetFont(font) if font.family == expected_ui_family
        )));
        let _ = new_theme;
    }

    #[test]
    fn scrollbar_thumb_is_slim_and_painted_behind_card_panels() {
        use rsfusion::canvas::DrawCommand;
        let seed = demo_seed(crate::source::DEMO_SESSION_ID);
        let mut widget = make_widget(seed.messages);
        let theme = widget.document.borrow().theme.clone();
        let palette = widget.document.borrow().palette;
        widget.viewport_w = 900;
        widget.viewport_h = 360;
        let mut canvas = Canvas::with_theme(900, 360, theme);
        widget.draw(&mut canvas);

        let (track, thumb, _) = widget.scroll_geometry().expect("scrollbar geometry");
        assert_eq!(widget.scrollbar_track, track);
        assert_eq!(widget.scrollbar_thumb, thumb);
        let visual = widget.scrollbar_visual_rect(thumb);
        assert_eq!(visual.width, 4, "thumb should be a 4px pill");
        assert!(
            visual.right() < 900 - crate::layout::CARD_MARGIN,
            "thumb should sit at the card's right edge so cards cover it, got {visual:?}"
        );
        assert!(
            track.width >= visual.width * 2,
            "invisible drag target should stay generous"
        );

        let thumb_color = palette.color(PaletteRole::ScrollbarThumb);
        let bar_idx = canvas
            .commands
            .iter()
            .position(|cmd| {
                matches!(
                    cmd,
                    DrawCommand::RoundRect {
                        x,
                        y,
                        w,
                        h,
                        radius,
                        fill: true,
                    } if *x == visual.x
                        && *y == visual.y
                        && *w == visual.width
                        && *h == visual.height
                        && *radius == 2
                )
            })
            .expect("slim rounded thumb command");
        let last_fill = canvas.commands[..bar_idx]
            .iter()
            .rev()
            .find_map(|cmd| match cmd {
                DrawCommand::SetFill(color) => Some(*color),
                _ => None,
            });
        assert_eq!(last_fill, Some(thumb_color));

        // The first full-width card panel paints after (over) the thumb.
        let card_idx = canvas
            .commands
            .iter()
            .enumerate()
            .skip(bar_idx + 1)
            .find_map(|(idx, cmd)| match cmd {
                DrawCommand::RoundRect { w, fill: true, .. } if *w > 100 => Some(idx),
                _ => None,
            })
            .expect("message card should paint after scrollbar");
        assert!(bar_idx < card_idx);
        let track_color = palette.color(PaletteRole::ScrollbarTrack);
        assert!(
            !canvas
                .commands
                .iter()
                .any(|cmd| matches!(cmd, DrawCommand::SetFill(c) if *c == track_color)),
            "no continuous track/gutter pill should be painted"
        );
    }

    #[test]
    fn scrollbar_hit_strip_yields_to_controls_and_keeps_exposed_slivers_draggable() {
        let seed = demo_seed(crate::source::DEMO_SESSION_ID);
        let mut widget = make_widget(seed.messages);
        let actions = capture_actions(&mut widget);
        widget.viewport_w = 900;
        widget.viewport_h = 360;
        let bridge_rc = Rc::clone(&widget.document);
        {
            let bridge = bridge_rc.borrow();
            let mut metrics = CanvasMeasurer::from_theme(&bridge.theme);
            widget.sync_layout_with(&bridge, &mut metrics, 900);
        }
        widget.follow_bottom = false;
        widget.scroll_y = 0;
        widget.clamp_scroll_and_follow();
        // Setup itself reports the detached state; only later clicks matter here.
        actions.borrow_mut().clear();
        let (track, thumb, _) = widget.scroll_geometry().expect("scrollbar");
        let visual = widget.scrollbar_visual_rect(thumb);

        // The user card's Edit button overlaps the invisible hit strip.
        let user_msg = widget
            .messages
            .iter()
            .find(|m| m.id == "msg_demo_user3")
            .expect("user message");
        let edit = user_msg
            .layout
            .controls
            .iter()
            .find(|c| matches!(c.kind, ControlKind::EditPrompt { .. }))
            .expect("edit control");
        let overlap_x0 = edit.rect.x.max(track.x);
        let overlap_x1 = edit.rect.right().min(track.right());
        assert!(
            overlap_x0 < overlap_x1,
            "test expects Edit control {:?} to overlap hit track {:?}",
            edit.rect,
            track
        );
        let px = overlap_x0 + (overlap_x1 - overlap_x0) / 2;
        let py = user_msg.top - widget.scroll_y + edit.rect.y + edit.rect.height / 2;
        assert!(track.contains(px, py));
        widget.on_mouse_move(px, py);
        assert!(widget.hover_control.is_some());
        assert!(!widget.hover_scrollbar, "control should win hover too");
        widget.on_mouse_down(px, py);
        assert!(
            widget.scrollbar_drag.is_none(),
            "invisible scrollbar strip must not steal clicks from Edit"
        );
        assert_eq!(widget.scroll_y, 0);
        assert!(
            widget
                .toast
                .as_ref()
                .is_some_and(|t| t.text.contains("Loaded prompt")),
            "Edit action should have fired"
        );
        assert_eq!(
            *actions.borrow(),
            vec![WidgetAction::EditPrompt {
                text: "Test test".into()
            }]
        );
        widget.on_mouse_up(px, py);

        // An exposed thumb sliver in the gap between cards remains draggable.
        let notice = widget
            .messages
            .iter()
            .find(|m| m.id == "msg_demo_ready")
            .expect("notice");
        let gap_y = notice.top + notice.height + MESSAGE_GAP / 2;
        let sliver_x = visual.x + visual.width / 2;
        assert!(track.contains(sliver_x, gap_y));
        assert!(thumb.contains(sliver_x, gap_y));
        assert!(widget.control_pick_at(sliver_x, gap_y).is_none());
        widget.on_mouse_down(sliver_x, gap_y);
        assert!(
            widget.scrollbar_drag.is_some(),
            "exposed thumb sliver should remain draggable"
        );
        widget.on_mouse_up(sliver_x, gap_y);
    }

    #[test]
    fn inline_code_chips_use_compact_11px_geometry() {
        use opencode_kit::model::{Assistant, Part, ProseText};
        use rsfusion::canvas::DrawCommand;
        let messages = vec![Message::Assistant(Assistant {
            id: "chips".into(),
            parts: vec![Part::Text {
                text: ProseText::live("Run `mpsc` and `Ctrl/Cmd+C` now.".into()),
            }]
            .into(),
            ..Default::default()
        })];
        let mut widget = make_widget(messages);
        let theme = widget.document.borrow().theme.clone();
        let mut canvas = Canvas::with_theme(900, 300, theme);
        widget.draw(&mut canvas);
        let run = widget.messages[0]
            .layout
            .lines
            .iter()
            .flat_map(|l| &l.runs)
            .find(|r| r.text == "mpsc" && r.background == Some(PaletteRole::InlineCodeBg))
            .expect("inline code run");
        assert_eq!(run.font, FontStyle::Code);
        assert_eq!(
            run.font.size(&FontSet::default()),
            11,
            "inline chips should use the compact 11px mono code style"
        );
        let chips: Vec<(i32, i32)> = canvas
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                DrawCommand::RoundRect {
                    w,
                    h,
                    radius: 4,
                    fill: true,
                    ..
                } => Some((*w, *h)),
                _ => None,
            })
            .collect();
        assert_eq!(chips.len(), 2, "expected two inline-code chip pills");
        assert!(
            chips.iter().all(|(_, h)| *h == 15),
            "body inline-code chips should be 15px tall, got {chips:?}"
        );
    }

    #[test]
    fn selection_is_cleared_on_doc_or_layout_revision_and_stale_selection_never_copies() {
        use opencode_kit::model::{Assistant, Part, ProseText};
        let messages = vec![Message::Assistant(Assistant {
            id: "a_sel".into(),
            parts: vec![Part::Text {
                text: ProseText::live("selectable text here".into()),
            }]
            .into(),
            ..Default::default()
        })];
        let mut widget = make_widget(messages);
        widget.viewport_w = 420;
        widget.viewport_h = 320;
        let bridge_rc = Rc::clone(&widget.document);
        {
            let bridge = bridge_rc.borrow();
            let mut metrics = FixedMetrics::new();
            widget.sync_layout_with(&bridge, &mut metrics, 420);
        }
        let select_all = |widget: &mut ConversationWidget| {
            let line = widget.messages[0]
                .layout
                .lines
                .iter()
                .find(|l| l.selectable.is_some())
                .unwrap();
            let sel = line.selectable.unwrap();
            widget.selection = Some(Selection {
                anchor: SelectionPoint {
                    msg_id: "a_sel".into(),
                    block: sel.block,
                    line: sel.line,
                    ch: 0,
                },
                cursor: SelectionPoint {
                    msg_id: "a_sel".into(),
                    block: sel.block,
                    line: sel.line,
                    ch: line.char_count(),
                },
            });
            let tx = &widget.document.borrow().theme;
            let _ = tx;
        };
        select_all(&mut widget);
        assert!(widget.copy_selection_text().is_some());

        // Invalid character offset must be rejected rather than copying stale text.
        widget.selection.as_mut().unwrap().cursor.ch = 99_999;
        assert!(widget.copy_selection_text().is_none());

        // Layout width revision clears selection.
        widget.selection = None;
        // Recompute layout is already at 420; mutate doc revision:
        {
            let doc = bridge_rc.borrow().doc.as_ref().unwrap().clone();
            doc.borrow_mut().add_notice("n_sel", "cancelled");
        }
        {
            let bridge = bridge_rc.borrow();
            let mut metrics = FixedMetrics::new();
            widget.sync_layout_with(&bridge, &mut metrics, 420);
        }
        assert!(widget.selection.is_none());
        assert!(widget.copy_selection_text().is_none());

        // Layout width revision also clears a prior selection.
        select_all(&mut widget);
        {
            let bridge = bridge_rc.borrow();
            let mut metrics = FixedMetrics::new();
            widget.sync_layout_with(&bridge, &mut metrics, 300);
        }
        assert!(widget.selection.is_none());
        assert!(widget.copy_selection_text().is_none());
    }

    #[test]
    fn follow_state_is_reported_and_jump_to_latest_request_scrolls_to_bottom() {
        let seed = demo_seed(crate::source::DEMO_SESSION_ID);
        let mut widget = make_widget(seed.messages);
        let actions = capture_actions(&mut widget);
        widget.viewport_w = 620;
        widget.viewport_h = 320;
        let theme = widget.document.borrow().theme.clone();
        let mut canvas = Canvas::with_theme(620, 320, theme);
        widget.draw(&mut canvas);
        assert!(widget.follow_bottom);
        assert!(widget.max_scroll() > 0);
        assert!(
            actions.borrow().is_empty(),
            "no initial action while following"
        );

        widget.on_mouse_wheel(0, 0, 0, 2);
        assert!(!widget.follow_bottom);
        assert_eq!(
            *actions.borrow(),
            vec![WidgetAction::FollowBottomChanged {
                follow_bottom: false
            }]
        );
        actions.borrow_mut().clear();

        widget.document.borrow_mut().jump_to_latest = true;
        widget.draw(&mut canvas);
        assert!(widget.follow_bottom);
        assert_eq!(widget.scroll_y, widget.max_scroll());
        assert_eq!(
            *actions.borrow(),
            vec![WidgetAction::FollowBottomChanged {
                follow_bottom: true
            }]
        );
    }

    #[test]
    fn scroll_math_uses_full_viewport_without_any_overlay_band() {
        let mut widget = make_widget(Vec::new());
        widget.viewport_w = 500;
        widget.viewport_h = 320;
        widget.content_height = 1000;
        widget.follow_bottom = false;
        assert_eq!(widget.max_scroll(), 1000 - 320);
        let (track, _thumb, max_scroll) = widget.scroll_geometry().expect("scrollbar");
        assert_eq!(max_scroll, 1000 - 320);
        widget.scroll_y = max_scroll;
        let (_, thumb_bottom, _) = widget.scroll_geometry().expect("scrollbar");
        assert_eq!(thumb_bottom.bottom(), track.bottom());
        assert_eq!(widget.scroll_y + widget.viewport_h, widget.content_height);

        widget.scroll_y = 0;
        widget.on_mouse_wheel(0, 0, 0, -10_000);
        assert!(widget.follow_bottom);
        assert_eq!(widget.scroll_y, 1000 - 320);
    }

    #[test]
    fn huge_error_panel_keeps_retry_reachable() {
        let mut widget = make_widget(Vec::new());
        let actions = capture_actions(&mut widget);
        widget.document.borrow_mut().view = ConversationViewState::Error {
            message: "x".repeat(50_000) + "\n" + &"line\n".repeat(5000),
        };
        widget.viewport_w = 500;
        widget.viewport_h = 300;
        let theme = rsfusion::theme::Theme::light();
        let palette = widget.document.borrow().palette;
        let mut canvas = Canvas::with_theme(500, 300, theme.clone());
        let mut metrics = CanvasMeasurer::from_theme(&theme);
        let view = widget.document.borrow().view.clone();
        widget.paint_state_view(&mut canvas, &palette, &view, &mut metrics);
        let r = widget.reload_rect;
        assert!(r.width > 0 && r.height > 0);
        assert!(r.x >= 0 && r.right() <= 500);
        assert!(
            r.y >= 0 && r.bottom() <= 300,
            "Retry rect {r:?} out of viewport"
        );
        assert!(widget.messages.is_empty());
        // Draw-level path accepts the reload action at the reachable button.
        widget.on_mouse_down(r.x + r.width / 2, r.y + r.height / 2);
        assert_eq!(*actions.borrow(), vec![WidgetAction::Reload]);
    }

    #[test]
    fn toast_expires_by_time_and_hover_tint_stays_under_decor_dots() {
        use rsfusion::canvas::DrawCommand;
        let seed = demo_seed(crate::source::DEMO_SESSION_ID);
        let mut widget = make_widget(seed.messages);
        widget.viewport_w = 900;
        widget.viewport_h = 1200;
        let bridge_rc = Rc::clone(&widget.document);
        let theme = bridge_rc.borrow().theme.clone();
        let palette = bridge_rc.borrow().palette;
        let mut metrics = CanvasMeasurer::from_theme(&theme);
        let mut canvas = Canvas::with_theme(900, 1200, theme.clone());
        widget.draw(&mut canvas);
        // Toast expiry: visible before deadline, cleared after.
        widget.set_toast("hello");
        let mut c1 = Canvas::with_theme(900, 1200, theme.clone());
        widget.paint_overlays(&mut c1, &palette, &mut metrics);
        assert!(widget.toast.is_some());
        if let Some(t) = widget.toast.as_mut() {
            t.until = Instant::now() - Duration::from_millis(1);
        }
        let mut c2 = Canvas::with_theme(900, 1200, theme.clone());
        widget.paint_overlays(&mut c2, &palette, &mut metrics);
        assert!(widget.toast.is_none());

        // Hover tint under decor dots: find a tool Toggle control and hover it.
        let (msg_id, ctrl_idx) = widget
            .messages
            .iter()
            .find_map(|m| {
                m.layout
                    .controls
                    .iter()
                    .enumerate()
                    .find(|(_, c)| matches!(c.kind, ControlKind::Toggle { .. }))
                    .map(|(i, _)| (m.id.clone(), i))
            })
            .expect("toggle control");
        widget.hover_control = Some((msg_id, ctrl_idx));
        widget.scroll_y = 0;
        widget.follow_bottom = false;
        let mut c3 = Canvas::with_theme(900, 1200, theme);
        widget.draw(&mut c3);
        let hover_color = palette.color(PaletteRole::ControlBgHover);
        let hover_idx = c3
            .commands
            .iter()
            .position(|cmd| matches!(cmd, DrawCommand::SetFill(c) if *c == hover_color));
        let hover_idx = hover_idx.expect("hover tint command");
        let icon_after = c3.commands[hover_idx + 1..]
            .iter()
            .any(|cmd| matches!(cmd, DrawCommand::Image { .. }));
        assert!(
            icon_after,
            "icons should paint after the hover tint so hover states never cover them"
        );
    }

    #[test]
    fn follow_state_resets_when_content_stops_overflowing() {
        let mut widget = make_widget(Vec::new());
        let actions = capture_actions(&mut widget);
        widget.viewport_w = 500;
        widget.viewport_h = 320;
        widget.content_height = 1000;
        widget.follow_bottom = true;
        widget.reported_follow_bottom = true;

        // Scroll up while scrollable -> detached report.
        widget.on_mouse_wheel(0, 0, 0, 2);
        assert!(!widget.follow_bottom);
        assert_eq!(
            *actions.borrow(),
            vec![WidgetAction::FollowBottomChanged {
                follow_bottom: false
            }]
        );
        actions.borrow_mut().clear();

        // Viewport grows taller than content -> follow true, y=0, report true.
        widget.viewport_h = 1200;
        widget.clamp_scroll_and_follow();
        assert!(widget.follow_bottom);
        assert_eq!(widget.scroll_y, 0);
        assert_eq!(
            *actions.borrow(),
            vec![WidgetAction::FollowBottomChanged {
                follow_bottom: true
            }]
        );
        actions.borrow_mut().clear();

        // Transcript shrinks below viewport height -> same reset/report.
        widget.viewport_h = 320;
        widget.content_height = 1000;
        widget.follow_bottom = true;
        widget.scroll_y = 0;
        widget.on_mouse_wheel(0, 0, 0, 2);
        assert!(!widget.follow_bottom);
        assert_eq!(
            *actions.borrow(),
            vec![WidgetAction::FollowBottomChanged {
                follow_bottom: false
            }]
        );
        actions.borrow_mut().clear();
        widget.content_height = 200;
        widget.clamp_scroll_and_follow();
        assert!(widget.follow_bottom);
        assert_eq!(widget.scroll_y, 0);
        assert_eq!(
            *actions.borrow(),
            vec![WidgetAction::FollowBottomChanged {
                follow_bottom: true
            }]
        );
    }

    #[test]
    fn transition_from_ready_to_non_ready_state_resets_detached_follow_state() {
        let seed = demo_seed(crate::source::DEMO_SESSION_ID);
        let mut widget = make_widget(seed.messages);
        let actions = capture_actions(&mut widget);
        widget.viewport_w = 620;
        widget.viewport_h = 320;
        let theme = widget.document.borrow().theme.clone();
        let mut canvas = Canvas::with_theme(620, 320, theme);
        for state in [
            ConversationViewState::LoadingLabel {
                label: "Loading…".into(),
            },
            ConversationViewState::Error {
                message: "offline".into(),
            },
            ConversationViewState::Empty {
                message: "No messages".into(),
            },
        ] {
            widget.document.borrow_mut().view = ConversationViewState::Ready;
            widget.draw(&mut canvas);
            widget.on_mouse_wheel(0, 0, 0, 2);
            assert!(!widget.follow_bottom);
            assert_eq!(
                *actions.borrow(),
                vec![WidgetAction::FollowBottomChanged {
                    follow_bottom: false
                }]
            );
            actions.borrow_mut().clear();
            widget.document.borrow_mut().view = state;
            widget.draw(&mut canvas);
            assert!(widget.follow_bottom);
            assert_eq!(widget.scroll_y, 0);
            assert_eq!(
                *actions.borrow(),
                vec![WidgetAction::FollowBottomChanged {
                    follow_bottom: true
                }]
            );
            actions.borrow_mut().clear();
        }
    }

    #[test]
    fn draw_paints_tinted_icon_images_and_changes_with_theme() {
        use opencode_kit::model::{Notice, NoticeKind, ProseText};
        use rsfusion::canvas::DrawCommand;
        let messages = vec![
            Message::Notice(Notice {
                id: "ready".into(),
                kind: NoticeKind::Text("Everything is ready for review.".into()),
            }),
            Message::User {
                id: "u".into(),
                text: ProseText::live("Test test".into()),
            },
        ];
        let mut widget = make_widget(messages);
        widget.viewport_w = 700;
        widget.viewport_h = 420;
        let light = rsfusion::theme::Theme::light();
        {
            let mut bridge = widget.document.borrow_mut();
            bridge.theme = light.clone();
            bridge.palette = crate::theme::Palette::from_rsfusion(
                &light.palette,
                crate::theme::ThemeMode::Light,
            );
        }
        let mut c = Canvas::with_theme(700, 420, light);
        widget.draw(&mut c);
        let light_icons: Vec<Vec<u8>> = c
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                DrawCommand::Image { image, .. } => Some(image.rgba().to_vec()),
                _ => None,
            })
            .collect();
        assert!(
            light_icons.len() >= 3,
            "expected check-circle + copy/edit icon images, got {}",
            light_icons.len()
        );

        let dark = rsfusion::theme::Theme::dark();
        {
            let mut bridge = widget.document.borrow_mut();
            bridge.theme = dark.clone();
            bridge.palette =
                crate::theme::Palette::from_rsfusion(&dark.palette, crate::theme::ThemeMode::Dark);
        }
        let mut c2 = Canvas::with_theme(700, 420, dark);
        widget.draw(&mut c2);
        let dark_icons: Vec<Vec<u8>> = c2
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                DrawCommand::Image { image, .. } => Some(image.rgba().to_vec()),
                _ => None,
            })
            .collect();
        assert_eq!(dark_icons.len(), light_icons.len());
        assert_ne!(
            dark_icons, light_icons,
            "tinted icon bitmaps should rebuild with theme colors"
        );
    }
}
