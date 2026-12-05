use crate::agents::{self, Activity};
use crate::usage::{self, Usage};
use anyhow::Result;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{mpsc::Sender, Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Status {
    #[default]
    Idle,
    Working,
    NeedsInput,
    Done,
    Exited,
}

pub enum Event {
    Input(crossterm::event::Event),
    Output(usize),
    Exited(usize),
    /// Copilot's monthly premium-request quota, fetched from GitHub in the background
    Copilot(Option<(usage::Window, u64)>),
    /// a repository's branch and changes, looked at in the background (see git::watch)
    Repo(PathBuf, Option<crate::git::Repo>),
    /// what a session's turn changed, measured in the background (see `Session::turn_started`)
    Turn(usize, Result<Turn, String>),
    /// a newer chud was pulled and built, or the attempt failed
    Updated(crate::update::Update),
    /// the walkthrough's background checks: the warp plugin, then gh
    SetupChecks(crate::setup::Check, crate::setup::Check),
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Agent {
    Claude,
    Copilot,
    Codex,
    /// one of `agents::all()`: a built-in like Codex, or one from config.json
    Profile(usize),
    Shell,
    Other(String),
}

/// Classifies the program at `path` (a session's foreground process, or a command name).
pub fn agent_of(path: &str) -> Agent {
    agent_in(path, agents::all())
}

fn agent_in(path: &str, profiles: &[agents::Profile]) -> Agent {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path).trim_start_matches('-'); // login shells: "-zsh"
    let name = name.strip_suffix(".exe").unwrap_or(name); // Windows
    match name {
        "claude" => Agent::Claude,
        _ if path.contains("/claude/versions/") => Agent::Claude, // native install: .../claude/versions/2.1.270
        "copilot" => Agent::Copilot,
        "codex" => Agent::Codex,
        "zsh" | "bash" | "fish" | "sh" | "dash" | "nu" | "powershell" | "pwsh" | "cmd" => Agent::Shell,
        _ => match profiles.iter().position(|p| p.matches.iter().any(|m| m == name)) {
            Some(i) => Agent::Profile(i),
            None => Agent::Other(name.to_string()),
        },
    }
}

/// The agent a command line runs, for when the process in front is an interpreter:
/// `node /opt/homebrew/bin/gemini --yolo` is Gemini, `python3 -m aider` is aider.
fn agent_in_cmdline(args: &str, profiles: &[agents::Profile]) -> Option<Agent> {
    args.split_whitespace()
        .skip(1)
        .map(|word| agent_in(word, profiles))
        .find(|a| matches!(a, Agent::Claude | Agent::Copilot | Agent::Codex | Agent::Profile(_)))
}

/// A chat title from the terminal title: drops Claude's spinner glyphs, Copilot's suffix and
/// the placeholder titles both show before the first prompt.
pub fn chat_name(title: &str) -> Option<String> {
    let t = title.trim_start_matches(|c: char| !c.is_alphanumeric()).trim();
    let t = t.strip_suffix(" - GitHub Copilot").unwrap_or(t).trim();
    (!matches!(t, "" | "Claude Code" | "GitHub Copilot")).then(|| t.to_string())
}

/// Codex says what it is doing in the window title — no escape sequences, no bell, just the
/// title: a braille spinner in front while it works (`⠋ Fix the tests | repo`), a blinking
/// `[ ! ] Action Required | …` while it waits for your approval, and neither once it is done.
pub fn codex_status(title: &str, now: Status) -> Status {
    let spinning = title.chars().next().is_some_and(|c| ('\u{2801}'..='\u{28ff}').contains(&c));
    match now {
        _ if title.contains("Action Required") => Status::NeedsInput,
        _ if spinning => Status::Working,
        // it stopped: whatever it was doing, or asking, is over
        Status::Working | Status::NeedsInput => Status::Done,
        _ => now,
    }
}

/// Copilot is waiting for you: one of its prompts is on screen. It has two kinds, each ending in
/// its own footer of key hints, which goes away once answered (captured from Copilot CLI 1.0):
/// - permission and trust: "Do you want to run this command?" ... "↑/↓ to navigate · enter to
///   select · esc to cancel"
/// - questions, with choices or typed: "Copilot needs information." ... "↑/↓ select · enter
///   accept · ctrl+d decline · esc cancel" (no "↑/↓ select" when the answer is typed)
pub fn copilot_asking(screen: &str) -> bool {
    ["to navigate · enter to select", "enter accept · ctrl+d decline"].iter().any(|footer| screen.contains(footer))
}

/// The chat a codex command line resumes, as `ps` shows it: `node /opt/homebrew/bin/codex
/// resume <id>`, where the npm shim puts node in front.
fn codex_resume_id(args: &str) -> Option<String> {
    let words: Vec<&str> = args.split_whitespace().collect();
    let at = words.iter().position(|w| w.rsplit(['/', '\\']).next() == Some("codex"))?;
    if words.get(at + 1) != Some(&"resume") {
        return None;
    }
    words.get(at + 2).filter(|w| !w.starts_with('-')).map(|w| w.to_string())
}

/// The chat's name out of a codex title: `[ ! ] Action Required | Run the tests | repo` and
/// `⠋ Run the tests | repo` are both "Run the tests". The last part is the folder, which the
/// sidebar already shows, and a title with only a folder in it names no chat yet.
pub fn codex_chat(title: &str) -> String {
    let mut parts: Vec<&str> =
        title.split(" | ").map(str::trim).filter(|p| !p.is_empty() && !p.ends_with("Action Required")).collect();
    if parts.len() > 1 {
        parts.pop(); // the folder
    } else {
        return String::new();
    }
    parts.join(" | ")
}

/// vt100 callbacks: turns the agent's escape sequences into status, chat name and ids.
#[derive(Default)]
pub struct Signals {
    pub status: Status,
    /// the program reports progress itself (OSC 9;4), so its status is never guessed
    pub progress_seen: bool,
    /// a choice is on screen waiting for the user (see `Session::check_screen`): Copilot keeps
    /// reporting itself busy the whole time it waits, which must not read as working
    pub asking: bool,
    pub title: String,
    pub chat: String,
    pub summary: String,
    pub sid: String,
    pub agent_cwd: String,
    /// scrolls the program did itself, for a selection that runs past the edge (see `stitch`)
    pub scrolls: crate::stitch::ScrollWatch,
    /// what a shell with chud's integration reports: its commands, folder and environment
    pub shell: crate::shell::Shell,
    reply: Vec<u8>,
}

impl vt100::Callbacks for Signals {
    fn audible_bell(&mut self, _: &mut vt100::Screen) {
        self.set(Status::NeedsInput, None);
    }

    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = String::from_utf8_lossy(title).into_owned();
        // keep the last real name: claude clears its title on exit
        if let Some(chat) = chat_name(&self.title) {
            self.chat = chat;
        }
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, p: &[&[u8]]) {
        let rest = |i: usize| String::from_utf8_lossy(&p[i..].join(&b';')).into_owned();
        match p {
            // progress (Copilot): 0 = cleared, anything else = busy
            [b"9", b"4", state, ..] => {
                self.progress_seen = true;
                if self.asking && *state != b"0" {
                    return; // "busy" while it waits on you is still waiting on you
                }
                self.set(if *state == b"0" { Status::Done } else { Status::Working }, None)
            }
            [b"9", ..] => self.notify(Some(rest(1))),
            [b"777", b"notify", b"warp://cli-agent", ..] => self.warp(&rest(3)),
            [b"777", b"notify", _, ..] => self.notify(Some(rest(3))),
            // shell integration (see shell.rs)
            [b"133", kind, rest @ ..] => self.shell.mark(kind, rest),
            [b"7", url, ..] => self.shell.report_cwd(url),
            [b"6973", pair, ..] => self.shell.report_env(pair),
            _ => {}
        }
    }

    // Answer the two queries TUIs block on at startup (cursor position, device attributes).
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let p0 = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, c, p0) {
            (None, 'n', 6) => {
                let (row, col) = screen.cursor_position();
                self.reply
                    .extend(format!("\x1b[{};{}R", row + 1, col + 1).as_bytes());
            }
            (None, 'c', 0) => self.reply.extend(b"\x1b[?62;22c"),
            _ => {}
        }
    }
}

