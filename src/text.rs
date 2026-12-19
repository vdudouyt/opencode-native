//! Font styles, text measurement, and UTF-8-safe wrapping.
//!
//! Layout is pure and takes a [`TextMetrics`] implementation so it can be unit
//! tested headlessly. At runtime [`CanvasMeasurer`] queries the RSFusion canvas
//! backend so wrapping matches the native fonts that actually paint the text.

#![allow(clippy::too_many_arguments)] // wrapping helpers pass explicit cursor/state

use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::path::Path;

use rsfusion::canvas::{Canvas, FontMetrics, FontSpec};

use crate::theme::PaletteRole;

/// Transcript-redesign logical type scale. The mock's 940px card and padding
/// fit its 157-character first body line with Lato at 13px (14px overflows by
/// roughly 70px on Linux), so the design scale is pinned to the measured
/// mock geometry rather than bloating with the host theme's UI font size.
pub const DESIGN_BODY_PX: i32 = 13;
pub const DESIGN_SMALL_PX: i32 = 11;
pub const DESIGN_META_PX: i32 = 12;
pub const DESIGN_H1_PX: i32 = 20;
pub const DESIGN_H2_PX: i32 = 16;
pub const DESIGN_H3_PX: i32 = 16;
pub const DESIGN_CODE_PX: i32 = 11;

/// On Linux, prefer the bundled-installed Lato family as the design UI face
/// when it is actually present. macOS keeps the OS SF/UI theme family and
/// Windows keeps its native UI family (the theme family is only overridden
/// when a reliably installed design face is found on Linux).
#[cfg(target_os = "linux")]
fn font_file_installed(target: &'static str) -> bool {
    let mut roots = vec![
        std::path::PathBuf::from("/usr/share/fonts"),
        std::path::PathBuf::from("/usr/local/share/fonts"),
    ];
    if let Some(home) = std::env::var_os("HOME") {
        let home = std::path::PathBuf::from(home);
        roots.push(home.join(".fonts"));
        roots.push(home.join(".local/share/fonts"));
    }
    roots
        .iter()
        .any(|root| font_file_exists(root, target, 6))
}

#[cfg(target_os = "linux")]
fn lato_available() -> bool {
    use std::sync::OnceLock;
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| font_file_installed("Lato-Regular.ttf"))
}

#[cfg(target_os = "linux")]
fn lato_medium_available() -> bool {
    use std::sync::OnceLock;
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| font_file_installed("Lato-Medium.ttf"))
}

#[cfg(target_os = "linux")]
fn font_file_exists(dir: &Path, target: &str, depth: u8) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_file()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(target))
        {
            return true;
        }
        if file_type.is_dir() && depth > 0 && font_file_exists(&path, target, depth - 1) {
            return true;
        }
    }
    false
}

fn design_ui_family(theme_family: &str) -> String {
    #[cfg(target_os = "linux")]
    {
        if lato_available() {
            return "Lato".to_string();
        }
    }
    theme_family.to_string()
}

fn design_heading_family(ui_family: &str) -> String {
    #[cfg(target_os = "linux")]
    {
        if ui_family.eq_ignore_ascii_case("Lato") && lato_medium_available() {
            return "Lato Medium".to_string();
        }
    }
    ui_family.to_string()
}

/// A small set of typographic roles used by the conversation renderer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FontStyle {
    Body,
    BodyBold,
    BodyItalic,
    BodyBoldItalic,
    Small,
    SmallBold,
    SmallItalic,
    SmallBoldItalic,
    /// 12px proportional metadata/targets (tool paths), between Small and Body.
    Meta,
    H1,
    H2,
    H3,
    Code,
    CodeBold,
}

/// Resolved design UI and monospace font settings.
///
/// UI size and weight come from the mock's logical scale; the UI family comes
/// from the OS theme (preferring installed Lato on Linux) and the monospace
/// family comes from the OS theme so code still matches native fixed-pitch
/// editors. Dark/high-contrast modes keep the same geometry and rely on the
/// palette roles for adaptation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontSet {
    pub ui_family: String,
    /// Display-heading face (Lato Medium on Linux when installed), still drawn
    /// with the non-bold flag so headings stay regular/medium, not heavy.
    pub heading_family: String,
    pub ui_size: i32,
    pub ui_bold: bool,
    pub ui_italic: bool,
    pub mono_family: String,
    pub mono_size: i32,
    pub mono_bold: bool,
    pub mono_italic: bool,
}

