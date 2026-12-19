//! Retained, theme-role-based layout for conversation messages.
//!
//! The layout engine turns opencode-kit's canonical [`Message`] values into
//! drawable primitives (panels, text lines with per-run styles, click
//! controls, and selection metadata) positioned relative to a message's top.
//! It is pure given a [`TextMetrics`] implementation, which keeps layout
//! heights, wrapping, hit testing and selection unit-testable without a
//! display or a live backend.

#![allow(clippy::too_many_arguments)] // pure layout helpers take explicit geometry/roles

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rsfusion::canvas::RgbaImage;

use opencode_kit::model::{
    Assistant, Attachment, Compaction, CompactionStatus, Message, Notice, NoticeKind, Outcome,
    Part, ReasoningText, ToolStatus,
};

use crate::icons::Icon;
use crate::image::{DecodedImage, decode_attachment_cached};
use crate::markdown::{InlineSpan, InlineStyle, MarkdownBlock, parse_markdown};
use crate::text::{
    FontStyle, StyledText, TextMetrics, WrappedLine, ellipsize, substring_chars, wrap_code_line,
    wrap_styled,
};
use crate::theme::PaletteRole;

/// Maximum visual/logical lines rendered for one code block. The Copy control
/// still copies the complete source.
pub const MAX_CODE_DISPLAY_LINES: usize = 400;
/// Maximum lines rendered for a tool input/output section.
pub const MAX_TOOL_DISPLAY_LINES: usize = 160;
/// Maximum characters from one prose/list/heading block before wrapping.
pub const MAX_BLOCK_CHARS: usize = 8000;
/// Maximum visual lines rendered for one wrapped prose block.
pub const MAX_BLOCK_VISUAL_LINES: usize = 500;
/// Maximum characters rendered from one logical code/tool output line.
pub const MAX_PREFORMATTED_LINE_CHARS: usize = 2000;
/// Maximum visual lines rendered for one preformatted block.
pub const MAX_PREFORMATTED_VISUAL_LINES: usize = 600;
/// Maximum markdown blocks rendered for one message part.
pub const MAX_MARKDOWN_BLOCKS: usize = 300;
/// Pre-parse source caps for Markdown-producing message sections.
pub const MAX_USER_PARSE_CHARS: usize = 16_000;
pub const MAX_REASONING_PARSE_CHARS: usize = 16_000;
pub const MAX_COMPACTION_PARSE_CHARS: usize = 16_000;
pub const MAX_ASSISTANT_PARSE_CHARS: usize = 256_000;
/// Header/title inputs are capped before measurement/ellipsizing.
pub const MAX_TOOL_TITLE_CHARS: usize = 512;
pub const MAX_REASONING_SUMMARY_CHARS: usize = 200;
/// Reasoning header counts exact chars up to this cap, then shows "N+ chars".
pub const MAX_REASONING_COUNTED_CHARS: usize = 4096;

// Transcript redesign geometry (mock uses 14px card margins, 10px radii and
// compact 10-14px card padding/leading at the 940px card width).
pub(crate) const CARD_MARGIN: i32 = 14;
const CARD_RADIUS: i32 = 10;
const ICON_CHEVRON: i32 = 11;
/// Tool rows use a slightly bolder, larger chevron than reasoning toggles.
pub(crate) const ICON_TOOL_CHEVRON: i32 = 13;
/// Button glyphs (Copy/Edit) are compact; the masks fill most of the box.
pub(crate) const ICON_SMALL: i32 = 11;
/// Notice/error/compaction status icons (circle mask has ~1px transparent
/// inset, yielding the mock's ~13px visible check/alert target).
pub(crate) const ICON_MEDIUM: i32 = 15;
pub(crate) const ICON_STATUS: i32 = 14;
pub(crate) const ICON_TOOL: i32 = 15;
pub(crate) const ICON_REASONING: i32 = 12;
pub(crate) const ICON_STATE: i32 = 16;
const BUTTON_PAD_X: i32 = 6;
const BUTTON_ICON_GAP: i32 = 3;
const CONTROL_GAP: i32 = 6;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(&self) -> i32 {
        self.x.saturating_add(self.width)
    }

    pub fn bottom(&self) -> i32 {
        self.y.saturating_add(self.height)
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.right() && y < self.bottom()
    }

    pub fn intersect_y(&self, top: i32, bottom: i32) -> Option<(i32, i32)> {
        let y0 = self.y.max(top);
        let y1 = self.bottom().min(bottom);
        (y1 > y0).then_some((y0, y1))
    }
}

#[derive(Clone, Debug)]
pub enum Decor {
    Panel {
        rect: Rect,
        radius: i32,
        fill: Option<PaletteRole>,
        border: Option<PaletteRole>,
    },
    Fill {
        rect: Rect,
        role: PaletteRole,
    },
    Line {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        role: PaletteRole,
    },
    Dot {
        rect: Rect,
        role: PaletteRole,
    },
    Image {
        rect: Rect,
        image: RgbaImage,
    },
    Icon {
        rect: Rect,
        icon: Icon,
        role: PaletteRole,
    },
}

