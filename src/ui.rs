use crate::app::{App, DispatchMode, Modal};
use crate::markdown::{render_markdown, MathMode};
use crate::model::{Message, MessageTarget, PermissionMode, ProviderKind};
use crate::sessions::same_dir;
use chrono::Local;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, Paragraph};
use ratatui::Frame;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn render(f: &mut Frame, app: &App, history: &mut TranscriptCache) {
    let area = f.area();
    let input_height = compute_input_height(&app.input, area.width).clamp(3, 7);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),            // Header (2 content lines + bottom separator)
            Constraint::Min(5),               // Transcript
            Constraint::Length(1),            // Status / hint bar
            Constraint::Length(input_height), // Composer
        ])
        .split(area);

    render_header(f, app, chunks[0]);
    render_transcript(f, app, chunks[1], history);
    render_status_bar(f, app, chunks[2]);
    render_input(f, app, chunks[3]);

    match &app.modal {
        Modal::None => {}
        Modal::Help => render_help_modal(f, area, app.connected),
        Modal::Attach {
            loading,
            selected,
            provider_filter,
            cwd_only,
        } => render_attach_modal(
            f,
            app,
            area,
            *loading,
            *selected,
            *provider_filter,
            *cwd_only,
        ),
        Modal::Rooms { selected } => render_rooms_modal(f, app, area, *selected),
        Modal::ModelPicker {
            member_idx,
            selected,
            effort_idx,
            loading,
        } => render_model_picker_modal(f, app, area, *member_idx, *selected, *effort_idx, *loading),
    }
}

fn provider_color(provider: Option<ProviderKind>) -> Color {
    match provider {
        None => Color::White,
        Some(ProviderKind::Codex) => Color::LightGreen,
        Some(ProviderKind::Agy) => Color::LightCyan,
        Some(ProviderKind::Claude) => Color::LightMagenta,
        Some(ProviderKind::Acp) => Color::LightYellow,
    }
}

fn perm_badge_span(perm: PermissionMode) -> Span<'static> {
    match perm {
        PermissionMode::ReadOnly => Span::styled(
            " READ-ONLY ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        PermissionMode::Workspace => Span::styled(
            " WORKSPACE ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        PermissionMode::Auto => Span::styled(
            " AUTO ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::LightMagenta)
                .add_modifier(Modifier::BOLD),
        ),
        PermissionMode::Yolo => Span::styled(
            " YOLO ",
            Style::default()
                .fg(Color::White)
                .bg(Color::Red)
                .add_modifier(Modifier::BOLD),
        ),
    }
}

fn perm_inline_color(perm: PermissionMode) -> Color {
    match perm {
        PermissionMode::ReadOnly => Color::Green,
        PermissionMode::Workspace => Color::Yellow,
        PermissionMode::Auto => Color::LightMagenta,
        PermissionMode::Yolo => Color::LightRed,
    }
}