impl Signals {
    fn set(&mut self, status: Status, summary: Option<String>) {
        // A *bell* only means "needs you" mid-turn: shells beep at tab completion, and after
        // the turn it's claude's 60s "still waiting" reminder, which must not flip Done back.
        if status == Status::NeedsInput && self.status != Status::Working {
            return;
        }
        self.status = status;
        if let Some(s) = summary {
            self.summary = s;
        }
    }

    /// The program asked the terminal to notify you (OSC 9, OSC 777). Unlike a bell that is
    /// an unambiguous "this one needs you", so it counts even when chud never saw the turn
    /// start — without the claude-code-warp plugin, a permission request is the *first* thing
    /// chud hears about the session, and gating it on Working kept the count stuck at 0.
    fn notify(&mut self, summary: Option<String>) {
        if self.status == Status::Done {
            return; // the turn is over: claude's "still waiting" reminder
        }
        self.status = Status::NeedsInput;
        if let Some(s) = summary {
            self.summary = s;
        }
    }

    // Payloads from the installed claude-code-warp plugin (scripts/build-payload.sh).
    fn warp(&mut self, json: &str) {
        let v: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
        let field = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).map(String::from);
        if let Some(s) = field("session_id") {
            self.sid = s;
        }
        if let Some(s) = field("cwd") {
            self.agent_cwd = s;
        }
        // vte keeps only 16 OSC params, so a payload with many ';' arrives truncated.
        // "event" sits near the front, so fall back to reading just that.
        let event = v["event"].as_str().or_else(|| json.split("\"event\":\"").nth(1)?.split('"').next());
        let status = match event {
            Some("prompt_submit" | "tool_complete") => Status::Working,
            Some("permission_request") => Status::NeedsInput,
            Some("stop" | "stop_failure") => Status::Done,
            _ => return,
        };
        let summary = field("summary").or(field("response")).or(field("query"));
        match status {
            Status::NeedsInput => self.notify(summary),
            _ => self.set(status, summary),
        }
    }
}

/// A session's terminal, shared between the thread reading the program's output and chud's
/// drawing. vt100 has panicked on odd output before; that ends the one session (see `feed`),
/// and the lock it held stays usable rather than taking every later reader down with it.
#[derive(Clone)]
pub struct Shared(Arc<Mutex<vt100::Parser<Signals>>>);

impl Shared {
    pub fn lock(&self) -> std::sync::MutexGuard<'_, vt100::Parser<Signals>> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Runs the program's output through the terminal and returns what it should be sent back
/// (answers to its queries). None if the terminal emulator panicked on it: the session is
/// over, and nothing else is.
fn feed(parser: &Shared, bytes: &[u8]) -> Option<Vec<u8>> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut p = parser.lock();
        let rows = p.screen().size().0;
        p.callbacks_mut().scrolls.feed(bytes, rows);
        p.process(bytes);
        std::mem::take(&mut p.callbacks_mut().reply)
    }))
    .ok()
}

/// The name of the threads that read sessions' output. A panic in one is caught (see `feed`),
/// so chud's panic hook leaves the screen alone for it.
pub const READER: &str = "session-reader";

pub struct Session {
    pub id: usize,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub parser: Shared,
    pub name: Option<String>,
    pub group: usize,
    pub agent: Agent,
    pub sid: String,
    pub seen: Status,
    pub unread: bool,
    pub working_since: Option<Instant>,
    /// total time the agent spent working in earlier stretches (the chud's diet)
    pub worked: Duration,
    pub usage: Usage,
    pub exit: Option<u32>,
    probed: Instant,
    /// the process in front (the agent, when one runs), and the Copilot session found for it
    fg_pid: Option<i32>,
    found: Option<String>,
    /// when that process came to the front
    fg_since: std::time::SystemTime,
    /// the agent in front and the chat it has on disk (id, folder), so a restart can resume it
    /// even when it was typed into a shell rather than started by chud
    pub resume: Option<(Agent, String, PathBuf)>,
    /// what of that the state file last got, so a change is saved as it happens
    saved_chat: String,
    /// set by the reader when it sends an Output event, cleared when chud handles it, so a burst
    /// of output is one event rather than one per read
    unseen: Arc<std::sync::atomic::AtomicBool>,
    /// output came too soon after the last look at what is in front: look again shortly, as
    /// that output may be the last for a while (an agent drawing its screen, then waiting)
    probe_due: bool,
    /// when the program last printed anything
    heard: Instant,
    /// the agent a script or interpreter in front is running, read from its command line
    fg_script: Option<Agent>,
    /// a process in front (pid, program) whose command line named no agent: a plain shell
    plain: Option<(i32, String)>,
    /// the repository the session's folder is in, as last looked up (see `follow_shell`)
    pub repo: Option<PathBuf>,
    /// what the agent's recent turns changed, oldest first (see `turn_started`)
    pub turns: Vec<Turn>,
    /// the turn under way, and the repository it is measured in
    turn: Option<(u64, PathBuf)>,
    turns_begun: u64,
    /// another session worked in the same repository during the turn under way
    pub turn_shared: bool,
    snaps: Option<Sender<Snap>>,
    events: Sender<Event>,
    /// a Done notification held back until the turn's changes are measured: title, body, since
    pub note: Option<(String, String, Instant)>,
    /// the folder the shell last reported, to notice it moving
    shell_cwd: Option<PathBuf>,
    /// an agent came to the front during the shell's current command: its end is the agent's
    /// news, which the agent told already
    agent_ran: bool,
    /// the chat named on the command line of the process in front, by its pid (see `typed_chat`)
    typed: Option<(i32, Option<String>)>,
    /// when you last petted it, for the few seconds it looks pleased about it
    petted: Option<Instant>,
    /// you have given the agent in front something to do since it started. Codex spins its
    /// title while it boots, too; until you have asked it anything, that is not a turn
    asked: bool,
    /// the agent is folding the conversation down to fit; checked from the screen, not often
    compacting: bool,
    compact_checked: Instant,
    activity: Activity,
    /// bytes for the program, written by the session's own writer thread (see `spawn`)
    writer: Sender<Vec<u8>>,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
}

/// One turn of an agent's: its repository as the turn began and as it ended, and what changed
/// between, whoever committed it.
#[derive(Clone, Debug)]
pub struct Turn {
    pub id: u64,
    pub root: PathBuf,
    pub before: String,
    pub after: String,
    pub changes: Vec<crate::git::Change>,
    pub stat: crate::git::Stat,
    /// another session was working in the same repository meanwhile: some changes may be its
    pub shared: bool,
}

enum Snap {
    Start(u64, PathBuf),
    End(u64, PathBuf, bool),
}

/// A session's snapshots, on a thread of its own and in order: a slow git status elsewhere
/// can't hold up the start of a turn while the agent edits, and a short turn's end can't
/// overtake its start. The thread ends with the session.
fn snapper(id: usize, events: Sender<Event>) -> Sender<Snap> {
    let (send, jobs) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new().name("chud-snapshot".into()).spawn(move || {
        let mut start: Option<(u64, Result<String, String>)> = None;
        for job in jobs {
            match job {
                Snap::Start(t, root) => start = Some((t, crate::git::snapshot(&root))),
                Snap::End(t, root, shared) => {
                    let turn = match start.take() {
                        Some((s, Ok(before))) if s == t => crate::git::snapshot(&root).and_then(|after| {
                            let changes = crate::git::changes_between(&root, &before, &after)?;
                            Ok(Turn { id: t, stat: crate::git::Stat::of(&changes), changes, root, before, after, shared })
                        }),
                        Some((_, Err(e))) => Err(e),
                        _ => Err("it began before chud was watching".into()),
                    };
                    if events.send(Event::Turn(id, turn)).is_err() {
                        return;
                    }
                }
            }
        }
    });
    send
}