impl Decor {
    pub fn bounds(&self) -> Rect {
        match self {
            Decor::Panel { rect, .. }
            | Decor::Fill { rect, .. }
            | Decor::Dot { rect, .. }
            | Decor::Image { rect, .. }
            | Decor::Icon { rect, .. } => *rect,
            Decor::Line { x1, y1, x2, y2, .. } => Rect::new(
                (*x1).min(*x2),
                (*y1).min(*y2),
                ((*x2 - *x1).abs()).max(1),
                ((*y2 - *y1).abs()).max(1),
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextRun {
    /// X position relative to the message origin.
    pub x: i32,
    pub text: String,
    pub font: FontStyle,
    pub role: PaletteRole,
    pub background: Option<PaletteRole>,
    pub underline: bool,
    pub width: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SelectableRef {
    pub block: usize,
    pub line: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextLine {
    /// Left edge of the first run, relative to the message origin.
    pub x: i32,
    /// Top of the line box, relative to the message origin.
    pub y: i32,
    pub height: i32,
    pub ascent: i32,
    pub width: i32,
    pub runs: Vec<TextRun>,
    pub wraps_from_prev: bool,
    pub selectable: Option<SelectableRef>,
}

impl TextLine {
    pub fn text(&self) -> String {
        let mut out = String::new();
        for run in &self.runs {
            out.push_str(&run.text);
        }
        out
    }

    pub fn char_count(&self) -> usize {
        self.runs.iter().map(|r| r.text.chars().count()).sum()
    }

    pub fn substring(&self, start_char: usize, end_char: usize) -> String {
        if end_char <= start_char {
            return String::new();
        }
        let mut out = String::new();
        let mut index = 0usize;
        for run in &self.runs {
            for ch in run.text.chars() {
                if index >= end_char {
                    return out;
                }
                if index >= start_char {
                    out.push(ch);
                }
                index += 1;
            }
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlKind {
    Toggle { key: String },
    Copy { text: Arc<str>, what: &'static str },
    EditPrompt { text: Arc<str> },
    Reload,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Control {
    pub rect: Rect,
    pub kind: ControlKind,
}

#[derive(Clone, Debug, Default)]
pub struct MessageLayout {
    pub height: i32,
    pub decor: Vec<Decor>,
    pub lines: Vec<TextLine>,
    pub controls: Vec<Control>,
}

impl MessageLayout {
    pub fn hit_control(&self, x: i32, y: i32) -> Option<&Control> {
        self.controls.iter().rev().find(|c| c.rect.contains(x, y))
    }

    pub fn hit_selectable_line(&self, y: i32) -> Option<&TextLine> {
        self.lines
            .iter()
            .find(|line| line.selectable.is_some() && y >= line.y && y < line.y + line.height)
    }
}

/// A selection endpoint. Character offsets are Unicode scalar indices within
/// the concatenated text of a selectable visual line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionPoint {
    pub msg_id: String,
    pub block: usize,
    pub line: usize,
    pub ch: usize,
}

/// A selection endpoint resolved into document order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SelPos {
    pub msg_idx: usize,
    pub block: usize,
    pub line: usize,
    pub ch: usize,
}

impl SelPos {
    pub fn line_key(&self) -> (usize, usize, usize) {
        (self.msg_idx, self.block, self.line)
    }
}

/// Normalize anchor/cursor into ordered endpoints, or `None` for an empty or
/// stale selection (e.g. a message that disappeared on refresh).
pub fn normalize_selection(
    anchor: &SelectionPoint,
    cursor: &SelectionPoint,
    order: &HashMap<String, usize>,
) -> Option<(SelPos, SelPos)> {
    let a = SelPos {
        msg_idx: *order.get(&anchor.msg_id)?,
        block: anchor.block,
        line: anchor.line,
        ch: anchor.ch,
    };
    let b = SelPos {
        msg_idx: *order.get(&cursor.msg_id)?,
        block: cursor.block,
        line: cursor.line,
        ch: cursor.ch,
    };
    if a == b {
        return None;
    }
    Some(if a <= b { (a, b) } else { (b, a) })
}

/// Character range `[start, end)` selected on one visual line, if any.
pub fn selected_range_on_line(
    line_pos: SelPos,
    line: &TextLine,
    start: SelPos,
    end: SelPos,
) -> Option<(usize, usize)> {
    let chars = line.char_count();
    let key = line_pos.line_key();
    let start_key = start.line_key();
    let end_key = end.line_key();
    if key < start_key || key > end_key {
        return None;
    }
    let start_ch = if key == start_key { start.ch } else { 0 };
    let end_ch = if key == end_key { end.ch } else { chars };
    let start_ch = start_ch.min(chars);
    let end_ch = end_ch.min(chars);
    (end_ch > start_ch).then_some((start_ch, end_ch))
}

/// Character index nearest `x` (relative to the line's left edge).
///
/// Uses the backend's shaped width for each prefix of the run rather than
/// summing per-character advances, matching the glyph positions the canvas
/// actually draws (kerning/ligature-aware) and avoiding selection drift.
pub fn line_char_offset_at_x(line: &TextLine, x: i32, metrics: &mut dyn TextMetrics) -> usize {
    if x <= 0 {
        return 0;
    }
    let mut base_chars = 0usize;
    for run in &line.runs {
        if run.text.is_empty() {
            continue;
        }
        let run_x = run.x.saturating_sub(line.x);
        let run_w = metrics.width(run.font, &run.text).max(0);
        let run_end = run_x.saturating_add(run_w);
        let chars = run.text.chars().count();
        if x < run_x {
            return base_chars;
        }
        if x >= run_end {
            base_chars += chars;
            continue;
        }
        let dx = x - run_x;
        let mut boundaries: Vec<usize> = run.text.char_indices().map(|(i, _)| i).collect();
        boundaries.push(run.text.len());
        let total_chars = boundaries.len() - 1;
        let mut lo = 0usize;
        let mut hi = total_chars;
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let prefix_w = metrics.width(run.font, &run.text[..boundaries[mid]]).max(0);
            if prefix_w <= dx {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        if lo < total_chars {
            let w_lo = metrics.width(run.font, &run.text[..boundaries[lo]]).max(0);
            let w_next = metrics
                .width(run.font, &run.text[..boundaries[lo + 1]])
                .max(0);
            if dx - w_lo > w_next - dx {
                lo += 1;
            }
        }
        return base_chars + lo;
    }
    base_chars
}

/// X offset relative to the line's left edge for a character boundary.
pub fn line_x_for_char(line: &TextLine, char_offset: usize, metrics: &mut dyn TextMetrics) -> i32 {
    let mut remaining = char_offset;
    for run in &line.runs {
        if run.text.is_empty() {
            continue;
        }
        let run_x = run.x.saturating_sub(line.x);
        let chars = run.text.chars().count();
        if remaining <= chars {
            let prefix = if remaining == 0 {
                ""
            } else {
                run.text
                    .char_indices()
                    .nth(remaining)
                    .map(|(i, _)| &run.text[..i])
                    .unwrap_or(&run.text)
            };
            return run_x + metrics.width(run.font, prefix).max(0);
        }
        remaining -= chars;
    }
    line.width
}

/// Layout options that affect fold-dependent geometry.
pub struct LayoutOptions<'a> {
    pub width: i32,
    pub expanded: &'a HashSet<String>,
    /// Receive-time attachment snapshots keyed by user message id. When
    /// provided, layout never consults opencode-kit's mutable global store.
    pub attachments: Option<&'a HashMap<String, Vec<Attachment>>>,
}

/// Layout one canonical transcript message.
pub fn layout_message(
    message: &Message,
    options: &LayoutOptions<'_>,
    metrics: &mut dyn TextMetrics,
) -> MessageLayout {
    let width = options.width.max(1);
    match message {
        Message::User { id, text } => {
            let global_files;
            let files: &[Attachment] = match options.attachments.and_then(|m| m.get(id)) {
                Some(files) => files,
                None => {
                    global_files = opencode_kit::model::user_files(id);
                    &global_files
                }
            };
            layout_user_message(id, &text.as_cow(), files, width, metrics)
        }
        Message::Assistant(assistant) => {
            layout_assistant_message(assistant, width, options.expanded, metrics)
        }
        Message::Note {
            id,
            text,
            failed,
            step,
        } => layout_note_message(id, text, *failed, step, width, options.expanded, metrics),
        Message::Compaction(compaction) => layout_compaction_message(compaction, width, metrics),
        Message::Notice(notice) => layout_notice_message(notice, width, metrics),
    }
}

// ── Shared layout helpers ─────────────────────────────────────────────────

fn margin_for(width: i32) -> i32 {
    if width >= 240 {
        CARD_MARGIN
    } else if width >= 24 {
        4
    } else {
        0
    }
}

fn pad_for(card_w: i32) -> i32 {
    if card_w >= 360 {
        14
    } else if card_w >= 160 {
        10
    } else if card_w >= 60 {
        6
    } else if card_w >= 16 {
        2
    } else {
        0
    }
}

/// Compact transcript-redesign line boxes: 20px body/code leading (code is
/// ~20px per line as in the mock), 16px small labels/footer, and ~22px
/// regular-weight headings. Taking `max(metrics_height, target)` keeps larger
/// OS/high-contrast metrics readable without bloating the mock scale.
fn line_height_for(metrics: &mut dyn TextMetrics, style: FontStyle) -> i32 {
    let measured = metrics.font_metrics(style).height.max(1);
    match style {
        FontStyle::Body
        | FontStyle::BodyBold
        | FontStyle::BodyItalic
        | FontStyle::BodyBoldItalic => measured.max(20),
        FontStyle::Code | FontStyle::CodeBold => measured.max(20),
        FontStyle::Small
        | FontStyle::SmallBold
        | FontStyle::SmallItalic
        | FontStyle::SmallBoldItalic
        | FontStyle::Meta => measured.max(16),
        FontStyle::H1 => measured.max(24),
        FontStyle::H2 | FontStyle::H3 => measured.max(22),
    }
}

fn push_icon(out: &mut MessageLayout, icon: Icon, rect: Rect, role: PaletteRole, max_right: i32) {
    if rect.width > 0 && rect.height > 0 && rect.x >= 0 && rect.y >= 0 && rect.right() <= max_right
    {
        out.decor.push(Decor::Icon { rect, icon, role });
    }
}

fn panel(rect: Rect, radius: i32, fill: Option<PaletteRole>, border: Option<PaletteRole>) -> Decor {
    Decor::Panel {
        rect,
        radius,
        fill,
        border,
    }
}

fn add_spans_line(
    out: &mut MessageLayout,
    metrics: &mut dyn TextMetrics,
    x: i32,
    y: i32,
    spans: &[StyledText],
    base_font: FontStyle,
) -> i32 {
    let fm = metrics.font_metrics(base_font);
    let line_h = line_height_for(metrics, base_font);
    let mut runs = Vec::new();
    let mut cx = x;
    let mut width = 0i32;
    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        let w = metrics.width(span.font, &span.text);
        runs.push(TextRun {
            x: cx,
            text: span.text.clone(),
            font: span.font,
            role: span.role,
            background: span.background,
            underline: span.underline,
            width: w,
        });
        cx += w;
        width += w;
    }
    out.lines.push(TextLine {
        x,
        y,
        height: line_h,
        ascent: fm.ascent,
        width,
        runs,
        wraps_from_prev: false,
        selectable: None,
    });
    line_h
}

fn cap_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let mut out: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        out.push_str(" … [truncated]");
    }
    out
}

fn cap_line_chars(line: &str, max_chars: usize) -> Cow<'_, str> {
    match line.char_indices().nth(max_chars) {
        None => Cow::Borrowed(line),
        Some((idx, _)) => {
            let mut out = line[..idx].to_string();
            out.push_str(" … [truncated]");
            Cow::Owned(out)
        }
    }
}

fn cap_styled_spans(
    spans: &[StyledText],
    max_chars: usize,
    marker_font: FontStyle,
    marker_role: PaletteRole,
) -> Vec<StyledText> {
    let total_chars: usize = spans.iter().map(|s| s.text.chars().count()).sum();
    if total_chars <= max_chars {
        return spans.to_vec();
    }
    let mut out = Vec::new();
    let mut remaining = max_chars;
    for span in spans {
        if remaining == 0 {
            break;
        }
        let count = span.text.chars().count();
        if count <= remaining {
            out.push(span.clone());
            remaining -= count;
        } else {
            let text: String = span.text.chars().take(remaining).collect();
            let mut clipped = span.clone();
            clipped.text = text;
            out.push(clipped);
            remaining = 0;
        }
    }
    out.push(StyledText::new(" … [truncated]", marker_font, marker_role));
    out
}

fn cap_wrapped_lines(mut wrapped: Vec<WrappedLine>, max_lines: usize) -> (Vec<WrappedLine>, usize) {
    let hidden = wrapped.len().saturating_sub(max_lines);
    if hidden > 0 {
        wrapped.truncate(max_lines);
    }
    (wrapped, hidden)
}

fn push_wrapped_lines(
    out: &mut MessageLayout,
    metrics: &mut dyn TextMetrics,
    wrapped: Vec<WrappedLine>,
    x: i32,
    start_y: i32,
    base_font: FontStyle,
    selectable_block: Option<usize>,
) -> (i32, i32) {
    let fm = metrics.font_metrics(base_font);
    let line_h = line_height_for(metrics, base_font);
    let mut y = start_y;
    let mut max_width = 0i32;
    let (wrapped, hidden) = cap_wrapped_lines(wrapped, MAX_BLOCK_VISUAL_LINES);
    let shown = wrapped.len();
    for (line_index, wline) in wrapped.into_iter().enumerate() {
        let mut runs = Vec::new();
        let mut cx = x;
        for run in &wline.runs {
            if run.text.is_empty() {
                continue;
            }
            let w = metrics.width(run.font, &run.text);
            runs.push(TextRun {
                x: cx,
                text: run.text.clone(),
                font: run.font,
                role: run.role,
                background: run.background,
                underline: run.underline,
                width: w,
            });
            cx += w;
        }
        let width = (cx - x).max(0);
        max_width = max_width.max(width);
        out.lines.push(TextLine {
            x,
            y,
            height: line_h,
            ascent: fm.ascent,
            width,
            runs,
            wraps_from_prev: wline.wraps_from_prev,
            selectable: selectable_block.map(|block| SelectableRef {
                block,
                line: line_index,
            }),
        });
        y += line_h;
    }
    if hidden > 0 {
        let msg = format!("… {hidden} more wrapped line(s) truncated");
        let marker_font = FontStyle::SmallItalic;
        let mfm = metrics.font_metrics(marker_font);
        let mh = line_height_for(metrics, marker_font);
        let w = metrics.width(marker_font, &msg);
        out.lines.push(TextLine {
            x,
            y,
            height: mh,
            ascent: mfm.ascent,
            width: w,
            runs: vec![TextRun {
                x,
                text: msg,
                font: marker_font,
                role: PaletteRole::TextFaint,
                background: None,
                underline: false,
                width: w,
            }],
            wraps_from_prev: false,
            selectable: None,
        });
        max_width = max_width.max(w);
        y += mh;
    }
    let _ = shown;
    (y - start_y, max_width)
}

fn layout_wrapped_block(
    out: &mut MessageLayout,
    next_block: &mut usize,
    metrics: &mut dyn TextMetrics,
    spans: &[StyledText],
    x: i32,
    y: i32,
    width: i32,
    base_font: FontStyle,
    selectable: bool,
) -> (i32, i32) {
    let wrap_width = width.max(1);
    let capped = cap_styled_spans(
        spans,
        MAX_BLOCK_CHARS,
        base_font.italic(),
        PaletteRole::TextFaint,
    );
    let wrapped = wrap_styled(&capped, wrap_width, metrics);
    let block = if selectable {
        let b = *next_block;
        *next_block += 1;
        Some(b)
    } else {
        None
    };
    push_wrapped_lines(out, metrics, wrapped, x, y, base_font, block)
}

fn button_size(label: &str, icon: Option<Icon>, metrics: &mut dyn TextMetrics) -> (i32, i32) {
    let fm = metrics.font_metrics(FontStyle::Small);
    let tw = metrics.width(FontStyle::Small, label);
    let icon_w = if icon.is_some() {
        ICON_SMALL + BUTTON_ICON_GAP
    } else {
        0
    };
    (
        tw + icon_w + BUTTON_PAD_X * 2,
        (fm.height + 10).max(26),
    )
}

#[allow(clippy::too_many_arguments)]
fn add_button_control(
    out: &mut MessageLayout,
    metrics: &mut dyn TextMetrics,
    x: i32,
    y: i32,
    label: &str,
    icon: Option<Icon>,
    kind: ControlKind,
    text_role: PaletteRole,
    icon_role: PaletteRole,
    font: FontStyle,
    max_right: i32,
) -> (i32, i32) {
    let fm = metrics.font_metrics(font);
    let tw = metrics.width(font, label);
    let icon_w = if icon.is_some() {
        ICON_SMALL + BUTTON_ICON_GAP
    } else {
        0
    };
    let w = tw + icon_w + BUTTON_PAD_X * 2;
    let h = (fm.height + 10).max(26);
    if x < 0 || x.saturating_add(w) > max_right || w <= 0 {
        return (w, h);
    }
    let rect = Rect::new(x, y, w, h);
    out.decor.push(panel(
        rect,
        7,
        Some(PaletteRole::ControlBg),
        Some(PaletteRole::ControlBorder),
    ));
    let mut text_x = x + BUTTON_PAD_X;
    if let Some(icon) = icon {
        let irect = Rect::new(
            x + BUTTON_PAD_X,
            y + (h - ICON_SMALL).max(0) / 2,
            ICON_SMALL,
            ICON_SMALL,
        );
        push_icon(out, icon, irect, icon_role, max_right);
        text_x += ICON_SMALL + BUTTON_ICON_GAP;
    }
    add_spans_line(
        out,
        metrics,
        text_x,
        y + (h - fm.height).max(0) / 2,
        &[StyledText::new(label, font, text_role)],
        font,
    );
    out.controls.push(Control { rect, kind });
    (w, h)
}

fn styled_from_inline(
    spans: &[InlineSpan],
    base_font: FontStyle,
    base_role: PaletteRole,
    _code_role: PaletteRole,
    inline_code_role: PaletteRole,
) -> Vec<StyledText> {
    spans
        .iter()
        .map(|span| match span.style {
            InlineStyle::Plain => StyledText::new(span.text.clone(), base_font, base_role),
            InlineStyle::Bold => StyledText::new(span.text.clone(), base_font.bold(), base_role),
            InlineStyle::Italic => {
                StyledText::new(span.text.clone(), base_font.italic(), base_role)
            }
            InlineStyle::BoldItalic => {
                StyledText::new(span.text.clone(), base_font.bold_italic(), base_role)
            }
            InlineStyle::Code => StyledText {
                text: span.text.clone(),
                font: FontStyle::Code,
                role: inline_code_role,
                background: Some(PaletteRole::InlineCodeBg),
                underline: false,
            },
            InlineStyle::Strike => StyledText {
                text: span.text.clone(),
                font: base_font,
                role: base_role,
                background: None,
                underline: true,
            },
            InlineStyle::Link => StyledText {
                text: span.text.clone(),
                font: base_font,
                role: PaletteRole::AccentLabel,
                background: None,
                underline: true,
            },
        })
        .collect()
}

fn layout_markdown_blocks(
    out: &mut MessageLayout,
    next_block: &mut usize,
    metrics: &mut dyn TextMetrics,
    blocks: &[MarkdownBlock],
    x: i32,
    start_y: i32,
    width: i32,
    base_font: FontStyle,
    base_role: PaletteRole,
    code_role: PaletteRole,
    inline_code_role: PaletteRole,
) -> i32 {
    let width = width.max(1);
    let mut y = start_y;
    let mut first = true;
    let shown_blocks = blocks.len().min(MAX_MARKDOWN_BLOCKS);
    let mut truncated_blocks = false;
    let mut prev_was_code = false;
    let mut prev_was_heading = false;
    let mut prev_was_quote = false;

    for (block_idx, block) in blocks.iter().enumerate() {
        if block_idx >= shown_blocks {
            truncated_blocks = true;
            break;
        }
        let is_code = matches!(block, MarkdownBlock::Code { .. });
        let is_heading = matches!(block, MarkdownBlock::Heading { .. });
        let is_quote = matches!(block, MarkdownBlock::Quote { .. });
        match block {
            MarkdownBlock::Heading { level, spans } => {
                if !first {
                    y += 8;
                }
                let font = match level {
                    1 => FontStyle::H1,
                    2 => FontStyle::H2,
                    3 => FontStyle::H3,
                    _ => FontStyle::SmallBold,
                };
                let styled =
                    styled_from_inline(spans, font, base_role, code_role, inline_code_role);
                let (h, _) = layout_wrapped_block(
                    out, next_block, metrics, &styled, x, y, width, font, true,
                );
                y += h + 2;
                first = false;
            }
            MarkdownBlock::Paragraph { spans } => {
                if !first {
                    // Measured mock rhythm: heading→body 13px total after
                    // heading's own 2px trailing gap, quote→body 12px split
                    // across the quote's 5px trailing gap, code→footer 12px.
                    y += if prev_was_heading {
                        11
                    } else if prev_was_code {
                        12
                    } else if prev_was_quote {
                        7
                    } else {
                        8
                    };
                }
                // The mock's post-code footer paragraph is smaller muted
                // text (11px), while inline body paragraphs stay 13px.
                let footer_after_code = prev_was_code && base_role == PaletteRole::Text;
                let paragraph_font = if footer_after_code {
                    FontStyle::Small
                } else {
                    base_font
                };
                let paragraph_role = if prev_was_code {
                    match base_role {
                        PaletteRole::Text => PaletteRole::TextMuted,
                        PaletteRole::UserText => PaletteRole::UserMuted,
                        other => other,
                    }
                } else {
                    base_role
                };
                let paragraph_inline_role = if prev_was_code {
                    match base_role {
                        PaletteRole::Text => PaletteRole::TextMuted,
                        PaletteRole::UserText => PaletteRole::UserMuted,
                        _ => inline_code_role,
                    }
                } else {
                    inline_code_role
                };
                let styled = styled_from_inline(
                    spans,
                    paragraph_font,
                    paragraph_role,
                    code_role,
                    paragraph_inline_role,
                );
                let (h, _) = layout_wrapped_block(
                    out,
                    next_block,
                    metrics,
                    &styled,
                    x,
                    y,
                    width,
                    paragraph_font,
                    true,
                );
                y += h;
                first = false;
            }
            MarkdownBlock::ListItem {
                indent,
                marker,
                spans,
            } => {
                if !first {
                    y += 4;
                }
                let indent_px = (*indent).min(8) as i32 * 16;
                let x0 = x + indent_px;
                let w0 = (width - indent_px).max(8);
                let styled =
                    styled_from_inline(spans, base_font, base_role, code_role, inline_code_role);
                y += layout_marker_block(
                    out, next_block, metrics, marker, &styled, x0, y, w0, base_font,
                );
                first = false;
            }
            MarkdownBlock::Quote { spans } => {
                if !first {
                    y += 5;
                }
                let quote_role = match base_role {
                    PaletteRole::UserText => PaletteRole::UserMuted,
                    PaletteRole::ReasoningText => PaletteRole::ReasoningText,
                    _ => PaletteRole::TextMuted,
                };
                let styled =
                    styled_from_inline(spans, base_font, quote_role, code_role, inline_code_role);
                let inner_w = width.saturating_sub(16).max(1);
                let capped = cap_styled_spans(
                    &styled,
                    MAX_BLOCK_CHARS,
                    base_font.italic(),
                    PaletteRole::TextFaint,
                );
                let (wrapped, hidden) = cap_wrapped_lines(
                    wrap_styled(&capped, inner_w, metrics),
                    MAX_BLOCK_VISUAL_LINES,
                );
                let line_h = line_height_for(metrics, base_font);
                let base_h = (wrapped.len() as i32).saturating_mul(line_h);
                let marker = hidden > 0;
                let marker_font = FontStyle::SmallItalic;
                let marker_h = if marker {
                    line_height_for(metrics, marker_font)
                } else {
                    0
                };
                let h = base_h + marker_h;
                // Capsule-ended quote bar (rounded panel rather than a square
                // fill/rect).
                // 4px wide / radius-2 renders as a visible rounded capsule
                // on Qt at 1x (3px radius-2 clamped to square corners).
                out.decor.push(panel(
                    Rect::new(x, y + 1, 4.min(width).max(1), (h - 2).max(1)),
                    2,
                    Some(PaletteRole::Accent),
                    None,
                ));
                let block = *next_block;
                *next_block += 1;
                let text_offset = 10.min(width.saturating_sub(1));
                let (pushed_h, _) = push_wrapped_lines(
                    out,
                    metrics,
                    wrapped,
                    x + text_offset,
                    y,
                    base_font,
                    Some(block),
                );
                if marker {
                    add_spans_line(
                        out,
                        metrics,
                        x + text_offset,
                        y + pushed_h,
                        &[StyledText::new(
                            format!("… {hidden} more wrapped line(s) truncated"),
                            marker_font,
                            PaletteRole::TextFaint,
                        )],
                        marker_font,
                    );
                }
                y += h + 5;
                first = false;
            }
            MarkdownBlock::Code { language, code } => {
                if !first {
                    y += 7;
                }
                y += layout_code_block(out, next_block, metrics, x, y, width, language, code);
                first = false;
            }
            MarkdownBlock::Rule => {
                if !first {
                    y += 8;
                }
                out.decor.push(Decor::Line {
                    x1: x,
                    y1: y + 4,
                    x2: x + width,
                    y2: y + 4,
                    role: PaletteRole::Border,
                });
                y += 14;
                first = false;
            }
        }
        prev_was_code = is_code;
        prev_was_heading = is_heading;
        prev_was_quote = is_quote;
    }
    if truncated_blocks {
        if !first {
            y += 6;
        }
        let styled = vec![StyledText::new(
            "… more Markdown blocks truncated".to_string(),
            FontStyle::SmallItalic,
            PaletteRole::TextFaint,
        )];
        let mut dummy_block = usize::MAX;
        let (h, _) = layout_wrapped_block(
            out,
            &mut dummy_block,
            metrics,
            &styled,
            x,
            y,
            width,
            FontStyle::SmallItalic,
            false,
        );
        y += h;
    }
    (y - start_y).max(0)
}

fn layout_marker_block(
    out: &mut MessageLayout,
    next_block: &mut usize,
    metrics: &mut dyn TextMetrics,
    marker: &str,
    spans: &[StyledText],
    x: i32,
    y: i32,
    width: i32,
    base_font: FontStyle,
) -> i32 {
    let marker_text = format!("{marker} ");
    let marker_font = base_font.bold();
    let marker_w = metrics.width(marker_font, &marker_text);
    let content_x = x + marker_w;
    let inner_w = width.saturating_sub(marker_w).max(1);
    let capped = cap_styled_spans(
        spans,
        MAX_BLOCK_CHARS,
        base_font.italic(),
        PaletteRole::TextFaint,
    );
    let (wrapped, hidden) = cap_wrapped_lines(
        wrap_styled(&capped, inner_w, metrics),
        MAX_BLOCK_VISUAL_LINES,
    );
    let fm = metrics.font_metrics(base_font);
    let line_h = line_height_for(metrics, base_font);
    let block = *next_block;
    *next_block += 1;
    let mut cy = y;
    for (line_idx, wline) in wrapped.into_iter().enumerate() {
        let mut runs = Vec::new();
        let mut cx = x;
        let mut total_w = 0i32;
        if line_idx == 0 {
            let w = metrics.width(marker_font, &marker_text);
            runs.push(TextRun {
                x: cx,
                text: marker_text.clone(),
                font: marker_font,
                role: PaletteRole::AccentLabel,
                background: None,
                underline: false,
                width: w,
            });
            cx += w;
            total_w += w;
        } else {
            cx = content_x;
        }
        for run in &wline.runs {
            if run.text.is_empty() {
                continue;
            }
            let w = metrics.width(run.font, &run.text);
            runs.push(TextRun {
                x: cx,
                text: run.text.clone(),
                font: run.font,
                role: run.role,
                background: run.background,
                underline: run.underline,
                width: w,
            });
            cx += w;
            total_w += w;
        }
        out.lines.push(TextLine {
            x: if line_idx == 0 { x } else { content_x },
            y: cy,
            height: line_h,
            ascent: fm.ascent,
            width: total_w.max(0),
            runs,
            wraps_from_prev: wline.wraps_from_prev,
            selectable: Some(SelectableRef {
                block,
                line: line_idx,
            }),
        });
        cy += line_h;
    }
    if hidden > 0 {
        let msg = format!("… {hidden} more wrapped line(s) truncated");
        let marker_font = FontStyle::SmallItalic;
        let lh = add_spans_line(
            out,
            metrics,
            content_x,
            cy,
            &[StyledText::new(msg, marker_font, PaletteRole::TextFaint)],
            marker_font,
        );
        cy += lh;
    }
    cy - y
}

fn diff_class(line: &str, diff_mode: bool) -> (Option<PaletteRole>, PaletteRole) {
    if diff_mode {
        if line.starts_with("+++") || line.starts_with("---") {
            return (None, PaletteRole::CodeMuted);
        }
        if line.starts_with("@@") {
            return (Some(PaletteRole::DiffHunkBg), PaletteRole::DiffHunkText);
        }
        if line.starts_with('+') {
            return (Some(PaletteRole::DiffAddBg), PaletteRole::DiffAddText);
        }
        if line.starts_with('-') {
            return (Some(PaletteRole::DiffDelBg), PaletteRole::DiffDelText);
        }
    }
    (None, PaletteRole::CodeText)
}

fn looks_like_diff(text: &str) -> bool {
    text.lines().take(60).any(|line| {
        line.starts_with("@@")
            || line.starts_with("diff --git")
            || line.starts_with("+++ ")
            || line.starts_with("--- ")
    })
}

fn take_display_lines(text: &str, max_lines: usize) -> (Vec<&str>, bool) {
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    if trimmed.is_empty() {
        return (Vec::new(), false);
    }
    let mut lines = Vec::new();
    let mut iter = trimmed.split('\n');
    for _ in 0..max_lines {
        let Some(raw) = iter.next() else {
            return (lines, false);
        };
        lines.push(raw.strip_suffix('\r').unwrap_or(raw));
    }
    // Only peek one extra line; huge output does not need a full count scan.
    let has_more = iter.next().is_some();
    (lines, has_more)
}

fn syntax_keyword(word: &str) -> bool {
    matches!(
        word,
        "fn" | "let"
            | "mut"
            | "pub"
            | "use"
            | "impl"
            | "struct"
            | "enum"
            | "match"
            | "if"
            | "else"
            | "for"
            | "in"
            | "while"
            | "loop"
            | "return"
            | "const"
            | "static"
            | "async"
            | "await"
            | "move"
            | "where"
            | "mod"
            | "trait"
            | "type"
            | "unsafe"
            | "true"
            | "false"
            | "self"
            | "Self"
            | "None"
            | "Some"
            | "Ok"
            | "Err"
            | "def"
            | "class"
            | "import"
            | "from"
            | "as"
            | "with"
            | "lambda"
            | "function"
            | "var"
            | "new"
            | "null"
            | "True"
            | "False"
            | "export"
            | "default"
            | "package"
            | "interface"
            | "extends"
            | "throws"
            | "void"
            | "int"
            | "bool"
    )
}

fn push_segment(out: &mut Vec<(String, PaletteRole)>, text: &str, role: PaletteRole) {
    if text.is_empty() {
        return;
    }
    if let Some((last, last_role)) = out.last_mut()
        && *last_role == role
    {
        last.push_str(text);
        return;
    }
    out.push((text.to_string(), role));
}

fn syntax_segments(
    line: &str,
    language: &str,
    base_role: PaletteRole,
    muted_role: PaletteRole,
) -> Vec<(String, PaletteRole)> {
    let lang = language.to_ascii_lowercase();
    let hash_comments = matches!(
        lang.as_str(),
        "py" | "python" | "sh" | "bash" | "shell" | "yaml" | "yml" | "toml" | "rb"
    );
    let slash_comments = matches!(
        lang.as_str(),
        "" | "rust"
            | "rs"
            | "c"
            | "cpp"
            | "c++"
            | "js"
            | "ts"
            | "javascript"
            | "typescript"
            | "go"
            | "java"
            | "swift"
            | "kt"
    ) || !hash_comments;
    let chars: Vec<char> = line.chars().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if slash_comments && ch == '/' && chars.get(i + 1) == Some(&'/') {
            push_segment(&mut out, &chars[i..].iter().collect::<String>(), muted_role);
            break;
        }
        if hash_comments && ch == '#' {
            push_segment(&mut out, &chars[i..].iter().collect::<String>(), muted_role);
            break;
        }
        if ch == '"' || ch == '\'' || ch == '`' {
            let quote = ch;
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 2;
                    continue;
                }
                if chars[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            push_segment(
                &mut out,
                &chars[start..i].iter().collect::<String>(),
                PaletteRole::CodeString,
            );
            continue;
        }
        if ch.is_ascii_alphanumeric() || ch == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let role = if syntax_keyword(&word) {
                PaletteRole::CodeKeyword
            } else {
                base_role
            };
            push_segment(&mut out, &word, role);
            continue;
        }
        // Punctuation/whitespace: treat some operators as muted accents.
        let start = i;
        i += 1;
        while i < chars.len() {
            let c = chars[i];
            if c == '"' || c == '\'' || c == '`' || c == '_' || c.is_ascii_alphanumeric() {
                break;
            }
            if slash_comments && c == '/' && chars.get(i + 1) == Some(&'/') {
                break;
            }
            if hash_comments && c == '#' {
                break;
            }
            i += 1;
        }
        let text: String = chars[start..i].iter().collect();
        push_segment(&mut out, &text, base_role);
    }
    if out.is_empty() {
        out.push((String::new(), base_role));
    }
    out
}

fn wrap_code_runs(
    segments: &[(String, PaletteRole)],
    max_width: i32,
    metrics: &mut dyn TextMetrics,
) -> Vec<WrappedLine> {
    let max_width = max_width.max(1);
    let font = FontStyle::Code;
    let mut lines = Vec::new();
    let mut runs: Vec<StyledText> = Vec::new();
    let mut width = 0i32;
    let mut wraps_from_prev = false;
    let mut buf = [0u8; 4];
    let flush =
        |lines: &mut Vec<WrappedLine>, runs: &mut Vec<StyledText>, width: &mut i32, wraps: bool| {
            lines.push(WrappedLine {
                runs: std::mem::take(runs),
                width: *width,
                wraps_from_prev: wraps,
            });
            *width = 0;
        };
    for (text, role) in segments {
        for ch in text.chars() {
            let s = ch.encode_utf8(&mut buf);
            let w = metrics.width(font, s).max(1);
            if width > 0 && width + w > max_width {
                flush(&mut lines, &mut runs, &mut width, wraps_from_prev);
                wraps_from_prev = true;
            }
            if let Some(last) = runs.last_mut()
                && last.role == *role
                && last.font == font
            {
                last.text.push(ch);
            } else {
                runs.push(StyledText::new(ch.to_string(), font, *role));
            }
            width += w;
        }
    }
    if !runs.is_empty() || lines.is_empty() {
        flush(&mut lines, &mut runs, &mut width, wraps_from_prev);
    }
    lines
}

/// Layout preformatted lines (code/diff/tool output) without the outer panel.
#[allow(clippy::too_many_arguments)]
fn layout_preformatted_lines(
    out: &mut MessageLayout,
    next_block: &mut usize,
    metrics: &mut dyn TextMetrics,
    x: i32,
    start_y: i32,
    width: i32,
    text: &str,
    language: &str,
    diff_mode: bool,
    max_lines: usize,
    base_role: PaletteRole,
    muted_role: PaletteRole,
) -> i32 {
    let width = width.max(1);
    let code_fm = metrics.font_metrics(FontStyle::Code);
    let line_h = line_height_for(metrics, FontStyle::Code);
    let (lines, more_logical) = take_display_lines(text, max_lines);
    if lines.is_empty() {
        return 0;
    }
    let block = *next_block;
    *next_block += 1;
    let mut y = start_y;
    let mut line_index = 0usize;
    let mut visual_budget = MAX_PREFORMATTED_VISUAL_LINES;
    let mut line_truncated = false;
    let mut visual_truncated = false;
    let highlight_language = !diff_mode && !language.trim().is_empty();
    for logical in lines {
        if visual_budget == 0 {
            visual_truncated = true;
            break;
        }
        let (bg, role) = diff_class(logical, diff_mode);
        let role = if role == PaletteRole::CodeText && base_role != PaletteRole::CodeText {
            base_role
        } else {
            role
        };
        let display = cap_line_chars(logical, MAX_PREFORMATTED_LINE_CHARS);
        if matches!(display, Cow::Owned(_)) {
            line_truncated = true;
        }
        let mut wrapped = if diff_mode {
            wrap_code_line(&display, width, FontStyle::Code, role, metrics)
        } else if highlight_language {
            let segments = syntax_segments(&display, language, role, muted_role);
            wrap_code_runs(&segments, width, metrics)
        } else {
            wrap_code_line(&display, width, FontStyle::Code, role, metrics)
        };
        if wrapped.len() > visual_budget {
            wrapped.truncate(visual_budget);
            visual_truncated = true;
        }
        let strip_pad = if diff_mode && width >= 16 && x >= 4 {
            4
        } else {
            0
        };
        for wline in wrapped {
            if let Some(bg) = bg {
                let strip_x = x.saturating_sub(strip_pad);
                out.decor.push(Decor::Fill {
                    rect: Rect::new(strip_x, y, width.saturating_add(strip_pad * 2), line_h),
                    role: bg,
                });
            }
            let mut runs = Vec::new();
            let mut cx = x;
            for run in &wline.runs {
                if run.text.is_empty() {
                    continue;
                }
                let w = metrics.width(run.font, &run.text);
                runs.push(TextRun {
                    x: cx,
                    text: run.text.clone(),
                    font: run.font,
                    role: run.role,
                    background: run.background,
                    underline: run.underline,
                    width: w,
                });
                cx = cx.saturating_add(w);
            }
            out.lines.push(TextLine {
                x,
                y,
                height: line_h,
                ascent: code_fm.ascent,
                width: cx.saturating_sub(x),
                runs,
                wraps_from_prev: wline.wraps_from_prev,
                selectable: Some(SelectableRef {
                    block,
                    line: line_index,
                }),
            });
            line_index += 1;
            visual_budget = visual_budget.saturating_sub(1);
            y += line_h;
        }
        if visual_truncated {
            break;
        }
    }
    let truncated_note = if visual_truncated || line_truncated {
        Some("… output truncated for display (Copy copies all)".to_string())
    } else if more_logical {
        Some("… more lines hidden for display (Copy copies all)".to_string())
    } else {
        None
    };
    if let Some(msg) = truncated_note {
        let small = metrics.font_metrics(FontStyle::SmallItalic);
        let lh = line_height_for(metrics, FontStyle::SmallItalic);
        let w = metrics.width(FontStyle::SmallItalic, &msg);
        out.lines.push(TextLine {
            x,
            y,
            height: lh,
            ascent: small.ascent,
            width: w,
            runs: vec![TextRun {
                x,
                text: msg,
                font: FontStyle::SmallItalic,
                role: muted_role,
                background: None,
                underline: false,
                width: w,
            }],
            wraps_from_prev: false,
            selectable: None,
        });
        y += lh;
    }
    y - start_y
}

fn layout_code_block(
    out: &mut MessageLayout,
    next_block: &mut usize,
    metrics: &mut dyn TextMetrics,
    x: i32,
    y: i32,
    width: i32,
    language: &str,
    code: &str,
) -> i32 {
    let width = width.max(1);
    let header_h = if width >= 140 {
        28
    } else if width >= 48 {
        22
    } else {
        18
    };
    let pad_x = if width >= 100 {
        10
    } else if width >= 32 {
        6
    } else {
        0
    };
    let panel_idx = out.decor.len();
    out.decor.push(panel(
        Rect::new(x, y, width, header_h),
        CARD_RADIUS,
        Some(PaletteRole::CodeBg),
        Some(PaletteRole::CodeBorder),
    ));
    if width >= 2 {
        out.decor.push(panel(
            Rect::new(x + 1, y + 1, width - 2, (header_h - 1).max(1)),
            9.min(CARD_RADIUS),
            Some(PaletteRole::CodeHeaderBg),
            None,
        ));
        if header_h >= 12 && width >= 4 {
            out.decor.push(Decor::Fill {
                rect: Rect::new(x + 1, y + header_h - 8, width - 2, 8),
                role: PaletteRole::CodeHeaderBg,
            });
        }
    }

    let label_font = FontStyle::Small;
    let fm = metrics.font_metrics(label_font);
    let lang_label = if language.trim().is_empty() {
        "code".to_string()
    } else {
        cap_line_chars(language.trim(), 24).into_owned()
    };
    let (button_w, button_h) = button_size("Copy", Some(Icon::Copy), metrics);
    let edge_pad = if width >= 80 { 8 } else { 2 };
    let show_chip = width >= button_w.saturating_add(edge_pad * 2 + 24);
    let label_max = if show_chip {
        (x + width - edge_pad - button_w - 8 - (x + pad_x)).max(0)
    } else {
        width.saturating_sub(pad_x * 2).max(0)
    };
    let label = if label_max > 4 {
        ellipsize(&lang_label, label_font, label_max, metrics)
    } else {
        String::new()
    };
    if !label.is_empty() {
        add_spans_line(
            out,
            metrics,
            x + pad_x.min(width.saturating_sub(1)),
            y + (header_h - fm.height).max(0) / 2,
            &[StyledText::new(label, label_font, PaletteRole::CodeMuted)],
            label_font,
        );
    }
    if show_chip {
        let button_x = x + width - edge_pad - button_w;
        let button_y = y + (header_h - button_h).max(0) / 2;
        add_button_control(
            out,
            metrics,
            button_x,
            button_y,
            "Copy",
            Some(Icon::Copy),
            ControlKind::Copy {
                text: Arc::from(code),
                what: "code",
            },
            PaletteRole::ControlText,
            PaletteRole::TextMuted,
            FontStyle::Small,
            x + width,
        );
    }
    if width >= 2 {
        out.decor.push(Decor::Line {
            x1: x + 1,
            y1: y + header_h,
            x2: x + width - 1,
            y2: y + header_h,
            role: PaletteRole::CodeBorder,
        });
    }

    let diff_mode = language.eq_ignore_ascii_case("diff")
        || language.eq_ignore_ascii_case("patch")
        || looks_like_diff(code);
    let body_pad = if width >= 60 {
        7
    } else if width >= 24 {
        4
    } else {
        0
    };
    let code_y = y + header_h + body_pad;
    let body_h = layout_preformatted_lines(
        out,
        next_block,
        metrics,
        x + pad_x,
        code_y,
        width.saturating_sub(pad_x * 2).max(1),
        code,
        language,
        diff_mode,
        MAX_CODE_DISPLAY_LINES,
        PaletteRole::CodeText,
        PaletteRole::CodeMuted,
    );
    let final_h = header_h
        .saturating_add(body_pad)
        .saturating_add(body_h)
        .saturating_add(body_pad.max(6));
    if let Some(Decor::Panel { rect, .. }) = out.decor.get_mut(panel_idx) {
        rect.height = final_h;
    }
    final_h
}

/// Lay out a decoded image scaled down to fit `max_w` × `max_h` (never
/// upscaled), with a rounded border and a muted filename caption.
fn layout_image_block(
    out: &mut MessageLayout,
    metrics: &mut dyn TextMetrics,
    image: &DecodedImage,
    x: i32,
    y: i32,
    max_w: i32,
    max_h: i32,
    caption_role: PaletteRole,
) -> i32 {
    if max_w <= 8 || max_h <= 8 || image.width <= 0 || image.height <= 0 {
        return 0;
    }
    let scale = (max_w as f64 / image.width as f64)
        .min(max_h as f64 / image.height as f64)
        .min(1.0);
    let dw = ((image.width as f64 * scale).round() as i32).clamp(1, max_w);
    let dh = ((image.height as f64 * scale).round() as i32).clamp(1, max_h);
    let rect = Rect::new(x, y, dw, dh);
    out.decor.push(Decor::Image {
        rect,
        image: image.image.clone(),
    });
    // Square border: Canvas clip rectangles are axis-aligned, so a rounded
    // border would not mask the image's square pixels at the corners.
    out.decor
        .push(panel(rect, 0, None, Some(PaletteRole::Border)));
    let mut height = dh;
    let name = image.name.trim();
    if !name.is_empty() {
        let caption = ellipsize(name, FontStyle::Small, max_w.max(1), metrics);
        height += 4;
        height += add_spans_line(
            out,
            metrics,
            x,
            y + dh + 5,
            &[StyledText::new(caption, FontStyle::Small, caption_role)],
            FontStyle::Small,
        );
    }
    height
}

// ── User messages ─────────────────────────────────────────────────────────

fn layout_user_message(
    _id: &str,
    text: &str,
    files: &[Attachment],
    width: i32,
    metrics: &mut dyn TextMetrics,
) -> MessageLayout {
    let mut out = MessageLayout::default();
    let mut next_block = 0usize;
    let width = width.max(1);
    let margin = margin_for(width);
    let max_bubble = width.saturating_sub(margin * 2).max(1);
    let (pad_x, pad_y): (i32, i32) = if max_bubble >= 80 {
        (12, 10)
    } else if max_bubble >= 24 {
        (4, 2)
    } else if max_bubble >= 8 {
        (1, 1)
    } else {
        (0, 0)
    };
    let body_font = FontStyle::Body;
    let images: Vec<DecodedImage> = files.iter().filter_map(decode_attachment_cached).collect();

    // Estimate the bubble width from the longest natural content line.
    let mut natural = 0i32;
    for line in text.lines().take(120) {
        natural = natural.max(metrics.width(body_font, line));
    }
    for image in &images {
        natural = natural.max(image.width.min(260));
    }
    natural = natural.min(max_bubble);
    let copy_button = button_size("Copy", Some(Icon::Copy), metrics);
    let edit_button = button_size("Edit", Some(Icon::Edit), metrics);
    let header_font = FontStyle::SmallBold;
    let header_line_h = line_height_for(metrics, header_font);
    let header_label_w = metrics.width(header_font, "You");
    // Mock: compact right-weighted cards (~284px card width at the 940px
    // transcript width) with a measured metadata header and a small body.
    let min_content = if max_bubble >= 320 {
        260
    } else {
        120.min(max_bubble)
    };
    let desired = natural
        .max(min_content)
        .saturating_add(pad_x.saturating_mul(2));
    let bubble_w = desired.min(max_bubble).max(1);
    let bubble_x = if bubble_w >= width {
        0
    } else {
        (width - margin - bubble_w)
            .max(margin)
            .min(width - bubble_w)
    };
    let content_x = bubble_x + pad_x;
    let content_w = bubble_w.saturating_sub(pad_x * 2).max(1);
    let bubble_idx = out.decor.len();
    out.decor.push(panel(
        Rect::new(bubble_x, 0, bubble_w.max(1), 1),
        CARD_RADIUS,
        Some(PaletteRole::UserBg),
        Some(PaletteRole::UserBorder),
    ));

    let mut y = pad_y;
    let controls_w = copy_button
        .0
        .saturating_add(CONTROL_GAP)
        .saturating_add(edit_button.0);
    let inline_controls = content_w >= header_label_w.saturating_add(8).saturating_add(controls_w);
    let stacked_controls = !inline_controls && content_w >= controls_w;
    let row_h = if inline_controls {
        header_line_h.max(copy_button.1)
    } else {
        header_line_h
    };
    let header_y = y + (row_h - header_line_h).max(0) / 2;
    add_spans_line(
        &mut out,
        metrics,
        content_x,
        header_y,
        &[StyledText::new(
            "You",
            header_font,
            PaletteRole::AccentLabel,
        )],
        header_font,
    );
    let max_right = bubble_x + bubble_w;
    if inline_controls {
        let controls_y = y + (row_h - copy_button.1).max(0) / 2;
        let copy_x = content_x + content_w - controls_w;
        add_button_control(
            &mut out,
            metrics,
            copy_x,
            controls_y,
            "Copy",
            Some(Icon::Copy),
            ControlKind::Copy {
                text: Arc::from(text),
                what: "message",
            },
            PaletteRole::ControlText,
            PaletteRole::TextMuted,
            FontStyle::Small,
            max_right,
        );
        add_button_control(
            &mut out,
            metrics,
            copy_x + copy_button.0 + CONTROL_GAP,
            controls_y,
            "Edit",
            Some(Icon::Edit),
            ControlKind::EditPrompt {
                text: Arc::from(text),
            },
            PaletteRole::ControlText,
            PaletteRole::TextMuted,
            FontStyle::Small,
            max_right,
        );
        y += row_h + 8;
    } else if stacked_controls {
        let controls_y = y + header_line_h + 3;
        add_button_control(
            &mut out,
            metrics,
            content_x,
            controls_y,
            "Copy",
            Some(Icon::Copy),
            ControlKind::Copy {
                text: Arc::from(text),
                what: "message",
            },
            PaletteRole::ControlText,
            PaletteRole::TextMuted,
            FontStyle::Small,
            max_right,
        );
        add_button_control(
            &mut out,
            metrics,
            content_x + copy_button.0 + CONTROL_GAP,
            controls_y,
            "Edit",
            Some(Icon::Edit),
            ControlKind::EditPrompt {
                text: Arc::from(text),
            },
            PaletteRole::ControlText,
            PaletteRole::TextMuted,
            FontStyle::Small,
            max_right,
        );
        y = controls_y + copy_button.1 + 8;
    } else {
        y += row_h + 8;
    }

    // Cap display source BEFORE parsing (Copy still copies the full text).
    let display_source = cap_line_chars(text, MAX_USER_PARSE_CHARS);
    let blocks = parse_markdown(&display_source);
    if blocks.is_empty() && images.is_empty() {
        let styled = vec![StyledText::new(
            "(empty message)",
            FontStyle::BodyItalic,
            PaletteRole::UserMuted,
        )];
        let (h, _) = layout_wrapped_block(
            &mut out,
            &mut next_block,
            metrics,
            &styled,
            content_x,
            y,
            content_w,
            body_font,
            false,
        );
        y += h;
    } else if !blocks.is_empty() {
        let h = layout_markdown_blocks(
            &mut out,
            &mut next_block,
            metrics,
            &blocks,
            content_x,
            y,
            content_w,
            body_font,
            PaletteRole::UserText,
            PaletteRole::CodeText,
            PaletteRole::InlineCodeText,
        );
        y += h;
    }
    if content_w > 8 {
        for image in &images {
            if !blocks.is_empty() || y > pad_y {
                y += 8;
            }
            y += layout_image_block(
                &mut out,
                metrics,
                image,
                content_x,
                y,
                content_w,
                260,
                PaletteRole::UserMuted,
            );
        }
    }
    y += pad_y;

    if let Some(Decor::Panel { rect, .. }) = out.decor.get_mut(bubble_idx) {
        rect.height = y.max(1);
    }
    out.height = y.max(1);
    out
}

// ── Assistant messages ────────────────────────────────────────────────────

fn layout_assistant_message(
    assistant: &Assistant,
    width: i32,
    expanded: &HashSet<String>,
    metrics: &mut dyn TextMetrics,
) -> MessageLayout {
    let mut out = MessageLayout::default();
    let mut next_block = 0usize;
    let width = width.max(1);
    let margin = margin_for(width);
    let card_x = margin;
    let card_w = width.saturating_sub(margin * 2).max(1);
    // Measure-fit padding: at the 940px mock card width this gives a 916px
    // content box (12px horizontal padding, 14px vertical padding).
    let pad = pad_for(card_w);
    let pad_x = if card_w >= 360 { 12 } else { pad };
    let content_x = card_x + pad_x;
    let content_w = card_w.saturating_sub(pad_x * 2).max(1);
    let max_right = card_x + card_w;

    let has_tools = assistant.parts.iter().any(|p| matches!(p, Part::Tool(_)));
    let has_non_tool_content = assistant.parts.iter().any(|p| match p {
        Part::Reasoning { text, .. } => !text.is_blank(),
        Part::Text { text } => !text.is_blank(),
        Part::Tool(_) => false,
    });
    let render_card = assistant.error().is_some()
        || !assistant.changed().is_empty()
        || has_non_tool_content
        || !has_tools;

    let mut card_end = 0i32;
    if render_card {
        let card_idx = out.decor.len();
        out.decor.push(panel(
            Rect::new(card_x, 0, card_w, 1),
            CARD_RADIUS,
            Some(PaletteRole::AssistantBg),
            Some(PaletteRole::AssistantBorder),
        ));
        let mut y = pad;

        // Header: blue "Assistant" label left, subtle HH:MM metadata right.
        let header_font = FontStyle::SmallBold;
        let header_line_h = line_height_for(metrics, header_font);
        // The mock's header glyphs sit one pixel lower inside the same line
        // box so the label/timestamp align vertically with the card edge.
        let header_y = y + 1;
        add_spans_line(
            &mut out,
            metrics,
            content_x,
            header_y,
            &[StyledText::new(
                "Assistant",
                header_font,
                PaletteRole::AccentLabel,
            )],
            header_font,
        );
        let right_label = crate::timefmt::format_hhmm(assistant.created);
        let small_line_h = line_height_for(metrics, FontStyle::Small);
        if let Some(ts) = right_label {
            let ts_w = metrics.width(FontStyle::Small, &ts);
            if content_w > ts_w + 12 {
                add_spans_line(
                    &mut out,
                    metrics,
                    content_x + content_w - ts_w,
                    header_y + (header_line_h - small_line_h).max(0) / 2,
                    &[StyledText::new(
                        ts,
                        FontStyle::Small,
                        PaletteRole::TextSubtle,
                    )],
                    FontStyle::Small,
                );
            }
        } else if assistant.completed.is_none() && !assistant.has_error() {
            let status = "generating…";
            let sw = metrics.width(FontStyle::Small, status);
            if content_w > sw + 12 {
                add_spans_line(
                    &mut out,
                    metrics,
                    content_x + content_w - sw,
                    header_y + (header_line_h - small_line_h).max(0) / 2,
                    &[StyledText::new(
                        status,
                        FontStyle::Small,
                        PaletteRole::TextSubtle,
                    )],
                    FontStyle::Small,
                );
            }
        }
        let header_gap = if card_w >= 360 { 15 } else { 10 };
        y += header_line_h + header_gap;

        let mut rendered_any = false;
        let mut first_part = true;

        for (part_idx, part) in assistant.parts.iter().enumerate() {
            match part {
                Part::Reasoning { text, .. } => {
                    if text.is_blank() {
                        continue;
                    }
                    let key = format!("{}:r{}", assistant.id, part_idx);
                    if !first_part {
                        y += 8;
                    }
                    let block = layout_reasoning_block(
                        &mut out,
                        &mut next_block,
                        metrics,
                        content_x,
                        y,
                        content_w,
                        &key,
                        text,
                        expanded.contains(&key),
                    );
                    if block > 0 {
                        y += block;
                        rendered_any = true;
                        first_part = false;
                    }
                }
                Part::Text { text } => {
                    let src = text.as_cow();
                    let display_source = cap_line_chars(&src, MAX_ASSISTANT_PARSE_CHARS);
                    let blocks = parse_markdown(&display_source);
                    if !blocks.is_empty() {
                        if !first_part {
                            y += 8;
                        }
                        let h = layout_markdown_blocks(
                            &mut out,
                            &mut next_block,
                            metrics,
                            &blocks,
                            content_x,
                            y,
                            content_w,
                            FontStyle::Body,
                            PaletteRole::Text,
                            PaletteRole::CodeText,
                            PaletteRole::InlineCodeText,
                        );
                        if h > 0 {
                            y += h;
                            rendered_any = true;
                            first_part = false;
                        }
                    }
                }
                Part::Tool(_) => {}
            }
        }

        if let Some(error) = assistant.error() {
            if !first_part {
                y += 8;
            }
            let mut msg = error.to_string();
            if let Some(failure) = assistant.failure() {
                let mut suffix = String::new();
                if !failure.kind.is_empty() {
                    suffix.push_str(&format!(" [{}]", failure.kind));
                }
                if let Some(status) = failure.status {
                    suffix.push_str(&format!(" (HTTP {status})"));
                }
                msg.push_str(&suffix);
                if let Some(body) = &failure.body {
                    let body = body.trim();
                    if !body.is_empty() {
                        let clipped: String = body.chars().take(600).collect();
                        msg.push_str("\n\n");
                        msg.push_str(&clipped);
                    }
                }
            }
            let panel_idx = out.decor.len();
            out.decor.push(panel(
                Rect::new(content_x, y, content_w, 1),
                8,
                Some(PaletteRole::ErrorBg),
                Some(PaletteRole::ErrorBorder),
            ));
            let pad_err = if content_w >= 80 {
                12
            } else if content_w >= 24 {
                4
            } else {
                0
            };
            let show_icon = content_w >= 80;
            let icon_x = content_x + pad_err;
            let icon_y = y + pad_err;
            if show_icon {
                push_icon(
                    &mut out,
                    Icon::AlertCircle,
                    Rect::new(icon_x, icon_y + 1, ICON_MEDIUM, ICON_MEDIUM),
                    PaletteRole::ErrorIcon,
                    max_right,
                );
            }
            let text_x = content_x + pad_err + if show_icon { ICON_MEDIUM + 8 } else { 0 };
            let text_w = (content_x + content_w - pad_err - text_x).max(1);
            let label_font = FontStyle::SmallBold;
            let lfm = metrics.font_metrics(label_font);
            let button = button_size("Copy", Some(Icon::Copy), metrics);
            let show_copy = text_w >= button.0 + 64;
            let label_max = if show_copy {
                text_w.saturating_sub(button.0 + 10).max(4)
            } else {
                text_w.max(4)
            };
            let label = ellipsize("Response failed", label_font, label_max, metrics);
            add_spans_line(
                &mut out,
                metrics,
                text_x,
                y + (pad_err + (ICON_MEDIUM - lfm.height).max(0) / 2),
                &[StyledText::new(label, label_font, PaletteRole::ErrorText)],
                label_font,
            );
            if show_copy {
                add_button_control(
                    &mut out,
                    metrics,
                    content_x + content_w - pad_err - button.0,
                    y + pad_err - 2,
                    "Copy",
                    Some(Icon::Copy),
                    ControlKind::Copy {
                        text: Arc::from(msg.as_str()),
                        what: "error",
                    },
                    PaletteRole::ErrorText,
                    PaletteRole::TextMuted,
                    FontStyle::Small,
                    max_right,
                );
            }
            let body_y = y + pad_err + line_height_for(metrics, label_font) + 2;
            let styled = vec![StyledText::new(
                msg,
                FontStyle::Body,
                PaletteRole::ErrorText,
            )];
            let (h, _) = layout_wrapped_block(
                &mut out,
                &mut next_block,
                metrics,
                &styled,
                text_x,
                body_y,
                text_w,
                FontStyle::Body,
                true,
            );
            let final_h = (body_y + h + pad_err)
                .saturating_sub(y)
                .max(ICON_MEDIUM + pad_err * 2);
            if let Some(Decor::Panel { rect, .. }) = out.decor.get_mut(panel_idx) {
                rect.height = final_h;
            }
            y += final_h;
            rendered_any = true;
            first_part = false;
        }

        if !assistant.changed().is_empty() {
            if !first_part {
                y += 8;
            }
            let changed = assistant.changed().join(", ");
            let text = format!("Changed: {changed}");
            let clipped = ellipsize(&text, FontStyle::Small, content_w, metrics);
            let lh = add_spans_line(
                &mut out,
                metrics,
                content_x,
                y,
                &[StyledText::new(
                    clipped,
                    FontStyle::Small,
                    PaletteRole::TextMuted,
                )],
                FontStyle::Small,
            );
            y += lh;
            rendered_any = true;
        }

        if !rendered_any {
            let placeholder = if assistant.completed.is_none() && !assistant.has_error() {
                "Waiting for response…"
            } else {
                "(empty message)"
            };
            let styled = vec![StyledText::new(
                placeholder,
                FontStyle::BodyItalic,
                PaletteRole::TextMuted,
            )];
            let (h, _) = layout_wrapped_block(
                &mut out,
                &mut next_block,
                metrics,
                &styled,
                content_x,
                y,
                content_w,
                FontStyle::Body,
                false,
            );
            y += h;
        }

        // The mock leaves ~15px visual space below the footer glyphs, which
        // corresponds to an 11px line-box pad at the 16px small line height;
        // the card total stays at the measured ~325px target height.
        let bottom_pad = if card_w >= 360 { 11 } else { pad };
        y += bottom_pad;
        if let Some(Decor::Panel { rect, .. }) = out.decor.get_mut(card_idx) {
            rect.height = y.max(1);
        }
        card_end = y;
    }

    // Tool calls render as standalone full-width white cards so they match the
    // mock's separate tool row instead of being nested inside the assistant card.
    let mut y = if render_card { card_end + 8 } else { 0 };
    let mut tool_count = 0usize;
    for (part_idx, part) in assistant.parts.iter().enumerate() {
        let Part::Tool(tool) = part else { continue };
        if tool_count > 0 {
            y += 8;
        }
        let key = format!("{}:t{}", assistant.id, part_idx);
        let is_expanded = expanded.contains(&key);
        let (input, output, error, images) = if is_expanded {
            let input =
                pretty_json(&tool.payload.input()).filter(|s| s != "null" && !s.trim().is_empty());
            let output = tool
                .payload
                .output(&tool.status)
                .map(|cow| cow.into_owned())
                .filter(|s| !s.trim().is_empty());
            let error = tool
                .payload
                .summary()
                .error()
                .map(str::to_owned)
                .filter(|s| !s.trim().is_empty());
            let images: Vec<DecodedImage> = tool
                .files()
                .iter()
                .filter_map(decode_attachment_cached)
                .collect();
            (input, output, error, images)
        } else {
            (None, None, None, Vec::new())
        };
        let title = match tool.name.as_str() {
            "read_file" => tool.payload.title("read"),
            _ => tool.title(),
        };
        let title_capped = cap_line_chars(&title, MAX_TOOL_TITLE_CHARS).into_owned();
        let data = ToolCard {
            name: tool.name.as_str(),
            title: &title_capped,
            status: tool.status.clone(),
            input,
            output,
            error,
            images,
            key,
            expanded: is_expanded,
        };
        y += layout_tool_card(&mut out, &mut next_block, metrics, card_x, y, card_w, &data);
        tool_count += 1;
    }
    out.height = if tool_count > 0 {
        y.max(1)
    } else {
        card_end.max(1)
    };
    out
}

fn pretty_json(value: &serde_json::Value) -> Option<String> {
    if value.is_null() {
        return None;
    }
    serde_json::to_string_pretty(value).ok()
}

fn layout_reasoning_block(
    out: &mut MessageLayout,
    next_block: &mut usize,
    metrics: &mut dyn TextMetrics,
    x: i32,
    y: i32,
    width: i32,
    key: &str,
    text: &ReasoningText,
    expanded: bool,
) -> i32 {
    if text.is_blank() {
        return 0;
    }
    let width = width.max(1);
    let pad = if width >= 120 {
        12
    } else if width >= 40 {
        6
    } else if width >= 12 {
        2
    } else {
        0
    };
    let header_font = FontStyle::SmallBold;
    let fm = metrics.font_metrics(header_font);
    let header_h = if width >= 120 {
        30
    } else if width >= 40 {
        26
    } else {
        fm.height + 6
    };
    let panel_idx = out.decor.len();
    out.decor.push(panel(
        Rect::new(x, y, width, header_h),
        8,
        Some(PaletteRole::ReasoningBg),
        Some(PaletteRole::ReasoningBorder),
    ));
    let max_right = x + width;
    let show_icons = width >= 90;
    let mut text_x = x + pad;
    if show_icons {
        push_icon(
            out,
            if expanded {
                Icon::ChevronDown
            } else {
                Icon::ChevronRight
            },
            Rect::new(
                x + pad,
                y + (header_h - ICON_CHEVRON).max(0) / 2,
                ICON_CHEVRON,
                ICON_CHEVRON,
            ),
            PaletteRole::TextMuted,
            max_right,
        );
        push_icon(
            out,
            Icon::Reasoning,
            Rect::new(
                x + pad + ICON_CHEVRON + 6,
                y + (header_h - ICON_REASONING).max(0) / 2,
                ICON_REASONING,
                ICON_REASONING,
            ),
            PaletteRole::TextMuted,
            max_right,
        );
        text_x += ICON_CHEVRON + 6 + ICON_REASONING + 6;
    }
    let summary = text
        .heading()
        .map(|cow| cap_line_chars(&cow, MAX_REASONING_SUMMARY_CHARS).into_owned())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            let text_str = text.as_cow();
            text_str
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(|l| cap_line_chars(l, MAX_REASONING_SUMMARY_CHARS).into_owned())
        })
        .unwrap_or_default();
    let summary = summary.replace(['\n', '\r'], " ");
    let raw_len = text.len();
    let count_text = if raw_len <= MAX_REASONING_COUNTED_CHARS {
        format!("{} chars", text.as_cow().chars().count())
    } else if raw_len > MAX_REASONING_COUNTED_CHARS * 4 {
        format!("{MAX_REASONING_COUNTED_CHARS}+ chars")
    } else {
        let text_str = text.as_cow();
        let counted = text_str
            .chars()
            .take(MAX_REASONING_COUNTED_CHARS + 1)
            .count();
        if counted > MAX_REASONING_COUNTED_CHARS {
            format!("{MAX_REASONING_COUNTED_CHARS}+ chars")
        } else {
            format!("{counted} chars")
        }
    };
    let count_w = metrics.width(FontStyle::Small, &count_text);
    let show_count = width > count_w + 80;
    let label_w = metrics.width(header_font, "Reasoning");
    let available = (max_right - pad)
        .saturating_sub(text_x)
        .saturating_sub(if show_count { count_w + 12 } else { 0 });
    let max_summary = available.saturating_sub(label_w + 8);
    let summary_clipped = if max_summary > 8 {
        ellipsize(&summary, FontStyle::Small, max_summary, metrics)
    } else {
        String::new()
    };
    if text_x < max_right {
        let mut runs = vec![StyledText::new(
            "Reasoning",
            header_font,
            PaletteRole::AccentLabel,
        )];
        if !summary_clipped.is_empty() {
            runs.push(StyledText::new(
                "  ",
                FontStyle::Small,
                PaletteRole::ReasoningText,
            ));
            runs.push(StyledText::new(
                summary_clipped,
                FontStyle::Small,
                PaletteRole::ReasoningText,
            ));
        }
        add_spans_line(
            out,
            metrics,
            text_x,
            y + (header_h - fm.height).max(0) / 2,
            &runs,
            header_font,
        );
    }
    if show_count {
        let count_fm_h = metrics.font_metrics(FontStyle::Small).height;
        add_spans_line(
            out,
            metrics,
            x + width - pad - count_w,
            y + (header_h - count_fm_h).max(0) / 2,
            &[StyledText::new(
                count_text,
                FontStyle::Small,
                PaletteRole::TextFaint,
            )],
            FontStyle::Small,
        );
    }
    out.controls.push(Control {
        rect: Rect::new(x, y, width, header_h),
        kind: ControlKind::Toggle {
            key: key.to_string(),
        },
    });

    let mut final_h = header_h;
    if expanded {
        let body_x = x + pad;
        let body_w = width.saturating_sub(pad * 2).max(1);
        let body_y = y + header_h + 4;
        let text_str = text.as_cow();
        let reasoning_source = cap_line_chars(&text_str, MAX_REASONING_PARSE_CHARS);
        let blocks = parse_markdown(&reasoning_source);
        let h = layout_markdown_blocks(
            out,
            next_block,
            metrics,
            &blocks,
            body_x,
            body_y,
            body_w,
            FontStyle::Small,
            PaletteRole::ReasoningText,
            PaletteRole::CodeText,
            PaletteRole::InlineCodeText,
        );
        final_h = (body_y + h + pad).saturating_sub(y);
    }
    if let Some(Decor::Panel { rect, .. }) = out.decor.get_mut(panel_idx) {
        rect.height = final_h;
    }
    final_h
}

struct ToolCard<'a> {
    name: &'a str,
    title: &'a str,
    status: ToolStatus,
    input: Option<String>,
    output: Option<String>,
    error: Option<String>,
    images: Vec<DecodedImage>,
    key: String,
    expanded: bool,
}

