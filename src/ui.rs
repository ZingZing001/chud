use crate::chud::{self, Mood};
use crate::session::{Agent, Session, ShellView, Status};
use crate::theme::p as pal;
use crate::update::Update;
use crate::usage::{local_minute, now_secs, Plan, Window};
use crate::setup::{Check, StatusLine};
use crate::{AboutAct, App, Ask, Diff, DiffAct, Drag, Hit, Menu, Prompt, Row, Scope, Setup, Tool, SETUP_STEPS};
use ratatui::prelude::*;
use ratatui::symbols::Marker;
use ratatui::widgets::{
    Axis, Bar, BarChart, Block, Borders, Chart, Clear, Dataset, GraphType, List, ListItem, ListState, Paragraph, Wrap,
};
use std::time::Duration;
use tui_term::widget::{Cursor, PseudoTerminal};

/// Clickable regions from the last draw, topmost last.
pub type Hits = Vec<(Rect, Hit)>;

const CARD_W: u16 = 24;
const CARD_H: u16 = 10;

/// PTY size (rows, cols): the toolbar, the session's usage header and the status bar take a row
/// each, the sidebar `side` columns. Never below 4x20: chud.app can start us before its window
/// has a size, and vt100 panics when a line wraps on a 1-row screen (col_wrap underflows the row).
pub fn pane(w: u16, h: u16, side: u16) -> (u16, u16) {
    (h.saturating_sub(3).max(4), w.saturating_sub(side).max(20))
}

pub fn label(s: Status) -> &'static str {
    match s {
        Status::Idle => "idle",
        Status::Working => "working",
        Status::NeedsInput => "needs input",
        Status::Done => "done",
        Status::Exited => "exited",
    }
}

/// One mark per state, everywhere. Only a session waiting on you is in colour: it is the one
/// thing on screen that needs you to act.
fn badge(s: Status) -> Span<'static> {
    match s {
        Status::Idle => "○ ".fg(pal().dim),
        Status::Working => "● ".fg(pal().bar_fg),
        Status::NeedsInput => "◐ ".fg(pal().accent).bold(),
        Status::Done => "✓ ".fg(pal().dim),
        Status::Exited => "✕ ".fg(pal().dim),
    }
}

/// `text` cut to `w` cells, ending in … when it had to be cut.
fn fit(text: &str, w: usize) -> String {
    if Span::raw(text).width() <= w {
        return text.to_string();
    }
    let mut out = String::new();
    for c in text.chars() {
        if Span::raw(format!("{out}{c}…")).width() > w {
            break;
        }
        out.push(c);
    }
    if w == 0 { out } else { out + "…" }
}

/// A usage percentage, in the accent once it is nearly used up, with a ! when it all but is.
fn pct(used: f64) -> Span<'static> {
    let text = format!("{used:.0}%{}", if used >= 95.0 { "!" } else { "" });
    if used >= 80.0 { text.fg(pal().accent).bold() } else { text.into() }
}

/// Whether the agent has said how full its context is. A real conversation is never empty (its
/// system prompt alone is thousands of tokens), so nothing yet means not known yet, not 0%.
/// ponytail: no separate "reported" flag in Usage; add one if an agent ever reports a true zero
fn context_known(s: &Session) -> bool {
    s.usage.context > 0
}

/// Nerd Font icons only where the font is known to have them (chud.app bundles one, or you
/// say so with CHUD_ICONS=nerd); plain Unicode everywhere else, so no terminal shows boxes.
fn nerd_icons(term_program: Option<&str>, chud_icons: Option<&str>) -> bool {
    term_program == Some("chud-app") || chud_icons == Some("nerd")
}

// Nerd Font glyphs: nf-cod-claude, nf-cod-copilot, nf-dev-terminal.
fn icon(agent: &Agent) -> Span<'static> {
    static NERD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let nerd = *NERD.get_or_init(|| {
        let var = |k| std::env::var(k).ok();
        nerd_icons(var("TERM_PROGRAM").as_deref(), var("CHUD_ICONS").as_deref())
    });
    let pick = |glyph, fallback| if nerd { glyph } else { fallback };
    match agent {
        Agent::Claude => Span::styled(pick("\u{ec82} ", "✳ "), pal().claude),
        Agent::Copilot => Span::styled(pick("\u{ec1e} ", "◆ "), pal().copilot),
        Agent::Codex => Span::styled("◈ ", pal().codex), // no codex glyph in the icon fonts
        Agent::Profile(i) => Span::styled(format!("{} ", crate::agents::all()[*i].icon), crate::agents::all()[*i].color),
        Agent::Shell => pick("\u{e795} ", "❯ ").gray(),
        Agent::Other(_) => pick("\u{e795} ", "❯ ").dark_gray(),
    }
}

fn agent_color(agent: &Agent) -> Color {
    match agent {
        Agent::Claude => pal().claude,
        Agent::Copilot => pal().copilot,
        Agent::Codex => pal().codex,
        Agent::Profile(i) => crate::agents::all()[*i].color,
        _ => Color::Gray,
    }
}

/// Context and usage come from these agents' logs, which have known formats.
fn has_usage(s: &Session) -> bool {
    matches!(s.agent, Agent::Claude | Agent::Copilot | Agent::Codex)
}

fn elapsed(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

/// Time until a Unix timestamp: "14m05s", "2h14m", "15d 3h".
fn until(at: u64) -> String {
    match at.saturating_sub(now_secs()) {
        0 => "now".into(),
        s @ 1..86_400 => elapsed(Duration::from_secs(s)),
        s => format!("{}d {}h", s / 86_400, s % 86_400 / 3600),
    }
}

fn tokens(n: u64) -> String {
    match n {
        0 => "—".into(), // nothing reported yet
        1..1000 => n.to_string(),
        1000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.2}M", n as f64 / 1e6),
    }
}

fn mood(s: &Session) -> Mood {
    match s.status() {
        // being petted beats anything the agent is up to: you asked it, and it is brief
        _ if s.petted() => Mood::Petted,
        // then compacting: it is what the agent is doing, whatever else is true
        _ if s.compacting() => Mood::Running,
        Status::Working => Mood::Munching,
        Status::NeedsInput => Mood::Waiting,
        Status::Exited => Mood::Sleepy,
        _ => Mood::Happy,
    }
}

/// How full the session's context is, 0..1.
fn fullness(s: &Session) -> f64 {
    s.usage.context as f64 / s.usage.limit().max(1) as f64
}

fn chud_art(s: &Session) -> Vec<Line<'static>> {
    chud::art(&chud::sprite(chud::fatness(s.worked()), mood(s), now_secs()))
}

/// Block glyphs (▀ ▄ █) only where the font is known to draw them inside their cell: chud.app
/// bundles one, or you say so with CHUD_MASCOT=blocks. Everywhere else the chud and the bars
/// are painted with coloured spaces, which no font can get wrong.
pub fn block_glyphs(term_program: Option<&str>, chud_mascot: Option<&str>) -> bool {
    match chud_mascot {
        Some("blocks") => true,
        Some("safe") => false,
        _ => term_program == Some("chud-app"),
    }
}

/// Draws everything and returns the clickable regions.
pub fn draw(f: &mut Frame, app: &App) -> Hits {
    let mut hits = Hits::new();
    let [top, body, bar] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(1), Constraint::Length(1)]).areas(f.area());
    let [side, main] = Layout::horizontal([Constraint::Length(app.side), Constraint::Min(1)]).areas(body);
    toolbar(f, app, top, &mut hits);
    sidebar(f, app, side, &mut hits);
    if app.dash {
        dashboard(f, app, main, &mut hits);
    } else if !app.sessions.is_empty() {
        panes(f, app, main, &mut hits);
    } else {
        f.render_widget(Paragraph::new(" No sessions yet. Click + New, or press Ctrl-a n.").fg(pal().dim), main);
    }
    status_bar(f, app, bar);
    if let Some(m) = &app.menu {
        menu(f, m, &mut hits);
    }
    if app.help {
        help(f);
        hits.push((f.area(), Hit::Backdrop));
    }
    if let Some(built) = &app.about {
        hits.push((f.area(), Hit::Backdrop));
        about(f, app, built, &mut hits);
    }
    if let Some(p) = &app.prompt {
        prompt(f, p, &mut hits);
    }
    if let Some(s) = &app.setup {
        setup(f, s, &mut hits);
    }
    hits
}

