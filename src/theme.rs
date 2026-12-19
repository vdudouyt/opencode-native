//! Application palette and theme resolution.
//!
//! `rsfusion::theme::current()` is the authoritative OS-resolved base theme
//! (generic palette + default UI/monospace fonts). This module maps those
//! generic roles into the richer semantic roles the conversation widget uses,
//! deriving surfaces, diff colors, tool/error tints and controls from the OS
//! colors so default light/dark/high-contrast appearance follows the platform.
//!
//! The app always follows the OS-resolved theme: RSFusion does not currently
//! provide an app-wide native override for window/container/control colors, so
//! a forced light/dark toggle would leave mismatched native gaps. A manual
//! "Refresh theme" action re-queries `theme::current()` for platforms that do
//! not emit a theme-change notification yet. When RSFusion evolves its generic
//! palette, only this file needs to change.

use rsfusion::theme as rs_theme;
use rsfusion::types::Color;

/// Effective appearance used to paint the app palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeMode {
    Light,
    Dark,
}

impl ThemeMode {
    pub fn label(self) -> &'static str {
        match self {
            ThemeMode::Light => "Light",
            ThemeMode::Dark => "Dark",
        }
    }
}

/// A resolved theme combining the OS-resolved base theme, the effective
/// appearance and the app-specific palette/fonts.
#[derive(Clone, Debug)]
pub struct ResolvedTheme {
    /// Effective theme snapshot for Canvas::with_theme / FontSet, sourced from
    /// the OS-resolved base theme (palette, dark flag and fonts together).
    pub canvas_theme: rs_theme::Theme,
    /// Richer app palette derived from the OS-resolved generic palette.
    pub palette: Palette,
    pub mode: ThemeMode,
}

impl ResolvedTheme {
    /// Resolve the current OS theme (palette + fonts).
    pub fn resolve() -> Self {
        Self::from_base(rs_theme::current())
    }

    /// Resolve from a supplied base theme (used by tests and by the app's
    /// `prepare` hook after querying the active backend).
    pub fn from_base(base: rs_theme::Theme) -> Self {
        let mode = if base.dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        };
        let palette = Palette::from_rsfusion(&base.palette, mode);
        Self {
            canvas_theme: base,
            palette,
            mode,
        }
    }
}

/// A semantic colour slot used by the self-drawn conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PaletteRole {
    CanvasBg,
    Surface,
    Border,
    Text,
    TextMuted,
    /// Subtle secondary metadata (timestamps, tool targets). Standard light
    /// uses the mock's #9a9aa0; dark/high-contrast themes fit it to 4.5:1.
    TextSubtle,
    TextFaint,
    Accent,
    /// Bright mock accent-label blue in standard light; fitted in dark/high
    /// contrast.
    AccentLabel,
    /// Contrast-fitted accent for labels/links drawn on tinted panels.
    AccentText,

    UserBg,
    UserBorder,
    UserText,
    UserMuted,

    AssistantBg,
    AssistantBorder,

    ReasoningBg,
    ReasoningBorder,
    ReasoningText,

    CodeBg,
    CodeHeaderBg,
    CodeBorder,
    CodeText,
    CodeMuted,
    CodeKeyword,
    CodeString,

    InlineCodeBg,
    InlineCodeText,

    ToolBg,
    ToolBorder,
    ToolText,
    ToolMuted,
    ToolOk,
    ToolRunning,
    ToolError,
    /// Vivid success fill used by check-circle icons.
    Success,
    /// Vivid error fill used by alert-circle icons.
    ErrorIcon,

    DiffAddBg,
    DiffAddText,
    DiffDelBg,
    DiffDelText,
    DiffHunkBg,
    DiffHunkText,

    ErrorBg,
    ErrorBorder,
    ErrorText,
    ErrorMuted,

    NoticeBg,
    NoticeBorder,
    NoticeText,
    NoticeAccent,

    CompactionBg,
    CompactionBorder,
    CompactionText,
    CompactionAccent,

    SelectionBg,
    ScrollbarTrack,
    ScrollbarThumb,
    ScrollbarThumbHover,

    ControlBg,
    ControlBgHover,
    ControlBorder,
    ControlText,

    BadgeBg,
    BadgeText,

    ToastBg,
    ToastText,
}

