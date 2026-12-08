//! Drawing. Reads [`App`] and writes to a frame; changes no state.

use chrono::{DateTime, Utc};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;

use super::app::{AgentRow, App, Column, Mode, Readiness, Screen};
use super::theme;
use crate::fmt;
use crate::identity::actor_harness;
use crate::model::{Assertion, Footprint, Standing, Status, TaskSummary, Verdict};
use crate::repo::Recalled;

/// Draw the whole screen.
pub fn render(frame: &mut Frame, app: &App, now: DateTime<Utc>) {
    let [header, body, status] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    render_header(frame, header, app);
    match app.screen {
        Screen::Queue => render_queue(frame, body, app, now),
        Screen::Memory => render_memory(frame, body, app, now),
        Screen::Swarm => render_swarm(frame, body, app, now),
        Screen::Graph => render_graph(frame, body, app, now),
        Screen::Groups => render_groups(frame, body, app),
    }
    render_status_bar(frame, status, app, now);

    match &app.mode {
        Mode::Help => render_help(frame, app),
        Mode::AddTask { title, body, focus } => render_add_task(frame, title, body, *focus),
        Mode::Supersede { replacement, .. } => render_supersede(frame, app, replacement),
        Mode::Answer {
            seq,
            question,
            answer,
        } => render_answer(frame, *seq, question, answer),
        Mode::TagFocus { input } => render_tag_focus(frame, app, input),
        Mode::TaskDetail {
            task,
            events,
            learned,
            recalled,
            readiness,
        } => render_task_detail(frame, task, events, learned, recalled, readiness, now),
        Mode::AssertionDetail { assertion } => render_assertion_detail(frame, app, assertion, now),
        Mode::Normal | Mode::Filter | Mode::Search => {}
    }
}

fn render_header(frame: &mut Frame, area: Rect, app: &App) {
    let tab = |label: &'static str, active: bool| {
        if active {
            Span::styled(format!(" {label} "), theme::focus_style().reversed())
        } else {
            Span::styled(format!(" {label} "), theme::dim_style())
        }
    };
    let line = Line::from(vec![
        Span::styled(" hird ", theme::focus_style()),
        tab("Queue", app.screen == Screen::Queue),
        tab("Memory", app.screen == Screen::Memory),
        tab("Swarm", app.screen == Screen::Swarm),
        tab("Graph", app.screen == Screen::Graph),
        tab("Groups", app.screen == Screen::Groups),
        Span::styled("  Tab switches · ? help · q quit", theme::dim_style()),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

// ---------------------------------------------------------------------- groups

fn render_groups(frame: &mut Frame, area: Rect, app: &App) {
    let [left, right] =
        Layout::horizontal([Constraint::Ratio(1, 2), Constraint::Ratio(1, 2)]).areas(area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::focus_style())
        .title(Span::styled(
            format!(" Groups ({}) ", app.rollups.len()),
            theme::focus_style(),
        ));
    if app.rollups.is_empty() {
        let hint = if app.all_projects {
            "groups belong to one project; press p to show this one"
        } else {
            "no groups yet — hird group add v1.2 makes one, and agents can with group_add"
        };
        frame.render_widget(
            Paragraph::new(hint)
                .style(theme::dim_style())
                .wrap(Wrap { trim: true })
                .block(block),
            area,
        );
        return;
    }

    let width = left.width.saturating_sub(4) as usize;
    let items: Vec<ListItem> = app
        .rollups
        .iter()
        .map(|r| ListItem::new(group_row(r, width, app.group_focus.as_deref())))
        .collect();
    let mut state = ListState::default();
    state.select(Some(app.group_selected.min(app.rollups.len() - 1)));
    frame.render_stateful_widget(
        List::new(items)
            .block(block)
            .highlight_style(theme::selection_style()),
        left,
        &mut state,
    );
    if let Some(rollup) = app.selected_rollup() {
        render_group_detail(frame, right, app, rollup);
    }
}

/// The style a group's one-word state wears: the colour of the task status
/// it most resembles, so the tree reads like the board.
fn group_state_style(state: crate::rollup::GroupState) -> Style {
    use crate::rollup::GroupState;
    match state {
        GroupState::Done => Style::default().fg(theme::status_color(Status::Done)),
        GroupState::NeedsAttention => Style::default().fg(theme::status_color(Status::Failed)),
        GroupState::Active => Style::default().fg(theme::status_color(Status::InProgress)),
        GroupState::Ready => Style::default().fg(theme::status_color(Status::Open)),
        GroupState::Blocked => theme::blocked_style(),
        GroupState::Empty | GroupState::Cancelled => theme::dim_style(),
    }
}

/// A text progress bar `width` cells wide.
fn progress_bar(percent: Option<u8>, width: usize) -> String {
    let filled = percent.map(|p| p as usize * width / 100).unwrap_or(0);
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

/// One row of the tree: indented name, state, a bar and the count.
fn group_row(r: &crate::rollup::Rollup, width: usize, focus: Option<&str>) -> Line<'static> {
    let name = if r.depth == 0 {
        r.path.clone()
    } else {
        r.path.rsplit('/').next().unwrap_or(&r.path).to_string()
    };
    let label = format!("{}{name}", "  ".repeat(r.depth));
    let count = if r.of > 0 {
        format!(" {}/{}", r.done, r.of)
    } else {
        String::new()
    };
    let state = r.state.as_str();
    // Name, state and count are kept; the bar takes what width is left.
    let fixed = label.chars().count() + 2 + state.len() + 1 + count.len() + 2;
    let bar = width.saturating_sub(fixed).min(16);
    let mut spans = vec![
        Span::styled(
            // `truncate` trims, so the indent goes on after it.
            format!(
                "{}{}",
                "  ".repeat(r.depth),
                fmt::truncate(&name, width.saturating_sub(4 + 2 * r.depth))
            ),
            if focus == Some(r.path.as_str()) {
                theme::focus_style()
            } else {
                Style::default()
            },
        ),
        Span::raw("  "),
        Span::styled(state.to_string(), group_state_style(r.state)),
        Span::raw(" "),
    ];
    if bar >= 4 {
        spans.push(Span::styled(
            progress_bar(r.percent, bar),
            Style::default().fg(theme::status_color(Status::Done)),
        ));
    }
    spans.push(Span::styled(count, theme::dim_style()));
    Line::from(spans)
}

fn render_group_detail(frame: &mut Frame, area: Rect, app: &App, r: &crate::rollup::Rollup) {
    let named = |seq: &i64| match app.titles.get(seq) {
        Some(title) => format!("#{seq} {}", fmt::truncate(title, 40)),
        None => format!("#{seq}"),
    };
    let mut lines: Vec<Line<'static>> = Vec::new();
    if !r.title.is_empty() {
        lines.push(Line::from(Span::styled(
            r.title.clone(),
            theme::focus_style(),
        )));
    }
    lines.push(Line::from(vec![
        Span::styled("state     ", theme::dim_style()),
        Span::styled(r.state.as_str().to_string(), group_state_style(r.state)),
    ]));
    let mut progress = r.progress();
    if r.waves_to_go > 0 {
        progress.push_str(&format!(
            ", {} wave{} to go",
            r.waves_to_go,
            if r.waves_to_go == 1 { "" } else { "s" }
        ));
    }
    lines.push(Line::from(vec![
        Span::styled("progress  ", theme::dim_style()),
        Span::raw(progress),
    ]));
    if !r.body.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("done when ", theme::dim_style()),
            Span::raw(r.body.trim().to_string()),
        ]));
    }
    let mut section = |title: &str, rows: Vec<String>, style: Style| {
        if rows.is_empty() {
            return;
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(title.to_string(), style)));
        for row in rows {
            lines.push(Line::from(format!("  {row}")));
        }
    };
    section(
        "needs attention",
        r.attention
            .iter()
            .map(|a| format!("{}  {}", named(&a.seq), a.why))
            .collect(),
        Style::default().fg(theme::status_color(Status::Failed)),
    );
    section(
        "active",
        r.active
            .iter()
            .map(|h| format!("{}  [{}]", named(&h.seq), h.holder))
            .collect(),
        Style::default().fg(theme::status_color(Status::InProgress)),
    );
    section(
        "ready",
        r.ready.iter().map(named).collect(),
        Style::default().fg(theme::status_color(Status::Open)),
    );
    section(
        "blocked",
        r.blocked.iter().map(named).collect(),
        theme::blocked_style(),
    );
    section(
        "waits on work outside",
        r.waits_outside.iter().map(named).collect(),
        theme::dim_style(),
    );
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Enter focuses the board on this group",
        theme::dim_style(),
    )));
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::dim_style())
        .title(Span::styled(format!(" {} ", r.path), theme::focus_style()));
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .wrap(Wrap { trim: false })
            .block(block),
        area,
    );
}

// ----------------------------------------------------------------- queue board

fn render_queue(frame: &mut Frame, area: Rect, app: &App, now: DateTime<Utc>) {
    let area = if app.mode == Mode::Filter || !app.filter.is_empty() {
        let [input, rest] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(3)]).areas(area);
        render_text_input(
            frame,
            input,
            "filter",
            &app.filter,
            app.mode == Mode::Filter,
        );
        rest
    } else {
        area
    };

    let columns = Layout::horizontal([Constraint::Ratio(1, 4); 4]).split(area);
    for (column, rect) in Column::ALL.into_iter().zip(columns.iter()) {
        render_column(frame, *rect, app, column, now);
    }
}