fn status_visual(
    status: &ToolStatus,
    has_error: bool,
) -> (Icon, PaletteRole, PaletteRole, &'static str) {
    if has_error || *status == ToolStatus::Error {
        return (
            Icon::AlertCircle,
            PaletteRole::ErrorIcon,
            PaletteRole::ErrorText,
            "Error",
        );
    }
    match status {
        ToolStatus::Pending => (
            Icon::Clock,
            PaletteRole::ToolRunning,
            PaletteRole::ToolMuted,
            "Pending",
        ),
        ToolStatus::Running => (
            Icon::Clock,
            PaletteRole::ToolRunning,
            PaletteRole::AccentLabel,
            "Running",
        ),
        ToolStatus::Completed => (
            Icon::CheckCircle,
            PaletteRole::Success,
            PaletteRole::TextMuted,
            "Done",
        ),
        ToolStatus::Error => (
            Icon::AlertCircle,
            PaletteRole::ErrorIcon,
            PaletteRole::ErrorText,
            "Error",
        ),
    }
}

fn layout_tool_preformatted_section(
    out: &mut MessageLayout,
    next_block: &mut usize,
    metrics: &mut dyn TextMetrics,
    x: i32,
    y: i32,
    width: i32,
    text: &str,
    language: &str,
    max_lines: usize,
    error_mode: bool,
) -> i32 {
    let pad = if width >= 120 {
        10
    } else if width >= 32 {
        4
    } else {
        0
    };
    let panel_idx = out.decor.len();
    let fill = if error_mode {
        PaletteRole::ErrorBg
    } else {
        PaletteRole::CodeBg
    };
    let border = if error_mode {
        PaletteRole::ErrorBorder
    } else {
        PaletteRole::CodeBorder
    };
    out.decor.push(panel(
        Rect::new(x, y, width.max(1), 1),
        8,
        Some(fill),
        Some(border),
    ));
    let diff_mode = !error_mode && looks_like_diff(text);
    let base_role = if error_mode {
        PaletteRole::ErrorText
    } else {
        PaletteRole::CodeText
    };
    let muted_role = if error_mode {
        PaletteRole::ErrorMuted
    } else {
        PaletteRole::CodeMuted
    };
    let h = layout_preformatted_lines(
        out,
        next_block,
        metrics,
        x + pad,
        y + pad,
        width.saturating_sub(pad * 2).max(1),
        text,
        language,
        diff_mode,
        max_lines,
        base_role,
        muted_role,
    );
    let final_h = h.saturating_add(pad * 2).max(1);
    if let Some(Decor::Panel { rect, .. }) = out.decor.get_mut(panel_idx) {
        rect.height = final_h;
    }
    final_h
}

