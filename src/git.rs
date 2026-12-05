use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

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

/// Every changed or untracked file, with its porcelain status code (` M`, `??`).
pub fn changes(root: &Path) -> Vec<Change> {
    let out = text(git(root, &["status", "--porcelain", "-z", "-uall"])).unwrap_or_default();
    let mut entries = out.split('\0').filter(|e| !e.is_empty());
    let mut files = vec![];
    while let Some(e) = entries.next() {
        let (Some(code), Some(path)) = (e.get(..2), e.get(3..)) else { continue };
        if code.contains(['R', 'C']) {
            entries.next(); // -z puts the rename source in its own entry
        }
        files.push(Change { code: code.to_string(), path: path.to_string(), ..Change::default() });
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

/// Runs git in `root`, reading the index `index` instead of the repository's own if given, and
/// gives up after `secs` on a repository too big to work on in time. What it printed, or why not.
fn run(root: &Path, args: &[&str], index: Option<&Path>, secs: u64) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new("git");
    cmd.arg("--no-optional-locks").arg("-C").arg(root).args(args);
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    let mut child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| e.to_string())?;
    let (mut out, mut err) = (child.stdout.take().ok_or("no output")?, child.stderr.take().ok_or("no output")?);
    let reader = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = std::io::Read::read_to_end(&mut out, &mut text);
        text
    });
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => {
                let mut text = String::new();
                let _ = std::io::Read::read_to_string(&mut err, &mut text);
                return Err(text.trim().lines().next().unwrap_or("git failed").to_string());
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("git took longer than {secs}s"));
            }
        }
    }
    reader.join().map_err(|_| "git's output was lost".to_string())
}

/// `git status`, as a prompt would want it. Never takes the index lock (an agent's own git
/// commands need it), and gives up after a few seconds on a repository too big to look at.
pub fn look(root: &Path) -> Option<Repo> {
    let out = run(root, &["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=normal"], None, 3).ok()?;
    Some(parse_status(&String::from_utf8_lossy(&out)))
}

/// The whole working tree as `git add -A` would stage it, as a tree id: what an agent's turn is
/// measured from and to. Works on a copy of the index, so it never takes the index lock or
/// changes what you have staged, and the copy's file stats spare git re-reading unchanged files
/// (a few milliseconds on a thousand-file repository). The tree is kept the way git keeps any
/// object until a gc, which is long after anyone reviews a turn.
/// ponytail: a large file that isn't ignored is hashed again each turn it changes.
pub fn snapshot(root: &Path) -> Result<String, String> {
    static COPIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let index = String::from_utf8_lossy(&run(root, &["rev-parse", "--path-format=absolute", "--git-path", "index"], None, 3)?).trim().to_string();
    let n = COPIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let copy = std::env::temp_dir().join(format!("chud-index-{}-{n}", std::process::id()));
    let _ = std::fs::copy(&index, &copy); // a repository with nothing staged yet has none: git starts one
    let tree = run(root, &["add", "-A"], Some(&copy), 10).and_then(|_| run(root, &["write-tree"], Some(&copy), 3));
    let _ = std::fs::remove_file(&copy);
    Ok(String::from_utf8_lossy(&tree?).trim().to_string())
}

/// A file a turn changed: how (`M`, `A`, `D`, `R`), where, and by how many lines.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Change {
    pub code: String,
    pub path: String,
    /// where a renamed file was
    pub old: Option<String>,
    /// None for a binary file, or a change not counted
    pub added: Option<u32>,
    pub removed: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stat {
    pub files: usize,
    pub added: u32,
    pub removed: u32,
}

impl Stat {
    pub fn of(changes: &[Change]) -> Stat {
        Stat { files: changes.len(), added: changes.iter().filter_map(|c| c.added).sum(), removed: changes.iter().filter_map(|c| c.removed).sum() }
    }
}

/// What changed between two trees, renames followed.
pub fn changes_between(root: &Path, before: &str, after: &str) -> Result<Vec<Change>, String> {
    let names = run(root, &["diff", "--name-status", "-z", "-M", before, after], None, 5)?;
    let counts = run(root, &["diff", "--numstat", "-z", "-M", before, after], None, 5)?;
    Ok(parse_changes(&String::from_utf8_lossy(&names), &String::from_utf8_lossy(&counts)))
}