fn render_column(frame: &mut Frame, area: Rect, app: &App, column: Column, now: DateTime<Utc>) {
    let tasks = app.column_tasks(column);
    let focused = app.column == column && !app.mode.is_text_entry();

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(if focused {
            theme::focus_style()
        } else {
            theme::dim_style()
        })
        .title(Line::from(vec![
            Span::styled(format!(" {} ", column.title()), theme::focus_style()),
            Span::styled(format!("{} ", tasks.len()), theme::dim_style()),
        ]));

    if tasks.is_empty() {
        let hint = if app.filter.is_empty() {
            "—"
        } else {
            "no match"
        };
        frame.render_widget(
            Paragraph::new(hint).style(theme::dim_style()).block(block),
            area,
        );
        return;
    }

    let width = area.width.saturating_sub(4) as usize;
    let items: Vec<ListItem> = tasks
        .iter()
        .map(|task| {
            ListItem::new(task_card(
                task,
                width,
                now,
                app.blocked_by(task.seq),
                app.questions.get(&task.seq).map(|q| q.question.as_str()),
                app.reviews.get(&task.seq).copied(),
                app.under_review.get(&task.seq).copied(),
                app.verdicts.get(&task.seq).copied(),
                app.footprints.get(&task.seq).copied().unwrap_or_default(),
            ))
        })
        .collect();

    let mut state = ListState::default();
    if focused {
        state.select(Some(app.selected_index(column).min(tasks.len() - 1)));
    }
    frame.render_stateful_widget(
        List::new(items)
            .block(block)
            .highlight_style(theme::selection_style()),
        area,
        &mut state,
    );
}

/// One card: `#seq title`, then a line of badges when there is anything to say.
#[allow(clippy::too_many_arguments)]
fn task_card(
    task: &TaskSummary,
    width: usize,
    now: DateTime<Utc>,
    blocked_by: &[i64],
    awaiting_answer: Option<&str>,
    reviews: Option<i64>,
    under_review: Option<i64>,
    verdict: Option<Verdict>,
    footprint: Footprint,
) -> Text<'static> {
    let marker = match task.priority {
        p if p > 0 => Span::styled(format!("▲{p} "), Style::default().yellow()),
        p if p < 0 => Span::styled(format!("▼{} ", -p), theme::dim_style()),
        _ => Span::raw(""),
    };
    let title_width = width.saturating_sub(marker.content.len() + 5).max(8);

    let mut lines = vec![Line::from(vec![
        Span::styled(
            format!("#{} ", task.seq),
            Style::default().fg(theme::status_color(task.status)),
        ),
        marker,
        Span::raw(fmt::truncate(&task.title, title_width)),
    ])];

    let mut badges: Vec<Span> = Vec::new();
    if let Some(holder) = &task.claimed_by {
        badges.push(Span::styled(
            actor_harness(holder).to_string(),
            theme::badge_style(actor_harness(holder)),
        ));
        if let Some(expires) = &task.lease_expires_at {
            let text = fmt::lease_remaining(expires, now);
            let style = if text == "overdue" {
                theme::overdue_style()
            } else {
                theme::dim_style()
            };
            badges.push(Span::raw(" "));
            badges.push(Span::styled(text, style));
        }
    } else if task.status != Status::Open {
        badges.push(Span::styled(
            fmt::age_phrase(&task.updated_at, now),
            theme::dim_style(),
        ));
    }
    // A blocked task looks open but nobody can take it, so the card has to say
    // so — otherwise the board shows work that is not really available.
    if !blocked_by.is_empty() {
        if !badges.is_empty() {
            badges.push(Span::raw("  "));
        }
        badges.push(Span::styled(
            format!(
                "waits {}",
                blocked_by
                    .iter()
                    .map(|s| format!("#{s}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            ),
            theme::blocked_style(),
        ));
    }
    if awaiting_answer.is_some() {
        if !badges.is_empty() {
            badges.push(Span::raw("  "));
        }
        badges.push(Span::styled("awaits answer", theme::blocked_style()));
    }
    if !task.requirements.is_empty() {
        if !badges.is_empty() {
            badges.push(Span::raw("  "));
        }
        badges.push(Span::styled(
            format!("requires {}", task.requirements.join(",")),
            Style::default().cyan(),
        ));
    }
    if !task.tags.is_empty() {
        if !badges.is_empty() {
            badges.push(Span::raw("  "));
        }
        badges.push(Span::styled(
            format!("tags {}", task.tags.join(",")),
            theme::dim_style(),
        ));
    }
    // A review looks like any other open task until you know what it is, and
    // what it is decides who can take it — which is exactly the thing a human
    // scanning the board needs to see without opening the card.
    if let Some(reviewed) = reviews {
        if !badges.is_empty() {
            badges.push(Span::raw("  "));
        }
        badges.push(Span::styled(
            format!("reviews #{reviewed}"),
            Style::default().magenta(),
        ));
    }
    // A done card whose review has not concluded is provisionally done: its
    // dependents may already be building on it, and a sent-back would reopen
    // it. Saying so is what keeps this card's green honest.
    if let Some(review) = under_review {
        if task.status == Status::Done {
            if !badges.is_empty() {
                badges.push(Span::raw("  "));
            }
            badges.push(Span::styled(
                format!("under review #{review}"),
                Style::default().magenta(),
            ));
        }
    }
    // The verdict, where it still describes the card: `done` with an upheld
    // verdict has been read and signed for by another harness, and `open`
    // with a sent-back one is a round of rework, not fresh work. Any other
    // combination means a human moved the task since, and the badge would be
    // telling yesterday's story.
    match verdict {
        Some(Verdict::Upheld) if task.status == Status::Done => {
            if !badges.is_empty() {
                badges.push(Span::raw("  "));
            }
            badges.push(Span::styled("upheld", Style::default().green()));
        }
        Some(Verdict::SentBack) if task.status == Status::Open => {
            if !badges.is_empty() {
                badges.push(Span::raw("  "));
            }
            badges.push(Span::styled("sent back", Style::default().yellow()));
        }
        _ => {}
    }
    // What the tree says, which is the one badge on the card nobody wrote
    // about themselves. Silent where hird was not watching: an empty space
    // says "no evidence", and `read-only` would be saying something else.
    //
    // Last on the line because it is the badge a narrow column can afford to
    // lose — the ones before it decide whether the card can be worked at all.
    if let Some(badge) = footprint.badge() {
        if !badges.is_empty() {
            badges.push(Span::raw("  "));
        }
        badges.push(Span::styled(badge, theme::witness_style()));
    }
    if !badges.is_empty() {
        let mut line = vec![Span::raw("   ")];
        line.extend(badges);
        lines.push(Line::from(line));
    }
    Text::from(lines)
}

// ------------------------------------------------------------- swarm / radar

/// Who is working what, and what is ready to go out next.
///
/// The left pane is the conflict radar: one row per live agent, its declared
/// files underneath, and a red line for every overlap with another agent. The
/// right pane is the pipeline — the tasks that could be handed out right now,
/// then what each later wave is waiting on.
fn render_swarm(frame: &mut Frame, area: Rect, app: &App, now: DateTime<Utc>) {
    let [left, right] =
        Layout::horizontal([Constraint::Ratio(3, 5), Constraint::Ratio(2, 5)]).areas(area);
    render_agents(frame, left, app, now);
    render_pipeline(frame, right, app);
}

fn render_agents(frame: &mut Frame, area: Rect, app: &App, now: DateTime<Utc>) {
    let clashing = app.agents.iter().filter(|a| !a.overlaps.is_empty()).count();
    // A contention is an overlap that has stopped being hypothetical, so it is
    // the count worth putting in the title when there is one.
    let contended = app
        .agents
        .iter()
        .filter(|a| !a.contentions.is_empty())
        .count();
    let title = match (contended, clashing) {
        (0, 0) => format!(" Agents ({}) ", app.agents.len()),
        (0, n) => format!(" Agents ({}) · {n} overlapping ", app.agents.len()),
        (n, _) => format!(" Agents ({}) · {n} in a moving file ", app.agents.len()),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(match (contended, clashing) {
            (0, 0) => theme::focus_style(),
            (0, _) => theme::conflict_style(),
            _ => theme::contention_style(),
        })
        .title(Span::styled(title, theme::focus_style()));

    if app.agents.is_empty() {
        frame.render_widget(
            Paragraph::new("no agent is holding a task right now")
                .style(theme::dim_style())
                .block(block),
            area,
        );
        return;
    }

    let width = area.width.saturating_sub(4) as usize;
    let items: Vec<ListItem> = app
        .agents
        .iter()
        .map(|agent| ListItem::new(agent_card(agent, width, now)))
        .collect();
    let mut state = ListState::default();
    state.select(Some(app.swarm_selected.min(app.agents.len() - 1)));
    frame.render_stateful_widget(
        List::new(items)
            .block(block)
            .highlight_style(theme::selection_style()),
        area,
        &mut state,
    );
}

fn agent_card(agent: &AgentRow, width: usize, now: DateTime<Utc>) -> Text<'static> {
    let harness = actor_harness(&agent.holder);
    let mut header = vec![
        Span::styled(format!("{harness} "), theme::badge_style(harness)),
        Span::styled(
            format!("#{} ", agent.seq),
            Style::default().fg(theme::status_color(agent.status)),
        ),
        Span::raw(fmt::truncate(&agent.title, width.saturating_sub(24).max(8))),
    ];
    if let Some(expires) = &agent.lease_expires_at {
        let text = fmt::lease_remaining(expires, now);
        let style = if text == "overdue" {
            theme::overdue_style()
        } else {
            theme::dim_style()
        };
        header.push(Span::styled(format!("  {text}"), style));
    }

    let mut lines = vec![Line::from(header)];
    let files = if agent.patterns.is_empty() {
        Span::styled("   (no files declared)".to_string(), theme::dim_style())
    } else {
        Span::styled(
            format!("   {}", fmt::truncate(&agent.patterns.join(", "), width)),
            Style::default().cyan(),
        )
    };
    lines.push(Line::from(files));
    // Declared above, witnessed below. Reading the two lines against each
    // other is the point of the screen: an agent whose second line has wandered
    // off its first is a claim nobody else's collision check can see.
    if !agent.changed.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("   ↳ {}", fmt::truncate(&agent.changed.join(", "), width)),
            theme::witness_style(),
        )));
    } else if let Some(label) = agent.footprint.label(true) {
        // Nothing has moved. Said out loud, because the blank line it would
        // otherwise be is also what a project hird cannot watch looks like.
        lines.push(Line::from(Span::styled(
            format!("   ↳ {label}"),
            theme::dim_style(),
        )));
    }
    for overlap in &agent.overlaps {
        lines.push(Line::from(Span::styled(
            format!(
                "   !! {} also in {} on #{} ({})",
                overlap.pattern,
                overlap.other_pattern,
                overlap.other_seq,
                actor_harness(&overlap.other_holder),
            ),
            theme::conflict_style(),
        )));
    }
    // Last, and loudest: the overlap that has stopped being hypothetical.
    for contention in &agent.contentions {
        lines.push(Line::from(Span::styled(
            format!("   ⚠ {}", fmt::truncate(contention, width)),
            theme::contention_style(),
        )));
    }
    // Equally loud, and worse: the ground this agent is building on has
    // stopped being done while it works.
    for shifted in &agent.shifted {
        lines.push(Line::from(Span::styled(
            format!("   ⚠ {}", fmt::truncate(shifted, width)),
            theme::contention_style(),
        )));
    }
    Text::from(lines)
}