fn layout_tool_card(
    out: &mut MessageLayout,
    next_block: &mut usize,
    metrics: &mut dyn TextMetrics,
    x: i32,
    y: i32,
    width: i32,
    data: &ToolCard<'_>,
) -> i32 {
    let width = width.max(1);
    let header_font = FontStyle::CodeBold;
    let header_line_h = line_height_for(metrics, header_font);
    let small_line_h = line_height_for(metrics, FontStyle::Small);
    let header_h = if width >= 160 {
        40
    } else if width >= 64 {
        30
    } else if width >= 24 {
        22
    } else {
        16
    }
    .max(header_line_h)
    .max(small_line_h);
    let pad_x = if width >= 160 {
        12
    } else if width >= 64 {
        8
    } else if width >= 20 {
        3
    } else {
        0
    };
    let max_right = x + width;
    let is_error = data.status == ToolStatus::Error || data.error.is_some();
    let (status_icon, status_icon_role, status_text_role, status_label) =
        status_visual(&data.status, is_error);
    let border = if is_error {
        PaletteRole::ErrorBorder
    } else {
        PaletteRole::ToolBorder
    };
    let panel_idx = out.decor.len();
    out.decor.push(panel(
        Rect::new(x, y, width, header_h),
        CARD_RADIUS,
        Some(PaletteRole::ToolBg),
        Some(border),
    ));

    let show_chevron = width >= 48;
    let show_tool_icon = width >= 72;
    // Left content sits 10px inside the card (matching the mock's chevron
    // start); right-side status keeps the card's 12px padding.
    let left_pad = if width >= 160 { 10 } else { pad_x };
    let mut left = x + left_pad;
    if show_chevron {
        let chev = if data.expanded {
            Icon::ChevronDown
        } else {
            Icon::ChevronRight
        };
        push_icon(
            out,
            chev,
            Rect::new(
                left,
                y + (header_h - ICON_TOOL_CHEVRON).max(0) / 2,
                ICON_TOOL_CHEVRON,
                ICON_TOOL_CHEVRON,
            ),
            PaletteRole::TextMuted,
            max_right,
        );
        left += ICON_TOOL_CHEVRON + 5;
    }
    if show_tool_icon {
        let tool_size = if width >= 160 {
            ICON_TOOL
        } else {
            ICON_SMALL
        };
        push_icon(
            out,
            Icon::Tool,
            Rect::new(
                left,
                y + (header_h - tool_size).max(0) / 2,
                tool_size,
                tool_size,
            ),
            PaletteRole::TextMuted,
            max_right,
        );
        left += tool_size + 5;
    }

    // Right-aligned status icon + capitalized label ("Done" stays muted; the
    // secondary subtle role is reserved for timestamps/tool targets).
    let status_text_w = metrics.width(FontStyle::Small, status_label);
    let status_w = if width >= 120 {
        ICON_STATUS + 5 + status_text_w
    } else {
        status_text_w
    };
    let show_status = width >= 120 && left + status_w + pad_x + 24 < x + width;
    let status_x = if show_status {
        x + width - pad_x - status_w
    } else {
        x + width - pad_x
    };
    if show_status {
        let icon_y = y + (header_h - ICON_STATUS).max(0) / 2;
        push_icon(
            out,
            status_icon,
            Rect::new(status_x, icon_y, ICON_STATUS, ICON_STATUS),
            status_icon_role,
            max_right,
        );
        add_spans_line(
            out,
            metrics,
            status_x + ICON_STATUS + 5,
            y + (header_h - small_line_h).max(0) / 2,
            &[StyledText::new(
                status_label,
                FontStyle::Small,
                status_text_role,
            )],
            FontStyle::Small,
        );
    } else if width >= 64 {
        // Compact fallback: just the status icon if it fits.
        push_icon(
            out,
            status_icon,
            Rect::new(
                status_x - ICON_STATUS,
                y + (header_h - ICON_STATUS).max(0) / 2,
                ICON_STATUS,
                ICON_STATUS,
            ),
            status_icon_role,
            max_right,
        );
    }

    let right_limit = if show_status {
        status_x - 10
    } else if width >= 64 {
        status_x - ICON_STATUS - 6
    } else {
        status_x
    };
    let available = right_limit.saturating_sub(left).max(0);
    if available > 8 {
        let name = data.name.trim();
        let name_budget = available.min(if width >= 360 { 220 } else { 140 });
        let name_display = if name_budget > 4 {
            ellipsize(name, header_font, name_budget, metrics)
        } else {
            String::new()
        };
        let name_w = metrics.width(header_font, &name_display);
        let target_font = FontStyle::Meta;
        let base_space = metrics.width(target_font, " ").max(1);
        // Add ~5px of breathing room between the bold tool name and target.
        let desired_gap = base_space + 5;
        let spacer_count = ((desired_gap + base_space / 2) / base_space).max(1) as usize;
        let spacer = " ".repeat(spacer_count);
        let gap_width = metrics.width(target_font, &spacer);
        let target_available = available.saturating_sub(name_w + gap_width);
        let title_capped = cap_line_chars(data.title, MAX_TOOL_TITLE_CHARS);
        let target = title_capped.trim();
        let target_display = if target_available > 8 && !target.is_empty() && target != name {
            ellipsize(target, target_font, target_available, metrics)
        } else {
            String::new()
        };
        let mut runs = Vec::new();
        if !name_display.is_empty() {
            runs.push(StyledText::new(
                name_display,
                header_font,
                PaletteRole::ToolText,
            ));
        }
        if !target_display.is_empty() {
            if !runs.is_empty() {
                runs.push(StyledText::new(
                    spacer,
                    target_font,
                    PaletteRole::TextSubtle,
                ));
            }
            runs.push(StyledText::new(
                target_display,
                target_font,
                PaletteRole::TextSubtle,
            ));
        }
        if !runs.is_empty() {
            add_spans_line(
                out,
                metrics,
                left,
                y + (header_h - header_line_h).max(0) / 2,
                &runs,
                header_font,
            );
        }
    }
    out.controls.push(Control {
        rect: Rect::new(x, y, width, header_h),
        kind: ControlKind::Toggle {
            key: data.key.clone(),
        },
    });

    let mut final_h = header_h;
    if data.expanded {
        if width >= 2 {
            out.decor.push(Decor::Line {
                x1: x + 1,
                y1: y + header_h,
                x2: x + width - 1,
                y2: y + header_h,
                role: PaletteRole::Border,
            });
        }
        let mut cy = y + header_h + 12;
        let inner_x = x + pad_x;
        let inner_w = width.saturating_sub(pad_x * 2).max(1);
        let mut any_body = false;

        let copy_button = button_size("Copy", Some(Icon::Copy), metrics);
        for (label, text, language, error_mode, max_lines, what) in [
            (
                "Input",
                data.input.as_deref(),
                "json",
                false,
                80usize,
                "input",
            ),
            ("Error", data.error.as_deref(), "", true, 80usize, "error"),
            (
                "Output",
                data.output.as_deref(),
                "",
                false,
                MAX_TOOL_DISPLAY_LINES,
                "output",
            ),
        ] {
            let Some(text) = text else { continue };
            if any_body {
                cy += 10;
            }
            let label_font = FontStyle::SmallBold;
            let lfm = metrics.font_metrics(label_font);
            let label_line_h = line_height_for(metrics, label_font);
            let row_h = label_line_h.max(copy_button.1);
            let label_role = if error_mode {
                PaletteRole::ErrorText
            } else {
                PaletteRole::ToolMuted
            };
            let label_w = metrics.width(label_font, label);
            let show_copy = inner_w >= label_w + copy_button.0 + 16;
            add_spans_line(
                out,
                metrics,
                inner_x,
                cy + (row_h - label_line_h).max(0) / 2,
                &[StyledText::new(label, label_font, label_role)],
                label_font,
            );
            if show_copy {
                add_button_control(
                    out,
                    metrics,
                    inner_x + inner_w - copy_button.0,
                    cy + (row_h - copy_button.1).max(0) / 2,
                    "Copy",
                    Some(Icon::Copy),
                    ControlKind::Copy {
                        text: Arc::from(text),
                        what,
                    },
                    PaletteRole::ControlText,
                    PaletteRole::TextMuted,
                    FontStyle::Small,
                    max_right,
                );
            }
            cy += row_h + 6;
            let h = layout_tool_preformatted_section(
                out, next_block, metrics, inner_x, cy, inner_w, text, language, max_lines,
                error_mode,
            );
            cy += h + 4;
            let _ = lfm;
            any_body = true;
        }

        for image in &data.images {
            if any_body {
                cy += 10;
            }
            cy += layout_image_block(
                out,
                metrics,
                image,
                inner_x,
                cy,
                inner_w,
                220,
                PaletteRole::ToolMuted,
            );
            any_body = true;
        }

        if !any_body {
            let msg = if data.status == ToolStatus::Running || data.status == ToolStatus::Pending {
                "No output yet…"
            } else {
                "No output"
            };
            let lh = add_spans_line(
                out,
                metrics,
                inner_x,
                cy,
                &[StyledText::new(
                    msg,
                    FontStyle::SmallItalic,
                    PaletteRole::ToolMuted,
                )],
                FontStyle::SmallItalic,
            );
            cy += lh;
        }
        final_h = (cy + 12).saturating_sub(y).max(header_h);
    }

    if let Some(Decor::Panel { rect, .. }) = out.decor.get_mut(panel_idx) {
        rect.height = final_h;
    }
    final_h
}