/// Reads `git diff --name-status -z` and `--numstat -z` for the same two trees.
fn parse_changes(names: &str, counts: &str) -> Vec<Change> {
    let mut files = vec![];
    let mut e = names.split('\0').filter(|e| !e.is_empty());
    while let Some(code) = e.next() {
        let Some(first) = e.next() else { break };
        let (old, path) = match code.starts_with(['R', 'C']) {
            true => (Some(first.to_string()), e.next().unwrap_or(first).to_string()),
            false => (None, first.to_string()),
        };
        files.push(Change { code: code[..1].to_string(), path, old, added: None, removed: None });
    }
    // numstat: `added<TAB>removed<TAB>path`, or for a rename `added<TAB>removed<TAB>` then the
    // two paths as their own entries; `-` for both counts on a binary file
    let mut e = counts.split('\0');
    while let Some(entry) = e.next() {
        let mut parts = entry.splitn(3, '\t');
        let (Some(a), Some(r), Some(path)) = (parts.next(), parts.next(), parts.next()) else { continue };
        let path = if path.is_empty() { e.nth(1).unwrap_or_default() } else { path };
        if let Some(f) = files.iter_mut().find(|f| f.path == path) {
            (f.added, f.removed) = (a.parse().ok(), r.parse().ok());
        }
    }
    files
}

/// A row of a unified diff, with where it sits in the files.
#[derive(Clone, Debug, PartialEq)]
pub struct DiffLine {
    pub text: String,
    /// the line in the new file (added and unchanged rows) and in the old one (removed and
    /// unchanged rows)
    pub new: Option<u32>,
    pub old: Option<u32>,
    /// the new file's line a click on this row opens: a removed row opens where it was removed
    pub at: Option<u32>,
}

/// Reads a unified diff, numbering each row from its hunk's `@@ -a,b +c,d @@` header.
pub fn parse_diff(text: &str) -> Vec<DiffLine> {
    let (mut new, mut old, mut in_hunk) = (0u32, 0u32, false);
    let num = |part: Option<&str>| part.and_then(|p| p[1..].split(',').next()?.parse::<u32>().ok()).unwrap_or(0);
    text.lines()
        .map(|l| {
            let row = |new: Option<u32>, old: Option<u32>, at: Option<u32>| DiffLine { text: l.to_string(), new, old, at };
            if l.starts_with("diff ") {
                in_hunk = false;
                return row(None, None, None);
            }
            if l.starts_with("@@") {
                let mut parts = l.split(' ');
                (old, new, in_hunk) = (num(parts.nth(1)), num(parts.next()), true);
                return row(None, None, Some(new.max(1)));
            }
            if !in_hunk {
                return row(None, None, None); // index, ---, +++, rename from…
            }
            match l.as_bytes().first() {
                Some(b'+') => {
                    new += 1;
                    row(Some(new - 1), None, Some(new - 1))
                }
                Some(b'-') => {
                    old += 1;
                    row(None, Some(old - 1), Some(new.max(1)))
                }
                Some(b'\\') => row(None, None, None), // \ No newline at end of file
                _ => {
                    (new, old) = (new + 1, old + 1);
                    row(Some(new - 1), Some(old - 1), Some(new - 1))
                }
            }
        })
        .collect()
}

