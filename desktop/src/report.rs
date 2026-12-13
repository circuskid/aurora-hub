// What a report holds: the tasks (worktrees) of one PC, as hub-reporter.ps1
// built it (src/work/report.ts on the Hub reads it), and what only the app
// sends: each task's remote branch and the agent rules main changed since it,
// the main checkout's too, and whether Claude's hook is on.

use std::path::Path;

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::config::{Config, Paths};
use crate::git::{self, TaskInfo};
use crate::sessions::{self, Session};

/// The Hub takes at most this many tasks per PC: the most recently active ones go.
pub const MAX_TASKS: usize = 100;
/// The changed paths a report sends at most, all its tasks together (collisions).
pub const MAX_REPORT_PATHS: usize = 3000;

/// Sent as the report's version: the Hub shows which reporter a PC runs.
pub const VERSION: &str = concat!("app-", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub machine: String,
    pub version: String,
    pub tasks: Vec<TaskInfo>,
    pub sessions: Vec<Session>,
    /// Claude Code's hook: `on`, `partial` or `off` (crate::hook::state).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hook: Option<&'static str>,
    /// The agent rules main changed since the main checkout left it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules_behind: Option<Vec<String>>,
}

impl Report {
    pub fn empty(machine: &str) -> Self {
        Self {
            machine: machine.to_string(),
            version: VERSION.to_string(),
            tasks: Vec::new(),
            sessions: Vec::new(),
            hook: None,
            rules_behind: None,
        }
    }
}

/// The report for this PC. Nothing from a checkout of anything but the Hub's
/// repository (`slug`): an empty report, which clears what was sent before.
pub fn build(config: &Config, paths: &Paths, slug: &str, now: DateTime<Utc>) -> Report {
    let repo = Path::new(&config.repo);
    if !git::is_clone_of(repo, slug) {
        return Report::empty(&config.machine);
    }
    let mut tasks: Vec<TaskInfo> = git::worktrees(repo)
        .iter()
        // A worktree on no branch (a release build, a detached checkout) is not a task.
        .filter(|w| w.branch.is_some() && w.path.exists())
        // Nor is work its person keeps off the Hub.
        .filter(|w| !config.is_private(&w.path, w.branch.as_deref()))
        .map(|w| git::task_info(w, config.base(), &paths.agent_dir()))
        .collect();
    let mut by_place = sessions::by_place(&sessions::read(&paths.session_dir(), now));
    for t in &mut tasks {
        if let Some(list) = by_place.remove(&t.name) {
            t.sessions = Some(list);
        }
    }
    // Newest activity first, then cut to what the Hub takes.
    tasks.sort_by_cached_key(|t| std::cmp::Reverse(last_activity(t)));
    tasks.truncate(MAX_TASKS);
    // The changed paths of the most recently active first, MAX_REPORT_PATHS in all: a report stays well within the Hub's body limit.
    let mut left = MAX_REPORT_PATHS;
    for t in &mut tasks {
        if let Some(p) = &mut t.paths {
            p.truncate(left);
            left -= p.len();
        }
    }
    // The checkout's own sessions, unless it is private too.
    let main = by_place.remove("").unwrap_or_default();
    let main_private = config.is_private(repo, git::head_branch(&repo.join(".git")).as_deref());
    Report {
        machine: config.machine.clone(),
        version: VERSION.to_string(),
        tasks,
        sessions: if main_private { Vec::new() } else { main },
        hook: crate::hook::state(&crate::hook::claude_settings_file()),
        rules_behind: git::rules_behind(repo, config.base()),
    }
}

