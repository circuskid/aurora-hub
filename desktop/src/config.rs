// The reporter's settings: the same folder and `reporter.json` as
// hub-reporter.ps1, so a PC moving from the script keeps its address, folder
// and name, and the hook's session files are read by either. The token is not
// kept in the file: it goes to the system's credential store.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// How long a session waits before a notification, by default.
pub const DEFAULT_NOTIFY_AFTER_SECONDS: u64 = 60;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    #[serde(default)]
    pub hub: String,
    /// The Aurora Viewer checkout (its main folder).
    #[serde(default)]
    pub repo: String,
    /// The PC's name on the Hub.
    #[serde(default)]
    pub machine: String,
    /// What "ahead" counts from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// The repository the Hub follows, saved at setup ("Aurora-Viewer/Aurora-Viewer").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_repo: Option<String>,
    /// A token an older reporter kept here. Read once, moved to the credential store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Seconds a session waits before a notification; 0 turns them off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notify_after_seconds: Option<u64>,
    /// Brief Claude at a session's start (crate::briefing); absent: on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief: Option<bool>,
    /// Claude's waiting permissions and questions may be answered from the Hub (crate::asks); absent: off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_from_hub: Option<bool>,
    /// The Hub may ask this PC to start a task, confirmed here each time (crate::starts); absent: off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_from_hub: Option<bool>,
    /// Where a session started from the Hub shows: "terminal", "background" or "desktop"
    /// (crate::terminal); absent: a terminal window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_starts_in: Option<String>,
    /// Branches whose work stays off the Hub: patterns, `*` any run of
    /// characters (`/` included), `?` one (crate::git::branch_matches).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub private_branches: Vec<String>,
    /// Files or folders that keep a worktree (or the checkout) holding one
    /// off the Hub, committed or not.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub private_paths: Vec<String>,
    /// Saved from the app's settings window: until then the settings are the
    /// script's, and the app does not report (both would send for this PC).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub app: bool,
}

impl Config {
    pub fn base(&self) -> &str {
        self.base
            .as_deref()
            .filter(|b| !b.is_empty())
            .unwrap_or("origin/main")
    }

    pub fn slug(&self) -> &str {
        self.github_repo
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("Aurora-Viewer/Aurora-Viewer")
    }

    pub fn brief(&self) -> bool {
        self.brief != Some(false)
    }

    /// Turned on by the person on this PC, never by the Hub.
    pub fn answer_from_hub(&self) -> bool {
        self.answer_from_hub == Some(true)
    }

    /// Turned on by the person on this PC, never by the Hub.
    pub fn start_from_hub(&self) -> bool {
        self.start_from_hub == Some(true)
    }

    pub fn open_starts_in(&self) -> crate::terminal::OpenIn {
        crate::terminal::OpenIn::parse(self.open_starts_in.as_deref())
    }

    pub fn notify_after(&self) -> u64 {
        self.notify_after_seconds
            .unwrap_or(DEFAULT_NOTIFY_AFTER_SECONDS)
    }

    pub fn is_set_up(&self) -> bool {
        !self.hub.is_empty() && !self.repo.is_empty() && !self.machine.is_empty()
    }

    /// Work its person keeps off the Hub, as hub-reporter.ps1's Test-Private
    /// reads it: a folder on a matching branch, or holding one of the paths.
    /// Looked up on disk, without starting git: the hook asks it at every event.
    pub fn is_private(&self, dir: &Path, branch: Option<&str>) -> bool {
        branch.is_some_and(|b| {
            self.private_branches
                .iter()
                .any(|p| !p.is_empty() && crate::git::branch_matches(b, p))
        }) || self
            .private_paths
            .iter()
            .any(|p| !p.is_empty() && dir.join(p).exists())
    }

    /// Set up from the app, so the app reports.
    pub fn is_the_apps(&self) -> bool {
        self.app && self.is_set_up()
    }
}

/// The settings folder: `%APPDATA%\aurora-hub` or `~/.config/aurora-hub`, as the script's.
pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("AURORA_HUB_REPORTER_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    if cfg!(windows)
        && let Some(appdata) = std::env::var_os("APPDATA")
    {
        return PathBuf::from(appdata).join("aurora-hub");
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"));
    base.join("aurora-hub")
}

pub fn home_dir() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).map(PathBuf::from).unwrap_or_default()
}

pub struct Paths {
    pub dir: PathBuf,
}

impl Paths {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }
    pub fn config_file(&self) -> PathBuf {
        self.dir.join("reporter.json")
    }
    pub fn log_file(&self) -> PathBuf {
        self.dir.join("desktop.log")
    }
    /// The hook's mark per task: its time is the task's "agent active" time.
    pub fn agent_dir(&self) -> PathBuf {
        self.dir.join("agent")
    }
    /// The hook's record per Claude Code session.
    pub fn session_dir(&self) -> PathBuf {
        self.dir.join("sessions")
    }
    /// Each task's briefing, and what each session was shown of it.
    pub fn briefing_dir(&self) -> PathBuf {
        self.dir.join("briefing")
    }
    /// What Claude waits on that the Hub may answer, and the answers (crate::asks).
    pub fn asks_dir(&self) -> PathBuf {
        self.dir.join("asks")
    }
    /// The token, where no credential store answers (a Linux session without a Secret Service).
    pub fn token_file(&self) -> PathBuf {
        self.dir.join("token")
    }
    /// What the tray was told of already (opaque ids and reasons): a restart tells nothing again.
    pub fn notices_file(&self) -> PathBuf {
        self.dir.join("notices.json")
    }
}

