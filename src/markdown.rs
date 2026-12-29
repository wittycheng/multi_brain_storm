use latex_to_unicode::{latex_to_unicode, latex_to_unicode_block};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MathMode {
    /// Convert LaTeX math to Unicode + highlight distinctly.
    #[default]
    Unicode,
    /// Keep raw LaTeX source untouched + highlight distinctly.
    Raw,
}

impl MathMode {
    pub fn label(&self) -> &'static str {
        match self {
            MathMode::Unicode => "Unicode",
            MathMode::Raw => "Raw LaTeX",
        }
    }
}

/// Render Markdown + LaTeX math into styled, CJK-width-wrapped ratatui lines.
/// Safe for incomplete streaming Markdown (e.g. unclosed fences or bold markers).
pub fn render_markdown(
    text: &str,
    max_width: usize,
    base_indent: &str,
    math_mode: MathMode,
) -> Vec<Line<'static>> {
    let width = max_width.max(12);
    let raw_lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut i = 0usize;

    while i < raw_lines.len() {
        let line = raw_lines[i];
        let trimmed = line.trim();

        // 1. Fenced code block (``` or ~~~)
        if let Some((fence_char, fence_len, lang)) = parse_fence_open(trimmed) {
            let label = if lang.is_empty() {
                "code".to_string()
            } else {
                lang.to_string()
            };
            out.push(Line::from(vec![
                Span::raw(base_indent.to_string()),
                Span::styled(
                    format!("┌─ {label}"),
                    Style::default().fg(Color::DarkGray),
                ),
            ]));
            i += 1;
            let code_indent = format!("{base_indent}│ ");
            let code_w = width.saturating_sub(code_indent.width_cjk()).max(8);
            let mut closed = false;
            while i < raw_lines.len() {
                if is_fence_close(raw_lines[i].trim(), fence_char, fence_len) {
                    closed = true;
                    i += 1;
                    break;
                }
                let code_line = raw_lines[i];
                let style = code_line_style(code_line);
                if code_line.is_empty() {
                    out.push(Line::from(vec![
                        Span::raw(base_indent.to_string()),
                        Span::styled("│", Style::default().fg(Color::DarkGray)),
                    ]));
                } else {
                    for chunk in hard_wrap(code_line, code_w) {
                        out.push(Line::from(vec![
                            Span::raw(base_indent.to_string()),
                            Span::styled("│ ", Style::default().fg(Color::DarkGray)),
                            Span::styled(chunk, style),
                        ]));
                    }
                }
                i += 1;
            }
            if closed {
                out.push(Line::from(vec![
                    Span::raw(base_indent.to_string()),
                    Span::styled("└─", Style::default().fg(Color::DarkGray)),
                ]));
            }
            continue;
        }

        // 2. Display math block: $$ ... $$ or \[ ... \]
        if let Some((math_body, consumed)) = parse_display_math_block(&raw_lines[i..]) {
            render_display_math(&math_body, width, base_indent, math_mode, &mut out);
            i += consumed;
            continue;
        }

        // 3. Empty line
        if trimmed.is_empty() {
            out.push(Line::raw(""));
            i += 1;
            continue;
        }

        // 4. Horizontal rule (---, ***, ___)
        if is_horizontal_rule(trimmed) {
            let rule_w = width.saturating_sub(base_indent.width_cjk()).min(48).max(8);
            out.push(Line::from(vec![
                Span::raw(base_indent.to_string()),
                Span::styled("─".repeat(rule_w), Style::default().fg(Color::DarkGray)),
            ]));
            i += 1;
            continue;
        }

        // 5. Pipe table block (header row + separator row)
        if looks_like_table_row(trimmed)
            && i + 1 < raw_lines.len()
            && is_table_separator(raw_lines[i + 1].trim())
        {
            let mut table_rows = vec![split_table_row(trimmed)];
            i += 2;
            while i < raw_lines.len() && looks_like_table_row(raw_lines[i].trim()) {
                table_rows.push(split_table_row(raw_lines[i].trim()));
                i += 1;
            }
            render_table(&table_rows, width, base_indent, math_mode, &mut out);
            continue;
        }

        // 6. ATX Heading (# .. ######)
        if let Some((level, content)) = parse_heading(trimmed) {
            let style = match level {
                1 => Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                2 => Style::default()
                    .fg(Color::LightCyan)
                    .add_modifier(Modifier::BOLD),
                _ => Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            };
            let spans = parse_inline(content, style, math_mode);
            wrap_styled_spans(base_indent, base_indent, &spans, width, &mut out);
            i += 1;
            continue;
        }

        // 7. Blockquote (> ...)
        if let Some(rest) = trimmed.strip_prefix('>') {
            let content = rest.strip_prefix(' ').unwrap_or(rest);
            let spans = parse_inline(
                content,
                Style::default()
                    .fg(Color::Gray)
                    .add_modifier(Modifier::ITALIC),
                math_mode,
            );
            wrap_styled_spans_with_styled_prefix(
                base_indent,
                "▎ ",
                Style::default().fg(Color::DarkGray),
                &spans,
                width,
                &mut out,
            );
            i += 1;
            continue;
        }

        // 8. Unordered / ordered list item (with hanging indent)
        if let Some((indent_spaces, marker, marker_style, rest)) = parse_list_item(line) {
            let lead = format!("{base_indent}{}", " ".repeat(indent_spaces));
            let cont_spaces = " ".repeat(marker.width_cjk());
            let cont_prefix = format!("{lead}{cont_spaces}");
            let spans = parse_inline(rest, Style::default(), math_mode);
            wrap_styled_spans_hanging(
                &lead,
                &marker,
                marker_style,
                &cont_prefix,
                &spans,
                width,
                &mut out,
            );
            i += 1;
            continue;
        }

        // 9. Normal paragraph line
        let spans = parse_inline(line, Style::default(), math_mode);
        wrap_styled_spans(base_indent, base_indent, &spans, width, &mut out);
        i += 1;
    }

    out
}

