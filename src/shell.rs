//! chud's shell integration. A zsh started in a chud session reads chud's files first (a
//! ZDOTDIR shim, the way Ghostty does it). They hand straight back to your own startup files,
//! then report each prompt, command and exit status (OSC 133), the folder (OSC 7) and the
//! Python environment (OSC 6973, chud's own) as the shell goes. chud shows that above the
//! terminal rather than in the prompt, so the prompt stays small and the shell starts as fast as
//! it ever did. For a shell nobody has set up, a kit adds what people usually install Oh My Zsh
//! and Powerlevel10k for (see shell/zsh/kit.zsh). The files are in shell/zsh/.
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Everything the integration needs, built into chud so it can't go missing or out of step.
const FILES: &[(&str, &str)] = &[
    (".zshenv", include_str!("../shell/zsh/.zshenv")),
    ("chud.zsh", include_str!("../shell/zsh/chud.zsh")),
    ("kit.zsh", include_str!("../shell/zsh/kit.zsh")),
    ("vendor/zsh-autosuggestions/LICENSE", include_str!("../shell/zsh/vendor/zsh-autosuggestions/LICENSE")),
    ("vendor/zsh-autosuggestions/zsh-autosuggestions.zsh", include_str!("../shell/zsh/vendor/zsh-autosuggestions/zsh-autosuggestions.zsh")),
    ("vendor/zsh-syntax-highlighting/.revision-hash", include_str!("../shell/zsh/vendor/zsh-syntax-highlighting/.revision-hash")),
    ("vendor/zsh-syntax-highlighting/.version", include_str!("../shell/zsh/vendor/zsh-syntax-highlighting/.version")),
    ("vendor/zsh-syntax-highlighting/COPYING.md", include_str!("../shell/zsh/vendor/zsh-syntax-highlighting/COPYING.md")),
    ("vendor/zsh-syntax-highlighting/highlighters/brackets/brackets-highlighter.zsh", include_str!("../shell/zsh/vendor/zsh-syntax-highlighting/highlighters/brackets/brackets-highlighter.zsh")),
    ("vendor/zsh-syntax-highlighting/highlighters/cursor/cursor-highlighter.zsh", include_str!("../shell/zsh/vendor/zsh-syntax-highlighting/highlighters/cursor/cursor-highlighter.zsh")),
    ("vendor/zsh-syntax-highlighting/highlighters/line/line-highlighter.zsh", include_str!("../shell/zsh/vendor/zsh-syntax-highlighting/highlighters/line/line-highlighter.zsh")),
    ("vendor/zsh-syntax-highlighting/highlighters/main/main-highlighter.zsh", include_str!("../shell/zsh/vendor/zsh-syntax-highlighting/highlighters/main/main-highlighter.zsh")),
    ("vendor/zsh-syntax-highlighting/highlighters/pattern/pattern-highlighter.zsh", include_str!("../shell/zsh/vendor/zsh-syntax-highlighting/highlighters/pattern/pattern-highlighter.zsh")),
    ("vendor/zsh-syntax-highlighting/highlighters/regexp/regexp-highlighter.zsh", include_str!("../shell/zsh/vendor/zsh-syntax-highlighting/highlighters/regexp/regexp-highlighter.zsh")),
    ("vendor/zsh-syntax-highlighting/highlighters/root/root-highlighter.zsh", include_str!("../shell/zsh/vendor/zsh-syntax-highlighting/highlighters/root/root-highlighter.zsh")),
    ("vendor/zsh-syntax-highlighting/zsh-syntax-highlighting.zsh", include_str!("../shell/zsh/vendor/zsh-syntax-highlighting/zsh-syntax-highlighting.zsh")),
];

struct Settings {
    integration: bool,
    kit: bool,
    /// how long a command must run before its end is news: a notification, the session marked
    notify_after: Duration,
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();

/// From config.json: `"shell_integration": false` and `"zsh_kit": false` turn each off,
/// `"notify_after"` is in seconds. Called once at start-up.
pub fn init(cfg: &Value) {
    let _ = SETTINGS.set(Settings {
        integration: cfg["shell_integration"].as_bool() != Some(false),
        kit: cfg["zsh_kit"].as_bool() != Some(false),
        notify_after: Duration::from_secs_f64(cfg["notify_after"].as_f64().unwrap_or(10.0).max(0.0)),
    });
}

fn settings() -> &'static Settings {
    SETTINGS.get_or_init(|| Settings { integration: true, kit: true, notify_after: Duration::from_secs(10) })
}

pub fn notify_after() -> Duration {
    settings().notify_after
}