/// The walkthrough: one centred box per step, options to arrow through or click, and Back /
/// Next buttons. Everything behind it stays visible but out of reach.
fn setup(f: &mut Frame, s: &Setup, hits: &mut Hits) {
    let a = f.area();
    hits.push((a, Hit::Backdrop));
    let (w, h) = (76.min(a.width.saturating_sub(4)), 22.min(a.height.saturating_sub(2)));
    let r = Rect::new(a.x + (a.width - w) / 2, a.y + (a.height - h) / 2, w, h);
    f.render_widget(Clear, r);
    let titles = ["Welcome", "Theme", "Your chud", "Context and usage", "Seeing Claude work", "Your agents", "All set"];
    let block = Block::bordered()
        .border_style(pal().accent)
        .title(Line::from(format!(" chud setup · {} ", titles[s.step])).bold())
        .title_bottom(Line::from(format!(" {} of {} ", s.step + 1, SETUP_STEPS)).right_aligned().fg(pal().dim));
    let inner = block.inner(r);
    f.render_widget(block, r);
    let inner = Rect::new(inner.x + 1, inner.y, inner.width.saturating_sub(2), inner.height);

    let choices = s.choices();
    let [body, list, _, buttons] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(choices.len() as u16),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(inner);

    let dim = |t: String| Line::from(t.fg(pal().dim));
    let ok = |t: &str| Line::from(vec!["✓ ".green().bold(), t.to_string().into()]);
    let check = |c: &Check| match c {
        Check::Running => dim("… checking".into()),
        Check::Ok(t) => ok(t),
        Check::Missing(t) => Line::from(vec!["✗ ".yellow().bold(), t.clone().into()]),
    };
    let mut lines: Vec<Line> = vec![Line::default()];
    match s.step {
        0 => lines.extend([
            Line::from("chud runs your coding agents side by side and tells you which one needs you."),
            Line::default(),
            Line::from("This takes about thirty seconds: how chud looks, and the Claude Code settings behind its context bars and usage limits."),
            Line::default(),
            Line::from("Nothing outside chud changes unless you pick it here. Run this again any time with chud --setup."),
            Line::default(),
            dim("Enter to start · Esc to skip".into()),
        ]),
        1 => lines.extend([Line::from("How should chud look?"), Line::default(), dim("Moving through the options previews them.".into())]),
        2 => {
            lines.push(Line::from("Which chud looks right to you?"));
            lines.push(Line::default());
            let px = chud::sprite(2, Mood::Happy, 0);
            let (smooth, chunky) = (chud::lines(&px), chud::lines_safe(&px));
            let gap = || Span::raw("      ");
            for (a, b) in smooth.into_iter().zip(chunky) {
                let mut spans = vec![Span::raw("   ")];
                spans.extend(a.spans);
                spans.push(gap());
                spans.extend(b.spans);
                lines.push(Line::from(spans));
            }
            lines.push(Line::from(format!("   {:^14}      {:^14}", "A", "B")).bold());
            lines.push(Line::default());
            lines.push(dim("If A looks like several chuds piled on each other, your font draws block characters too wide: pick B.".into()));
        }
        3 => {
            lines.push(Line::from("Claude Code reports each session's context size and your plan's limits through its status line. chud reads them from there."));
            lines.push(Line::default());
            lines.push(match (&s.status_result, &s.status_line) {
                (Some(Ok(t)), _) => ok(t),
                (Some(Err(t)), _) => Line::from(vec!["• ".yellow().bold(), t.clone().into()]),
                (None, StatusLine::Ours) => ok("Already on: Claude Code reports to chud."),
                (None, StatusLine::Absent) => Line::from("It isn't on yet. Turning it on adds one entry to ~/.claude/settings.json and keeps everything else."),
                (None, StatusLine::Foreign(cmd)) => Line::from(format!("Your status line runs `{cmd}`. chud can take its place, or you can keep yours.")),
            });
        }
        4 => {
            lines.push(Line::from("chud knows when Claude is working, done or waiting on you through the claude-code-warp plugin."));
            lines.push(Line::default());
            lines.push(check(&s.warp));
            if matches!(s.warp, Check::Missing(_)) {
                lines.push(Line::default());
                lines.push(Line::from("To install it, run these in any terminal:"));
                lines.push(Line::from("  claude plugin marketplace add warpdotdev/claude-code-warp".fg(pal().accent)));
                lines.push(Line::from("  claude plugin install warp@claude-code-warp".fg(pal().accent)));
            }
        }
        5 => {
            lines.push(Line::from("Agents on this machine:"));
            lines.push(Line::default());
            let mut row = vec![Span::raw("  ")];
            for (name, found) in &s.agents {
                row.push(if *found { format!("✓ {name}   ").green() } else { format!("· {name}   ").fg(pal().dim) });
            }
            lines.push(Line::from(row));
            lines.push(Line::default());
            lines.push(check(&s.gh));
            lines.push(Line::default());
            lines.push(dim("Using another harness? Add it under \"agents\" in ~/.config/chud/config.json.".into()));
        }
        _ => {
            let status = match (&s.status_result, &s.status_line) {
                (Some(Ok(_)), _) | (None, StatusLine::Ours) => "on",
                _ => "off",
            };
            lines.extend([
                Line::from("You're set."),
                Line::default(),
                Line::from(format!("  Theme         {}", ["follows the system", "always dark", "always light"][s.theme])),
                Line::from(format!("  Chud          {}", ["smooth", "chunky"][s.mascot])),
                Line::from(format!("  Status line   {status}")),
                Line::default(),
                dim("Enter to finish. Change any of this later with chud --setup.".into()),
            ]);
        }
    }
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);

    for (i, text) in choices.iter().enumerate() {
        let row = Rect::new(list.x, list.y + i as u16, list.width, 1);
        let line = if i == s.choice {
            Line::from(vec!["▶ ".fg(pal().accent).bold(), text.clone().bold()])
        } else {
            Line::from(vec!["  ".into(), text.clone().into()])
        };
        f.render_widget(line, row);
        hits.push((row, Hit::SetupChoice(i)));
    }

    let applies = s.step == 3 && !choices.is_empty();
    let next = if s.step + 1 >= SETUP_STEPS { " Finish " } else if applies { " Apply › " } else { " Next › " };
    let next_w = next.chars().count() as u16;
    let next_r = Rect::new(buttons.right().saturating_sub(next_w), buttons.y, next_w, 1);
    f.render_widget(next.fg(pal().on_accent).bg(pal().accent).bold(), next_r);
    hits.push((next_r, Hit::SetupNext));
    if s.step > 0 {
        let back = " ‹ Back ";
        let back_w = back.chars().count() as u16;
        let back_r = Rect::new(next_r.x.saturating_sub(back_w + 2), buttons.y, back_w, 1);
        f.render_widget(back.fg(pal().bar_fg).bg(pal().button_bg), back_r);
        hits.push((back_r, Hit::SetupBack));
    }
}

/// Every pane in the layout — a header and a terminal each — and the dividers between them.
fn panes(f: &mut Frame, app: &App, main: Rect, hits: &mut Hits) {
    let split = app.layout.leaves().len() > 1;
    for (id, rect) in app.layout.rects(main) {
        let Some(i) = app.sessions.iter().position(|s| s.id == id) else { continue };
        let s = &app.sessions[i];
        let [head, term] = Layout::vertical([Constraint::Length(header_rows(s)), Constraint::Min(1)]).areas(rect);
        let repo = s.repo.as_ref().and_then(|r| app.repos.get(r));
        session_header(f, s, i, &app.plan, repo, head, split && i == app.sel, split, hits);
        if split {
            // one click to take this session off screen; it keeps running in the sidebar
            let close = Rect::new(head.right().saturating_sub(3), head.y, 3.min(head.width), 1);
            f.render_widget(Line::from(" ✕ ").fg(pal().dim).bg(pal().bar_bg), close);
            hits.push((close, Hit::ClosePane(i)));
        }
        // the session's review, in its own pane, under its own header
        if let Some(d) = app.diff.as_ref().filter(|d| d.session == s.id) {
            hits.push((term, Hit::ReviewPane(i)));
            diff(f, app, d, term, hits);
            continue;
        }
        let p = s.parser.lock();
        let screen = p.screen();
        // the cursor shows only where your typing goes
        let cursor = Cursor::default().visibility(i == app.sel && !screen.hide_cursor() && screen.scrollback() == 0);
        f.render_widget(PseudoTerminal::new(screen).cursor(cursor), term);
        let back = screen.scrollback();
        drop(p);
        if i == app.sel {
            picked(f, app, term, back);
        }
        hits.push((term, Hit::Pane(i)));
    }
    // a session being dragged in: outline where it would open
    if let (Some((p, zone)), Some(Drag { from: Hit::Session(i), .. })) = (app.drop, app.drag) {
        if let Some((_, rect)) = app.sessions.get(p).and_then(|t| app.layout.rects(main).into_iter().find(|(id, _)| *id == t.id)) {
            let name = app.sessions.get(i).map(|s| s.label()).unwrap_or_default();
            let block = Block::bordered().border_style(Style::new().fg(pal().accent).bold()).title(format!(" open {name} here "));
            f.render_widget(block, zone.area(rect));
        }
    }
    let dragging = |k: usize| matches!(app.drag, Some(Drag { from: Hit::Divider(d), .. }) if d == k);
    for (k, div) in app.layout.dividers(main).into_iter().enumerate() {
        let held = dragging(k);
        let colour = if held { pal().accent } else { pal().dim };
        let vertical = div.dir == crate::layout::Dir::Across;
        let lines: Vec<Line> = match div.dir {
            crate::layout::Dir::Across => (0..div.rect.height).map(|_| Line::from("│")).collect(),
            crate::layout::Dir::Down => vec![Line::from("─".repeat(div.rect.width as usize))],
        };
        f.render_widget(Paragraph::new(lines).fg(colour), div.rect);
        grip(f, div.rect, vertical, held);
        hits.push((div.rect, Hit::Divider(k)));
    }
}