fn render_header(f: &mut Frame, app: &App, area: Rect) {
    let dispatch_label = match app.dispatch_mode {
        DispatchMode::Parallel => "PAR",
        DispatchMode::Sequential => "SEQ",
    };

    let mut header_spans = vec![
        Span::styled(
            if app.connected { "mbs · server" } else { "mbs" },
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" · ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            &app.room.title,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("  #{}  ", app.room.id),
            Style::default().fg(Color::DarkGray),
        ),
        perm_badge_span(app.room.default_permission),
    ];

    if let Some(ad) = &app.auto_discussion {
        header_spans.push(Span::raw(" "));
        header_spans.push(Span::styled(
            format!(" {} R{}/{} ", if ad.blind_topic.is_some() { "BLIND" } else { "AUTO" }, ad.current_round, ad.total_rounds),
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    }

    header_spans.push(Span::styled(
        format!("  [{dispatch_label}]  {}", shorten_path(&app.room.cwd, 28)),
        Style::default().fg(Color::DarkGray),
    ));

    let line1 = Line::from(header_spans);

    let spinner = SPINNER[app.tick % SPINNER.len()];
    let mut member_spans = Vec::new();
    for (i, m) in app.room.members.iter().enumerate() {
        if i > 0 {
            member_spans.push(Span::raw("   "));
        }
        let color = provider_color(Some(m.provider));
        let eff_perm = app.room.effective_permission(m);
        let model_part = match (&m.model, &m.effort) {
            (Some(mo), Some(ef)) => format!(" · {mo}/{ef}"),
            (Some(mo), None) => format!(" · {mo}"),
            (None, Some(ef)) => format!(" · {ef}"),
            (None, None) => String::new(),
        };

        let is_running = app.active_turns.contains_key(&m.alias);
        let prefix = if is_running { spinner } else { "●" };

        member_spans.push(Span::styled(
            format!("{prefix} {}", m.label()),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
        member_spans.push(Span::styled(
            format!(" [{}", m.short_session()),
            Style::default().fg(Color::DarkGray),
        ));
        member_spans.push(Span::styled(
            format!(" · {}", eff_perm.badge()),
            Style::default().fg(perm_inline_color(eff_perm)),
        ));
        member_spans.push(Span::styled(
            format!("{model_part}]"),
            Style::default().fg(Color::DarkGray),
        ));
        if let Some(turn) = app.active_turns.get(&m.alias) {
            member_spans.push(Span::styled(
                format!(" {}", turn.status),
                Style::default().fg(Color::DarkGray),
            ));
        }
    }
    if member_spans.is_empty() {
        member_spans.push(Span::styled(
            "No members — use /add codex or /attach",
            Style::default().fg(Color::Yellow),
        ));
    }
    let line2 = Line::from(member_spans);

    let sep = Line::from(Span::styled(
        "─".repeat(area.width as usize),
        Style::default().fg(Color::DarkGray),
    ));

    let p = Paragraph::new(vec![line1, line2, sep]);
    f.render_widget(p, area);
}

/// Messages and notes are append-only until App::replace_room. Keep one layout
/// for the current room and width, independent of scrolling and live turns.
#[derive(Default)]
pub struct TranscriptCache {
    key: Option<(u64, usize, MathMode)>,
    messages: usize,
    notes: usize,
    lines: Vec<Line<'static>>,
}

impl TranscriptCache {
    fn sync(&mut self, app: &App, width: usize) {
        let key = (app.room_generation, width, app.math_mode);
        if self.key != Some(key) {
            *self = Self {
                key: Some(key),
                ..Self::default()
            };
        }

        // A note can arrive after its message was already cached. Merge just
        // the new suffixes, including notes anchored before the first message.
        let mut notes = app.system_notes[self.notes..].iter().peekable();
        for msg in &app.room.messages[self.messages..] {
            while let Some((_, note)) = notes.next_if(|(seq, _)| *seq < msg.seq) {
                append_note(&mut self.lines, note, width);
            }
            append_message(&mut self.lines, msg, width, app.math_mode);
        }
        for (_, note) in notes {
            append_note(&mut self.lines, note, width);
        }
        self.messages = app.room.messages.len();
        self.notes = app.system_notes.len();
    }
}

fn append_note(lines: &mut Vec<Line<'static>>, note: &str, width: usize) {
    for raw_line in note.lines() {
        for wrapped in wrap_text(raw_line, width.saturating_sub(2)) {
            lines.push(Line::from(Span::styled(
                format!("  {wrapped}"),
                Style::default().fg(Color::Yellow),
            )));
        }
    }
    lines.push(Line::raw(""));
}

fn append_message(
    lines: &mut Vec<Line<'static>>,
    msg: &Message,
    width: usize,
    math_mode: MathMode,
) {
    let color = if msg.is_error {
        Color::LightRed
    } else {
        provider_color(msg.provider)
    };
    let ts = msg
        .timestamp
        .with_timezone(&Local)
        .format("%H:%M:%S")
        .to_string();
    let target_tag = match &msg.target {
        MessageTarget::All => String::new(),
        MessageTarget::Member(alias) if msg.sender == "You" => format!(" → @{alias}"),
        MessageTarget::Members(list) if msg.sender == "You" => {
            let m = list
                .iter()
                .map(|a| format!("@{a}"))
                .collect::<Vec<_>>()
                .join(" ");
            format!(" → {m}")
        }
        MessageTarget::Discuss if msg.blind_round == Some(1) => " [blind]".into(),
        MessageTarget::Discuss if msg.blind_round.is_some() => format!(" [review {}]", msg.blind_round.unwrap()),
        MessageTarget::Discuss if msg.sender == "You" => " [discuss]".to_string(),
        MessageTarget::Exec { alias, permission } if msg.sender == "You" => {
            format!(" → exec @{alias} [{}]", permission.badge())
        }
        MessageTarget::Exec { permission, .. } => format!(" [exec {}]", permission.badge()),
        _ => String::new(),
    };

    lines.push(Line::from(vec![
        Span::styled(
            format!("{} ", msg.sender),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("{ts}  #{}{target_tag}", msg.seq),
            Style::default().fg(Color::DarkGray),
        ),
    ]));

    if !msg.tools.is_empty() {
        let summary = msg.tools.join(" · ");
        for wrapped in wrap_text(&format!("↳ {summary}"), width.saturating_sub(2)) {
            lines.push(Line::from(Span::styled(
                format!("  {wrapped}"),
                Style::default().fg(Color::DarkGray),
            )));
        }
    }

    if msg.is_error {
        for wrapped in wrap_text(&msg.text, width.saturating_sub(2)) {
            lines.push(Line::from(Span::styled(
                format!("  {wrapped}"),
                Style::default().fg(Color::LightRed),
            )));
        }
    } else {
        lines.extend(render_markdown(&msg.text, width, "  ", math_mode));
    }
    lines.push(Line::raw(""));
}

fn render_transcript(f: &mut Frame, app: &App, area: Rect, history: &mut TranscriptCache) {
    // Reserve a 3-column right margin so CJK / ambiguous-width glyphs never clip at edge.
    let width = area.width.saturating_sub(3).max(16) as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();

    if app.room.messages.is_empty() && app.active_turns.is_empty() && app.system_notes.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            "  Multi-agent collaborative room (read-only by default).",
            Style::default().fg(Color::Gray),
        )));
        lines.push(Line::from(Span::styled(
            "  • Type a message for all members, or prefix @codex / @agy / @codex @agy.",
            Style::default().fg(Color::DarkGray),
        )));
        lines.push(Line::from(Span::styled(
            "  • /discuss 3 [topic] for alternating turns, /blind <topic> for independent answers and review.",
            Style::default().fg(Color::DarkGray),
        )));
        lines.push(Line::from(Span::styled(
            "  • /exec codex [mode] <task>  — delegate execution to one agent (ro/workspace/auto/yolo).",
            Style::default().fg(Color::DarkGray),
        )));
        lines.push(Line::from(Span::styled(
            if app.connected {
                "  • /rooms to switch rooms, /workers to see other machines, Ctrl+Q to detach."
            } else {
                "  • /handoff codex             — jump into native interactive codex, return to mbs on exit."
            },
            Style::default().fg(Color::DarkGray),
        )));
        lines.push(Line::from(Span::styled(
            "  • /model  ·  /attach  ·  /perm codex workspace  ·  /help",
            Style::default().fg(Color::DarkGray),
        )));
    }

    history.sync(app, width);

    let spinner = SPINNER[app.tick % SPINNER.len()];
    for member in &app.room.members {
        if let Some(turn) = app.active_turns.get(&member.alias) {
            let color = provider_color(Some(turn.provider));
            lines.push(Line::from(vec![
                Span::styled(
                    format!("{spinner} {} ", turn.alias),
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::styled(turn.status.clone(), Style::default().fg(Color::DarkGray)),
            ]));
            if !turn.tools.is_empty() {
                let summary = turn.tools.join(" · ");
                for wrapped in wrap_text(&format!("↳ {summary}"), width.saturating_sub(2)) {
                    lines.push(Line::from(Span::styled(
                        format!("  {wrapped}"),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
            if !turn.text.is_empty() {
                lines.extend(render_markdown(&turn.text, width, "  ", app.math_mode));
            }
            lines.push(Line::raw(""));
        }
    }

    let height = usize::from(area.height);
    let max_scroll = (history.lines.len() + lines.len()).saturating_sub(height);
    let start = if app.auto_scroll {
        max_scroll
    } else {
        max_scroll.saturating_sub(usize::from(app.scroll_from_bottom))
    };

    // Only materialize the viewport, even for histories over 65,535 lines.
    let visible: Vec<_> = history.lines[start.min(history.lines.len())..]
        .iter()
        .chain(lines.iter().skip(start.saturating_sub(history.lines.len())))
        .take(height)
        .cloned()
        .collect();
    let p = Paragraph::new(visible);
    f.render_widget(p, area);
}

fn render_status_bar(f: &mut Frame, app: &App, area: Rect) {
    let line = if let Some(notice) = app.stop_hint().or(app.status_notice.as_deref()) {
        Line::from(Span::styled(
            format!(" {notice}"),
            Style::default().fg(Color::Yellow),
        ))
    } else if let Some(ad) = &app.auto_discussion {
        Line::from(Span::styled(
            format!(
                " Autonomous discussion Round {}/{} · type & Enter to interject · Esc finish after reply · PgUp/PgDn scroll",
                ad.current_round, ad.total_rounds
            ),
            Style::default().fg(Color::Cyan),
        ))
    } else if app.is_busy() {
        Line::from(Span::styled(
            if app.connected {
                " Running... Esc cancel · PgUp/PgDn scroll · Ctrl+Q detach"
            } else {
                " Running... Esc cancel · PgUp/PgDn scroll · Ctrl+Q quit"
            },
            Style::default().fg(Color::DarkGray),
        ))
    } else {
        let mentions: String = app
            .room
            .members
            .iter()
            .map(|m| format!("@{}", m.alias))
            .collect::<Vec<_>>()
            .join(" ");
        Line::from(Span::styled(
            if app.connected {
                format!(" {mentions} · /discuss [N] · /exec · /rooms · /workers · /help · Ctrl+Q detach")
            } else {
                format!(" {mentions} · /discuss [N] · /exec · /handoff · /perm · /model · /attach · /help")
            },
            Style::default().fg(Color::DarkGray),
        ))
    };
    f.render_widget(Paragraph::new(line), area);
}

fn render_input(f: &mut Frame, app: &App, area: Rect) {
    let block = Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(Color::DarkGray));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let prompt_prefix = "❯ ";
    let full_w = inner.width.max(4) as usize;

    if app.input.is_empty() {
        let hint = if app.stop_hint().is_some() {
            ""
        } else if app.auto_discussion.is_some() {
            "Type to interject. Esc to finish this reply, Esc again to interrupt."
        } else if app.connected {
            "Ask everyone, @mention a member, /discuss 3, or /help"
        } else {
            "Ask everyone, @codex / @agy, /discuss 3, /exec codex <task>, or /handoff codex..."
        };
        let placeholder = Line::from(vec![
            Span::styled(
                prompt_prefix,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(hint, Style::default().fg(Color::DarkGray)),
        ]);
        f.render_widget(Paragraph::new(placeholder), inner);
        if matches!(app.modal, Modal::None) {
            f.set_cursor_position((inner.x + prompt_prefix.width() as u16, inner.y));
        }
        return;
    }

    let (wrapped_lines, cur_row, cur_col) =
        layout_input(&app.input, app.cursor_byte, prompt_prefix, full_w);

    let visible_h = inner.height.max(1) as usize;
    let scroll_row = if cur_row >= visible_h {
        cur_row - visible_h + 1
    } else {
        0
    };

    let styled_lines: Vec<Line> = wrapped_lines
        .into_iter()
        .enumerate()
        .skip(scroll_row)
        .take(visible_h)
        .map(|(i, text)| {
            if i == 0 {
                let body = text.strip_prefix(prompt_prefix).unwrap_or(&text);
                Line::from(vec![
                    Span::styled(
                        prompt_prefix,
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(body.to_string()),
                ])
            } else {
                Line::from(Span::raw(text))
            }
        })
        .collect();

    f.render_widget(Paragraph::new(styled_lines), inner);

    if matches!(app.modal, Modal::None) {
        let cx = inner.x + (cur_col.min(full_w.saturating_sub(1)) as u16);
        let cy = inner.y + ((cur_row.saturating_sub(scroll_row)).min(visible_h - 1) as u16);
        f.set_cursor_position((cx, cy));
    }
}

fn layout_input(
    input: &str,
    cursor_byte: usize,
    prompt_prefix: &str,
    max_w: usize,
) -> (Vec<String>, usize, usize) {
    let clamped_cursor = cursor_byte.min(input.len());
    let mut lines = vec![prompt_prefix.to_string()];
    let mut col = prompt_prefix.width();
    let mut cur_row = 0usize;
    let mut cur_col = col;
    let mut cursor_recorded = false;

    for (byte_idx, ch) in input.char_indices() {
        if !cursor_recorded && byte_idx == clamped_cursor {
            cur_row = lines.len() - 1;
            cur_col = col;
            cursor_recorded = true;
        }
        if ch == '\n' {
            lines.push(String::new());
            col = 0;
            continue;
        }
        let cw = ch.width().unwrap_or(1);
        if col + cw > max_w && col > 0 {
            lines.push(String::new());
            col = 0;
        }
        lines.last_mut().unwrap().push(ch);
        col += cw;
    }

    if !cursor_recorded {
        cur_row = lines.len() - 1;
        cur_col = col;
    }

    (lines, cur_row, cur_col)
}

fn render_model_picker_modal(
    f: &mut Frame,
    app: &App,
    area: Rect,
    member_idx: usize,
    selected: usize,
    effort_idx: usize,
    loading: bool,
) {
    let popup = centered_rect(86, 76, area);
    f.render_widget(Clear, popup);

    let Some(member) = app.room.members.get(member_idx) else {
        return;
    };

    let tabs: String = app
        .room
        .members
        .iter()
        .enumerate()
        .map(|(i, m)| {
            if i == member_idx {
                format!("[{}]", m.alias)
            } else {
                m.alias.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");

    let title = format!(" Model & Effort  {tabs}  [Tab: member | ←/→: effort | Space: apply+next | Enter: apply | Esc: close] ");
    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));

    let inner = block.inner(popup);
    f.render_widget(block, popup);

    let sub = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(2), Constraint::Min(3)])
        .split(inner);

    let current_model = member.model.as_deref().unwrap_or("default");
    let current_effort = member.effort.as_deref().unwrap_or("default");

    let catalog_key = member.model_catalog_key();
    let selected_effort = app
        .model_catalog
        .get(&catalog_key)
        .and_then(|v| v.get(selected))
        .and_then(|o| o.efforts.get(effort_idx))
        .map(|s| s.as_str())
        .unwrap_or("default");

    let info = Paragraph::new(vec![
        Line::from(vec![
            Span::styled("  Current: ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{} ({current_model} / {current_effort})", member.alias),
                Style::default()
                    .fg(provider_color(Some(member.provider)))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "    Selected effort (←/→): ",
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                format!("< {selected_effort} >"),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(Span::styled(
            "─".repeat(sub[0].width as usize),
            Style::default().fg(Color::DarkGray),
        )),
    ]);
    f.render_widget(info, sub[0]);

    if loading {
        let p = Paragraph::new(format!(
            "\n  Loading available models for {}...",
            member.provider
        ));
        f.render_widget(p, sub[1]);
        return;
    }

    let Some(opts) = app.model_catalog.get(&catalog_key) else {
        f.render_widget(
            Paragraph::new("\n  No models found. Press 'r' to retry or use /model <alias> <id>."),
            sub[1],
        );
        return;
    };

    let list_h = sub[1].height as usize;
    let offset = if selected >= list_h {
        selected - list_h + 1
    } else {
        0
    };

    let items: Vec<ListItem> = opts
        .iter()
        .enumerate()
        .skip(offset)
        .take(list_h)
        .map(|(i, o)| {
            let is_active = (o.id == "default" && member.model.is_none())
                || member
                    .model
                    .as_deref()
                    .map(|m| m.eq_ignore_ascii_case(&o.id))
                    .unwrap_or(false);
            let mark = if is_active { "● " } else { "  " };
            let line = Line::from(vec![
                Span::styled(mark, Style::default().fg(Color::Green)),
                Span::styled(
                    format!("{:<30}  ", o.id),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(o.display_name.clone(), Style::default().fg(Color::DarkGray)),
            ]);
            let style = if i == selected {
                Style::default()
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            ListItem::new(line).style(style)
        })
        .collect();

    f.render_widget(List::new(items), sub[1]);
}

fn render_attach_modal(
    f: &mut Frame,
    app: &App,
    area: Rect,
    loading: bool,
    selected: usize,
    provider_filter: Option<ProviderKind>,
    cwd_only: bool,
) {
    let popup = centered_rect(86, 75, area);
    f.render_widget(Clear, popup);

    let filter_label = provider_filter.map(|p| p.display_name()).unwrap_or("All");
    let cwd_label = if cwd_only { "This dir" } else { "All dirs" };
    let title = format!(
        " Attach Existing Session  [Tab: {filter_label}]  [c: {cwd_label}]  [Enter: bind | n: new slot | Esc: close] "
    );

    let block = Block::default()
        .title(title)
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));

    if loading {
        let p = Paragraph::new("\n  Scanning ~/.codex/sessions and agy conversations...").block(block);
        f.render_widget(p, popup);
        return;
    }

    let sessions = app.filtered_sessions();
    if sessions.is_empty() {
        let p = Paragraph::new(
            "\n  No saved sessions matched the filter. Press Tab or 'c' to broaden filter.",
        )
        .block(block);
        f.render_widget(p, popup);
        return;
    }

    let inner_h = popup.height.saturating_sub(2) as usize;
    let offset = if selected >= inner_h {
        selected - inner_h + 1
    } else {
        0
    };

    let items: Vec<ListItem> = sessions
        .iter()
        .enumerate()
        .skip(offset)
        .take(inner_h)
        .map(|(i, s)| {
            let short = if s.session_id.len() > 8 {
                &s.session_id[..8]
            } else {
                &s.session_id
            };
            let cwd_mark = if s
                .cwd
                .as_deref()
                .map(|p| same_dir(p, &app.room.cwd))
                .unwrap_or(false)
            {
                "*"
            } else {
                " "
            };
            let line = Line::from(vec![
                Span::styled(
                    format!("{cwd_mark}[{:5}] ", s.provider.as_str()),
                    Style::default()
                        .fg(provider_color(Some(s.provider)))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{}  ", s.updated_label),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(format!("{short}  "), Style::default().fg(Color::Yellow)),
                Span::raw(s.title.clone()),
            ]);
            let style = if i == selected {
                Style::default()
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            ListItem::new(line).style(style)
        })
        .collect();

    let list = List::new(items).block(block);
    f.render_widget(list, popup);
}

fn render_rooms_modal(f: &mut Frame, app: &App, area: Rect, selected: usize) {
    let popup = centered_rect(84, 70, area);
    f.render_widget(Clear, popup);

    let block = Block::default()
        .title(" Saved Rooms  [Enter: switch | n: new room | Esc: close] ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan));

    if app.saved_rooms.is_empty() {
        let p = Paragraph::new("\n  No saved rooms yet. Press 'n' for a new room or Esc.").block(block);
        f.render_widget(p, popup);
        return;
    }

    let inner_h = popup.height.saturating_sub(2) as usize;
    let offset = if selected >= inner_h {
        selected - inner_h + 1
    } else {
        0
    };

    let items: Vec<ListItem> = app
        .saved_rooms
        .iter()
        .enumerate()
        .skip(offset)
        .take(inner_h)
        .map(|(i, r)| {
            let members: String = r
                .members
                .iter()
                .map(|m| format!("{}:{}", m.alias, m.short_session()))
                .collect::<Vec<_>>()
                .join(", ");
            let current = if r.id == app.room.id { "*" } else { " " };
            let line = Line::from(vec![
                Span::styled(
                    format!("{current}#{} ", r.id),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(
                        "{}  ",
                        r.updated_at.with_timezone(&Local).format("%m-%d %H:%M")
                    ),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::raw(format!("{}  ", r.title)),
                Span::styled(
                    format!("({} msgs · {})", r.messages.len(), members),
                    Style::default().fg(Color::DarkGray),
                ),
            ]);
            let style = if i == selected {
                Style::default()
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            ListItem::new(line).style(style)
        })
        .collect();

    let list = List::new(items).block(block);
    f.render_widget(list, popup);
}

fn render_help_modal(f: &mut Frame, area: Rect, connected: bool) {
    let popup = centered_rect(82, 80, area);
    f.render_widget(Clear, popup);

    let text = if connected {
        vec![
            Line::styled(" Server room", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Line::raw("  <text> or @alias <text>      Ask everyone or selected members"),
            Line::raw("  /memory [init|path]          Read or locate this room's AGENTS.md"),
            Line::raw("  /remember <text or #seq>     Save a note. /forget <line> removes one."),
            Line::raw("  /blind [N] <topic>           Independent answers, then peer review (default 2 rounds)"),
            Line::raw("  /discuss [N] [topic]         Alternate speakers. Type to interject."),
            Line::raw("  Esc or /stop                 Finish this discussion reply. Repeat to interrupt."),
            Line::raw("  Ctrl+C                       Interrupt immediately, or detach when idle"),
            Line::raw("  /rooms or /switch <id>       Change rooms while other turns continue"),
            Line::raw("  /new [codex,peer=agy@mac]    Create a server room"),
            Line::raw("  /workers                     Show connected machines"),
            Line::raw("  /add <provider>[@mac] [name] Add a member, optionally on a worker"),
            Line::raw("  /remove <alias>              Remove a member"),
            Line::raw("  /attach <alias> <id>         Bind a native session before the first turn"),
            Line::raw("  /sessions                    Show agent names, session IDs and permissions"),
            Line::raw("  /model or /effort            Supply an alias and a value"),
            Line::raw("  /perm [alias] <mode>         Set room or member permission"),
            Line::raw("  /exec <alias> [mode] <task>  Delegate one task"),
            Line::raw("  /mode [par|seq]              Choose parallel or sequential replies"),
            Line::raw("  Ctrl+Q or /detach            Leave the server and its agents running"),
        ]
    } else {
        vec![
            Line::from(Span::styled(
                "Messaging & Autonomous Discussion",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::raw("  <text>                        Send to all members (or interject during /discuss)"),
            Line::raw("  @codex ... / @codex @agy ...  Address one or multiple specific members"),
            Line::raw("  /memory [init|path]          Read or locate this room's AGENTS.md"),
            Line::raw("  /remember <text or #seq>     Save a note. /forget <line> removes one."),
            Line::raw("  /blind [N] <topic>           Independent answers, then peer review (default 2 rounds)"),
            Line::raw("  /discuss [N] [topic]  (/d)    Run N alternating rounds (stops on [CONVERGED])"),
            Line::raw("  /stop  (or Esc)               In /discuss, finish this reply. Repeat at the prompt to cancel."),
            Line::raw("  Ctrl+C                        Cancel immediately, or quit if idle"),
            Line::raw("  /mode [par|seq]               Toggle parallel vs sequential replies"),
            Line::raw(""),
            Line::from(Span::styled(
                "Execution & Permissions (ro | workspace | auto | yolo)",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::raw("  /exec <alias> [mode] <task>   Let one member execute alone (default: workspace)"),
            Line::raw("  /handoff <alias> [mode] [msg] Suspend mbs -> run native interactive CLI -> return"),
            Line::raw("  /perm <ro|workspace|auto|yolo>           Set room default permission"),
            Line::raw("  /perm <alias> <mode|inherit>             Set per-member permission"),
            Line::raw(""),
            Line::from(Span::styled(
                "Models, Sessions & Rooms",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::raw("  /model (/m)                   Interactive model & effort picker (next turn)"),
            Line::raw("  /attach (/a)                  Attach existing Codex / Agy session"),
            Line::raw("  /sessions (/s)                Show agent names, resume commands, perms & models"),
            Line::raw("  /rooms (/r)                   Switch saved room or start new"),
            Line::raw("  /add <codex|agy|claude> [alias]  ·  /add acp [alias --] <cmd...>  ·  /remove <alias>"),
            Line::raw("  /math [unicode|raw]           Toggle Unicode vs Raw highlighted LaTeX math"),
            Line::raw(""),
            Line::from(Span::styled(
                "Keys",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::raw("  Enter send · Shift+Enter / Ctrl+J newline · PgUp/PgDn or Wheel scroll · Ctrl+Q save & quit"),
        ]
    };

    let p = Paragraph::new(text).block(
        Block::default()
            .title(" Help  [Esc / Enter to close] ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan)),
    );
    f.render_widget(p, popup);
}

fn compute_input_height(input: &str, width: u16) -> u16 {
    let w = (width as usize).max(1);
    let mut rows = 1usize;
    let mut col = 2usize; // "❯ "
    for ch in input.chars() {
        if ch == '\n' {
            rows += 1;
            col = 0;
            continue;
        }
        let cw = ch.width().unwrap_or(1);
        if col + cw > w {
            rows += 1;
            col = cw;
        } else {
            col += cw;
        }
    }
    (rows as u16) + 2
}

fn wrap_text(text: &str, max_width: usize) -> Vec<String> {
    let max_w = max_width.max(8);
    let mut out = Vec::new();
    for raw_line in text.split('\n') {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut cur_w = 0usize;
        let mut last_space_byte: Option<usize> = None;

        for ch in raw_line.chars() {
            let cw = ch.width_cjk().unwrap_or(1);
            if cur_w + cw > max_w && !current.is_empty() {
                if ch == ' ' {
                    out.push(current);
                    current = String::new();
                    cur_w = 0;
                    last_space_byte = None;
                    continue;
                }
                if let Some(sp) = last_space_byte.filter(|&idx| idx > current.len() / 2) {
                    let head = current[..sp].trim_end().to_string();
                    let tail = current[sp..].trim_start().to_string();
                    out.push(head);
                    cur_w = tail.width_cjk();
                    current = tail;
                    last_space_byte = current.rfind(' ');
                } else {
                    out.push(current);
                    current = String::new();
                    cur_w = 0;
                    last_space_byte = None;
                }
            }
            if ch == ' ' {
                last_space_byte = Some(current.len());
            }
            current.push(ch);
            cur_w += cw;
        }
        out.push(current);
    }
    out
}

fn shorten_path(path: &str, max_chars: usize) -> String {
    let count = path.chars().count();
    if count <= max_chars {
        return path.to_string();
    }
    let tail: String = path.chars().skip(count.saturating_sub(max_chars - 1)).collect();
    format!("…{tail}")
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::app::tests::test_app;

    fn message(app: &mut App, text: &str) {
        app.room.push_message(
            "You".into(),
            None,
            text.into(),
            vec![],
            MessageTarget::All,
            false,
        );
    }

    #[test]
    fn incremental_history_preserves_note_order_and_matches_full_layout() {
        let mut app = test_app();
        let mut cache = TranscriptCache::default();
        app.push_system_note("start".into());
        message(&mut app, "first");
        cache.sync(&app, 60);
        let prefix = cache.lines.clone();
        app.push_system_note("late".into());
        message(&mut app, "**second**");
        app.push_system_note("end".into());
        cache.sync(&app, 60);
        cache.sync(&app, 60);
        assert!(cache.lines.starts_with(&prefix));
        let mut fresh = TranscriptCache::default();
        fresh.sync(&app, 60);
        assert_eq!(cache.lines, fresh.lines);
        let text = cache.lines.iter().map(Line::to_string).collect::<String>();
        assert!(text.find("late").unwrap() < text.find("second").unwrap());
        assert!(text.find("second").unwrap() < text.find("end").unwrap());
    }

    #[test]
    fn history_reflows_on_width_math_mode_and_same_room_reload() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = test_app();
        let mut cache = TranscriptCache::default();
        message(
            &mut app,
            r"中文 $\theta$ with enough words to wrap on a narrow screen",
        );
        cache.sync(&app, 80);
        assert!(cache.lines[1].to_string().contains('θ'));
        let wide = cache.lines.len();
        cache.sync(&app, 20);
        assert!(cache.lines.len() > wide);
        app.math_mode = MathMode::Raw;
        cache.sync(&app, 20);
        assert!(cache.lines[1].to_string().contains(r"\theta"));

        let mut snapshot = app.room.clone();
        snapshot.messages[0].text = "reloaded".into();
        app.saved_rooms.push(snapshot);
        app.modal = Modal::Rooms { selected: 0 };
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        cache.sync(&app, 20);
        assert_eq!(cache.lines[1].to_string().trim(), "reloaded");
    }

    #[test]
    fn scroll_selects_visible_rows_across_cached_and_live_lines() {
        use ratatui::{backend::TestBackend, Terminal};
        let mut app = test_app();
        message(&mut app, "old");
        app.active_turns.insert(
            "codex".into(),
            crate::app::ActiveTurn {
                blind_round: None,
                alias: "codex".into(),
                provider: ProviderKind::Codex,
                text: "new".into(),
                status: "replying".into(),
                tools: vec![],
                sent_seqs: vec![],
                target: MessageTarget::All,
            },
        );
        let mut cache = TranscriptCache::default();
        let mut terminal = Terminal::new(TestBackend::new(60, 5)).unwrap();
        let mut rows = |app: &App| {
            let frame = terminal
                .draw(|f| render_transcript(f, app, f.area(), &mut cache))
                .unwrap();
            frame
                .buffer
                .content
                .chunks(60)
                .map(|row| {
                    row.iter()
                        .map(|cell| cell.symbol())
                        .collect::<String>()
                        .trim()
                        .to_owned()
                })
                .collect::<Vec<_>>()
        };
        let bottom = rows(&app);
        assert_eq!(bottom[0], "old");
        assert_eq!(bottom[3], "new");
        app.scroll_up(1);
        assert_eq!(rows(&app)[1], "old");
        app.scroll_down(1);
        assert_eq!(rows(&app), bottom);
    }

    #[test]
    fn cjk_input_layout_tracks_wide_cursor_accurately() {
        let text = "你好世界";
        let (lines, row, col) = layout_input(text, "你好".len(), "❯ ", 20);
        assert_eq!(lines, vec!["❯ 你好世界"]);
        assert_eq!(row, 0);
        assert_eq!(col, 2 + 4);
    }

    #[test]
    fn wrap_text_handles_cjk_and_spaces() {
        let wrapped = wrap_text("hello world test", 11);
        assert_eq!(wrapped, vec!["hello world", "test"]);
        let cjk = wrap_text("中文测试长度换行", 8);
        assert_eq!(cjk, vec!["中文测试", "长度换行"]);
    }
}