fn layout_note_message(
    id: &str,
    text: &str,
    failed: bool,
    step: &Assistant,
    width: i32,
    expanded: &HashSet<String>,
    metrics: &mut dyn TextMetrics,
) -> MessageLayout {
    let mut out = MessageLayout::default();
    let mut next_block = 0usize;
    let width = width.max(1);
    let margin = margin_for(width);
    let x = margin;
    let card_w = width.saturating_sub(margin * 2).max(1);
    let key = format!("{id}:note");
    let is_expanded = expanded.contains(&key);
    let (output, error, input) = if is_expanded {
        match step.parts.first() {
            Some(Part::Tool(tool)) => {
                let output = tool
                    .payload
                    .output(&tool.status)
                    .map(|cow| cow.into_owned())
                    .filter(|s| !s.trim().is_empty());
                let error = tool
                    .payload
                    .summary()
                    .error()
                    .map(str::to_owned)
                    .filter(|s| !s.trim().is_empty());
                let input = pretty_json(&tool.payload.input())
                    .filter(|s| s != "null" && !s.trim().is_empty());
                (output, error, input)
            }
            _ => (None, None, None),
        }
    } else {
        (None, None, None)
    };
    let status = if failed {
        ToolStatus::Error
    } else {
        ToolStatus::Completed
    };
    let title_source = cap_line_chars(text, MAX_TOOL_TITLE_CHARS);
    let title_text = title_source.trim();
    let card = ToolCard {
        name: "shell",
        title: title_text,
        status,
        input,
        output,
        error,
        images: Vec::new(),
        key: key.clone(),
        expanded: is_expanded,
    };
    let h = layout_tool_card(&mut out, &mut next_block, metrics, x, 0, card_w, &card);
    out.height = h.max(1);
    out
}

// ── Notices & compaction ──────────────────────────────────────────────────

fn notice_text(notice: &Notice) -> Option<(String, String, bool)> {
    match &notice.kind {
        NoticeKind::Idle => None,
        NoticeKind::Agent { agent, previous } => {
            let mut body = format!("Switched agent to {agent}");
            if let Some(prev) = previous {
                body.push_str(&format!(" (was {prev})"));
            }
            Some(("AGENT".into(), body, false))
        }
        NoticeKind::Model { model, previous } => {
            let mut body = format!("Switched model to {}", model.display());
            if let Some(prev) = previous {
                body.push_str(&format!(" (was {})", prev.display()));
            }
            Some(("MODEL".into(), body, false))
        }
        NoticeKind::Moved {
            directory,
            previous,
        } => {
            let mut body = format!("Working directory moved to {directory}");
            if let Some(prev) = previous {
                body.push_str(&format!(" (was {prev})"));
            }
            Some(("WORKSPACE".into(), body, false))
        }
        NoticeKind::Instructions { sources } => {
            let body = if sources.is_empty() {
                "Instructions updated".to_string()
            } else {
                format!("Instructions updated: {}", sources.join(", "))
            };
            Some(("INSTRUCTIONS".into(), body, false))
        }
        NoticeKind::Restart => Some(("SESSION".into(), "Continuing after restart".into(), false)),
        NoticeKind::Finished(f) => {
            let label = if f.subagent { "SUBAGENT" } else { "SHELL" };
            let who = if f.subagent {
                f.agent.clone().unwrap_or_else(|| "Subagent".into())
            } else {
                "Shell".into()
            };
            let outcome = match f.outcome {
                Outcome::Completed => "finished",
                Outcome::Error => "failed",
                Outcome::Cancelled => "cancelled",
            };
            let body = match &f.data {
                Some(data) if !data.trim().is_empty() => {
                    format!("{who} {outcome}: {}", data.trim())
                }
                _ => format!("{who} {outcome}"),
            };
            Some((
                label.into(),
                body,
                f.required || f.outcome == Outcome::Error,
            ))
        }
        NoticeKind::Job {
            description,
            script,
            required,
            body,
            ..
        } => {
            let mut text = description.clone();
            if let Some(outcome) = script {
                text.push_str(match outcome {
                    Outcome::Completed => " · finished",
                    Outcome::Error => " · failed",
                    Outcome::Cancelled => " · cancelled",
                });
            }
            if let Some(body) = body {
                let trimmed = body.trim();
                if !trimmed.is_empty() {
                    let preview: String = trimmed.chars().take(800).collect();
                    text.push('\n');
                    text.push_str(&preview);
                }
            }
            Some(("BACKGROUND".into(), text, *required))
        }
        NoticeKind::Text(text) => {
            let error = text.to_ascii_lowercase().contains("error")
                || text.to_ascii_lowercase().contains("failed");
            Some(("NOTICE".into(), text.clone(), error))
        }
    }
}