fn render_pipeline(frame: &mut Frame, area: Rect, app: &App) {
    let workable = app.workable();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme::dim_style())
        .title(Span::styled(
            format!(" Ready to dispatch ({}) ", workable.len()),
            theme::focus_style(),
        ));

    let mut lines: Vec<Line<'static>> = Vec::new();
    if workable.is_empty() {
        lines.push(Line::from(Span::styled(
            "nothing an agent could pick up",
            theme::dim_style(),
        )));
    }
    for task in &workable {
        lines.push(Line::from(vec![
            Span::styled(
                format!("#{} ", task.seq),
                Style::default().fg(theme::status_color(task.status)),
            ),
            Span::raw(fmt::truncate(
                &task.title,
                area.width.saturating_sub(8) as usize,
            )),
        ]));
    }

    // Everything after the first wave is, by definition, waiting for it.
    let later: usize = app.waves.iter().skip(1).map(Vec::len).sum();
    if later > 0 {
        lines.push(Line::from(""));
        let rounds = app.waves.len() - 1;
        lines.push(Line::from(Span::styled(
            format!(
                "{later} more behind them, across {rounds} later {}",
                if rounds == 1 { "wave" } else { "waves" }
            ),
            theme::dim_style(),
        )));
        for (index, wave) in app.waves.iter().enumerate().skip(1) {
            let listed = wave
                .iter()
                .map(|s| format!("#{s}"))
                .collect::<Vec<_>>()
                .join(" ");
            lines.push(Line::from(Span::styled(
                format!("  wave {}  {listed}", index + 1),
                theme::dim_style(),
            )));
        }
    }
    frame.render_widget(
        // `trim: false` so the wave indentation survives wrapping.
        Paragraph::new(Text::from(lines))
            .block(block)
            .wrap(Wrap { trim: false }),
        area,
    );
}

// ------------------------------------------------------------------- graph

/// The dependency graph, laid out by wave.
///
/// One column per wave, with the finished ground live work still builds on
/// in a column of its own on the left, and the selected task's neighbours lit
/// up around it: what it waits for to the left, what waits for it to the
/// right. Edges are said on each card and shown by the lighting rather than
/// drawn as lines — a terminal is a poor medium for a dozen crossing arrows,
/// and `hird web` exists for the picture.
fn render_graph(frame: &mut Frame, area: Rect, app: &App, now: DateTime<Utc>) {
    let columns = app.graph_columns();
    if columns.is_empty() {
        let hint = if app.tasks.is_empty() {
            "nothing filed yet — hird add or hird plan apply puts work here"
        } else {
            "no unfinished tasks; the graph has run its course"
        };
        frame.render_widget(
            Paragraph::new(hint).style(theme::dim_style()).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(theme::dim_style())
                    .title(Span::styled(" Graph ", theme::focus_style())),
            ),
            area,
        );
        return;
    }

    let selected = app.graph_selected();
    let needs: std::collections::BTreeSet<i64> = selected
        .map(|seq| app.needs_of(seq))
        .unwrap_or_default()
        .into_iter()
        .collect();
    let feeds: std::collections::BTreeSet<i64> = selected
        .map(|seq| app.feeds_of(seq))
        .unwrap_or_default()
        .into_iter()
        .collect();

    // A column narrower than a card is not worth drawing, so when more waves
    // exist than fit, the window slides to keep the selected one on screen.
    const MIN_COLUMN: u16 = 26;
    let visible = (usize::from(area.width / MIN_COLUMN).max(1)).min(columns.len());
    let first = app
        .graph_column
        .saturating_sub(visible - 1)
        .min(columns.len() - visible);
    let areas = Layout::horizontal(vec![Constraint::Fill(1); visible]).split(area);

    for (slot, index) in (first..first + visible).enumerate() {
        let column = &columns[index];
        let focused = index == app.graph_column;
        let mut title = vec![Span::styled(
            format!(" {} ", column.title),
            theme::focus_style(),
        )];
        if slot == 0 && first > 0 {
            title.insert(0, Span::styled(" ◀", theme::dim_style()));
        }
        if slot + 1 == visible && first + visible < columns.len() {
            title.push(Span::styled(
                format!("▶ {} more ", columns.len() - first - visible),
                theme::dim_style(),
            ));
        }
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(if focused {
                theme::focus_style()
            } else {
                theme::dim_style()
            })
            .title(Line::from(title));

        let rect = areas[slot];
        let width = rect.width.saturating_sub(4) as usize;
        let items: Vec<ListItem> = column
            .seqs
            .iter()
            .filter_map(|seq| app.tasks.iter().find(|t| t.seq == *seq))
            .map(|task| ListItem::new(graph_card(task, width, now, app, &needs, &feeds)))
            .collect();
        let mut state = ListState::default();
        if focused && !items.is_empty() {
            state.select(Some(app.graph_row.min(items.len() - 1)));
        }
        frame.render_stateful_widget(
            List::new(items)
                .block(block)
                .highlight_style(theme::selection_style()),
            rect,
            &mut state,
        );
    }
}

