// The Claude Code hook: Claude runs `aurora-hub claude-hook` on a session's
// events, and it records the session's state in a small local file. Fast, no
// network, never fails. The tray app and the report read those files. At a
// session's start and at each prompt it also prints the task's briefing
// (crate::briefing), which Claude Code adds to the session's context.

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::config::{self, Config, Paths};
use crate::sessions::Record;
use crate::text::{iso, parse_time};

/// The argument that runs the hook.
pub const ARG: &str = "claude-hook";

/// The Claude Code events the hook listens to.
pub const EVENTS: [&str; 5] = [
    "SessionStart",
    "UserPromptSubmit",
    "Notification",
    "Stop",
    "SessionEnd",
];
/// And PostToolUse, for `gh pr` commands only (in the background): which PR a session reviews.
pub const PR_EVENT: &str = "PostToolUse";
/// The name the Hub's Settings give its MCP server (`claude mcp add … aurora-hub …`):
/// its tools are `mcp__aurora-hub__<tool>`, which a PostToolUse entry of their own records.
pub const HUB_SERVER: &str = "aurora-hub";
const HUB_MATCHER: &str = "mcp__aurora-hub__.*";
/// The Hub's tool by which an agent says what it is doing: kept as the session's status, not as a call.
const STATUS_TOOL: &str = "set_status";
/// The Hub's tools a call is kept of, and how many calls a session keeps.
const HUB_TOOLS: [&str; 13] = [
    "today",
    "issue",
    "pull_request",
    "search",
    "ideas",
    "similar_ideas",
    "propose_idea",
    "contribute",
    "draft",
    "discard_draft",
    "test_bench",
    "releases",
    "board",
];

/// A call to one of the Hub's tools: its name, and the issue or PR it names
/// (`number`, or a draft's `issue`); nothing else of what it was asked.
fn hub_call(data: &Value, now: chrono::DateTime<chrono::Utc>) -> Option<crate::sessions::HubCall> {
    let tool = data["tool_name"]
        .as_str()?
        .strip_prefix("mcp__")?
        .strip_prefix(HUB_SERVER)?
        .strip_prefix("__")?;
    if !HUB_TOOLS.contains(&tool) {
        return None;
    }
    let input = &data["tool_input"];
    let number = [&input["number"], &input["issue"]]
        .into_iter()
        .find_map(Value::as_u64)
        .filter(|n| (1..10_000_000).contains(n));
    Some(crate::sessions::HubCall {
        tool: tool.to_string(),
        number,
        at: iso(now),
    })
}

/// Reads the event Claude sends on stdin and records it; errors are swallowed,
/// as a hook that fails would show in the person's session.
pub fn run(paths: &Paths) {
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        return;
    }
    let Ok(data) = serde_json::from_str::<Value>(&input) else {
        return;
    };
    let config = config::load(paths);
    // A permission or a question Claude waits on: the Hub may answer it (crate::asks). Nothing is
    // recorded of it here: the wait is told by the Notification that follows.
    if data["hook_event_name"].as_str() == Some(crate::asks::EVENT) {
        let place = data["cwd"]
            .as_str()
            .and_then(|cwd| find_place(Path::new(cwd), &config));
        let sid = data["session_id"].as_str().filter(|s| !s.is_empty());
        if let (Some(place), Some(sid)) = (place, sid)
            && let Some(out) = crate::asks::run(paths, &config, &data, &place, &session_id(sid))
        {
            use std::io::Write;
            let _ = std::io::stdout().write_all(out.as_bytes());
        }
        return;
    }
    // Only while the session is connected to Remote Control; gone again once it isn't.
    let remote = std::env::var(crate::sessions::REMOTE_VAR).ok();
    let _ = record_with(paths, &config, &data, chrono::Utc::now(), remote.as_deref());
    // What Claude Code adds to the session's context: a briefing, on two events only.
    if let Some(text) = brief_text(paths, &config, &data, std::time::SystemTime::now()) {
        // A closed stdout is no reason to fail the session's hook.
        use std::io::Write;
        let _ = std::io::stdout().write_all(text.as_bytes());
    }
}

/// The briefing to print into a session's context (crate::briefing): at its
/// start and at each prompt, in a task's worktree only, while turned on.
pub fn brief_text(
    paths: &Paths,
    config: &Config,
    data: &Value,
    now: std::time::SystemTime,
) -> Option<String> {
    if !config.brief() {
        return None;
    }
    let event = data["hook_event_name"].as_str()?;
    let sid = data["session_id"].as_str().filter(|s| !s.is_empty())?;
    let place = data["cwd"]
        .as_str()
        .and_then(|cwd| find_place(Path::new(cwd), config))
        .filter(|p| !p.is_empty())?;
    crate::briefing::for_event(&paths.briefing_dir(), event, &place, &session_id(sid), now)
}

/// Records an event of a session not connected to Remote Control.
#[cfg(test)]
pub fn record(
    paths: &Paths,
    config: &Config,
    data: &Value,
    now: chrono::DateTime<chrono::Utc>,
) -> std::io::Result<()> {
    record_with(paths, config, data, now, None)
}