/// A complete concrete palette, always resolved (never `Color::Inherit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub mode: ThemeMode,
    pub canvas_bg: Color,
    pub surface: Color,
    pub surface_alt: Color,
    pub border: Color,
    pub text: Color,
    pub text_muted: Color,
    pub text_subtle: Color,
    pub text_faint: Color,
    pub accent: Color,
    pub accent_contrast: Color,
    pub accent_label: Color,
    pub accent_text: Color,

    pub user_bg: Color,
    pub user_border: Color,
    pub user_text: Color,
    pub user_muted: Color,

    pub assistant_bg: Color,
    pub assistant_border: Color,

    pub reasoning_bg: Color,
    pub reasoning_border: Color,
    pub reasoning_text: Color,

    pub code_bg: Color,
    pub code_header_bg: Color,
    pub code_border: Color,
    pub code_text: Color,
    pub code_muted: Color,
    pub code_keyword: Color,
    pub code_string: Color,

    pub inline_code_bg: Color,
    pub inline_code_text: Color,

    pub tool_bg: Color,
    pub tool_border: Color,
    pub tool_text: Color,
    pub tool_muted: Color,
    pub tool_ok: Color,
    pub tool_running: Color,
    pub tool_error: Color,
    pub success: Color,
    pub error_icon: Color,

    pub diff_add_bg: Color,
    pub diff_add_text: Color,
    pub diff_del_bg: Color,
    pub diff_del_text: Color,
    pub diff_hunk_bg: Color,
    pub diff_hunk_text: Color,

    pub error_bg: Color,
    pub error_border: Color,
    pub error_text: Color,
    pub error_muted: Color,

    pub notice_bg: Color,
    pub notice_border: Color,
    pub notice_text: Color,
    pub notice_accent: Color,

    pub compaction_bg: Color,
    pub compaction_border: Color,
    pub compaction_text: Color,
    pub compaction_accent: Color,

    pub selection_bg: Color,
    pub scrollbar_track: Color,
    pub scrollbar_thumb: Color,
    pub scrollbar_thumb_hover: Color,

    pub control_bg: Color,
    pub control_bg_hover: Color,
    pub control_border: Color,
    pub control_text: Color,

    pub badge_bg: Color,
    pub badge_text: Color,

    pub toast_bg: Color,
    pub toast_text: Color,
}

impl Default for Palette {
    fn default() -> Self {
        // Deterministic light fallback for headless tests / default widget state.
        Self::from_rsfusion(&rs_theme::Palette::light(), ThemeMode::Light)
    }
}