/// A queue card with one more line: the edges, in words — and, for a
/// neighbour of the selected task, which side of it this card is on.
fn graph_card(
    task: &TaskSummary,
    width: usize,
    now: DateTime<Utc>,
    app: &App,
    needs: &std::collections::BTreeSet<i64>,
    feeds: &std::collections::BTreeSet<i64>,
) -> Text<'static> {
    let mut text = task_card(
        task,
        width,
        now,
        app.blocked_by(task.seq),
        app.questions.get(&task.seq).map(|q| q.question.as_str()),
        app.reviews.get(&task.seq).copied(),
        app.under_review.get(&task.seq).copied(),
        app.verdicts.get(&task.seq).copied(),
        app.footprints.get(&task.seq).copied().unwrap_or_default(),
    );
    let list = |seqs: &[i64]| {
        seqs.iter()
            .map(|s| format!("#{s}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut spans: Vec<Span<'static>> = Vec::new();
    if needs.contains(&task.seq) {
        spans.push(Span::styled(
            "▶ the selected task waits for this",
            theme::focus_style().cyan(),
        ));
    } else if feeds.contains(&task.seq) {
        spans.push(Span::styled(
            "◀ waits for the selected task",
            theme::focus_style().cyan(),
        ));
    } else {
        let upstream = app.needs_of(task.seq);
        let downstream = app.feeds_of(task.seq);
        if !upstream.is_empty() {
            spans.push(Span::styled(
                format!("needs {}", list(&upstream)),
                theme::dim_style(),
            ));
        }
        if !downstream.is_empty() {
            if !spans.is_empty() {
                spans.push(Span::styled(" · ", theme::dim_style()));
            }
            spans.push(Span::styled(
                format!("feeds {}", list(&downstream)),
                theme::dim_style(),
            ));
        }
    }
    if !spans.is_empty() {
        spans.insert(0, Span::raw("   "));
        text.lines.push(Line::from(spans));
    }
    text
}

// --------------------------------------------------------------- memory browser

fn render_memory(frame: &mut Frame, area: Rect, app: &App, now: DateTime<Utc>) {
    let [input, list] = Layout::vertical([Constraint::Length(1), Constraint::Min(3)]).areas(area);
    render_text_input(frame, input, "search", &app.query, app.mode == Mode::Search);

    let title = match (app.include_superseded, app.shaky_only) {
        (true, true) => " Assertions (shaky, including superseded) ",
        (true, false) => " Assertions (including superseded) ",
        (false, true) => " Assertions (shaky only) ",
        (false, false) => " Assertions ",
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(if app.mode.is_text_entry() {
            theme::dim_style()
        } else {
            theme::focus_style()
        })
        .title(Span::styled(title, theme::focus_style()));

    if app.assertions.is_empty() {
        let hint = if app.shaky_only {
            "nothing shaky — every anchored assertion still matches the code it came from"
        } else if app.query.trim().is_empty() {
            "nothing recorded yet — agents write here with mem_store"
        } else {
            "no match"
        };
        frame.render_widget(
            Paragraph::new(hint).style(theme::dim_style()).block(block),
            area,
        );
        return;
    }

    let width = area.width.saturating_sub(4) as usize;
    let items: Vec<ListItem> = app
        .assertions
        .iter()
        .map(|a| ListItem::new(assertion_row(a, app, width, now)))
        .collect();

    let mut state = ListState::default();
    state.select(Some(app.memory_selected.min(app.assertions.len() - 1)));
    frame.render_stateful_widget(
        List::new(items)
            .block(block)
            .highlight_style(theme::selection_style()),
        list,
        &mut state,
    );
}

fn assertion_row(a: &Assertion, app: &App, width: usize, now: DateTime<Utc>) -> Text<'static> {
    let mut meta = vec![Span::styled(
        actor_harness(&a.actor).to_string(),
        theme::badge_style(actor_harness(&a.actor)),
    )];
    meta.push(Span::styled(
        format!("  {}", fmt::age_phrase(&a.created_at, now)),
        theme::dim_style(),
    ));
    if let Some(seq) = a.task_id.as_ref().and_then(|id| app.task_seqs.get(id)) {
        meta.push(Span::styled(
            format!("  learned on #{seq}"),
            theme::dim_style(),
        ));
    }
    let tags = a.tag_list();
    if !tags.is_empty() {
        meta.push(Span::styled(
            format!("  #{}", tags.join(" #")),
            Style::default().cyan(),
        ));
    }
    if a.superseded_by.is_some() {
        meta.push(Span::styled("  superseded", Style::default().red()));
    }
    // The badge is the whole point of the footing on a list this dense: a
    // reader scanning twenty rows should be able to see which ones the code has
    // moved out from under without opening any of them.
    if let Some(standing) = app.standing(a).filter(|s| **s != Standing::Unanchored) {
        meta.push(Span::styled(
            format!("  {}", standing.as_str()),
            theme::standing_style(standing),
        ));
    }
    if app.all_projects {
        meta.push(Span::styled(format!("  {}", a.project), theme::dim_style()));
    }

    let content = if a.superseded_by.is_some() {
        Span::styled(
            fmt::truncate(&a.content, width),
            theme::dim_style().crossed_out(),
        )
    } else {
        Span::raw(fmt::truncate(&a.content, width))
    };
    Text::from(vec![Line::from(content), Line::from(meta)])
}

// -------------------------------------------------------------------- chrome

fn render_text_input(frame: &mut Frame, area: Rect, label: &str, value: &str, active: bool) {
    let cursor = if active { "▌" } else { "" };
    let line = Line::from(vec![
        Span::styled(
            format!(" {label} "),
            if active {
                theme::focus_style().reversed()
            } else {
                theme::dim_style()
            },
        ),
        Span::raw(" "),
        Span::raw(value.to_string()),
        Span::styled(cursor, theme::focus_style()),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn render_status_bar(frame: &mut Frame, area: Rect, app: &App, now: DateTime<Utc>) {
    if let Some(toast) = &app.toast {
        let style = if toast.is_error {
            Style::default().red().bold()
        } else {
            Style::default().green()
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(format!(" {}", toast.text), style))),
            area,
        );
        return;
    }

    let scope = if app.all_projects {
        "all projects".to_string()
    } else {
        shorten_path(&app.project)
    };
    let ready = app.workable().len();
    let counts = Status::ALL
        .into_iter()
        .filter_map(|s| app.counts.get(&s).filter(|n| **n > 0).map(|n| (s, *n)))
        .map(|(s, n)| {
            Span::styled(
                format!("{n} {s}  "),
                Style::default().fg(theme::status_color(s)),
            )
        });

    let mut spans = vec![
        Span::styled(
            format!(" {}  ", shorten_path(&app.db_path.to_string_lossy())),
            theme::dim_style(),
        ),
        Span::styled(format!("{scope}  "), Style::default().cyan()),
    ];
    // A focused board shows a fraction of the work, and every count after
    // this is that fraction's — so the bar says which, first.
    let focus = match (&app.group_focus, &app.tag_focus) {
        (Some(path), Some(tag)) => Some(format!("in {path}, tagged {tag}")),
        (Some(path), None) => Some(format!("in {path}")),
        (None, Some(tag)) => Some(format!("tagged {tag}")),
        (None, None) => None,
    };
    if let Some(focus) = focus {
        spans.push(Span::styled(
            format!("{focus} (Esc: all)  "),
            theme::focus_style(),
        ));
    }
    spans.extend(counts);
    spans.push(Span::styled(
        format!("· {ready} ready  "),
        Style::default().fg(theme::status_color(Status::Open)),
    ));
    // A recess changes what every count above means — ready work nobody is
    // being handed — so the bar says it in the colour of work that cannot
    // move, reason and all.
    if let Some(recess) = &app.recess {
        let reason = if recess.reason.is_empty() {
            String::new()
        } else {
            format!(" — {}", crate::fmt::truncate(&recess.reason, 28))
        };
        spans.push(Span::styled(
            format!("· in recess{reason}  "),
            theme::blocked_style(),
        ));
    }
    // A parked question is the one kind of stall nothing else will clear:
    // the queue deliberately does not summon an agent to it, so it waits on
    // somebody reading this bar. Shown only when there is one, in the colour
    // the board already uses for work that cannot move.
    let awaiting = app.questions.len();
    if awaiting > 0 {
        spans.push(Span::styled(
            format!("· {awaiting} awaiting you  "),
            theme::blocked_style(),
        ));
    }
    spans.push(Span::styled(
        format!("· {} memory  ", app.memory_total),
        theme::dim_style(),
    ));
    spans.push(Span::styled(
        format!("· polled {}", app.poll_age(now)),
        theme::dim_style(),
    ));
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Keep the last two path components, so the status bar stays readable.
///
/// The elision is only worth it when it actually saves room, so `/tmp/x` is
/// left alone rather than becoming the longer `…/tmp/x`.
fn shorten_path(path: &str) -> String {
    let tail: Vec<&str> = path.rsplit('/').take(2).collect();
    if tail.len() < 2 {
        return path.to_string();
    }
    let shortened = format!("…/{}/{}", tail[1], tail[0]);
    if shortened.chars().count() < path.chars().count() {
        shortened
    } else {
        path.to_string()
    }
}

// ------------------------------------------------------------------ overlays

fn render_help(frame: &mut Frame, app: &App) {
    let common: &[(&str, &str)] = &[
        ("Tab", "next screen (Shift-Tab for the previous one)"),
        ("p", "toggle project filter (current / all)"),
        ("/ · t", "filter or search · focus the board on a tag"),
        ("? / q", "this help / quit"),
    ];
    let queue: &[(&str, &str)] = &[
        ("j / k", "move down / up"),
        ("h / l", "previous / next column"),
        ("g / G", "first / last card"),
        ("Enter", "open the task, its history and what was learned"),
        ("a", "add a task (Tab for the body, Enter to save)"),
        ("A", "answer the selected task's question"),
        ("c / r", "cancel / reopen the selected task"),
    ];
    let memory: &[(&str, &str)] = &[
        ("j / k", "move down / up"),
        ("Enter", "show the assertion and its provenance"),
        ("d", "supersede it with something truer"),
        ("s", "show or hide superseded assertions"),
        ("f", "only the ones whose files have moved since"),
    ];
    // One section for the two screens that share their keys: the swarm's
    // list of agents and the graph's columns of waves are both walked with
    // j/k, and the graph adds h/l to step between waves.
    let swarm: &[(&str, &str)] = &[
        ("j / k", "move between agents, within a wave, or groups"),
        ("h / l", "previous / next wave (Graph)"),
        ("Enter", "open the task; on Groups, focus the board on it"),
        ("Esc", "let go of a focused group or tag (on any screen)"),
    ];

    let mut lines = Vec::new();
    // Blank line *before* each section rather than after every one: the same
    // separation, without spending a row between the last section and the
    // note that follows it. Rows are the scarce thing here — the box has to
    // fit a short terminal whole, and what does not fit is simply not drawn.
    let section = |title: &str, keys: &[(&str, &str)], lines: &mut Vec<Line<'static>>| {
        if !lines.is_empty() {
            lines.push(Line::from(""));
        }
        lines.push(Line::from(Span::styled(
            title.to_string(),
            theme::focus_style(),
        )));
        for (key, description) in keys {
            lines.push(Line::from(vec![
                Span::styled(format!("  {key:<8}"), Style::default().cyan()),
                Span::raw(description.to_string()),
            ]));
        }
    };
    section("Anywhere", common, &mut lines);
    section("Queue board", queue, &mut lines);
    section("Memory browser", memory, &mut lines);
    section("Swarm · Graph · Groups", swarm, &mut lines);
    // No separator before the note: it is dim and reads as a footer already,
    // and the row it would cost is a row the box does not have on a short
    // terminal.
    lines.push(Line::from(Span::styled(
        format!(
            "Leases last {} minutes; expired claims return to Open automatically.",
            app.config.lease_ttl_minutes
        ),
        theme::dim_style(),
    )));

    // Sized to what the box will actually draw, not to how many lines went
    // in: the overlay wraps, so one long line costs two rows, and a height
    // counted in lines silently loses the last one. How to close this lives
    // in the title, where a clipped row cannot take it.
    let height = wrapped_height(&lines, HELP_WIDTH);
    overlay(
        frame,
        " Keys · any key closes ",
        Text::from(lines),
        HELP_WIDTH,
        height,
    );
}

/// The help overlay's width. Wide enough that the lease note fits on one row,
/// which is one row the key list gets to keep.
const HELP_WIDTH: u16 = 72;

/// How many rows `lines` occupy once [`overlay`] wraps them to `width`,
/// borders included.
fn wrapped_height(lines: &[Line<'static>], width: u16) -> u16 {
    let inner = width.saturating_sub(2).max(1) as usize;
    let rows: usize = lines.iter().map(|line| wrapped_rows(line, inner)).sum();
    u16::try_from(rows).unwrap_or(u16::MAX).saturating_add(2)
}

/// Greedy word wrap, counted rather than performed — the same rule
/// `Wrap { trim: false }` applies, which is what the box will be drawn with.
fn wrapped_rows(line: &Line<'_>, inner: usize) -> usize {
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    let mut rows = 1;
    let mut used = 0;
    for word in text.split(' ') {
        let width = word.chars().count();
        if used == 0 {
            used = width;
        } else if used + 1 + width <= inner {
            used += 1 + width;
        } else {
            rows += 1;
            used = width;
        }
        // A single word longer than the box breaks across rows of its own.
        while used > inner {
            rows += 1;
            used -= inner;
        }
    }
    rows
}

fn render_add_task(frame: &mut Frame, title: &str, body: &str, focus: usize) {
    let field = |label: &str, value: &str, active: bool| {
        Line::from(vec![
            Span::styled(
                format!("{label:<7}"),
                if active {
                    theme::focus_style()
                } else {
                    theme::dim_style()
                },
            ),
            Span::raw(value.to_string()),
            Span::styled(if active { "▌" } else { "" }, theme::focus_style()),
        ])
    };
    let text = Text::from(vec![
        field("title", title, focus == 0),
        field("body", body, focus == 1),
        Line::from(""),
        Line::from(Span::styled(
            "Tab switches field · Enter saves · Esc cancels",
            theme::dim_style(),
        )),
    ]);
    overlay(frame, " New task ", text, 70, 8);
}

fn render_supersede(frame: &mut Frame, app: &App, replacement: &str) {
    let original = app
        .selected_assertion()
        .map(|a| a.content.clone())
        .unwrap_or_default();
    let text = Text::from(vec![
        Line::from(Span::styled("replacing", theme::dim_style())),
        Line::from(Span::styled(original, theme::dim_style().crossed_out())),
        Line::from(""),
        Line::from(vec![
            Span::styled("with   ", theme::focus_style()),
            Span::raw(replacement.to_string()),
            Span::styled("▌", theme::focus_style()),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "Enter saves · empty text records a retraction · Esc cancels",
            theme::dim_style(),
        )),
    ]);
    overlay(frame, " Supersede assertion ", text, 76, 10);
}

/// The `t` prompt: what is typed, and the tags in use it finds, live.
fn render_tag_focus(frame: &mut Frame, app: &App, input: &str) {
    const SHOWN: usize = 6;
    let found = app.tag_suggestions(input);
    let mut lines = vec![
        Line::from(vec![
            Span::styled("tag  ", theme::focus_style()),
            Span::raw(input.to_string()),
            Span::styled("▌", theme::focus_style()),
        ]),
        Line::from(""),
    ];
    if app.tags_in_use.is_empty() {
        lines.push(Line::from(Span::styled(
            "no tags yet — `hird tag <seq> security` adds one",
            theme::dim_style(),
        )));
    } else if found.is_empty() {
        lines.push(Line::from(Span::styled(
            "no tag in use matches",
            theme::dim_style(),
        )));
    }
    for (tag, count) in found.iter().take(SHOWN) {
        lines.push(Line::from(vec![
            Span::styled(format!("  {tag}"), Style::default().cyan()),
            Span::styled(
                format!("  {count} task{}", if *count == 1 { "" } else { "s" }),
                theme::dim_style(),
            ),
        ]));
    }
    if found.len() > SHOWN {
        lines.push(Line::from(Span::styled(
            format!("  … {} more", found.len() - SHOWN),
            theme::dim_style(),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Enter focuses · * searches, e.g. deploy.* · Tab completes · empty Enter clears · Esc cancels",
        theme::dim_style(),
    )));
    let height = wrapped_height(&lines, 78);
    overlay(
        frame,
        " Focus the board on a tag ",
        Text::from(lines),
        78,
        height,
    );
}

fn render_answer(frame: &mut Frame, seq: i64, question: &str, answer: &str) {
    let text = Text::from(vec![
        Line::from(Span::styled("question", theme::dim_style())),
        Line::from(question.to_string()),
        Line::from(""),
        Line::from(vec![
            Span::styled("answer  ", theme::focus_style()),
            Span::raw(answer.to_string()),
            Span::styled("▌", theme::focus_style()),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "Enter answers and makes the task claimable · Esc cancels",
            theme::dim_style(),
        )),
    ]);
    overlay(frame, &format!(" Answer task #{seq} "), text, 78, 10);
}

#[allow(clippy::too_many_arguments)]
fn render_task_detail(
    frame: &mut Frame,
    task: &crate::model::Task,
    events: &[crate::model::TaskEvent],
    learned: &[Assertion],
    recalled: &[Recalled],
    readiness: &Readiness,
    now: DateTime<Utc>,
) {
    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                format!("#{} ", task.seq),
                Style::default().fg(theme::status_color(task.status)),
            ),
            Span::styled(task.title.clone(), theme::focus_style()),
        ]),
        Line::from(vec![
            Span::styled(
                format!("{}  ", task.status),
                Style::default().fg(theme::status_color(task.status)),
            ),
            Span::styled(
                match (&task.claimed_by, &task.lease_expires_at) {
                    (Some(holder), Some(expires)) => {
                        format!("{holder} · {}", fmt::lease_remaining(expires, now))
                    }
                    (Some(holder), None) => holder.clone(),
                    _ => format!("created {}", fmt::age_phrase(&task.created_at, now)),
                },
                theme::dim_style(),
            ),
        ]),
    ];
    if !readiness.waiting_for.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("waits for  ", theme::focus_style()),
            Span::styled(
                readiness
                    .waiting_for
                    .iter()
                    .map(|b| match b.pending_review {
                        Some(review) if b.status == Status::Done => {
                            format!("#{} (done, under review {review})", b.seq)
                        }
                        _ => format!("#{} ({})", b.seq, b.status),
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
                theme::blocked_style(),
            ),
        ]));
    }
    for question in &readiness.questions {
        lines.push(Line::from(vec![
            Span::styled("question   ", theme::focus_style()),
            Span::styled(
                question.question.clone(),
                if question.is_answered() {
                    theme::dim_style()
                } else {
                    theme::blocked_style()
                },
            ),
        ]));
        if let Some(answer) = &question.answer {
            lines.push(Line::from(vec![
                Span::styled("answer     ", theme::focus_style()),
                Span::raw(answer.clone()),
            ]));
        } else {
            lines.push(Line::from(Span::styled(
                "           press A on the card to answer",
                theme::blocked_style(),
            )));
        }
    }
    // The ground under the task: each finished dependency, standing first,
    // then as much of its own result as the line can hold.
    for ground in &readiness.ground {
        let result = ground
            .result
            .as_deref()
            .map(|r| format!(" — {}", fmt::truncate(r, 56)))
            .unwrap_or_default();
        lines.push(Line::from(vec![
            Span::styled("built on   ", theme::focus_style()),
            Span::styled(
                format!("{}{result}", ground.label()),
                if ground.standing.is_provisional() {
                    Style::default().magenta()
                } else {
                    theme::dim_style()
                },
            ),
        ]));
    }
    if !readiness.blocks.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("blocks     ", theme::focus_style()),
            Span::styled(
                readiness
                    .blocks
                    .iter()
                    .map(|s| format!("#{s}"))
                    .collect::<Vec<_>>()
                    .join(", "),
                theme::dim_style(),
            ),
        ]));
    }
    if !readiness.paths.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("files      ", theme::focus_style()),
            Span::raw(readiness.paths.join(", ")),
        ]));
    }
    if !readiness.requirements.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("requires   ", theme::focus_style()),
            Span::styled(readiness.requirements.join(", "), Style::default().cyan()),
        ]));
    }
    if !readiness.tags.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("tags       ", theme::focus_style()),
            Span::raw(readiness.tags.join(", ")),
        ]));
    }
    // `files` above is what somebody said would happen; this is what the tree
    // says did — including the case where the answer is "nothing at all".
    if let Some(sentence) = readiness.footprint.describe(task.status.is_active()) {
        lines.push(Line::from(vec![
            Span::styled("changed    ", theme::focus_style()),
            Span::styled(sentence, theme::witness_style()),
        ]));
    }
    if task.review {
        lines.push(Line::from(vec![
            Span::styled("review     ", theme::focus_style()),
            Span::raw("on finishing, by another harness".to_string()),
        ]));
    }
    for recusal in &readiness.recusals {
        lines.push(Line::from(vec![
            Span::styled("recused    ", Style::default().magenta()),
            Span::styled(recusal.describe(), Style::default().magenta()),
        ]));
    }
    if let Some(latest) = readiness.verdicts.last() {
        let style = match latest.verdict {
            Verdict::Upheld => Style::default().green(),
            Verdict::SentBack => Style::default().yellow(),
        };
        let rounds = if readiness.verdicts.len() > 1 {
            format!(", verdict {} on this work", readiness.verdicts.len())
        } else {
            String::new()
        };
        lines.push(Line::from(vec![
            Span::styled("verdict    ", theme::focus_style()),
            Span::styled(format!("{}{rounds}", latest.describe()), style),
        ]));
    }
    for delivered in &readiness.delivered {
        lines.push(Line::from(vec![
            Span::styled("verdict    ", theme::focus_style()),
            Span::raw(format!(
                "{} on task {}, delivered by this review",
                delivered.verdict, delivered.task_seq
            )),
        ]));
    }
    for conflict in &readiness.conflicts {
        lines.push(Line::from(vec![
            Span::styled("overlap    ", theme::conflict_style()),
            Span::styled(conflict.describe(), theme::conflict_style()),
        ]));
    }
    if !task.body.trim().is_empty() {
        lines.push(Line::from(""));
        lines.extend(task.body.lines().map(|l| Line::from(l.to_string())));
    }
    if let Some(result) = &task.result {
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled("result  ", theme::focus_style()),
            Span::raw(result.clone()),
        ]));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled("history", theme::focus_style())));
    for event in events {
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {:>9}  ", fmt::age_phrase(&event.at, now)),
                theme::dim_style(),
            ),
            Span::styled(
                format!("{:<14}", event.kind),
                Style::default().fg(theme::status_color(Status::Open)),
            ),
            Span::styled(
                format!("{:<18}", actor_harness(&event.actor)),
                theme::badge_style(actor_harness(&event.actor)),
            ),
            Span::raw(fmt::truncate(&event.detail, 60)),
        ]));
    }

    if !learned.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "learned while working this",
            theme::focus_style(),
        )));
        for assertion in learned {
            lines.push(Line::from(format!("  · {}", assertion.content)));
        }
    }

    // What the queue would hand an agent that claimed this task: facts from
    // earlier work in the same files, each with the reason it surfaced.
    if !recalled.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "recalled from earlier work",
            theme::focus_style(),
        )));
        for item in recalled {
            lines.push(Line::from(format!("  · {}", item.assertion.content)));
            lines.push(Line::from(Span::styled(
                format!("    {}", item.reason.describe()),
                theme::dim_style(),
            )));
        }
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "any key closes this",
        theme::dim_style(),
    )));
    overlay(frame, " Task ", Text::from(lines), 96, 32);
}

