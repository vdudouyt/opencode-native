//! A deliberately small Markdown parser for chat messages.
//!
//! It covers the subset the conversation widget renders: ATX headings,
//! paragraphs with hard newlines, bullet and numbered list items, block
//! quotes, horizontal rules, fenced code blocks (including unclosed fences
//! while a reply is still streaming), and inline code / bold / italic / strike
//! / link text. It is lenient and never panics on malformed markers or UTF-8.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineStyle {
    Plain,
    Bold,
    Italic,
    BoldItalic,
    Code,
    Strike,
    Link,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineSpan {
    pub text: String,
    pub style: InlineStyle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkdownBlock {
    Heading {
        level: u8,
        spans: Vec<InlineSpan>,
    },
    Paragraph {
        spans: Vec<InlineSpan>,
    },
    ListItem {
        indent: usize,
        marker: String,
        spans: Vec<InlineSpan>,
    },
    Quote {
        spans: Vec<InlineSpan>,
    },
    Code {
        language: String,
        code: String,
    },
    Rule,
}

/// Parse a Markdown document into renderable blocks.
pub fn parse_markdown(src: &str) -> Vec<MarkdownBlock> {
    let normalized = src.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut blocks = Vec::new();
    let mut paragraph: Vec<&str> = Vec::new();
    let mut quote: Vec<&str> = Vec::new();
    let mut i = 0usize;

    let flush_paragraph = |paragraph: &mut Vec<&str>, blocks: &mut Vec<MarkdownBlock>| {
        if paragraph.is_empty() {
            return;
        }
        let joined = paragraph.join("\n");
        paragraph.clear();
        let spans = parse_inline(&joined);
        if !spans.is_empty() {
            blocks.push(MarkdownBlock::Paragraph { spans });
        }
    };
    let flush_quote = |quote: &mut Vec<&str>, blocks: &mut Vec<MarkdownBlock>| {
        if quote.is_empty() {
            return;
        }
        let joined = quote.join("\n");
        quote.clear();
        let spans = parse_inline(&joined);
        if !spans.is_empty() {
            blocks.push(MarkdownBlock::Quote { spans });
        }
    };

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();
        let leading_spaces = line.len() - trimmed.len();

        // Fenced code block.
        if let Some((fence_ch, fence_len, info)) = fence_open(trimmed) {
            flush_paragraph(&mut paragraph, &mut blocks);
            flush_quote(&mut quote, &mut blocks);
            let language = info
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_matches(|c| c == '{' || c == '}' || c == '.')
                .to_string();
            let mut code_lines: Vec<&str> = Vec::new();
            i += 1;
            while i < lines.len() {
                let candidate = lines[i];
                let candidate_trimmed = candidate.trim_start();
                let fence_indent = candidate.len() - candidate_trimmed.len();
                if fence_indent <= 3 + leading_spaces
                    && is_fence_close(candidate_trimmed, fence_ch, fence_len)
                {
                    i += 1;
                    break;
                }
                code_lines.push(candidate);
                i += 1;
            }
            let code = code_lines.join("\n");
            blocks.push(MarkdownBlock::Code { language, code });
            continue;
        }

        if trimmed.is_empty() {
            flush_paragraph(&mut paragraph, &mut blocks);
            flush_quote(&mut quote, &mut blocks);
            i += 1;
            continue;
        }

        // ATX heading.
        if let Some((level, text)) = heading(line) {
            flush_paragraph(&mut paragraph, &mut blocks);
            flush_quote(&mut quote, &mut blocks);
            blocks.push(MarkdownBlock::Heading {
                level,
                spans: parse_inline(text),
            });
            i += 1;
            continue;
        }

        // Horizontal rule.
        if is_horizontal_rule(trimmed) {
            flush_paragraph(&mut paragraph, &mut blocks);
            flush_quote(&mut quote, &mut blocks);
            blocks.push(MarkdownBlock::Rule);
            i += 1;
            continue;
        }

        // Block quote.
        if let Some(rest) = trimmed.strip_prefix('>') {
            flush_paragraph(&mut paragraph, &mut blocks);
            let rest = rest.strip_prefix(' ').unwrap_or(rest);
            quote.push(rest);
            i += 1;
            continue;
        }
        if !quote.is_empty() {
            flush_quote(&mut quote, &mut blocks);
        }

        // Bullet list item.
        if let Some((indent, rest)) = bullet_item(line) {
            flush_paragraph(&mut paragraph, &mut blocks);
            blocks.push(MarkdownBlock::ListItem {
                indent,
                marker: "•".to_string(),
                spans: parse_inline(rest),
            });
            i += 1;
            continue;
        }

        // Numbered list item.
        if let Some((indent, marker, rest)) = numbered_item(line) {
            flush_paragraph(&mut paragraph, &mut blocks);
            blocks.push(MarkdownBlock::ListItem {
                indent,
                marker,
                spans: parse_inline(rest),
            });
            i += 1;
            continue;
        }

        paragraph.push(line);
        i += 1;
    }

    flush_paragraph(&mut paragraph, &mut blocks);
    flush_quote(&mut quote, &mut blocks);
    blocks
}