/// Where this version of the files is, written there the first time a session needs them.
/// A folder per version: a shell started by an older chud keeps reading the files it began with.
fn dir() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        // FNV-1a over every file: a different chud's files get a different folder
        let hash = FILES.iter().flat_map(|(name, text)| name.bytes().chain(text.bytes())).fold(0xcbf29ce484222325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100000001b3));
        let dir = crate::config::home().join(format!(".config/chud/shell/{hash:016x}"));
        if dir.join(".zshenv").exists() {
            return Some(dir);
        }
        // whole or not at all: written beside it, then moved into place
        let tmp = dir.with_extension(format!("{}.tmp", std::process::id()));
        for (name, text) in FILES {
            let path = tmp.join(name);
            std::fs::create_dir_all(path.parent()?).ok()?;
            std::fs::write(&path, text).ok()?;
        }
        match std::fs::rename(&tmp, &dir) {
            Ok(()) => Some(dir),
            Err(_) if dir.join(".zshenv").exists() => Some(dir), // another chud got there first
            Err(_) => None,
        }
    })
    .as_deref()
}

/// Whether `program` is zsh: `zsh`, `/bin/zsh`, a login shell's `-zsh`.
pub fn is_zsh(program: &str) -> bool {
    program.rsplit('/').next().map(|n| n.trim_start_matches('-')) == Some("zsh")
}

/// The variables a session running `argv` starts with so that it reports to chud: none unless
/// it is zsh, reading its startup files. Your own ZDOTDIR, if you have one, is put back before
/// anything of yours runs.
pub fn env_for(argv: &[String]) -> Vec<(String, String)> {
    let skips_rc = argv.iter().skip(1).any(|a| matches!(a.as_str(), "-f" | "--no-rcs" | "--no-globalrcs") || (a.starts_with('-') && !a.starts_with("--") && a.contains('f')));
    let s = settings();
    if !s.integration || cfg!(windows) || !argv.first().is_some_and(|p| is_zsh(p)) || skips_rc {
        return vec![];
    }
    let Some(dir) = dir() else { return vec![] };
    let dir = dir.display().to_string();
    let mut env = vec![("ZDOTDIR".into(), dir.clone()), ("CHUD_SHELL".into(), dir), ("CHUD_KIT".into(), (s.kit as u8).to_string())];
    if let Ok(own) = std::env::var("ZDOTDIR") {
        env.push(("CHUD_ZDOTDIR".into(), own));
    }
    env
}

/// One command, from the moment it started to the moment it gave the prompt back.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Run {
    /// what it exited with; None if the shell didn't say
    pub exit: Option<i32>,
    pub took: Duration,
}

impl Run {
    pub fn failed(&self) -> bool {
        self.exit.is_some_and(|e| e != 0)
    }
}

/// What a shell has told chud about itself.
#[derive(Debug, Default)]
pub struct Shell {
    /// it reports its prompts and commands: what is below can be trusted
    pub integrated: bool,
    /// the folder it is in, when it said and it is this machine's
    pub cwd: Option<PathBuf>,
    /// a command running, since
    pub running: Option<Instant>,
    /// commands that finished since chud last looked, oldest first
    pub finished: Vec<Run>,
    pub last: Option<Run>,
    /// the Python virtualenv and conda environment it is in, by name
    pub venv: String,
    pub conda: String,
}

impl Shell {
    /// OSC 133: `A` a prompt, `B` what you type begins, `C` a command's output begins,
    /// `D;<status>` it finished.
    pub fn mark(&mut self, kind: &[u8], rest: &[&[u8]]) {
        self.integrated = true;
        match kind {
            b"C" => self.running = Some(Instant::now()),
            b"D" => {
                let Some(started) = self.running.take() else { return }; // a prompt redrawn, no command
                let exit = rest.first().and_then(|e| std::str::from_utf8(e).ok()?.trim().parse().ok());
                let run = Run { exit, took: started.elapsed() };
                self.last = Some(run);
                self.finished.push(run);
                if self.finished.len() > 64 {
                    self.finished.remove(0); // nobody looked for a long while: the latest matter
                }
            }
            _ => {}
        }
    }

    /// OSC 7: `file://host/path`. A folder on another machine (over ssh) is not one chud can
    /// open, so it is left out.
    pub fn report_cwd(&mut self, url: &[u8]) {
        if let Some(path) = local_path(url) {
            self.cwd = Some(path);
        }
    }

    /// OSC 6973 (chud's own): `venv=<name>`, `conda=<name>`, empty when it left one.
    pub fn report_env(&mut self, pair: &[u8]) {
        let text = String::from_utf8_lossy(pair);
        match text.split_once('=') {
            Some(("venv", name)) => self.venv = name.to_string(),
            Some(("conda", name)) => self.conda = name.to_string(),
            _ => {}
        }
    }
}

/// The local folder a `file://` URL names, or None for one on another host.
pub fn local_path(url: &[u8]) -> Option<PathBuf> {
    let url = std::str::from_utf8(url).ok()?.strip_prefix("file://")?;
    let slash = url.find('/')?;
    let (host, path) = url.split_at(slash);
    let local = host.is_empty() || host.eq_ignore_ascii_case("localhost") || same_host(host, &this_host());
    local.then(|| PathBuf::from(percent_decode(path)))
}