fn render_assertion_detail(
    frame: &mut Frame,
    app: &App,
    assertion: &Assertion,
    now: DateTime<Utc>,
) {
    let mut lines = vec![Line::from(assertion.content.clone()), Line::from("")];
    let row = |label: &str, value: String, lines: &mut Vec<Line<'static>>| {
        lines.push(Line::from(vec![
            Span::styled(format!("{label:<10}"), theme::dim_style()),
            Span::raw(value),
        ]));
    };
    row("asserted", assertion.actor.clone(), &mut lines);
    row(
        "when",
        format!(
            "{} ({})",
            assertion.created_at,
            fmt::age_phrase(&assertion.created_at, now)
        ),
        &mut lines,
    );
    row("project", assertion.project.clone(), &mut lines);
    if !assertion.tags.is_empty() {
        row("tags", assertion.tags.replace(',', ", "), &mut lines);
    }
    if let Some(seq) = assertion
        .task_id
        .as_ref()
        .and_then(|id| app.task_seqs.get(id))
    {
        row("task", format!("#{seq}"), &mut lines);
    }
    if let Some(by) = &assertion.superseded_by {
        row("superseded", format!("by {by}"), &mut lines);
    }
    row("id", assertion.id.clone(), &mut lines);

    if let Some(standing) = app
        .standing(assertion)
        .filter(|s| **s != Standing::Unanchored)
    {
        lines.push(Line::from(""));
        lines.push(Line::from(vec![
            Span::styled("footing   ", theme::dim_style()),
            Span::styled(
                standing.as_str().to_string(),
                theme::standing_style(standing),
            ),
            Span::styled(
                format!("  {}", standing.paths().join(", ")),
                theme::dim_style(),
            ),
        ]));
        if let Some(why) = standing.describe() {
            lines.push(Line::from(vec![
                Span::raw("          "),
                Span::styled(why, theme::dim_style()),
            ]));
        }
    }
    if let Some(voices) = app.voices_of(assertion) {
        lines.push(Line::from(vec![
            Span::styled("voices    ", theme::dim_style()),
            Span::raw(voices.clone()),
        ]));
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "any key closes this",
        theme::dim_style(),
    )));
    overlay(frame, " Assertion ", Text::from(lines), 86, 16);
}