fn layout_notice_message(
    notice: &Notice,
    width: i32,
    metrics: &mut dyn TextMetrics,
) -> MessageLayout {
    let mut out = MessageLayout::default();
    let Some((_label, body, is_error)) = notice_text(notice) else {
        return out;
    };
    let width = width.max(1);
    let margin = margin_for(width);
    let x = margin;
    let w = width.saturating_sub(margin * 2).max(1);
    let (pad_x, pad_y): (i32, i32) = if w >= 80 {
        (10, 10)
    } else if w >= 24 {
        (4, 2)
    } else if w >= 8 {
        (1, 1)
    } else {
        (0, 0)
    };
    let (bg, border, text_role, icon, icon_role) = if is_error {
        (
            PaletteRole::ErrorBg,
            PaletteRole::ErrorBorder,
            PaletteRole::ErrorText,
            Icon::AlertCircle,
            PaletteRole::ErrorIcon,
        )
    } else {
        (
            PaletteRole::NoticeBg,
            PaletteRole::NoticeBorder,
            PaletteRole::NoticeText,
            Icon::CheckCircle,
            PaletteRole::Success,
        )
    };
    let panel_idx = out.decor.len();
    out.decor.push(panel(
        Rect::new(x, 0, w, 1),
        CARD_RADIUS,
        Some(bg),
        Some(border),
    ));
    let show_icon = w >= 56;
    let icon_size = ICON_MEDIUM;
    let text_x = x + pad_x + if show_icon { icon_size + 5 } else { 0 };
    let text_w = (x + w - pad_x - text_x).max(1);
    let body = cap_chars(&body, MAX_BLOCK_CHARS);
    let body_font = FontStyle::Body;
    let styled = vec![StyledText::new(body, body_font, text_role)];
    let mut next_block = 0usize;
    let (h, _) = layout_wrapped_block(
        &mut out,
        &mut next_block,
        metrics,
        &styled,
        text_x,
        pad_y,
        text_w,
        body_font,
        true,
    );
    let first_line_h = line_height_for(metrics, body_font);
    if show_icon {
        let icon_y = pad_y + (first_line_h.saturating_sub(icon_size)).max(0) / 2;
        push_icon(
            &mut out,
            icon,
            Rect::new(x + pad_x, icon_y, icon_size, icon_size),
            icon_role,
            x + w,
        );
    }
    let final_h = (pad_y * 2 + h)
        .max(if show_icon { pad_y * 2 + icon_size } else { 0 })
        .max(1);
    if let Some(Decor::Panel { rect, .. }) = out.decor.get_mut(panel_idx) {
        rect.height = final_h;
    }
    out.height = final_h;
    out
}

fn layout_compaction_message(
    compaction: &Compaction,
    width: i32,
    metrics: &mut dyn TextMetrics,
) -> MessageLayout {
    let mut out = MessageLayout::default();
    let mut next_block = 0usize;
    let width = width.max(1);
    let margin = margin_for(width);
    let x = margin;
    let w = width.saturating_sub(margin * 2).max(1);
    let pad = if w >= 80 {
        12
    } else if w >= 24 {
        4
    } else if w >= 8 {
        1
    } else {
        0
    };
    let is_error = compaction.status == CompactionStatus::Failed;
    let (fill, border, title_role, icon, icon_role) = if is_error {
        (
            PaletteRole::ErrorBg,
            PaletteRole::ErrorBorder,
            PaletteRole::ErrorText,
            Icon::AlertCircle,
            PaletteRole::ErrorIcon,
        )
    } else {
        (
            PaletteRole::CompactionBg,
            PaletteRole::CompactionBorder,
            PaletteRole::CompactionText,
            Icon::InfoCircle,
            PaletteRole::Accent,
        )
    };
    let panel_idx = out.decor.len();
    out.decor.push(panel(
        Rect::new(x, 0, w, 1),
        CARD_RADIUS,
        Some(fill),
        Some(border),
    ));
    let (title, _) = match compaction.status {
        CompactionStatus::Running => ("Compacting context…", false),
        CompactionStatus::Completed => {
            if compaction.native {
                ("Context compacted natively", false)
            } else {
                ("Context compacted", false)
            }
        }
        CompactionStatus::Failed => ("Compaction failed", true),
    };
    let show_icon = w >= 56;
    let icon_size = ICON_MEDIUM;
    let text_x = x + pad + if show_icon { icon_size + 10 } else { 0 };
    let text_w = (x + w - pad - text_x).max(1);
    let title_font = FontStyle::SmallBold;
    let title_fm = metrics.font_metrics(title_font);
    let title_line_h = line_height_for(metrics, title_font);
    let scope = if compaction.manual {
        "manual"
    } else {
        "automatic"
    };
    let meta = format!("{scope} · {}", compaction.id);
    let meta_w = metrics.width(FontStyle::Small, &meta);
    let show_meta = text_w > meta_w + 80;
    let title_max = if show_meta {
        text_w.saturating_sub(meta_w + 12).max(4)
    } else {
        text_w
    };
    let title_text = ellipsize(title, title_font, title_max, metrics);
    add_spans_line(
        &mut out,
        metrics,
        text_x,
        pad,
        &[StyledText::new(title_text, title_font, title_role)],
        title_font,
    );
    if show_meta {
        let meta_fm_h = metrics.font_metrics(FontStyle::Small).height;
        add_spans_line(
            &mut out,
            metrics,
            x + w - pad - meta_w,
            pad + (title_fm.height - meta_fm_h).max(0),
            &[StyledText::new(
                meta,
                FontStyle::Small,
                PaletteRole::TextFaint,
            )],
            FontStyle::Small,
        );
    }
    if show_icon {
        let icon_y = pad + (title_line_h.saturating_sub(icon_size)).max(0) / 2;
        push_icon(
            &mut out,
            icon,
            Rect::new(x + pad, icon_y, icon_size, icon_size),
            icon_role,
            x + w,
        );
    }
    let mut y = pad + title_line_h;
    let mut rendered = false;
    if is_error {
        if let Some((_kind, message)) = &compaction.error {
            y += 4;
            let capped_msg = cap_chars(message, MAX_BLOCK_CHARS);
            let styled = vec![StyledText::new(
                capped_msg,
                FontStyle::Body,
                PaletteRole::ErrorText,
            )];
            let (h, _) = layout_wrapped_block(
                &mut out,
                &mut next_block,
                metrics,
                &styled,
                text_x,
                y,
                text_w,
                FontStyle::Body,
                true,
            );
            y += h;
            rendered = true;
        }
    } else if !compaction.summary.trim().is_empty() {
        y += 8;
        let summary_source = cap_line_chars(compaction.summary.trim(), MAX_COMPACTION_PARSE_CHARS);
        let blocks = parse_markdown(&summary_source);
        let h = layout_markdown_blocks(
            &mut out,
            &mut next_block,
            metrics,
            &blocks,
            text_x,
            y,
            text_w,
            FontStyle::Small,
            PaletteRole::CompactionText,
            PaletteRole::CodeText,
            PaletteRole::InlineCodeText,
        );
        y += h;
        rendered = true;
    }
    if !rendered {
        y += 4;
        let msg = match compaction.status {
            CompactionStatus::Running => "Summarizing the conversation…",
            CompactionStatus::Failed => "No error details were provided.",
            CompactionStatus::Completed => "Conversation history was compacted.",
        };
        let lh = add_spans_line(
            &mut out,
            metrics,
            text_x,
            y,
            &[StyledText::new(
                msg,
                FontStyle::SmallItalic,
                PaletteRole::TextMuted,
            )],
            FontStyle::SmallItalic,
        );
        y += lh;
    }
    y += pad;
    let final_h = y
        .max(if show_icon { pad * 2 + icon_size } else { 0 })
        .max(1);
    if let Some(Decor::Panel { rect, .. }) = out.decor.get_mut(panel_idx) {
        rect.height = final_h;
    }
    out.height = final_h;
    out
}

// ── Selection helpers ─────────────────────────────────────────────────────

/// Build a [`WrappedLine`]-like copy from a laid-out line so callers can map
/// positions with the text helpers if they need to; retained for tests and
/// future hit-testing extensions.
pub fn line_as_wrapped(line: &TextLine) -> WrappedLine {
    WrappedLine {
        runs: line
            .runs
            .iter()
            .map(|run| StyledText {
                text: run.text.clone(),
                font: run.font,
                role: run.role,
                background: run.background,
                underline: run.underline,
            })
            .collect(),
        width: line.width,
        wraps_from_prev: line.wraps_from_prev,
    }
}

