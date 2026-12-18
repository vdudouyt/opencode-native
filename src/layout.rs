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
}

impl Decor {
    pub fn bounds(&self) -> Rect {
        match self {
            Decor::Panel { rect, .. }
            | Decor::Fill { rect, .. }
            | Decor::Dot { rect, .. }
            | Decor::Image { rect, .. } => *rect,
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
    let line_h = fm.height.max(1);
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
    let line_h = fm.height.max(1);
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
        let w = metrics.width(marker_font, &msg);
        out.lines.push(TextLine {
            x,
            y,
            height: mfm.height.max(1),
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
        y += mfm.height.max(1);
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

fn chip_size(label: &str, font: FontStyle, metrics: &mut dyn TextMetrics) -> (i32, i32) {
    let fm = metrics.font_metrics(font);
    let tw = metrics.width(font, label);
    (tw + 16, fm.height + 8)
}

fn add_chip(
    out: &mut MessageLayout,
    metrics: &mut dyn TextMetrics,
    x: i32,
    y: i32,
    label: &str,
    kind: ControlKind,
    role: PaletteRole,
    font: FontStyle,
) -> (i32, i32) {
    let fm = metrics.font_metrics(font);
    let tw = metrics.width(font, label);
    let w = tw + 16;
    let h = fm.height + 8;
    let rect = Rect::new(x, y, w, h);
    out.decor.push(panel(
        rect,
        6,
        Some(PaletteRole::ControlBg),
        Some(PaletteRole::ControlBorder),
    ));
    add_spans_line(
        out,
        metrics,
        x + 8,
        y + 4,
        &[StyledText::new(label, font, role)],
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
                role: PaletteRole::AccentText,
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

    for (block_idx, block) in blocks.iter().enumerate() {
        if block_idx >= shown_blocks {
            truncated_blocks = true;
            break;
        }
        match block {
            MarkdownBlock::Heading { level, spans } => {
                if !first {
                    y += 6;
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
                y += h + 6;
                first = false;
            }
            MarkdownBlock::Paragraph { spans } => {
                if !first {
                    y += 6;
                }
                let styled =
                    styled_from_inline(spans, base_font, base_role, code_role, inline_code_role);
                let (h, _) = layout_wrapped_block(
                    out, next_block, metrics, &styled, x, y, width, base_font, true,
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
                    y += 3;
                }
                let indent_px = (*indent).min(8) as i32 * 12;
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
                    y += 6;
                }
                let styled =
                    styled_from_inline(spans, base_font, base_role, code_role, inline_code_role);
                let inner_w = width.saturating_sub(14).max(1);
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
                let fm = metrics.font_metrics(base_font);
                let line_h = fm.height.max(1);
                let base_h = (wrapped.len() as i32).saturating_mul(line_h);
                let marker = hidden > 0;
                let marker_font = FontStyle::SmallItalic;
                let marker_h = if marker {
                    metrics.font_metrics(marker_font).height.max(1)
                } else {
                    0
                };
                let h = base_h + marker_h;
                out.decor.push(Decor::Fill {
                    rect: Rect::new(x, y, 3.min(width).max(1), h.max(1)),
                    role: PaletteRole::Accent,
                });
                let block = *next_block;
                *next_block += 1;
                let (pushed_h, _) = push_wrapped_lines(
                    out,
                    metrics,
                    wrapped,
                    x + 12.min(width.saturating_sub(1)),
                    y,
                    base_font,
                    Some(block),
                );
                if marker {
                    add_spans_line(
                        out,
                        metrics,
                        x + 12.min(width.saturating_sub(1)),
                        y + pushed_h,
                        &[StyledText::new(
                            format!("… {hidden} more wrapped line(s) truncated"),
                            marker_font,
                            PaletteRole::TextFaint,
                        )],
                        marker_font,
                    );
                }
                y += h + 6;
                first = false;
            }
            MarkdownBlock::Code { language, code } => {
                if !first {
                    y += 6;
                }
                y += layout_code_block(out, next_block, metrics, x, y, width, language, code);
                first = false;
            }
            MarkdownBlock::Rule => {
                if !first {
                    y += 6;
                }
                out.decor.push(Decor::Line {
                    x1: x,
                    y1: y + 4,
                    x2: x + width,
                    y2: y + 4,
                    role: PaletteRole::Border,
                });
                y += 12;
                first = false;
            }
        }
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
    let line_h = fm.height.max(1);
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
                role: PaletteRole::AccentText,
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

/// Layout preformatted lines (code/diff/tool output) without the outer panel.
fn layout_preformatted_lines(
    out: &mut MessageLayout,
    next_block: &mut usize,
    metrics: &mut dyn TextMetrics,
    x: i32,
    start_y: i32,
    width: i32,
    text: &str,
    diff_mode: bool,
    max_lines: usize,
    base_role: PaletteRole,
    muted_role: PaletteRole,
) -> i32 {
    let width = width.max(1);
    let code_fm = metrics.font_metrics(FontStyle::Code);
    let line_h = code_fm.height.max(1);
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
        let mut wrapped = wrap_code_line(&display, width, FontStyle::Code, role, metrics);
        if wrapped.len() > visual_budget {
            wrapped.truncate(visual_budget);
            visual_truncated = true;
        }
        let strip_pad = if width >= 16 { 4 } else { 0 };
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
        let lh = small.height.max(1);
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
    let header_h = 26;
    let pad_x = if width >= 60 {
        10
    } else if width >= 16 {
        4
    } else {
        0
    };
    let panel_idx = out.decor.len();
    out.decor.push(panel(
        Rect::new(x, y, width, header_h),
        8,
        Some(PaletteRole::CodeBg),
        Some(PaletteRole::CodeBorder),
    ));

    let label_font = FontStyle::SmallBold;
    let fm = metrics.font_metrics(label_font);
    let lang_label = if language.trim().is_empty() {
        "code".to_string()
    } else {
        language.trim().to_string()
    };
    let chip_w = chip_size("Copy", FontStyle::Small, metrics).0;
    let show_chip = width >= chip_w.saturating_add(24);
    let label_max = if show_chip {
        width.saturating_sub(16 + chip_w + 8).max(0)
    } else {
        width.saturating_sub(16).max(0)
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
            x + 10.min(width.saturating_sub(1)),
            y + (header_h - fm.height).max(0) / 2,
            &[StyledText::new(label, label_font, PaletteRole::CodeMuted)],
            label_font,
        );
    }
    if show_chip {
        add_chip(
            out,
            metrics,
            x + width - chip_w - 8,
            y + (header_h - (fm.height + 8)).max(0) / 2,
            "Copy",
            ControlKind::Copy {
                text: Arc::from(code),
                what: "code",
            },
            PaletteRole::ControlText,
            FontStyle::Small,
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
    let code_y = y + header_h + 8;
    let body_h = layout_preformatted_lines(
        out,
        next_block,
        metrics,
        x + pad_x,
        code_y,
        width.saturating_sub(pad_x * 2).max(1),
        code,
        diff_mode,
        MAX_CODE_DISPLAY_LINES,
        PaletteRole::CodeText,
        PaletteRole::CodeMuted,
    );
    let final_h = code_y
        .saturating_add(body_h)
        .saturating_add(10)
        .saturating_sub(y);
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
    let margin = if width >= 240 {
        16
    } else if width >= 24 {
        4
    } else {
        0
    };
    let max_bubble = width.saturating_sub(margin * 2).max(1);
    let pad: i32 = if max_bubble >= 140 {
        12
    } else if max_bubble >= 24 {
        6
    } else if max_bubble >= 8 {
        1
    } else {
        0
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
    let copy_chip = chip_size("Copy", FontStyle::Small, metrics);
    let edit_chip = chip_size("Edit", FontStyle::Small, metrics);
    let header_label_w = metrics.width(FontStyle::SmallBold, "You");
    let desired = natural
        .max(120.min(max_bubble))
        .saturating_add(pad.saturating_mul(2));
    let bubble_w = desired.min(max_bubble).max(1);
    let bubble_x = if bubble_w >= width {
        0
    } else {
        (width - margin - bubble_w)
            .max(margin)
            .min(width - bubble_w)
    };
    let content_x = bubble_x + pad;
    let content_w = bubble_w.saturating_sub(pad * 2).max(1);
    let mut y = pad;

    // Header: "You" plus Copy / Edit controls, or stacked on narrower cards.
    // On very narrow viewports the chips are skipped instead of overflowing.
    let header_font = FontStyle::SmallBold;
    let header_fm = metrics.font_metrics(header_font);
    add_spans_line(
        &mut out,
        metrics,
        content_x,
        y,
        &[StyledText::new("You", header_font, PaletteRole::AccentText)],
        header_font,
    );
    let controls_w = copy_chip.0.saturating_add(6).saturating_add(edit_chip.0);
    let inline_controls = content_w >= header_label_w.saturating_add(8).saturating_add(controls_w);
    let stacked_controls = !inline_controls && content_w >= controls_w;
    let show_controls = inline_controls || stacked_controls;
    if show_controls {
        let controls_y = if inline_controls {
            y + (header_fm.height - copy_chip.1).max(0) / 2
        } else {
            y + header_fm.height + 4
        };
        let copy_x = if inline_controls {
            content_x + content_w - controls_w
        } else {
            content_x
        };
        add_chip(
            &mut out,
            metrics,
            copy_x,
            controls_y,
            "Copy",
            ControlKind::Copy {
                text: Arc::from(text),
                what: "message",
            },
            PaletteRole::ControlText,
            FontStyle::Small,
        );
        add_chip(
            &mut out,
            metrics,
            copy_x + copy_chip.0 + 6,
            controls_y,
            "Edit",
            ControlKind::EditPrompt {
                text: Arc::from(text),
            },
            PaletteRole::ControlText,
            FontStyle::Small,
        );
        y = controls_y + copy_chip.1 + 6;
    } else {
        y += header_fm.height.max(1) + 6;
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
            if !blocks.is_empty() || y > pad {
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
    y += pad;

    let bubble = Rect::new(bubble_x, 0, bubble_w.max(1), y.max(1));
    out.decor.insert(
        0,
        panel(
            bubble,
            12,
            Some(PaletteRole::UserBg),
            Some(PaletteRole::UserBorder),
        ),
    );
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
    let margin = if width >= 240 {
        16
    } else if width >= 24 {
        4
    } else {
        0
    };
    let card_x = margin;
    let card_w = width.saturating_sub(margin * 2).max(1);
    let pad = if card_w >= 300 {
        14
    } else if card_w >= 48 {
        8
    } else if card_w >= 16 {
        2
    } else {
        0
    };
    let content_x = card_x + pad;
    let content_w = card_w.saturating_sub(pad * 2).max(1);
    let mut y = pad;

    // Header line: assistant label, model/agent, and streaming/error status.
    let header_font = FontStyle::SmallBold;
    let header_fm = metrics.font_metrics(header_font);
    let label = "Assistant";
    let label_w = metrics.width(header_font, label);
    let streaming = assistant.completed.is_none() && !assistant.has_error();
    let status_text = if assistant.has_error() {
        "failed"
    } else if streaming {
        "generating…"
    } else {
        ""
    };
    let status_role = if assistant.has_error() {
        PaletteRole::ErrorText
    } else {
        PaletteRole::AccentText
    };
    let status_w = if status_text.is_empty() {
        0
    } else {
        metrics.width(FontStyle::SmallBold, status_text)
    };

    let model_label = {
        let mut parts = Vec::new();
        if let Some(model) = assistant.model.as_deref() {
            let display = model.display();
            if !display.is_empty() {
                parts.push(display);
            }
        }
        if let Some(agent) = assistant.agent.as_deref()
            && !agent.is_empty()
        {
            parts.push(agent.to_string());
        }
        parts.join(" · ")
    };
    let mut header_runs = vec![StyledText::new(label, header_font, PaletteRole::AccentText)];
    let available_subtitle = content_w.saturating_sub(label_w + status_w + 16);
    if !model_label.is_empty() && available_subtitle > 12 {
        let clipped = ellipsize(&model_label, FontStyle::Small, available_subtitle, metrics);
        header_runs.push(StyledText::new(
            "  ",
            FontStyle::Small,
            PaletteRole::TextMuted,
        ));
        header_runs.push(StyledText::new(
            clipped,
            FontStyle::Small,
            PaletteRole::TextMuted,
        ));
    }
    add_spans_line(&mut out, metrics, content_x, y, &header_runs, header_font);
    if !status_text.is_empty() {
        let sw = status_w.min(content_w);
        add_spans_line(
            &mut out,
            metrics,
            content_x + content_w - sw,
            y,
            &[StyledText::new(
                status_text,
                FontStyle::SmallBold,
                status_role,
            )],
            FontStyle::SmallBold,
        );
    }
    y += header_fm.height + 8;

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
                    y += 6;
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
            Part::Tool(tool) => {
                let key = format!("{}:t{}", assistant.id, part_idx);
                if !first_part {
                    y += 8;
                }
                let is_expanded = expanded.contains(&key);
                // Collapsed cards only need the cheap header (name/title/status);
                // avoid pretty-printing huge inputs, materializing outputs or
                // decoding attachments until the card is actually expanded.
                let (input, output, error, images) = if is_expanded {
                    let input = pretty_json(&tool.payload.input())
                        .filter(|s| s != "null" && !s.trim().is_empty());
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
                let title = tool.title();
                let title_capped = cap_line_chars(&title, MAX_TOOL_TITLE_CHARS).into_owned();
                let data = ToolCard {
                    name: tool.name.as_str(),
                    title: &title_capped,
                    status: tool.status.clone(),
                    input,
                    output,
                    error,
                    images,
                    key: key.clone(),
                    expanded: is_expanded,
                };
                y += layout_tool_card(
                    &mut out,
                    &mut next_block,
                    metrics,
                    content_x,
                    y,
                    content_w,
                    &data,
                );
                rendered_any = true;
                first_part = false;
            }
        }
    }

    if let Some(error) = assistant.error() {
        if !first_part {
            y += 8;
        }
        let key = format!("{}:err{:?}", assistant.id, error);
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
            Rect::new(content_x, y, content_w, 40),
            8,
            Some(PaletteRole::ErrorBg),
            Some(PaletteRole::ErrorBorder),
        ));
        let err_label_font = FontStyle::SmallBold;
        let fm = metrics.font_metrics(err_label_font);
        let chip_w = chip_size("Copy", FontStyle::Small, metrics).0;
        let pad_err = if content_w >= 40 { 10 } else { 1 };
        let inner_err = content_w.saturating_sub(pad_err * 2).max(1);
        add_spans_line(
            &mut out,
            metrics,
            content_x + pad_err,
            y + 8,
            &[StyledText::new(
                "Response failed",
                err_label_font,
                PaletteRole::ErrorText,
            )],
            err_label_font,
        );
        if content_w >= chip_w + pad_err * 2 + 8 {
            add_chip(
                &mut out,
                metrics,
                content_x + content_w - chip_w - pad_err.min(8),
                y + 6,
                "Copy",
                ControlKind::Copy {
                    text: Arc::from(msg.as_str()),
                    what: "error",
                },
                PaletteRole::ErrorText,
                FontStyle::Small,
            );
        }
        let start = y + 8 + fm.height + 4;
        let styled = vec![StyledText::new(
            msg,
            FontStyle::Small,
            PaletteRole::ErrorText,
        )];
        let (h, _) = layout_wrapped_block(
            &mut out,
            &mut next_block,
            metrics,
            &styled,
            content_x + pad_err,
            start,
            inner_err,
            FontStyle::Small,
            true,
        );
        let final_h = (start + h + 10) - y;
        if let Some(Decor::Panel { rect, .. }) = out.decor.get_mut(panel_idx) {
            rect.height = final_h;
        }
        y += final_h;
        rendered_any = true;
        let _ = key;
    }

    if !assistant.changed().is_empty() {
        if !first_part {
            y += 8;
        }
        let changed = assistant.changed().join(", ");
        let text = format!("Changed: {changed}");
        let clipped = ellipsize(&text, FontStyle::Small, content_w, metrics);
        add_spans_line(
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
        y += metrics.font_metrics(FontStyle::Small).height;
        rendered_any = true;
    }

    if !rendered_any {
        let placeholder = if streaming {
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

    y += pad;
    let card = Rect::new(card_x, 0, card_w.max(1), y.max(1));
    out.decor.insert(
        0,
        panel(
            card,
            12,
            Some(PaletteRole::AssistantBg),
            Some(PaletteRole::AssistantBorder),
        ),
    );
    out.height = y.max(1);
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
    let header_font = FontStyle::SmallBold;
    let fm = metrics.font_metrics(header_font);
    let header_h = fm.height + 12;
    let panel_idx = out.decor.len();
    out.decor.push(panel(
        Rect::new(x, y, width, header_h),
        8,
        Some(PaletteRole::ReasoningBg),
        Some(PaletteRole::ReasoningBorder),
    ));
    let chevron = if expanded { "▾" } else { "▸" };
    let chev_w = metrics.width(header_font, chevron) + 8;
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
    // Never scan/decompress the entire reasoning body just to render its
    // collapsed header: byte length is O(1) when settled; >4x the char cap
    // guarantees more than N chars without decompression.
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
    let max_summary = width
        .saturating_sub(14 + chev_w + 8 + metrics.width(header_font, "Reasoning") + count_w + 12)
        .max(0);
    let summary_clipped = if max_summary > 8 {
        ellipsize(&summary, FontStyle::Small, max_summary, metrics)
    } else {
        String::new()
    };
    let mut runs = vec![
        StyledText::new(chevron, header_font, PaletteRole::AccentText),
        StyledText::new(" Reasoning", header_font, PaletteRole::AccentText),
    ];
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
        x + 10.min(width.saturating_sub(1)),
        y + 6,
        &runs,
        header_font,
    );
    if width > count_w + 30 {
        add_spans_line(
            out,
            metrics,
            x + width - count_w - 10,
            y + 6,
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
        let body_x = x + 12.min(width.saturating_sub(1));
        let body_w = width.saturating_sub(24).max(1);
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
        final_h = (body_y + h + 10) - y;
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

fn status_roles(status: &ToolStatus) -> (PaletteRole, &'static str) {
    match status {
        ToolStatus::Pending => (PaletteRole::ToolRunning, "pending"),
        ToolStatus::Running => (PaletteRole::ToolRunning, "running"),
        ToolStatus::Completed => (PaletteRole::ToolOk, "done"),
        ToolStatus::Error => (PaletteRole::ToolError, "error"),
    }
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
    let header_h = 34;
    let (status_role, status_label) = status_roles(&data.status);
    let is_error = data.status == ToolStatus::Error || data.error.is_some();
    let border = if is_error {
        PaletteRole::ErrorBorder
    } else {
        PaletteRole::ToolBorder
    };
    let panel_idx = out.decor.len();
    out.decor.push(panel(
        Rect::new(x, y, width, header_h),
        8,
        Some(PaletteRole::ToolBg),
        Some(border),
    ));
    if width >= 20 {
        out.decor.push(Decor::Dot {
            rect: Rect::new(x + 12, y + (header_h - 8) / 2, 8, 8),
            role: status_role,
        });
    }

    let header_font = FontStyle::Code;
    let hfm = metrics.font_metrics(header_font);
    let chev = if data.expanded { "▾" } else { "▸" };
    let chev_w = metrics.width(header_font, chev);
    let status_w = metrics.width(FontStyle::Small, status_label);
    let name = data.name.trim();
    let left_x = if width >= 20 {
        x + 28
    } else {
        x + 2.min(width.saturating_sub(1))
    };
    let trailing_w = status_w.saturating_add(chev_w).saturating_add(16);
    let name_budget = width
        .saturating_sub(left_x.saturating_sub(x) + trailing_w + 12)
        .clamp(0, 110);
    let name_display = if name_budget > 4 {
        ellipsize(name, FontStyle::SmallBold, name_budget, metrics)
    } else {
        String::new()
    };
    let name_w = metrics.width(FontStyle::SmallBold, &name_display);
    let title_max = width
        .saturating_sub(left_x.saturating_sub(x) + name_w + 12 + trailing_w + 8)
        .max(0);
    let title_capped = cap_line_chars(data.title, MAX_TOOL_TITLE_CHARS);
    let title_display = if title_max > 4 {
        ellipsize(title_capped.trim(), FontStyle::Small, title_max, metrics)
    } else {
        String::new()
    };
    let mut runs = Vec::new();
    if !name_display.is_empty() {
        runs.push(StyledText::new(
            name_display,
            FontStyle::SmallBold,
            PaletteRole::AccentText,
        ));
    }
    if !title_display.is_empty() {
        if !runs.is_empty() {
            runs.push(StyledText::new(
                "  ",
                FontStyle::Small,
                PaletteRole::ToolText,
            ));
        }
        runs.push(StyledText::new(
            title_display,
            FontStyle::Small,
            PaletteRole::ToolText,
        ));
    }
    if !runs.is_empty() {
        add_spans_line(
            out,
            metrics,
            left_x,
            y + (header_h - hfm.height).max(0) / 2,
            &runs,
            header_font,
        );
    }
    let right_w = status_w.saturating_add(chev_w).saturating_add(4);
    if width > right_w + 8 {
        add_spans_line(
            out,
            metrics,
            x + width - right_w - 8,
            y + (header_h - hfm.height).max(0) / 2,
            &[
                StyledText::new(status_label, FontStyle::Small, status_role),
                StyledText::new(format!(" {chev}"), header_font, PaletteRole::ToolMuted),
            ],
            header_font,
        );
    }
    out.controls.push(Control {
        rect: Rect::new(x, y, width, header_h),
        kind: ControlKind::Toggle {
            key: data.key.clone(),
        },
    });

    let mut final_h = header_h;
    if data.expanded {
        let mut cy = y + header_h + 4;
        let inner_x = x + 12.min(width.saturating_sub(1));
        let inner_w = width.saturating_sub(24).max(1);
        let mut any_body = false;

        if let Some(input) = data.input.as_deref() {
            let label_font = FontStyle::SmallBold;
            let lfm = metrics.font_metrics(label_font);
            let chip_w = chip_size("Copy", FontStyle::Small, metrics).0;
            add_spans_line(
                out,
                metrics,
                inner_x,
                cy,
                &[StyledText::new("Input", label_font, PaletteRole::ToolMuted)],
                label_font,
            );
            if inner_w >= chip_w + 8 {
                add_chip(
                    out,
                    metrics,
                    inner_x + inner_w - chip_w,
                    cy - 2,
                    "Copy",
                    ControlKind::Copy {
                        text: Arc::from(input),
                        what: "input",
                    },
                    PaletteRole::ControlText,
                    FontStyle::Small,
                );
            }
            cy += lfm.height + 4;
            let h = layout_preformatted_lines(
                out,
                next_block,
                metrics,
                inner_x,
                cy,
                inner_w,
                input,
                looks_like_diff(input),
                80,
                PaletteRole::CodeText,
                PaletteRole::CodeMuted,
            );
            cy += h + 8;
            any_body = true;
        }

        if let Some(error) = data.error.as_deref() {
            let label_font = FontStyle::SmallBold;
            let lfm = metrics.font_metrics(label_font);
            add_spans_line(
                out,
                metrics,
                inner_x,
                cy,
                &[StyledText::new("Error", label_font, PaletteRole::ErrorText)],
                label_font,
            );
            cy += lfm.height + 4;
            let h = layout_preformatted_lines(
                out,
                next_block,
                metrics,
                inner_x,
                cy,
                inner_w,
                error,
                false,
                80,
                PaletteRole::ErrorText,
                PaletteRole::ErrorMuted,
            );
            cy += h + 8;
            any_body = true;
        }

        if let Some(output) = data.output.as_deref() {
            let label_font = FontStyle::SmallBold;
            let lfm = metrics.font_metrics(label_font);
            let chip_w = chip_size("Copy", FontStyle::Small, metrics).0;
            add_spans_line(
                out,
                metrics,
                inner_x,
                cy,
                &[StyledText::new(
                    "Output",
                    label_font,
                    PaletteRole::ToolMuted,
                )],
                label_font,
            );
            if inner_w >= chip_w + 8 {
                add_chip(
                    out,
                    metrics,
                    inner_x + inner_w - chip_w,
                    cy - 2,
                    "Copy",
                    ControlKind::Copy {
                        text: Arc::from(output),
                        what: "output",
                    },
                    PaletteRole::ControlText,
                    FontStyle::Small,
                );
            }
            cy += lfm.height + 4;
            let h = layout_preformatted_lines(
                out,
                next_block,
                metrics,
                inner_x,
                cy,
                inner_w,
                output,
                looks_like_diff(output),
                MAX_TOOL_DISPLAY_LINES,
                PaletteRole::CodeText,
                PaletteRole::CodeMuted,
            );
            cy += h + 8;
            any_body = true;
        }

        for image in &data.images {
            if any_body {
                cy += 8;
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
            cy += lh + 8;
        }
        final_h = (cy + 2).max(header_h) - y;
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
    let margin = if width >= 240 {
        16
    } else if width >= 24 {
        4
    } else {
        0
    };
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
    let Some((label, body, is_error)) = notice_text(notice) else {
        return out;
    };
    let next_block = 0usize;
    let width = width.max(1);
    let margin = if width >= 240 {
        16
    } else if width >= 24 {
        4
    } else {
        0
    };
    let x = margin;
    let w = width.saturating_sub(margin * 2).max(1);
    let pad = if w >= 80 {
        10
    } else if w >= 16 {
        3
    } else {
        1
    };
    let (bg, border, text_role, label_role) = if is_error {
        (
            PaletteRole::ErrorBg,
            PaletteRole::ErrorBorder,
            PaletteRole::ErrorText,
            PaletteRole::ErrorText,
        )
    } else {
        (
            PaletteRole::NoticeBg,
            PaletteRole::NoticeBorder,
            PaletteRole::NoticeText,
            PaletteRole::NoticeAccent,
        )
    };
    let panel_idx = out.decor.len();
    out.decor
        .push(panel(Rect::new(x, 0, w, 34), 8, Some(bg), Some(border)));
    if w >= 4 {
        out.decor.push(Decor::Fill {
            rect: Rect::new(x + 1, 10, 3, 18),
            role: label_role,
        });
    }
    let label_font = FontStyle::SmallBold;
    let lfm = metrics.font_metrics(label_font);
    let label_x = x + 14.min(w.saturating_sub(1));
    add_spans_line(
        &mut out,
        metrics,
        label_x,
        pad,
        &[StyledText::new(label, label_font, label_role)],
        label_font,
    );
    let body_y = pad + lfm.height + 4;
    let inner_w = w.saturating_sub(pad * 2 + 4).max(1);
    let body = cap_chars(&body, MAX_BLOCK_CHARS);
    let wrapped = wrap_styled(
        &[StyledText::new(body, FontStyle::Small, text_role)],
        inner_w,
        metrics,
    );
    let block = next_block;
    let (h, _) = push_wrapped_lines(
        &mut out,
        metrics,
        wrapped,
        x + pad + 2.min(w.saturating_sub(1)),
        body_y,
        FontStyle::Small,
        Some(block),
    );
    let final_h = body_y + h + pad;
    if let Some(Decor::Panel { rect, .. }) = out.decor.get_mut(panel_idx) {
        rect.height = final_h;
    }
    if w >= 4
        && let Some(Decor::Fill { rect, .. }) = out.decor.get_mut(1)
    {
        rect.height = (final_h - 20).max(4);
        rect.height = rect.height.min(final_h.saturating_sub(rect.y).max(0));
    }
    out.height = final_h.max(1);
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
    let margin = if width >= 240 {
        16
    } else if width >= 24 {
        4
    } else {
        0
    };
    let x = margin;
    let w = width.saturating_sub(margin * 2).max(1);
    let pad = if w >= 100 {
        12
    } else if w >= 24 {
        4
    } else {
        1
    };
    let panel_idx = out.decor.len();
    out.decor.push(panel(
        Rect::new(x, 0, w, 40),
        10,
        Some(PaletteRole::CompactionBg),
        Some(PaletteRole::CompactionBorder),
    ));
    let accent_idx = out.decor.len();
    if w >= 4 {
        out.decor.push(Decor::Fill {
            rect: Rect::new(x + 1, 12, 3, 16),
            role: PaletteRole::CompactionAccent,
        });
    }
    let (title, is_error) = match compaction.status {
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
    let title_role = if is_error {
        PaletteRole::ErrorText
    } else {
        PaletteRole::CompactionText
    };
    let title_font = FontStyle::SmallBold;
    let tfm = metrics.font_metrics(title_font);
    let scope = if compaction.manual {
        "manual"
    } else {
        "automatic"
    };
    let meta = format!("{scope} · {}", compaction.id);
    let meta_w = metrics.width(FontStyle::Small, &meta);
    let show_meta = w > meta_w + 60;
    let title_max = if show_meta {
        w.saturating_sub(pad * 2 + 8 + meta_w + 10).max(4)
    } else {
        w.saturating_sub(pad * 2 + 8).max(4)
    };
    let title_text = ellipsize(title, title_font, title_max, metrics);
    add_spans_line(
        &mut out,
        metrics,
        x + (pad + 4).min(w.saturating_sub(1)),
        pad,
        &[StyledText::new(title_text, title_font, title_role)],
        title_font,
    );
    if show_meta {
        add_spans_line(
            &mut out,
            metrics,
            x + w - pad - meta_w,
            pad,
            &[StyledText::new(
                meta,
                FontStyle::Small,
                PaletteRole::TextFaint,
            )],
            FontStyle::Small,
        );
    }
    let mut y = pad + tfm.height + 6;
    let inner_x = x + (pad + 4).min(w.saturating_sub(1));
    let inner_w = w.saturating_sub(pad * 2 + 8).max(1);
    let mut rendered = false;
    if is_error {
        if let Some((_kind, message)) = &compaction.error {
            let capped_msg = cap_chars(message, MAX_BLOCK_CHARS);
            let wrapped = wrap_styled(
                &[StyledText::new(
                    capped_msg,
                    FontStyle::Small,
                    PaletteRole::ErrorText,
                )],
                inner_w,
                metrics,
            );
            let (h, _) = push_wrapped_lines(
                &mut out,
                metrics,
                wrapped,
                inner_x,
                y,
                FontStyle::Small,
                Some(next_block),
            );
            y += h;
            rendered = true;
        }
    } else if !compaction.summary.trim().is_empty() {
        let summary_source = cap_line_chars(compaction.summary.trim(), MAX_COMPACTION_PARSE_CHARS);
        let blocks = parse_markdown(&summary_source);
        let h = layout_markdown_blocks(
            &mut out,
            &mut next_block,
            metrics,
            &blocks,
            inner_x,
            y,
            inner_w,
            FontStyle::Small,
            PaletteRole::CompactionText,
            PaletteRole::CodeText,
            PaletteRole::InlineCodeText,
        );
        y += h;
        rendered = true;
    }
    if !rendered {
        let msg = match compaction.status {
            CompactionStatus::Running => "Summarizing the conversation…",
            CompactionStatus::Failed => "No error details were provided.",
            CompactionStatus::Completed => "Conversation history was compacted.",
        };
        let lh = add_spans_line(
            &mut out,
            metrics,
            inner_x,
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
    if let Some(Decor::Panel { rect, .. }) = out.decor.get_mut(panel_idx) {
        rect.height = y;
    }
    if w >= 4
        && let Some(Decor::Fill { rect, .. }) = out.decor.get_mut(accent_idx)
    {
        rect.height = (y - 20).max(4);
    }
    out.height = y.max(1);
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
        metrics: &mut FixedMetrics,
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
        let primary = &sessions[0].messages;
        let user = primary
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
        let user = sessions[0]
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
}