/// The handle in the middle of a divider. A plain rule looks like decoration, so every edge you
/// can drag wears a short heavy segment — the same block as the line itself, so a font that
/// draws one draws the other — and lights up in the accent while you hold it.
fn grip(f: &mut Frame, rect: Rect, vertical: bool, held: bool) {
    const LEN: u16 = 3;
    let colour = if held { pal().accent } else { pal().bar_fg };
    if vertical {
        let n = LEN.min(rect.height);
        let at = Rect::new(rect.x, rect.y + (rect.height - n) / 2, 1, n);
        let lines: Vec<Line> = (0..n).map(|_| Line::from("┃")).collect();
        f.render_widget(Paragraph::new(lines).fg(colour), at);
    } else {
        let n = LEN.min(rect.width);
        let at = Rect::new(rect.x + (rect.width - n) / 2, rect.y, n, 1);
        f.render_widget(Span::from("━".repeat(n as usize)).fg(colour), at);
    }
}

/// One line above the terminal: what's running in it and, for an agent, your plan's usage:
/// Claude's rolling 5-hour limit (plus the week), Copilot's monthly premium requests. It follows
/// whichever agent is in front, including one started by hand in a shell. (Context fullness
/// lives in the sidebar.)
/// How many rows a session's header takes. An agent gets a second one for its context and its
/// chud; a shell has neither, so it keeps the single line and the terminal keeps the row.
pub fn header_rows(s: &Session) -> u16 {
    if has_usage(s) { 2 } else { 1 }
}

#[allow(clippy::too_many_arguments)]
fn session_header(f: &mut Frame, s: &Session, i: usize, plan: &Plan, repo: Option<&crate::git::Repo>, area: Rect, focused: bool, split: bool, hits: &mut Hits) {
    // in a split, a bar in the accent colour marks the pane your typing goes to
    let lead = || if focused { "▌".fg(pal().accent) } else { Span::raw(" ") };
    let mut spans = vec![lead(), icon(&s.agent)];
    match &s.agent {
        Agent::Claude | Agent::Copilot | Agent::Codex => {
            let name = match s.agent {
                Agent::Claude => "claude",
                Agent::Copilot => "copilot",
                _ => "codex",
            };
            let model = if s.usage.model.is_empty() { String::new() } else { format!(" · {}", s.usage.model) };
            spans.push(format!("{name}{model}   ").bold());
            let bar = |w: Window| chud::bar(w.used / 100.0, (area.width / 5).clamp(10, 30) as usize);
            // past its reset a window starts empty again, until the agent reports the new one
            let fresh = |w: Window| if w.resets_at > 0 && now_secs() >= w.resets_at { Window { used: 0.0, ..w } } else { w };
            // Claude's windows come from its status line, for the whole plan; Codex writes its own
            // into every session's log; Copilot has a monthly request quota instead
            let windows = match s.agent {
                Agent::Claude => plan.five_hour.map(|h| (h, plan.seven_day)),
                Agent::Codex => s.usage.limits.map(|(h, w)| (fresh(h), w.map(fresh))),
                _ => None,
            };
            match (&s.agent, windows, plan.copilot) {
                (Agent::Copilot, _, Some((q, total))) => {
                    spans.push(Span::raw("premium requests "));
                    spans.extend(bar(q));
                    spans.extend([" ".into(), pct(q.used), format!(" of {total}").into()]);
                    spans.push(format!("  resets in {}", until(q.resets_at)).fg(pal().dim));
                }
                (Agent::Copilot, _, None) => spans.push("premium requests —  asking GitHub".fg(pal().dim)),
                (_, Some((h, week)), _) => {
                    spans.push(Span::raw("5h "));
                    spans.extend(bar(h));
                    spans.extend([" ".into(), pct(h.used)]);
                    spans.push(format!("  resets in {}", until(h.resets_at)).fg(pal().dim));
                    if let Some(w) = week {
                        spans.extend([" · week ".fg(pal().dim), pct(w.used)]);
                    }
                }
                (Agent::Codex, None, _) => spans.push("5h —  after Codex's first reply".fg(pal().dim)),
                _ => spans.push("5h —  after Claude's next reply".fg(pal().dim)),
            }
        }
        // a shell that reports to chud: where it is and how its commands went, in place of a prompt
        Agent::Shell | Agent::Other(_) if let Some(sh) = s.shell() => {
            let used: usize = spans.iter().map(Span::width).sum();
            spans.extend(shell_line(s, &sh, repo, (area.width as usize).saturating_sub(used + 1)));
        }
        Agent::Profile(_) | Agent::Shell | Agent::Other(_) => {
            let program = match &s.agent {
                Agent::Profile(i) => crate::agents::all()[*i].name.clone(),
                Agent::Other(name) => name.clone(),
                _ => s.argv[0].rsplit('/').next().unwrap_or("shell").to_string(),
            };
            spans.push(format!("{program} · {}", s.here().display()).fg(pal().dim));
        }
    }
    // the chud sits at the right of both rows; the words stop short of it rather than under it
    let used = fullness(s);
    let art = chud::small((used * 5.0) as usize, mood(s), now_secs());
    let (w, gap) = (art[0].width() as u16, if split { 4 } else { 1 }); // clear of the ✕ button
    let pet = area.width > w + gap + 44 && area.height > 1;
    let words = |r: Rect| if pet { Rect { width: r.width - w - gap, ..r } } else { r };
    let [top, second] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
    f.render_widget(Block::new().bg(pal().bar_bg), area);
    if area.height <= 1 {
        turn_chip(s, i, &mut spans, words(top), hits); // a one-row header: it goes on that row
    }
    f.render_widget(Line::from(spans).fg(pal().bar_fg).bg(pal().bar_bg), words(top));
    if second.height == 0 {
        return; // a shell: one line, and the terminal keeps the row
    }
    // Row two: how full the context is, and the session's own chud — the dashboard's creature
    // at header size, as fat as the context it has eaten, running while the agent compacts.
    let mut below = vec![lead(), Span::raw("  "), "context ".fg(pal().dim)];
    if s.agent == Agent::Codex && s.usage.window == 0 {
        // codex names its window only once a turn starts; any number before that is a guess
        below.push("—  after Codex's first reply".fg(pal().dim));
    } else if !context_known(s) {
        below.push("—  after the first reply".fg(pal().dim));
    } else {
        below.extend(chud::bar(used, (area.width / 6).clamp(8, 20) as usize));
        below.extend([" ".into(), pct(used * 100.0)]);
        below.push(format!("  {} of {}", tokens(s.usage.context), tokens(s.usage.limit())).fg(pal().dim));
    }
    if s.compacting() {
        below.push("  compacting…".fg(pal().accent));
    }
    turn_chip(s, i, &mut below, words(second), hits);
    f.render_widget(Line::from(below).fg(pal().bar_fg).bg(pal().bar_bg), words(second));
    if pet {
        let at = Rect::new(area.right() - w - gap, area.y, w, 2.min(area.height));
        f.render_widget(Paragraph::new(art), at);
        hits.push((at, Hit::Pet(i))); // it likes being clicked
    }
}

fn toolbar(f: &mut Frame, app: &App, area: Rect, hits: &mut Hits) {
    let mut spans = vec![" chud ".fg(pal().on_accent).bg(pal().accent).bold(), " ".into()];
    let mut x = area.x + 7;
    let buttons = [
        (" + New ▾ ", Tool::New, false),
        (" ▦ Dashboard ", Tool::Dash, app.dash),
        (" ± Diff ", Tool::Diff, app.diff.is_some()),
        (" ? Help ", Tool::Help, app.help),
        (" About ", Tool::About, app.about.is_some()),
    ];
    for (text, tool, on) in buttons {
        let w = text.chars().count() as u16;
        hits.push((Rect::new(x, area.y, w, 1), Hit::Tool(tool)));
        spans.push(if on { text.fg(pal().on_accent).bg(pal().accent) } else { text.fg(pal().bar_fg).bg(pal().button_bg) });
        spans.push(" ".into());
        x += w + 1;
    }
    let count = |st| app.sessions.iter().filter(|s| s.status() == st).count();
    let waiting = count(Status::NeedsInput);
    let right = Line::from(vec![
        format!("● {} working  ", count(Status::Working)).fg(pal().dim),
        match waiting {
            0 => "no one needs you ".fg(pal().dim),
            n => format!("◐ {n} need{} you ", if n == 1 { "s" } else { "" }).fg(pal().accent).bold(),
        },
    ]);
    f.render_widget(Line::from(spans).fg(pal().bar_fg).bg(pal().bar_bg), area);
    f.render_widget(right.right_aligned(), area);
}