/// What a shell with chud's integration has said, for drawing it.
pub struct ShellView {
    pub running: Option<Instant>,
    pub last: Option<crate::shell::Run>,
    pub venv: String,
    pub conda: String,
}

/// What changed in a shell since the last look (see `Session::follow_shell`).
#[derive(Debug, Default)]
pub struct ShellNews {
    /// it is in a different folder
    pub moved: bool,
    /// a command finished: the repository may have changed
    pub finished: bool,
    /// its status changed
    pub changed: bool,
}

impl Session {
    pub fn spawn(
        id: usize,
        argv: Vec<String>,
        cwd: PathBuf,
        (rows, cols): (u16, u16),
        tx: Sender<Event>,
        delay: Duration,
    ) -> Result<Self> {
        let agent = agent_of(&argv[0]);
        // a prompt on the command line (`codex "fix it"`) starts a turn by itself
        let asked = argv.len() > 1 && argv[1] != "resume";
        // Pick the agent's session id ourselves so we can find its log and resume it later.
        let mut run = argv.clone();
        let mut sid = resumed_id(&argv).unwrap_or_default();
        if matches!(agent, Agent::Claude | Agent::Copilot) && !continues(&argv) {
            sid = uuid();
            run.extend(["--session-id".to_string(), sid.clone()]);
        }

        // what a zsh needs to report to chud, judged by the program, not the wrapper below
        let shell_env = crate::shell::env_for(&run);
        // a delayed start waits inside the session itself (a shell that sleeps, then becomes the
        // program), so the session exists from the first moment: in the sidebar, in the layout
        // and in what gets saved
        if !delay.is_zero() && cfg!(unix) {
            let wait = format!("sleep {:.1}; exec \"$0\" \"$@\"", delay.as_secs_f32());
            run.splice(0..0, ["/bin/sh".to_string(), "-c".to_string(), wait]);
        }
        let pair = native_pty_system().openpty(size(rows, cols))?;
        let mut cmd = CommandBuilder::new(&run[0]);
        cmd.args(&run[1..]);
        cmd.cwd(&cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("TERM_PROGRAM", "ghostty"); // copilot only emits OSC 9;4 progress for terminals it knows
        // If chud was started from inside a Claude Code session, drop that session's identity:
        // claude refuses to start "inside" it (CLAUDECODE), and an interactive claude that
        // inherits the rest never writes its transcript (no usage numbers, nothing to resume).
        // User settings such as CLAUDE_CODE_USE_BEDROCK pass through.
        for var in [
            "CLAUDECODE",
            "CLAUDE_PID",
            "CLAUDE_EFFORT",
            "CLAUDE_CODE_CHILD_SESSION",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_CODE_BRIDGE_SESSION_ID",
            "CLAUDE_CODE_ENTRYPOINT",
            "CLAUDE_CODE_EXECPATH",
            "CLAUDE_CODE_MESSAGING_SOCKET",
            "CLAUDE_CODE_MESSAGING_TOKEN",
            "CLAUDE_CODE_SESSION_ATTENDED",
        ] {
            cmd.env_remove(var);
        }
        // ponytail: poses as Warp so the installed claude-code-warp plugin reports status;
        // ship our own hooks.json plugin if Warp changes that protocol.
        cmd.env("WARP_CLI_AGENT_PROTOCOL_VERSION", "1");
        cmd.env("WARP_CLIENT_VERSION", "v0.2099.01.01.00.00.stable_00");
        if let Agent::Profile(i) = agent {
            for (k, v) in &agents::all()[i].env {
                cmd.env(k, v);
            }
        }
        for (k, v) in shell_env {
            cmd.env(k, v);
        }
        let child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader()?;
        // Writing to a terminal blocks once its program stops reading and the kernel's input
        // buffer (about 1 KB) is full. Done on chud's main thread, that froze the whole app; and
        // since the reader below needs to write too, to answer the program's queries, it could
        // deadlock for good: chud stops draining the program's output, the program blocks
        // writing it and never reads again. So every write goes through this session's own
        // thread, and a program that is not reading can only ever stall itself.
        let (writer, queue) = std::sync::mpsc::channel::<Vec<u8>>();
        let mut pty_in = pair.master.take_writer()?;
        std::thread::spawn(move || {
            for bytes in queue {
                if pty_in.write_all(&bytes).and_then(|_| pty_in.flush()).is_err() {
                    return; // the program is gone
                }
            }
        });
        let parser = Shared(Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(
            rows,
            cols,
            5000,
            Signals::default(),
        ))));
        let (p, w, events) = (parser.clone(), writer.clone(), tx.clone());
        let unseen = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waiting = unseen.clone();
        let read = move || {
            let mut buf = [0u8; 65536];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                let Some(reply) = feed(&p, &buf[..n]) else { break };
                if !reply.is_empty() {
                    let _ = w.send(reply);
                }
                // one wake-up at a time: until chud has looked, more output needs no new event
                let first = !waiting.swap(true, std::sync::atomic::Ordering::AcqRel);
                if first && tx.send(Event::Output(id)).is_err() {
                    return;
                }
            }
            let _ = tx.send(Event::Exited(id));
        };
        std::thread::Builder::new().name(READER.into()).spawn(read)?;

        let repo = crate::git::find_root(&cwd);
        Ok(Self {
            turns: vec![],
            turn: None,
            turns_begun: 0,
            turn_shared: false,
            snaps: None,
            events,
            note: None,
            id,
            argv,
            cwd,
            parser,
            name: None,
            group: 0,
            agent,
            sid,
            seen: Status::Idle,
            unread: false,
            working_since: None,
            worked: Duration::ZERO,
            usage: Usage::default(),
            exit: None,
            probed: Instant::now(),
            fg_pid: None,
            found: None,
            fg_since: std::time::SystemTime::now(),
            resume: None,
            saved_chat: String::new(),
            probe_due: false,
            unseen,
            heard: Instant::now(),
            typed: None,
            plain: None,
            repo,
            shell_cwd: None,
            agent_ran: false,
            fg_script: None,
            petted: None,
            asked,
            compacting: false,
            compact_checked: Instant::now(),
            activity: Activity::default(),
            writer,
            master: pair.master,
            child,
        })
    }

    /// You answered what the agent was waiting on. Agents only report again when the *next*
    /// step ends — Claude's comes when the tool you approved finishes, which can be minutes — so
    /// the answer itself is taken as the sign it is back at work. Asking again sets it back.
    pub fn answered(&mut self) -> bool {
                let parser = self.parser.clone();
                let mut p = parser.lock();
        let signals = p.callbacks_mut();
        if self.exit.is_some() || signals.status != Status::NeedsInput {
            return false;
        }
        signals.status = Status::Working;
        true
    }

    /// Enter was sent to this session: the start of a possible stretch of work.
    pub fn submit(&mut self) {
        self.asked = true;
        if self.infers_status() {
            self.activity.submit(Instant::now());
        }
    }

    /// The program printed something. For an agent that reports nothing itself, that may mean
    /// it started working.
    pub fn on_output(&mut self) {
        self.heard = Instant::now();
        if self.agent == Agent::Codex && self.exit.is_none() {
                        let parser = self.parser.clone();
                        let mut p = parser.lock();
            let signals = p.callbacks_mut();
            let next = codex_status(&signals.title, signals.status);
            // before you have asked it anything its spinner is codex starting up, and treating
            // that as a turn would call every restored codex "done" before it had done anything
            if self.asked || next == Status::NeedsInput {
                signals.status = next;
            }
            return;
        }
        self.guess(|a, now, st| a.output(now, st));
    }

    /// Once a tick: the agent may have gone quiet, which means done. True when the status changed.
    pub fn on_tick(&mut self) -> bool {
        self.guess(|a, now, st| a.quiet(now, st))
    }

    fn guess(&mut self, step: impl FnOnce(&mut Activity, Instant, Status) -> Option<Status>) -> bool {
        if !self.infers_status() {
            return false;
        }
                let parser = self.parser.clone();
                let mut p = parser.lock();
        let signals = p.callbacks_mut();
        if signals.progress_seen {
            return false;
        }
        match step(&mut self.activity, Instant::now(), signals.status) {
            Some(st) => {
                signals.status = st;
                true
            }
            None => false,
        }
    }

    fn infers_status(&self) -> bool {
        self.exit.is_none() && matches!(self.agent, Agent::Profile(i) if agents::all().get(i).is_some_and(|p| p.infer_status))
    }

    pub fn write(&self, bytes: &[u8]) {
        let _ = self.writer.send(bytes.to_vec());
    }

    pub fn paste(&self, text: &str) {
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        if self.parser.lock().screen().bracketed_paste() {
            self.write(format!("\x1b[200~{text}\x1b[201~").as_bytes());
        } else {
            self.write(text.as_bytes());
        }
    }

    /// The process in front of this terminal. Unix terminals track it; Windows' ConPTY does not,
    /// so there an agent is known only from how its session was started, not one typed into a
    /// shell afterwards.
    #[cfg(unix)]
    fn foreground_pid(&self) -> Option<i32> {
        self.master.process_group_leader()
    }

    #[cfg(not(unix))]
    fn foreground_pid(&self) -> Option<i32> {
        None
    }

    pub fn resize(&self, (rows, cols): (u16, u16)) {
        let mut p = self.parser.lock();
        if p.screen().size() == (rows, cols) {
            return; // unchanged: don't make the program redraw for nothing
        }
        let _ = self.master.resize(size(rows, cols));
        p.screen_mut().set_size(rows, cols);
    }

    pub fn status(&self) -> Status {
        match self.exit {
            Some(_) => Status::Exited,
            None => self.parser.lock().callbacks().status,
        }
    }

    /// Sidebar name: your rename, else the chat's title, else the folder.
    pub fn label(&self) -> String {
        if let Some(name) = &self.name {
            return name.clone();
        }
        let chat = self.parser.lock().callbacks().chat.clone();
        let chat = if self.agent == Agent::Codex { codex_chat(&chat) } else { chat };
        if chat.is_empty() { self.folder() } else { chat }
    }

    /// All the time the agent has spent working, including the current stretch.
    pub fn worked(&self) -> Duration {
        self.worked + self.working_since.map_or(Duration::ZERO, |t| t.elapsed())
    }

    pub fn folder(&self) -> String {
        base(&self.here())
    }

    /// Where the session is now: where its shell says it is, else where it started.
    pub fn here(&self) -> PathBuf {
        self.parser.lock().callbacks().shell.cwd.clone().unwrap_or_else(|| self.cwd.clone())
    }

    /// A shell with chud's integration: what it last ran, what it runs now, the environment.
    pub fn shell(&self) -> Option<ShellView> {
        let p = self.parser.lock();
        let sh = &p.callbacks().shell;
        sh.integrated.then(|| ShellView { running: sh.running, last: sh.last, venv: sh.venv.clone(), conda: sh.conda.clone() })
    }

    /// The agent started working: the repository as it is now is what this turn is measured
    /// from. Taken in the background within milliseconds, long before a model's first edit.
    pub fn turn_started(&mut self) {
        if self.turn.is_some() {
            return;
        }
        // measured where the agent itself is: `cd repo && claude` starts it in a folder the shell
        // never reported (that comes at the next prompt), and an agent may move on its own
        let agent_dir = self.foreground_pid().or(self.fg_pid).and_then(proc_cwd);
        let Some(root) = agent_dir.and_then(|d| crate::git::find_root(&d)).or_else(|| self.repo.clone()) else { return };
        self.turns_begun += 1;
        self.turn = Some((self.turns_begun, root.clone()));
        self.turn_shared = false;
        let (id, events) = (self.id, self.events.clone());
        let _ = self.snaps.get_or_insert_with(|| snapper(id, events)).send(Snap::Start(self.turns_begun, root));
    }

    /// The agent stopped: what the turn changed arrives as `Event::Turn`. True if one was under way.
    pub fn turn_ended(&mut self) -> bool {
        let (Some((t, root)), Some(snaps)) = (self.turn.take(), &self.snaps) else { return false };
        snaps.send(Snap::End(t, root, self.turn_shared)).is_ok()
    }

    /// A turn is under way.
    pub fn turning(&self) -> bool {
        self.turn.is_some()
    }

    /// A finished turn arrived: kept with the last twenty.
    pub fn add_turn(&mut self, turn: Turn) {
        self.turns.push(turn);
        if self.turns.len() > 20 {
            self.turns.remove(0);
        }
    }

    /// The latest finished turn, while no other is under way.
    pub fn last_turn(&self) -> Option<&Turn> {
        self.turns.last().filter(|_| self.turn.is_none())
    }

    /// A shell command is running.
    pub fn shell_running(&self) -> bool {
        self.exit.is_none() && self.parser.lock().callbacks().shell.running.is_some()
    }

    /// What the shell reported since the last look. A plain shell's status comes from it:
    /// working once a command has run a second, done when one that ran `long` or more
    /// finishes (that is news: the session is marked, and you are told if you're elsewhere),
    /// idle again after a quick one. An agent in front reports its own status, and its end is
    /// the agent's news, not the shell's.
    pub fn follow_shell(&mut self, long: Duration) -> ShellNews {
        let parser = self.parser.clone();
        let mut p = parser.lock();
        let sig = p.callbacks_mut();
        let finished = std::mem::take(&mut sig.shell.finished);
        let cwd = sig.shell.cwd.clone();
        let mut news = ShellNews { moved: cwd.is_some() && cwd != self.shell_cwd, finished: !finished.is_empty(), changed: false };
        if news.moved || news.finished {
            // a command can make the folder a repository (git init, git clone .) without moving
            self.repo = crate::git::find_root(cwd.as_deref().unwrap_or(&self.cwd));
            self.shell_cwd = cwd;
        }
        if self.exit.is_some() || !sig.shell.integrated {
            return news;
        }
        if !matches!(self.agent, Agent::Shell | Agent::Other(_)) {
            self.agent_ran |= sig.shell.running.is_some();
            return news;
        }
        for run in finished {
            if std::mem::take(&mut self.agent_ran) {
                continue;
            }
            let next = match run.took >= long {
                true => {
                    let took = crate::shell::took(run.took);
                    sig.summary = match run.exit {
                        Some(0) => format!("finished in {took}"),
                        Some(code) => format!("failed with exit {code} after {took}"),
                        None => format!("ended after {took}"),
                    };
                    Status::Done
                }
                false => Status::Idle,
            };
            news.changed |= std::mem::replace(&mut sig.status, next) != next;
        }
        let long_running = sig.shell.running.is_some_and(|t| t.elapsed() >= Duration::from_secs(1));
        if long_running && matches!(sig.status, Status::Idle | Status::Done) {
            (sig.status, news.changed) = (Status::Working, true);
            sig.summary = "running".into();
        }
        news
    }

    /// Last prompt / response / permission request, on one line.
    pub fn detail(&self) -> String {
        let p = self.parser.lock();
        p.callbacks().summary.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// The agent's own session id: as reported by the plugin, else the one we assigned.
    pub fn agent_sid(&self) -> String {
        let p = self.parser.lock();
        let reported = &p.callbacks().sid;
        if reported.is_empty() { self.sid.clone() } else { reported.clone() }
    }

    /// Re-checks which program is in front, at most once a second. True if it changed, or if
    /// the chat of the agent in front isn't known yet: an agent writes down which chat it has
    /// open a moment after it starts, so the first look can come too early.
    pub fn probe(&mut self) -> bool {
        self.probe_due = self.exit.is_none() && self.probed.elapsed() < Duration::from_secs(1);
        if self.exit.is_some() || self.probe_due {
            return false;
        }
        self.probed = Instant::now();
        let Some(pid) = self.foreground_pid() else { return false };
        let Some(mut agent) = proc_path(pid).map(|p| agent_of(&p)) else { return false };
        if self.fg_pid != Some(pid) {
            (self.fg_pid, self.found, self.fg_since) = (Some(pid), None, std::time::SystemTime::now());
            // A shell or an interpreter may be running an agent: a custom harness is often a
            // script, and Gemini CLI is Node. The command line says which; it is read once per
            // process, not on every burst of output.
            let scripted = match &agent {
                Agent::Shell => true,
                Agent::Other(name) => agents::is_interpreter(name),
                _ => false,
            };
            // ...and not again for the shell you keep coming back to between commands: asking
            // starts a process, on the thread that draws
            let path = proc_path(pid).unwrap_or_default();
            let plain = self.plain.as_ref().is_some_and(|(p, exe)| *p == pid && *exe == path);
            self.fg_script = if scripted && !plain { proc_args(pid).and_then(|a| agent_in_cmdline(&a, agents::all())) } else { None };
            if scripted && self.fg_script.is_none() {
                self.plain = Some((pid, path));
            }
        }
        if let Some(script) = &self.fg_script {
            agent = script.clone();
        }
        if agent == self.agent {
            let unknown = self.resume.is_none() && matches!(agent, Agent::Claude | Agent::Copilot);
            // keep looking for a while after it last printed something, whether or not it prints
            // more: /resume, say, draws the chat it switched to and then waits
            self.probe_due = unknown && self.heard.elapsed() < Duration::from_secs(15);
            return unknown;
        }
        // that agent is gone; the next one is found by refresh_usage. Unless it is the agent a
        // restart reopened, coming to the front: it has that chat until it says otherwise
        if !matches!(&self.resume, Some((a, ..)) if *a == agent) {
            self.resume = None;
        }
        self.agent = agent;
        self.asked = false; // the Enter that started it was not a question for it
        let mut p = self.parser.lock();
        let s = p.callbacks_mut();
        s.chat.clear(); // a different program: the old chat's name, summary and id no longer apply
        s.summary.clear();
        s.sid.clear();
        s.asking = false;
        // an agent that left mid-turn (quit, Ctrl-C) never said it stopped: the shell it gives
        // way to is idle, and the turn it was in ends there (see check_status)
        if self.agent == Agent::Shell && matches!(s.status, Status::Working | Status::NeedsInput) {
            s.status = Status::Idle;
        }
        true
    }

    pub fn refresh_usage(&mut self) {
        let copilot = match self.agent {
            Agent::Copilot => true,
            Agent::Claude => false,
            Agent::Codex => return self.refresh_codex(),
            _ => return,
        };
        // the running agent's own session, found by its pid: this also covers an agent
        // started by hand in a shell, where chud didn't choose the session id
        let home: Result<PathBuf, ()> = Ok(crate::config::home());
        // looked up every time, not once: /resume switches chats under the same process
        let by_pid = match (self.fg_pid, &home) {
            (Some(pid), Ok(home)) if copilot => {
                self.found = find_sid(home, &self.agent, pid).map(|(sid, _)| sid).or(self.found.take());
                None
            }
            (Some(pid), Ok(home)) if !copilot => find_sid(home, &self.agent, pid),
            _ => None,
        };
        // nothing written down yet (it is still starting up): the chat its command line names
        let typed = if by_pid.is_none() && !(copilot && self.found.is_some()) { self.typed_chat() } else { None };
        let (sid, found_cwd) = match (by_pid, &self.found) {
            // Claude writes that file as it starts; after a /resume only the id it reports is current
            (Some((sid, cwd)), _) => {
                let reported = self.parser.lock().callbacks().sid.clone();
                (if reported.is_empty() { sid } else { reported }, cwd)
            }
            (None, Some(sid)) if copilot => (sid.clone(), None),
            _ => match self.agent_sid() {
                reported if reported.is_empty() => (typed.unwrap_or_default(), None),
                reported => (reported, None),
            },
        };
        let agent_cwd = self.parser.lock().callbacks().agent_cwd.clone();
        // Copilot says nothing of its folder, and may have been started after a cd: ask the system
        let cwd = found_cwd
            .or_else(|| self.fg_pid.filter(|_| copilot).and_then(proc_cwd))
            .or_else(|| Some(PathBuf::from(&agent_cwd)).filter(|_| !agent_cwd.is_empty()))
            .unwrap_or_else(|| self.cwd.clone());
        let kind = if copilot { usage::Kind::Copilot } else { usage::Kind::Claude };
        if let Some(path) = usage::log_path(kind, &sid, &cwd) {
            self.usage.refresh(&path, kind);
            if path.exists() {
                self.resume = Some((self.agent.clone(), sid.clone(), cwd.clone()));
            }
        }
        // Claude Code itself reports what its context holds and how big the window is, which
        // beats adding up the transcript against a guessed window (see usage::claude_context).
        if let Some((used, window)) = (!copilot).then(|| usage::claude_context(&sid)).flatten() {
            self.usage.context = used;
            self.usage.window = window;
        }
    }

    /// chud is about to look at this session's output; anything printed after this is news.
    pub fn output_seen(&self) {
        self.unseen.store(false, std::sync::atomic::Ordering::Release);
    }

    /// How long the program has printed nothing, counting output chud has yet to look at.
    pub fn quiet_for(&self) -> Duration {
        match self.unseen.load(std::sync::atomic::Ordering::Acquire) {
            true => Duration::ZERO,
            false => self.heard.elapsed(),
        }
    }

    pub fn probe_due(&self) -> bool {
        self.probe_due
    }

    /// True once each time the chat a restart would reopen changes.
    pub fn chat_moved(&mut self) -> bool {
        let now = format!("{} {:?}", self.agent_sid(), self.resume);
        std::mem::replace(&mut self.saved_chat, now.clone()) != now
    }

    /// The chat the agent in front was told to open (`claude --resume <id>` typed into a shell),
    /// read once per process: asking for a command line starts a process.
    fn typed_chat(&mut self) -> Option<String> {
        let pid = self.fg_pid?;
        if self.typed.as_ref().is_none_or(|(p, _)| *p != pid) {
            let args: Vec<String> = proc_args(pid).unwrap_or_default().split_whitespace().map(String::from).collect();
            self.typed = Some((pid, resumed_id(&args)));
        }
        self.typed.as_ref()?.1.clone()
    }

    pub fn compacting(&self) -> bool {
        self.compacting
    }

    /// Someone clicked the chud. It enjoys it for a moment.
    pub fn pet(&mut self) {
        self.petted = Some(Instant::now());
    }

    pub fn petted(&self) -> bool {
        self.petted.is_some_and(|t| t.elapsed() < Duration::from_secs(3))
    }

    /// Is the agent compacting? Nothing reports it — no hook, no escape sequence — so this reads
    /// what is on screen, at most three times a second and only for an agent that says so.
    /// ponytail: Claude's wording; other agents simply never show the treadmill.
    /// What the agent's screen says that nothing else reports, at most three times a second:
    /// - Claude compacting: it prints "Compacting conversation" by its spinner, and has no hook
    ///   or escape sequence for it.
    /// - Copilot waiting for an answer: it keeps sending its busy progress signal (OSC 9;4;3)
    ///   every five seconds while it waits, so only the screen tells the two apart (see
    ///   `copilot_asking`).
    /// True when what is shown changed.
    /// ponytail: these agents' wording; a reworded prompt silently stops being noticed.
    pub fn check_screen(&mut self) -> bool {
        let watched = matches!(self.agent, Agent::Claude | Agent::Copilot);
        if self.exit.is_some() || !watched {
            let asking = std::mem::take(&mut self.parser.lock().callbacks_mut().asking);
            return std::mem::take(&mut self.compacting) || asking;
        }
        if self.compact_checked.elapsed() < Duration::from_millis(300) {
            return false;
        }
        self.compact_checked = Instant::now();
        let mut p = self.parser.lock();
        let screen = p.screen().contents();
        if self.agent == Agent::Claude {
            let now = screen.contains("Compacting conversation") || screen.contains("Compacting at auto window");
            return std::mem::replace(&mut self.compacting, now) != now;
        }
        let now = copilot_asking(&screen);
        let signals = p.callbacks_mut();
        if std::mem::replace(&mut signals.asking, now) == now {
            return false;
        }
        if now {
            signals.status = Status::NeedsInput;
        } else if signals.status == Status::NeedsInput {
            signals.status = Status::Working; // answered: back to what it was asked to do
        }
        true
    }

    /// Codex chooses its own session id and writes no marker chud could match by pid, so its
    /// rollout is found by folder: the newest one there written since this codex came to the
    /// front. Once found it is kept, until a different program takes the front.
    fn refresh_codex(&mut self) {
        // Where it runs and which chat it is are settled once per codex: asking the system for
        // the folder is a process spawn, and the search reads the whole sessions tree
        if self.found.is_none() || self.resume.is_none() {
            let cwd = self.fg_pid.and_then(proc_cwd).unwrap_or_else(|| self.cwd.clone());
            if self.found.is_none() {
                // A resumed chat names itself — on chud's own command line, or on the one a
                // shell ran — and needs no search: it has not written anything since it
                // started, so the search would pass it over. Only a fresh chat is looked up.
                let named = resumed_id(&self.argv)
                    .or_else(|| Some(self.sid.clone()).filter(|s| !s.is_empty()))
                    .or_else(|| self.fg_pid.and_then(proc_args).and_then(|a| codex_resume_id(&a)));
                self.found = named.or_else(|| usage::codex_session(&usage::codex_home(), &cwd, self.fg_since));
            }
            if let Some(sid) = &self.found {
                if usage::log_path(usage::Kind::Codex, sid, &cwd).is_some() {
                    self.resume = Some((Agent::Codex, sid.clone(), cwd));
                }
            }
        }
        let Some(sid) = self.found.clone() else { return };
        // the file it is already reading, if that is this chat's; otherwise find it by its id
        let known = self.usage.path().to_string_lossy().ends_with(&format!("-{sid}.jsonl"));
        let path = if known { Some(self.usage.path().to_path_buf()) } else { usage::log_path(usage::Kind::Codex, &sid, &self.cwd) };
        if let Some(path) = path {
            self.usage.refresh(&path, usage::Kind::Codex);
        }
    }

    pub fn reap(&mut self) {
        // usually it has exited already; if its terminal gave up on it instead, it goes now,
        // or waiting for it would hold up everything
        let _ = self.child.kill();
        self.exit = Some(self.child.wait().map(|s| s.exit_code()).unwrap_or(1));
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// The agent's own session for the process `pid`: Claude keeps ~/.claude/sessions/<pid>.json
/// (session id and folder), Copilot marks its session folder with inuse.<pid>.lock.
fn find_sid(home: &Path, agent: &Agent, pid: i32) -> Option<(String, Option<PathBuf>)> {
    match agent {
        Agent::Claude => {
            let text = std::fs::read_to_string(home.join(format!(".claude/sessions/{pid}.json"))).ok()?;
            let v: serde_json::Value = serde_json::from_str(&text).ok()?;
            Some((v["sessionId"].as_str()?.to_string(), v["cwd"].as_str().map(PathBuf::from)))
        }
        // A copilot that switched chats with /resume still holds the lock on the empty one it
        // started with, so of the chats it has locked, the one it wrote to last is the live one.
        Agent::Copilot => std::fs::read_dir(home.join(".copilot/session-state"))
            .ok()?
            .flatten()
            .filter(|e| e.path().join(format!("inuse.{pid}.lock")).exists())
            .max_by_key(|e| e.path().join("events.jsonl").metadata().and_then(|m| m.modified()).ok())
            .map(|e| (e.file_name().to_string_lossy().into_owned(), None)),
        _ => None,
    }
}

/// Session id named on the command line (`--resume <id>`, `--session-id <id>`, `--resume=<id>`).
fn resumed_id(argv: &[String]) -> Option<String> {
    argv.iter().enumerate().find_map(|(i, a)| match a.as_str() {
        "--session-id" | "--resume" | "-r" => argv.get(i + 1).filter(|v| !v.starts_with('-')).cloned(),
        "resume" if i == 1 => argv.get(2).filter(|v| !v.starts_with('-')).cloned(), // codex resume <id>
        _ => a.strip_prefix("--resume=").or(a.strip_prefix("--session-id=")).map(String::from),
    })
}

/// Claude rejects --session-id together with these.
fn continues(argv: &[String]) -> bool {
    argv.iter().any(|a| {
        matches!(a.as_str(), "-c" | "--continue" | "-r" | "--resume" | "--session-id")
            || a.starts_with("--resume=")
            || a.starts_with("--session-id=")
    })
}

fn uuid() -> String {
    let mut b = [0u8; 16];
    let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b));
    b[6] = b[6] & 0x0f | 0x40; // version 4
    b[8] = b[8] & 0x3f | 0x80; // RFC 4122 variant
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// The full command line of `pid`, for interpreters whose path alone does not say what they run.
fn proc_args(pid: i32) -> Option<String> {
    let out = std::process::Command::new("ps").args(["-o", "args=", "-p", &pid.to_string()]).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|a| !a.is_empty())
}