fn parse_display_math_block(lines: &[&str]) -> Option<(String, usize)> {
    let first = lines.first()?.trim();

    // Single-line $$ ... $$
    if let Some(after) = first.strip_prefix("$$") {
        if let Some(inner) = after.strip_suffix("$$") {
            if !inner.trim().is_empty() {
                return Some((inner.trim().to_string(), 1));
            }
        }
        // Multi-line $$ ... $$
        let mut body = Vec::new();
        if !after.trim().is_empty() {
            body.push(after.trim());
        }
        for (offset, &line) in lines.iter().enumerate().skip(1) {
            let t = line.trim();
            if let Some(before) = t.strip_suffix("$$") {
                if !before.trim().is_empty() {
                    body.push(before.trim());
                }
                return Some((body.join("\n"), offset + 1));
            }
            body.push(t);
        }
        // Unclosed streaming $$ block — still render nicely!
        if !body.is_empty() {
            return Some((body.join("\n"), lines.len()));
        }
    }

    // Single-line or multi-line \[ ... \]
    if let Some(after) = first.strip_prefix("\\[") {
        if let Some(inner) = after.strip_suffix("\\]") {
            if !inner.trim().is_empty() {
                return Some((inner.trim().to_string(), 1));
            }
        }
        let mut body = Vec::new();
        if !after.trim().is_empty() {
            body.push(after.trim());
        }
        for (offset, &line) in lines.iter().enumerate().skip(1) {
            let t = line.trim();
            if let Some(before) = t.strip_suffix("\\]") {
                if !before.trim().is_empty() {
                    body.push(before.trim());
                }
                return Some((body.join("\n"), offset + 1));
            }
            body.push(t);
        }
        if !body.is_empty() {
            return Some((body.join("\n"), lines.len()));
        }
    }

    None
}