fn sidebar(f: &mut Frame, app: &App, area: Rect, hits: &mut Hits) {
    let rows = app.rows(false);
    let headers = app.groups.len() > 1;
    let dragging = matches!(app.drag, Some(Drag { from: Hit::Session(_), moved: true, .. }));
    let edge = matches!(app.drag, Some(Drag { from: Hit::Edge, .. }));
    let (mut num, mut selected) = (0, None);
    let items: Vec<ListItem> = rows
        .iter()
        .enumerate()
        .map(|(ri, &row)| {
            let (item, target) = match row {
                Row::Group(gi) => (group_header(app, gi), Hit::Group(gi)),
                Row::Session(i) => {
                    num += 1;
                    if i == app.sel {
                        selected = Some(ri);
                    }
                    let s = &app.sessions[i];
                    let repo = s.repo.as_ref().and_then(|r| app.repos.get(r));
                    (session_item(s, num, headers, area.width.saturating_sub(1), repo), Hit::Session(i))
                }
            };
            // a base style, not List's highlight_style: that paints over the chud's pixel colours
            match row {
                _ if dragging && app.hover == Some(target) => item.style(Style::new().fg(pal().bar_fg).bg(pal().drop_bg)),
                Row::Session(i) if i == app.sel => item.style(Style::new().fg(pal().bar_fg).bg(pal().selected_bg)),
                _ => item,
            }
        })
        .collect();
    let mut state = ListState::default().with_selected(selected);
    let border = Block::new().borders(Borders::RIGHT).border_style(Style::new().fg(if edge { pal().accent } else { pal().dim }));
    // a search that matches nothing would otherwise leave the sidebar blank, looking broken
    let items = match items.is_empty() && app.finding().is_some_and(|q| !q.is_empty()) {
        true => vec![ListItem::new(Line::from(" no session matches").fg(pal().dim))],
        false => items,
    };
    let list = List::new(items).block(border);
    f.render_stateful_widget(list, area, &mut state);

    // click regions follow the list's scroll offset
    let right = area.right().saturating_sub(1);
    grip(f, Rect::new(right, area.y, 1, area.height), true, edge);
    let mut y = area.y;
    for &row in rows.iter().skip(state.offset()) {
        if y >= area.bottom() {
            break;
        }
        let h = if matches!(row, Row::Group(_)) { 1 } else { 2 };
        let rect = Rect::new(area.x, y, area.width.saturating_sub(1), h.min(area.bottom() - y));
        let (item, menu) = match row {
            Row::Group(gi) => (Hit::Group(gi), Hit::GroupMenu(gi)),
            Row::Session(i) => (Hit::Session(i), Hit::SessionMenu(i)),
        };
        hits.push((rect, item));
        let dots = Rect::new(right.saturating_sub(2), y, 2, 1);
        f.render_widget(Span::from("…").fg(pal().dim), dots);
        hits.push((dots, menu));
        y += h;
    }
    if y < area.bottom() {
        hits.push((Rect::new(area.x, y, area.width.saturating_sub(1), area.bottom() - y), Hit::SidebarEmpty));
    }
    hits.push((Rect::new(right, area.y, 1, area.height), Hit::Edge));
}

fn group_header(app: &App, gi: usize) -> ListItem<'static> {
    let g = &app.groups[gi];
    let members: Vec<&Session> = app.sessions.iter().filter(|s| s.group == g.id).collect();
    let waiting = members.iter().filter(|s| s.status() == Status::NeedsInput).count();
    let unread = members.iter().filter(|s| s.unread).count();
    let arrow = if g.collapsed { "▸" } else { "▾" };
    let mut line = vec![format!("{arrow} {} ({})", g.name, members.len()).cyan().bold()];
    if waiting > 0 {
        line.push(format!(" ◐{waiting}").fg(pal().accent).bold());
    }
    if g.collapsed && unread > 0 {
        line.push(format!(" •{unread}").fg(pal().bar_fg));
    }
    ListItem::new(Line::from(line))
}

/// Two lines, `width` cells wide: the agent's icon, its state and the name (clear of the … menu
/// in the last two cells), then what it is doing, with how full its context is at the right.
/// A shell's header, Powerlevel10k's information without its prompt: the folder, the
/// repository's branch and changes, the environment, and at the right edge how the last command
/// went or how long this one has run. Worked out by chud, off the shell's time. Quiet, with
/// colour only for a failure (impeccable, Operate: state colours, nothing decorative).
fn shell_line(s: &Session, sh: &ShellView, repo: Option<&crate::git::Repo>, width: usize) -> Vec<Span<'static>> {
    let mut left = vec![crate::shell::short_path(&s.here(), &crate::config::home()).fg(pal().bar_fg).bold()];
    if let Some(r) = repo {
        left.extend(["  ".into(), r.branch.clone().fg(pal().bar_fg)]);
        // the marks people know from Powerlevel10k: ahead, behind, staged, changed, untracked
        for (n, mark) in [(r.ahead, "⇡"), (r.behind, "⇣"), (r.staged, "+"), (r.changed, "!"), (r.untracked, "?")] {
            if n > 0 {
                left.push(format!(" {mark}{n}").fg(pal().dim));
            }
        }
        if r.conflicted > 0 {
            left.push(format!(" ~{} in conflict", r.conflicted).fg(pal().error));
        }
    }
    for (kind, name) in [("py", &sh.venv), ("conda", &sh.conda)] {
        if !name.is_empty() {
            left.push(format!("  {kind} {name}").fg(pal().dim));
        }
    }
    let right: Vec<Span<'static>> = match (sh.running, sh.last) {
        // a command under a second is not worth a flicker
        (Some(t), _) if t.elapsed() >= Duration::from_secs(1) => vec![format!("● running {}", crate::shell::took(t.elapsed())).fg(pal().bar_fg)],
        (_, Some(run)) if run.failed() => vec![
            format!("✕ exit {}", run.exit.unwrap_or_default()).fg(pal().error),
            format!(" · {}", crate::shell::took(run.took)).fg(pal().dim),
        ],
        (_, Some(run)) if run.took >= Duration::from_secs(1) => vec![format!("✓ {}", crate::shell::took(run.took)).fg(pal().dim)],
        _ => vec![],
    };
    let (l, r) = (left.iter().map(Span::width).sum::<usize>(), right.iter().map(Span::width).sum::<usize>());
    if l + r + 2 <= width {
        left.push(" ".repeat(width - l - r).into());
        left.extend(right);
    } else if !right.is_empty() {
        left.extend([Span::raw("  ")].into_iter().chain(right)); // narrow: it follows, and may be cut
    }
    left
}

/// What a shell's row in the sidebar says under its name: the branch, and what is going on.
fn shell_detail(sh: &ShellView, repo: Option<&crate::git::Repo>) -> String {
    let state = match (sh.running, sh.last) {
        (Some(_), _) => "running".to_string(),
        (_, Some(run)) if run.failed() => format!("✕ exit {}", run.exit.unwrap_or_default()),
        _ => String::new(),
    };
    [repo.map(|r| r.branch.clone()).unwrap_or_default(), state].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" · ")
}