/// Where a process is running. Codex files its sessions by folder, and a codex typed into a
/// shell is often somewhere other than where the session began. Asked of the kernel directly:
/// `lsof` would do it, but on a Mac with endpoint security it can hang for minutes, and this
/// runs on chud's main thread.
#[cfg(target_os = "macos")]
fn proc_cwd(pid: i32) -> Option<PathBuf> {
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as i32;
    // SAFETY: `info` is a valid, writable buffer of exactly `size` bytes.
    let n = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDVNODEPATHINFO, 0, (&mut info as *mut libc::proc_vnodepathinfo).cast(), size) };
    if n != size {
        return None;
    }
    // SAFETY: the kernel fills vip_path with a NUL-terminated path.
    let path = unsafe { std::ffi::CStr::from_ptr(info.pvi_cdir.vip_path.as_ptr().cast()) };
    Some(PathBuf::from(path.to_string_lossy().into_owned())).filter(|p| !p.as_os_str().is_empty())
}

#[cfg(not(target_os = "macos"))]
fn proc_cwd(pid: i32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(target_os = "macos")]
pub fn proc_path(pid: i32) -> Option<String> {
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer is valid for its full length, which is what we pass.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    (n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]).into_owned())
}

#[cfg(not(target_os = "macos"))]
pub fn proc_path(pid: i32) -> Option<String> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok().map(|p| p.to_string_lossy().into_owned())
}