impl Default for FontSet {
    fn default() -> Self {
        Self::from_theme(&rsfusion::theme::Theme::light())
    }
}

impl FontSet {
    pub fn from_theme(theme: &rsfusion::theme::Theme) -> Self {
        let ui = &theme.ui_font;
        let mono = &theme.monospace_font;
        let ui_family = design_ui_family(&ui.family);
        let heading_family = design_heading_family(&ui_family);
        Self {
            ui_family,
            heading_family,
            ui_size: DESIGN_BODY_PX,
            ui_bold: ui.bold,
            ui_italic: ui.italic,
            mono_family: if mono.family.is_empty() {
                "monospace".to_string()
            } else {
                mono.family.clone()
            },
            mono_size: DESIGN_CODE_PX,
            mono_bold: mono.bold,
            mono_italic: mono.italic,
        }
    }

    fn ui_spec(&self, size: i32, bold: bool, italic: bool) -> FontSpec {
        self.ui_spec_family(&self.ui_family, size, bold, italic)
    }

    fn ui_spec_family(
        &self,
        family: &str,
        size: i32,
        bold: bool,
        italic: bool,
    ) -> FontSpec {
        FontSpec {
            family: family.to_string(),
            size,
            bold,
            italic,
            underline: false,
        }
    }

    fn heading_spec(&self, size: i32) -> FontSpec {
        self.ui_spec_family(&self.heading_family, size, false, false)
    }

    /// Concrete canvas font for a semantic style at the transcript-redesign
    /// logical scale. Headings are regular weight (Canvas only exposes a bold
    /// flag, and the mock's display headings are regular/medium, not heavy);
    /// strong weight is reserved for small labels, inline bold and tool names.
    pub fn font_spec(&self, style: FontStyle) -> FontSpec {
        let body = DESIGN_BODY_PX;
        let small = DESIGN_SMALL_PX;
        let code = DESIGN_CODE_PX;
        match style {
            FontStyle::Body => self.ui_spec(body, self.ui_bold, self.ui_italic),
            FontStyle::BodyBold => self.ui_spec(body, true, self.ui_italic),
            FontStyle::BodyItalic => self.ui_spec(body, self.ui_bold, true),
            FontStyle::BodyBoldItalic => self.ui_spec(body, true, true),
            FontStyle::Small => self.ui_spec(small, self.ui_bold, self.ui_italic),
            FontStyle::SmallBold => self.ui_spec(small, true, self.ui_italic),
            FontStyle::SmallItalic => self.ui_spec(small, self.ui_bold, true),
            FontStyle::SmallBoldItalic => self.ui_spec(small, true, true),
            FontStyle::Meta => self.ui_spec(DESIGN_META_PX, self.ui_bold, self.ui_italic),
            FontStyle::H1 => self.heading_spec(DESIGN_H1_PX),
            FontStyle::H2 => self.heading_spec(DESIGN_H2_PX),
            FontStyle::H3 => self.heading_spec(DESIGN_H3_PX),
            FontStyle::Code => FontSpec {
                family: self.mono_family.clone(),
                size: code,
                bold: self.mono_bold,
                italic: self.mono_italic,
                underline: false,
            },
            FontStyle::CodeBold => FontSpec {
                family: self.mono_family.clone(),
                size: code,
                bold: true,
                italic: self.mono_italic,
                underline: false,
            },
        }
    }
}

impl FontStyle {
    pub fn bold(self) -> Self {
        match self {
            FontStyle::Body | FontStyle::BodyBold => FontStyle::BodyBold,
            FontStyle::BodyItalic | FontStyle::BodyBoldItalic => FontStyle::BodyBoldItalic,
            FontStyle::Small | FontStyle::SmallBold => FontStyle::SmallBold,
            FontStyle::SmallItalic | FontStyle::SmallBoldItalic => FontStyle::SmallBoldItalic,
            FontStyle::Meta => FontStyle::Meta,
            FontStyle::H1 => FontStyle::H1,
            FontStyle::H2 => FontStyle::H2,
            FontStyle::H3 => FontStyle::H3,
            FontStyle::Code => FontStyle::CodeBold,
            FontStyle::CodeBold => FontStyle::CodeBold,
        }
    }