fn session_item(s: &Session, num: usize, headers: bool, width: u16, repo: Option<&crate::git::Repo>) -> ListItem<'static> {
    let st = s.status();
    let pad = if headers { " " } else { "" };
    let mut first = vec![Span::raw(pad), icon(&s.agent), badge(st)];
    let used: usize = first.iter().map(Span::width).sum::<usize>() + if s.unread { 2 } else { 0 };
    let name = fit(&format!("{num} {}", s.label()), (width as usize).saturating_sub(used + 2));
    first.push(if s.unread { name.bold() } else { name.into() });
    if s.unread {
        first.push(" •".fg(pal().bar_fg).bold());
    }
    let shell = s.shell().filter(|_| matches!(s.agent, Agent::Shell | Agent::Other(_)));
    let detail = match (st, s.exit, shell) {
        (Status::Exited, Some(code), _) => format!("exited {code}"),
        (_, _, Some(sh)) => Some(shell_detail(&sh, repo)).filter(|d| !d.is_empty()).unwrap_or_else(|| label(st).into()),
        _ => Some(s.detail()).filter(|d| !d.is_empty()).unwrap_or_else(|| label(st).into()),
    };
    // what the last turn changed, quietly: the header carries the button
    let detail = match s.last_turn().filter(|t| t.stat.files > 0) {
        Some(t) => format!("{detail} · +{} −{}", t.stat.added, t.stat.removed),
        None => detail,
    };
    let detail = match s.working_since {
        Some(t) => format!("{} · {detail}", elapsed(t.elapsed())),
        None => detail,
    };
    let detail = if has_usage(s) { detail } else { format!("{} · {detail}", s.folder()) };
    let indent = format!("{pad}    ");
    let full = match (has_usage(s), context_known(s)) {
        (false, _) => None,
        (true, false) => Some("—".fg(pal().dim)),
        (true, true) => Some(match pct(fullness(s) * 100.0) {
            p if p.style.fg.is_some() => p,
            p => p.fg(pal().dim),
        }),
    };
    let right = full.as_ref().map_or(0, |p| p.width() + 1); // and a space before it
    let detail = fit(&detail, (width as usize).saturating_sub(indent.len() + right));
    let used = indent.len() + Span::raw(detail.as_str()).width();
    let mut second = vec![Span::raw(indent), detail.fg(pal().dim)];
    if let Some(p) = full {
        let gap = (width as usize).saturating_sub(used + p.width());
        second.extend([Span::raw(" ".repeat(gap)), p]);
    }
    ListItem::new(vec![Line::from(first), Line::from(second)])
}

/// How many rows of cards `sessions` cards make in `area`.
pub fn card_rows(sessions: usize, area: Rect) -> u16 {
    let per_row = (area.width / CARD_W).max(1) as usize;
    sessions.div_ceil(per_row) as u16
}

/// The summary page: totals, a tokens-over-time chart, who ate the most, and a card per chud.
fn dashboard(f: &mut Frame, app: &App, area: Rect, hits: &mut Hits) {
    let order: Vec<usize> =
        app.rows(true).into_iter().filter_map(|r| if let Row::Session(i) = r { Some(i) } else { None }).collect();
    let [head, tiles, charts, heat, cards] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(3),
        Constraint::Length(12),
        Constraint::Length(11),
        Constraint::Min(0),
    ])
    .areas(area);

    let munched: Duration = app.sessions.iter().map(|s| s.worked()).sum();
    let intro = format!("  {} sessions · {} of munching · numbers come from each agent's own log", order.len(), elapsed(munched));
    f.render_widget(Line::from(vec![" Summary ".fg(pal().on_accent).bg(pal().accent).bold(), intro.fg(pal().dim)]), head);

    let count = |st| app.sessions.iter().filter(|s| s.status() == st).count();
    let (eaten, produced, credits) = app.sessions.iter().fold((0, 0, 0.0), |(e, p, c), s| {
        (e + s.usage.input + s.usage.output, p + s.usage.output, c + s.usage.credits)
    });
    let waiting = count(Status::NeedsInput);
    let tile_data = [
        (count(Status::Working).to_string(), "working", pal().bar_fg),
        (waiting.to_string(), "need you", if waiting > 0 { pal().accent } else { pal().dim }),
        (count(Status::Done).to_string(), "done", pal().bar_fg),
        (tokens(eaten), "tokens eaten", pal().bar_fg),
        (tokens(produced), "produced", pal().bar_fg),
        (if credits > 0.0 { format!("{credits:.1}") } else { "—".into() }, "credits", pal().copilot),
    ];
    let boxes: [Rect; 6] = Layout::horizontal([Constraint::Fill(1); 6]).spacing(1).areas(tiles);
    for ((value, what, color), r) in tile_data.into_iter().zip(boxes) {
        let color = if value == "0" || value == "—" { pal().dim } else { color };
        let text = Line::from(vec![value.fg(color).bold(), format!(" {what}").fg(pal().dim)]);
        f.render_widget(Paragraph::new(text).centered().block(Block::bordered().border_style(pal().dim)), r);
    }

    let [line_area, bar_area] =
        Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)]).spacing(1).areas(charts);
    // output tokens in 2-minute buckets over the last two hours, per agent kind
    let now = now_secs() / 60;
    let start = now.saturating_sub(119);
    let mut buckets = [[0u64; 60]; 3];
    for s in &app.sessions {
        let kind = s.usage.kind() as usize; // claude, copilot, codex
        for (&minute, &t) in s.usage.timeline.range(start..=now) {
            buckets[kind][((minute - start) / 2) as usize] += t;
        }
    }
    let peak = buckets.iter().flatten().copied().max().unwrap_or(0).max(1);
    let points: Vec<Vec<(f64, f64)>> =
        buckets.iter().map(|b| b.iter().enumerate().map(|(i, &t)| (i as f64, t as f64)).collect()).collect();
    let line = |name, data, color| {
        Dataset::default().name(name).marker(Marker::Braille).graph_type(GraphType::Line).style(color).data(data)
    };
    // an agent that produced nothing gets no line: a flat one along the bottom reads as data
    let series = [("claude", pal().claude), ("copilot", pal().copilot), ("codex", pal().codex)];
    let lines = series.into_iter().enumerate().filter(|(k, _)| buckets[*k].iter().any(|&t| t > 0));
    let chart = Chart::new(lines.map(|(k, (name, color))| line(name, &points[k], color)).collect())
        .block(Block::bordered().title(" tokens produced · last 2 hours ").border_style(pal().dim))
        .x_axis(Axis::default().bounds([0.0, 59.0]).labels(["-2h", "-1h", "now"]).style(pal().dim))
        .y_axis(Axis::default().bounds([0.0, peak as f64]).labels(["0".into(), tokens(peak / 2), tokens(peak)]).style(pal().dim));
    f.render_widget(chart, line_area);

    let mut eaters: Vec<(String, u64, Color)> = order
        .iter()
        .map(|&i| &app.sessions[i])
        .filter(|s| s.usage.output > 0)
        .map(|s| (s.label().chars().take(14).collect(), s.usage.output, agent_color(&s.agent)))
        .collect();
    eaters.sort_by(|a, b| b.1.cmp(&a.1));
    let bars: Vec<Bar> = eaters
        .into_iter()
        .take(bar_area.height.saturating_sub(2) as usize)
        .map(|(name, v, c)| {
            Bar::with_label(name, v).text_value(tokens(v)).style(c).value_style(Style::new().fg(Color::Black).bg(c))
        })
        .collect();
    let block = Block::bordered().title(" who ate the most ").border_style(pal().dim);
    f.render_widget(BarChart::horizontal(bars).bar_width(1).bar_gap(0).block(block), bar_area);

    activity(f, app, heat);

    hits.push((cards, Hit::Cards));
    let per_row = (cards.width / CARD_W).max(1);
    // whoever is waiting on you comes first, so it can never be scrolled out of sight; the rest
    // keep the sidebar's order (the sort is stable)
    let mut shown = order.clone();
    shown.sort_by_key(|&i| app.sessions[i].status() != Status::NeedsInput);
    for (k, &i) in shown.iter().skip(app.dash_scroll as usize * per_row as usize).enumerate() {
        let (col, row) = (k as u16 % per_row, k as u16 / per_row);
        if (row + 1) * CARD_H > cards.height {
            break;
        }
        let r = Rect::new(cards.x + col * CARD_W, cards.y + row * CARD_H, CARD_W, CARD_H);
        card(f, &app.sessions[i], i == app.sel, r);
        hits.push((r, Hit::Card(i)));
    }
}

/// Lights up the cells a drag covered, the way any terminal shows a selection: from the first
/// cell to the last in reading order, not as a rectangle. The selection belongs to the text, so
/// it scrolls with it.
fn picked(f: &mut Frame, app: &App, term: Rect, back: usize) {
    let buf = f.buffer_mut();
    for row in 0..term.height {
        let Some((from, to)) = app.lit(row, term.height, term.width, back) else { continue };
        for col in from..=to.min(term.width.saturating_sub(1)) {
            buf[(term.x + col, term.y + row)].set_style(Style::new().add_modifier(Modifier::REVERSED));
        }
    }
}

