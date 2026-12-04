use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn git(dir: &Path, args: &[&str]) -> io::Result<Output> {
    Command::new("git").arg("-C").arg(dir).args(args).output()
}

fn text(o: io::Result<Output>) -> Result<String, String> {
    match o {
        Ok(o) if o.status.success() => Ok(String::from_utf8_lossy(&o.stdout).into_owned()),
        Ok(o) => Err(String::from_utf8_lossy(&o.stderr).trim().to_string()),
        Err(e) => Err(e.to_string()),
    }
}

pub fn root(cwd: &Path) -> Result<PathBuf, String> {
    text(git(cwd, &["rev-parse", "--show-toplevel"])).map(|s| PathBuf::from(s.trim()))
}

/// (porcelain status code, path relative to root) for every changed or untracked file.
pub fn changes(root: &Path) -> Vec<(String, String)> {
    let out = text(git(root, &["status", "--porcelain", "-z", "-uall"])).unwrap_or_default();
    let mut entries = out.split('\0').filter(|e| !e.is_empty());
    let mut files = vec![];
    while let Some(e) = entries.next() {
        let (Some(code), Some(path)) = (e.get(..2), e.get(3..)) else { continue };
        if code.contains(['R', 'C']) {
            entries.next(); // -z puts the rename source in its own entry
        }
        files.push((code.to_string(), path.to_string()));
    }
    files
}

pub fn diff(root: &Path, code: &str, path: &str) -> String {
    if code == "??" {
        // --no-index exits 1 when the files differ, so take stdout regardless
        return git(root, &["diff", "--no-index", "--", "/dev/null", path])
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_else(|e| e.to_string());
    }
    text(git(root, &["diff", "HEAD", "--", path])).unwrap_or_else(|e| e)
}

pub fn commit_all(root: &Path, msg: &str) -> Result<String, String> {
    text(git(root, &["add", "-A"]))?;
    text(git(root, &["commit", "-q", "-m", msg]))?;
    text(git(root, &["log", "-1", "--format=%h %s"])).map(|s| format!("committed {}", s.trim()))
}

pub fn discard(root: &Path, code: &str, path: &str) -> Result<(), String> {
    match code {
        "??" => std::fs::remove_file(root.join(path)).map_err(|e| e.to_string()),
        c if c.starts_with('A') => text(git(root, &["rm", "-qf", "--", path])).map(drop),
        _ => text(git(root, &["restore", "--source=HEAD", "--staged", "--worktree", "--", path]))
            .map(drop),
    }
}

/// A repository at a glance, the way a prompt shows it: the branch, how far it is from its
/// upstream, and how many files are staged, changed, untracked or in conflict.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Repo {
    /// the branch, or `@` and the commit when none is checked out
    pub branch: String,
    pub ahead: u32,
    pub behind: u32,
    pub staged: u32,
    pub changed: u32,
    pub untracked: u32,
    pub conflicted: u32,
}

/// The repository `dir` is in: the nearest folder up from it holding a `.git` (a folder, or the
/// file a worktree or submodule has). Found by looking, without starting git.
pub fn find_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors().find(|d| d.join(".git").exists()).map(Path::to_path_buf)
}