fn size(rows: u16, cols: u16) -> PtySize {
    PtySize { rows, cols, pixel_width: 0, pixel_height: 0 }
}

fn base(p: &Path) -> String {
    p.file_name().map_or("/".into(), |n| n.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(bytes: &[u8]) -> Signals {
        let mut p = vt100::Parser::new_with_callbacks(40, 120, 0, Signals::default());
        p.process(bytes);
        std::mem::take(p.callbacks_mut())
    }

    #[test]
    fn a_terminal_that_panics_ends_its_session_only() {
        let shared = Shared(Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(4, 20, 0, Signals::default()))));
        assert_eq!(super::feed(&shared, b"hello\x1b[c"), Some(b"\x1b[?62;22c".to_vec()), "output goes in, replies come out");
        // a panic while the lock is held, as vt100 has done on odd output
        let held = shared.clone();
        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = held.lock();
            panic!("the terminal emulator gave up");
        }));
        assert!(crashed.is_err());
        // everything that reads the screen afterwards still can
        assert!(shared.lock().screen().contents().contains("hello"));
        assert!(super::feed(&shared, b" again").is_some());
    }

    #[test]
    fn progress_and_notify() {
        assert_eq!(feed(b"\x1b]9;4;3;0\x07").status, Status::Working);
        assert_eq!(feed(b"\x1b]9;4;3;0\x07\x1b]9;4;0;0\x07").status, Status::Done);
        let s = feed(b"\x1b]9;4;3;0\x07\x07");
        assert_eq!(s.status, Status::NeedsInput, "bell while working");
        let s = feed(b"\x1b]9;4;3;0\x07\x1b]777;notify;Claude;Needs your permission\x07");
        assert_eq!((s.status, s.summary.as_str()), (Status::NeedsInput, "Needs your permission"));
        let s = feed(b"\x1b]9;4;3;0\x07\x1b]9;4;0;0\x07\x1b]9;still waiting\x07\x07");
        assert_eq!(s.status, Status::Done, "reminders after the turn don't flip Done");
    }

    /// What a claude session emits for a permission request with no warp plugin installed:
    /// one OSC 9 and one bell, with nothing before them to say the turn had started.
    #[test]
    fn a_permission_request_counts_without_the_plugin() {
        let s = feed("\x1b]9;Claude needs your permission to use Bash\x07\x07".as_bytes());
        assert_eq!(s.status, Status::NeedsInput, "an unprompted notification still needs you");
        assert_eq!(s.summary, "Claude needs your permission to use Bash");
        assert_eq!(feed(b"\x07").status, Status::Idle, "but a bare beep (zsh completion) does not");
    }

    /// Copilot (CLI 1.0, captured in a pty) keeps sending OSC 9;4;3 — busy — every five seconds
    /// the whole time "Do you want to run this command?" waits for an answer.
    #[test]
    fn busy_while_asking_is_still_asking() {
        let mut p = vt100::Parser::new_with_callbacks(40, 120, 0, Signals::default());
        p.process(b"\x1b]9;4;3;0\x07");
        assert_eq!(p.callbacks().status, Status::Working);
        p.callbacks_mut().asking = true; // the screen check saw the prompt
        p.callbacks_mut().status = Status::NeedsInput;
        p.process(b"\x1b]9;4;3;0\x07\x1b]9;4;3;0\x07");
        assert_eq!(p.callbacks().status, Status::NeedsInput, "its five-second heartbeat does not hide the question");
        p.process(b"\x1b]9;4;0;0\x07");
        assert_eq!(p.callbacks().status, Status::Done, "but finishing still counts");
    }

    /// The footers of every kind of Copilot prompt, as a real Copilot drew them in a pty.
    #[test]
    fn copilot_prompts_of_every_kind_are_noticed() {
        let permission = "│ Do you want to run this command?       │\n│ ❯ 1. Yes                     │\n│ ↑/↓ to navigate · enter to select · esc to cancel       │";
        let choice = " Copilot needs information.\n Do you prefer red or blue?\n ❯ red\n   blue\n ↑/↓ select · enter accept · ctrl+d decline · esc cancel";
        let typed = " Copilot needs information.\n What is your favourite number?\n ❯\n enter accept · ctrl+d decline · esc cancel";
        for (kind, screen) in [("permission", permission), ("choice", choice), ("typed answer", typed)] {
            assert!(copilot_asking(screen), "{kind} prompt");
        }
        assert!(!copilot_asking(" ● Ran touch ~/x\n ○ Thinking…\n > "), "working is not asking");
        assert!(!copilot_asking(" ✓ Asked user: red\n Copilot is typing"), "an answered question is not asking");
    }

    #[test]
    fn warp_plugin_payloads() {
        let osc = |json: &str| format!("\x1b]777;notify;warp://cli-agent;{json}\x07");
        let s = feed(osc(r#"{"v":1,"agent":"claude","event":"prompt_submit","query":"fix it; now"}"#).as_bytes());
        assert_eq!((s.status, s.summary.as_str()), (Status::Working, "fix it; now"));
        let working = osc(r#"{"event":"prompt_submit"}"#);
        let perm = osc(r#"{"event":"permission_request","summary":"Wants to run Bash: rm -rf x"}"#);
        let s = feed(format!("{working}{perm}").as_bytes());
        assert_eq!((s.status, s.summary.as_str()), (Status::NeedsInput, "Wants to run Bash: rm -rf x"));
        let s = feed(osc(r#"{"event":"stop","query":"q","response":"All done"}"#).as_bytes());
        assert_eq!((s.status, s.summary.as_str()), (Status::Done, "All done"));
        let s = feed(osc(r#"{"event":"session_start","session_id":"abc","cwd":"/x"}"#).as_bytes());
        assert_eq!((s.status, s.sid.as_str(), s.agent_cwd.as_str()), (Status::Idle, "abc", "/x"));
        let semis = ";".repeat(30);
        let perm = osc(&format!(r#"{{"v":1,"event":"permission_request","summary":"x{semis}y"}}"#));
        let s = feed(format!("{working}{perm}").as_bytes());
        assert_eq!(s.status, Status::NeedsInput, "truncated payload still yields the event");
    }

    /// Two chats locked by one copilot, as /resume leaves them: the empty one it started with,
    /// and the one it switched to and keeps writing.
    #[test]
    fn copilot_is_in_the_chat_it_writes_to() {
        let home = std::env::temp_dir().join(format!("chud-copilot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        for (sid, events) in [("empty-start", "{}\n"), ("live-chat", "{}\n{}\n{}\n")] {
            let dir = home.join(".copilot/session-state").join(sid);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("inuse.4242.lock"), "").unwrap();
            std::fs::write(dir.join("events.jsonl"), events).unwrap();
            std::thread::sleep(Duration::from_millis(20)); // the live chat is written last
        }
        assert_eq!(find_sid(&home, &Agent::Copilot, 4242).map(|(s, _)| s).as_deref(), Some("live-chat"));
        assert_eq!(find_sid(&home, &Agent::Copilot, 999), None, "no lock, no chat");
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn answers_startup_queries() {
        assert_eq!(feed(b"\x1b[6n").reply, b"\x1b[1;1R");
        assert_eq!(feed(b"\x1b[c").reply, b"\x1b[?62;22c");
    }

    #[test]
    fn chat_names() {
        assert_eq!(chat_name("✳ Reply with hi").as_deref(), Some("Reply with hi"));
        assert_eq!(chat_name("◐ Fix auth token refresh").as_deref(), Some("Fix auth token refresh"));
        let copilot = chat_name("Calculate Simple Addition - GitHub Copilot");
        assert_eq!(copilot.as_deref(), Some("Calculate Simple Addition"));
        for t in ["✳ Claude Code", "GitHub Copilot", "", "✳ "] {
            assert_eq!(chat_name(t), None, "{t:?}");
        }
    }

    #[test]
    fn agents() {
        assert_eq!(agent_of("/Users/me/.local/share/claude/versions/2.1.270"), Agent::Claude);
        assert_eq!(agent_of("claude"), Agent::Claude);
        assert_eq!(agent_of("/Users/me/.local/bin/copilot"), Agent::Copilot);
        assert_eq!(agent_of("/bin/zsh"), Agent::Shell);
        assert_eq!(agent_of("-zsh"), Agent::Shell);
        assert_eq!(agent_of("/usr/bin/vim"), Agent::Other("vim".into()));

        let profiles = agents::from_config(&serde_json::json!({ "agents": [{ "name": "mine", "match": ["mh"] }] }));
        let index = |n: &str| Agent::Profile(profiles.iter().position(|p| p.name == n).unwrap());
        assert_eq!(agent_in("/opt/homebrew/bin/codex", &profiles), Agent::Codex, "a first-class agent now");
        assert_eq!(agent_in("/usr/local/bin/mh", &profiles), index("mine"), "a harness from config.json");
        assert_eq!(agent_in("/Users/me/.local/share/claude/versions/2.1.270", &profiles), Agent::Claude);
        assert_eq!(agent_in("/opt/homebrew/bin/node", &profiles), Agent::Other("node".into()));
        let cmdline = |a: &str| agent_in_cmdline(a, &profiles);
        assert_eq!(cmdline("node /opt/homebrew/bin/gemini --yolo"), Some(index("gemini")), "a Node agent");
        assert_eq!(cmdline("python3 -m aider --model x"), Some(index("aider")), "a Python agent");
        assert_eq!(cmdline("node /usr/lib/node_modules/vite/bin/vite.js"), None, "node running something else");
        assert_eq!(agent_in(r"C:\Users\me\AppData\Local\codex\codex.exe", &profiles), Agent::Codex, "Windows paths");
        // what an npm-installed codex actually is in front: node, running the PATH shim
        assert_eq!(cmdline("node /opt/homebrew/bin/codex"), Some(Agent::Codex));
        assert_eq!(agent_in(r"C:\Program Files\PowerShell\7\pwsh.exe", &profiles), Agent::Shell);
    }

    /// The titles a real codex 0.157 set, in the order it set them, while running a command
    /// that needed approval: working, asking, working again, done.
    #[test]
    fn codex_says_what_it_is_doing_in_its_title() {
        let mut st = Status::Idle;
        let mut seen = vec![];
        for title in [
            "cwork",
            "⠋ cwork",
            "⠹ Run touch command | cwork",
            "[ ! ] Action Required | Run touch command | cwork",
            "[ . ] Action Required | Run touch command | cwork",
            "⠸ Run touch command | cwork",
            "Run touch command | cwork",
            "Run touch command | cwork",
        ] {
            st = codex_status(title, st);
            seen.push(st);
        }
        use Status::*;
        assert_eq!(seen, [Idle, Working, Working, NeedsInput, NeedsInput, Working, Done, Done]);
        assert_eq!(codex_status("repo", Done), Done, "an idle title leaves done alone");

        assert_eq!(codex_chat("Action Required | Run touch command | cwork"), "Run touch command");
        assert_eq!(codex_chat("Run touch command | cwork"), "Run touch command");
        assert_eq!(codex_chat("cwork"), "", "only the folder: no chat to name yet");
        assert_eq!(codex_chat("a | b | repo"), "a | b", "a | in the chat's own name survives");

        let id = "01a0e0bf-b458-7db2-a3a5-5b9a389f3e38";
        assert_eq!(codex_resume_id(&format!("node /opt/homebrew/bin/codex resume {id}")).as_deref(), Some(id));
        assert_eq!(codex_resume_id(&format!("codex resume {id}")).as_deref(), Some(id));
        assert_eq!(codex_resume_id("node /opt/homebrew/bin/codex"), None, "a fresh chat");
        assert_eq!(codex_resume_id("node /opt/homebrew/bin/codex resume --last"), None, "no id to go on");
    }

    /// The folder a process runs in, asked of the kernel: this process's own must match.
    #[test]
    #[cfg(target_os = "macos")]
    fn finds_a_process_folder_without_lsof() {
        let here = std::env::current_dir().unwrap();
        assert_eq!(proc_cwd(std::process::id() as i32).map(|p| p.canonicalize().unwrap()), Some(here.canonicalize().unwrap()));
        assert_eq!(proc_cwd(i32::MAX), None, "no such process");
    }

    #[test]
    fn session_ids() {
        let u = uuid();
        assert_eq!((u.len(), &u[14..15], &u[8..9]), (36, "4", "-"));
        assert_ne!(u, uuid());
        let v = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        assert_eq!(resumed_id(&v("claude --resume abc")).as_deref(), Some("abc"));
        assert_eq!(resumed_id(&v("codex resume 01a0d6aa-2fea")).as_deref(), Some("01a0d6aa-2fea"), "codex's subcommand");
        assert_eq!(resumed_id(&v("claude fix resume")), None, "only in the subcommand's place");
        assert_eq!(resumed_id(&v("copilot --resume=abc")).as_deref(), Some("abc"));
        assert_eq!(resumed_id(&v("claude --model opus")), None);
        assert!(continues(&v("claude -c")) && !continues(&v("claude --model opus")));
    }

    #[test]
    fn finds_agent_sessions_by_pid() {
        let home = std::env::temp_dir().join(format!("chud-find-{}", std::process::id()));
        std::fs::create_dir_all(home.join(".claude/sessions")).unwrap();
        std::fs::create_dir_all(home.join(".copilot/session-state/cop-1")).unwrap();
        std::fs::write(home.join(".claude/sessions/4242.json"), r#"{"pid":4242,"sessionId":"abc","cwd":"/x"}"#).unwrap();
        std::fs::write(home.join(".copilot/session-state/cop-1/inuse.77.lock"), "77").unwrap();
        let found = |agent, pid| find_sid(&home, &agent, pid);
        assert_eq!(found(Agent::Claude, 4242), Some(("abc".into(), Some(PathBuf::from("/x")))));
        assert_eq!(found(Agent::Copilot, 77), Some(("cop-1".into(), None)));
        assert_eq!(found(Agent::Claude, 1), None);
        assert_eq!(found(Agent::Shell, 4242), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A turn runs from the agent working until it stops (see App::check_status): one prompt
    /// whose status dipped back to Idle or Done between tool calls would count as several turns,
    /// and the header would show only the last one's changes.
    #[test]
    fn one_prompt_is_one_turn_in_the_recordings() {
        for (name, raw) in [("copilot", &include_bytes!("../fixtures/copilot.raw")[..]), ("claude", &include_bytes!("../fixtures/claude.raw")[..])] {
            let mut p = vt100::Parser::new_with_callbacks(40, 120, 0, Signals::default());
            let mut seen = vec![];
            for chunk in raw.chunks(16) {
                p.process(chunk);
                let st = p.callbacks().status;
                if seen.last() != Some(&st) {
                    seen.push(st);
                }
            }
            let working = seen.iter().filter(|s| **s == Status::Working).count();
            assert_eq!(working, 1, "{name}: {seen:?}");
        }
    }

    // Raw PTY output recorded from a real `copilot` run: prompt -> work -> finish.
    #[test]
    fn copilot_recording() {
        let s = feed(include_bytes!("../fixtures/copilot.raw"));
        assert_eq!(s.status, Status::Done);
        assert!(s.title.contains("Copilot"), "title: {}", s.title);
        assert_eq!(s.chat, "Run Shell Command Date");
    }

    // Raw PTY output recorded from a real `claude` run: trust dialog -> prompt -> stop ->
    // 60s idle reminder (OSC 9 + BEL) -> Ctrl-C (which clears the title).
    #[test]
    fn claude_recording() {
        let s = feed(include_bytes!("../fixtures/claude.raw"));
        assert_eq!(s.status, Status::Done);
        assert_eq!(s.summary, "Reply with only the word hi.");
        assert_eq!(s.chat, "Reply with hi");
        assert_eq!(s.sid, "2b1e6bc2-4b99-4f56-ab36-2d31aeadc6fd");
    }
}