/// A week of work at a glance: one row per day, one tile per hour, each tile shaded by how
/// many tokens the agents produced in that hour. Empty hours stay dark.
fn activity(f: &mut Frame, app: &App, area: Rect) {
    let block = Block::bordered().title(" activity · tokens produced per hour ").border_style(pal().dim);
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height < 2 {
        return;
    }
    let days = (inner.height - 1).min(7) as u64;
    let today = local_minute(now_secs() / 60) / 1440;
    let first = today + 1 - days;
    let mut grid = vec![[0u64; 24]; days as usize];
    for s in &app.sessions {
        for (&minute, &produced) in &s.usage.timeline {
            let local = local_minute(minute);
            if (first..=today).contains(&(local / 1440)) {
                grid[(local / 1440 - first) as usize][(local % 1440 / 60) as usize] += produced;
            }
        }
    }
    let peak = grid.iter().flatten().copied().max().unwrap_or(0).max(1);
    // four steps, like a contribution graph: the lightest still reads against the empties
    let tone = |step: u8| {
        let (lo, hi) = (pal().heat_low, pal().heat_high);
        let f = |from: u8, to: u8| (from as i16 + (to as i16 - from as i16) * step as i16 / 4) as u8;
        Color::Rgb(f(lo.0, hi.0), f(lo.1, hi.1), f(lo.2, hi.2))
    };
    let shade = |t: u64| match t {
        0 => pal().heat_empty,
        t => tone((t * 4).div_ceil(peak).clamp(1, 4) as u8),
    };
    let mut lines: Vec<Line> = grid
        .iter()
        .enumerate()
        .map(|(row, hours)| {
            let day = first + row as u64;
            let name = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][((day + 4) % 7) as usize];
            let mut spans = vec![format!("{name} ").fg(pal().dim)];
            spans.extend(hours.iter().map(|&t| Span::styled("██", Style::new().fg(shade(t)))));
            spans.push(format!(" {}", tokens(hours.iter().sum())).fg(pal().dim));
            Line::from(spans)
        })
        .collect();
    let mut axis = vec![Span::raw("    ")];
    axis.extend((0..24).step_by(6).map(|h| format!("{h:02}          ").fg(pal().dim)));
    axis.push(" less ".fg(pal().dim));
    axis.extend((1..=4).map(|step| Span::styled("█", Style::new().fg(tone(step)))));
    axis.push(" more".fg(pal().dim));
    lines.push(Line::from(axis));
    f.render_widget(Paragraph::new(lines), inner);
}

fn card(f: &mut Frame, s: &Session, selected: bool, r: Rect) {
    let st = s.status();
    let title = Line::from(vec![" ".into(), icon(&s.agent), badge(st)]);
    let block = Block::bordered().title(title).border_style(if selected { pal().accent } else { pal().dim });
    let inner = block.inner(r);
    f.render_widget(block, r);
    let mut lines: Vec<Line> = chud_art(s).into_iter().map(Line::centered).collect();
    let name: String = s.label().chars().take(inner.width as usize).collect();
    lines.push(Line::from(name.bold()).centered());
    if has_usage(s) && context_known(s) {
        let p = fullness(s);
        let mut bar = chud::bar(p, inner.width.saturating_sub(6) as usize);
        bar.extend([" ".into(), pct(p * 100.0)]);
        lines.push(Line::from(bar).centered());
    } else if has_usage(s) {
        lines.push(Line::from("context —".fg(pal().dim)).centered());
    } else {
        lines.push(Line::from(s.folder().fg(pal().dim)).centered());
    }
    let stats = match s.working_since {
        Some(t) => format!("munching {}", elapsed(t.elapsed())),
        None => format!("{} · ate {}", label(st), elapsed(s.worked())),
    };
    lines.push(Line::from(stats.fg(pal().dim)).centered());
    f.render_widget(Paragraph::new(lines), inner);
}

/// "+42 −7 · 3 files": what a turn changed, as the header, sidebar and notification say it.
pub fn stat_text(st: crate::git::Stat) -> String {
    format!("+{} −{} · {} file{}", st.added, st.removed, st.files, if st.files == 1 { "" } else { "s" })
}

/// The last turn's "+42 −7 · 3 files" at the end of a header row, if it fits: the one click from
/// an agent finishing to the lines it changed. Nothing when the turn changed no files.
fn turn_chip(s: &Session, i: usize, row: &mut Vec<Span<'static>>, area: Rect, hits: &mut Hits) {
    let Some(t) = s.last_turn().filter(|t| t.stat.files > 0) else { return };
    let chip = stat_chip(t.stat);
    let x = area.x + row.iter().map(Span::width).sum::<usize>() as u16 + 2;
    let w = chip.iter().map(Span::width).sum::<usize>() as u16;
    if x + w <= area.right() {
        hits.push((Rect::new(x, area.y, w, 1), Hit::Review(i)));
        row.push("  ".into());
        row.extend(chip);
    }
}

/// The same, as a button: counts in the colours every diff uses for them (impeccable, Operate:
/// a pattern people already read at a glance), on the toolbar buttons' background.
fn stat_chip(st: crate::git::Stat) -> Vec<Span<'static>> {
    let bg = pal().button_bg;
    vec![
        format!(" +{}", st.added).fg(Color::Green).bg(bg),
        format!(" −{}", st.removed).fg(Color::Red).bg(bg),
        format!(" · {} file{} ", st.files, if st.files == 1 { "" } else { "s" }).fg(pal().bar_fg).bg(bg),
    ]
}

/// The review: a session's turn, or everything uncommitted. Each changed row opens your editor
/// at its line, so the IDE you check changes in is one click away.
fn diff(f: &mut Frame, app: &App, d: &Diff, area: Rect, hits: &mut Hits) {
    let [actions, rest] = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(area);
    // where the shown turn sits among its session's, for Earlier and Later
    let owner = app.sessions.iter().find(|s| s.id == d.session);
    let place = match &d.scope {
        Scope::Turn { turn } => owner.and_then(|s| Some((s.turns.iter().position(|t| t.id == turn.id)?, s.turns.len()))),
        Scope::Live => None,
    };
    // "Open in" once, then a button per editor: a pane half the window wide keeps them all
    let mut buttons: Vec<(String, Option<DiffAct>)> = d.editors.iter().take(3).enumerate().map(|(k, e)| (format!(" {} ", e.name), Some(DiffAct::Open(k)))).collect();
    match (&d.scope, place) {
        (Scope::Turn { .. }, Some((k, n))) => {
            // greyed out, not hidden, at either end: the row keeps its shape (impeccable: states)
            buttons.push((" ◀ Earlier ".into(), (k > 0).then_some(DiffAct::Earlier)));
            buttons.push((" Later ▶ ".into(), (k + 1 < n).then_some(DiffAct::Later)));
            buttons.push((" All uncommitted ".into(), Some(DiffAct::Live)));
        }
        (Scope::Turn { .. }, None) => buttons.push((" All uncommitted ".into(), Some(DiffAct::Live))),
        (Scope::Live, _) => {
            buttons.extend([(" Commit all ".into(), Some(DiffAct::Commit)), (" Discard file ".into(), Some(DiffAct::Discard)), (" Refresh ".into(), Some(DiffAct::Refresh))]);
            if owner.and_then(|s| s.last_turn()).is_some() {
                buttons.push((" Last turn ".into(), Some(DiffAct::LastTurn)));
            }
        }
    }
    // Close sits at the right edge, so a narrow window loses other buttons first, never the way out
    let close = " Close ";
    let close_x = actions.right().saturating_sub(close.len() as u16 + 1);
    hits.push((Rect::new(close_x, actions.y, close.len() as u16, 1), Hit::DiffAct(DiffAct::Close)));
    f.render_widget(Span::from(close).fg(pal().bar_fg).bg(pal().button_bg), Rect::new(close_x, actions.y, close.len() as u16, 1));
    let lead = if d.editors.is_empty() { " " } else { " Open in " };
    let mut spans = vec![lead.fg(pal().dim)];
    let mut x = actions.x + lead.len() as u16;
    for (text, act) in buttons {
        let w = text.chars().count() as u16;
        if x + w + 1 > close_x {
            break;
        }
        let fg = match act {
            Some(act) => {
                hits.push((Rect::new(x, actions.y, w, 1), Hit::DiffAct(act)));
                pal().bar_fg
            }
            None => pal().dim,
        };
        spans.extend([text.fg(fg).bg(pal().button_bg), " ".into()]);
        x += w + 1;
    }
    f.render_widget(Line::from(spans), Rect { width: close_x.saturating_sub(actions.x), ..actions });

    let [list, body] = Layout::horizontal([Constraint::Length((rest.width / 3).min(44)), Constraint::Min(1)]).areas(rest);
    let width = list.width.saturating_sub(2) as usize;
    let items: Vec<ListItem> = d
        .files
        .iter()
        .map(|c| {
            let counts = match (c.added, c.removed) {
                (Some(a), Some(r)) => format!(" +{a} −{r}"),
                _ => String::new(),
            };
            let name = fit(&format!("{} {}", c.code.trim(), c.path), width.saturating_sub(counts.chars().count()));
            ListItem::new(Line::from(vec![name.into(), counts.fg(pal().dim)]))
        })
        .collect();
    let mut state = ListState::default().with_selected(Some(d.sel));
    // the session's header just above says whose turn it is and what it changed
    let title = match (&d.scope, place) {
        (Scope::Turn { .. }, Some((k, n))) => format!(" turn {} of {n} ", k + 1),
        (Scope::Turn { turn }, None) => format!(" {} ", stat_text(turn.stat)),
        (Scope::Live, _) => format!(" {} uncommitted ", d.files.len()),
    };
    let mut block = Block::new().borders(Borders::RIGHT).title(title);
    if let Scope::Turn { turn } = &d.scope
        && turn.shared
    {
        block = block.title_bottom(" another session worked here too ".fg(pal().accent));
    }
    // the sidebar's selection, not reversed colours: those fight the dim counts (impeccable, Operate)
    let files = List::new(items).block(block).highlight_style(Style::new().fg(pal().bar_fg).bg(pal().selected_bg));
    f.render_stateful_widget(files, list, &mut state);
    let first = list.y + 1; // below the title row
    for (k, row) in (state.offset()..d.files.len()).zip(first..list.bottom()) {
        hits.push((Rect::new(list.x, row, list.width.saturating_sub(1), 1), Hit::DiffFile(k)));
    }

    // a gutter of line numbers, as wide as the largest: the new file's, or the old one's (dim)
    // on a removed row
    let digits = d.lines.iter().filter_map(|l| l.new.or(l.old)).max().unwrap_or(0).to_string().len().max(3);
    for (row, (k, l)) in (body.y..body.bottom()).zip(d.lines.iter().enumerate().skip(d.scroll as usize)) {
        let color = match l.text.as_bytes().first() {
            _ if l.new.is_none() && l.old.is_none() && l.at.is_none() => pal().dim, // the file's header
            Some(b'+') => Color::Green,
            Some(b'-') => Color::Red,
            Some(b'@') => Color::Cyan,
            _ => Color::Reset,
        };
        let number = match (l.new, l.old) {
            (Some(n), _) => format!("{n:>digits$} ").fg(pal().dim),
            (None, Some(o)) => format!("{o:>digits$} ").fg(pal().dim).italic(),
            _ => " ".repeat(digits + 1).into(),
        };
        let at = Rect::new(body.x, row, body.width, 1);
        f.render_widget(Line::from(vec![number, l.text.replace('\t', "    ").fg(color)]), at);
        if l.at.is_some() {
            hits.push((at, Hit::DiffLine(k)));
        }
    }
}