/// `git status`, as a prompt would want it. Never takes the index lock (an agent's own git
/// commands need it), and gives up after a few seconds on a repository too big to look at.
pub fn look(root: &Path) -> Option<Repo> {
    let mut child = Command::new("git")
        .args(["--no-optional-locks", "-C"])
        .arg(root)
        .args(["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=normal"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = std::io::Read::read_to_end(&mut out, &mut text);
        text
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return None,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(15)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    Some(parse_status(&String::from_utf8_lossy(&reader.join().ok()?)))
}

/// Reads `git status --porcelain=v2 --branch -z`.
pub fn parse_status(text: &str) -> Repo {
    let mut repo = Repo::default();
    let mut oid = "";
    let mut entries = text.split('\0').filter(|e| !e.is_empty());
    while let Some(e) = entries.next() {
        let mut words = e.split(' ');
        match words.next() {
            Some("#") => match (words.next(), words.next()) {
                (Some("branch.oid"), Some(id)) => oid = id,
                (Some("branch.head"), Some(head)) if head != "(detached)" => repo.branch = head.to_string(),
                (Some("branch.ab"), Some(ahead)) => {
                    repo.ahead = ahead.trim_start_matches('+').parse().unwrap_or(0);
                    repo.behind = words.next().map_or(0, |b| b.trim_start_matches('-').parse().unwrap_or(0));
                }
                _ => {}
            },
            Some(kind @ ("1" | "2")) => {
                let xy = words.next().unwrap_or("..").as_bytes();
                repo.staged += (xy.first() != Some(&b'.')) as u32;
                repo.changed += (xy.get(1) != Some(&b'.')) as u32;
                if kind == "2" {
                    entries.next(); // a rename's old name comes as its own entry
                }
            }
            Some("u") => repo.conflicted += 1,
            Some("?") => repo.untracked += 1,
            _ => {}
        }
    }
    if repo.branch.is_empty() {
        repo.branch = format!("@{}", &oid[..7.min(oid.len())]);
    }
    repo
}

/// Looks at repositories in the background, one at a time, as they are asked for; a folder
/// asked for again before its turn is looked at once. Answers come back as `Event::Repo`.
pub fn watch(tx: std::sync::mpsc::Sender<crate::session::Event>) -> std::sync::mpsc::Sender<PathBuf> {
    let (ask, asked) = std::sync::mpsc::channel::<PathBuf>();
    std::thread::spawn(move || {
        while let Ok(first) = asked.recv() {
            let mut roots = vec![first];
            while let Ok(more) = asked.try_recv() {
                if !roots.contains(&more) {
                    roots.push(more);
                }
            }
            for root in roots {
                let repo = look(&root);
                if tx.send(crate::session::Event::Repo(root, repo)).is_err() {
                    return;
                }
            }
        }
    });
    ask
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_reads_like_a_prompt() {
        let out = [
            "# branch.oid 1a2b3c4d5e6f",
            "# branch.head main",
            "# branch.upstream origin/main",
            "# branch.ab +2 -1",
            "1 M. N... 100644 100644 100644 aaa bbb src/a.rs",
            "1 .M N... 100644 100644 100644 aaa bbb src/b.rs",
            "1 MM N... 100644 100644 100644 aaa bbb src/c.rs",
            "2 R. N... 100644 100644 100644 aaa bbb R100 new.rs",
            "old.rs",
            "u UU N... 100644 100644 100644 100644 aaa bbb ccc both.rs",
            "? notes.txt",
            "? scratch/",
        ]
        .join("\0");
        assert_eq!(parse_status(&out), Repo { branch: "main".into(), ahead: 2, behind: 1, staged: 3, changed: 2, untracked: 2, conflicted: 1 });
        let detached = parse_status("# branch.oid 1a2b3c4d5e6f\0# branch.head (detached)\0");
        assert_eq!(detached, Repo { branch: "@1a2b3c4".into(), ..Repo::default() });
    }

    #[test]
    fn a_real_repository_is_found_and_read() {
        let dir = std::env::temp_dir().join(format!("chud-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src/deep")).unwrap();
        let sh = |cmd: &str| Command::new("sh").arg("-c").arg(cmd).current_dir(&dir).output().unwrap();
        sh("git init -q -b trunk && git config user.email t@t && git config user.name t && echo a > a && git add a && git commit -qm a && echo b > b && echo d > src/deep/d && echo c >> a");
        let root = find_root(&dir.join("src/deep")).unwrap();
        assert_eq!(root.canonicalize().unwrap(), dir.canonicalize().unwrap());
        let repo = look(&root).unwrap();
        assert_eq!((repo.branch.as_str(), repo.changed, repo.untracked), ("trunk", 1, 2), "a changed; b and src/ untracked");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