impl Palette {
    /// Derive the richer app palette from RSFusion's generic OS palette.
    ///
    /// Primary roles map directly to OS colors; secondary roles are low-key
    /// blends of the OS foreground/background/accent/success/error colors and
    /// text colors are checked for readable contrast against their own panels.
    pub fn from_rsfusion(generic: &rs_theme::Palette, mode: ThemeMode) -> Self {
        let dark = mode == ThemeMode::Dark;
        let generic_bg = concrete(generic.background);
        let generic_fg = concrete(generic.foreground);
        let generic_border = concrete(generic.border);
        let high_contrast = contrast_ratio(generic_fg, generic_bg) >= 12.0
            && contrast_ratio(generic_border, generic_bg) >= 7.0;
        let mock_light = !dark && !high_contrast;

        // Light standard appearance follows the transcript-redesign mock
        // tokens exactly; dark/high-contrast OS themes keep deriving from the
        // OS-resolved palette so accessibility settings still flow through.
        let (
            canvas_bg,
            surface,
            border,
            base_text,
            base_muted,
            accent,
            selection,
            link,
            error,
            success,
        ) = if mock_light {
            (
                rgb(0xf5, 0xf5, 0xf7),
                rgb(0xff, 0xff, 0xff),
                rgb(0xe2, 0xe2, 0xe7),
                rgb(0x1d, 0x1d, 0x1f),
                rgb(0x6e, 0x6e, 0x73),
                rgb(0x00, 0x7a, 0xff),
                rgb(0xb6, 0xd7, 0xff),
                rgb(0x00, 0x7a, 0xff),
                rgb(0xd7, 0x00, 0x15),
                rgb(0x28, 0xc8, 0x40),
            )
        } else {
            (
                generic_bg,
                concrete(generic.surface),
                generic_border,
                generic_fg,
                concrete(generic.muted_foreground),
                concrete(generic.accent),
                concrete(generic.selection),
                concrete(generic.link),
                concrete(generic.error),
                concrete(generic.success),
            )
        };
        let text = fit_text_on(base_text, &[canvas_bg, surface], base_text);
        let text_muted = fit_text_on(base_muted, &[canvas_bg, surface], text);

        // Standard light uses the mock's subtle secondary metadata token
        // directly (intentional low-emphasis timestamps/tool targets). Dark
        // and high-contrast modes keep a fitted variant at 4.5:1.
        let text_subtle = if mock_light {
            rgb(0x9a, 0x9a, 0xa0)
        } else {
            fit_text_on(
                mix(base_muted, canvas_bg, 0.18),
                &[canvas_bg, surface],
                text,
            )
        };
        // Faint labels still need WCAG AA 4.5:1 for small text. Keep them a
        // little softer than muted text, but fit the contrast to both canvas
        // and card surfaces.
        let text_faint = fit_text_on(
            mix(text_muted, canvas_bg, 0.18),
            &[canvas_bg, surface],
            text,
        );
        let accent_contrast = [rgb(0x00, 0x00, 0x00), rgb(0xff, 0xff, 0xff)]
            .into_iter()
            .max_by(|a, b| {
                contrast_ratio(*a, accent)
                    .partial_cmp(&contrast_ratio(*b, accent))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .unwrap_or(rgb(0xff, 0xff, 0xff));

        let user_bg = if mock_light {
            rgb(0xe8, 0xf1, 0xff)
        } else {
            mix(surface, accent, if dark { 0.16 } else { 0.12 })
        };
        let user_border = if mock_light {
            rgb(0xc4, 0xdd, 0xfb)
        } else {
            mix(border, accent, 0.42)
        };
        let user_text = fit_text(text, user_bg, text);
        let user_muted = fit_text(text_muted, user_bg, text);

        let assistant_bg = surface;
        let assistant_border = border;

        let reasoning_bg = if mock_light {
            mix(surface, canvas_bg, 0.55)
        } else {
            mix(surface, canvas_bg, 0.42)
        };
        let reasoning_border = if mock_light {
            border
        } else {
            mix(border, text, 0.08)
        };
        let reasoning_text = fit_text(text_muted, reasoning_bg, text);

        let code_bg = if mock_light {
            rgb(0xf7, 0xf7, 0xfa)
        } else {
            mix(canvas_bg, surface, 0.45)
        };
        let code_header_bg = if mock_light {
            rgb(0xef, 0xef, 0xf3)
        } else {
            mix(surface, canvas_bg, 0.55)
        };
        let code_border = border;
        let code_text = fit_text(text, code_bg, text);
        let code_muted = fit_text_on(text_muted, &[code_header_bg, code_bg], text);
        let code_keyword = if mock_light {
            fit_text_on(rgb(0x05, 0x50, 0xae), &[code_bg], text)
        } else {
            fit_text_on(mix(link, text, 0.15), &[code_bg], text)
        };
        let code_string = if mock_light {
            fit_text_on(rgb(0x0a, 0x6e, 0x2f), &[code_bg], text)
        } else {
            fit_text_on(success, &[code_bg], text)
        };

        let inline_code_bg = if mock_light {
            rgb(0xef, 0xef, 0xf3)
        } else {
            mix(surface, text, 0.10)
        };
        let inline_code_text = if mock_light {
            fit_text_on(text, &[inline_code_bg], text)
        } else {
            fit_text_on(mix(text, link, 0.22), &[inline_code_bg], text)
        };

        let tool_bg = if mock_light {
            surface
        } else {
            mix(surface, canvas_bg, 0.35)
        };
        let tool_border = border;
        let tool_text = fit_text(text, tool_bg, text);
        let tool_muted = fit_text(text_muted, tool_bg, text);
        let tool_ok = fit_text_on(success, &[tool_bg], text);
        let tool_running = fit_text(accent, tool_bg, text);
        let tool_error = fit_text(error, tool_bg, text);
        let success_icon = if mock_light {
            rgb(0x28, 0xc8, 0x40)
        } else {
            concrete(generic.success)
        };
        let error_icon = if mock_light {
            rgb(0xff, 0x3b, 0x30)
        } else {
            concrete(generic.error)
        };

        let diff_add_bg = mix(surface, success, if dark { 0.20 } else { 0.14 });
        let diff_add_text = fit_text(
            mix(success, text, if dark { 0.18 } else { 0.12 }),
            diff_add_bg,
            text,
        );
        let diff_del_bg = mix(surface, error, if dark { 0.20 } else { 0.14 });
        let diff_del_text = fit_text(
            mix(error, text, if dark { 0.12 } else { 0.10 }),
            diff_del_bg,
            text,
        );
        let diff_hunk_bg = mix(surface, accent, if dark { 0.16 } else { 0.12 });
        let diff_hunk_text = fit_text(mix(link, text, 0.10), diff_hunk_bg, text);

        let error_bg = if mock_light {
            mix(surface, error, 0.06)
        } else {
            mix(surface, error, if dark { 0.18 } else { 0.10 })
        };
        let error_border = mix(border, error, if mock_light { 0.40 } else { 0.50 });
        let error_text = fit_text_on(mix(error, text, 0.12), &[error_bg], text);
        let error_muted = fit_text_on(mix(error, text_muted, 0.45), &[error_bg], text);

        let notice_bg = if mock_light {
            surface
        } else {
            mix(surface, canvas_bg, 0.45)
        };
        let notice_border = border;
        let notice_text = fit_text_on(text, &[notice_bg], text);
        let notice_accent = fit_text(mix(link, accent, 0.25), notice_bg, text);

        let compaction_bg = if mock_light {
            surface
        } else {
            mix(surface, accent, if dark { 0.11 } else { 0.09 })
        };
        let compaction_border = if mock_light {
            border
        } else {
            mix(border, accent, 0.38)
        };
        let compaction_text = fit_text(text, compaction_bg, text);
        let compaction_accent = fit_text_on(accent, &[compaction_bg], text);

        let scrollbar_track = if mock_light {
            canvas_bg
        } else {
            mix(canvas_bg, surface, 0.35)
        };
        let scrollbar_thumb = if mock_light {
            rgb(0xc5, 0xc5, 0xc8)
        } else {
            mix(border, text_muted, 0.35)
        };
        let scrollbar_thumb_hover = if mock_light {
            rgb(0xa8, 0xa8, 0xad)
        } else {
            mix(border, text_muted, 0.68)
        };

        let control_bg = if mock_light {
            surface
        } else {
            mix(surface, text, if dark { 0.08 } else { 0.06 })
        };
        let control_bg_hover = if mock_light {
            rgb(0xf7, 0xf7, 0xfa)
        } else {
            mix(surface, text, if dark { 0.16 } else { 0.12 })
        };
        let control_border = border;
        let control_text = if mock_light {
            fit_text_on(text, &[control_bg, control_bg_hover], text)
        } else {
            fit_text_on(
                mix(text, accent, 0.20),
                &[control_bg, control_bg_hover],
                text,
            )
        };

        let badge_bg = mix(surface, accent, 0.18);
        let badge_text = fit_text(mix(accent, text, 0.15), badge_bg, text);

        let toast_bg = if dark {
            mix(surface, text, 0.16)
        } else {
            mix(text, canvas_bg, 0.12)
        };
        let toast_text = if dark {
            fit_text(text, toast_bg, text)
        } else {
            fit_text(canvas_bg, toast_bg, text)
        };

        // Accent-colored text (labels, links, tool names) appears on several
        // tinted panels in addition to canvas/surface; fit against all of them
        // so raw accent luminance cannot fail 4.5:1 on user/assistant/reasoning/
        // tool/compaction/notice backgrounds.
        let accent_text = fit_text_on(
            accent,
            &[
                canvas_bg,
                surface,
                user_bg,
                assistant_bg,
                reasoning_bg,
                code_bg,
                tool_bg,
                notice_bg,
                compaction_bg,
            ],
            text,
        );
        // Standard light labels ("Assistant"/"You") use the bright mock blue
        // rather than the darker contrast-fitted accent; dark/high-contrast
        // modes reuse the contrast-fitted accent role.
        let accent_label = if mock_light {
            rgb(0x00, 0x7a, 0xff)
        } else {
            accent_text
        };

        Self {
            mode,
            canvas_bg,
            surface,
            surface_alt: mix(surface, canvas_bg, 0.35),
            border,
            text,
            text_muted,
            text_subtle,
            text_faint,
            accent,
            accent_contrast,
            accent_label,
            accent_text,

            user_bg,
            user_border,
            user_text,
            user_muted,

            assistant_bg,
            assistant_border,

            reasoning_bg,
            reasoning_border,
            reasoning_text,

            code_bg,
            code_header_bg,
            code_border,
            code_text,
            code_muted,
            code_keyword,
            code_string,

            inline_code_bg,
            inline_code_text,

            tool_bg,
            tool_border,
            tool_text,
            tool_muted,
            tool_ok,
            tool_running,
            tool_error,
            success: success_icon,
            error_icon,

            diff_add_bg,
            diff_add_text,
            diff_del_bg,
            diff_del_text,
            diff_hunk_bg,
            diff_hunk_text,

            error_bg,
            error_border,
            error_text,
            error_muted,

            notice_bg,
            notice_border,
            notice_text,
            notice_accent,

            compaction_bg,
            compaction_border,
            compaction_text,
            compaction_accent,

            selection_bg: selection,
            scrollbar_track,
            scrollbar_thumb,
            scrollbar_thumb_hover,

            control_bg,
            control_bg_hover,
            control_border,
            control_text,

            badge_bg,
            badge_text,

            toast_bg,
            toast_text,
        }
    }

    /// Resolve one semantic slot to a concrete colour.
    pub fn color(&self, role: PaletteRole) -> Color {
        use PaletteRole::*;
        match role {
            CanvasBg => self.canvas_bg,
            Surface => self.surface,
            Border => self.border,
            Text => self.text,
            TextMuted => self.text_muted,
            TextSubtle => self.text_subtle,
            TextFaint => self.text_faint,
            Accent => self.accent,
            AccentLabel => self.accent_label,
            AccentText => self.accent_text,

            UserBg => self.user_bg,
            UserBorder => self.user_border,
            UserText => self.user_text,
            UserMuted => self.user_muted,

            AssistantBg => self.assistant_bg,
            AssistantBorder => self.assistant_border,

            ReasoningBg => self.reasoning_bg,
            ReasoningBorder => self.reasoning_border,
            ReasoningText => self.reasoning_text,

            CodeBg => self.code_bg,
            CodeHeaderBg => self.code_header_bg,
            CodeBorder => self.code_border,
            CodeText => self.code_text,
            CodeMuted => self.code_muted,
            CodeKeyword => self.code_keyword,
            CodeString => self.code_string,

            InlineCodeBg => self.inline_code_bg,
            InlineCodeText => self.inline_code_text,

            ToolBg => self.tool_bg,
            ToolBorder => self.tool_border,
            ToolText => self.tool_text,
            ToolMuted => self.tool_muted,
            ToolOk => self.tool_ok,
            ToolRunning => self.tool_running,
            ToolError => self.tool_error,
            Success => self.success,
            ErrorIcon => self.error_icon,

            DiffAddBg => self.diff_add_bg,
            DiffAddText => self.diff_add_text,
            DiffDelBg => self.diff_del_bg,
            DiffDelText => self.diff_del_text,
            DiffHunkBg => self.diff_hunk_bg,
            DiffHunkText => self.diff_hunk_text,

            ErrorBg => self.error_bg,
            ErrorBorder => self.error_border,
            ErrorText => self.error_text,
            ErrorMuted => self.error_muted,

            NoticeBg => self.notice_bg,
            NoticeBorder => self.notice_border,
            NoticeText => self.notice_text,
            NoticeAccent => self.notice_accent,

            CompactionBg => self.compaction_bg,
            CompactionBorder => self.compaction_border,
            CompactionText => self.compaction_text,
            CompactionAccent => self.compaction_accent,

            SelectionBg => self.selection_bg,
            ScrollbarTrack => self.scrollbar_track,
            ScrollbarThumb => self.scrollbar_thumb,
            ScrollbarThumbHover => self.scrollbar_thumb_hover,

            ControlBg => self.control_bg,
            ControlBgHover => self.control_bg_hover,
            ControlBorder => self.control_border,
            ControlText => self.control_text,

            BadgeBg => self.badge_bg,
            BadgeText => self.badge_text,

            ToastBg => self.toast_bg,
            ToastText => self.toast_text,
        }
    }

    /// Colour projection for native shell text/widget bindings.
    pub fn shell(&self) -> ShellColors {
        ShellColors {
            background: self.canvas_bg,
            surface: self.surface,
            surface_alt: self.surface_alt,
            foreground: self.text,
            muted: self.text_muted,
            border: self.border,
            accent: self.accent_text,
        }
    }
}

/// The subset of the palette handed to native widgets through scalar bindings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShellColors {
    pub background: Color,
    pub surface: Color,
    pub surface_alt: Color,
    pub foreground: Color,
    pub muted: Color,
    pub border: Color,
    pub accent: Color,
}

// ── Colour math ───────────────────────────────────────────────────────────

fn concrete(color: Color) -> Color {
    match color {
        Color::Inherit => Color::Custom(0, 0, 0),
        other => other,
    }
}

fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::Custom(r, g, b)
}