/// `Johnsons-MacBook-Air.local` and `Johnsons-MacBook-Air` are the same machine.
fn same_host(a: &str, b: &str) -> bool {
    let short = |h: &str| h.split('.').next().unwrap_or(h).to_ascii_lowercase();
    !b.is_empty() && short(a) == short(b)
}

fn this_host() -> String {
    static HOST: OnceLock<String> = OnceLock::new();
    HOST.get_or_init(|| {
        let mut buf = [0u8; 256];
        // SAFETY: the buffer is valid for its whole length, which is what we pass.
        let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
        let len = buf.iter().position(|&b| b == 0).unwrap_or(0);
        if ok { String::from_utf8_lossy(&buf[..len]).into_owned() } else { String::new() }
    })
    .clone()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        match (bytes[i], bytes.get(i + 1).and_then(|&b| hex(b)), bytes.get(i + 2).and_then(|&b| hex(b))) {
            (b'%', Some(hi), Some(lo)) => {
                out.push((hi * 16 + lo) as u8);
                i += 3;
            }
            (b, ..) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// "12s", "3m04s", "1h20m": how long a command took, for the header.
pub fn took(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0 => format!("{}ms", d.as_millis()),
        1..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

/// A folder the way a prompt shows it: `~` for home, and only the last three folders of a deep
/// one, so it never crowds out what comes after it.
pub fn short_path(path: &Path, home: &Path) -> String {
    let shown = match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    };
    let parts: Vec<&str> = shown.split('/').collect();
    if parts.len() > 5 { format!("…/{}", parts[parts.len() - 3..].join("/")) } else { shown }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_timed_from_their_output_to_the_prompt() {
        let mut sh = Shell::default();
        sh.mark(b"A", &[]);
        sh.mark(b"D", &[b"0"]);
        assert!(sh.finished.is_empty(), "a prompt with no command before it is no command");
        sh.mark(b"C", &[]);
        assert!(sh.running.is_some());
        sh.mark(b"D", &[b"2"]);
        assert_eq!((sh.running, sh.finished.len(), sh.last.unwrap().exit), (None, 1, Some(2)));
        assert!(sh.last.unwrap().failed());
        sh.mark(b"C", &[]);
        sh.mark(b"D", &[]);
        assert_eq!(sh.last.unwrap().exit, None, "no status: unknown, not success");
        assert!(sh.integrated);
    }

    #[test]
    fn a_folder_is_taken_only_from_this_machine() {
        assert_eq!(local_path(b"file:///Users/me/My%20Code/caf%C3%A9"), Some(PathBuf::from("/Users/me/My Code/café")));
        assert_eq!(local_path(b"file://localhost/tmp"), Some(PathBuf::from("/tmp")));
        let me = this_host();
        assert_eq!(local_path(format!("file://{me}/tmp").as_bytes()), Some(PathBuf::from("/tmp")));
        assert_eq!(local_path(b"file://build-server-7/home/ci"), None, "a folder over ssh");
        assert_eq!(local_path(b"http://example.com/x"), None);
    }

    #[test]
    fn environments_come_and_go() {
        let mut sh = Shell::default();
        sh.report_env(b"venv=chud");
        sh.report_env(b"conda=base");
        assert_eq!((sh.venv.as_str(), sh.conda.as_str()), ("chud", "base"));
        sh.report_env(b"venv=");
        assert_eq!(sh.venv, "");
    }

    #[test]
    fn only_a_zsh_reading_its_startup_files_gets_the_integration() {
        let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_zsh("/bin/zsh") && is_zsh("-zsh") && is_zsh("zsh") && !is_zsh("bash") && !is_zsh("zshdb"));
        assert!(env_for(&argv(&["bash"])).is_empty());
        assert!(env_for(&argv(&["zsh", "-f"])).is_empty(), "zsh -f reads no startup files");
        assert!(env_for(&argv(&["zsh", "-df"])).is_empty());
    }

    #[test]
    fn paths_read_like_a_prompt() {
        let home = Path::new("/Users/me");
        assert_eq!(short_path(Path::new("/Users/me"), home), "~");
        assert_eq!(short_path(Path::new("/Users/me/Projects/chud"), home), "~/Projects/chud");
        assert_eq!(short_path(Path::new("/Users/me/a/b/c/d/e"), home), "…/c/d/e");
        assert_eq!(short_path(Path::new("/tmp"), home), "/tmp");
        assert_eq!((took(Duration::from_millis(340)), took(Duration::from_secs(64)), took(Duration::from_secs(4800))), ("340ms".into(), "1m04s".into(), "1h20m".into()));
    }
}