pub fn load(paths: &Paths) -> Config {
    fs::read_to_string(paths.config_file())
        .ok()
        // A BOM from Windows PowerShell's Set-Content would stop serde.
        .and_then(|s| serde_json::from_str(s.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default()
}

pub fn save(paths: &Paths, config: &Config) -> io::Result<()> {
    let json = serde_json::to_string_pretty(config).map_err(io::Error::other)?;
    write_private(&paths.dir, &paths.config_file(), json.as_bytes())
}

/// Writes a file whole: a reader sees the old one or the new one, never half.
pub fn write_atomic(file: &Path, data: &[u8]) -> io::Result<()> {
    let dir = file.parent().unwrap_or(Path::new("."));
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        file.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    fs::write(&tmp, data)?;
    fs::rename(&tmp, file).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Writes a file only its user can read, whole (a rename), in a folder only they can open.
pub fn write_private(dir: &Path, file: &Path, data: &[u8]) -> io::Result<()> {
    make_private_dir(dir)?;
    let tmp = dir.join(format!(
        ".{}.{}",
        file.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    {
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut f = options.open(&tmp)?;
        io::Write::write_all(&mut f, data)?;
    }
    fs::rename(&tmp, file).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

fn make_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    // %APPDATA% is already private to its user; elsewhere the token's folder
    // must not be readable by anyone else.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_scripts_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().to_path_buf());
        fs::write(
            paths.config_file(),
            "\u{feff}{\"hub\":\"https://hub.example.org\",\"repo\":\"/src/aurora\",\"machine\":\"desk\",\"token\":\"t\",\"base\":\"origin/main\",\"githubRepo\":\"Aurora-Viewer/Aurora-Viewer\"}",
        )
        .unwrap();
        let c = load(&paths);
        assert_eq!(c.hub, "https://hub.example.org");
        assert_eq!(c.machine, "desk");
        assert_eq!(c.token.as_deref(), Some("t"));
        assert_eq!(c.slug(), "Aurora-Viewer/Aurora-Viewer");
        assert!(c.is_set_up());
    }

    #[test]
    fn reads_and_keeps_the_private_work() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().to_path_buf());
        fs::write(
            paths.config_file(),
            "{\"repo\":\"/src/aurora\",\"privateBranches\":[\"notes/*\"],\"privatePaths\":[\"NOTES.md\"]}",
        )
        .unwrap();
        let c = load(&paths);
        assert_eq!(c.private_branches, ["notes/*"]);
        assert_eq!(c.private_paths, ["NOTES.md"]);
        save(&paths, &c).unwrap();
        assert_eq!(load(&paths), c);
        // None listed: nothing written.
        save(&paths, &Config::default()).unwrap();
        assert!(
            !fs::read_to_string(paths.config_file())
                .unwrap()
                .contains("private")
        );
    }

    #[test]
    fn private_work() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        fs::create_dir_all(d.join("src")).unwrap();
        fs::write(d.join("MINE.md"), "").unwrap();
        let c = |branches: &[&str], paths: &[&str]| Config {
            private_branches: branches.iter().map(|s| s.to_string()).collect(),
            private_paths: paths.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        };
        let branch = Some("feat/chat-fix");
        assert!(!c(&[], &[]).is_private(d, branch));
        assert!(!c(&["notes/*"], &[]).is_private(d, branch));
        assert!(c(&["notes/*", "feat/*"], &[]).is_private(d, branch));
        assert!(!c(&["feat/*"], &[]).is_private(d, None));
        assert!(!c(&[], &["NOTES.md"]).is_private(d, branch));
        assert!(c(&[], &["MINE.md"]).is_private(d, branch));
        assert!(c(&[], &["src"]).is_private(d, None));
    }

    #[test]
    fn defaults() {
        let c = Config::default();
        assert_eq!(c.base(), "origin/main");
        assert_eq!(c.notify_after(), DEFAULT_NOTIFY_AFTER_SECONDS);
        assert!(!c.is_set_up());
    }

    #[test]
    fn saves_privately_without_an_empty_token() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path().join("aurora-hub"));
        let c = Config {
            hub: "https://hub.example.org".into(),
            ..Default::default()
        };
        save(&paths, &c).unwrap();
        let text = fs::read_to_string(paths.config_file()).unwrap();
        assert!(!text.contains("token"));
        assert_eq!(load(&paths), c);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(paths.config_file())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0);
            let mode = fs::metadata(&paths.dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0);
        }
    }
}