fn channels(color: Color) -> (u8, u8, u8) {
    match concrete(color) {
        Color::Black | Color::Inherit => (0, 0, 0),
        Color::White => (255, 255, 255),
        Color::Red => (255, 0, 0),
        Color::Green => (0, 128, 0),
        Color::Blue => (0, 0, 255),
        Color::Custom(r, g, b) => (r, g, b),
    }
}

/// Blend `a` toward `b`; `t = 0` is `a`, `t = 1` is `b`.
pub fn mix(a: Color, b: Color, t: f32) -> Color {
    let (ar, ag, ab) = channels(a);
    let (br, bg, bb) = channels(b);
    let t = t.clamp(0.0, 1.0);
    let ch = |x: u8, y: u8| -> u8 {
        (x as f32 + (y as f32 - x as f32) * t)
            .round()
            .clamp(0.0, 255.0) as u8
    };
    Color::Custom(ch(ar, br), ch(ag, bg), ch(ab, bb))
}

fn luminance(color: Color) -> f32 {
    let (r, g, b) = channels(color);
    let lin = |c: u8| -> f32 {
        let v = c as f32 / 255.0;
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b)
}

fn contrast_ratio(a: Color, b: Color) -> f32 {
    let la = luminance(a);
    let lb = luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

const MIN_TEXT_CONTRAST: f32 = 4.5;

fn min_contrast(color: Color, backgrounds: &[Color]) -> f32 {
    backgrounds
        .iter()
        .map(|bg| contrast_ratio(color, *bg))
        .fold(f32::MAX, f32::min)
}

/// Fit small text to at least 4.5:1 against every supplied background. The
/// final fallback chooses the highest-contrast of the requested fallback,
/// pure black and pure white, so it is guaranteed to return a readable color
/// (for any background at least one of black/white exceeds 4.5:1).
fn fit_text_on(candidate: Color, backgrounds: &[Color], fallback: Color) -> Color {
    if min_contrast(candidate, backgrounds) >= MIN_TEXT_CONTRAST {
        return candidate;
    }
    for step in 1..=8 {
        let blended = mix(candidate, fallback, step as f32 / 8.0);
        if min_contrast(blended, backgrounds) >= MIN_TEXT_CONTRAST {
            return blended;
        }
    }
    let white = rgb(255, 255, 255);
    let black = rgb(0, 0, 0);
    [fallback, white, black]
        .into_iter()
        .max_by(|a, b| {
            min_contrast(*a, backgrounds)
                .partial_cmp(&min_contrast(*b, backgrounds))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap_or(white)
}

fn fit_text(candidate: Color, background: Color, fallback: Color) -> Color {
    fit_text_on(candidate, &[background], fallback)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_concrete(palette: &Palette) {
        for role in [
            PaletteRole::CanvasBg,
            PaletteRole::Surface,
            PaletteRole::Border,
            PaletteRole::Text,
            PaletteRole::TextSubtle,
            PaletteRole::AccentLabel,
            PaletteRole::UserBg,
            PaletteRole::AssistantBg,
            PaletteRole::ReasoningBg,
            PaletteRole::CodeBg,
            PaletteRole::CodeHeaderBg,
            PaletteRole::CodeKeyword,
            PaletteRole::CodeString,
            PaletteRole::ToolBg,
            PaletteRole::Success,
            PaletteRole::ErrorIcon,
            PaletteRole::DiffAddBg,
            PaletteRole::DiffDelBg,
            PaletteRole::ErrorBg,
            PaletteRole::NoticeBg,
            PaletteRole::CompactionBg,
            PaletteRole::SelectionBg,
            PaletteRole::ScrollbarThumb,
            PaletteRole::ControlBg,
            PaletteRole::ToastBg,
        ] {
            assert_ne!(palette.color(role), Color::Inherit, "{role:?}");
        }
    }

    #[test]
    fn generic_os_light_and_dark_palettes_map_to_app_roles() {
        let light_generic = rs_theme::Palette::light();
        let dark_generic = rs_theme::Palette::dark();
        let light = Palette::from_rsfusion(&light_generic, ThemeMode::Light);
        let dark = Palette::from_rsfusion(&dark_generic, ThemeMode::Dark);
        assert_eq!(light.mode, ThemeMode::Light);
        assert_eq!(dark.mode, ThemeMode::Dark);
        // Standard light appearance uses the transcript-redesign mock tokens.
        assert_eq!(light.canvas_bg, rgb(0xf5, 0xf5, 0xf7));
        assert_eq!(light.surface, rgb(0xff, 0xff, 0xff));
        assert_eq!(light.border, rgb(0xe2, 0xe2, 0xe7));
        assert_eq!(light.text, rgb(0x1d, 0x1d, 0x1f));
        assert_eq!(light.text_muted, rgb(0x6e, 0x6e, 0x73));
        assert_eq!(light.text_subtle, rgb(0x9a, 0x9a, 0xa0));
        assert_eq!(light.accent, rgb(0x00, 0x7a, 0xff));
        assert_eq!(light.accent_label, rgb(0x00, 0x7a, 0xff));
        assert_ne!(light.accent_label, light.accent_text);
        assert_eq!(light.selection_bg, rgb(0xb6, 0xd7, 0xff));
        assert_eq!(light.user_bg, rgb(0xe8, 0xf1, 0xff));
        assert_eq!(light.user_border, rgb(0xc4, 0xdd, 0xfb));
        assert_eq!(light.code_bg, rgb(0xf7, 0xf7, 0xfa));
        assert_eq!(light.code_header_bg, rgb(0xef, 0xef, 0xf3));
        assert_eq!(light.inline_code_bg, rgb(0xef, 0xef, 0xf3));
        assert_eq!(light.scrollbar_thumb, rgb(0xc5, 0xc5, 0xc8));
        assert_eq!(light.success, rgb(0x28, 0xc8, 0x40));
        assert_eq!(light.error_icon, rgb(0xff, 0x3b, 0x30));
        assert_eq!(light.control_bg, rgb(0xff, 0xff, 0xff));
        assert_eq!(dark.canvas_bg, dark_generic.background);
        assert_eq!(dark.text, dark_generic.foreground);
        assert_ne!(light.canvas_bg, dark.canvas_bg);
        assert_ne!(light.text, dark.text);
        assert_ne!(light.user_bg, dark.user_bg);
        assert_ne!(light.code_bg, light.surface);
        assert_concrete(&light);
        assert_concrete(&dark);

        // Standard-light mock intentionally uses the bright label blue and
        // subtle #9a9aa0 metadata even though they are below 4.5:1 on white;
        // dark/high-contrast variants remain contrast-fitted.
        assert_palette_contrast(&light, false);
        assert_palette_contrast(&dark, true);
    }

    fn assert_palette_contrast(p: &Palette, include_mock_subtle_roles: bool) {
        let pairs = [
            ("text/canvas", p.text, p.canvas_bg),
            ("text/surface", p.text, p.surface),
            ("text_muted/canvas", p.text_muted, p.canvas_bg),
            ("text_muted/surface", p.text_muted, p.surface),
            ("text_subtle/canvas", p.text_subtle, p.canvas_bg),
            ("text_subtle/surface", p.text_subtle, p.surface),
            ("text_faint/canvas", p.text_faint, p.canvas_bg),
            ("text_faint/surface", p.text_faint, p.surface),
            ("user_text/user_bg", p.user_text, p.user_bg),
            ("user_muted/user_bg", p.user_muted, p.user_bg),
            (
                "reasoning_text/reasoning_bg",
                p.reasoning_text,
                p.reasoning_bg,
            ),
            ("code_text/code_bg", p.code_text, p.code_bg),
            ("code_muted/code_bg", p.code_muted, p.code_bg),
            ("code_muted/header", p.code_muted, p.code_header_bg),
            ("code_keyword/code_bg", p.code_keyword, p.code_bg),
            ("code_string/code_bg", p.code_string, p.code_bg),
            ("inline_code_text/bg", p.inline_code_text, p.inline_code_bg),
            ("tool_text/tool_bg", p.tool_text, p.tool_bg),
            ("tool_muted/tool_bg", p.tool_muted, p.tool_bg),
            ("tool_ok/tool_bg", p.tool_ok, p.tool_bg),
            ("tool_running/tool_bg", p.tool_running, p.tool_bg),
            ("tool_error/tool_bg", p.tool_error, p.tool_bg),
            ("diff_add_text/bg", p.diff_add_text, p.diff_add_bg),
            ("diff_del_text/bg", p.diff_del_text, p.diff_del_bg),
            ("diff_hunk_text/bg", p.diff_hunk_text, p.diff_hunk_bg),
            ("error_text/error_bg", p.error_text, p.error_bg),
            ("error_muted/error_bg", p.error_muted, p.error_bg),
            ("notice_text/notice_bg", p.notice_text, p.notice_bg),
            ("notice_accent/notice_bg", p.notice_accent, p.notice_bg),
            ("compaction_text/bg", p.compaction_text, p.compaction_bg),
            ("compaction_accent/bg", p.compaction_accent, p.compaction_bg),
            ("control_text/bg", p.control_text, p.control_bg),
            ("control_text/hover", p.control_text, p.control_bg_hover),
            ("badge_text/badge_bg", p.badge_text, p.badge_bg),
            ("toast_text/toast_bg", p.toast_text, p.toast_bg),
            ("accent_contrast/accent", p.accent_contrast, p.accent),
            ("accent_label/canvas", p.accent_label, p.canvas_bg),
            ("accent_label/surface", p.accent_label, p.surface),
            ("accent_label/user_bg", p.accent_label, p.user_bg),
            ("accent_label/assistant_bg", p.accent_label, p.assistant_bg),
            ("accent_text/canvas", p.accent_text, p.canvas_bg),
            ("accent_text/surface", p.accent_text, p.surface),
            ("accent_text/user_bg", p.accent_text, p.user_bg),
            ("accent_text/assistant_bg", p.accent_text, p.assistant_bg),
            ("accent_text/reasoning_bg", p.accent_text, p.reasoning_bg),
            ("accent_text/code_bg", p.accent_text, p.code_bg),
            ("accent_text/tool_bg", p.accent_text, p.tool_bg),
            ("accent_text/notice_bg", p.accent_text, p.notice_bg),
            ("accent_text/compaction_bg", p.accent_text, p.compaction_bg),
        ];
        for (name, fg, bg) in pairs {
            if !include_mock_subtle_roles
                && (name.starts_with("text_subtle")
                    || name.starts_with("accent_label"))
            {
                continue;
            }
            let ratio = contrast_ratio(fg, bg);
            assert!(
                ratio >= 4.5,
                "{name}: {fg:?} on {bg:?} contrast {ratio:.2} < 4.5"
            );
        }
        if !include_mock_subtle_roles {
            assert_eq!(p.text_subtle, rgb(0x9a, 0x9a, 0xa0));
            assert_eq!(p.accent_label, rgb(0x00, 0x7a, 0xff));
        }
    }

    #[test]
    fn high_contrast_os_palette_is_preserved() {
        let hc = rs_theme::Palette {
            foreground: rgb(255, 255, 255),
            background: rgb(0, 0, 0),
            surface: rgb(0, 0, 0),
            border: rgb(255, 255, 255),
            muted_foreground: rgb(230, 230, 230),
            accent: rgb(255, 255, 0),
            selection: rgb(0, 120, 255),
            link: rgb(0, 255, 255),
            error: rgb(255, 64, 64),
            success: rgb(64, 255, 64),
        };
        let palette = Palette::from_rsfusion(&hc, ThemeMode::Dark);
        assert_eq!(palette.canvas_bg, hc.background);
        assert_eq!(palette.surface, hc.surface);
        assert_eq!(palette.text, hc.foreground);
        assert_eq!(palette.border, hc.border);
        assert_eq!(palette.accent, hc.accent);
        assert_eq!(palette.selection_bg, hc.selection);
        assert_concrete(&palette);
        // High contrast backgrounds stay dark and text stays light enough.
        assert!(luminance(palette.assistant_bg) < 0.1);
        assert!(contrast_ratio(palette.text, palette.assistant_bg) > 10.0);
        assert!(contrast_ratio(palette.error_text, palette.error_bg) >= 4.5);
        // High-contrast/dark label and metadata roles stay fitted.
        assert_eq!(palette.accent_label, palette.accent_text);
        assert_ne!(palette.text_subtle, rgb(0x9a, 0x9a, 0xa0));
        assert_palette_contrast(&palette, true);
    }

    #[test]
    fn fit_text_has_guaranteed_black_white_fallback_for_extreme_backgrounds() {
        for bg in [
            rgb(0, 0, 0),
            rgb(255, 255, 255),
            rgb(128, 128, 128),
            rgb(119, 119, 119),
            rgb(0, 255, 0),
            rgb(255, 0, 255),
        ] {
            let fg = fit_text(bg, bg, bg);
            assert!(
                contrast_ratio(fg, bg) >= 4.5,
                "fallback {fg:?} on {bg:?} was {}",
                contrast_ratio(fg, bg)
            );
        }
    }

    #[test]
    fn resolved_theme_uses_os_palette_fonts_and_mode_without_preference() {
        let mut os_dark = rs_theme::Theme::dark();
        os_dark.ui_font.family = "OS UI".into();
        os_dark.monospace_font.family = "OS Mono".into();

        let dark = ResolvedTheme::from_base(os_dark.clone());
        assert_eq!(dark.mode, ThemeMode::Dark);
        assert_eq!(dark.canvas_theme.ui_font.family, "OS UI");
        assert_eq!(dark.canvas_theme.monospace_font.family, "OS Mono");
        assert_eq!(dark.palette.canvas_bg, os_dark.palette.background);
        assert_eq!(dark.canvas_theme.palette, os_dark.palette);

        let light_base = rs_theme::Theme::light();
        let light = ResolvedTheme::from_base(light_base);
        assert_eq!(light.mode, ThemeMode::Light);
        assert_eq!(light.palette.canvas_bg, rgb(0xf5, 0xf5, 0xf7));
        // No environment override: resolve() always follows theme::current().
        let current = ResolvedTheme::resolve();
        assert_eq!(current.mode == ThemeMode::Dark, rs_theme::current().dark);
    }
}