fn status_bar(f: &mut Frame, app: &App, area: Rect) {
    if let Some(flash) = &app.flash {
        f.render_widget(Line::from(flash.as_str().black().on_green()).fg(pal().bar_fg).bg(pal().bar_bg), area);
        return;
    }
    let review_keys: String;
    let keys = match &app.drag {
        _ if app.select => " selecting text: drag to select · ⌘C copies · C-a v gives the mouse back to chud ",
        Some(Drag { from: Hit::Session(_), moved: true, .. }) if app.drop.is_some() => {
            " drop near an edge to open it on that side, or in the middle to show it in that pane "
        }
        Some(Drag { from: Hit::Session(_), moved: true, .. }) => {
            " drop onto a pane to open it there, or onto a session or group to move it "
        }
        Some(Drag { from: Hit::Edge, .. }) => " drag to resize the sidebar ",
        _ if app.diff.as_ref().is_some_and(|d| app.sessions.get(app.sel).is_some_and(|s| s.id == d.session)) => {
            let ed = app.editor.as_ref().or(app.diff.as_ref().and_then(|d| d.editors.first())).map_or("your editor", |e| e.name.as_str());
            review_keys = format!(" click a line to open it in {ed} · Enter opens the first change · j/k file · [ ] turns · a all uncommitted · Esc close ");
            review_keys.as_str()
        }
        _ if app.dash => " summary: click a card to open that session · scroll for more · Esc close ",
        _ if app.prefix => " n new · / find · | split · - stack · o next pane · w close pane · r rename · g group · f zoom · y copy · s dashboard · d diff · x kill · ? help ",
        _ => " C-a ? help · click, drag and scroll with the mouse ",
    };
    // who is waiting on you, by name, and the key that goes there: it comes before the usual
    // hints, after the ones for what you are in the middle of (a drag, a selection, C-a)
    let waiting: Vec<&Session> = app.sessions.iter().filter(|s| s.status() == Status::NeedsInput).collect();
    let queue = waiting.first().map(|s| {
        let more = if waiting.len() > 1 { format!(" +{}", waiting.len() - 1) } else { String::new() };
        format!(" ◐ {} needs you{more} · C-a Tab ", s.label()).fg(pal().on_accent).bg(pal().accent).bold()
    });
    let busy = app.select || app.prefix || matches!(app.drag, Some(Drag { moved: true, .. }));
    let keys = if app.prefix { keys.black().on_yellow() } else { keys.into() };
    let mut spans = match (queue, busy) {
        (Some(q), false) => vec![q, keys],
        (Some(q), true) => vec![keys, q],
        (None, _) => vec![keys],
    };
    match &app.update {
        Some(Update::Ready(commit)) => spans.push(format!(" ⟳ {commit} installed · C-a a to restart into it ").black().on_green()),
        Some(Update::Installing(commit)) => spans.push(format!(" ⟳ installing {commit}… ").fg(pal().dim)),
        Some(Update::Failed(why)) => spans.push(format!(" ⟳ update failed: {why} ").black().on_red()),
        _ => {} // checking, nothing new, or can't: About says so when you look
    }
    f.render_widget(Line::from(spans).fg(pal().bar_fg).bg(pal().bar_bg), area);
}

fn menu(f: &mut Frame, m: &Menu, hits: &mut Hits) {
    let a = f.area();
    let w = m.items.iter().map(|(l, _)| l.chars().count() as u16).max().unwrap_or(0) + 4;
    let h = m.items.len() as u16 + 2;
    let r = Rect::new(m.x.min(a.width.saturating_sub(w)), m.y.min(a.height.saturating_sub(h)), w.min(a.width), h.min(a.height));
    let block = Block::bordered().border_style(pal().accent);
    let inner = block.inner(r);
    f.render_widget(Clear, r);
    f.render_widget(block, r);
    for (k, (text, _)) in m.items.iter().enumerate() {
        let row = Rect::new(inner.x, inner.y + k as u16, inner.width, 1);
        if row.y >= inner.bottom() {
            break;
        }
        f.render_widget(Line::from(format!(" {text}")), row);
        hits.push((row, Hit::MenuItem(k)));
    }
}

const HELP: &[(&str, &str)] = &[
    ("click", "select a session · … opens its menu · a group header folds it"),
    ("drag", "a session onto another session or a group to move it"),
    ("drag in the terminal", "select text; hold it past the edge and it keeps scrolling; letting go copies it"),
    ("drag edge", "the sidebar's right edge to resize it"),
    ("toolbar", "+ New (terminal or group) · Dashboard · Diff · Help"),
    ("C-a n", "new terminal (zsh) in this group"),
    ("C-a j / k / 1-9", "next / previous / nth session"),
    ("C-a Tab", "jump to the next session that needs you"),
    ("C-a /", "find a session by name, folder or agent"),
    ("C-a r", "rename session (empty = automatic name)"),
    ("C-a g", "move session to a group (new name creates it)"),
    ("C-a G", "rename this session's group"),
    ("C-a z", "fold / unfold this group"),
    ("C-a J / K", "move session down / up in its group"),
    ("C-a y", "copy what this session shows to the clipboard"),
    ("⌘C / ⌘V", "copy what you selected · paste"),
    ("C-a v", "hand the mouse to the terminal, to select outside the pane"),
    ("C-a f", "zoom: hide or show the sidebar"),
    ("C-a | / -", "show the next session beside / below (drag a divider to resize)"),
    ("right-click", "a session: open it beside or below the current pane, or close its pane"),
    ("C-a o", "move to the next pane"),
    ("C-a w", "close this pane (the session keeps running)"),
    ("C-a d", "review the last turn's changes (Enter opens your editor at the line, [ ] turns, a all uncommitted, c commit, r discard)"),
    ("C-a s", "summary dashboard"),
    ("C-a x", "kill session"),
    ("C-a a", "about chud: its version, and a check for a newer one"),
    ("C-a q", "quit; running `chud` alone restores the layout"),
    ("C-a C-a", "send a literal Ctrl-a"),
    ("chud --setup", "run the first-start walkthrough again"),
];