    pub fn italic(self) -> Self {
        match self {
            FontStyle::Body | FontStyle::BodyItalic => FontStyle::BodyItalic,
            FontStyle::BodyBold | FontStyle::BodyBoldItalic => FontStyle::BodyBoldItalic,
            FontStyle::Small | FontStyle::SmallItalic => FontStyle::SmallItalic,
            FontStyle::SmallBold | FontStyle::SmallBoldItalic => FontStyle::SmallBoldItalic,
            FontStyle::Meta => FontStyle::Meta,
            FontStyle::H1 => FontStyle::H1,
            FontStyle::H2 => FontStyle::H2,
            FontStyle::H3 => FontStyle::H3,
            FontStyle::Code => FontStyle::Code,
            FontStyle::CodeBold => FontStyle::CodeBold,
        }
    }

    pub fn bold_italic(self) -> Self {
        self.bold().italic()
    }

    pub fn font_spec(self, fonts: &FontSet) -> FontSpec {
        fonts.font_spec(self)
    }

    pub fn size(self, fonts: &FontSet) -> i32 {
        fonts.font_spec(self).size
    }
}

/// Measurement interface used by the layout engine.
pub trait TextMetrics {
    fn width(&mut self, style: FontStyle, text: &str) -> i32;
    fn font_metrics(&mut self, style: FontStyle) -> FontMetrics;
}

/// Real canvas metrics, with a tiny per-pass cache so wrapping a message does
/// not measure the same word repeatedly across the backend boundary.
///
/// Uses `Canvas::with_theme` with the theme's resolved font specs so layout and
/// native widgets share the same default UI/UI-fixed-pitch fonts.
pub struct CanvasMeasurer {
    scratch: Canvas,
    fonts: FontSet,
    metrics_cache: HashMap<FontStyle, FontMetrics>,
    width_cache: HashMap<(FontStyle, String), i32>,
}

impl Default for CanvasMeasurer {
    fn default() -> Self {
        Self::new()
    }
}

impl CanvasMeasurer {
    pub fn new() -> Self {
        Self::from_theme(&rsfusion::theme::current())
    }

    pub fn from_theme(theme: &rsfusion::theme::Theme) -> Self {
        let fonts = FontSet::from_theme(theme);
        Self {
            scratch: Canvas::with_theme(1, 1, theme.clone()),
            fonts,
            metrics_cache: HashMap::new(),
            width_cache: HashMap::new(),
        }
    }

    pub fn fonts(&self) -> &FontSet {
        &self.fonts
    }

    fn select(&mut self, style: FontStyle) {
        let spec = self.fonts.font_spec(style);
        self.scratch.set_font_spec(&spec);
        self.scratch.commands.clear();
    }
}

impl TextMetrics for CanvasMeasurer {
    fn width(&mut self, style: FontStyle, text: &str) -> i32 {
        if text.is_empty() {
            return 0;
        }
        let key = (style, text.to_owned());
        if let Some(&w) = self.width_cache.get(&key) {
            return w;
        }
        self.select(style);
        let (w, _) = self.scratch.measure_text(text);
        let w = w.max(0);
        // Keep the cache bounded; message layout passes rarely repeat more than
        // a few hundred distinct words.
        if self.width_cache.len() > 4096 {
            self.width_cache.clear();
        }
        self.width_cache.insert(key, w);
        w
    }

    fn font_metrics(&mut self, style: FontStyle) -> FontMetrics {
        if let Some(&fm) = self.metrics_cache.get(&style) {
            return fm;
        }
        self.select(style);
        let fm = self.scratch.font_metrics();
        let fm = FontMetrics {
            height: fm.height.max(fm.ascent + fm.descent).max(1),
            ascent: fm.ascent.max(1),
            descent: fm.descent.max(0),
        };
        self.metrics_cache.insert(style, fm);
        fm
    }
}

/// Deterministic metrics for headless layout tests.
#[derive(Clone, Debug)]
pub struct FixedMetrics {
    /// Extra width added per character for non-ASCII code points.
    pub wide_extra: i32,
}

impl Default for FixedMetrics {
    fn default() -> Self {
        Self { wide_extra: 3 }
    }
}