fn render_display_math(
    latex_body: &str,
    max_width: usize,
    base_indent: &str,
    math_mode: MathMode,
    out: &mut Vec<Line<'static>>,
) {
    let rendered = match math_mode {
        MathMode::Unicode => render_math_block_unicode(latex_body),
        MathMode::Raw => latex_body.to_string(),
    };

    let bar_style = Style::default().fg(Color::Magenta);
    let math_style = Style::default()
        .fg(Color::LightMagenta)
        .add_modifier(Modifier::BOLD);

    let prefix_w = base_indent.width_cjk() + 2; // "║ "
    let content_w = max_width.saturating_sub(prefix_w).max(8);

    for raw_line in rendered.lines() {
        if raw_line.is_empty() {
            out.push(Line::from(vec![
                Span::raw(base_indent.to_string()),
                Span::styled("║", bar_style),
            ]));
        } else {
            for chunk in hard_wrap(raw_line, content_w) {
                out.push(Line::from(vec![
                    Span::raw(base_indent.to_string()),
                    Span::styled("║ ", bar_style),
                    Span::styled(chunk, math_style),
                ]));
            }
        }
    }
}

/// Strip `\left` / `\right` sizing prefixes without corrupting commands like `\leftarrow` or `\rightarrow`.
fn strip_sizing_commands(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let matched_len = if input[i..].starts_with("\\left") {
            Some(5)
        } else if input[i..].starts_with("\\right") {
            Some(6)
        } else {
            None
        };
        if let Some(len) = matched_len {
            let next_byte = bytes.get(i + len).copied();
            let followed_by_letter = next_byte.map(|b| b.is_ascii_alphabetic()).unwrap_or(false);
            if !followed_by_letter {
                i += len;
                if bytes.get(i) == Some(&b'.') {
                    i += 1;
                }
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Normalize common LaTeX idioms (`\|`, `\left`/`\right`, `\,`, `\;`)
/// before passing to `latex-to-unicode` so ML/CS papers render cleanly.
fn preprocess_latex(raw: &str) -> String {
    strip_sizing_commands(raw)
        .replace("\\|", "‖")
        .replace("\\lVert", "‖")
        .replace("\\rVert", "‖")
        .replace("\\Vert", "‖")
        .replace("\\{", "{")
        .replace("\\}", "}")
        .replace("\\;", " ")
        .replace("\\,", " ")
        .replace("\\!", "")
        .replace("\\quad", "  ")
        .replace("\\qquad", "    ")
}

fn render_math_inline_unicode(inner: &str) -> String {
    let pre = preprocess_latex(inner);
    let converted = latex_to_unicode(&pre);
    if converted.trim().is_empty() {
        inner.to_string()
    } else {
        converted
    }
}

fn render_math_block_unicode(inner: &str) -> String {
    let pre = preprocess_latex(inner);
    let converted = latex_to_unicode_block(&pre);
    if converted.trim().is_empty() {
        inner.to_string()
    } else {
        converted
    }
}

fn parse_fence_open(trimmed: &str) -> Option<(char, usize, &str)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count < 3 {
        return None;
    }
    let rest = trimmed[count..].trim();
    if first == '`' && rest.contains('`') {
        return None;
    }
    let lang = rest.split_whitespace().next().unwrap_or("");
    Some((first, count, lang))
}

fn is_fence_close(trimmed: &str, fence_char: char, min_len: usize) -> bool {
    let count = trimmed.chars().take_while(|&c| c == fence_char).count();
    count >= min_len && trimmed[count..].trim().is_empty()
}

fn code_line_style(line: &str) -> Style {
    let t = line.trim_start();
    if t.starts_with("//") || t.starts_with("# ") || t == "#" || t.starts_with("-- ") {
        Style::default().fg(Color::DarkGray)
    } else {
        Style::default().fg(Color::LightYellow)
    }
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let chars: Vec<char> = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if chars.len() < 3 {
        return false;
    }
    let first = chars[0];
    matches!(first, '-' | '*' | '_') && chars.iter().all(|&c| c == first)
}

fn parse_heading(trimmed: &str) -> Option<(usize, &str)> {
    let level = trimmed.chars().take_while(|&c| c == '#').count();
    if (1..=6).contains(&level) {
        let rest = &trimmed[level..];
        if let Some(content) = rest.strip_prefix(' ') {
            return Some((level, content.trim_end_matches('#').trim()));
        }
    }
    None
}

fn parse_list_item(line: &str) -> Option<(usize, String, Style, &str)> {
    let indent_bytes = line.len() - line.trim_start_matches(' ').len();
    let indent_spaces = indent_bytes.min(8);
    let rest = &line[indent_bytes..];

    for prefix in ["- [x] ", "- [X] ", "* [x] ", "* [X] "] {
        if let Some(content) = rest.strip_prefix(prefix) {
            return Some((
                indent_spaces,
                "☑ ".to_string(),
                Style::default().fg(Color::Green),
                content,
            ));
        }
    }
    for prefix in ["- [ ] ", "* [ ] "] {
        if let Some(content) = rest.strip_prefix(prefix) {
            return Some((
                indent_spaces,
                "☐ ".to_string(),
                Style::default().fg(Color::DarkGray),
                content,
            ));
        }
    }

    for prefix in ["- ", "* ", "+ "] {
        if let Some(content) = rest.strip_prefix(prefix) {
            return Some((
                indent_spaces,
                "• ".to_string(),
                Style::default().fg(Color::Cyan),
                content,
            ));
        }
    }

    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 && digits <= 4 {
        let after = &rest[digits..];
        if let Some(content) = after.strip_prefix(". ").or_else(|| after.strip_prefix(") ")) {
            let sep = &after[..1];
            let marker = format!("{}{} ", &rest[..digits], sep);
            return Some((
                indent_spaces,
                marker,
                Style::default().fg(Color::Cyan),
                content,
            ));
        }
    }

    None
}

fn looks_like_table_row(trimmed: &str) -> bool {
    trimmed.contains('|') && trimmed.len() >= 3
}

fn is_table_separator(trimmed: &str) -> bool {
    if !trimmed.contains('-') || !trimmed.contains('|') {
        return false;
    }
    trimmed
        .chars()
        .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

fn split_table_row(trimmed: &str) -> Vec<String> {
    let s = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let s = s.strip_suffix('|').unwrap_or(s);
    s.split('|').map(|c| c.trim().to_string()).collect()
}

fn render_table(
    rows: &[Vec<String>],
    max_width: usize,
    base_indent: &str,
    math_mode: MathMode,
    out: &mut Vec<Line<'static>>,
) {
    let num_cols = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    if num_cols == 0 {
        return;
    }

    let mut col_widths = vec![1usize; num_cols];
    for row in rows {
        for (c, cell) in row.iter().enumerate() {
            let plain = strip_inline_markers(cell, math_mode);
            col_widths[c] = col_widths[c].max(plain.width_cjk());
        }
    }

    let avail = max_width
        .saturating_sub(base_indent.width_cjk())
        .saturating_sub(num_cols.saturating_sub(1) * 3)
        .max(num_cols * 4);
    let total: usize = col_widths.iter().sum();
    if total > avail {
        while col_widths.iter().sum::<usize>() > avail {
            if let Some((idx, _)) = col_widths.iter().enumerate().max_by_key(|&(_, &w)| w) {
                if col_widths[idx] <= 4 {
                    break;
                }
                col_widths[idx] -= 1;
            } else {
                break;
            }
        }
    }

    for (r_idx, row) in rows.iter().enumerate() {
        let is_header = r_idx == 0;
        let base_style = if is_header {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };

        let mut spans = vec![Span::raw(base_indent.to_string())];
        for c in 0..num_cols {
            if c > 0 {
                spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
            }
            let raw_cell = row.get(c).map(|s| s.as_str()).unwrap_or("");
            let plain = strip_inline_markers(raw_cell, math_mode);
            let fitted = fit_width(&plain, col_widths[c]);
            let pad = col_widths[c].saturating_sub(fitted.width_cjk());
            spans.push(Span::styled(fitted, base_style));
            if pad > 0 {
                spans.push(Span::raw(" ".repeat(pad)));
            }
        }
        out.push(Line::from(spans));

        if is_header {
            let mut sep = String::new();
            for (c, &w) in col_widths.iter().enumerate() {
                if c > 0 {
                    sep.push_str("─┼─");
                }
                sep.push_str(&"─".repeat(w));
            }
            out.push(Line::from(vec![
                Span::raw(base_indent.to_string()),
                Span::styled(sep, Style::default().fg(Color::DarkGray)),
            ]));
        }
    }
}

fn fit_width(s: &str, max_w: usize) -> String {
    if s.width_cjk() <= max_w {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    let target = max_w.saturating_sub(1);
    for ch in s.chars() {
        let cw = ch.width_cjk().unwrap_or(1);
        if w + cw > target {
            break;
        }
        out.push(ch);
        w += cw;
    }
    if max_w >= 1 {
        out.push('…');
    }
    out
}

fn strip_inline_markers(s: &str, math_mode: MathMode) -> String {
    parse_inline(s, Style::default(), math_mode)
        .into_iter()
        .map(|(t, _)| t)
        .collect()
}

/// Find closing unescaped `$` on the same line (not preceded by `\`, not `$$`,
/// never crossing inline-code backticks, and never closing on `$<digit>` currency).
fn find_closing_dollar(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() {
        if bytes[idx] == b'\\' {
            idx += 2;
            continue;
        }
        if bytes[idx] == b'`' {
            return None;
        }
        if bytes[idx] == b'$' {
            if idx + 1 < bytes.len() && bytes[idx + 1] == b'$' {
                idx += 2;
                continue;
            }
            if idx + 1 < bytes.len() && bytes[idx + 1].is_ascii_digit() {
                return None;
            }
            return Some(idx);
        }
        idx += 1;
    }
    None
}

/// Parse inline Markdown & LaTeX math: `code`, `$math$`, `\(math\)`, `**bold**`, `*italic*`, `~~strike~~`, `[label](url)`.
fn parse_inline(text: &str, base: Style, math_mode: MathMode) -> Vec<(String, Style)> {
    let mut out: Vec<(String, Style)> = Vec::new();
    let mut rest = text;
    let mut plain = String::new();

    let flush = |plain: &mut String, out: &mut Vec<(String, Style)>| {
        if !plain.is_empty() {
            out.push((std::mem::take(plain), base));
        }
    };

    while !rest.is_empty() {
        // 1. Inline code: `...` (takes precedence so `$HOME` in code stays literal)
        if let Some(after) = rest.strip_prefix('`') {
            if let Some(end) = after.find('`') {
                flush(&mut plain, &mut out);
                let code = &after[..end];
                out.push((code.to_string(), base.fg(Color::Yellow)));
                rest = &after[end + 1..];
                continue;
            }
        }

        // 2. Inline math: `\( ... \)`
        if let Some(after) = rest.strip_prefix("\\(") {
            if let Some(end) = after.find("\\)") {
                let inner = &after[..end];
                if !inner.trim().is_empty() {
                    flush(&mut plain, &mut out);
                    let rendered = match math_mode {
                        MathMode::Unicode => render_math_inline_unicode(inner),
                        MathMode::Raw => format!("\\({inner}\\)"),
                    };
                    out.push((rendered, base.fg(Color::LightMagenta)));
                    rest = &after[end + 2..];
                    continue;
                }
            }
        }

        // 3. Inline math: `$...$` (also handles inline `$$...$$` inside a paragraph)
        if let Some(after_dd) = rest.strip_prefix("$$") {
            if let Some(end) = after_dd.find("$$") {
                let inner = &after_dd[..end];
                if !inner.trim().is_empty() {
                    flush(&mut plain, &mut out);
                    let rendered = match math_mode {
                        MathMode::Unicode => render_math_inline_unicode(inner),
                        MathMode::Raw => format!("$${inner}$$"),
                    };
                    out.push((
                        rendered,
                        base.fg(Color::LightMagenta).add_modifier(Modifier::BOLD),
                    ));
                    rest = &after_dd[end + 2..];
                    continue;
                }
            }
        } else if let Some(after_d) = rest.strip_prefix('$') {
            // Avoid matching `$ ` (likely prose currency or shell)
            if !after_d.starts_with(' ') {
                if let Some(end) = find_closing_dollar(after_d) {
                    let inner = &after_d[..end];
                    if !inner.is_empty() && !inner.ends_with(' ') {
                        flush(&mut plain, &mut out);
                        let rendered = match math_mode {
                            MathMode::Unicode => render_math_inline_unicode(inner),
                            MathMode::Raw => format!("${inner}$"),
                        };
                        out.push((rendered, base.fg(Color::LightMagenta)));
                        rest = &after_d[end + 1..];
                        continue;
                    }
                }
            }
        }

        // 4. Bold: **...**
        if let Some(after) = rest.strip_prefix("**") {
            if let Some(end) = after.find("**") {
                if end > 0 {
                    flush(&mut plain, &mut out);
                    let inner = &after[..end];
                    let bold_style = base.add_modifier(Modifier::BOLD);
                    out.extend(parse_inline(inner, bold_style, math_mode));
                    rest = &after[end + 2..];
                    continue;
                }
            }
        }

        // 5. Strikethrough: ~~...~~
        if let Some(after) = rest.strip_prefix("~~") {
            if let Some(end) = after.find("~~") {
                if end > 0 {
                    flush(&mut plain, &mut out);
                    let inner = &after[..end];
                    out.push((
                        inner.to_string(),
                        base.fg(Color::DarkGray)
                            .add_modifier(Modifier::CROSSED_OUT),
                    ));
                    rest = &after[end + 2..];
                    continue;
                }
            }
        }

        // 6. Link: [label](url)
        if let Some(after_open) = rest.strip_prefix('[') {
            if let Some(close_bracket) = after_open.find("](") {
                let label = &after_open[..close_bracket];
                let after_mid = &after_open[close_bracket + 2..];
                if let Some(close_paren) = after_mid.find(')') {
                    let url = &after_mid[..close_paren];
                    if !label.is_empty() && !label.contains('\n') && !url.contains(' ') {
                        flush(&mut plain, &mut out);
                        out.push((
                            label.to_string(),
                            base.fg(Color::LightBlue)
                                .add_modifier(Modifier::UNDERLINED),
                        ));
                        if url != label && !url.is_empty() {
                            out.push((
                                format!(" ({url})"),
                                Style::default().fg(Color::DarkGray),
                            ));
                        }
                        rest = &after_mid[close_paren + 1..];
                        continue;
                    }
                }
            }
        }

        // 7. Italic: *...*
        if let Some(after) = rest.strip_prefix('*') {
            if !after.starts_with('*') && !after.starts_with(' ') {
                if let Some(end) = after.find('*') {
                    if end > 0 && !after[..end].ends_with(' ') {
                        flush(&mut plain, &mut out);
                        let inner = &after[..end];
                        let italic_style = base.add_modifier(Modifier::ITALIC);
                        out.extend(parse_inline(inner, italic_style, math_mode));
                        rest = &after[end + 1..];
                        continue;
                    }
                }
            }
        }

        // 8. Escape sequence (\*, \`, \_, \[, \$)
        if let Some(after) = rest.strip_prefix('\\') {
            if let Some(ch) = after.chars().next() {
                if matches!(ch, '*' | '`' | '_' | '[' | ']' | '\\' | '~' | '$') {
                    plain.push(ch);
                    rest = &after[ch.len_utf8()..];
                    continue;
                }
            }
        }

        let ch = rest.chars().next().unwrap();
        plain.push(ch);
        rest = &rest[ch.len_utf8()..];
    }

    flush(&mut plain, &mut out);
    out
}

fn wrap_styled_spans(
    first_prefix: &str,
    cont_prefix: &str,
    spans: &[(String, Style)],
    max_width: usize,
    out: &mut Vec<Line<'static>>,
) {
    wrap_styled_spans_hanging(
        first_prefix,
        "",
        Style::default(),
        cont_prefix,
        spans,
        max_width,
        out,
    );
}

fn wrap_styled_spans_with_styled_prefix(
    base_indent: &str,
    styled_prefix: &str,
    prefix_style: Style,
    spans: &[(String, Style)],
    max_width: usize,
    out: &mut Vec<Line<'static>>,
) {
    let prefix_w = base_indent.width_cjk() + styled_prefix.width_cjk();
    let body_w = max_width.saturating_sub(prefix_w).max(8);
    let wrapped = wrap_span_runs(spans, body_w);
    if wrapped.is_empty() {
        out.push(Line::from(vec![
            Span::raw(base_indent.to_string()),
            Span::styled(styled_prefix.to_string(), prefix_style),
        ]));
        return;
    }
    for row in wrapped {
        let mut line_spans = vec![
            Span::raw(base_indent.to_string()),
            Span::styled(styled_prefix.to_string(), prefix_style),
        ];
        line_spans.extend(row.into_iter().map(|(s, st)| Span::styled(s, st)));
        out.push(Line::from(line_spans));
    }
}

fn wrap_styled_spans_hanging(
    first_indent: &str,
    marker: &str,
    marker_style: Style,
    cont_prefix: &str,
    spans: &[(String, Style)],
    max_width: usize,
    out: &mut Vec<Line<'static>>,
) {
    let prefix_w = first_indent.width_cjk() + marker.width_cjk();
    let body_w = max_width.saturating_sub(prefix_w).max(8);
    let wrapped = wrap_span_runs(spans, body_w);

    if wrapped.is_empty() {
        let mut line_spans = vec![Span::raw(first_indent.to_string())];
        if !marker.is_empty() {
            line_spans.push(Span::styled(marker.to_string(), marker_style));
        }
        out.push(Line::from(line_spans));
        return;
    }

    for (idx, row) in wrapped.into_iter().enumerate() {
        let mut line_spans = if idx == 0 {
            let mut v = vec![Span::raw(first_indent.to_string())];
            if !marker.is_empty() {
                v.push(Span::styled(marker.to_string(), marker_style));
            }
            v
        } else {
            vec![Span::raw(cont_prefix.to_string())]
        };
        line_spans.extend(row.into_iter().map(|(s, st)| Span::styled(s, st)));
        out.push(Line::from(line_spans));
    }
}

fn wrap_span_runs(spans: &[(String, Style)], max_w: usize) -> Vec<Vec<(String, Style)>> {
    let max_w = max_w.max(8);
    let mut chars: Vec<(char, Style, usize)> = Vec::new();
    for (text, style) in spans {
        for ch in text.chars() {
            let cw = ch.width_cjk().unwrap_or(1);
            chars.push((ch, *style, cw));
        }
    }
    if chars.is_empty() {
        return Vec::new();
    }

    let mut rows: Vec<Vec<(String, Style)>> = Vec::new();
    let mut start = 0usize;

    while start < chars.len() {
        let mut col = 0usize;
        let mut end = start;
        let mut last_space: Option<usize> = None;

        while end < chars.len() {
            let (ch, _, cw) = chars[end];
            if col + cw > max_w && end > start {
                break;
            }
            if ch == ' ' {
                last_space = Some(end);
            }
            col += cw;
            end += 1;
        }

        let (slice_end, next_start) = if end < chars.len() {
            if chars[end].0 == ' ' {
                (end, end + 1)
            } else if let Some(sp) = last_space.filter(|&sp| sp > start + (end - start) / 2) {
                (sp, sp + 1)
            } else {
                (end, end)
            }
        } else {
            (end, end)
        };

        rows.push(compact_styled_chars(&chars[start..slice_end]));
        start = next_start;
    }

    rows
}

fn compact_styled_chars(slice: &[(char, Style, usize)]) -> Vec<(String, Style)> {
    let mut out: Vec<(String, Style)> = Vec::new();
    for &(ch, style, _) in slice {
        if let Some((last_text, last_style)) = out.last_mut() {
            if *last_style == style {
                last_text.push(ch);
                continue;
            }
        }
        let mut s = String::new();
        s.push(ch);
        out.push((s, style));
    }
    out
}

fn hard_wrap(text: &str, max_w: usize) -> Vec<String> {
    let max_w = max_w.max(8);
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for ch in text.chars() {
        let cw = ch.width_cjk().unwrap_or(1);
        if cur_w + cw > max_w && !cur.is_empty() {
            out.push(cur);
            cur = String::new();
            cur_w = 0;
        }
        cur.push(ch);
        cur_w += cw;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn renders_headings_inline_styles_and_lists() {
        let md = "## 方案对比\n- **要点一**：调用 `codex exec` 查看 [文档](https://example.com)\n- [x] 已完成";
        let lines = render_markdown(md, 80, "  ", MathMode::Unicode);
        assert_eq!(lines.len(), 3);
        assert_eq!(line_text(&lines[0]), "  方案对比");
        assert!(line_text(&lines[1]).starts_with("  • 要点一：调用 codex exec"));
        assert!(line_text(&lines[2]).contains("☑ 已完成"));
    }

    #[test]
    fn renders_code_blocks_including_unclosed_streaming_fence() {
        let md = "```rust\nlet x = 1;\n";
        let lines = render_markdown(md, 60, "  ", MathMode::Unicode);
        assert_eq!(line_text(&lines[0]), "  ┌─ rust");
        assert_eq!(line_text(&lines[1]), "  │ let x = 1;");
    }

    #[test]
    fn renders_cjk_markdown_table_aligned() {
        let md = "| 方案 | 速度 |\n| --- | --- |\n| Rust | 快 |\n| Python | 中 |";
        let lines = render_markdown(md, 60, "  ", MathMode::Unicode);
        assert_eq!(lines.len(), 4);
        assert!(line_text(&lines[0]).contains("方案"));
        assert!(line_text(&lines[1]).contains("┼"));
        assert!(line_text(&lines[2]).contains("Rust"));
    }

    #[test]
    fn renders_inline_and_block_math_in_both_unicode_and_raw_modes() {
        let md = "累计漂移 $\\|\\theta_T - \\theta_0\\|$ 且 $T \\to \\infty$\n$$\n\\frac{\\theta_T - \\theta_0}{\\eta}\n$$";
        let uni = render_markdown(md, 80, "  ", MathMode::Unicode);
        let first_uni = line_text(&uni[0]);
        assert!(first_uni.contains('θ'), "got: {first_uni}");
        assert!(first_uni.contains('‖'), "got: {first_uni}");
        assert!(first_uni.contains('→'), "got: {first_uni}");
        assert!(first_uni.contains('∞'), "got: {first_uni}");
        // Inline math span is distinctly highlighted in LightMagenta
        assert!(uni[0]
            .spans
            .iter()
            .any(|s| s.style.fg == Some(Color::LightMagenta)));
        // Display math has accent bar ║
        assert!(uni.iter().skip(1).any(|l| line_text(l).contains("║ ")));

        let raw = render_markdown(md, 80, "  ", MathMode::Raw);
        let first_raw = line_text(&raw[0]);
        assert!(first_raw.contains(r"$\|\theta_T - \theta_0\|$"), "got: {first_raw}");
        assert!(raw[0]
            .spans
            .iter()
            .any(|s| s.style.fg == Some(Color::LightMagenta)));
    }

    #[test]
    fn preserves_dollar_in_inline_code_and_currency() {
        let md = "价格是 $100，变量是 `$HOME`";
        let lines = render_markdown(md, 80, "  ", MathMode::Unicode);
        assert_eq!(line_text(&lines[0]), "  价格是 $100，变量是 $HOME");

        let cur = "花了 $100 和 $200 美元";
        let cur_lines = render_markdown(cur, 80, "  ", MathMode::Unicode);
        assert_eq!(line_text(&cur_lines[0]), "  花了 $100 和 $200 美元");
    }

    #[test]
    fn preserves_leftarrow_and_rightarrow_in_latex_math() {
        let md = r#"Aging: $f(x) \leftarrow \lfloor f(x)/2 \rfloor$, limit $T \rightarrow \infty$, sized $\left(x\right)$."#;
        let lines = render_markdown(md, 100, "", MathMode::Unicode);
        let text = line_text(&lines[0]);
        assert!(text.contains('←'), "expected ← in: {text}");
        assert!(text.contains('→'), "expected → in: {text}");
        assert!(text.contains("(x)"), "expected (x) in: {text}");
        assert!(!text.contains("arrow"), "unexpected mangled arrow in: {text}");
    }
}