/// Records an event: `remote`, the session's Remote Control id while connected
/// (crate::sessions::REMOTE_VAR), kept until an event comes without it.
pub fn record_with(
    paths: &Paths,
    config: &Config,
    data: &Value,
    now: chrono::DateTime<chrono::Utc>,
    remote: Option<&str>,
) -> std::io::Result<()> {
    let event = data["hook_event_name"].as_str().unwrap_or_default();
    let sid = data["session_id"].as_str().unwrap_or_default();
    let place = data["cwd"]
        .as_str()
        .and_then(|cwd| find_place(Path::new(cwd), config));
    if let Some(p) = place.as_deref().filter(|p| !p.is_empty()) {
        // The task's "agent active" time.
        fs::create_dir_all(paths.agent_dir())?;
        fs::write(paths.agent_dir().join(p), iso(now))?;
    }
    if sid.is_empty() {
        return Ok(());
    }
    let id = session_id(sid);
    // A call to the Hub's tools runs in the background, maybe beside the session's other events:
    // it adds a line to its own file and leaves the session's state as it is.
    let hub_tool = data["tool_name"]
        .as_str()
        .and_then(|t| t.strip_prefix(&format!("mcp__{HUB_SERVER}__")));
    if event == PR_EVENT
        && let Some(tool) = hub_tool
    {
        let dir = paths.session_dir();
        if tool == STATUS_TOOL {
            // A call the tool refused (no text) changes nothing.
            let (Some(_), Some(text)) = (place, data["tool_input"]["text"].as_str()) else {
                return Ok(());
            };
            // The status its agent set, in its words, cleaned as the Hub shows it; empty clears it.
            // To the millisecond: calls a moment apart keep their order.
            let status = crate::sessions::Status {
                text: crate::sessions::status_text(text).unwrap_or_default(),
                at: now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            };
            return crate::sessions::set_status(&dir, &id, &status);
        }
        return match (place, hub_call(data, now)) {
            (Some(_), Some(call)) => crate::sessions::append_hub_call(&dir, &id, &call),
            _ => Ok(()),
        };
    }
    let file = paths.session_dir().join(format!("{id}.json"));
    let Some(place) = place.filter(|_| event != "SessionEnd") else {
        let _ = fs::remove_file(&file);
        return Ok(());
    };
    let old: Option<Record> = fs::read_to_string(&file)
        .ok()
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok());
    let remote = remote.and_then(crate::sessions::remote_id);
    // An event that leaves the session as it is still tells whether it is connected now:
    // one connected while it waits (`/remote-control`, then away from the PC) gets its link.
    let left_as_is = |old: Option<Record>| -> std::io::Result<()> {
        match old {
            Some(mut o) if o.remote != remote => {
                o.remote = remote.clone();
                config::write_atomic(&file, serde_json::to_string(&o)?.as_bytes())
            }
            _ => Ok(()),
        }
    };
    let (state, waiting_for) = match event {
        "PostToolUse" | "UserPromptSubmit" => ("working".to_string(), None),
        "Notification" => match wait_of(data) {
            // The turn ended a while ago: waiting for a reply, unless a wait is
            // already going on (it keeps its kind and its start).
            Wait::For(Some("reply")) if old.as_ref().is_some_and(|o| o.state == "waiting") => {
                return left_as_is(old);
            }
            Wait::For(what) => ("waiting".to_string(), what.map(String::from)),
            Wait::Answered => ("working".to_string(), None),
            // Left as it is: a wait going on keeps its start.
            Wait::Not => return left_as_is(old),
        },
        "Stop" | "SessionStart" => ("idle".to_string(), None),
        _ => old
            .as_ref()
            .map(|o| (o.state.clone(), o.waiting_for.clone()))
            .unwrap_or_else(|| ("idle".into(), None)),
    };
    let started = old
        .as_ref()
        .and_then(|o| o.started_at.as_deref())
        .and_then(parse_time)
        .map(iso)
        .unwrap_or_else(|| iso(now));
    // The PR it works on: from a `gh pr` command, else the one it had.
    let mut pr = old.as_ref().and_then(|o| o.pr);
    if event == PR_EVENT
        && let Some(found) = data["tool_input"]["command"]
            .as_str()
            .and_then(|c| find_command_pr(c, config.slug()))
    {
        pr = Some(found);
    }
    let rec = Record {
        id,
        place,
        state,
        waiting_for,
        started_at: Some(started),
        at: iso(now),
        pr,
        transcript: data["transcript_path"].as_str().map(String::from),
        remote,
    };
    fs::create_dir_all(paths.session_dir())?;
    // Whole or not at all: the tray reads these files every few seconds.
    config::write_atomic(&file, serde_json::to_string(&rec)?.as_bytes())
}