impl FixedMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    fn char_width(&self, style: FontStyle, ch: char) -> i32 {
        let fonts = FontSet::default();
        let spec = fonts.font_spec(style);
        let base =
            if spec.family == "monospace" || spec.family.to_ascii_lowercase().contains("mono") {
                (spec.size * 6 + 5) / 10
            } else if spec.bold {
                (spec.size * 7 + 5) / 10
            } else {
                (spec.size * 6 + 5) / 10
            };
        base.max(1) + if ch.is_ascii() { 0 } else { self.wide_extra }
    }
}

impl TextMetrics for FixedMetrics {
    fn width(&mut self, style: FontStyle, text: &str) -> i32 {
        text.chars().map(|c| self.char_width(style, c)).sum()
    }

    fn font_metrics(&mut self, style: FontStyle) -> FontMetrics {
        let fonts = FontSet::default();
        let size = style.size(&fonts);
        let height = size + 5;
        let ascent = size + 1;
        FontMetrics {
            height,
            ascent,
            descent: height - ascent,
        }
    }
}

/// One styled run of text before line placement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyledText {
    pub text: String,
    pub font: FontStyle,
    pub role: PaletteRole,
    pub background: Option<PaletteRole>,
    pub underline: bool,
}

impl StyledText {
    pub fn new(text: impl Into<String>, font: FontStyle, role: PaletteRole) -> Self {
        Self {
            text: text.into(),
            font,
            role,
            background: None,
            underline: false,
        }
    }
}

/// One wrapped visual line. `wraps_from_prev` is true when the line is a
/// continuation created by width wrapping rather than a hard line break.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrappedLine {
    pub runs: Vec<StyledText>,
    pub width: i32,
    pub wraps_from_prev: bool,
}

impl WrappedLine {
    pub fn plain_text(&self) -> String {
        let mut out = String::new();
        for run in &self.runs {
            out.push_str(&run.text);
        }
        out
    }

    pub fn is_blank(&self) -> bool {
        self.runs.iter().all(|r| r.text.trim().is_empty())
    }
}

#[derive(Debug)]
enum Token {
    Word(Vec<StyledText>),
    Space(StyledText),
    Newline,
}

fn push_piece(pieces: &mut Vec<StyledText>, ch: char, template: &StyledText) {
    if let Some(last) = pieces.last_mut()
        && last.font == template.font
        && last.role == template.role
        && last.background == template.background
        && last.underline == template.underline
    {
        last.text.push(ch);
        return;
    }
    let mut next = template.clone();
    next.text.clear();
    next.text.push(ch);
    pieces.push(next);
}

fn tokenize(spans: &[StyledText]) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut word: Vec<StyledText> = Vec::new();
    let mut pending_space: Option<StyledText> = None;
    let flush_word = |word: &mut Vec<StyledText>, tokens: &mut Vec<Token>| {
        if !word.is_empty() {
            tokens.push(Token::Word(std::mem::take(word)));
        }
    };

    for span in spans {
        for ch in span.text.chars() {
            if ch == '\n' {
                flush_word(&mut word, &mut tokens);
                tokens.push(Token::Newline);
                pending_space = None;
            } else if ch.is_whitespace() {
                flush_word(&mut word, &mut tokens);
                if pending_space.is_none() {
                    let mut sp = span.clone();
                    sp.text = " ".to_string();
                    pending_space = Some(sp);
                }
            } else {
                if let Some(sp) = pending_space.take() {
                    tokens.push(Token::Space(sp));
                }
                push_piece(&mut word, ch, span);
            }
        }
    }
    flush_word(&mut word, &mut tokens);
    tokens
}

fn measure_pieces(runs: &[StyledText], metrics: &mut dyn TextMetrics) -> i32 {
    runs.iter()
        .map(|r| metrics.width(r.font, &r.text))
        .sum::<i32>()
        .max(0)
}

fn merge_run(runs: &mut Vec<StyledText>, run: StyledText) {
    if run.text.is_empty() {
        return;
    }
    if let Some(last) = runs.last_mut()
        && last.font == run.font
        && last.role == run.role
        && last.background == run.background
        && last.underline == run.underline
    {
        last.text.push_str(&run.text);
        return;
    }
    runs.push(run);
}

fn flush_line(
    lines: &mut Vec<WrappedLine>,
    cur_runs: &mut Vec<StyledText>,
    cur_width: &mut i32,
    wraps_from_prev: bool,
) {
    let runs = std::mem::take(cur_runs);
    let width = *cur_width;
    *cur_width = 0;
    lines.push(WrappedLine {
        runs,
        width,
        wraps_from_prev,
    });
}