fn fence_open(trimmed: &str) -> Option<(char, usize, &str)> {
    let ch = trimmed.chars().next()?;
    if ch != '`' && ch != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == ch).count();
    if count < 3 {
        return None;
    }
    let rest = trimmed.get(count..)?;
    // Backtick info strings containing a backtick are not valid fences.
    if ch == '`' && rest.contains('`') {
        return None;
    }
    Some((ch, count, rest.trim()))
}

fn is_fence_close(trimmed: &str, ch: char, min_len: usize) -> bool {
    let count = trimmed.chars().take_while(|&c| c == ch).count();
    count >= min_len && trimmed[count..].trim().is_empty()
}

fn heading(line: &str) -> Option<(u8, &str)> {
    let trimmed = line.trim_start();
    let indent = line.len() - trimmed.len();
    if indent > 3 {
        return None;
    }
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if rest.is_empty() {
        // A bare `#` is a heading only with a following space or end-of-line.
        return Some((hashes as u8, ""));
    }
    if !rest.starts_with([' ', '\t']) {
        return None;
    }
    let mut text = rest.trim();
    // Strip optional closing hashes.
    let without = text.trim_end_matches('#');
    if without.len() < text.len() && without.ends_with([' ', '\t']) {
        text = without.trim_end_matches([' ', '\t']);
    }
    Some((hashes as u8, text))
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let mut marker = None;
    let mut count = 0usize;
    for ch in trimmed.chars() {
        if ch == ' ' || ch == '\t' {
            continue;
        }
        if !matches!(ch, '-' | '*' | '_') {
            return false;
        }
        match marker {
            None => {
                marker = Some(ch);
                count = 1;
            }
            Some(m) if m == ch => count += 1,
            _ => return false,
        }
    }
    count >= 3
}

fn indent_level(line: &str) -> (usize, &str) {
    let mut indent = 0usize;
    let mut offset = 0usize;
    for ch in line.chars() {
        match ch {
            ' ' => {
                indent += 1;
                offset += 1;
            }
            '\t' => {
                indent += 4;
                offset += 1;
            }
            _ => break,
        }
    }
    (indent / 2, &line[offset..])
}

fn bullet_item(line: &str) -> Option<(usize, &str)> {
    let (indent, rest) = indent_level(line);
    let rest = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))?;
    Some((indent.min(8), rest))
}

fn numbered_item(line: &str) -> Option<(usize, String, &str)> {
    let (indent, rest) = indent_level(line);
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 4 {
        return None;
    }
    let after = &rest[digits..];
    let after = after
        .strip_prefix(". ")
        .or_else(|| after.strip_prefix(") "))?;
    let marker = format!("{}.", &rest[..digits]);
    Some((indent.min(8), marker, after))
}

/// Parse inline Markdown markers into flat styled spans.
pub fn parse_inline(src: &str) -> Vec<InlineSpan> {
    let mut out = Vec::new();
    parse_inline_into(src, InlineStyle::Plain, 0, &mut out);
    merge_adjacent(&mut out);
    out
}

fn push_span(out: &mut Vec<InlineSpan>, text: &str, style: InlineStyle) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.style == style
    {
        last.text.push_str(text);
        return;
    }
    out.push(InlineSpan {
        text: text.to_string(),
        style,
    });
}

