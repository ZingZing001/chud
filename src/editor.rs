//! Opens a file at a line in your editor: one click from a change an agent made to the line in
//! the IDE you check it in. chud.app starts with launchd's short PATH, where `code` and `idea`
//! are usually missing, so editors are reached the way macOS reaches them: VS Code and its forks
//! through their URL schemes, JetBrains IDEs through `open --args` as their own command-line
//! launcher does, Zed and Sublime Text through the client inside the app. All by absolute path.
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

#[derive(Clone, Debug, PartialEq)]
enum How {
    /// `<scheme>://file/<path>:<line>:<col>`: VS Code and its forks
    Url(&'static str),
    /// `open -na <app> --args --line <line> <path>`: JetBrains IDEs
    Jetbrains,
    /// `<client> <path>:<line>:<col>`: Zed, Sublime Text
    Client(PathBuf),
    /// your own command, from config.json: `{file}`, `{line}` and `{col}` filled in
    Command(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Editor {
    pub name: String,
    app: PathBuf,
    how: How,
}

/// The editors chud knows, as their apps are named, in the order one is picked when none is
/// running. The JetBrains IDEs are found by the program inside the app, whatever the app is
/// called (`IntelliJ IDEA CE.app`, a Toolbox install).
const URL_APPS: &[(&str, &str, &str)] = &[
    ("Cursor", "cursor", "Cursor"),
    ("Visual Studio Code", "vscode", "VS Code"),
    ("Visual Studio Code - Insiders", "vscode-insiders", "VS Code Insiders"),
    ("Windsurf", "windsurf", "Windsurf"),
    ("VSCodium", "vscodium", "VSCodium"),
];
const JETBRAINS: &[&str] = &["idea", "webstorm", "pycharm", "goland", "rustrover", "clion", "rider", "phpstorm", "rubymine", "studio"];
const CLIENT_APPS: &[(&str, &str)] =
    &[("Zed", "Contents/MacOS/cli"), ("Zed Preview", "Contents/MacOS/cli"), ("Sublime Text", "Contents/SharedSupport/bin/subl")];

static CHOICE: OnceLock<Option<String>> = OnceLock::new();

/// `"editor"` in config.json: an app's name (`"IntelliJ IDEA"`), or a command with `{file}` and
/// `{line}` in it (`"/opt/homebrew/bin/nvim-qt +{line} {file}"`). Called once at start-up.
pub fn init(cfg: &Value) {
    let _ = CHOICE.set(cfg["editor"].as_str().map(str::to_string).filter(|s| !s.trim().is_empty()));
}

/// Every editor chud knows that is installed, in the order above.
fn installed() -> Vec<Editor> {
    let home = crate::config::home();
    let dirs = [PathBuf::from("/Applications"), home.join("Applications")];
    let mut found = vec![];
    for (app_name, scheme, name) in URL_APPS {
        if let Some(app) = dirs.iter().map(|d| d.join(format!("{app_name}.app"))).find(|a| a.exists()) {
            found.push(Editor { name: name.to_string(), app, how: How::Url(scheme) });
        }
    }
    for dir in &dirs {
        for app in std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()) {
            if JETBRAINS.iter().any(|bin| app.join("Contents/MacOS").join(bin).exists()) {
                let name = app.file_stem().unwrap_or_default().to_string_lossy().into_owned();
                found.push(Editor { name, app, how: How::Jetbrains });
            }
        }
    }
    for (name, client) in CLIENT_APPS {
        if let Some(app) = dirs.iter().map(|d| d.join(format!("{name}.app"))).find(|a| a.join(client).exists()) {
            found.push(Editor { name: name.to_string(), how: How::Client(app.join(client)), app });
        }
    }
    found
}

/// The editor to open things in: the one you named in config.json, else one you have open
/// right now (you're about to look at the change in it), else the first one installed.
pub fn pick() -> Option<Editor> {
    all().into_iter().next()
}

/// The editors to offer, one button each: the one `pick` chooses first, then the rest installed.
pub fn all() -> Vec<Editor> {
    let installed = installed();
    let first = pick_from(CHOICE.get().cloned().flatten().as_deref(), installed.clone(), &running_programs());
    let rest = installed.into_iter().filter(|e| Some(e) != first.as_ref());
    first.clone().into_iter().chain(rest).collect()
}

fn pick_from(choice: Option<&str>, installed: Vec<Editor>, running: &str) -> Option<Editor> {
    if let Some(choice) = choice {
        if choice.contains("{file}") {
            return Some(Editor { name: choice.split_whitespace().next().unwrap_or("editor").rsplit('/').next().unwrap_or("editor").to_string(), app: PathBuf::new(), how: How::Command(choice.to_string()) });
        }
        // by what chud calls it or what the app is called, whole or in part
        let names = |e: &Editor| [e.name.to_lowercase(), e.app.file_stem().unwrap_or_default().to_string_lossy().to_lowercase()];
        let choice = choice.to_lowercase();
        let named = installed.iter().find(|e| names(e).contains(&choice)).or_else(|| installed.iter().find(|e| names(e).iter().any(|n| n.contains(&choice))));
        if let Some(e) = named {
            return Some(e.clone());
        }
    }
    let open = installed.iter().find(|e| running.contains(&format!("{}/Contents/MacOS/", e.app.display())));
    open.or(installed.first()).cloned()
}

/// Every running program's path, one per line: an app's show up inside its bundle.
fn running_programs() -> String {
    Command::new("/bin/ps").args(["-axo", "comm="]).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

impl Editor {
    /// The program and arguments that open `file` at `line`.
    fn command(&self, file: &Path, line: u32) -> (String, Vec<String>) {
        let path = file.display().to_string();
        match &self.how {
            How::Url(scheme) => ("/usr/bin/open".into(), vec![format!("{scheme}://file{}:{line}:1", url_path(&path))]),
            How::Jetbrains => ("/usr/bin/open".into(), vec!["-na".into(), self.app.display().to_string(), "--args".into(), "--line".into(), line.to_string(), path]),
            How::Client(client) => (client.display().to_string(), vec![format!("{path}:{line}:1")]),
            How::Command(template) => {
                let filled = template.replace("{file}", &shell_quote(&path)).replace("{line}", &line.to_string()).replace("{col}", "1");
                ("/bin/sh".into(), vec!["-c".into(), filled])
            }
        }
    }

    /// Opens `file` at `line`, without waiting for the editor and without it belonging to chud:
    /// quitting chud leaves the editor alone.
    pub fn open(&self, file: &Path, line: u32) -> Result<(), String> {
        let (program, args) = self.command(file, line.max(1));
        let mut cmd = Command::new(&program);
        cmd.args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd.spawn().map_err(|e| format!("couldn't start {program}: {e}"))?;
        std::thread::spawn(move || child.wait()); // reaped, so it never lingers as a zombie
        Ok(())
    }
}

/// A file path as a URL path: `/My Code/café.rs` → `/My%20Code/caf%C3%A9.rs`.
fn url_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ed(name: &str, app: &str, how: How) -> Editor {
        Editor { name: name.into(), app: PathBuf::from(app), how }
    }

    #[test]
    fn each_kind_of_editor_is_told_the_line() {
        let file = Path::new("/Users/me/My Code/café.rs");
        let code = ed("Visual Studio Code - Insiders", "/Applications/Visual Studio Code - Insiders.app", How::Url("vscode-insiders"));
        assert_eq!(code.command(file, 42).1, ["vscode-insiders://file/Users/me/My%20Code/caf%C3%A9.rs:42:1"]);
        let idea = ed("IntelliJ IDEA", "/Applications/IntelliJ IDEA.app", How::Jetbrains);
        assert_eq!(idea.command(file, 7), ("/usr/bin/open".into(), vec!["-na".into(), "/Applications/IntelliJ IDEA.app".into(), "--args".into(), "--line".into(), "7".into(), "/Users/me/My Code/café.rs".into()]));
        let zed = ed("Zed", "/Applications/Zed.app", How::Client("/Applications/Zed.app/Contents/MacOS/cli".into()));
        assert_eq!(zed.command(file, 3).1, ["/Users/me/My Code/café.rs:3:1"]);
        let mine = ed("nvim", "", How::Command("nvim +{line} {file}".into()));
        assert_eq!(mine.command(Path::new("/tmp/it's.rs"), 9).1[1], r"nvim +9 '/tmp/it'\''s.rs'");
    }

    #[test]
    fn the_editor_you_have_open_wins_unless_you_named_one() {
        let code = ed("VS Code", "/Applications/Visual Studio Code.app", How::Url("vscode"));
        let idea = ed("IntelliJ IDEA", "/Applications/IntelliJ IDEA.app", How::Jetbrains);
        let both = || vec![code.clone(), idea.clone()];
        assert_eq!(pick_from(None, both(), "").unwrap().name, "VS Code", "nothing open: the first installed");
        let running = "/usr/sbin/cfprefsd\n/Applications/IntelliJ IDEA.app/Contents/MacOS/idea\n";
        assert_eq!(pick_from(None, both(), running).unwrap().name, "IntelliJ IDEA");
        assert_eq!(pick_from(Some("visual studio code"), both(), running).unwrap().name, "VS Code", "yours, by the app's name");
        assert_eq!(pick_from(Some("VS Code"), both(), running).unwrap().name, "VS Code", "or by chud's");
        assert_eq!(pick_from(Some("intellij"), both(), "").unwrap().name, "IntelliJ IDEA");
        assert!(matches!(pick_from(Some("echo {file}:{line}"), vec![], "").unwrap().how, How::Command(_)));
        assert_eq!(pick_from(None, vec![], ""), None);
    }

    /// What this machine would open things in: `cargo test -- --ignored --nocapture which_editor`.
    #[test]
    #[ignore]
    fn which_editor() {
        println!("installed: {:?}", installed().iter().map(|e| &e.name).collect::<Vec<_>>());
        let e = pick().expect("an editor");
        println!("picked: {} → {:?}", e.name, e.command(Path::new("/tmp/x y.rs"), 10));
    }
}