fn push_char_run(runs: &mut Vec<StyledText>, ch: char, template: &StyledText) {
    if let Some(last) = runs.last_mut() {
        if last.font == template.font
            && last.role == template.role
            && last.background == template.background
            && last.underline == template.underline
            && last.text.len() < 4096
        {
            last.text.push(ch);
            return;
        }
        // Start a new run when the style changes (or the run gets very long).
        let mut next = template.clone();
        next.text = ch.to_string();
        runs.push(next);
    } else {
        let mut next = template.clone();
        next.text = ch.to_string();
        runs.push(next);
    }
}

fn append_word_split(
    lines: &mut Vec<WrappedLine>,
    cur_runs: &mut Vec<StyledText>,
    cur_width: &mut i32,
    cur_wraps: &mut bool,
    line_started: &mut bool,
    word: &[StyledText],
    max_width: i32,
    metrics: &mut dyn TextMetrics,
) {
    let mut buf = [0u8; 4];
    for piece in word {
        let template = StyledText {
            text: String::new(),
            font: piece.font,
            role: piece.role,
            background: piece.background,
            underline: piece.underline,
        };
        for ch in piece.text.chars() {
            let ch_str = ch.encode_utf8(&mut buf);
            let ch_w = metrics.width(template.font, ch_str).max(1);
            if *line_started && *cur_width + ch_w > max_width {
                flush_line(lines, cur_runs, cur_width, *cur_wraps);
                *cur_wraps = true;
                *line_started = false;
            }
            push_char_run(cur_runs, ch, &template);
            *cur_width += ch_w;
            *line_started = true;
        }
    }
}

/// Word-wrap styled text to `max_width`. Width semantics are exact (no hyphen
/// insertion); words longer than a line are broken at UTF-8 character
/// boundaries so no input can cause an infinite loop or invalid slice.
pub fn wrap_styled(
    spans: &[StyledText],
    max_width: i32,
    metrics: &mut dyn TextMetrics,
) -> Vec<WrappedLine> {
    let max_width = max_width.max(1);
    let tokens = tokenize(spans);
    let mut lines: Vec<WrappedLine> = Vec::new();
    let mut cur_runs: Vec<StyledText> = Vec::new();
    let mut cur_width = 0i32;
    let mut cur_wraps = false;
    let mut line_started = false;
    let mut pending_space: Option<StyledText> = None;
    let mut saw_any = false;

    for token in tokens {
        match token {
            Token::Word(word) => {
                saw_any = true;
                let word_width = measure_pieces(&word, metrics);
                let space_w = pending_space
                    .as_ref()
                    .map(|s| metrics.width(s.font, &s.text))
                    .unwrap_or(0);

                if line_started && cur_width + space_w + word_width > max_width {
                    flush_line(&mut lines, &mut cur_runs, &mut cur_width, cur_wraps);
                    cur_wraps = true;
                    line_started = false;
                    pending_space = None;
                }

                if !line_started {
                    if word_width <= max_width {
                        for run in &word {
                            merge_run(&mut cur_runs, run.clone());
                        }
                        cur_width = word_width;
                        line_started = true;
                    } else {
                        append_word_split(
                            &mut lines,
                            &mut cur_runs,
                            &mut cur_width,
                            &mut cur_wraps,
                            &mut line_started,
                            &word,
                            max_width,
                            metrics,
                        );
                    }
                } else {
                    if let Some(space) = pending_space.take()
                        && cur_width + space_w + word_width <= max_width
                    {
                        merge_run(&mut cur_runs, space);
                        cur_width += space_w;
                    }
                    // After wrapping, the pending space was dropped above.
                    if cur_width + word_width <= max_width {
                        for run in &word {
                            merge_run(&mut cur_runs, run.clone());
                        }
                        cur_width += word_width;
                    } else {
                        append_word_split(
                            &mut lines,
                            &mut cur_runs,
                            &mut cur_width,
                            &mut cur_wraps,
                            &mut line_started,
                            &word,
                            max_width,
                            metrics,
                        );
                    }
                }
                pending_space = None;
            }
            Token::Space(space) => {
                if line_started {
                    pending_space = Some(space);
                }
            }
            Token::Newline => {
                saw_any = true;
                flush_line(&mut lines, &mut cur_runs, &mut cur_width, cur_wraps);
                cur_wraps = false;
                line_started = false;
                pending_space = None;
            }
        }
    }

    if line_started || (!saw_any && lines.is_empty()) || (lines.is_empty() && cur_runs.is_empty()) {
        flush_line(&mut lines, &mut cur_runs, &mut cur_width, cur_wraps);
    } else if !cur_runs.is_empty() || pending_space.is_some() {
        // A trailing hard newline already flushed the content; don't add an
        // extra empty line for it.
    }
    if lines.is_empty() {
        lines.push(WrappedLine {
            runs: Vec::new(),
            width: 0,
            wraps_from_prev: false,
        });
    }
    lines
}