fn merge_adjacent(spans: &mut Vec<InlineSpan>) {
    let mut merged: Vec<InlineSpan> = Vec::with_capacity(spans.len());
    for span in spans.drain(..) {
        if span.text.is_empty() {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && last.style == span.style
        {
            last.text.push_str(&span.text);
            continue;
        }
        merged.push(span);
    }
    *spans = merged;
}

fn parse_inline_into(src: &str, base: InlineStyle, depth: usize, out: &mut Vec<InlineSpan>) {
    if depth > 6 {
        push_span(out, src, base);
        return;
    }
    let mut plain = String::new();
    let bytes = src.as_bytes();
    let mut i = 0usize;

    let flush_plain = |plain: &mut String, out: &mut Vec<InlineSpan>| {
        if !plain.is_empty() {
            push_span(out, plain, base);
            plain.clear();
        }
    };

    while i < src.len() {
        let rest = &src[i..];
        let Some(ch) = rest.chars().next() else {
            break;
        };
        match ch {
            '\\' => {
                if let Some(next) = rest[1..].chars().next() {
                    plain.push(next);
                    i += 1 + next.len_utf8();
                } else {
                    plain.push('\\');
                    i += 1;
                }
            }
            '`' => {
                let tick_len = rest.chars().take_while(|&c| c == '`').count();
                let marker = &rest[..tick_len];
                if let Some(close) = rest[tick_len..].find(marker) {
                    let inner = &rest[tick_len..tick_len + close];
                    if !inner.is_empty() {
                        flush_plain(&mut plain, out);
                        push_span(out, inner, InlineStyle::Code);
                        i += tick_len * 2 + close;
                        continue;
                    }
                }
                plain.push(ch);
                i += 1;
            }
            '*' | '_' | '~' => {
                let doubled = rest.len() >= 2
                    && rest.as_bytes()[1] == ch as u8
                    && (ch != '_' || boundary_before(src, i));
                let marker = if doubled { 2 } else { 1 };
                if ch == '~' && !doubled {
                    plain.push(ch);
                    i += 1;
                    continue;
                }
                if ch == '_' && !boundary_before(src, i) {
                    plain.push(ch);
                    i += 1;
                    continue;
                }
                if let Some(close_rel) = find_closing(rest, ch, marker) {
                    let inner_start = marker;
                    let inner_end = marker + close_rel;
                    if let Some(inner) = rest.get(inner_start..inner_end) {
                        let valid = !inner.trim().is_empty()
                            && !inner.starts_with(char::is_whitespace)
                            && !inner.ends_with(char::is_whitespace)
                            && (ch != '_' || boundary_after(&rest[inner_end + marker..]));
                        if valid {
                            flush_plain(&mut plain, out);
                            let next_style = match ch {
                                '~' => InlineStyle::Strike,
                                '*' | '_' if marker == 2 => match base {
                                    InlineStyle::Plain
                                    | InlineStyle::Strike
                                    | InlineStyle::Link => InlineStyle::Bold,
                                    InlineStyle::Italic => InlineStyle::BoldItalic,
                                    other => other,
                                },
                                '*' | '_' => match base {
                                    InlineStyle::Plain
                                    | InlineStyle::Strike
                                    | InlineStyle::Link => InlineStyle::Italic,
                                    InlineStyle::Bold => InlineStyle::BoldItalic,
                                    other => other,
                                },
                                _ => base,
                            };
                            parse_inline_into(inner, next_style, depth + 1, out);
                            i += marker * 2 + close_rel;
                            continue;
                        }
                    }
                }
                // No closing marker: emit the characters literally.
                for c in rest.chars().take(marker) {
                    plain.push(c);
                }
                i += marker;
            }
            '[' => {
                if let Some((label, consumed)) = parse_link(rest) {
                    flush_plain(&mut plain, out);
                    parse_inline_into(label, InlineStyle::Link, depth + 1, out);
                    i += consumed;
                } else {
                    plain.push(ch);
                    i += 1;
                }
            }
            _ => {
                plain.push(ch);
                i += ch.len_utf8();
            }
        }
        if i > src.len() {
            break;
        }
    }
    flush_plain(&mut plain, out);
    let _ = bytes;
}

fn boundary_before(src: &str, index: usize) -> bool {
    match src[..index].chars().next_back() {
        None => true,
        Some(c) => !c.is_alphanumeric(),
    }
}

fn boundary_after(rest: &str) -> bool {
    match rest.chars().next() {
        None => true,
        Some(c) => !c.is_alphanumeric(),
    }
}

/// Find a closing marker of `marker_len` copies of `ch` inside `rest` (after
/// the opening marker). Returns the byte offset of the closing marker from the
/// start of `rest + marker_len`? To keep offsets obvious, this returns the
/// byte offset of the closing marker after the opening marker, i.e. the length
/// of the inner text.
fn find_closing(rest: &str, ch: char, marker_len: usize) -> Option<usize> {
    let after_open = rest.get(marker_len..)?;
    let mut offset = 0usize;
    for c in after_open.chars() {
        if c == ch {
            let candidate = &after_open[offset..];
            let run_len = candidate.chars().take_while(|&x| x == ch).count();
            if run_len >= marker_len {
                // Use the last `marker_len` characters of the run so nested
                // emphasis such as `**bold *both***` keeps the inner closer.
                return Some(offset + (run_len - marker_len) * ch.len_utf8());
            }
            offset += run_len * ch.len_utf8();
            continue;
        }
        offset += c.len_utf8();
    }
    None
}

fn parse_link(rest: &str) -> Option<(&str, usize)> {
    let close = rest.find(']')?;
    let label = rest.get(1..close)?;
    let after = rest.get(close + 1..)?;
    if !after.starts_with('(') {
        return None;
    }
    let end = after.find(')')?;
    let consumed = close + 1 + end + 1;
    Some((label, consumed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(spans: &[InlineSpan]) -> String {
        spans.iter().map(|s| s.text.as_str()).collect()
    }

    #[test]
    fn parses_headings_lists_quotes_and_fences() {
        let src = "# Title\n\nHello **bold** and `code`.\n\n- one\n- two\n1. first\n> quoted\n\n```rust\nfn main() {}\n```";
        let blocks = parse_markdown(src);
        assert!(
            matches!(&blocks[0], MarkdownBlock::Heading { level: 1, spans } if text_of(spans) == "Title")
        );
        assert!(
            matches!(&blocks[1], MarkdownBlock::Paragraph { spans } if text_of(spans) == "Hello bold and code.")
        );
        assert!(matches!(&blocks[2], MarkdownBlock::ListItem { marker, .. } if marker == "•"));
        assert!(matches!(&blocks[3], MarkdownBlock::ListItem { marker, .. } if marker == "•"));
        assert!(matches!(&blocks[4], MarkdownBlock::ListItem { marker, .. } if marker == "1."));
        assert!(matches!(&blocks[5], MarkdownBlock::Quote { .. }));
        assert!(
            matches!(&blocks[6], MarkdownBlock::Code { language, code } if language == "rust" && code == "fn main() {}")
        );
    }

    #[test]
    fn unclosed_fence_still_renders_during_streaming() {
        let blocks = parse_markdown("before\n\n```rust\nfn partial() {\n");
        assert!(!blocks.is_empty());
        assert!(
            matches!(blocks.last(), Some(MarkdownBlock::Code { language, .. }) if language == "rust")
        );
    }

    #[test]
    fn inline_styles_nest_and_handle_utf8() {
        let spans = parse_inline("plain **bold *both*** `código` ~~old~~ [link](https://x) 你好");
        assert!(
            spans
                .iter()
                .any(|s| s.style == InlineStyle::Code && s.text == "código")
        );
        assert!(
            spans
                .iter()
                .any(|s| s.style == InlineStyle::BoldItalic && s.text == "both")
        );
        assert!(
            spans
                .iter()
                .any(|s| s.style == InlineStyle::Strike && s.text == "old")
        );
        assert!(
            spans
                .iter()
                .any(|s| s.style == InlineStyle::Link && s.text == "link")
        );
        assert!(text_of(&spans).contains("你好"));
    }

    #[test]
    fn unterminated_markers_are_literal_and_never_panic() {
        for src in [
            "**",
            "`",
            "* *",
            "___",
            "_a",
            "a_b_c",
            "[x](",
            "\\",
            "🚀**🚀",
            "````",
        ] {
            let spans = parse_inline(src);
            let _ = text_of(&spans);
            let _ = parse_markdown(src);
        }
        let spans = parse_inline("a_b_c");
        assert_eq!(text_of(&spans), "a_b_c");
    }

    #[test]
    fn empty_document_has_no_blocks_and_rules_parse() {
        assert!(parse_markdown("").is_empty());
        assert!(parse_markdown("   \n\n").is_empty());
        let blocks = parse_markdown("a\n\n---\n\nb");
        assert!(blocks.iter().any(|b| matches!(b, MarkdownBlock::Rule)));
    }
}