/// What chud this is, and whether there is a newer one: opening it checks, and installs one if
/// there is. Once it is in, Restart starts it in this chud's place.
fn about(f: &mut Frame, app: &App, built: &str, hits: &mut Hits) {
    let version = match crate::update::built() {
        Some(commit) => format!(" Version {commit}{}", if built.is_empty() { String::new() } else { format!(" · {built}") }),
        None => " A build made without bundle.sh: no version to show".into(),
    };
    let home = crate::config::home();
    let from = crate::update::source()
        .map(|p| p.strip_prefix(&home).map_or(p.display().to_string(), |rest| format!("~/{}", rest.display())))
        .map(|p| format!(" Built from {p}"))
        .unwrap_or_default();
    let (status, colour) = match &app.update {
        None | Some(Update::Checking) => ("Checking for a newer chud…".to_string(), pal().dim),
        Some(Update::Current) => ("You have the newest chud.".into(), pal().bar_fg),
        Some(Update::Installing(c)) => (format!("Installing {c}… this takes a few minutes. chud keeps working meanwhile."), pal().bar_fg),
        Some(Update::Ready(c)) => (format!("{c} is installed. Restart to use it: your sessions come back."), pal().accent),
        Some(Update::Failed(why)) => (format!("Couldn't update: {why}"), pal().bar_fg),
        Some(Update::Unavailable(why)) => (format!("chud can't update itself: {why}"), pal().bar_fg),
    };
    let mut lines = vec![
        Line::from(" chud".bold()),
        Line::from(" A terminal for your AI coding agents".fg(pal().dim)),
        Line::default(),
        Line::from(version),
    ];
    if !from.is_empty() {
        lines.push(Line::from(from.fg(pal().dim)));
    }
    lines.extend([Line::default(), Line::from(format!(" {status} ").fg(colour))]);
    let a = f.area();
    let text_w = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let w = (text_w + 3).clamp(56, 90).min(a.width);
    // each line as many rows as it wraps to, then a blank row and the buttons, inside the border
    let rows: u16 = lines.iter().map(|l| (l.width() as u16).div_ceil(w.saturating_sub(2).max(1)).max(1)).sum();
    let h = (rows + 4).min(a.height);
    let r = Rect::new((a.width - w) / 2, (a.height - h) / 3, w, h);
    f.render_widget(Clear, r);
    let block = Block::bordered().title(" About ").border_style(pal().dim);
    let inner = block.inner(r);
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).block(block), r);
    // the buttons along the bottom, the one that matters now lit
    let ready = matches!(app.update, Some(Update::Ready(_))) && cfg!(unix);
    let busy = matches!(app.update, None | Some(Update::Checking | Update::Installing(_)));
    let mut buttons = vec![];
    if ready {
        buttons.push((" Restart now ", AboutAct::Restart, true));
    } else if !busy {
        buttons.push((" Check again ", AboutAct::Check, false));
    }
    buttons.push((" Close ", AboutAct::Close, !ready));
    let y = inner.bottom().saturating_sub(1);
    let mut x = inner.x + 1;
    for (text, act, lit) in buttons {
        let w = text.chars().count() as u16;
        let style = if lit { text.fg(pal().on_accent).bg(pal().accent) } else { text.fg(pal().bar_fg).bg(pal().button_bg) };
        f.render_widget(style, Rect::new(x, y, w, 1));
        hits.push((Rect::new(x, y, w, 1), Hit::About(act)));
        x += w + 2;
    }
    let keys = if ready { "r restart · Esc close" } else if busy { "Esc close" } else { "c check again · Esc close" };
    let kw = keys.chars().count() as u16;
    f.render_widget(Span::from(keys).fg(pal().dim), Rect::new(inner.right().saturating_sub(kw + 1), y, kw, 1));
}

/// Every key and what it does, sized to the longest of each so nothing runs together or off
/// the edge; in a window too narrow for that, descriptions wrap under themselves.
fn help(f: &mut Frame) {
    let a = f.area();
    let key_w = HELP.iter().map(|(k, _)| Span::raw(*k).width()).max().unwrap_or(0) + 2;
    let text_w = HELP.iter().map(|(_, v)| Span::raw(*v).width()).max().unwrap_or(0);
    let w = ((key_w + text_w + 3) as u16).min(a.width);
    let room = (w as usize).saturating_sub(key_w + 3).max(10);
    let mut lines: Vec<Line> = vec![];
    for (k, v) in HELP {
        // a description too long for the window carries on under itself, not under the keys
        let mut rows = vec![String::new()];
        for word in v.split(' ') {
            let last = rows.last_mut().unwrap();
            if !last.is_empty() && Span::raw(format!("{last} {word}")).width() > room {
                rows.push(word.to_string());
            } else if last.is_empty() {
                last.push_str(word);
            } else {
                *last = format!("{last} {word}");
            }
        }
        for (n, row) in rows.into_iter().enumerate() {
            let key = if n == 0 { *k } else { "" };
            lines.push(Line::from(vec![format!(" {key:<key_w$}").fg(pal().bar_fg).bold(), row.fg(pal().bar_fg)]));
        }
    }
    let h = (lines.len() as u16 + 5).min(a.height);
    let r = Rect::new((a.width - w) / 2, (a.height - h) / 2, w, h);
    lines.push(Line::default());
    lines.push(Line::from(" The chud gets fatter the longer its agent works.".fg(pal().dim)));
    lines.push(Line::from(" Click or press any key to close.".fg(pal().dim)));
    f.render_widget(Clear, r);
    let block = Block::bordered().title(" Help ").border_style(pal().dim);
    f.render_widget(Paragraph::new(lines).block(block), r);
}

fn prompt(f: &mut Frame, p: &Prompt, hits: &mut Hits) {
    let title = match p.ask {
        Ask::Commit => " commit message (commits everything in the repo) ",
        Ask::Rename => " rename session (empty = automatic name) ",
        Ask::Group => " move to group: name (new name creates it, empty = ungrouped) ",
        Ask::GroupRename(_) => " rename group ",
        Ask::NewGroup => " new group: name ",
        Ask::Find => " find a session: type any part of its name ",
        Ask::Kill => " kill this session? ",
        Ask::Discard => " discard all changes to this file? ",
        Ask::Quit => " sessions still running, quit and kill them? ",
        Ask::Restart => " agents are working: restart anyway? they stop, then come back ",
    };
    let yes_no = p.yes_no();
    let text = if yes_no { " ← → to choose · enter to confirm".to_string() } else { format!("{}▏", p.input) };
    let a = f.area();
    let w = 72.min(a.width);
    let r = Rect::new((a.width - w) / 2, a.height / 3, w, 3.min(a.height));
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(text.dim()).block(Block::bordered().title(title)), r);
    let (ok, cancel) = if yes_no { (" Yes ", " No ") } else { (" OK ", " Cancel ") };
    let y = r.bottom().saturating_sub(1);
    let cancel_r = Rect::new(r.right().saturating_sub(cancel.len() as u16 + 2), y, cancel.len() as u16, 1);
    let ok_r = Rect::new(cancel_r.x.saturating_sub(ok.len() as u16 + 1), y, ok.len() as u16, 1);
    // one of the two is lit: on a yes/no prompt that is the one Enter takes
    let (lit, dull) = (|s: &'static str| s.fg(pal().on_accent).bg(pal().accent), |s: &'static str| s.fg(pal().bar_fg).bg(pal().button_bg));
    let chose_no = yes_no && !p.yes;
    f.render_widget(if chose_no { dull(ok) } else { lit(ok) }, ok_r);
    f.render_widget(if chose_no { lit(cancel) } else { dull(cancel) }, cancel_r);
    hits.push((ok_r, Hit::Ok));
    hits.push((cancel_r, Hit::Cancel));
}

#[cfg(test)]
mod tests {
    #[test]
    fn long_names_end_in_an_ellipsis_within_their_cells() {
        assert_eq!(super::fit("api review", 20), "api review");
        assert_eq!(super::fit("Run Shell Command Date", 10), "Run Shell…");
        assert_eq!(super::fit("日本語のセッション", 7), "日本語…", "wide characters count as two cells");
        assert_eq!(super::fit("anything", 0), "");
    }

    #[test]
    fn block_glyphs_only_where_they_draw_right() {
        assert!(super::block_glyphs(Some("chud-app"), None), "chud.app bundles a font that draws them");
        assert!(!super::block_glyphs(Some("iTerm.app"), None), "unknown font: play safe");
        assert!(!super::block_glyphs(None, None));
        assert!(super::block_glyphs(Some("iTerm.app"), Some("blocks")), "you can say your font is fine");
        assert!(!super::block_glyphs(Some("chud-app"), Some("safe")), "or that it is not");
    }

    #[test]
    fn nerd_icons_only_where_the_font_has_them() {
        assert!(super::nerd_icons(Some("chud-app"), None));
        assert!(super::nerd_icons(Some("WarpTerminal"), Some("nerd")));
        assert!(!super::nerd_icons(Some("WarpTerminal"), None));
        assert!(!super::nerd_icons(None, None));
    }

    #[test]
    fn sessions_never_get_a_tiny_screen() {
        assert_eq!(super::pane(120, 40, 38), (37, 82));
        assert_eq!(super::pane(0, 0, 38), (4, 20), "a window app's first, unsized frame");
    }
}