/// Wrap one line of code: every character (including leading whitespace) is
/// preserved; only line breaks are inserted when the width is exceeded.
pub fn wrap_code_line(
    text: &str,
    max_width: i32,
    font: FontStyle,
    role: PaletteRole,
    metrics: &mut dyn TextMetrics,
) -> Vec<WrappedLine> {
    let max_width = max_width.max(1);
    let template = StyledText::new(String::new(), font, role);
    let mut lines = Vec::new();
    let mut runs: Vec<StyledText> = Vec::new();
    let mut width = 0i32;
    let mut wraps_from_prev = false;
    let mut buf = [0u8; 4];

    for ch in text.chars() {
        let ch_str = ch.encode_utf8(&mut buf);
        let ch_w = metrics.width(font, ch_str).max(1);
        if width > 0 && width + ch_w > max_width {
            flush_line(&mut lines, &mut runs, &mut width, wraps_from_prev);
            wraps_from_prev = true;
        }
        push_char_run(&mut runs, ch, &template);
        width += ch_w;
    }
    if !runs.is_empty() || lines.is_empty() {
        flush_line(&mut lines, &mut runs, &mut width, wraps_from_prev);
    }
    lines
}

/// Concatenate all run text of a wrapped line.
pub fn wrapped_plain_text(line: &WrappedLine) -> String {
    line.plain_text()
}

/// Character offset (not byte offset) nearest to `x` within a wrapped line.
/// Coordinates are relative to the line's left edge. Never panics, including
/// for combining marks, emoji, or x far outside the line.
pub fn char_offset_at_x(line: &WrappedLine, x: i32, metrics: &mut dyn TextMetrics) -> usize {
    if x <= 0 {
        return 0;
    }
    let mut cursor_x = 0i32;
    let mut offset = 0usize;
    let mut buf = [0u8; 4];
    for run in &line.runs {
        for ch in run.text.chars() {
            let ch_str = ch.encode_utf8(&mut buf);
            let w = metrics.width(run.font, ch_str).max(1);
            if x < cursor_x + (w + 1) / 2 {
                return offset;
            }
            cursor_x += w;
            offset += 1;
        }
    }
    offset
}

/// Horizontal offset (relative to the line's left edge) of a character
/// boundary in the wrapped line. Clamped to the line range.
pub fn x_for_char_offset(
    line: &WrappedLine,
    char_offset: usize,
    metrics: &mut dyn TextMetrics,
) -> i32 {
    let mut cursor_x = 0i32;
    let mut offset = 0usize;
    let mut buf = [0u8; 4];
    for run in &line.runs {
        for ch in run.text.chars() {
            if offset >= char_offset {
                return cursor_x;
            }
            let ch_str = ch.encode_utf8(&mut buf);
            cursor_x += metrics.width(run.font, ch_str).max(1);
            offset += 1;
        }
    }
    cursor_x
}

/// Number of Unicode scalar values in a wrapped line.
pub fn char_count(line: &WrappedLine) -> usize {
    line.runs.iter().map(|r| r.text.chars().count()).sum()
}