/// The task's latest time: a change, a commit, the agent, a session. All are
/// the same ISO form, so they compare as text.
fn last_activity(t: &TaskInfo) -> String {
    [&t.last_change_at, &t.last_commit_at, &t.agent_at]
        .into_iter()
        .flatten()
        .cloned()
        .chain(t.sessions.iter().flatten().map(|s| s.last_at.clone()))
        .max()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(d: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .arg("-C")
            .arg(d)
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn reports_the_worktrees_with_their_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("aurora");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "dev@example.org"]);
        git(&repo, &["config", "user.name", "Dev"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "Start"]);
        git(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                "https://github.com/Aurora-Viewer/Aurora-Viewer.git",
            ],
        );
        for name in ["avatar-gaze", "chat-fix"] {
            let wt = dir.path().join("work").join(name);
            git(
                &repo,
                &[
                    "worktree",
                    "add",
                    "-q",
                    "-b",
                    &format!("feat/{name}"),
                    wt.to_str().unwrap(),
                ],
            );
        }
        let detached = dir.path().join("work").join("release");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                detached.to_str().unwrap(),
            ],
        );

        let paths = Paths::new(dir.path().join("settings"));
        std::fs::create_dir_all(paths.session_dir()).unwrap();
        let now = Utc::now();
        // A minute after the commits: the task with a session is the most recent.
        let at = crate::text::iso(now + chrono::Duration::minutes(1));
        for (id, place) in [("aaaa", "chat-fix"), ("bbbb", "")] {
            let rec = sessions::Record {
                id: id.into(),
                place: place.into(),
                state: "waiting".into(),
                waiting_for: Some("question".into()),
                at: at.clone(),
                ..Default::default()
            };
            std::fs::write(
                paths.session_dir().join(format!("{id}.json")),
                serde_json::to_string(&rec).unwrap(),
            )
            .unwrap();
        }

        let config = Config {
            hub: "https://hub.example.org".into(),
            repo: repo.to_string_lossy().into_owned(),
            machine: "desk".into(),
            base: Some("main".into()),
            ..Default::default()
        };
        let report = build(&config, &paths, "Aurora-Viewer/Aurora-Viewer", now);
        assert_eq!(report.machine, "desk");
        assert_eq!(report.version, VERSION);
        let names: Vec<&str> = report.tasks.iter().map(|t| t.name.as_str()).collect();
        // The one with a session is the most recent; the detached worktree is no task.
        assert_eq!(names, vec!["chat-fix", "avatar-gaze"]);
        assert_eq!(report.tasks[0].sessions.as_ref().unwrap()[0].id, "aaaa");
        let sent = serde_json::to_value(&report.tasks[0].sessions.as_ref().unwrap()[0]).unwrap();
        assert_eq!(sent["waitingFor"], "question");
        assert_eq!(report.sessions.len(), 1);

        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["tasks"][0]["branch"], "feat/chat-fix");
        assert_eq!(json["tasks"][1]["changedFiles"], 0);
        assert!(json["tasks"][1].get("sessions").is_none());
        // Never pushed, and main's rules are its own: nothing behind.
        assert_eq!(json["tasks"][0]["upstream"], "none");
        assert_eq!(json["tasks"][0]["rulesBehind"], serde_json::json!([]));
        assert_eq!(json["rulesBehind"], serde_json::json!([]));
        assert!(
            json["hook"]
                .as_str()
                .is_none_or(|h| ["on", "partial", "off"].contains(&h))
        );
        // No paths: the PC's folders stay on it.
        assert!(!json.to_string().contains(dir.path().to_str().unwrap()));

        let other = build(&config, &paths, "someone/else", now);
        assert!(other.tasks.is_empty() && other.sessions.is_empty());

        // Private work: neither the task nor its sessions, nor the checkout's.
        let private = Config {
            private_branches: vec!["feat/chat-*".into(), "main".into()],
            ..config.clone()
        };
        let report = build(&private, &paths, "Aurora-Viewer/Aurora-Viewer", now);
        let names: Vec<&str> = report.tasks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["avatar-gaze"]);
        assert!(report.sessions.is_empty());
        std::fs::write(dir.path().join("work/avatar-gaze/NOTES.md"), "").unwrap();
        let private = Config {
            private_paths: vec!["NOTES.md".into()],
            ..config.clone()
        };
        let report = build(&private, &paths, "Aurora-Viewer/Aurora-Viewer", now);
        let names: Vec<&str> = report.tasks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["chat-fix"]);
        assert_eq!(report.sessions.len(), 1);
    }
}
