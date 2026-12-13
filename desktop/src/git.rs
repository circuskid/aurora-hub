// What the reporter reads from git: it only reads, never changes a repository.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

use chrono::{DateTime, Utc};

use crate::text::{iso, limit};

/// git's output, or None when it fails (not a checkout, no such commit).
pub fn run(dir: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    cmd.stdin(Stdio::null()).stderr(Stdio::null());
    crate::child::plain(&mut cmd);
    no_window(&mut cmd);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A console program started from a windowed one opens a console window on
/// Windows, once a minute: this keeps it hidden.
pub fn no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// The main checkout, from any folder of it or of one of its worktrees.
pub fn resolve_repo(path: &Path) -> Option<PathBuf> {
    let common = run(
        path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    Path::new(common.trim()).parent().map(Path::to_path_buf)
}

/// A branch name against one of `privateBranches`' patterns: `*` stands for
/// any run of characters (`/` included), `?` for one, and the rest is taken
/// as it is, case counting, as git names branches. hub-reporter.ps1's
/// Test-BranchPattern reads them the same way.
pub fn branch_matches(branch: &str, pattern: &str) -> bool {
    let re = regex::escape(pattern)
        .replace(r"\*", ".*")
        .replace(r"\?", ".");
    regex::Regex::new(&format!("^(?:{re})$")).is_ok_and(|r| r.is_match(branch))
}

/// The branch a git folder's HEAD names (None when detached), read from the
/// file rather than by starting git, for the hook's sake.
pub fn head_branch(git_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let line = text.lines().next()?;
    let branch = line
        .strip_prefix("ref:")?
        .trim()
        .strip_prefix("refs/heads/")?;
    Some(branch.trim().to_string())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: Option<String>,
}

/// The worktrees other than the main checkout: each is a task.
pub fn worktrees(repo: &Path) -> Vec<Worktree> {
    parse_worktrees(&run(repo, &["worktree", "list", "--porcelain"]).unwrap_or_default())
}

pub fn parse_worktrees(porcelain: &str) -> Vec<Worktree> {
    let mut list = Vec::new();
    let mut current: Option<Worktree> = None;
    for line in porcelain.lines().chain(std::iter::once("")) {
        if let Some(path) = line.strip_prefix("worktree ") {
            current = Some(Worktree {
                path: PathBuf::from(path),
                branch: None,
            });
        } else if let (Some(branch), Some(w)) =
            (line.strip_prefix("branch refs/heads/"), current.as_mut())
        {
            w.branch = Some(branch.to_string());
        } else if line.is_empty()
            && let Some(w) = current.take()
        {
            list.push(w);
        }
    }
    // The first one is the main checkout.
    if !list.is_empty() {
        list.remove(0);
    }
    list
}

/// True when one of the checkout's remotes is that GitHub repository (a clone
/// of it, not a fork alone and not another project).
pub fn is_clone_of(path: &Path, slug: &str) -> bool {
    run(path, &["remote", "-v"]).is_some_and(|r| remotes_match(&r, slug))
}

pub fn remotes_match(remotes: &str, slug: &str) -> bool {
    let pattern = format!(r"(?i)github\.com[:/]+{}(\.git)?/?\s", regex::escape(slug));
    let re = regex::Regex::new(&pattern).expect("an escaped slug is a valid pattern");
    remotes.lines().any(|l| re.is_match(&format!("{l}\n")))
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskInfo {
    pub name: String,
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_commit_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parents: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ahead: Option<u64>,
    pub changed_files: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_change_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_at: Option<String>,
    /// Its branch's remote branch: `set`, `gone` (deleted there, as after a
    /// merge) or `none` (never pushed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upstream: Option<&'static str>,
    /// Commits not on its remote branch, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unpushed: Option<u64>,
    /// The agent rule files main changed since this worktree left it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules_behind: Option<Vec<String>>,
    /// The files it changes that exist on main: the Hub tells two people
    /// changing the same file (docs/reporter.md, "Collisions").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sessions: Option<Vec<crate::sessions::Session>>,
}

/// The files that tell an agent how to work in the Aurora checkout: what the
/// reporter compares with main, by path only.
pub const RULE_PATHS: [&str; 4] = ["AGENTS.md", "CLAUDE.md", "CONTRIBUTING.md", ".claude"];
/// At most this many of them are named.
pub const MAX_RULES: usize = 10;

/// The rule files `base` changed since the checkout at `dir` left it (their
/// merge base): what its agent doesn't follow yet. None when `base` is unknown.
pub fn rules_behind(dir: &Path, base: &str) -> Option<Vec<String>> {
    let range = format!("HEAD...{base}");
    let mut args = vec!["diff", "--name-only", "-z", &range, "--"];
    args.extend(RULE_PATHS);
    let out = run(dir, &args)?;
    Some(
        out.split('\0')
            .filter(|p| !p.is_empty())
            .take(MAX_RULES)
            .map(limit)
            .collect(),
    )
}

/// At most this many changed paths are sent (the Hub's MAX_PATHS).
pub const MAX_PATHS: usize = 300;

/// The files a task changes that main had when it left main (their merge
/// base): changed, deleted or renamed away, committed or not. A new file, or
/// one outside the repository, is never named. One `git diff` against the
/// merge base, which reads the working tree too; renames count as their old
/// path (`--no-renames`: the file someone else may be editing). At most
/// MAX_PATHS. None when `base` is unknown.
pub fn changed_paths(dir: &Path, base: &str) -> Option<Vec<String>> {
    let fork = run(dir, &["merge-base", base, "HEAD"])?;
    let out = run(
        dir,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--diff-filter=MDT",
            fork.trim(),
        ],
    )?;
    Some(
        out.split('\0')
            .filter(|p| !p.is_empty())
            .take(MAX_PATHS)
            .map(String::from)
            .collect(),
    )
}

/// Its remote branch's state, and the commits that are on no remote.
///
/// A task's branch made from `origin/main` follows it (git's default) until
/// its first `git push -u`: following the branch `base` names is not having
/// a remote branch of its own, so `none`. A followed branch that no longer
/// resolves was deleted there (after a merge, and a fetch that pruned it):
/// `gone`, whose commits are not counted. Otherwise `set`. Commits are counted
/// against every remote-tracking branch, so a branch pushed without `-u`
/// holds none.
pub fn upstream(dir: &Path, branch: &str, base: &str) -> (&'static str, Option<u64>) {
    let key = format!("branch.{branch}.merge");
    let merge = run(dir, &["config", "--get", &key]).map(|m| m.trim().to_string());
    let base_branch = base.rsplit('/').next().unwrap_or(base);
    let state = match merge.as_deref() {
        None => "none",
        Some(m) if m.strip_prefix("refs/heads/") == Some(base_branch) => "none",
        Some(_) if run(dir, &["rev-parse", "--verify", "--quiet", "@{upstream}"]).is_some() => {
            "set"
        }
        Some(_) => "gone",
    };
    if state == "gone" {
        return (state, None);
    }
    let count = run(dir, &["rev-list", "--count", "HEAD", "--not", "--remotes"])
        .and_then(|s| s.trim().parse().ok());
    (state, count)
}

/// One task: names, times and counts, the agent rule files behind main, and
/// the files it changes that main has; no other path, no code.
pub fn task_info(w: &Worktree, base: &str, agent_dir: &Path) -> TaskInfo {
    let path = &w.path;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut task = TaskInfo {
        name: name.clone(),
        branch: w.branch.as_deref().map(limit),
        ..Default::default()
    };

    // Time, commit, parents and subject: a review checkout holds the PR's head commit.
    if let Some(log) = run(path, &["log", "-1", "--format=%cI%x1f%H%x1f%P%x1f%s"]) {
        let first = log.lines().next().unwrap_or_default();
        let parts: Vec<&str> = first.splitn(4, '\u{1f}').collect();
        task.last_commit_at = parts
            .first()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
            .map(|t| iso(t.with_timezone(&Utc)));
        task.head = parts
            .get(1)
            .filter(|h| !h.is_empty())
            .map(|h| h.to_string());
        task.parents = parts.get(2).filter(|p| !p.is_empty()).map(|p| {
            p.split(' ')
                .filter(|x| !x.is_empty())
                .take(4)
                .map(String::from)
                .collect()
        });
        task.last_commit = parts.get(3).map(|s| limit(s));
    }

    let range = format!("{base}..HEAD");
    task.ahead = run(path, &["rev-list", "--count", &range]).and_then(|s| s.trim().parse().ok());
    if let Some(branch) = &w.branch {
        let (state, unpushed) = upstream(path, branch, base);
        task.upstream = Some(state);
        task.unpushed = unpushed;
    }
    task.rules_behind = rules_behind(path, base);

    let files = changed_files(
        &run(
            path,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        )
        .unwrap_or_default(),
    );
    task.changed_files = files.len() as u64;
    task.paths = changed_paths(path, base);
    task.last_change_at = files
        .iter()
        .take(500)
        .filter_map(|f| {
            let meta = std::fs::metadata(path.join(f)).ok()?;
            meta.is_file().then(|| meta.modified().ok()).flatten()
        })
        .max()
        .map(|t| iso(t.into()));

    // The Claude Code hook's mark, when installed.
    task.agent_at = modified(&agent_dir.join(&name)).map(iso);
    task
}

/// The paths `git status --porcelain=v1 -z` lists (with -z: no quoting;
/// a rename gives "R  new\0old").
pub fn changed_files(raw: &str) -> Vec<String> {
    let tokens: Vec<&str> = raw.split('\0').collect();
    let mut files = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let t = tokens[i];
        let b = t.as_bytes();
        if b.len() >= 4 && b[2] == b' ' {
            files.push(t[3..].to_string());
            if b[0] == b'R' || b[0] == b'C' {
                i += 1;
            }
        }
        i += 1;
    }
    files
}

pub fn modified(path: &Path) -> Option<DateTime<Utc>> {
    std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()
        .map(|t: SystemTime| t.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_patterns() {
        for (branch, pattern, matches) in [
            ("notes/chat", "notes/*", true),
            ("notes/deep/chat", "notes/*", true),
            ("mine", "mine", true),
            ("v1", "v?", true),
            ("feat/notes/chat", "notes/*", false),
            ("Notes/chat", "notes/*", false),
            ("mine-too", "mine", false),
            ("v1x2", "v1.2", false),
            ("v12", "v?", false),
        ] {
            assert_eq!(
                branch_matches(branch, pattern),
                matches,
                "{branch} against {pattern}"
            );
        }
    }

    #[test]
    fn head_branches() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        assert_eq!(head_branch(d), None);
        std::fs::write(d.join("HEAD"), "ref: refs/heads/notes/chat\n").unwrap();
        assert_eq!(head_branch(d).as_deref(), Some("notes/chat"));
        std::fs::write(d.join("HEAD"), "0123456789abcdef0123456789abcdef01234567\n").unwrap();
        assert_eq!(head_branch(d), None);
    }

    #[test]
    fn worktrees_skip_the_main_checkout() {
        let out = "worktree /src/aurora\nHEAD abc\nbranch refs/heads/main\n\nworktree /src/work/avatar-gaze\nHEAD def\nbranch refs/heads/feat/avatar-gaze\n\nworktree /src/work/release\nHEAD 123\ndetached\n";
        let list = parse_worktrees(out);
        assert_eq!(
            list,
            vec![
                Worktree {
                    path: "/src/work/avatar-gaze".into(),
                    branch: Some("feat/avatar-gaze".into())
                },
                Worktree {
                    path: "/src/work/release".into(),
                    branch: None
                },
            ]
        );
    }

    #[test]
    fn changed_files_follow_renames() {
        let raw = " M src/a.rs\0R  new.rs\0old.rs\0?? notes.md\0";
        assert_eq!(changed_files(raw), vec!["src/a.rs", "new.rs", "notes.md"]);
        assert!(changed_files("").is_empty());
    }

    #[test]
    fn remotes_name_the_repository() {
        let slug = "Aurora-Viewer/Aurora-Viewer";
        assert!(remotes_match(
            "origin\tgit@github.com:aurora-viewer/aurora-viewer.git (fetch)",
            slug
        ));
        assert!(remotes_match(
            "upstream\thttps://github.com/Aurora-Viewer/Aurora-Viewer (fetch)",
            slug
        ));
        assert!(!remotes_match(
            "origin\thttps://github.com/someone/Aurora-Viewer.git (fetch)",
            slug
        ));
        assert!(!remotes_match(
            "origin\thttps://github.com/Aurora-Viewer/Aurora-Viewer-fork.git (fetch)",
            slug
        ));
    }

    #[test]
    fn reads_a_real_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("aurora");
        let git = |d: &Path, args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(d)
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "dev@example.org"]);
        git(&repo, &["config", "user.name", "Dev"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "Start"]);
        let wt = dir.path().join("work").join("avatar-gaze");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat/avatar-gaze",
                wt.to_str().unwrap(),
            ],
        );
        git(
            &wt,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "Gaze follows the camera",
            ],
        );
        std::fs::write(wt.join("notes.md"), "x").unwrap();

        assert_eq!(
            resolve_repo(&wt).unwrap().canonicalize().unwrap(),
            repo.canonicalize().unwrap()
        );
        let list = worktrees(&repo);
        assert_eq!(list.len(), 1);
        let t = task_info(&list[0], "main", &dir.path().join("agent"));
        assert_eq!(t.name, "avatar-gaze");
        assert_eq!(t.branch.as_deref(), Some("feat/avatar-gaze"));
        assert_eq!(t.last_commit.as_deref(), Some("Gaze follows the camera"));
        assert_eq!(t.ahead, Some(1));
        assert_eq!(t.changed_files, 1);
        assert!(t.last_change_at.is_some());
        assert_eq!(t.head.as_ref().map(String::len), Some(40));
        assert_eq!(t.parents.as_ref().map(Vec::len), Some(1));
        assert!(t.agent_at.is_none());
        assert_eq!(t.upstream, Some("none"));
        // No remote at all: every commit is on this PC alone.
        assert_eq!(t.unpushed, Some(2));
        assert_eq!(t.rules_behind, Some(vec![]));
        // notes.md is new: main doesn't have it.
        assert_eq!(t.paths, Some(vec![]));
    }

    #[test]
    fn names_the_files_a_task_changes_that_main_has() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("aurora");
        let git = |d: &Path, args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(d)
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        std::fs::create_dir_all(repo.join("src")).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "dev@example.org"]);
        git(&repo, &["config", "user.name", "Dev"]);
        for f in [
            "src/hud.rs",
            "src/ui.rs",
            "src/net.rs",
            "src/old.rs",
            "src/staged.rs",
            ":!odd",
            "README.md",
        ] {
            std::fs::write(repo.join(f), "a").unwrap();
        }
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "Start"]);
        let wt = dir.path().join("work").join("hud");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "fix/hud",
                wt.to_str().unwrap(),
            ],
        );
        // Committed: one changed, one new, one renamed; uncommitted: one changed, one staged,
        // one deleted, one new, and one whose name looks like pathspec magic.
        std::fs::write(wt.join("src/hud.rs"), "b").unwrap();
        std::fs::write(wt.join("src/new.rs"), "b").unwrap();
        git(&wt, &["mv", "src/old.rs", "src/renamed.rs"]);
        git(&wt, &["add", "-A"]);
        git(&wt, &["commit", "-q", "-m", "Scale"]);
        std::fs::write(wt.join("src/ui.rs"), "b").unwrap();
        std::fs::write(wt.join("src/staged.rs"), "b").unwrap();
        git(&wt, &["add", "src/staged.rs"]);
        std::fs::write(wt.join(":!odd"), "b").unwrap();
        std::fs::remove_file(wt.join("README.md")).unwrap();
        std::fs::write(wt.join("scratch.txt"), "b").unwrap();
        // main moves on: its own changes are not the task's.
        std::fs::write(repo.join("src/net.rs"), "b").unwrap();
        git(&repo, &["commit", "-q", "-am", "Net"]);

        let list = worktrees(&repo);
        let t = task_info(
            list.iter().find(|w| w.path.ends_with("hud")).unwrap(),
            "main",
            &dir.path().join("agent"),
        );
        assert_eq!(
            t.paths,
            Some(
                [
                    ":!odd",
                    "README.md",
                    "src/hud.rs",
                    "src/old.rs",
                    "src/staged.rs",
                    "src/ui.rs"
                ]
                .map(String::from)
                .to_vec()
            )
        );
        assert!(changed_paths(&wt, "no-such-branch").is_none());
    }

    #[test]
    fn tells_unpushed_work_and_rules_main_changed() {
        let dir = tempfile::tempdir().unwrap();
        let git = |d: &Path, args: &[&str]| {
            let ok = Command::new("git")
                .arg("-C")
                .arg(d)
                .args(args)
                .output()
                .unwrap()
                .status
                .success();
            assert!(ok, "git {args:?}");
        };
        let remote = dir.path().join("remote.git");
        let repo = dir.path().join("aurora");
        std::fs::create_dir(&repo).unwrap();
        git(
            dir.path(),
            &["init", "-q", "--bare", remote.to_str().unwrap()],
        );
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "dev@example.org"]);
        git(&repo, &["config", "user.name", "Dev"]);
        std::fs::write(repo.join("AGENTS.md"), "v1").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "Start"]);
        git(
            &repo,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        git(&repo, &["push", "-q", "-u", "origin", "main"]);
        let wt = dir.path().join("work").join("chat-fix");
        let path = wt.to_str().unwrap();
        git(&repo, &["worktree", "add", "-q", "-b", "fix/chat", path]);
        git(&wt, &["push", "-q", "-u", "origin", "HEAD"]);
        git(&wt, &["commit", "-q", "--allow-empty", "-m", "One"]);
        git(&wt, &["commit", "-q", "--allow-empty", "-m", "Two"]);
        assert_eq!(upstream(&wt, "fix/chat", "origin/main"), ("set", Some(2)));

        // Made from origin/main as new-task.ps1 does: it follows main, which is no remote branch of its own.
        git(&repo, &["fetch", "-q", "origin"]);
        let fresh = dir.path().join("work").join("fresh");
        let fresh_path = fresh.to_str().unwrap();
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "--track",
                "-b",
                "feat/fresh",
                fresh_path,
                "origin/main",
            ],
        );
        git(
            &fresh,
            &["commit", "-q", "--allow-empty", "-m", "Local only"],
        );
        assert_eq!(
            upstream(&fresh, "feat/fresh", "origin/main"),
            ("none", Some(1))
        );
        // Pushed without -u: still following main, but nothing is on this PC alone.
        git(&fresh, &["push", "-q", "origin", "HEAD:feat/fresh"]);
        git(&repo, &["fetch", "-q", "origin"]);
        assert_eq!(
            upstream(&fresh, "feat/fresh", "origin/main"),
            ("none", Some(0))
        );

        // main's rules change after the task left it, as does a file that isn't one.
        std::fs::write(repo.join("AGENTS.md"), "v2").unwrap();
        std::fs::create_dir_all(repo.join(".claude/hooks")).unwrap();
        std::fs::write(repo.join(".claude/hooks/rules.sh"), "x").unwrap();
        std::fs::write(repo.join("README.md"), "x").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "New rules"]);
        assert_eq!(
            rules_behind(&wt, "main"),
            Some(vec![
                ".claude/hooks/rules.sh".to_string(),
                "AGENTS.md".to_string()
            ])
        );
        // The task's own change to a rule file is not main's.
        assert_eq!(rules_behind(&repo, "main"), Some(vec![]));
        assert_eq!(rules_behind(&wt, "no-such-branch"), None);

        // Its remote branch deleted, as after a merge: gone, not "never pushed".
        git(&repo, &["push", "-q", "origin", "--delete", "fix/chat"]);
        git(&repo, &["fetch", "-q", "--prune"]);
        assert_eq!(upstream(&wt, "fix/chat", "origin/main"), ("gone", None));
    }
}