/// Extract substring `[start_char, end_char)` by character offsets.
pub fn substring_chars(line: &WrappedLine, start_char: usize, end_char: usize) -> String {
    if end_char <= start_char {
        return String::new();
    }
    let mut out = String::new();
    let mut index = 0usize;
    for run in &line.runs {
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

/// Return a single-line rendering clipped with an ellipsis when it exceeds
/// `max_width`. Stays on character boundaries.
pub fn ellipsize(
    text: &str,
    style: FontStyle,
    max_width: i32,
    metrics: &mut dyn TextMetrics,
) -> String {
    if max_width <= 0 {
        return String::new();
    }
    if metrics.width(style, text) <= max_width {
        return text.to_string();
    }
    let ellipsis = "…";
    let ell_w = metrics.width(style, ellipsis);
    if ell_w > max_width {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0i32;
    for ch in text.chars() {
        if ch == '\n' || ch == '\r' {
            break;
        }
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        let w = metrics.width(style, s);
        if used + w + ell_w > max_width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push_str(ellipsis);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::PaletteRole;

    fn body(text: &str) -> Vec<StyledText> {
        vec![StyledText::new(text, FontStyle::Body, PaletteRole::Text)]
    }

    fn joined(lines: &[WrappedLine]) -> Vec<String> {
        lines.iter().map(|l| l.plain_text()).collect()
    }

    #[test]
    fn wraps_words_at_width() {
        let mut m = FixedMetrics::new();
        // Each body char is 8px wide in FixedMetrics; 56px fits 7 chars.
        let lines = wrap_styled(&body("one two three"), 70, &mut m);
        assert_eq!(joined(&lines), vec!["one two", "three"]);
        assert!(!lines[0].wraps_from_prev);
        assert!(lines[1].wraps_from_prev);
    }

    #[test]
    fn breaks_overlong_words_without_losing_characters() {
        let mut m = FixedMetrics::new();
        let long = "abcdefghijklmnopqrstuvwxyz";
        let lines = wrap_styled(&body(long), 32, &mut m);
        let rebuilt: String = lines.iter().map(|l| l.plain_text()).collect();
        assert_eq!(rebuilt, long);
        assert!(lines.len() > 1);
        assert!(lines.iter().all(|l| l.width <= 32));
        assert!(lines[1..].iter().all(|l| l.wraps_from_prev));
    }

    #[test]
    fn handles_utf8_long_words_and_emoji_without_panicking() {
        let mut m = FixedMetrics::new();
        let text = "你好世界🚀✨héllö supercalifragilistic";
        let lines = wrap_styled(&body(text), 48, &mut m);
        let rebuilt: String = lines.iter().map(|l| l.plain_text()).collect();
        assert_eq!(rebuilt.replace(' ', ""), text.replace(' ', ""));
        for line in &lines {
            assert!(line.plain_text().is_char_boundary(0));
        }
    }

    #[test]
    fn preserves_explicit_newlines_and_blank_lines() {
        let mut m = FixedMetrics::new();
        let lines = wrap_styled(&body("first\n\nthird line"), 500, &mut m);
        assert_eq!(joined(&lines), vec!["first", "", "third line"]);
        assert!(!lines[1].wraps_from_prev);
        assert!(!lines[2].wraps_from_prev);
    }

    #[test]
    fn empty_input_yields_one_blank_line() {
        let mut m = FixedMetrics::new();
        let lines = wrap_styled(&[], 100, &mut m);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].width, 0);
        let empty_span = vec![StyledText::new("", FontStyle::Body, PaletteRole::Text)];
        let lines = wrap_styled(&empty_span, 100, &mut m);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].runs.is_empty());
    }

    #[test]
    fn code_wrapping_preserves_spaces_and_breaks_chars() {
        let mut m = FixedMetrics::new();
        let lines = wrap_code_line(
            "    let x = 1;",
            40,
            FontStyle::Code,
            PaletteRole::CodeText,
            &mut m,
        );
        let rebuilt: String = lines.iter().map(|l| l.plain_text()).collect();
        assert_eq!(rebuilt, "    let x = 1;");
        assert!(lines.len() > 1);
        assert!(lines[0].plain_text().starts_with("    "));
        let blank = wrap_code_line("", 30, FontStyle::Code, PaletteRole::CodeText, &mut m);
        assert_eq!(blank.len(), 1);
        assert_eq!(blank[0].width, 0);
    }

    #[test]
    fn multipart_spans_wrap_without_splitting_adjacent_styled_words() {
        let mut m = FixedMetrics::new();
        let spans = vec![
            StyledText::new("hello", FontStyle::Body, PaletteRole::Text),
            StyledText::new("world", FontStyle::BodyBold, PaletteRole::Text),
            StyledText::new(" again", FontStyle::Body, PaletteRole::Text),
        ];
        let lines = wrap_styled(&spans, 200, &mut m);
        assert_eq!(joined(&lines), vec!["helloworld again"]);
        assert_eq!(lines[0].runs[0].text, "hello");
        assert_eq!(lines[0].runs[1].text, "world");
    }

    #[test]
    fn single_char_wider_than_line_still_advances() {
        let mut m = FixedMetrics::new();
        let lines = wrap_styled(&body("界界界"), 5, &mut m);
        let rebuilt: String = lines.iter().map(|l| l.plain_text()).collect();
        assert_eq!(rebuilt, "界界界");
    }

    #[test]
    fn char_offset_roundtrips_at_utf8_boundaries() {
        let mut m = FixedMetrics::new();
        let spans = vec![
            StyledText::new("ab", FontStyle::Body, PaletteRole::Text),
            StyledText::new("你", FontStyle::Body, PaletteRole::Text),
        ];
        let lines = wrap_styled(&spans, 500, &mut m);
        let line = &lines[0];
        assert_eq!(char_count(line), 3);
        let x0 = x_for_char_offset(line, 0, &mut m);
        let x1 = x_for_char_offset(line, 1, &mut m);
        let x2 = x_for_char_offset(line, 2, &mut m);
        let x3 = x_for_char_offset(line, 3, &mut m);
        assert_eq!(x0, 0);
        assert!(x1 > x0 && x2 > x1 && x3 > x2);
        assert_eq!(char_offset_at_x(line, -50, &mut m), 0);
        assert_eq!(char_offset_at_x(line, x1, &mut m), 1);
        assert_eq!(char_offset_at_x(line, x3 + 50, &mut m), 3);
        assert_eq!(substring_chars(line, 1, 3), "b你");
    }

    #[test]
    fn ellipsize_respects_width_and_utf8() {
        let mut m = FixedMetrics::new();
        let s = ellipsize("a very long title 你好", FontStyle::Body, 80, &mut m);
        assert!(s.ends_with('…'));
        assert!(m.width(FontStyle::Body, &s) <= 80);
        assert_eq!(ellipsize("short", FontStyle::Body, 200, &mut m), "short");
    }

    #[test]
    fn design_font_scale_prefers_lato_on_linux_and_keeps_headings_regular() {
        let mut theme = rsfusion::theme::Theme::light();
        theme.ui_font.family = "OS UI".into();
        theme.monospace_font.family = "OS Mono".into();
        let fonts = FontSet::from_theme(&theme);
        #[cfg(target_os = "linux")]
        {
            if lato_available() {
                assert_eq!(fonts.ui_family, "Lato");
            } else {
                assert_eq!(fonts.ui_family, "OS UI");
            }
        }
        #[cfg(not(target_os = "linux"))]
        assert_eq!(fonts.ui_family, "OS UI");
        assert_eq!(fonts.mono_family, "OS Mono");
        assert_eq!(fonts.ui_size, DESIGN_BODY_PX);
        assert_eq!(fonts.mono_size, DESIGN_CODE_PX);

        let body = fonts.font_spec(FontStyle::Body);
        assert_eq!(body.size, 13);
        assert!(!body.bold);
        assert_eq!(fonts.font_spec(FontStyle::SmallBold).size, 11);
        assert!(fonts.font_spec(FontStyle::SmallBold).bold);
        assert_eq!(fonts.font_spec(FontStyle::Meta).size, 12);
        assert!(!fonts.font_spec(FontStyle::Meta).bold);
        assert_eq!(fonts.font_spec(FontStyle::Code).size, 11);
        assert_eq!(fonts.font_spec(FontStyle::CodeBold).size, 11);
        for heading in [FontStyle::H1, FontStyle::H2, FontStyle::H3] {
            let spec = fonts.font_spec(heading);
            assert!(!spec.bold, "{heading:?} should use regular weight");
            assert!(!spec.italic);
        }
        assert_eq!(fonts.font_spec(FontStyle::H2).size, 16);
        assert_eq!(fonts.font_spec(FontStyle::H3).size, 16);
        #[cfg(target_os = "linux")]
        if lato_medium_available() && fonts.ui_family == "Lato" {
            assert_eq!(fonts.heading_family, "Lato Medium");
            assert_eq!(fonts.font_spec(FontStyle::H3).family, "Lato Medium");
        }
        assert!(!fonts.font_spec(FontStyle::H3).bold);
        // The OS theme remains authoritative for monospace and fallback UI.
        assert!(FixedMetrics::new().font_metrics(FontStyle::Body).height > 0);
    }
}