/// What a `Notification` says of the session.
#[derive(Debug, PartialEq)]
enum Wait {
    /// It waits for its human: for a "permission", a "question" or a "reply"
    /// (its turn ended), None when unclear.
    For(Option<&'static str>),
    /// An MCP server's form was answered: the turn goes on.
    Answered,
    /// Not a wait: a sign-in, a usage limit, a mod's message…
    Not,
}

/// Claude Code's `notification_type`. Its message is read here only, to tell
/// Claude's question from a tool use to approve, and never kept.
fn wait_of(data: &Value) -> Wait {
    match data["notification_type"].as_str() {
        // Claude's own question comes as a permission to use its question tool.
        Some("permission_prompt") => Wait::For(Some(
            if data["message"]
                .as_str()
                .is_some_and(|m| m.trim_end().ends_with("AskUserQuestion"))
            {
                "question"
            } else {
                "permission"
            },
        )),
        // An MCP server's form or link to answer: a question too, though not Claude's.
        Some("elicitation_dialog" | "elicitation_url_dialog") => Wait::For(Some("question")),
        Some("elicitation_complete" | "elicitation_response") => Wait::Answered,
        // A minute after the turn ended, with no answer typed.
        Some("idle_prompt") => Wait::For(Some("reply")),
        Some(
            "auth_success" | "auth_storage_failure" | "agent_completed" | "plugin_notification",
        ) => Wait::Not,
        Some(t) if t.starts_with("quota_") => Wait::Not,
        // An older Claude Code (no type), a background session needing input
        // (agent_needs_input) or a newer type: a wait, as before.
        _ => Wait::For(None),
    }
}

/// A short hash: tells sessions apart without sending their id.
pub fn session_id(sid: &str) -> String {
    Sha256::digest(sid.as_bytes())[..4]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `..` and `.` taken out, as .NET's GetFullPath does (the path need not exist).
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// For comparing paths: one separator, no trailing one, any case (as the script compared them).
fn key(p: &Path) -> String {
    normalize(p)
        .to_string_lossy()
        .replace('\\', "/")
        .trim_end_matches('/')
        .to_lowercase()
}

/// Where a Claude Code session runs: the folder name of one of the configured
/// checkout's worktrees, "" for the checkout itself, or None elsewhere.
pub fn find_place(cwd: &Path, config: &Config) -> Option<String> {
    if config.repo.is_empty() {
        return None;
    }
    let repo = key(Path::new(&config.repo));
    let repo_git = format!("{repo}/.git");
    let mut dir = Some(cwd);
    while let Some(d) = dir {
        let git = d.join(".git");
        if git.is_file() {
            // A worktree: its .git file points into the checkout's .git/worktrees.
            let text = fs::read_to_string(&git).ok()?;
            let line = text.lines().next()?.trim_start_matches("gitdir:").trim();
            let target = if Path::new(line).is_absolute() {
                PathBuf::from(line)
            } else {
                d.join(line)
            };
            let target_key = key(&target);
            if target_key != repo_git && !target_key.starts_with(&format!("{repo_git}/")) {
                return None;
            }
            // Private work is no place: its sessions are neither kept nor sent.
            if config.is_private(d, crate::git::head_branch(&target).as_deref()) {
                return None;
            }
            return d.file_name().map(|n| n.to_string_lossy().into_owned());
        }
        if git.exists() {
            if key(d) != repo || config.is_private(d, crate::git::head_branch(&git).as_deref()) {
                return None;
            }
            return Some(String::new());
        }
        dir = d.parent();
    }
    None
}

/// The PR a `gh pr <view|diff|checkout|review|comment…> <number>` command is
/// about, in the Hub's repository: by number, #number or its URL. None for
/// another repository (`--repo`), or a command with no number.
pub fn find_command_pr(command: &str, slug: &str) -> Option<u64> {
    let re = regex::Regex::new(
        r"\bgh\s+pr\s+(view|diff|checkout|co|review|comment|checks|edit|ready)\b([^;&|\n]*)",
    )
    .ok()?;
    let rest = re.captures(command)?.get(2)?.as_str();
    let repo = regex::Regex::new(r"(?:-R|--repo)[\s=]+(\S+)").ok()?;
    if let Some(r) = repo.captures(rest)
        && !r[1]
            .trim_matches(|c| c == '"' || c == '\'')
            .eq_ignore_ascii_case(slug)
    {
        return None;
    }
    let url = regex::Regex::new(r"github\.com/([^/\s]+/[^/\s]+)/pull/(\d+)").ok()?;
    if let Some(u) = url.captures(rest) {
        if !u[1].eq_ignore_ascii_case(slug) {
            return None;
        }
        return u[2].parse().ok();
    }
    rest.split_whitespace().find_map(|w| {
        let digits = w.strip_prefix('#').unwrap_or(w);
        (!digits.is_empty() && digits.len() <= 7 && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| digits.parse().ok())
            .flatten()
    })
}

// --- Installing the hook in the person's own Claude Code settings.

pub fn claude_settings_file() -> PathBuf {
    let base = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| config::home_dir().join(".claude"));
    base.join("settings.json")
}

/// The program Claude should run: this one where it stays installed. An
/// AppImage runs from a mount that goes when it quits, so the AppImage file
/// itself; a macOS app run from its disk image or moved aside by Gatekeeper
/// (translocated) has no lasting path, so none.
pub fn installed_exe() -> Result<PathBuf, String> {
    if let Some(appimage) = std::env::var_os("APPIMAGE").filter(|a| !a.is_empty()) {
        return Ok(PathBuf::from(appimage));
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let text = exe.to_string_lossy();
    if cfg!(target_os = "macos")
        && (text.contains("/AppTranslocation/") || text.starts_with("/Volumes/"))
    {
        return Err("Move Aurora Hub to Applications and open it from there first: the hook needs a path that stays.".into());
    }
    Ok(exe)
}

/// The command Claude runs: this program, wherever it is installed.
pub fn command_for(exe: &Path) -> String {
    let path = exe.to_string_lossy();
    if cfg!(windows) {
        // Forward slashes: Claude may run hooks through Git Bash, where `\` escapes.
        return format!("\"{}\" {ARG}", path.replace('\\', "/"));
    }
    // Single quotes: nothing inside is expanded by the shell (a `$` in a folder name).
    format!("'{}' {ARG}", path.replace('\'', "'\\''"))
}

/// Ours, from this app (any install path). Its name is spelled `aurora-hub` by the packages, and
/// `Aurora.Hub_…` or `Aurora Hub_…` by the AppImages: told by its letters, whatever their case.
/// Missed, the hook read as off once written and every save added another next to it.
fn is_app_hook(command: &str) -> bool {
    let letters: String = command
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    letters.contains("aurorahub") && command.trim_end().ends_with(ARG)
}

fn is_script_hook(command: &str) -> bool {
    command.contains("hub-reporter.ps1")
}

/// Each event of Claude Code's settings with its hook commands.
fn commands_by_event(file: &Path) -> Vec<(String, Vec<String>)> {
    let Ok(raw) = fs::read_to_string(file) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else {
        return Vec::new();
    };
    let Some(hooks) = v.get("hooks").and_then(Value::as_object) else {
        return Vec::new();
    };
    hooks
        .iter()
        .map(|(event, groups)| {
            let list = groups
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|g| g.get("hooks").and_then(Value::as_array))
                .flatten()
                .filter_map(|h| h.get("command").and_then(Value::as_str).map(String::from))
                .collect();
            (event.clone(), list)
        })
        .collect()
}

/// Every hook command in Claude Code's settings.
fn commands(file: &Path) -> Vec<String> {
    commands_by_event(file)
        .into_iter()
        .flat_map(|(_, list)| list)
        .collect()
}

/// What the Hub is told of the hook: `on` on every event the app sets,
/// `partial` on some (set by an older version, or edited by hand), `off`
/// (none, or every hook turned off by `disableAllHooks`). None when the
/// settings can't be read: the Hub then tells nothing rather than "off".
pub fn state(file: &Path) -> Option<&'static str> {
    let settings = match fs::read_to_string(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some("off"),
        Err(_) => return None,
        Ok(raw) => {
            let raw = raw.trim_start_matches('\u{feff}');
            if raw.trim().is_empty() {
                Value::Null
            } else {
                let v = serde_json::from_str::<Value>(raw).ok()?;
                if v.get("disableAllHooks").and_then(Value::as_bool) == Some(true) {
                    return Some("off");
                }
                v
            }
        }
    };
    // The Hub's tools' entry, which an older version didn't set.
    let hub_entry = settings["hooks"][PR_EVENT]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|g| g["matcher"].as_str() == Some(HUB_MATCHER))
        .filter_map(|g| g["hooks"].as_array())
        .flatten()
        .any(|h| h["command"].as_str().is_some_and(is_app_hook));
    let by_event = commands_by_event(file);
    let wanted: Vec<&str> = EVENTS
        .iter()
        .copied()
        .chain([PR_EVENT, crate::asks::EVENT])
        .collect();
    let set = wanted
        .iter()
        .filter(|e| {
            by_event
                .iter()
                .any(|(event, list)| event == *e && list.iter().any(|c| is_app_hook(c)))
        })
        .count();
    Some(match set {
        0 => "off",
        n if n == wanted.len() && hub_entry => "on",
        _ => "partial",
    })
}