/// Draw a centred box over whatever is beneath it.
fn overlay(frame: &mut Frame, title: &str, text: Text<'static>, width: u16, height: u16) {
    let area = centered(frame.area(), width, height);
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(text).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(theme::focus_style())
                .title(Span::styled(title.to_string(), theme::focus_style())),
        ),
        area,
    );
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    use crate::config::Config;
    use crate::db::Db;
    use crate::repo::NewAssertion;
    use crate::tui::app::App;

    const PROJECT: &str = "/tmp/project";

    /// Render the app to an off-screen buffer and return it as plain text.
    fn screen(app: &App) -> String {
        screen_at(app, 120)
    }

    /// The same, at a chosen width. A card's badges are truncated by the
    /// column they sit in, so anything about the last of them has to say what
    /// terminal it is talking about.
    fn screen_at(app: &App, width: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, 30)).unwrap();
        terminal
            .draw(|frame| render(frame, app, Utc::now()))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn app_with(db: &Db) -> App {
        let mut app = App::new(
            PathBuf::from("/home/user/.local/share/hird/hird.db"),
            PROJECT.to_string(),
            Config::default(),
        );
        app.refresh(db).unwrap();
        app
    }

    #[test]
    fn the_groups_screen_draws_the_tree_and_the_selected_rollup() {
        let db = Db::open_in_memory().unwrap();
        db.groups()
            .add(
                PROJECT,
                "v1.2",
                "Release 1.2",
                "changelog written",
                "cli",
                false,
            )
            .unwrap();
        db.groups()
            .add(PROJECT, "v1.2/serde", "", "", "cli", false)
            .unwrap();
        let seq = db
            .tasks()
            .create(PROJECT, "Port the loader", "", 0, "cli")
            .unwrap()
            .seq;
        db.groups()
            .put(PROJECT, "v1.2/serde", &[seq], "cli")
            .unwrap();
        let mut app = app_with(&db);
        app.screen = Screen::Groups;
        let out = screen(&app);
        assert!(out.contains("Groups (2)"), "{out}");
        assert!(out.contains("v1.2  ready"), "{out}");
        assert!(out.contains("  serde  ready"), "{out}");
        assert!(out.contains("Release 1.2"), "{out}");
        assert!(
            out.contains("progress  0/1 done (0%), 1 wave to go"),
            "{out}"
        );
        assert!(out.contains("done when changelog written"), "{out}");
        assert!(out.contains("#1 Port the loader"), "{out}");

        app.group_focus = Some("v1.2".into());
        let out = screen(&app);
        assert!(out.contains("in v1.2 (Esc: all)"), "{out}");
    }

    #[test]
    fn the_groups_screen_says_how_to_start_when_there_are_none() {
        let db = Db::open_in_memory().unwrap();
        let mut app = app_with(&db);
        app.screen = Screen::Groups;
        assert!(screen(&app).contains("hird group add v1.2"));
    }

    #[test]
    fn shorten_path_keeps_the_tail() {
        assert_eq!(shorten_path("/home/user/code/hird"), "…/code/hird");
        assert_eq!(shorten_path("hird.db"), "hird.db");
        assert_eq!(shorten_path("/tmp/x"), "/tmp/x");
    }

    #[test]
    fn centering_never_leaves_the_frame() {
        let area = Rect::new(0, 0, 40, 10);
        let small = centered(area, 100, 100);
        assert_eq!(small, Rect::new(0, 0, 40, 10));
        let fitted = centered(area, 20, 4);
        assert_eq!(fitted, Rect::new(10, 3, 20, 4));
    }

    #[test]
    fn the_board_draws_four_columns_and_the_tabs() {
        let db = Db::open_in_memory().unwrap();
        let out = screen(&app_with(&db));
        assert!(out.contains("Queue"), "{out}");
        assert!(out.contains("Memory"), "{out}");
        assert!(out.contains("Open"), "{out}");
        assert!(out.contains("Claimed"), "{out}");
        assert!(out.contains("Done"), "{out}");
        assert!(out.contains("Failed"), "{out}");
    }

    #[test]
    fn a_card_shows_its_number_title_holder_and_countdown() {
        let db = Db::open_in_memory().unwrap();
        let seq = db
            .tasks()
            .create(PROJECT, "write the parser", "", 0, "cli")
            .unwrap()
            .seq;
        db.tasks()
            .claim(seq, "codex:9f2c", Config::default().lease_ttl())
            .unwrap();

        let out = screen(&app_with(&db));
        assert!(out.contains("#1"), "{out}");
        assert!(out.contains("write the parser"), "{out}");
        assert!(out.contains("codex"), "holder badge missing:\n{out}");
        assert!(out.contains("left"), "lease countdown missing:\n{out}");
    }

    #[test]
    fn a_card_shows_its_tags_and_the_bar_says_when_a_tag_is_focused() {
        let db = Db::open_in_memory().unwrap();
        let seq = db
            .tasks()
            .create(PROJECT, "harden login", "", 0, "cli")
            .unwrap()
            .seq;
        db.tags().set(seq, &["security".into()], "cli").unwrap();

        let mut app = app_with(&db);
        assert!(screen(&app).contains("tags security"));
        app.tag_focus = Some("sec*".into());
        app.refresh(&db).unwrap();
        let out = screen(&app);
        assert!(out.contains("tagged sec* (Esc: all)"), "{out}");

        app.mode = Mode::TagFocus {
            input: "sec".into(),
        };
        let out = screen(&app);
        assert!(out.contains("Focus the board on a tag"), "{out}");
        assert!(out.contains("security  1 task"), "{out}");
    }

    #[test]
    fn a_card_shows_the_capabilities_work_requires() {
        let db = Db::open_in_memory().unwrap();
        let seq = db
            .tasks()
            .create(PROJECT, "visual QA", "", 0, "cli")
            .unwrap()
            .seq;
        db.requirements()
            .set(seq, &["browser".into()], "cli")
            .unwrap();

        let out = screen(&app_with(&db));
        assert!(out.contains("requires browser"), "{out}");
    }

    /// The card has to distinguish work that left a mark from work that only
    /// read — and both of those from a task hird was never watching, which is
    /// what every card on this in-memory board is until a baseline is taken.
    #[test]
    fn a_card_says_whether_the_work_moved_anything() {
        let db = Db::open_in_memory().unwrap();
        let read = db
            .tasks()
            .create(PROJECT, "audit the loader", "", 0, "cli")
            .unwrap()
            .seq;
        let wrote = db
            .tasks()
            .create(PROJECT, "port the loader", "", 0, "cli")
            .unwrap()
            .seq;
        let ttl = Config::default().lease_ttl();
        for seq in [read, wrote] {
            db.tasks().claim(seq, "codex:9f2c", ttl).unwrap();
        }

        // Unwatched so far, so the board says nothing either way.
        let out = screen_at(&app_with(&db), 160);
        assert!(!out.contains("read-only"), "{out}");

        for seq in [read, wrote] {
            db.witnessed()
                .begin(seq, &crate::witness::Tree::default(), "codex:9f2c")
                .unwrap();
        }
        db.witnessed()
            .record(
                wrote,
                &[crate::witness::Change {
                    path: "src/config.rs".into(),
                    kind: crate::witness::ChangeKind::Modified,
                    hash: "h1".into(),
                }],
                "cli",
            )
            .unwrap();

        let out = screen_at(&app_with(&db), 160);
        assert!(out.contains("read-only"), "{out}");
        assert!(out.contains("modified 1"), "{out}");
    }

    #[test]
    fn priority_markers_only_appear_when_priority_is_set() {
        let db = Db::open_in_memory().unwrap();
        db.tasks()
            .create(PROJECT, "ordinary", "", 0, "cli")
            .unwrap();
        assert!(!screen(&app_with(&db)).contains('▲'));

        db.tasks().create(PROJECT, "urgent", "", 3, "cli").unwrap();
        assert!(screen(&app_with(&db)).contains("▲3"));
    }

    #[test]
    fn the_status_bar_reports_the_database_scope_and_counts() {
        let db = Db::open_in_memory().unwrap();
        db.tasks().create(PROJECT, "a", "", 0, "cli").unwrap();
        let out = screen(&app_with(&db));
        assert!(out.contains("…/hird/hird.db"), "{out}");
        assert!(out.contains("/tmp/project"), "{out}");
        assert!(out.contains("1 open"), "{out}");
        assert!(out.contains("polled"), "{out}");
    }

    #[test]
    fn a_toast_replaces_the_status_bar() {
        let db = Db::open_in_memory().unwrap();
        let mut app = app_with(&db);
        app.toast = Some(crate::tui::app::Toast {
            text: "task 1 is now cancelled".into(),
            is_error: false,
        });
        assert!(screen(&app).contains("task 1 is now cancelled"));
    }

    #[test]
    fn empty_columns_say_so_differently_when_filtering() {
        let db = Db::open_in_memory().unwrap();
        let mut app = app_with(&db);
        assert!(screen(&app).contains('—'));

        db.tasks().create(PROJECT, "a task", "", 0, "cli").unwrap();
        app.refresh(&db).unwrap();
        app.filter = "nothing matches".into();
        assert!(screen(&app).contains("no match"));
    }

    #[test]
    fn the_memory_browser_shows_content_provenance_and_the_task_link() {
        let db = Db::open_in_memory().unwrap();
        let seq = db
            .tasks()
            .create(PROJECT, "write the parser", "", 0, "cli")
            .unwrap()
            .seq;
        db.memory()
            .store(NewAssertion {
                project: PROJECT,
                content: "the lexer lives in src/lex.rs",
                tags: "parser",
                actor: "claude-code:af31",
                task_seq: Some(seq),
            })
            .unwrap();

        let mut app = app_with(&db);
        app.screen = Screen::Memory;
        let out = screen(&app);
        assert!(out.contains("the lexer lives in src/lex.rs"), "{out}");
        assert!(out.contains("claude-code"), "{out}");
        assert!(out.contains("learned on #1"), "{out}");
        assert!(out.contains("#parser"), "{out}");
        assert!(out.contains("search"), "search box missing:\n{out}");
    }

    /// A reader scanning twenty rows has to see which ones the code has moved
    /// out from under, without opening any of them.
    #[test]
    fn the_memory_browser_badges_an_assertion_whose_files_have_moved() {
        let db = Db::open_in_memory().unwrap();
        let a = db
            .memory()
            .store(NewAssertion {
                project: PROJECT,
                content: "the lexer lives in src/lex.rs",
                tags: "",
                actor: "claude-code:af31",
                task_seq: None,
            })
            .unwrap();

        let mut app = app_with(&db);
        app.screen = Screen::Memory;
        // This project is not a git checkout, so nothing computes a standing —
        // which is what makes it the right place to test the rendering alone.
        assert!(!screen(&app).contains("shaky"));

        app.standings.insert(
            a.id.clone(),
            crate::model::Standing::Shaky {
                moved: vec![crate::model::Shift {
                    path: "src/lex.rs".into(),
                    gone: false,
                }],
                firm: vec![],
            },
        );
        let out = screen(&app);
        assert!(out.contains("shaky"), "{out}");

        // And opening it says what moved and what to do about it.
        app.mode = Mode::AssertionDetail {
            assertion: Box::new(a),
        };
        let detail = screen(&app);
        assert!(detail.contains("footing"), "{detail}");
        assert!(detail.contains("src/lex.rs"), "{detail}");
        assert!(detail.contains("re-read"), "{detail}");
    }

    #[test]
    fn an_empty_memory_browser_explains_where_assertions_come_from() {
        let db = Db::open_in_memory().unwrap();
        let mut app = app_with(&db);
        app.screen = Screen::Memory;
        assert!(screen(&app).contains("mem_store"));
    }

    #[test]
    fn the_help_overlay_lists_every_documented_key() {
        let db = Db::open_in_memory().unwrap();
        let mut app = app_with(&db);
        app.mode = Mode::Help;
        let out = screen(&app);
        for key in [
            "Tab", "j / k", "h / l", "Enter", "a", "c", "r", "d", "p", "q",
        ] {
            assert!(out.contains(key), "help omits {key:?}:\n{out}");
        }
        assert!(out.contains("15 minutes"), "{out}");
    }

    /// The lease note is the last thing in the help box, and a box sized by
    /// counting lines loses it the moment one of them wraps — silently, since
    /// nothing else in the app reports what did not get drawn. It has to
    /// survive on the short terminal the rest of these tests draw to, with
    /// every section still separated.
    #[test]
    fn the_help_overlay_draws_its_last_line_whole() {
        let db = Db::open_in_memory().unwrap();
        let mut app = app_with(&db);
        app.mode = Mode::Help;
        let out = screen(&app);
        assert!(
            out.contains("expired claims return to Open automatically."),
            "{out}"
        );
        // How to close it lives in the title, which clipping cannot reach.
        assert!(out.contains("any key closes"), "{out}");
        for section in [
            "Anywhere",
            "Queue board",
            "Memory browser",
            "Swarm",
            "Graph",
        ] {
            assert!(out.contains(section), "help omits {section:?}:\n{out}");
        }
    }

    /// Counted the way the box is drawn: greedily, on spaces, at the width
    /// inside the borders.
    #[test]
    fn wrapped_height_counts_the_rows_a_wrap_will_take() {
        let one = Line::from("four words fit here");
        let two = Line::from("a line long enough to need a second row of its own");
        // 19 characters inside a box 12 wide (10 usable) is two rows.
        assert_eq!(wrapped_rows(&one, 10), 2);
        assert_eq!(wrapped_rows(&one, 40), 1);
        assert_eq!(wrapped_rows(&Line::from(""), 10), 1);
        // A word longer than the box breaks across rows of its own.
        assert_eq!(wrapped_rows(&Line::from("abcdefghijkl"), 5), 3);
        // Two lines, one of them wrapping, plus the two border rows.
        assert_eq!(wrapped_height(&[one, two], 22), 1 + 3 + 2);
    }

    #[test]
    fn the_add_prompt_shows_both_fields() {
        let db = Db::open_in_memory().unwrap();
        let mut app = app_with(&db);
        app.mode = Mode::AddTask {
            title: "new work".into(),
            body: "the details".into(),
            focus: 1,
        };
        let out = screen(&app);
        assert!(out.contains("New task"), "{out}");
        assert!(out.contains("new work"), "{out}");
        assert!(out.contains("the details"), "{out}");
        assert!(out.contains("Esc cancels"), "{out}");
    }

    #[test]
    fn the_task_detail_overlay_shows_body_history_and_assertions() {
        let db = Db::open_in_memory().unwrap();
        let task = db
            .tasks()
            .create(
                PROJECT,
                "write the parser",
                "start with the lexer",
                0,
                "cli",
            )
            .unwrap();
        db.memory()
            .store(NewAssertion {
                project: PROJECT,
                content: "the lexer is hand written",
                tags: "",
                actor: "codex:9f2c",
                task_seq: Some(task.seq),
            })
            .unwrap();

        let mut app = app_with(&db);
        app.mode = Mode::TaskDetail {
            readiness: Box::new(Readiness::default()),
            task: Box::new(db.tasks().get(task.seq).unwrap()),
            events: db.tasks().events(&task.id, 40).unwrap(),
            learned: db.memory().for_task(&task.id).unwrap(),
            recalled: Vec::new(),
        };
        let out = screen(&app);
        assert!(out.contains("start with the lexer"), "{out}");
        assert!(out.contains("history"), "{out}");
        assert!(out.contains("created"), "{out}");
        assert!(out.contains("the lexer is hand written"), "{out}");
    }

    /// The human sees what their agents are being told, and why.
    #[test]
    fn the_task_detail_overlay_shows_what_earlier_work_learned() {
        let db = Db::open_in_memory().unwrap();
        let earlier = db
            .tasks()
            .create(PROJECT, "port the config loader", "", 0, "cli")
            .unwrap();
        db.scopes()
            .declare(
                earlier.seq,
                &["src/config.rs".to_string()],
                "cli",
                crate::repo::OnConflict::Report,
            )
            .unwrap();
        db.memory()
            .store(NewAssertion {
                project: PROJECT,
                content: "env vars beat the config file",
                tags: "",
                actor: "codex:9f2c",
                task_seq: Some(earlier.seq),
            })
            .unwrap();
        let mine = db
            .tasks()
            .create(PROJECT, "audit the loader", "", 0, "cli")
            .unwrap();
        db.scopes()
            .declare(
                mine.seq,
                &["src/*.rs".to_string()],
                "cli",
                crate::repo::OnConflict::Report,
            )
            .unwrap();

        let mut app = app_with(&db);
        app.mode = Mode::TaskDetail {
            readiness: Box::new(Readiness::default()),
            task: Box::new(db.tasks().get(mine.seq).unwrap()),
            events: Vec::new(),
            learned: Vec::new(),
            recalled: db.recall().for_task(mine.seq, 5).unwrap(),
        };
        let out = screen(&app);
        assert!(out.contains("recalled from earlier work"), "{out}");
        assert!(out.contains("env vars beat the config file"), "{out}");
        assert!(out.contains("src/config.rs"), "{out}");
    }

    #[test]
    fn the_assertion_detail_overlay_shows_full_provenance() {
        let db = Db::open_in_memory().unwrap();
        let assertion = db
            .memory()
            .store(NewAssertion {
                project: PROJECT,
                content: "the api listens on 8080",
                tags: "api,net",
                actor: "codex:9f2c",
                task_seq: None,
            })
            .unwrap();
        let mut app = app_with(&db);
        app.screen = Screen::Memory;
        app.mode = Mode::AssertionDetail {
            assertion: Box::new(assertion.clone()),
        };
        let out = screen(&app);
        assert!(out.contains("the api listens on 8080"), "{out}");
        assert!(out.contains("codex:9f2c"), "{out}");
        assert!(out.contains("api, net"), "{out}");
        assert!(out.contains(&assertion.id), "{out}");
    }

    #[test]
    fn rendering_survives_a_tiny_terminal() {
        let db = Db::open_in_memory().unwrap();
        db.tasks().create(PROJECT, "a task", "", 0, "cli").unwrap();
        let mut app = app_with(&db);
        app.mode = Mode::Help;

        for (w, h) in [(20u16, 5u16), (1, 1), (200, 60)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|frame| render(frame, &app, Utc::now()))
                .expect("rendering must not panic at {w}x{h}");
        }
    }

    // -------------------------------------------------------- swarm / radar

    /// A board with codex holding a wide refactor and claude-code holding a
    /// task inside it, plus one blocked task waiting on both.
    fn swarming(db: &Db) -> App {
        use crate::repo::OnConflict;
        let ttl = Config::default().lease_ttl();
        let wide = db
            .tasks()
            .create(PROJECT, "wide refactor", "", 0, "cli")
            .unwrap()
            .seq;
        let narrow = db
            .tasks()
            .create(PROJECT, "fix the db module", "", 0, "cli")
            .unwrap()
            .seq;
        let later = db
            .tasks()
            .create(PROJECT, "write the release notes", "", 0, "cli")
            .unwrap()
            .seq;
        db.scopes()
            .declare(wide, &["src/**".into()], "cli", OnConflict::Report)
            .unwrap();
        db.scopes()
            .declare(narrow, &["src/db.rs".into()], "cli", OnConflict::Report)
            .unwrap();
        db.deps().add(later, wide, "cli").unwrap();
        db.deps().add(later, narrow, "cli").unwrap();
        db.tasks().claim(wide, "codex:9f2c", ttl).unwrap();
        db.tasks().claim(narrow, "claude-code:af31", ttl).unwrap();

        let mut app = app_with(db);
        app.screen = Screen::Swarm;
        app
    }

    /// The swarm screen's second line is what actually happened, and the last
    /// one is the overlap that has stopped being a prediction.
    #[test]
    fn the_swarm_screen_separates_what_was_declared_from_what_moved() {
        let db = Db::open_in_memory().unwrap();
        let mut app = swarming(&db);

        // Both agents declared `src/db.rs` between them, and it has now moved
        // under both — recorded here the way a sweep would record it.
        for (seq, hash) in [(1, "old-version"), (2, "current-version")] {
            db.witnessed()
                .begin(seq, &crate::witness::Tree::default(), "codex:9f2c")
                .unwrap();
            db.witnessed()
                .record(
                    seq,
                    &[crate::witness::Change {
                        path: "src/db.rs".into(),
                        kind: crate::witness::ChangeKind::Modified,
                        hash: hash.into(),
                    }],
                    "cli",
                )
                .unwrap();
        }
        app.refresh(&db).unwrap();
        let out = screen(&app);

        assert!(out.contains("↳ src/db.rs"), "what moved is shown:\n{out}");
        assert!(out.contains("⚠"), "the contention is shown:\n{out}");
        assert!(out.contains("in a moving file"), "{out}");
    }

    #[test]
    fn the_swarm_screen_shows_both_agents_and_the_overlap_between_them() {
        let db = Db::open_in_memory().unwrap();
        let app = swarming(&db);
        let out = screen(&app);

        assert!(out.contains("Agents (2)"), "{out}");
        assert!(out.contains("2 overlapping"), "{out}");
        assert!(out.contains("codex"), "{out}");
        assert!(out.contains("claude-code"), "{out}");
        assert!(out.contains("src/**"), "{out}");
        // The overlap is found by intersecting patterns, not by matching text:
        // neither declaration mentions the other.
        assert!(out.contains("src/db.rs also in src/**"), "{out}");
    }

    #[test]
    fn the_swarm_screen_shows_what_could_be_dispatched_next() {
        let db = Db::open_in_memory().unwrap();
        let app = swarming(&db);
        let out = screen(&app);

        // Everything open is blocked, so there is nothing to hand out.
        assert!(out.contains("Ready to dispatch (0)"), "{out}");
        assert!(out.contains("nothing an agent could pick up"), "{out}");
        assert!(
            out.contains("1 more behind them, across 1 later wave"),
            "{out}"
        );
        assert!(out.contains("wave 2  #3"), "{out}");
    }

    #[test]
    fn an_idle_swarm_says_so_rather_than_showing_an_empty_box() {
        let db = Db::open_in_memory().unwrap();
        db.tasks()
            .create(PROJECT, "waiting work", "", 0, "cli")
            .unwrap();
        let mut app = app_with(&db);
        app.screen = Screen::Swarm;
        let out = screen(&app);

        assert!(
            out.contains("no agent is holding a task right now"),
            "{out}"
        );
        assert!(out.contains("Ready to dispatch (1)"), "{out}");
        assert!(out.contains("waiting work"), "{out}");
    }

    #[test]
    fn a_blocked_card_says_what_it_is_waiting_for() {
        let db = Db::open_in_memory().unwrap();
        let gate = db
            .tasks()
            .create(PROJECT, "the gate", "", 0, "cli")
            .unwrap()
            .seq;
        let waiting = db
            .tasks()
            .create(PROJECT, "behind the gate", "", 0, "cli")
            .unwrap()
            .seq;
        db.deps().add(waiting, gate, "cli").unwrap();

        let app = app_with(&db);
        let out = screen(&app);
        assert!(out.contains("waits #1"), "{out}");
        // And the status bar counts only the task that could actually go out.
        assert!(out.contains("1 ready"), "{out}");
    }

    #[test]
    fn a_question_card_says_it_awaits_an_answer_and_is_not_ready() {
        let db = Db::open_in_memory().unwrap();
        let seq = db
            .tasks()
            .create(PROJECT, "choose compatibility", "", 0, "cli")
            .unwrap()
            .seq;
        db.tasks()
            .claim(seq, "codex:1", Config::default().lease_ttl())
            .unwrap();
        db.tasks()
            .release_asking(
                seq,
                "codex:1",
                "implementation point isolated",
                "Preserve the legacy format?",
            )
            .unwrap();

        let out = screen(&app_with(&db));
        assert!(out.contains("awaits answer"), "{out}");
        assert!(out.contains("0 ready"), "{out}");
        // The queue will not summon anyone to a parked question on purpose,
        // so the only thing that can unstick it is a human noticing. The
        // status bar is where they are already looking.
        assert!(out.contains("1 awaiting you"), "{out}");
    }

    /// A recess changes what every count in the bar means — ready work
    /// nobody is being handed — so the bar wears it, reason and all.
    #[test]
    fn the_status_bar_wears_the_recess_while_one_stands() {
        let db = Db::open_in_memory().unwrap();
        db.tasks().create(PROJECT, "ready", "", 0, "cli").unwrap();
        db.recesses().call(PROJECT, "rebasing main", "cli").unwrap();

        let out = screen(&app_with(&db));
        assert!(out.contains("in recess — rebasing main"), "{out}");

        db.recesses().lift(PROJECT).unwrap();
        let out = screen(&app_with(&db));
        assert!(!out.contains("in recess"), "{out}");
    }

    /// A done card whose review has not concluded is provisionally done, and
    /// the card says so — its dependents may already be building on it.
    #[test]
    fn a_done_card_under_an_open_review_says_so() {
        let db = Db::open_in_memory().unwrap();
        let work = db
            .tasks()
            .create(PROJECT, "port the loader", "", 0, "cli")
            .unwrap()
            .seq;
        db.tasks().set_review(work, true, "cli").unwrap();
        db.scopes()
            .declare(
                work,
                &["src/loader.rs".to_string()],
                "cli",
                crate::repo::OnConflict::Report,
            )
            .unwrap();
        db.tasks()
            .claim(work, "codex:9f2c", Config::default().lease_ttl())
            .unwrap();
        db.tasks().complete(work, "codex:9f2c", "ported").unwrap();

        let out = screen(&app_with(&db));
        assert!(out.contains("under review #2"), "{out}");

        // The verdict swaps the hedge for the signature.
        db.tasks()
            .claim(2, "claude-code:af31", Config::default().lease_ttl())
            .unwrap();
        db.tasks()
            .complete_with(
                2,
                "claude-code:af31",
                "read it, it holds",
                Some(Verdict::Upheld),
            )
            .unwrap();
        let out = screen(&app_with(&db));
        assert!(!out.contains("under review #2"), "{out}");
        assert!(out.contains("upheld"), "{out}");
    }

    fn graphed(db: &Db) -> App {
        let schema = db
            .tasks()
            .create(PROJECT, "Design the schema", "", 0, "cli")
            .unwrap()
            .seq;
        let repos = db
            .tasks()
            .create(PROJECT, "Port the repos", "", 0, "cli")
            .unwrap()
            .seq;
        let notes = db
            .tasks()
            .create(PROJECT, "Write the notes", "", 0, "cli")
            .unwrap()
            .seq;
        db.deps().add(repos, schema, "cli").unwrap();
        db.deps().add(notes, repos, "cli").unwrap();
        db.tasks()
            .claim(schema, "codex:1", std::time::Duration::from_secs(900))
            .unwrap();
        db.tasks().complete(schema, "codex:1", "done").unwrap();
        let mut app = app_with(db);
        app.screen = Screen::Graph;
        app.refresh(db).unwrap();
        app
    }

    #[test]
    fn the_graph_screen_lays_the_waves_out_as_columns_after_the_ground() {
        let db = Db::open_in_memory().unwrap();
        let app = graphed(&db);
        let out = screen(&app);
        assert!(out.contains("done · the ground"), "{out}");
        assert!(out.contains("wave 1 · workable now"), "{out}");
        assert!(out.contains("wave 2 · after wave 1"), "{out}");
        assert!(out.contains("Design the schema"), "{out}");
        assert!(out.contains("feeds #2"), "{out}");
        assert!(out.contains("needs #2"), "{out}");
    }

    #[test]
    fn the_graph_screen_lights_up_what_the_selection_waits_for_and_feeds() {
        let db = Db::open_in_memory().unwrap();
        let mut app = graphed(&db);
        // Select "Port the repos", in the first wave.
        app.graph_column = 1;
        app.graph_row = 0;
        let out = screen(&app);
        assert!(out.contains("the selected task waits for this"), "{out}");
        assert!(out.contains("waits for the selected task"), "{out}");
    }

    #[test]
    fn an_empty_graph_says_so_instead_of_drawing_nothing() {
        let db = Db::open_in_memory().unwrap();
        let mut app = app_with(&db);
        app.screen = Screen::Graph;
        let out = screen(&app);
        assert!(out.contains("nothing filed yet"), "{out}");
    }

    #[test]
    fn the_graph_screen_slides_to_keep_the_selected_wave_on_a_narrow_terminal() {
        let db = Db::open_in_memory().unwrap();
        let mut app = graphed(&db);
        // Three columns at 26 cells each do not fit in 60; the selected
        // (last) column must still be drawn, with a hint that more sit left.
        app.graph_column = 2;
        let out = screen_at(&app, 60);
        assert!(out.contains("wave 2"), "{out}");
        assert!(out.contains("◀"), "{out}");
    }
}