/// One file's changes between two trees, as a unified diff.
pub fn diff_between(root: &Path, before: &str, after: &str, c: &Change) -> String {
    let mut args = vec!["diff", "-M", before, after, "--"];
    args.extend(c.old.as_deref());
    args.push(&c.path);
    match run(root, &args, None, 5) {
        Ok(out) => String::from_utf8_lossy(&out).into_owned(),
        Err(e) => e,
    }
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

    /// A scratch repository, removed when dropped.
    struct Scratch(PathBuf);
    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir = std::env::temp_dir().join(format!("chud-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
        fn sh(&self, cmd: &str) {
            let out = Command::new("sh").arg("-c").arg(cmd).current_dir(&self.0).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
            assert!(out.status.success(), "{cmd}: {}", String::from_utf8_lossy(&out.stderr));
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_turn_is_everything_it_changed_committed_or_not() {
        let r = Scratch::new("turn");
        r.sh("git init -q -b main && printf 'a\\nb\\nc\\n' > keep.rs && printf 'old name\\n' > old.rs && printf 'x\\n' > staged.rs && git add -A && git commit -qm base && echo mine > mine.rs && git add staged.rs");
        let staged_before = std::fs::read(r.0.join(".git/index")).unwrap();
        let before = snapshot(&r.0).unwrap();
        assert_eq!(std::fs::read(r.0.join(".git/index")).unwrap(), staged_before, "what you staged is left alone");
        // the agent: edits and commits one file, edits another, renames one, adds a text and a binary file
        r.sh("printf 'a\\nB\\nc\\nd\\n' > keep.rs && git commit -qam 'agent commits' && git mv old.rs new.rs && printf 'y\\n' >> staged.rs && printf 'fresh\\n' > fresh.rs && printf '\\000\\001' > blob.bin");
        let after = snapshot(&r.0).unwrap();
        let changes = changes_between(&r.0, &before, &after).unwrap();
        let by = |p: &str| changes.iter().find(|c| c.path == p).cloned().unwrap_or_else(|| panic!("{p} missing from {changes:?}"));
        assert_eq!((by("keep.rs").code.as_str(), by("keep.rs").added, by("keep.rs").removed), ("M", Some(2), Some(1)), "committed by the agent, still its change");
        assert_eq!((by("new.rs").code.as_str(), by("new.rs").old.as_deref()), ("R", Some("old.rs")));
        assert_eq!((by("fresh.rs").code.as_str(), by("fresh.rs").added), ("A", Some(1)), "a file it created, never added");
        assert_eq!((by("blob.bin").added, by("blob.bin").removed), (None, None), "binary: no line counts");
        assert_eq!(by("staged.rs").added, Some(1));
        assert!(changes.iter().all(|c| c.path != "mine.rs"), "untouched during the turn");
        assert_eq!(Stat::of(&changes), Stat { files: 5, added: 4, removed: 1 }, "2 + 1 + 1, and a rename adds none");
        assert!(diff_between(&r.0, &before, &after, &by("new.rs")).contains("rename from old.rs"));
        assert!(diff_between(&r.0, &before, &after, &by("keep.rs")).contains("+B"));
    }

    #[test]
    fn a_repository_with_no_commits_and_a_worktree_both_work() {
        let r = Scratch::new("fresh");
        r.sh("git init -q -b main");
        let before = snapshot(&r.0).unwrap();
        r.sh("echo hi > a.txt");
        let after = snapshot(&r.0).unwrap();
        assert_eq!(changes_between(&r.0, &before, &after).unwrap().len(), 1);
        r.sh("git add -A && git commit -qm one && git worktree add -q ../chud-wt-$PPID -b side");
        let wt = r.0.parent().unwrap().join(format!("chud-wt-{}", std::process::id()));
        let wt = Scratch(if wt.exists() { wt } else { std::fs::read_dir(r.0.parent().unwrap()).unwrap().flatten().map(|e| e.path()).find(|p| p.to_string_lossy().contains("chud-wt-")).unwrap() });
        let before = snapshot(&wt.0).unwrap();
        wt.sh("echo there >> a.txt");
        let after = snapshot(&wt.0).unwrap();
        assert_eq!(changes_between(&wt.0, &before, &after).unwrap()[0].path, "a.txt", "a linked worktree's own index");
        r.sh(&format!("git worktree remove --force {}", wt.0.display()));
    }

    #[test]
    fn every_row_knows_its_line() {
        let text = "diff --git a/x.rs b/x.rs\nindex 1..2 100644\n--- a/x.rs\n+++ b/x.rs\n@@ -10,4 +10,5 @@ fn main() {\n keep\n-gone\n--- a removed line that looks like a header\n+new one\n+new two\n same\n\\ No newline at end of file\n";
        let rows = parse_diff(text);
        let at = |k: usize| (rows[k].new, rows[k].old, rows[k].at);
        assert_eq!((0..4).map(at).collect::<Vec<_>>(), vec![(None, None, None); 4], "the file's header");
        assert_eq!(at(4), (None, None, Some(10)), "a hunk opens at its first line");
        assert_eq!(at(5), (Some(10), Some(10), Some(10)));
        assert_eq!(at(6), (None, Some(11), Some(11)), "a removed row opens where it was removed");
        assert_eq!(at(7), (None, Some(12), Some(11)), "inside a hunk, --- is a removed line");
        assert_eq!((at(8), at(9)), ((Some(11), None, Some(11)), (Some(12), None, Some(12))));
        assert_eq!(at(10), (Some(13), Some(13), Some(13)));
        assert_eq!(at(11), (None, None, None));
        assert_eq!(parse_diff("@@ -0,0 +1 @@\n+only\n")[1].at, Some(1), "a new file, one line");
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