/// The app's hook command in the settings, if there is one.
pub fn installed_command(file: &Path) -> Option<String> {
    commands(file).into_iter().find(|c| is_app_hook(c))
}

/// True when the settings hold the script's hook.
pub fn has_script_hook(file: &Path) -> bool {
    commands(file).iter().any(|c| is_script_hook(c))
}

/// Adds the hook (`command` Some) or takes it out (None), leaving everyone
/// else's hooks and settings as they are; the script's hook goes either way.
/// A copy of the file is kept first.
pub fn set(file: &Path, command: Option<&str>) -> std::io::Result<()> {
    let mut settings: Map<String, Value> = match fs::read_to_string(file) {
        Ok(raw) => {
            let raw = raw.trim_start_matches('\u{feff}');
            fs::copy(file, file.with_extension("json.bak-aurora-hub"))?;
            if raw.trim().is_empty() {
                Map::new()
            } else {
                serde_json::from_str(raw)
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if command.is_none() {
                return Ok(());
            }
            fs::create_dir_all(file.parent().unwrap_or(Path::new(".")))?;
            Map::new()
        }
        Err(e) => return Err(e),
    };
    // Edited in place, so the person's keys keep their order.
    if !settings.get("hooks").is_some_and(Value::is_object) {
        settings.insert("hooks".into(), Value::Object(Map::new()));
    }
    let hooks = settings["hooks"]
        .as_object_mut()
        .expect("an object, just made so");
    for event in EVENTS.iter().chain([&PR_EVENT, &crate::asks::EVENT]) {
        let groups = match hooks.get_mut(*event).map(Value::take) {
            Some(Value::Array(g)) => g,
            _ => Vec::new(),
        };
        // Ours out (an older path, the script's); everyone else's kept.
        let mut kept: Vec<Value> = groups
            .into_iter()
            .filter_map(|mut g| {
                let list = g
                    .get("hooks")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let others: Vec<Value> = list
                    .into_iter()
                    .filter(|h| {
                        !h["command"]
                            .as_str()
                            .is_some_and(|c| is_app_hook(c) || is_script_hook(c))
                    })
                    .collect();
                if others.is_empty() {
                    return None;
                }
                g["hooks"] = Value::Array(others);
                Some(g)
            })
            .collect();
        if let Some(cmd) = command {
            if *event == PR_EVENT {
                // Only `gh pr …` commands start it, in the background: no other command pays for it.
                kept.push(json!({ "matcher": "Bash", "hooks": [
                    { "type": "command", "command": cmd, "timeout": 10, "if": "Bash(gh pr *)", "async": true }
                ]}));
                // The Hub's MCP tools only, in the background: which issues a session read or drafted on.
                kept.push(json!({ "matcher": HUB_MATCHER, "hooks": [
                    { "type": "command", "command": cmd, "timeout": 10, "async": true }
                ]}));
            } else if *event == crate::asks::EVENT {
                // Waits while the Hub may answer (an hour), beside Claude's own dialog; returns at once
                // while "Answer from the Hub" is off.
                kept.push(json!({ "hooks": [
                    { "type": "command", "command": cmd, "timeout": crate::asks::TIMEOUT_SECONDS }
                ]}));
            } else {
                kept.push(
                    json!({ "hooks": [{ "type": "command", "command": cmd, "timeout": 10 }] }),
                );
            }
        }
        if kept.is_empty() {
            hooks.remove(*event);
        } else {
            hooks.insert(event.to_string(), Value::Array(kept));
        }
    }
    if hooks.is_empty() {
        settings.remove("hooks");
    }
    let mut text = serde_json::to_string_pretty(&settings)?;
    text.push('\n');
    config::write_atomic(file, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn setup() -> (tempfile::TempDir, Paths, Config) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("aurora");
        fs::create_dir_all(repo.join(".git").join("worktrees").join("avatar-gaze")).unwrap();
        let wt = dir.path().join("work").join("avatar-gaze");
        fs::create_dir_all(wt.join("src")).unwrap();
        fs::write(
            wt.join(".git"),
            format!(
                "gitdir: {}\n",
                repo.join(".git/worktrees/avatar-gaze").display()
            ),
        )
        .unwrap();
        let other = dir.path().join("other");
        fs::create_dir_all(other.join(".git")).unwrap();
        let paths = Paths::new(dir.path().join("settings"));
        let config = Config {
            repo: repo.to_string_lossy().into_owned(),
            ..Default::default()
        };
        (dir, paths, config)
    }

    #[test]
    fn places() {
        let (dir, _, config) = setup();
        let d = dir.path();
        assert_eq!(
            find_place(&d.join("work/avatar-gaze/src"), &config).as_deref(),
            Some("avatar-gaze")
        );
        assert_eq!(find_place(&d.join("aurora"), &config).as_deref(), Some(""));
        assert_eq!(find_place(&d.join("other"), &config), None);
        assert_eq!(find_place(d, &config), None);
        // The repository given with a trailing separator and `..`.
        let loose = Config {
            repo: format!("{}/work/../aurora/", d.display()),
            ..Default::default()
        };
        assert_eq!(
            find_place(&d.join("work/avatar-gaze"), &loose).as_deref(),
            Some("avatar-gaze")
        );
    }

    #[test]
    fn private_work_is_no_place() {
        let (dir, _, config) = setup();
        let d = dir.path();
        fs::write(d.join("aurora/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(
            d.join("aurora/.git/worktrees/avatar-gaze/HEAD"),
            "ref: refs/heads/notes/avatar-gaze\n",
        )
        .unwrap();
        let with = |branches: &[&str], paths: &[&str]| Config {
            private_branches: branches.iter().map(|s| s.to_string()).collect(),
            private_paths: paths.iter().map(|s| s.to_string()).collect(),
            ..config.clone()
        };
        let tree = d.join("work/avatar-gaze/src");
        let main = d.join("aurora");
        assert_eq!(
            find_place(&tree, &with(&["feat/*"], &[])).as_deref(),
            Some("avatar-gaze")
        );
        assert_eq!(find_place(&tree, &with(&["notes/*"], &[])), None);
        assert_eq!(
            find_place(&main, &with(&["notes/*"], &[])).as_deref(),
            Some("")
        );
        assert_eq!(find_place(&main, &with(&["main"], &[])), None);
        assert_eq!(find_place(&tree, &with(&[], &["src"])), None);
        assert_eq!(find_place(&main, &with(&[], &["src"])).as_deref(), Some(""));
    }

    #[test]
    fn command_prs() {
        let slug = "Aurora-Viewer/Aurora-Viewer";
        assert_eq!(find_command_pr("gh pr view 123", slug), Some(123));
        assert_eq!(
            find_command_pr("gh pr diff #45 --name-only", slug),
            Some(45)
        );
        assert_eq!(
            find_command_pr(
                "gh pr checkout https://github.com/aurora-viewer/aurora-viewer/pull/7",
                slug
            ),
            Some(7)
        );
        assert_eq!(find_command_pr("gh pr view 9 -R someone/else", slug), None);
        assert_eq!(
            find_command_pr("gh pr view 9 --repo=Aurora-Viewer/Aurora-Viewer", slug),
            Some(9)
        );
        assert_eq!(
            find_command_pr("gh pr view https://github.com/someone/else/pull/3", slug),
            None
        );
        assert_eq!(find_command_pr("gh pr list --limit 5", slug), None);
        assert_eq!(find_command_pr("gh pr view; echo 12", slug), None);
    }

    #[test]
    fn commands_survive_the_shell() {
        if cfg!(windows) {
            assert_eq!(
                command_for(Path::new(
                    r"C:\Users\Dev\AppData\Local\Aurora Hub\aurora-hub.exe"
                )),
                "\"C:/Users/Dev/AppData/Local/Aurora Hub/aurora-hub.exe\" claude-hook"
            );
        } else {
            assert_eq!(
                command_for(Path::new("/opt/Aurora Hub/aurora-hub")),
                "'/opt/Aurora Hub/aurora-hub' claude-hook"
            );
            assert_eq!(
                command_for(Path::new("/home/o'neil/$HOME/aurora-hub")),
                "'/home/o'\\''neil/$HOME/aurora-hub' claude-hook"
            );
        }
    }

    #[test]
    fn only_real_hook_entries_count() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        // The words elsewhere (a permission rule) are no hook.
        fs::write(
            &file,
            r#"{"permissions":{"allow":["Bash(/opt/aurora-hub/aurora-hub claude-hook)"]}}"#,
        )
        .unwrap();
        assert!(installed_command(&file).is_none());
        assert!(!has_script_hook(&file));
    }

    #[test]
    fn session_ids_are_short_hashes() {
        let id = session_id("4b1c6f0e-1111-2222-3333-444455556666");
        assert_eq!(id.len(), 8);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn briefs_a_session_in_a_task_only_while_turned_on() {
        let (dir, paths, mut config) = setup();
        let ev = |name: &str, cwd: &Path| json!({ "hook_event_name": name, "session_id": "s1", "cwd": cwd });
        let wt = dir.path().join("work/avatar-gaze/src");
        let now = std::time::SystemTime::now();
        crate::briefing::store(
            &paths.briefing_dir(),
            &crate::briefing::Briefing {
                tasks: vec![crate::briefing::Task {
                    name: "avatar-gaze".into(),
                    lines: vec!["PR #43: Fix the failing checks".into()],
                }],
            },
        )
        .unwrap();
        let start = brief_text(&paths, &config, &ev("SessionStart", &wt), now).unwrap();
        assert!(start.contains("- PR #43: Fix the failing checks"));
        assert_eq!(
            brief_text(&paths, &config, &ev("UserPromptSubmit", &wt), now),
            None
        );
        // The main checkout, or a folder elsewhere: nothing.
        let main = dir.path().join("aurora");
        assert_eq!(
            brief_text(&paths, &config, &ev("SessionStart", &main), now),
            None
        );
        assert_eq!(
            brief_text(
                &paths,
                &config,
                &ev("SessionStart", &dir.path().join("other")),
                now
            ),
            None
        );
        config.brief = Some(false);
        assert_eq!(
            brief_text(&paths, &config, &ev("SessionStart", &wt), now),
            None
        );
    }

    #[test]
    fn keeps_the_remote_control_id_while_connected() {
        let (dir, paths, config) = setup();
        let cwd = dir.path().join("work/avatar-gaze");
        let now = Utc::now();
        let ev = |name: &str| json!({ "hook_event_name": name, "session_id": "s1", "cwd": cwd });
        let file = paths
            .session_dir()
            .join(format!("{}.json", session_id("s1")));
        let remote = || {
            serde_json::from_str::<Record>(&fs::read_to_string(&file).unwrap())
                .unwrap()
                .remote
        };

        record_with(&paths, &config, &ev("SessionStart"), now, None).unwrap();
        assert_eq!(remote(), None);
        // Connected since (/remote-control): the next event has it.
        let id = "session_01AbCdEf23";
        record_with(&paths, &config, &ev("UserPromptSubmit"), now, Some(id)).unwrap();
        assert_eq!(remote().as_deref(), Some(id));
        // Not an id: none.
        record_with(&paths, &config, &ev("Stop"), now, Some("../x")).unwrap();
        assert_eq!(remote(), None);
        record_with(&paths, &config, &ev("Stop"), now, Some(id)).unwrap();
        // Disconnected: the next event drops it.
        record_with(&paths, &config, &ev("Notification"), now, None).unwrap();
        assert_eq!(remote(), None);

        // Connected while it waits: a reminder that changes nothing else brings the link,
        // the wait keeping its kind.
        let mut idle = ev("Notification");
        idle["notification_type"] = json!("idle_prompt");
        record_with(&paths, &config, &idle, now, Some(id)).unwrap();
        let rec = serde_json::from_str::<Record>(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(
            (rec.state.as_str(), rec.waiting_for, rec.remote.as_deref()),
            ("waiting", None, Some(id))
        );
        let mut signed = ev("Notification");
        signed["notification_type"] = json!("auth_success");
        record_with(&paths, &config, &signed, now, None).unwrap();
        assert_eq!(remote(), None);
    }

    #[test]
    fn records_a_sessions_events() {
        let (dir, paths, config) = setup();
        let cwd = dir.path().join("work/avatar-gaze");
        let now = Utc::now();
        let ev = |name: &str| json!({ "hook_event_name": name, "session_id": "s1", "cwd": cwd, "transcript_path": "/t.jsonl" });
        let file = paths
            .session_dir()
            .join(format!("{}.json", session_id("s1")));
        let read = || serde_json::from_str::<Record>(&fs::read_to_string(&file).unwrap()).unwrap();

        record(&paths, &config, &ev("SessionStart"), now).unwrap();
        assert_eq!(read().state, "idle");
        assert_eq!(read().place, "avatar-gaze");
        assert!(paths.agent_dir().join("avatar-gaze").exists());
        record(&paths, &config, &ev("Notification"), now).unwrap();
        assert_eq!(
            (read().state.as_str(), read().waiting_for),
            ("waiting", None)
        );
        let note = |kind: &str, message: &str| {
            let mut e = ev("Notification");
            e["notification_type"] = json!(kind);
            e["message"] = json!(message);
            e
        };
        let perm = note(
            "permission_prompt",
            "Claude needs your permission to use Bash",
        );
        record(&paths, &config, &perm, now).unwrap();
        assert_eq!(read().waiting_for.as_deref(), Some("permission"));
        // The message stays here: only the kind of wait is kept.
        assert!(
            !fs::read_to_string(&file)
                .unwrap()
                .contains("needs your permission")
        );
        let ask = note(
            "permission_prompt",
            "Claude needs your permission to use AskUserQuestion",
        );
        record(&paths, &config, &ask, now).unwrap();
        assert_eq!(read().waiting_for.as_deref(), Some("question"));
        // The turn's end noticed during a wait: the wait keeps its kind and start.
        let later = now + chrono::Duration::minutes(1);
        record(
            &paths,
            &config,
            &note("idle_prompt", "Claude is waiting for your input"),
            later,
        )
        .unwrap();
        assert_eq!(
            (
                read().state.as_str(),
                read().waiting_for.as_deref(),
                read().at
            ),
            ("waiting", Some("question"), iso(now))
        );
        record(&paths, &config, &note("auth_success", "Signed in"), later).unwrap();
        assert_eq!(read().at, iso(now));
        let mut tool = ev("PostToolUse");
        tool["tool_input"] = json!({ "command": "gh pr view 321" });
        record(&paths, &config, &tool, now).unwrap();
        assert_eq!((read().state.as_str(), read().pr), ("working", Some(321)));
        assert_eq!(read().waiting_for, None);
        record(&paths, &config, &ev("Stop"), now).unwrap();
        assert_eq!((read().state.as_str(), read().pr), ("idle", Some(321)));
        // A minute after the turn ended: waiting for a reply.
        record(
            &paths,
            &config,
            &note("idle_prompt", "Claude is waiting for your input"),
            now,
        )
        .unwrap();
        assert_eq!(
            (read().state.as_str(), read().waiting_for.as_deref()),
            ("waiting", Some("reply"))
        );
        record(
            &paths,
            &config,
            &note("elicitation_dialog", "An MCP server needs your input"),
            now,
        )
        .unwrap();
        assert_eq!(
            (read().state.as_str(), read().waiting_for.as_deref()),
            ("waiting", Some("question"))
        );
        // Answered: the turn goes on.
        record(&paths, &config, &note("elicitation_response", "Sent"), now).unwrap();
        assert_eq!(
            (read().state.as_str(), read().waiting_for),
            ("working", None)
        );
        record(&paths, &config, &ev("SessionEnd"), now).unwrap();
        assert!(!file.exists());

        // A session elsewhere is not recorded.
        let away = json!({ "hook_event_name": "SessionStart", "session_id": "s2", "cwd": dir.path().join("other") });
        record(&paths, &config, &away, now).unwrap();
        assert!(
            !paths
                .session_dir()
                .join(format!("{}.json", session_id("s2")))
                .exists()
        );
    }

    #[test]
    fn installs_next_to_other_hooks_and_replaces_the_scripts() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        fs::write(
            &file,
            r#"{"model":"opus","hooks":{"Stop":[{"hooks":[{"type":"command","command":"notify-send done"}]},{"hooks":[{"type":"command","command":"pwsh -File /x/hub-reporter.ps1 -Hook"}]}]}}"#,
        )
        .unwrap();
        assert!(has_script_hook(&file));
        let cmd = command_for(Path::new("/opt/aurora-hub/aurora-hub"));
        set(&file, Some(&cmd)).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(v["model"], "opus");
        assert_eq!(v.as_object().unwrap().keys().next().unwrap(), "model");
        let stop = v["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2);
        assert_eq!(stop[0]["hooks"][0]["command"], "notify-send done");
        assert_eq!(stop[1]["hooks"][0]["command"], cmd);
        assert_eq!(
            v["hooks"]["PostToolUse"][0]["hooks"][0]["if"],
            "Bash(gh pr *)"
        );
        assert_eq!(installed_command(&file).as_deref(), Some(cmd.as_str()));
        assert!(!has_script_hook(&file));
        assert!(file.with_extension("json.bak-aurora-hub").exists());

        // Again: still one of ours per event.
        set(&file, Some(&cmd)).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(v["hooks"]["Stop"].as_array().unwrap().len(), 2);
        // Our two PostToolUse entries, `gh pr` and the Hub's tools, once each.
        assert_eq!(v["hooks"]["PostToolUse"].as_array().unwrap().len(), 2);
        // The permission entry waits up to its hour: its limit is above it.
        let ask = &v["hooks"][crate::asks::EVENT];
        assert_eq!(ask.as_array().unwrap().len(), 1);
        assert_eq!(ask[0]["hooks"][0]["timeout"], crate::asks::TIMEOUT_SECONDS);
        assert!(crate::asks::TIMEOUT_SECONDS > crate::asks::WINDOW.as_secs());

        set(&file, None).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(v["hooks"].as_object().unwrap().len(), 1);
        assert_eq!(
            v["hooks"]["Stop"][0]["hooks"][0]["command"],
            "notify-send done"
        );
        assert!(installed_command(&file).is_none());
    }

    #[test]
    fn knows_its_hook_from_an_appimage_and_clears_the_ones_it_missed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        fs::write(
            &file,
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"notify-send done"}]}]}}"#,
        )
        .unwrap();
        // What the releases and a local build are called, and the packages.
        let apps = [
            "/home/me/Downloads/Aurora.Hub_0.1.0_amd64.AppImage",
            "/home/me/release/bundle/appimage/Aurora Hub_0.3.0_amd64.AppImage",
            "/home/me/Downloads/Aurora.Hub_0.3.2_amd64.AppImage",
            "/usr/bin/aurora-hub",
        ];
        for app in apps {
            assert!(is_app_hook(&command_for(Path::new(app))), "{app}");
        }
        assert!(!is_app_hook("notify-send done"));
        assert!(!is_app_hook("'/opt/aurora-hub/aurora-hub' other-command"));
        // Each version's save before this one left its own set: written, never found again.
        for app in &apps[..3] {
            let cmd = command_for(Path::new(app));
            let mut v: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
            for event in EVENTS {
                let mut list = v["hooks"][event].as_array().cloned().unwrap_or_default();
                list.push(json!({ "hooks": [{ "type": "command", "command": cmd }] }));
                v["hooks"][event] = Value::Array(list);
            }
            fs::write(&file, v.to_string()).unwrap();
        }
        // Found now: the hook is on its events, though only partly (no PostToolUse entries).
        assert_eq!(state(&file), Some("partial"));
        let cmd = command_for(Path::new(apps[2]));
        set(&file, Some(&cmd)).unwrap();
        assert_eq!(state(&file), Some("on"));
        let v: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        // One of ours left per event, the person's own kept.
        let stop = v["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2);
        assert_eq!(stop[0]["hooks"][0]["command"], "notify-send done");
        assert_eq!(stop[1]["hooks"][0]["command"], cmd);
        for event in EVENTS {
            let ours = commands_by_event(&file)
                .into_iter()
                .filter(|(e, _)| e == event)
                .flat_map(|(_, list)| list)
                .filter(|c| is_app_hook(c))
                .count();
            assert_eq!(ours, 1, "{event}");
        }
        assert_eq!(installed_command(&file).as_deref(), Some(cmd.as_str()));
    }

    #[test]
    fn tells_the_hub_whether_the_hook_is_on() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        assert_eq!(state(&file), Some("off"));
        let cmd = command_for(Path::new("/opt/aurora-hub/aurora-hub"));
        set(&file, Some(&cmd)).unwrap();
        assert_eq!(state(&file), Some("on"));
        // Every hook turned off in Claude's settings: off, whatever is listed.
        let on: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        let mut off = on.clone();
        off["disableAllHooks"] = Value::Bool(true);
        fs::write(&file, off.to_string()).unwrap();
        assert_eq!(state(&file), Some("off"));
        // Settings that don't parse: unknown, not "off".
        fs::write(&file, "{ not json").unwrap();
        assert_eq!(state(&file), None);
        fs::write(&file, on.to_string()).unwrap();
        // Without the Hub's tools' entry, as an older version's hook: partial, set again at start.
        assert_eq!(on["hooks"][PR_EVENT][1]["matcher"], HUB_MATCHER);
        let mut older = on.clone();
        older["hooks"][PR_EVENT].as_array_mut().unwrap().remove(1);
        fs::write(&file, older.to_string()).unwrap();
        assert_eq!(state(&file), Some("partial"));
        fs::write(&file, on.to_string()).unwrap();
        assert_eq!(state(&file), Some("on"));
        // An older version's hook: no PermissionRequest entry (C2), set again at start.
        let mut v = on.clone();
        v["hooks"]
            .as_object_mut()
            .unwrap()
            .remove(crate::asks::EVENT);
        fs::write(&file, v.to_string()).unwrap();
        assert_eq!(state(&file), Some("partial"));
        fs::write(&file, on.to_string()).unwrap();
        // An older version's hook: no PostToolUse entry.
        let mut v: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        v["hooks"].as_object_mut().unwrap().remove(PR_EVENT);
        fs::write(&file, v.to_string()).unwrap();
        assert_eq!(state(&file), Some("partial"));
        set(&file, None).unwrap();
        assert_eq!(state(&file), Some("off"));
    }

    #[test]
    fn records_the_status_its_agent_sets_and_clears() {
        let (dir, paths, config) = setup();
        let cwd = dir.path().join("work/avatar-gaze");
        let now = Utc::now();
        let ev = |name: &str| json!({ "hook_event_name": name, "session_id": "s1", "cwd": cwd });
        let set = |input: Value| {
            let mut e = ev("PostToolUse");
            e["tool_name"] = json!("mcp__aurora-hub__set_status");
            e["tool_input"] = input;
            e
        };
        let status = || {
            crate::sessions::read(&paths.session_dir(), now)
                .into_iter()
                .find_map(|s| s.session.status)
                .map(|s| s.text)
        };
        let state = || {
            crate::sessions::read(&paths.session_dir(), now)
                .into_iter()
                .map(|s| s.session.state)
                .collect::<Vec<_>>()
        };
        record(&paths, &config, &ev("Stop"), now).unwrap();
        record(
            &paths,
            &config,
            &set(json!({ "text": " writing\nthe \u{202e}gaze   tests " })),
            now,
        )
        .unwrap();
        // In one line, as the Hub shows it; the state as it was, and no Hub call kept of it.
        assert_eq!(status().as_deref(), Some("writing the gaze tests"));
        assert_eq!(state(), vec!["idle".to_string()]);
        assert!(
            crate::sessions::read(&paths.session_dir(), now)
                .iter()
                .all(|s| s.session.hub.is_empty())
        );
        // A refused call (no text) changes nothing; a long one is cut.
        record(&paths, &config, &set(json!({ "text": 3 })), now).unwrap();
        assert_eq!(status().as_deref(), Some("writing the gaze tests"));
        record(
            &paths,
            &config,
            &set(json!({ "text": "é".repeat(100) })),
            now,
        )
        .unwrap();
        let long = status().unwrap();
        assert_eq!(long.chars().count(), crate::sessions::STATUS_MAX);
        assert!(long.ends_with('…'));
        // A call landing late, behind a newer one, changes nothing.
        record(
            &paths,
            &config,
            &set(json!({ "text": "late" })),
            now - chrono::Duration::seconds(1),
        )
        .unwrap();
        assert_eq!(status(), Some(long));
        // Cleaned as the Hub cleans it (src/work/status.ts).
        let clean = crate::sessions::status_text;
        assert_eq!(
            clean("fix\u{202e} the\u{61c} HUD\u{ad}\u{e0068}\u{85}now\u{a0}"),
            Some("fix the HUD now".to_string())
        );
        assert_eq!(
            clean("team 👩\u{200d}💻 at work"),
            Some("team 👩\u{200d}💻 at work".to_string())
        );
        assert_eq!(
            clean(&format!("{} b c", "a".repeat(78))),
            Some(format!("{}…", "a".repeat(78)))
        );
        // Empty clears it.
        record(&paths, &config, &set(json!({ "text": " " })), now).unwrap();
        assert_eq!(status(), None);
        // Outside the repository's checkouts: not kept.
        let mut away = set(json!({ "text": "elsewhere" }));
        away["cwd"] = json!(dir.path().join("elsewhere"));
        record(&paths, &config, &away, now).unwrap();
        assert_eq!(status(), None);
        // It goes with its session.
        record(&paths, &config, &set(json!({ "text": "again" })), now).unwrap();
        record(&paths, &config, &ev("SessionEnd"), now).unwrap();
        crate::sessions::read(&paths.session_dir(), now + chrono::Duration::minutes(2));
        assert!(!crate::sessions::status_file(&paths.session_dir(), &session_id("s1")).exists());
    }

    #[test]
    fn records_the_hub_tools_a_session_calls_and_the_number_only() {
        let (dir, paths, config) = setup();
        let cwd = dir.path().join("work/avatar-gaze");
        let now = Utc::now();
        let ev = |name: &str| json!({ "hook_event_name": name, "session_id": "s1", "cwd": cwd });
        let call = |tool: &str, input: Value| {
            let mut e = ev("PostToolUse");
            e["tool_name"] = json!(tool);
            e["tool_input"] = input;
            e
        };
        let state = || {
            let file = paths
                .session_dir()
                .join(format!("{}.json", session_id("s1")));
            serde_json::from_str::<Record>(&fs::read_to_string(file).unwrap())
                .unwrap()
                .state
        };
        let hub = || {
            crate::sessions::read(&paths.session_dir(), now)
                .into_iter()
                .flat_map(|s| s.session.hub)
                .map(|c| (c.tool, c.number))
                .collect::<Vec<_>>()
        };
        record(&paths, &config, &ev("Stop"), now).unwrap();
        record(
            &paths,
            &config,
            &call("mcp__aurora-hub__issue", json!({ "number": 904 })),
            now,
        )
        .unwrap();
        record(
            &paths,
            &config,
            &call(
                "mcp__aurora-hub__draft",
                json!({ "issue": 904, "kind": "comment", "text": "Fixed in #43" }),
            ),
            now,
        )
        .unwrap();
        record(
            &paths,
            &config,
            &call(
                "mcp__aurora-hub__search",
                json!({ "query": "secret plans" }),
            ),
            now,
        )
        .unwrap();
        // A tool the Hub doesn't have: not kept.
        record(
            &paths,
            &config,
            &call("mcp__aurora-hub__nope", json!({ "number": 2 })),
            now,
        )
        .unwrap();
        // A call landing after the turn ended (it runs in the background) leaves the state as it is.
        assert_eq!(state(), "idle");
        // Another server's tool (the entry never runs for one; were it to): not the Hub's.
        record(
            &paths,
            &config,
            &call("mcp__github__issue", json!({ "number": 1 })),
            now,
        )
        .unwrap();
        assert_eq!(
            hub(),
            vec![
                ("issue".to_string(), Some(904)),
                ("draft".to_string(), Some(904)),
                ("search".to_string(), None),
            ]
        );
        let saved = fs::read_to_string(crate::sessions::hub_file(
            &paths.session_dir(),
            &session_id("s1"),
        ))
        .unwrap();
        assert!(!saved.contains("secret") && !saved.contains("Fixed in"));
        // Calls at the same moment each add their line; the latest MAX_HUB_CALLS are read, a long file cut back.
        std::thread::scope(|s| {
            for n in 1..=150u64 {
                let (paths, config, call) = (&paths, &config, &call);
                s.spawn(move || {
                    record(
                        paths,
                        config,
                        &call("mcp__aurora-hub__issue", json!({ "number": n })),
                        now,
                    )
                    .unwrap()
                });
            }
        });
        assert_eq!(hub().len(), crate::sessions::MAX_HUB_CALLS);
        let lines = fs::read_to_string(crate::sessions::hub_file(
            &paths.session_dir(),
            &session_id("s1"),
        ))
        .unwrap()
        .lines()
        .count();
        assert_eq!(lines, crate::sessions::MAX_HUB_CALLS);
        // The session ending takes its calls with it.
        record(&paths, &config, &ev("SessionEnd"), now).unwrap();
        crate::sessions::read(&paths.session_dir(), now + chrono::Duration::minutes(2));
        assert!(!crate::sessions::hub_file(&paths.session_dir(), &session_id("s1")).exists());
    }

    #[test]
    fn removing_from_no_settings_creates_none() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".claude/settings.json");
        set(&file, None).unwrap();
        assert!(!file.exists());
    }
}