/// Unused in a hot path, exposed so selection copy can reuse `substring_chars`
/// if it wants to work from a wrapped representation.
pub fn line_substring(line: &TextLine, start: usize, end: usize) -> String {
    substring_chars(&line_as_wrapped(line), start, end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::FixedMetrics;
    use opencode_kit::model::{ProseText, ReasoningText, parse_messages};
    use serde_json::json;

    fn fixture_messages() -> Vec<Message> {
        parse_messages(&json!({"data": [
            {"id": "u1", "type": "user", "time": {"created": 1}, "text": "Please **fix** the `layout`.\n\n- one\n- two"},
            {"id": "a1", "type": "assistant", "time": {"created": 2, "completed": 3}, "content": [
                {"type": "reasoning", "text": "Check the wrapping logic.", "time": {"created": 2, "completed": 3}},
                {"type": "text", "text": "# Title\n\nHello world with a long line that should wrap nicely at narrow widths.\n\n```rust\nfn main() { println!(\"hi\"); }\n```"},
                {"type": "tool", "id": "t1", "name": "edit", "state": {"status": "completed", "input": {"filePath": "src/lib.rs"}, "content": [{"type": "text", "text": "@@ -1 +1 @@\n-old\n+new"}]}}
            ]},
            {"id": "n1", "type": "notice", "type": "system", "text": "Instructions updated"},
            {"id": "e1", "type": "assistant", "time": {"created": 4, "completed": 5}, "error": {"type": "provider.transport", "message": "stream broke"}, "content": []},
            {"id": "c1", "type": "compaction", "time": {"created": 6}, "status": "completed", "summary": "Compacted summary."}
        ]}))
    }

    fn layout_at(
        msg: &Message,
        width: i32,
        expanded: &HashSet<String>,
        metrics: &mut dyn TextMetrics,
    ) -> MessageLayout {
        layout_message(
            msg,
            &LayoutOptions {
                width,
                expanded,
                attachments: None,
            },
            metrics,
        )
    }

    #[test]
    fn layout_handles_all_message_kinds_and_empty_messages() {
        let messages = fixture_messages();
        assert!(messages.len() >= 5);
        let mut metrics = FixedMetrics::new();
        let expanded = HashSet::new();
        for msg in &messages {
            let layout = layout_at(msg, 520, &expanded, &mut metrics);
            if matches!(msg, Message::Notice(_)) {
                // NoticeKind::Text is rendered as a notice card.
            }
            assert!(layout.height > 0, "message {} had zero height", msg.id());
            assert!(
                !layout.lines.is_empty(),
                "message {} produced no lines",
                msg.id()
            );
            for control in &layout.controls {
                assert!(control.rect.width > 0 && control.rect.height > 0);
            }
        }

        let blank_user = Message::User {
            id: "blank".into(),
            text: ProseText::live("   ".into()),
        };
        let l = layout_at(&blank_user, 300, &expanded, &mut metrics);
        assert!(l.height > 20);
        assert!(
            l.lines
                .iter()
                .any(|line| line.text().contains("empty message"))
        );

        let streaming_asst = Message::Assistant(Assistant {
            id: "stream_a".into(),
            ..Default::default()
        });
        let l = layout_at(&streaming_asst, 300, &expanded, &mut metrics);
        assert!(l.height > 20);
        assert!(
            l.lines
                .iter()
                .any(|line| line.text().contains("Waiting for response"))
        );

        let blank_asst = Message::Assistant(Assistant {
            id: "blank_a".into(),
            completed: opencode_kit::model::OptTimestamp::some(1),
            ..Default::default()
        });
        let l = layout_at(&blank_asst, 300, &expanded, &mut metrics);
        assert!(l.height > 20);
        assert!(
            l.lines
                .iter()
                .any(|line| line.text().contains("empty message"))
        );
    }

    #[test]
    fn reasoning_and_tool_folds_change_height_and_show_controls() {
        let messages = fixture_messages();
        let assistant = messages
            .iter()
            .find(|m| m.id() == "a1")
            .expect("assistant fixture");
        let mut metrics = FixedMetrics::new();
        let empty = HashSet::new();
        let collapsed = layout_at(assistant, 560, &empty, &mut metrics);
        let mut expanded = HashSet::new();
        expanded.insert("a1:r0".to_string());
        expanded.insert("a1:t2".to_string());
        let open = layout_at(assistant, 560, &expanded, &mut metrics);
        assert!(open.height > collapsed.height);
        assert!(
            collapsed
                .controls
                .iter()
                .any(|c| matches!(&c.kind, ControlKind::Toggle { key } if key == "a1:r0"))
        );
        assert!(
            collapsed
                .controls
                .iter()
                .any(|c| matches!(&c.kind, ControlKind::Toggle { key } if key == "a1:t2"))
        );
        // Code block copy control is present.
        assert!(
            collapsed
                .controls
                .iter()
                .any(|c| matches!(&c.kind, ControlKind::Copy { what, .. } if *what == "code"))
        );
        // Diff output appears when the tool is expanded.
        assert!(open.lines.iter().any(|l| l.text().contains("-old")));
        assert!(open.lines.iter().any(|l| l.text().contains("+new")));
        // And not while collapsed.
        assert!(!collapsed.lines.iter().any(|l| l.text().contains("-old")));
    }

    #[test]
    fn layout_survives_tiny_widths_and_long_unbreakable_words() {
        let mut metrics = FixedMetrics::new();
        let expanded = HashSet::new();
        let long = "🚀".repeat(120) + &"x".repeat(300);
        let msg = Message::Assistant(Assistant {
            id: "long".into(),
            parts: vec![Part::Text {
                text: ProseText::live(format!("```\n{long}\n```\n\n{long}")),
            }]
            .into(),
            ..Default::default()
        });
        for width in [1, 8, 24, 60, 200] {
            let layout = layout_at(&msg, width, &expanded, &mut metrics);
            assert!(layout.height > 0);
            assert!(layout.lines.iter().all(|l| l.height > 0));
        }
    }

    #[test]
    fn user_bubble_is_right_aligned_and_has_copy_and_edit_controls() {
        let mut metrics = FixedMetrics::new();
        let expanded = HashSet::new();
        let msg = Message::User {
            id: "u".into(),
            text: ProseText::live("hello there".into()),
        };
        let layout = layout_at(&msg, 600, &expanded, &mut metrics);
        let Some(Decor::Panel { rect, .. }) = layout.decor.first() else {
            panic!("user bubble should start with a background panel");
        };
        assert!(
            rect.x > 200,
            "bubble should be right aligned, got x={}",
            rect.x
        );
        assert!(rect.right() <= 600);
        assert!(
            layout
                .controls
                .iter()
                .any(|c| matches!(&c.kind, ControlKind::Copy { what, .. } if *what == "message"))
        );
        assert!(
            layout
                .controls
                .iter()
                .any(|c| matches!(c.kind, ControlKind::EditPrompt { .. }))
        );
    }

    #[test]
    fn tool_and_notice_and_compaction_are_visually_distinct() {
        let messages = fixture_messages();
        let mut metrics = FixedMetrics::new();
        let expanded = HashSet::new();
        let assistant = messages.iter().find(|m| m.id() == "a1").unwrap();
        let a_layout = layout_at(assistant, 600, &expanded, &mut metrics);
        assert!(a_layout.decor.iter().any(|d| matches!(
            d,
            Decor::Panel {
                border: Some(PaletteRole::AssistantBorder),
                ..
            }
        )));
        let notice = messages
            .iter()
            .find(|m| matches!(m, Message::Notice(_)))
            .unwrap();
        let n_layout = layout_at(notice, 600, &expanded, &mut metrics);
        assert!(n_layout.decor.iter().any(|d| matches!(
            d,
            Decor::Panel {
                border: Some(PaletteRole::NoticeBorder),
                ..
            }
        )));
        let comp = messages
            .iter()
            .find(|m| matches!(m, Message::Compaction(_)))
            .unwrap();
        let c_layout = layout_at(comp, 600, &expanded, &mut metrics);
        assert!(c_layout.decor.iter().any(|d| matches!(
            d,
            Decor::Panel {
                border: Some(PaletteRole::CompactionBorder),
                ..
            }
        )));
        let err = messages.iter().find(|m| m.id() == "e1").unwrap();
        let e_layout = layout_at(err, 600, &expanded, &mut metrics);
        assert!(e_layout.decor.iter().any(|d| matches!(
            d,
            Decor::Panel {
                border: Some(PaletteRole::ErrorBorder),
                ..
            }
        )));
        assert!(
            e_layout
                .lines
                .iter()
                .any(|l| l.text().contains("stream broke"))
        );
    }

    #[test]
    fn layout_height_grows_with_streamed_text() {
        let mut metrics = FixedMetrics::new();
        let expanded = HashSet::new();
        let msg = Message::Assistant(Assistant {
            id: "stream".into(),
            parts: vec![Part::Text {
                text: ProseText::live("short".into()),
            }]
            .into(),
            ..Default::default()
        });
        let short = layout_at(&msg, 220, &expanded, &mut metrics).height;
        let msg2 = Message::Assistant(Assistant {
            id: "stream".into(),
            parts: vec![Part::Text {
                text: ProseText::live("short ".repeat(60)),
            }]
            .into(),
            ..Default::default()
        });
        let long = layout_at(&msg2, 220, &expanded, &mut metrics).height;
        assert!(long > short + 20);
    }

    #[test]
    fn hit_testing_controls_and_lines_works() {
        let mut metrics = FixedMetrics::new();
        let expanded = HashSet::new();
        let msg = Message::Assistant(Assistant {
            id: "hit".into(),
            parts: vec![Part::Text {
                text: ProseText::live("hello `code` world\n\n```rust\nfn x() {}\n```".into()),
            }]
            .into(),
            ..Default::default()
        });
        let layout = layout_at(&msg, 420, &expanded, &mut metrics);
        let copy = layout
            .controls
            .iter()
            .find(|c| matches!(c.kind, ControlKind::Copy { .. }))
            .expect("copy control");
        let hit = layout
            .hit_control(copy.rect.x + 2, copy.rect.y + 2)
            .expect("hit control");
        assert_eq!(hit.kind, copy.kind);
        assert!(layout.hit_control(0, 0).is_none());
        let line = layout
            .lines
            .iter()
            .find(|l| l.selectable.is_some() && l.text().contains("hello"))
            .expect("selectable text line");
        let hit_line = layout
            .hit_selectable_line(line.y + 1)
            .expect("hit selectable line");
        assert_eq!(hit_line.selectable, line.selectable);
    }

    #[test]
    fn selection_range_and_copy_helpers_respect_utf8_and_wrapping() {
        let mut metrics = FixedMetrics::new();
        let expanded = HashSet::new();
        let msg = Message::Assistant(Assistant {
            id: "sel".into(),
            parts: vec![Part::Text {
                text: ProseText::live("alpha beta gamma 你好 delta epsilon".into()),
            }]
            .into(),
            ..Default::default()
        });
        let layout = layout_at(&msg, 180, &expanded, &mut metrics);
        let selectable: Vec<&TextLine> = layout
            .lines
            .iter()
            .filter(|l| l.selectable.is_some())
            .collect();
        assert!(selectable.len() >= 2);

        let mut order = HashMap::new();
        order.insert("sel".to_string(), 0usize);
        let first_ref = selectable[0].selectable.unwrap();
        let last_ref = selectable.last().unwrap().selectable.unwrap();
        let cursor_ref = *selectable.last().unwrap().selectable.as_ref().unwrap();
        let anchor = SelectionPoint {
            msg_id: "sel".into(),
            block: first_ref.block,
            line: first_ref.line,
            ch: 2,
        };
        let cursor = SelectionPoint {
            msg_id: "sel".into(),
            block: cursor_ref.block,
            line: cursor_ref.line,
            ch: 3,
        };
        let (start, end) = normalize_selection(&anchor, &cursor, &order).expect("selection");
        let start_pos = SelPos {
            msg_idx: 0,
            block: first_ref.block,
            line: first_ref.line,
            ch: 2,
        };
        let range = selected_range_on_line(start_pos, selectable[0], start, end).expect("range");
        assert_eq!(range, (2, selectable[0].char_count()));
        assert_eq!(
            selectable[0].substring(range.0, range.1),
            selectable[0].text().chars().skip(2).collect::<String>()
        );

        // Word wrapping preserves content when joined and selection offsets are char-safe.
        let all_text: String = selectable
            .iter()
            .map(|l| l.substring(0, l.char_count()))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(all_text, "alpha beta gamma 你好 delta epsilon");

        // Collapsed selection is None.
        assert!(normalize_selection(&anchor, &anchor, &order).is_none());
        let _ = last_ref;
    }

    #[test]
    fn line_hit_testing_maps_x_to_utf8_char_offsets() {
        let mut metrics = FixedMetrics::new();
        let msg = Message::User {
            id: "u".into(),
            text: ProseText::live("ab 你好".into()),
        };
        let layout = layout_at(&msg, 400, &HashSet::new(), &mut metrics);
        let line = layout
            .lines
            .iter()
            .find(|l| l.selectable.is_some())
            .expect("line");
        let x_end = line_x_for_char(line, line.char_count(), &mut metrics);
        assert_eq!(line_char_offset_at_x(line, -10, &mut metrics), 0);
        assert_eq!(
            line_char_offset_at_x(line, x_end + 20, &mut metrics),
            line.char_count()
        );
        let x_after_ab = line_x_for_char(line, 2, &mut metrics);
        assert_eq!(line_char_offset_at_x(line, x_after_ab + 1, &mut metrics), 2);
    }

    #[test]
    fn demo_user_image_attachment_lays_out_with_image_decor() {
        let sessions = crate::source::demo_sessions().expect("demo fixtures");
        let rich = sessions
            .iter()
            .find(|s| s.id == crate::source::DEMO_RICH_SESSION_ID)
            .expect("rich fixture session");
        let user = rich
            .messages
            .iter()
            .find(|m| m.id() == "msg_demo_user1")
            .expect("user message with image attachment");
        let mut metrics = FixedMetrics::new();
        let layout = layout_at(user, 560, &HashSet::new(), &mut metrics);
        let image = layout.decor.iter().find_map(|d| match d {
            Decor::Image { rect, image } => Some((*rect, image)),
            _ => None,
        });
        let (rect, image) = image.expect("fixture image should produce an Image decor");
        assert!(!image.is_empty());
        assert_eq!(image.width(), 240);
        assert_eq!(image.height(), 130);
        assert!(rect.width > 100 && rect.height > 50);
        assert!(rect.x >= 0 && rect.right() <= 560);
        assert!(
            layout
                .lines
                .iter()
                .any(|line| line.text().contains("layout-sketch.png"))
        );
    }

    #[test]
    fn corrupt_or_oversized_image_data_is_ignored_safely() {
        assert!(crate::image::decode_png(b"not a png", "bad.png").is_none());
        let msg = Message::User {
            id: "no-image".into(),
            text: ProseText::live("plain".into()),
        };
        let mut metrics = FixedMetrics::new();
        let layout = layout_at(&msg, 300, &HashSet::new(), &mut metrics);
        assert!(
            !layout
                .decor
                .iter()
                .any(|d| matches!(d, Decor::Image { .. }))
        );
    }

    #[test]
    fn reasoning_text_is_collapsed_by_default_and_expands() {
        let msg = Message::Assistant(Assistant {
            id: "r".into(),
            parts: vec![Part::Reasoning {
                text: ReasoningText::settled("Step one reasoning.\nStep two reasoning."),
                started: 1,
                completed: opencode_kit::model::OptTimestamp::some(2),
            }]
            .into(),
            ..Default::default()
        });
        let mut metrics = FixedMetrics::new();
        let collapsed = layout_at(&msg, 480, &HashSet::new(), &mut metrics);
        assert!(
            !collapsed
                .lines
                .iter()
                .any(|l| l.text().contains("Step two"))
        );
        let mut open_set = HashSet::new();
        open_set.insert("r:r0".to_string());
        let open = layout_at(&msg, 480, &open_set, &mut metrics);
        assert!(open.lines.iter().any(|l| l.text().contains("Step two")));
        assert!(open.height > collapsed.height);
    }

    fn all_width_fixture_messages() -> Vec<Message> {
        let mut messages = fixture_messages();
        messages.push(Message::User {
            id: "msg_demo_user1".into(),
            text: ProseText::live("user text".into()),
        });
        messages.push(Message::Note {
            id: "note_w".into(),
            text: "$ ls".into(),
            failed: false,
            step: Box::new(Assistant {
                id: "step_w".into(),
                parts: vec![Part::tool(
                    "call_w",
                    "bash",
                    ToolStatus::Completed,
                    Vec::new(),
                    opencode_kit::model::ToolPayload::new(
                        "bash",
                        json!({"command": "ls"}),
                        json!({"output": "ok"}),
                    ),
                )]
                .into(),
                ..Default::default()
            }),
        });
        messages
    }

    #[test]
    fn all_message_types_clamp_to_viewport_at_widths_1_through_64() {
        let messages = all_width_fixture_messages();
        let mut metrics = FixedMetrics::new();
        for width in 1..=64 {
            for expanded in [HashSet::new(), {
                let mut set = HashSet::new();
                set.insert("a1:r0".to_string());
                set.insert("a1:t2".to_string());
                set.insert("note_w:note".to_string());
                set
            }] {
                for msg in &messages {
                    let layout = layout_at(msg, width, &expanded, &mut metrics);
                    assert!(layout.height > 0, "width {width} {} zero height", msg.id());
                    for decor in &layout.decor {
                        let r = decor.bounds();
                        assert!(
                            r.x >= 0,
                            "width {width} {} decor x {} {:?}",
                            msg.id(),
                            r.x,
                            decor
                        );
                        assert!(
                            r.right() <= width,
                            "width {width} {} decor right {} > width: {:?}",
                            msg.id(),
                            r.right(),
                            decor
                        );
                        assert!(r.y >= 0, "width {width} {} decor y {}", msg.id(), r.y);
                        assert!(
                            r.bottom() <= layout.height,
                            "width {width} {} decor bottom {} > height {}",
                            msg.id(),
                            r.bottom(),
                            layout.height
                        );
                    }
                    for control in &layout.controls {
                        let r = control.rect;
                        assert!(
                            r.x >= 0 && r.right() <= width,
                            "width {width} {} control x/right {:?} {:?}",
                            msg.id(),
                            r,
                            control.kind
                        );
                        assert!(
                            r.y >= 0 && r.bottom() <= layout.height,
                            "width {width} {} control y/bottom {:?} height {}",
                            msg.id(),
                            r,
                            layout.height
                        );
                    }
                    for line in &layout.lines {
                        assert!(line.x >= 0, "width {width} {} line x {}", msg.id(), line.x);
                        assert!(
                            line.y >= 0 && line.y.saturating_add(line.height) <= layout.height + 2,
                            "width {width} {} line y/h {:?} height {}",
                            msg.id(),
                            line,
                            layout.height
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn huge_single_line_code_and_tool_output_are_bounded_with_markers() {
        let huge = format!("```\n{}\n```", "x".repeat(250_000));
        let msg = Message::Assistant(Assistant {
            id: "huge".into(),
            parts: vec![Part::Text {
                text: ProseText::live(huge),
            }]
            .into(),
            ..Default::default()
        });
        let mut metrics = FixedMetrics::new();
        let layout = layout_at(&msg, 240, &HashSet::new(), &mut metrics);
        assert!(layout.lines.len() <= MAX_CODE_DISPLAY_LINES + 8);
        assert!(
            layout
                .lines
                .iter()
                .any(|l| l.text().contains("truncated") || l.text().contains("output truncated"))
        );
        assert!(layout.controls.iter().any(|c| matches!(&c.kind, ControlKind::Copy { text, what } if *what == "code" && text.len() > 200_000)));

        // Expanded tool output with one gigantic line and one gigantic input.
        let output = "y".repeat(250_000);
        let input = format!("{{\"command\":\"{}\"}}", "z".repeat(100_000));
        let tool_wire = json!({"data": [{
            "id": "a_huge_tool",
            "type": "assistant",
            "time": {"created": 1, "completed": 2},
            "content": [{
                "type": "tool",
                "id": "call_h",
                "name": "bash",
                "state": {
                    "status": "completed",
                    "input": {"command": "z".repeat(100_000)},
                    "content": [{"type": "text", "text": output}]
                }
            }]
        }]});
        let tool_msg = parse_messages(&tool_wire).remove(0);
        let collapsed = layout_at(&tool_msg, 220, &HashSet::new(), &mut metrics);
        let mut open_set = HashSet::new();
        open_set.insert("a_huge_tool:t0".to_string());
        let open = layout_at(&tool_msg, 220, &open_set, &mut metrics);
        assert!(open.height > collapsed.height);
        assert!(open.lines.len() < 500);
        assert!(
            open.lines
                .iter()
                .any(|l| l.text().contains("truncated") || l.text().contains("hidden"))
        );
        let _ = input;
    }

    #[test]
    fn collapsed_tool_details_do_not_affect_height_and_image_border_is_square() {
        let make = |output: &str| {
            let wire = json!({"data": [{
                "id": "a_same",
                "type": "assistant",
                "time": {"created": 1, "completed": 2},
                "content": [{
                    "type": "tool",
                    "id": "call_s",
                    "name": "bash",
                    "state": {
                        "status": "completed",
                        "input": {"command": "echo hi"},
                        "content": [{"type": "text", "text": output}]
                    }
                }]
            }]});
            parse_messages(&wire).remove(0)
        };
        let mut metrics = FixedMetrics::new();
        let small = layout_at(&make("ok"), 400, &HashSet::new(), &mut metrics);
        let huge = make(&"o".repeat(120_000));
        let huge_layout = layout_at(&huge, 400, &HashSet::new(), &mut metrics);
        assert_eq!(small.height, huge_layout.height);
        assert_eq!(small.lines.len(), huge_layout.lines.len());

        let sessions = crate::source::demo_sessions().unwrap();
        let rich = sessions
            .iter()
            .find(|s| s.id == crate::source::DEMO_RICH_SESSION_ID)
            .expect("rich fixture session");
        let user = rich
            .messages
            .iter()
            .find(|m| m.id() == "msg_demo_user1")
            .unwrap();
        let user_layout = layout_at(user, 560, &HashSet::new(), &mut metrics);
        let image_rect = user_layout
            .decor
            .iter()
            .find_map(|d| match d {
                Decor::Image { rect, .. } => Some(*rect),
                _ => None,
            })
            .expect("image");
        let border_radius = user_layout
            .decor
            .iter()
            .find_map(|d| match d {
                Decor::Panel { rect, radius, .. } if *rect == image_rect => Some(*radius),
                _ => None,
            })
            .expect("image border");
        assert_eq!(border_radius, 0);
    }

    #[test]
    fn reasoning_spacing_is_applied_before_laying_out_its_block() {
        let msg = Message::Assistant(Assistant {
            id: "a_space".into(),
            completed: opencode_kit::model::OptTimestamp::some(2),
            parts: vec![
                Part::Text {
                    text: ProseText::live("hello".into()),
                },
                Part::Reasoning {
                    text: ReasoningText::settled("think"),
                    started: 1,
                    completed: opencode_kit::model::OptTimestamp::some(2),
                },
            ]
            .into(),
            ..Default::default()
        });
        let mut metrics = FixedMetrics::new();
        let layout = layout_at(&msg, 480, &HashSet::new(), &mut metrics);
        let text_line = layout
            .lines
            .iter()
            .find(|l| l.text().contains("hello"))
            .expect("text line");
        let text_bottom = text_line.y + text_line.height;
        let reasoning_panel_y = layout
            .decor
            .iter()
            .find_map(|d| match d {
                Decor::Panel {
                    rect,
                    fill: Some(PaletteRole::ReasoningBg),
                    ..
                } => Some(rect.y),
                _ => None,
            })
            .expect("reasoning panel");
        assert!(
            reasoning_panel_y >= text_bottom + 6,
            "reasoning panel y {reasoning_panel_y} overlapped text bottom {text_bottom}"
        );
    }

    struct KernMetrics;
    impl TextMetrics for KernMetrics {
        fn width(&mut self, _style: FontStyle, text: &str) -> i32 {
            match text.chars().count() {
                0 => 0,
                1 => 10,
                n => (n as i32) * 10 + 20,
            }
        }
        fn font_metrics(&mut self, _style: FontStyle) -> rsfusion::canvas::FontMetrics {
            rsfusion::canvas::FontMetrics {
                ascent: 12,
                descent: 4,
                height: 16,
            }
        }
    }

    #[test]
    fn shaped_prefix_hit_testing_uses_backend_prefix_widths() {
        let mut metrics = KernMetrics;
        let msg = Message::User {
            id: "kern".into(),
            text: ProseText::live("ab".into()),
        };
        let layout = layout_message(
            &msg,
            &LayoutOptions {
                width: 400,
                expanded: &HashSet::new(),
                attachments: None,
            },
            &mut metrics,
        );
        let line = layout
            .lines
            .iter()
            .find(|l| l.text() == "ab")
            .expect("line");
        // Shaped full run width is 40; char sums would wrongly say 20.
        assert_eq!(line.runs[0].width, 40);
        assert_eq!(line_x_for_char(line, 2, &mut metrics), 40);
        assert_eq!(line_char_offset_at_x(line, 15, &mut metrics), 1);
        assert_eq!(line_char_offset_at_x(line, 35, &mut metrics), 2);
        assert_eq!(line_char_offset_at_x(line, 39, &mut metrics), 2);
    }

    #[test]
    fn huge_user_reasoning_and_compaction_sources_are_capped_before_parse() {
        let mut metrics = FixedMetrics::new();
        let huge = "word ".repeat(40_000); // ~200k chars

        let user = Message::User {
            id: "huge_user".into(),
            text: ProseText::live(huge.clone()),
        };
        let user_layout = layout_at(&user, 320, &HashSet::new(), &mut metrics);
        assert!(user_layout.lines.len() <= MAX_BLOCK_VISUAL_LINES + 20);
        assert!(
            user_layout
                .lines
                .iter()
                .any(|l| l.text().contains("truncated"))
        );
        assert!(user_layout.height < 30_000);
        assert!(user_layout.controls.iter().any(|c| matches!(
            &c.kind,
            ControlKind::Copy { text, what } if *what == "message" && text.len() > 150_000
        )));

        let reasoning = Message::Assistant(Assistant {
            id: "huge_reason".into(),
            completed: opencode_kit::model::OptTimestamp::some(2),
            parts: vec![Part::Reasoning {
                text: ReasoningText::settled(&huge),
                started: 1,
                completed: opencode_kit::model::OptTimestamp::some(2),
            }]
            .into(),
            ..Default::default()
        });
        let collapsed = layout_at(&reasoning, 360, &HashSet::new(), &mut metrics);
        assert!(
            collapsed.height < 140,
            "collapsed reasoning height {}",
            collapsed.height
        );
        assert!(
            collapsed
                .lines
                .iter()
                .any(|l| l.text().contains("4096+ chars"))
        );
        assert!(collapsed.lines.iter().all(|l| l.text().len() < 600));
        let mut open = HashSet::new();
        open.insert("huge_reason:r0".to_string());
        let expanded = layout_at(&reasoning, 360, &open, &mut metrics);
        assert!(expanded.lines.len() <= MAX_BLOCK_VISUAL_LINES + 20);
        assert!(
            expanded
                .lines
                .iter()
                .any(|l| l.text().contains("truncated"))
        );

        let compaction = Message::Compaction(Compaction {
            id: "c_huge".into(),
            status: CompactionStatus::Completed,
            summary: huge,
            ..Default::default()
        });
        let comp_layout = layout_at(&compaction, 360, &HashSet::new(), &mut metrics);
        assert!(comp_layout.lines.len() <= MAX_BLOCK_VISUAL_LINES + 20);
        assert!(
            comp_layout
                .lines
                .iter()
                .any(|l| l.text().contains("truncated"))
        );
        assert!(comp_layout.height < 30_000);
    }

    #[test]
    fn huge_shell_note_and_tool_titles_are_capped_before_measure() {
        let huge_title = "echo ".repeat(100_000);
        let note = Message::Note {
            id: "note_huge".into(),
            text: huge_title.clone(),
            failed: false,
            step: Box::new(Assistant::default()),
        };
        let mut metrics = FixedMetrics::new();
        let note_layout = layout_at(&note, 420, &HashSet::new(), &mut metrics);
        assert!(
            note_layout.height < 160,
            "note height {}",
            note_layout.height
        );
        assert!(note_layout.lines.iter().all(|l| l.text().len() < 700));

        let wire = json!({"data": [{
            "id": "a_huge_title",
            "type": "assistant",
            "time": {"created": 1, "completed": 2},
            "content": [{
                "type": "tool",
                "id": "call_title",
                "name": "bash",
                "state": {
                    "status": "completed",
                    "input": {"command": huge_title},
                    "content": []
                }
            }]
        }]});
        let tool_msg = parse_messages(&wire).remove(0);
        let tool_layout = layout_at(&tool_msg, 420, &HashSet::new(), &mut metrics);
        assert!(
            tool_layout.height < 160,
            "tool height {}",
            tool_layout.height
        );
        assert!(tool_layout.lines.iter().all(|l| l.text().len() < 700));
    }

    fn icon_rects(layout: &MessageLayout) -> Vec<(Icon, Rect, PaletteRole)> {
        layout
            .decor
            .iter()
            .filter_map(|d| match d {
                Decor::Icon { icon, rect, role } => Some((*icon, *rect, *role)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn redesign_user_notice_tool_and_code_cards_emit_icons_and_mock_geometry() {
        let mut metrics = FixedMetrics::new();
        let expanded = HashSet::new();

        // User card: blue right-aligned card + outlined icon buttons.
        let user = Message::User {
            id: "u".into(),
            text: ProseText::live("Test test".into()),
        };
        let ul = layout_at(&user, 700, &expanded, &mut metrics);
        let (bubble, radius, fill, border) = ul
            .decor
            .iter()
            .find_map(|d| match d {
                Decor::Panel {
                    rect,
                    radius,
                    fill,
                    border,
                } => Some((*rect, *radius, *fill, *border)),
                _ => None,
            })
            .expect("user card panel");
        assert_eq!(radius, 10);
        assert_eq!(fill, Some(PaletteRole::UserBg));
        assert_eq!(border, Some(PaletteRole::UserBorder));
        assert!(bubble.x > 300 && bubble.right() <= 700);
        let you_run = &ul.lines.iter().find(|l| l.text() == "You").unwrap().runs[0];
        assert_eq!(you_run.role, PaletteRole::AccentLabel);
        assert_eq!(you_run.font, FontStyle::SmallBold);
        assert_eq!(you_run.font.size(&crate::text::FontSet::default()), 11);
        assert_eq!(bubble.height, 74);
        assert_eq!(bubble.width, 284);
        let icons = icon_rects(&ul);
        assert!(icons.iter().any(|(i, _, _)| *i == Icon::Copy));
        assert!(icons.iter().any(|(i, _, _)| *i == Icon::Edit));
        assert!(
            icons
                .iter()
                .filter(|(i, _, _)| matches!(i, Icon::Copy | Icon::Edit))
                .all(|(_, r, _)| r.width == crate::layout::ICON_SMALL && r.height == ICON_SMALL)
        );
        for button in &ul.controls {
            assert!(button.rect.width >= 40 && button.rect.height >= 24);
            assert!(
                icons
                    .iter()
                    .any(|(_, r, _)| button.rect.contains(r.x + 1, r.y + 1)),
                "button {:?} should contain its icon",
                button.kind
            );
            assert!(
                ul.hit_control(button.rect.x + 3, button.rect.y + 3)
                    .is_some()
            );
        }

        // Success notice: full-width white card with green check circle.
        let notice = Message::Notice(opencode_kit::model::Notice {
            id: "ready".into(),
            kind: NoticeKind::Text("Everything is ready for review.".into()),
        });
        let nl = layout_at(&notice, 700, &expanded, &mut metrics);
        let panel = nl
            .decor
            .iter()
            .find_map(|d| match d {
                Decor::Panel {
                    rect,
                    radius,
                    fill,
                    border,
                } => Some((*rect, *radius, *fill, *border)),
                _ => None,
            })
            .expect("notice card");
        assert_eq!(panel.1, 10);
        assert_eq!(panel.2, Some(PaletteRole::NoticeBg));
        assert_eq!(panel.3, Some(PaletteRole::NoticeBorder));
        assert!(panel.0.x >= 10 && panel.0.right() <= 700);
        assert!(
            nl.lines
                .iter()
                .any(|l| l.text().contains("Everything is ready"))
        );
        assert_eq!(panel.0.height, 40);
        let ni = icon_rects(&nl);
        assert!(
            ni.iter()
                .any(|(i, r, role)| *i == Icon::CheckCircle
                    && *role == PaletteRole::Success
                    && r.width == ICON_MEDIUM
                    && r.height == ICON_MEDIUM)
        );

        let error_notice = Message::Notice(opencode_kit::model::Notice {
            id: "bad".into(),
            kind: NoticeKind::Text("Request failed badly".into()),
        });
        let el = layout_at(&error_notice, 700, &expanded, &mut metrics);
        assert!(
            icon_rects(&el)
                .iter()
                .any(|(i, _, r)| { *i == Icon::AlertCircle && *r == PaletteRole::ErrorIcon })
        );

        // Tool-only assistant message renders a standalone full-width tool row.
        let wire = json!({"data": [{
            "id": "tool_only",
            "type": "assistant",
            "time": {"created": 10, "completed": 20},
            "content": [{
                "type": "tool",
                "id": "call_read",
                "name": "read_file",
                "state": {
                    "status": "completed",
                    "input": {"filePath": "src/transcript.rs"},
                    "content": [{"type": "text", "text": "file body"}]
                }
            }]
        }]});
        let tool_msg = parse_messages(&wire).remove(0);
        let tl = layout_at(&tool_msg, 700, &expanded, &mut metrics);
        assert!(tl.decor.iter().any(|d| matches!(
            d,
            Decor::Panel {
                border: Some(PaletteRole::ToolBorder),
                ..
            }
        )));
        assert!(!tl.decor.iter().any(|d| matches!(
            d,
            Decor::Panel {
                fill: Some(PaletteRole::AssistantBg),
                ..
            }
        )));
        let ti = icon_rects(&tl);
        assert!(ti.iter().any(|(i, _, _)| *i == Icon::ChevronRight));
        assert!(
            ti.iter()
                .any(|(i, r, _)| *i == Icon::ChevronRight && r.width == ICON_TOOL_CHEVRON)
        );
        assert!(
            ti.iter()
                .any(|(i, r, _)| *i == Icon::Tool && r.width == ICON_TOOL)
        );
        assert!(
            ti.iter().any(|(i, r, role)| *i == Icon::CheckCircle
                && *role == PaletteRole::Success
                && r.width == ICON_STATUS)
        );
        assert!(tl.lines.iter().any(|l| l.text().contains("read_file")));
        let name_run = tl
            .lines
            .iter()
            .flat_map(|l| &l.runs)
            .find(|r| r.text == "read_file")
            .expect("tool name run");
        assert_eq!(name_run.font, FontStyle::CodeBold);
        assert_eq!(
            name_run.font.size(&crate::text::FontSet::default()),
            11,
            "tool name should use the compact 11px mono bold style"
        );
        let target_run = tl
            .lines
            .iter()
            .flat_map(|l| &l.runs)
            .find(|r| r.text.contains("src/transcript.rs"))
            .expect("tool target run");
        assert_eq!(target_run.font, FontStyle::Meta);
        assert_eq!(target_run.font.size(&crate::text::FontSet::default()), 12);
        assert_eq!(target_run.role, PaletteRole::TextSubtle);
        let name_end = name_run.x.saturating_add(name_run.width);
        assert!(
            target_run.x - name_end >= 12,
            "tool name/target gap should include ~5px extra breathing room, got {}",
            target_run.x - name_end
        );
        assert!(tl.lines.iter().any(|l| l.text().contains("Done")));
        let toggle = tl
            .controls
            .iter()
            .find(|c| matches!(c.kind, ControlKind::Toggle { .. }))
            .expect("tool toggle");
        assert_eq!(toggle.rect.x, 14);
        assert_eq!(toggle.rect.width, 700 - 2 * 14);
        assert_eq!(tl.height, 40);
        let mut open = HashSet::new();
        open.insert("tool_only:t0".to_string());
        let ol = layout_at(&tool_msg, 700, &open, &mut metrics);
        assert!(ol.height > tl.height);
        assert!(
            icon_rects(&ol)
                .iter()
                .any(|(i, _, _)| *i == Icon::ChevronDown)
        );
        assert!(
            ol.controls
                .iter()
                .any(|c| matches!(c.kind, ControlKind::Copy { what: "output", .. }))
        );

        // Assistant card timestamp + code block syntax/header/copy icon styling.
        let code_assistant = Message::Assistant(Assistant {
            id: "code".into(),
            created: 1_797_687_120_000,
            completed: opencode_kit::model::OptTimestamp::some(1_797_687_122_000),
            parts: vec![Part::Text {
                text: ProseText::live(
                    "```rust\nfn reply() -> &'static str {\n    \"hi\"\n}\n```".into(),
                ),
            }]
            .into(),
            ..Default::default()
        });
        let al = layout_at(&code_assistant, 700, &expanded, &mut metrics);
        let expected_time = crate::timefmt::format_hhmm(1_797_687_120_000).unwrap();
        let time_run = al
            .lines
            .iter()
            .flat_map(|l| &l.runs)
            .find(|r| r.text.contains(&expected_time))
            .expect("assistant timestamp run");
        assert_eq!(time_run.role, PaletteRole::TextSubtle);
        assert_eq!(time_run.font, FontStyle::Small);
        let assistant_run = al
            .lines
            .iter()
            .flat_map(|l| &l.runs)
            .find(|r| r.text == "Assistant")
            .expect("assistant label run");
        assert_eq!(assistant_run.role, PaletteRole::AccentLabel);
        assert_eq!(assistant_run.font, FontStyle::SmallBold);
        assert!(al.decor.iter().any(|d| matches!(
            d,
            Decor::Panel {
                fill: Some(PaletteRole::CodeHeaderBg),
                ..
            }
        )));
        assert!(al.decor.iter().any(|d| matches!(
            d,
            Decor::Panel {
                fill: Some(PaletteRole::CodeBg),
                border: Some(PaletteRole::CodeBorder),
                radius: 10,
                ..
            }
        )));
        let code_panel_height = al
            .decor
            .iter()
            .find_map(|d| match d {
                Decor::Panel {
                    rect,
                    fill: Some(PaletteRole::CodeBg),
                    border: Some(PaletteRole::CodeBorder),
                    ..
                } => Some(rect.height),
                _ => None,
            })
            .expect("code block panel");
        assert_eq!(code_panel_height, 102);
        let code_copy = al
            .controls
            .iter()
            .find(|c| matches!(c.kind, ControlKind::Copy { what: "code", .. }))
            .expect("code copy control");
        assert!(
            icon_rects(&al)
                .iter()
                .any(|(i, r, _)| *i == Icon::Copy && code_copy.rect.contains(r.x + 1, r.y + 1))
        );
        assert!(
            al.lines
                .iter()
                .flat_map(|l| &l.runs)
                .any(|r| r.text == "fn" && r.role == PaletteRole::CodeKeyword)
        );
        assert!(
            al.lines
                .iter()
                .flat_map(|l| &l.runs)
                .any(|r| r.text.contains("hi") && r.role == PaletteRole::CodeString)
        );

        // Missing/zero timestamp is omitted.
        let no_time = Message::Assistant(Assistant {
            id: "none".into(),
            created: 0,
            completed: opencode_kit::model::OptTimestamp::some(1),
            parts: vec![Part::Text {
                text: ProseText::live("hello".into()),
            }]
            .into(),
            ..Default::default()
        });
        let ntl = layout_at(&no_time, 500, &expanded, &mut metrics);
        assert!(!ntl.lines.iter().any(|l| l.text() == "00:00"));
    }

    /// Deterministic proportional metrics approximating Lato/DejaVu metrics
    /// at the design scale (without depending on a display backend) so the
    /// mock's compact vertical rhythm can be asserted precisely.
    struct CompactMetrics;

    impl TextMetrics for CompactMetrics {
        fn width(&mut self, style: FontStyle, text: &str) -> i32 {
            let fonts = crate::text::FontSet::default();
            let spec = fonts.font_spec(style);
            let mono = spec.family.eq_ignore_ascii_case("monospace")
                || spec.family.to_ascii_lowercase().contains("mono");
            let per = if mono {
                (spec.size * 6 + 5) / 10
            } else {
                (spec.size * 45 + 50) / 100
            };
            let per = if spec.bold && !mono {
                (per * 11 + 5) / 10
            } else {
                per
            };
            text.chars().count() as i32 * per
        }

        fn font_metrics(&mut self, style: FontStyle) -> rsfusion::canvas::FontMetrics {
            let fonts = crate::text::FontSet::default();
            let size = style.size(&fonts);
            rsfusion::canvas::FontMetrics {
                height: size + 2,
                ascent: size + 1,
                descent: 1,
            }
        }
    }

    #[test]
    fn quote_bar_is_a_rounded_capsule_panel_and_footer_uses_small_muted_type() {
        let assistant = Message::Assistant(Assistant {
            id: "quote".into(),
            created: 1_797_687_120_000,
            completed: opencode_kit::model::OptTimestamp::some(1_797_687_122_000),
            parts: vec![Part::Text {
                text: ProseText::live(
                    "### Demo reply\n\n> Test test\n\n```rust\nfn x() {}\n```\n\nEverything works offline with `--live`."
                        .into(),
                ),
            }]
            .into(),
            ..Default::default()
        });
        let mut metrics = CompactMetrics;
        let layout = layout_at(&assistant, 968, &HashSet::new(), &mut metrics);
        let quote_bar = layout
            .decor
            .iter()
            .find_map(|d| match d {
                Decor::Panel {
                    rect,
                    radius,
                    fill: Some(PaletteRole::Accent),
                    border: None,
                } => Some((*rect, *radius)),
                _ => None,
            })
            .expect("rounded quote bar panel");
        assert_eq!(quote_bar.1, 2);
        assert_eq!(quote_bar.0.width, 4);
        assert!(
            !layout.decor.iter().any(|d| matches!(
                d,
                Decor::Fill {
                    role: PaletteRole::Accent,
                    ..
                }
            )),
            "quote bar should not be painted as a square Decor::Fill"
        );
        let heading_run = layout
            .lines
            .iter()
            .flat_map(|l| &l.runs)
            .find(|r| r.text == "Demo reply")
            .expect("heading run");
        assert_eq!(heading_run.font, FontStyle::H3);
        assert_eq!(heading_run.font.size(&crate::text::FontSet::default()), 16);
        let footer_run = layout
            .lines
            .iter()
            .flat_map(|l| &l.runs)
            .find(|r| r.text.contains("Everything works offline"))
            .expect("footer run");
        assert_eq!(footer_run.font, FontStyle::Small);
        assert_eq!(footer_run.role, PaletteRole::TextMuted);
        let inline_run = layout
            .lines
            .iter()
            .flat_map(|l| &l.runs)
            .find(|r| r.background == Some(PaletteRole::InlineCodeBg))
            .expect("inline code run in footer");
        assert_eq!(inline_run.font, FontStyle::Code);
        assert_eq!(inline_run.font.size(&crate::text::FontSet::default()), 11);
    }

    #[test]
    fn redesign_vertical_rhythm_matches_mock_targets_at_940px_card_width() {
        let mut metrics = CompactMetrics;
        let expanded = HashSet::new();
        // Canvas width 968 = 14px margins + 940px card + 14px margins.
        let width = 968;

        let notice = Message::Notice(opencode_kit::model::Notice {
            id: "ready".into(),
            kind: NoticeKind::Text("Everything is ready for review.".into()),
        });
        let nl = layout_at(&notice, width, &expanded, &mut metrics);
        assert_eq!(nl.height, 40, "notice card");

        let user = Message::User {
            id: "u".into(),
            text: ProseText::live("Test test".into()),
        };
        let ul = layout_at(&user, width, &expanded, &mut metrics);
        assert_eq!(ul.height, 74, "user card");

        let tool_wire = json!({"data": [{
            "id": "tool_only",
            "type": "assistant",
            "time": {"created": 10, "completed": 20},
            "content": [{
                "type": "tool",
                "id": "call_read",
                "name": "read_file",
                "state": {
                    "status": "completed",
                    "input": {"filePath": "src/transcript.rs"},
                    "content": [{"type": "text", "text": "file body"}]
                }
            }]
        }]});
        let tool_msg = parse_messages(&tool_wire).remove(0);
        let tl = layout_at(&tool_msg, width, &expanded, &mut metrics);
        assert_eq!(tl.height, 40, "tool row");

        let assistant = Message::Assistant(Assistant {
            id: "demo_stream".into(),
            created: 1_797_687_120_000,
            parts: vec![Part::Text {
                text: ProseText::live(
                    "### Demo reply\n\nI received your message:\n\n> Test test\n\nThis response is streamed from a background worker thread and delivered through RSFusion's `mpsc` wake channel. Try folding reasoning, expanding the tool card, dragging to select text, or pressing `Ctrl/Cmd+C` to copy the selection.\n\n```rust\nfn reply() -> &'static str {\n    \"streamed from the local demo source\"\n}\n```\n\nEverything here works offline — run with `--live` (or set `OPENCODE_SERVER_URL`) to connect to an OpenCode server.".into(),
                ),
            }]
            .into(),
            ..Default::default()
        });
        let al = layout_at(&assistant, width, &expanded, &mut metrics);
        let code_h = al
            .decor
            .iter()
            .find_map(|d| match d {
                Decor::Panel {
                    rect,
                    fill: Some(PaletteRole::CodeBg),
                    border: Some(PaletteRole::CodeBorder),
                    ..
                } => Some(rect.height),
                _ => None,
            })
            .expect("code block");
        assert_eq!(code_h, 102, "code block");
        assert_eq!(al.height, 325, "assistant card");
        let full_sequence = nl.height + 14 + ul.height + 14 + tl.height + 14 + al.height;
        assert_eq!(full_sequence, 521, "full mock message sequence");
        // Keep explicit target windows documented: ~40/74/40/325/102/~520.
        assert!((320..=330).contains(&al.height));
        assert!((514..=528).contains(&full_sequence));
    }
}
