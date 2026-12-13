// The tray app: reports this PC's tasks every minute, tells the person when
// one of their Claude sessions waits for them, shows their Act now count
// (the Hub's sidebar badge) and tells them when something enters it for a
// reason they chose in the Hub (the same as Web Push's), and opens the Hub.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt as _};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
use tauri_plugin_notification::NotificationExt;
use tauri_plugin_opener::OpenerExt;

use crate::config::{self, Config, Paths};
use crate::{
    asks, briefing, git, hook, hub, legacy, pending, report, sessions, starts, terminal, token,
};

const REPORT_EVERY: Duration = Duration::from_secs(60);
const WATCH_EVERY: Duration = Duration::from_secs(5);
/// At start, waits older than this were seen before (the app was restarted,
/// the PC logged in again): not announced again.
const ALREADY_SEEN_MINUTES: i64 = 10;
const TRAY_ICON: &[u8] = include_bytes!("../icons/tray.png");
const TRAY_WAITING: &[u8] = include_bytes!("../icons/tray-waiting.png");

/// What the tray shows.
#[derive(Default)]
struct Status {
    last_ok: Option<(DateTime<Utc>, u64)>,
    last_error: Option<String>,
    /// Sessions waiting for the person: what (`wait_text`), since when, and their Remote
    /// Control id while connected, the oldest first.
    waiting: Vec<(String, DateTime<Utc>, Option<String>)>,
    /// The waits already announced (session id and the wait's start), of the sessions still waiting.
    notified: HashSet<String>,
    /// The repository the Hub follows, asked once per address.
    slug: Option<(String, String)>,
    /// The Act now count, as the Hub's sidebar badge has it; None until the Hub answers, or once it can't.
    act: Option<u64>,
    /// What the tray was told of, kept on disk: the Hub it came from, ids last seen, reasons chosen.
    told: Told,
    /// Requests for the count that failed in a row: the count goes after a few.
    act_failures: u32,
    /// The menu's text as last drawn: redrawn only when it changes (a menu
    /// rebuilt while open closes on Linux).
    shown: String,
}

struct Shared {
    paths: Paths,
    status: Mutex<Status>,
    /// The token, read from the credential store once (each read may ask to unlock it).
    token: Mutex<Option<String>>,
    wake: Mutex<Sender<()>>,
    tray: Mutex<Option<TrayIcon>>,
    /// Claude Desktop starts waiting for their prompt, as kept on disk (crate::pending).
    pending: Mutex<Vec<pending::Pending>>,
}

type State = Arc<Shared>;

pub fn run(paths: Paths) {
    let (wake_tx, wake_rx) = mpsc::channel();
    let token = token::load(&paths);
    let paths_for_told = Paths::new(paths.dir.clone());
    let shared: State = Arc::new(Shared {
        paths,
        status: Mutex::new(Status {
            told: load_told(&paths_for_told),
            ..Status::default()
        }),
        token: Mutex::new(token),
        wake: Mutex::new(wake_tx),
        tray: Mutex::new(None),
        pending: Mutex::new(pending::load(&pending::file(&paths_for_told))),
    });

    let app = tauri::Builder::default()
        // A second start (the Start menu, the Dock) opens the settings of the one running.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            open_settings(app)
        }))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(shared.clone())
        .invoke_handler(tauri::generate_handler![
            get_setup,
            pick_folder,
            save_setup,
            preview_report,
            open_hub,
            forget
        ])
        .setup(move |app| {
            // A tray app: no Dock icon.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            let handle = app.handle().clone();
            let tray = TrayIconBuilder::with_id("main")
                .icon(Image::from_bytes(TRAY_ICON)?)
                .tooltip("Aurora Hub")
                .menu(&build_menu(&handle, &shared)?)
                .show_menu_on_left_click(true)
                .on_menu_event(|app, event| on_menu(app, event.id().as_ref()))
                .build(app)?;
            *shared.tray.lock().unwrap() = Some(tray);

            repoint_hook();
            spawn_reporter(handle.clone(), shared.clone(), wake_rx);
            spawn_watcher(handle.clone(), shared.clone());
            spawn_asker(shared.clone());
            spawn_starter(handle.clone(), shared.clone());
            spawn_prompt_waiter(handle.clone(), shared.clone());
            let config = config::load(&shared.paths);
            if !config.is_the_apps() || shared.token.lock().unwrap().is_none() {
                open_settings(&handle);
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("the app starts");

    app.run(|_, event| {
        // Closing the settings window leaves the tray running; Quit ends it.
        if let RunEvent::ExitRequested {
            api, code: None, ..
        } = event
        {
            api.prevent_exit();
        }
    });
}

/// An update or a move (NSIS to MSI, another folder) changes where the app
/// is: the hook in Claude's settings follows it. An update that listens to
/// more events adds them to a hook an older version installed.
fn repoint_hook() {
    let file = hook::claude_settings_file();
    let (Some(current), Ok(exe)) = (hook::installed_command(&file), hook::installed_exe()) else {
        return;
    };
    let wanted = hook::command_for(&exe);
    if current != wanted || hook::state(&file) == Some("partial") {
        let _ = hook::set(&file, Some(&wanted));
    }
}

fn on_menu(app: &AppHandle, id: &str) {
    let state = app.state::<State>();
    match id {
        "open" => {
            let _ = open_hub(app.clone());
        }

        "report" => {
            let _ = state.wake.lock().unwrap().send(());
        }
        "settings" => open_settings(app),
        "quit" => app.exit(0),
        _ => {
            // A waiting session connected to Remote Control: the session itself, at claude.ai.
            if let Some(remote) = id.strip_prefix(SESSION_ITEM).and_then(sessions::remote_id) {
                let _ = app
                    .opener()
                    .open_url(sessions::remote_url(&remote), None::<&str>);
            }
        }
    }
}

fn open_settings(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("settings") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
        return;
    }
    let _ = WebviewWindowBuilder::new(app, "settings", WebviewUrl::App("index.html".into()))
        .title("Aurora Hub")
        .inner_size(560.0, 720.0)
        .min_inner_size(440.0, 480.0)
        .build();
}

fn ago(t: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let mins = (now - t).num_minutes().max(0);
    match mins {
        0 => "just now".into(),
        1..=59 => format!("{mins} min"),
        _ => format!("{} h {} min", mins / 60, mins % 60),
    }
}

/// "the main checkout, a question on #3935": where a session waits, for what, and its PR.
fn wait_text(w: &sessions::Seen) -> String {
    let mut text = place_name(&w.place).to_string();
    match w.session.waiting_for.as_deref() {
        Some("question") => text.push_str(", a question"),
        Some("permission") => text.push_str(", an approval"),
        Some("reply") => text.push_str(", your reply"),
        _ => {}
    }
    if let Some(pr) = w.session.pr {
        text.push_str(&format!(" on #{pr}"));
    }
    text
}

/// The notification's title: what the session waits for.
fn wait_title(w: &sessions::Seen) -> &'static str {
    match w.session.waiting_for.as_deref() {
        Some("question") => "Claude asks you a question",
        Some("permission") => "Claude asks for your approval",
        Some("reply") => "Claude waits for your reply",
        _ => "Claude is waiting for you",
    }
}

/// A notice's title: why something entered Act now (the Hub's push reasons, src/push/reasons.ts).
/// No title or number comes with it: the token reads the count and the reasons, nothing else.
fn notice_title(reason: &str) -> &'static str {
    match reason {
        "ci-failed" => "CI failed on your PR",
        "changes-asked" => "Changes were asked on your PR",
        "conflict" => "Your PR conflicts with main",
        "to-test" => "An issue is given to you to test",
        "qa-failed" => "Your fix failed the QA's test",
        "decision" => "A PR needs your decision",
        "collision" => "A task of yours runs into someone else's work",
        _ => "Something needs you in Aurora Hub",
    }
}

/// An id told stays known this long after it was last seen, as Web Push keeps its marks:
/// an item that leaves Act now a while (a limit, a sync gap) isn't news when it comes back.
const TOLD_KEEP_HOURS: i64 = 48;

/// What the tray was told of, for one Hub: kept in `notices.json`, so a restart tells nothing again.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
struct Told {
    /// The Hub these are from: another Hub (or none yet) starts over, primed.
    hub: String,
    /// Each id, and when it was last in an answer (seconds since 1970).
    seen: std::collections::HashMap<String, i64>,
    /// The reasons chosen at the last answer.
    reasons: Vec<String>,
}

fn load_told(paths: &Paths) -> Told {
    std::fs::read_to_string(paths.notices_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_told(paths: &Paths, told: &Told) {
    if let Ok(json) = serde_json::to_string(told) {
        let _ = std::fs::write(paths.notices_file(), json);
    }
}

/// What to notify of in a new answer from `hub`: what wasn't seen in the last two days. The first
/// answer from a Hub primes (what it holds was there before), and so does a reason just chosen in
/// the Hub, as Web Push does: nothing is announced for them at once.
fn new_notices(s: &mut Status, hub: &str, act: &hub::Act, now: DateTime<Utc>) -> Vec<hub::Notice> {
    let primed = s.told.hub == hub;
    if !primed {
        s.told = Told {
            hub: hub.to_string(),
            ..Told::default()
        };
    }
    let fresh: Vec<hub::Notice> = act
        .notices
        .iter()
        .filter(|n| {
            primed && s.told.reasons.contains(&n.reason) && !s.told.seen.contains_key(&n.id)
        })
        .cloned()
        .collect();
    for n in &act.notices {
        s.told.seen.insert(n.id.clone(), now.timestamp());
    }
    s.told
        .seen
        .retain(|_, at| now.timestamp() - *at < TOLD_KEEP_HOURS * 3600);
    s.told.reasons = act.reasons.clone();
    s.act = Some(act.act);
    s.act_failures = 0;
    fresh
}

/// The count can't be had: a refused token or a Hub without it says so at once, the rest after a
/// few tries; until then the last count stays. The first failure of a run is logged.
fn act_failed(s: &mut Status, e: &hub::Error) -> bool {
    s.act_failures += 1;
    if matches!(e, hub::Error::Status(401 | 403 | 404, _)) || s.act_failures >= 3 {
        s.act = None;
    }
    s.act_failures == 1
}

fn place_name(place: &str) -> &str {
    if place.is_empty() {
        "the main checkout"
    } else {
        place
    }
}

fn status_line(s: &Status, config: &Config, has_token: bool) -> String {
    if config.is_set_up() && !config.app {
        return "Set up for the PowerShell reporter: open Settings to move to the app".into();
    }
    if !config.is_set_up() {
        return "Not set up: open Settings".into();
    }
    if !has_token {
        return "No report token: open Settings".into();
    }
    match (&s.last_error, s.last_ok) {
        (Some(e), _) => format!("Not reporting: {e}"),
        (None, Some((at, n))) => format!(
            "Reported {n} task{} at {}",
            if n == 1 { "" } else { "s" },
            at.with_timezone(&Local).format("%H:%M")
        ),
        (None, None) => "Starting…".into(),
    }
}

/// A waiting session's menu line opens it when it has a Remote Control id: `session:<id>`.
const SESSION_ITEM: &str = "session:";

/// What a waiting session's menu line opens: the session, else the Hub.
fn wait_item(remote: Option<&str>) -> String {
    remote.map_or_else(|| "open".into(), |r| format!("{SESSION_ITEM}{r}"))
}

/// The menu's lines: the status, then the Act now count, then each wait, each with the
/// menu id of what it opens.
fn menu_text(shared: &Shared, now: DateTime<Utc>) -> (String, Vec<(String, String)>) {
    let config = config::load(&shared.paths);
    let has_token = shared.token.lock().unwrap().is_some();
    let s = shared.status.lock().unwrap();
    let mut line = status_line(&s, &config, has_token);
    if line.chars().count() > 80 {
        line = line.chars().take(79).collect::<String>() + "…";
    }
    let mut waits: Vec<(String, String)> = Vec::new();
    if let Some(n) = s.act.filter(|n| *n > 0) {
        waits.push((format!("{n} to act on: open the Hub"), "open".into()));
    }
    waits.extend(s.waiting.iter().map(|(what, since, remote)| {
        (
            format!("Waiting for you: {what} ({})", ago(*since, now)),
            wait_item(remote.as_deref()),
        )
    }));
    (line, waits)
}

fn build_menu(app: &AppHandle, shared: &Shared) -> tauri::Result<Menu<tauri::Wry>> {
    let (line, waits) = menu_text(shared, Utc::now());
    let set_up = config::load(&shared.paths).is_the_apps();
    let menu = Menu::new(app)?;
    menu.append(&MenuItem::with_id(
        app,
        "status",
        line,
        false,
        None::<&str>,
    )?)?;
    for (text, id) in waits {
        menu.append(&MenuItem::with_id(app, id, text, true, None::<&str>)?)?;
    }
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(
        app,
        "open",
        "Open the Hub",
        set_up,
        None::<&str>,
    )?)?;
    menu.append(&MenuItem::with_id(
        app,
        "report",
        "Report now",
        set_up,
        None::<&str>,
    )?)?;
    menu.append(&MenuItem::with_id(
        app,
        "settings",
        "Settings…",
        true,
        None::<&str>,
    )?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(
        app,
        "quit",
        "Quit Aurora Hub",
        true,
        None::<&str>,
    )?)?;
    Ok(menu)
}

/// Redraws the tray when what it shows changed; menus are built on the main thread.
fn refresh_tray(app: &AppHandle) {
    let shared = app.state::<State>().inner().clone();
    let (line, waits) = menu_text(&shared, Utc::now());
    // A session newly linked changes what its line opens: the menu is built again.
    let text = format!(
        "{line}\n{}",
        waits
            .iter()
            .map(|(t, id)| format!("{t} {id}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    {
        let mut s = shared.status.lock().unwrap();
        if s.shown == text {
            return;
        }
        s.shown = text;
    }
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        let Ok(menu) = build_menu(&handle, &shared) else {
            return;
        };
        let (waiting, act) = {
            let s = shared.status.lock().unwrap();
            (s.waiting.len(), s.act)
        };
        if let Some(tray) = shared.tray.lock().unwrap().as_ref() {
            let _ = tray.set_menu(Some(menu));
            let icon = if waiting > 0 { TRAY_WAITING } else { TRAY_ICON };
            if let Ok(img) = Image::from_bytes(icon) {
                let _ = tray.set_icon(Some(img));
            }
            let _ = tray.set_tooltip(Some(tooltip(waiting, act)));
            // Next to the icon (macOS; Linux where the panel shows a label): the Hub's badge, or the
            // waits seen here when they aren't in it yet.
            let _ = tray.set_title(match act.unwrap_or(0).max(waiting as u64) {
                0 => None,
                n => Some(n.to_string()),
            });
        }
    });
}

/// The tray's tooltip: the Act now count, which counts the sessions waiting too (the menu lists
/// them); the waits alone while the Hub hasn't given the count.
fn tooltip(waiting: usize, act: Option<u64>) -> String {
    match (act, waiting) {
        (Some(n), _) if n > 0 => format!("Aurora Hub: {n} to act on"),
        (_, 0) => "Aurora Hub".into(),
        (_, 1) => "Aurora Hub: a session is waiting for you".into(),
        (_, n) => format!("Aurora Hub: {n} sessions are waiting for you"),
    }
}

fn log(paths: &Paths, message: &str) {
    use std::io::Write;
    let file = paths.log_file();
    if std::fs::metadata(&file).is_ok_and(|m| m.len() > 200 * 1024) {
        let _ = std::fs::remove_file(&file);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(file)
    {
        let _ = writeln!(f, "{} {message}", Local::now().format("%Y-%m-%dT%H:%M:%S"));
    }
}

/// The repository the Hub follows, asked once per address, else the one saved at setup.
fn slug_for(shared: &Shared, config: &Config, client: &hub::Client) -> String {
    if let Some((h, s)) = shared.status.lock().unwrap().slug.clone()
        && h == config.hub
    {
        return s;
    }
    match client.repo() {
        Ok(s) => {
            shared.status.lock().unwrap().slug = Some((config.hub.clone(), s.clone()));
            s
        }
        Err(_) => config.slug().to_string(),
    }
}

fn report_once(shared: &Shared, config: &Config, tok: &str) -> Result<u64, String> {
    let client = hub::Client::new(&config.hub, tok).map_err(|e| e.to_string())?;
    let slug = slug_for(shared, config, &client);
    let report = report::build(config, &shared.paths, &slug, Utc::now());
    client.send(&report).map_err(|e| e.to_string())
}

/// The briefing of this PC's tasks, kept for the hook; none when turned off.
/// A Hub too old to answer, or not answering, leaves the files to age out.
fn brief_once(paths: &Paths, config: &Config, tok: &str) {
    let dir = paths.briefing_dir();
    if !config.brief() {
        briefing::clear(&dir);
        return;
    }
    let answer = hub::Client::new(&config.hub, tok).and_then(|c| c.briefing(&config.machine));
    if let Ok(b) = answer {
        let _ = briefing::store(&dir, &b);
    }
}

/// The Act now count and what to notify of.
fn act_once(config: &Config, tok: &str) -> Result<hub::Act, hub::Error> {
    hub::Client::new(&config.hub, tok)?.act()
}

fn spawn_reporter(app: AppHandle, shared: State, wake: Receiver<()>) {
    std::thread::spawn(move || {
        log(
            &shared.paths,
            &format!("aurora-hub {} started", report::VERSION),
        );
        loop {
            // Read again each time: new settings apply without a restart.
            let config = config::load(&shared.paths);
            let tok = shared.token.lock().unwrap().clone();
            // Only once saved from the app: the script may still report with these settings.
            if let (true, Some(tok)) = (config.is_the_apps(), tok) {
                let result = report_once(&shared, &config, &tok);
                // The tray's count and notices, after the report.
                let answer = act_once(&config, &tok);
                if let Err(e) = &answer {
                    let first = act_failed(&mut shared.status.lock().unwrap(), e);
                    if first {
                        log(&shared.paths, &format!("Act now count failed: {e}"));
                    }
                }
                if let Ok(act) = answer {
                    let (fresh, told) = {
                        let mut s = shared.status.lock().unwrap();
                        let fresh = new_notices(&mut s, &config.hub, &act, Utc::now());
                        (fresh, s.told.clone())
                    };
                    save_told(&shared.paths, &told);
                    // Several at once (back from a while away): one line for them all.
                    if fresh.len() > 2 {
                        let _ = app
                            .notification()
                            .builder()
                            .title(format!("{} new to act on", fresh.len()))
                            .body("Open the Hub to see them.")
                            .show();
                    } else {
                        for n in fresh {
                            let _ = app
                                .notification()
                                .builder()
                                .title(notice_title(&n.reason))
                                .body("Open the Hub to see it.")
                                .show();
                        }
                    }
                }
                // Last, so a slow Hub never holds back the tray's count; only after a
                // report it took. A new task's briefing comes with the next snapshot.
                if result.is_ok() {
                    brief_once(&shared.paths, &config, &tok);
                }
                let mut s = shared.status.lock().unwrap();
                match result {
                    Ok(n) => {
                        if s.last_error.is_some() {
                            log(&shared.paths, "reporting again");
                        }
                        s.last_ok = Some((Utc::now(), n));
                        s.last_error = None;
                    }
                    Err(e) => {
                        if s.last_error.as_deref() != Some(e.as_str()) {
                            log(&shared.paths, &format!("report failed: {e}"));
                        }
                        s.last_error = Some(e);
                    }
                }
            }
            refresh_tray(&app);
            match wake.recv_timeout(REPORT_EVERY) {
                Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    });
}

/// How often the tray passes this PC's asks to the Hub and its answers back (crate::asks).
const ASKS_EVERY: Duration = Duration::from_secs(2);

/// Passes the asks Claude's sessions wait on to the Hub while "Answer from the Hub" is on, and
/// the answers given there to their hooks. Only while some wait, and once more when none does,
/// which clears them on the Hub.
fn spawn_asker(shared: State) {
    std::thread::spawn(move || {
        let mut sent_some = false;
        let mut failing = false;
        loop {
            std::thread::sleep(ASKS_EVERY);
            let config = config::load(&shared.paths);
            let dir = shared.paths.asks_dir();
            // Read either way: it takes away what hooks killed with their session left.
            let held = asks::pending(&dir, std::time::SystemTime::now());
            let asks = if config.answer_from_hub() {
                held
            } else {
                Vec::new()
            };
            if asks.is_empty() && !sent_some {
                continue;
            }
            let tok = shared.token.lock().unwrap().clone();
            let (true, Some(tok)) = (config.is_the_apps(), tok) else {
                continue;
            };
            let result =
                hub::Client::new(&config.hub, &tok).and_then(|c| c.asks(&config.machine, &asks));
            match result {
                Ok(answers) => {
                    sent_some = !asks.is_empty();
                    failing = false;
                    for a in answers.iter().filter(|a| asks.iter().any(|k| k.id == a.id)) {
                        let _ = asks::store_answer(&dir, a);
                    }
                }
                Err(e) => {
                    if !failing {
                        log(
                            &shared.paths,
                            &format!("passing asks to the Hub failed: {e}"),
                        );
                    }
                    failing = true;
                }
            }
        }
    });
}

/// Asks the Hub what its person asked this PC to start, while "Let me start tasks from the Hub"
/// is ticked, and puts each to them here before doing anything (crate::starts).
fn spawn_starter(app: AppHandle, shared: State) {
    std::thread::spawn(move || {
        // Requests already put to the person, kept two hours (the Hub's hour, and some): never twice.
        let mut put: std::collections::HashMap<String, std::time::Instant> = Default::default();
        // Outcomes the Hub didn't take yet (it was out of reach): sent again at each ask, for an hour.
        let mut unsent: Vec<(String, starts::Outcome, std::time::Instant)> = Vec::new();
        let mut failing = false;
        loop {
            std::thread::sleep(starts::ASK_EVERY);
            put.retain(|_, at| at.elapsed() < Duration::from_secs(2 * 3600));
            let config = config::load(&shared.paths);
            if !config.start_from_hub() {
                continue;
            }
            let tok = shared.token.lock().unwrap().clone();
            let (true, Some(tok)) = (config.is_the_apps(), tok) else {
                continue;
            };
            let Ok(client) = hub::Client::new(&config.hub, &tok) else {
                continue;
            };
            unsent.retain(|(id, outcome, at)| {
                at.elapsed() < Duration::from_secs(3600) && client.settle(id, outcome).is_err()
            });
            let orders = match client.starts(&config.machine) {
                Ok(o) => {
                    failing = false;
                    o
                }
                Err(e) => {
                    if !failing {
                        log(
                            &shared.paths,
                            &format!("asking the Hub what to start failed: {e}"),
                        );
                    }
                    failing = true;
                    continue;
                }
            };
            // A few at a time: a Hub gone wrong can't bury the person in dialogs.
            // One waiting for its prompt (the app started again before the Hub heard it opened)
            // is never asked again.
            let waiting: HashSet<String> = shared
                .pending
                .lock()
                .unwrap()
                .iter()
                .map(|p| p.order.id.clone())
                .collect();
            let fresh: Vec<_> = orders
                .into_iter()
                .filter(|o| !put.contains_key(&o.id) && !waiting.contains(&o.id))
                .take(3)
                .collect();
            for order in fresh {
                put.insert(order.id.clone(), std::time::Instant::now());
                let Some((outcome, note, known)) = start_one(&app, &config, &client, &order) else {
                    continue;
                };
                // Opened, its prompt not sent: the Hub hears it opened, then (and claims) that it
                // started once the hook sees it (spawn_prompt_waiter); without the hook, at once.
                let hook = hook::installed_command(&hook::claude_settings_file()).is_some();
                if outcome.opened.as_deref() == Some("desktop") && hook {
                    let mut p = pending::Pending {
                        order: order.clone(),
                        outcome,
                        since: crate::text::iso(Utc::now()),
                        known,
                        told: false,
                    };
                    match tell_opened(&client, &p) {
                        OpenedReply::Yes => p.told = true,
                        // A Hub before the opened state: started at once, as it was.
                        OpenedReply::OlderHub => {
                            settle_and_tell(&app, &client, &mut unsent, &p.order, &p.outcome, None);
                            continue;
                        }
                        OpenedReply::Gone => {
                            request_gone(&app, &p.order);
                            continue;
                        }
                        OpenedReply::NotYet => {}
                    }
                    let mut list = shared.pending.lock().unwrap();
                    list.push(p);
                    pending::save(&pending::file(&shared.paths), &list);
                    drop(list);
                    let _ = app
                        .notification()
                        .builder()
                        .title(format!("Claude Desktop opened for #{}", order.number))
                        .body("Send its prompt to start: the Hub claims it once you do.")
                        .show();
                    continue;
                }
                settle_and_tell(
                    &app,
                    &client,
                    &mut unsent,
                    &order,
                    &outcome,
                    note.as_deref(),
                );
            }
        }
    });
}

/// What the Hub said to "opened".
enum OpenedReply {
    Yes,
    /// It doesn't know the state (400): it gets "started" at once instead.
    OlderHub,
    /// The request ended there (404).
    Gone,
    /// Out of reach: told again later.
    NotYet,
}

fn tell_opened(client: &hub::Client, p: &pending::Pending) -> OpenedReply {
    let mut opened = p.outcome.clone();
    opened.state = "opened".into();
    match client.settle(&p.order.id, &opened) {
        Ok(()) => OpenedReply::Yes,
        Err(hub::Error::Status(400, _)) => OpenedReply::OlderHub,
        Err(hub::Error::Status(404, _)) => OpenedReply::Gone,
        Err(_) => OpenedReply::NotYet,
    }
}

/// Sends an outcome and tells its person: what the Hub took, or that the request ended there
/// (nothing claimed); out of reach, it is sent again later (`unsent`) and told as sent.
fn settle_and_tell(
    app: &AppHandle,
    client: &hub::Client,
    unsent: &mut Vec<(String, starts::Outcome, std::time::Instant)>,
    order: &starts::Order,
    outcome: &starts::Outcome,
    note: Option<&str>,
) {
    match client.settle(&order.id, outcome) {
        Err(hub::Error::Status(404, _)) if outcome.state == "started" => {
            request_gone(app, order);
            return;
        }
        Err(hub::Error::Status(..)) => {}
        Err(_) => unsent.push((order.id.clone(), outcome.clone(), std::time::Instant::now())),
        Ok(()) => {}
    }
    tell(app, order, outcome, note);
}

/// The request ended on the Hub before it heard Claude started: nothing claimed there.
fn request_gone(app: &AppHandle, order: &starts::Order) {
    let what = if order.is_review() {
        "Claim the review"
    } else {
        "Claim it"
    };
    let _ = app
        .notification()
        .builder()
        .title(format!("#{}: the Hub's request ended", order.number))
        .body(format!(
            "In {}: the request ended on the Hub before it heard how it went, so nothing was claimed. {what} from the Hub.",
            order.name
        ))
        .show();
}

/// Claude Desktop starts waiting for their prompt (crate::pending): the Hub told each opened
/// (again, if it was out of reach), then started once the hook sees a new session in the task's
/// folder, or failed once its time is up. Apart from the starter, whose dialogs wait for an answer.
fn spawn_prompt_waiter(app: AppHandle, shared: State) {
    std::thread::spawn(move || {
        let mut unsent: Vec<(String, starts::Outcome, std::time::Instant)> = Vec::new();
        loop {
            std::thread::sleep(Duration::from_secs(3));
            if shared.pending.lock().unwrap().is_empty() && unsent.is_empty() {
                continue;
            }
            let config = config::load(&shared.paths);
            let tok = shared.token.lock().unwrap().clone();
            let (true, Some(tok)) = (config.is_the_apps(), tok) else {
                continue;
            };
            let Ok(client) = hub::Client::new(&config.hub, &tok) else {
                continue;
            };
            unsent.retain(|(id, outcome, at)| {
                at.elapsed() < Duration::from_secs(3600) && client.settle(id, outcome).is_err()
            });
            let now = Utc::now();
            let seen = sessions::read(&shared.paths.session_dir(), now);
            // Taken out while the Hub is asked, so no lock is held over the network.
            let list = std::mem::take(&mut *shared.pending.lock().unwrap());
            let mut kept = Vec::new();
            for mut p in list {
                if !p.told {
                    match tell_opened(&client, &p) {
                        OpenedReply::Yes => p.told = true,
                        // A Hub before the opened state: started at once, as the starter does.
                        OpenedReply::OlderHub => {
                            settle_and_tell(&app, &client, &mut unsent, &p.order, &p.outcome, None);
                            continue;
                        }
                        OpenedReply::Gone => {
                            request_gone(&app, &p.order);
                            continue;
                        }
                        OpenedReply::NotYet => {}
                    }
                }
                let started = pending::started(&seen, &p);
                if !started && now - p.since() <= pending::SEND_WITHIN {
                    kept.push(p);
                    continue;
                }
                let mut outcome = p.outcome.clone();
                if !started {
                    outcome.state = "failed".into();
                    outcome.error = Some(format!(
                        "Claude Desktop's prompt wasn't sent within {} minutes",
                        pending::SEND_WITHIN.num_minutes()
                    ));
                }
                match client.settle(&p.order.id, &outcome) {
                    // Out of reach: sent again at the next turn, for a while.
                    Err(hub::Error::Network(_)) if now - p.since() <= pending::KEEP_UNSENT => {
                        kept.push(p);
                    }
                    Err(hub::Error::Network(e)) => log(
                        &shared.paths,
                        &format!("#{}: the Hub never heard how it went ({e})", p.order.number),
                    ),
                    Err(hub::Error::Status(404, _)) if started => request_gone(&app, &p.order),
                    _ => tell(&app, &p.order, &outcome, None),
                }
            }
            let mut list = shared.pending.lock().unwrap();
            list.extend(kept);
            pending::save(&pending::file(&shared.paths), &list);
        }
    });
}

/// Tells its person how a request went, and where Claude shows (`note`: why not where they chose).
fn tell(app: &AppHandle, order: &starts::Order, outcome: &starts::Outcome, note: Option<&str>) {
    let attach = outcome.agent.as_deref().unwrap_or(&order.name);
    let where_ = match outcome.opened.as_deref() {
        Some("desktop") => "In Claude Desktop.".to_string(),
        Some("terminal") => format!(
            "Open in a terminal window (closing it leaves it running: claude attach {attach})."
        ),
        _ => format!(
            "{}claude attach {attach} opens it.",
            note.map(|n| format!("{n}. ")).unwrap_or_default()
        ),
    };
    let (title, body) = match outcome.state.as_str() {
        "started" if order.is_review() => (
            format!("Claude reviews #{}", order.number),
            format!(
                "In {}. {where_} It waits for your word before posting.",
                order.name
            ),
        ),
        "started" => (
            format!("Claude started on #{}", order.number),
            format!("In the task {}. {where_}", order.name),
        ),
        "failed" => (
            format!("Couldn't start #{}", order.number),
            outcome.error.clone().unwrap_or_default(),
        ),
        _ => return,
    };
    let _ = app.notification().builder().title(title).body(body).show();
}

/// One request: what it takes checked, put to the person here, then carried out, with why it
/// doesn't show where they chose. None when it went meanwhile (an hour passed while the dialog
/// waited, the Hub restarted): nothing was done.
fn start_one(
    app: &AppHandle,
    config: &Config,
    client: &hub::Client,
    order: &starts::Order,
) -> Option<(starts::Outcome, Option<String>, Vec<String>)> {
    let out = |state: &str, error: Option<String>, agent: Option<String>| starts::Outcome {
        machine: config.machine.clone(),
        state: state.into(),
        error,
        agent,
        opened: None,
    };
    if let Err(why) = starts::check(order, config.slug()) {
        return Some((out("failed", Some(why), None), None, Vec::new()));
    }
    let repo = PathBuf::from(&config.repo);
    // What it would fail on, said before the person is asked.
    let tools = match starts::ready(order, &repo) {
        Ok(t) => t,
        Err(why) => return Some((out("failed", Some(why), None), None, Vec::new())),
    };
    let (asks, heading) = if order.is_review() {
        ("Review", "Aurora Hub: start a review")
    } else {
        ("Start work on", "Aurora Hub: start a task")
    };
    let _ = app
        .notification()
        .builder()
        .title(format!("{asks} #{}?", order.number))
        .body("Asked from the Hub: answer in the dialog.")
        .show();
    let yes = app
        .dialog()
        .message(starts::question(
            order,
            &starts::work_dir(&repo),
            tools.reuse,
            config.open_starts_in(),
        ))
        .title(heading)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Start".into(),
            "Not now".into(),
        ))
        .blocking_show();
    if !yes {
        return Some((out("refused", None, None), None, Vec::new()));
    }
    // Still asked: the person may have answered long after the hour.
    let still = client
        .starts(&config.machine)
        .map(|l| l.iter().any(|o| o.id == order.id))
        .unwrap_or(true);
    if !still {
        let _ = app
            .notification()
            .builder()
            .title(format!("#{} not started", order.number))
            .body(
                "The request ended on the Hub meanwhile (an hour passed). Ask again from the Hub.",
            )
            .show();
        return None;
    }
    let open_link = |url: &str| {
        // On Linux, xdg-open with the session's environment, not the opener's AppImage one.
        #[cfg(target_os = "linux")]
        return terminal::xdg_open(url);
        #[cfg(not(target_os = "linux"))]
        app.opener()
            .open_url(url, None::<&str>)
            .map_err(|e| e.to_string())
    };
    // The sessions in the task's folder before Claude Desktop opens: never the one it starts.
    let known = pending::known(
        &sessions::read(&app.state::<State>().paths.session_dir(), Utc::now()),
        &order.name,
    );
    Some(
        match starts::carry_out(order, &repo, &tools, config.open_starts_in(), &open_link) {
            Ok(s) => {
                if let Some(n) = &s.note {
                    log(
                        &app.state::<State>().paths,
                        &format!("#{}: {n}", order.number),
                    );
                }
                let mut o = out("started", None, s.agent);
                o.opened = Some(s.opened.as_str().into());
                (o, s.note, known)
            }
            Err(e) => (out("failed", Some(e), None), None, Vec::new()),
        },
    )
}

fn spawn_watcher(app: AppHandle, shared: State) {
    std::thread::spawn(move || {
        let mut first = true;
        loop {
            let config = config::load(&shared.paths);
            let now = Utc::now();
            let mut waiting: Vec<sessions::Seen> = sessions::read(&shared.paths.session_dir(), now)
                .into_iter()
                .filter(|s| s.session.state == "waiting")
                .collect();
            waiting.sort_by_key(|w| w.at);
            let after = config.notify_after() as i64;
            let mut announce = Vec::new();
            {
                let mut s = shared.status.lock().unwrap();
                let keys: HashSet<String> = waiting
                    .iter()
                    .map(|w| format!("{}/{}", w.session.id, w.at.timestamp()))
                    .collect();
                // Only the waits still going are remembered.
                s.notified.retain(|k| keys.contains(k));
                for w in &waiting {
                    let key = format!("{}/{}", w.session.id, w.at.timestamp());
                    let waited = (now - w.at).num_seconds();
                    if first && waited >= ALREADY_SEEN_MINUTES * 60 {
                        s.notified.insert(key);
                    } else if after > 0 && waited >= after && s.notified.insert(key) {
                        announce.push((wait_title(w), wait_text(w)));
                    }
                }
                s.waiting = waiting
                    .iter()
                    .map(|w| (wait_text(w), w.at, w.session.remote.clone()))
                    .collect();
            }
            first = false;
            for (title, what) in announce {
                let _ = app
                    .notification()
                    .builder()
                    .title(title)
                    .body(format!("In {what}"))
                    .show();
            }
            refresh_tray(&app);
            std::thread::sleep(WATCH_EVERY);
        }
    });
}

// --- The settings window's commands. Those that may wait (git, the
// keychain, the network, other programs) are async: off the main thread.

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SetupInfo {
    version: String,
    hub: String,
    repo: String,
    machine: String,
    default_machine: String,
    token_hint: Option<String>,
    notify_after_seconds: u64,
    brief: bool,
    answer_from_hub: bool,
    start_from_hub: bool,
    open_starts_in: String,
    hook_installed: bool,
    claude_settings_file: String,
    autostart: bool,
    script_installed: bool,
    script_hook: bool,
    status: String,
}

fn machine_name() -> String {
    // GUI apps seldom get $HOSTNAME, and `hostname` isn't installed everywhere.
    let name = if cfg!(windows) {
        std::env::var("COMPUTERNAME").ok()
    } else if cfg!(target_os = "linux") {
        std::fs::read_to_string("/proc/sys/kernel/hostname").ok()
    } else {
        let mut cmd = std::process::Command::new("scutil");
        cmd.args(["--get", "ComputerName"]);
        cmd.output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let name: String = name.unwrap_or_default().trim().chars().take(40).collect();
    if name.is_empty() { "pc".into() } else { name }
}

#[tauri::command]
async fn get_setup(app: AppHandle, state: tauri::State<'_, State>) -> Result<SetupInfo, String> {
    let paths = &state.paths;
    let config = config::load(paths);
    let file = hook::claude_settings_file();
    let tok = state.token.lock().unwrap().clone();
    let status = status_line(&state.status.lock().unwrap(), &config, tok.is_some());
    Ok(SetupInfo {
        version: env!("CARGO_PKG_VERSION").into(),
        hub: config.hub.clone(),
        repo: config.repo.clone(),
        machine: config.machine.clone(),
        default_machine: machine_name(),
        token_hint: tok.as_deref().map(token::masked),
        notify_after_seconds: config.notify_after(),
        brief: config.brief(),
        answer_from_hub: config.answer_from_hub(),
        start_from_hub: config.start_from_hub(),
        open_starts_in: config.open_starts_in().as_str().into(),
        hook_installed: hook::installed_command(&file).is_some(),
        claude_settings_file: file.to_string_lossy().into_owned(),
        autostart: app.autolaunch().is_enabled().unwrap_or(false),
        script_installed: legacy::installed(),
        script_hook: hook::has_script_hook(&file),
        status,
    })
}

#[tauri::command]
async fn pick_folder(app: AppHandle) -> Option<String> {
    app.dialog()
        .file()
        .blocking_pick_folder()
        .and_then(|f| f.into_path().ok())
        .map(|p| p.to_string_lossy().into_owned())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetupInput {
    hub: String,
    repo: String,
    machine: String,
    /// Empty: keep the saved one.
    token: String,
    hook: bool,
    autostart: bool,
    notify_after_seconds: u64,
    /// Absent from an older window: on.
    #[serde(default = "on")]
    brief: bool,
    /// Absent from an older window: off.
    #[serde(default)]
    answer_from_hub: bool,
    /// Absent from an older window: off.
    #[serde(default)]
    start_from_hub: bool,
    /// "terminal", "background" or "desktop"; absent from an older window: the saved one.
    #[serde(default)]
    open_starts_in: Option<String>,
}

fn on() -> bool {
    true
}

/// Checks the settings with one report, as the script's -Setup did, and keeps
/// them only when the Hub took it.
#[tauri::command]
async fn save_setup(
    app: AppHandle,
    state: tauri::State<'_, State>,
    input: SetupInput,
) -> Result<String, String> {
    let unchanged = |e: String| format!("{e} Nothing was changed.");
    let paths = &state.paths;
    let old = config::load(paths);
    let hub_address = input.hub.trim().trim_end_matches('/').to_string();
    if !hub::is_safe_address(&hub_address) {
        return Err(unchanged(
            "Give the Hub's https:// address (plain http only works for this PC: localhost, 127.0.0.1, [::1]).".into(),
        ));
    }
    let repo = git::resolve_repo(&PathBuf::from(input.repo.trim())).ok_or_else(|| {
        unchanged("Not a git checkout. Give the folder of your Aurora Viewer clone.".into())
    })?;
    let machine = input.machine.trim().to_string();
    if machine.is_empty() || machine.chars().count() > 40 {
        return Err(unchanged(
            "Give this PC a name of 1 to 40 characters.".into(),
        ));
    }
    let tok = Some(input.token.trim().to_string())
        .filter(|t| !t.is_empty())
        .or_else(|| state.token.lock().unwrap().clone())
        .ok_or_else(|| {
            unchanged(
                "Paste the report token from the Hub (Settings › Agent task reporter).".into(),
            )
        })?;
    // Before anything is saved: the hook needs a lasting path to this program.
    let hook_command = if input.hook {
        Some(hook::command_for(
            &hook::installed_exe().map_err(unchanged)?,
        ))
    } else {
        None
    };

    let client = hub::Client::new(&hub_address, &tok)
        .map_err(|e| unchanged(capitalize(&e.to_string()) + "."))?;
    let slug = client
        .repo()
        .map_err(|e| unchanged(capitalize(&e.to_string()) + "."))?;
    if !git::is_clone_of(&repo, &slug) {
        return Err(unchanged(format!(
            "{} is not a clone of {slug} (none of its remotes is github.com/{slug}). The app only reports that repository.",
            repo.display()
        )));
    }
    let config = Config {
        hub: hub_address,
        repo: repo.to_string_lossy().into_owned(),
        machine: machine.clone(),
        base: old.base.clone(),
        github_repo: Some(slug.clone()),
        // Listed by hand in reporter.json: kept, and off this first report too.
        private_branches: old.private_branches.clone(),
        private_paths: old.private_paths.clone(),
        token: None,
        notify_after_seconds: Some(input.notify_after_seconds),
        brief: (!input.brief).then_some(false),
        // Only with the hook, which asks.
        answer_from_hub: (input.answer_from_hub && input.hook).then_some(true),
        start_from_hub: input.start_from_hub.then_some(true),
        open_starts_in: input
            .open_starts_in
            .as_deref()
            .map(|s| terminal::OpenIn::parse(Some(s)).as_str().to_string())
            .or(old.open_starts_in.clone()),
        app: true,
    };
    let tasks = client
        .send(&report::build(&config, paths, &slug, Utc::now()))
        .map_err(|e| unchanged(capitalize(&e.to_string()) + "."))?;

    let store = token::save(paths, &tok)
        .map_err(|e| unchanged(format!("Could not keep the token: {e}.")))?;
    config::save(paths, &config).map_err(|e| format!("Could not save the settings: {e}."))?;
    *state.token.lock().unwrap() = Some(tok);
    {
        // Another Hub or token: its Act now starts over, its first answer primed.
        let mut s = state.status.lock().unwrap();
        s.slug = Some((config.hub.clone(), slug));
        s.act = None;
        s.told = Told::default();
        s.act_failures = 0;
    }
    let _ = std::fs::remove_file(paths.notices_file());

    let mut notes = vec![format!(
        "Reported {tasks} task{} from {machine}.",
        if tasks == 1 { "" } else { "s" }
    )];
    if store == token::Store::File {
        notes.push(
            "No system keychain answered: the token is kept in a file only you can read.".into(),
        );
    }
    if legacy::installed() {
        match legacy::remove() {
            Ok(()) => notes.push("The PowerShell reporter was stopped: the app reports instead.".into()),
            Err(e) => notes.push(format!(
                "The PowerShell reporter still runs ({e}): stop it with hub-reporter.ps1 -Uninstall."
            )),
        }
    }
    let file = hook::claude_settings_file();
    if hook_command.is_some()
        || hook::installed_command(&file).is_some()
        || hook::has_script_hook(&file)
    {
        match hook::set(&file, hook_command.as_deref()) {
            Ok(()) if hook_command.is_some() => {
                notes.push("Claude Code hook added: restart open Claude sessions.".into())
            }
            Ok(()) => {}
            Err(e) => notes.push(format!(
                "Could not change {} ({e}): the hook is unchanged.",
                file.display()
            )),
        }
    }
    let auto = app.autolaunch();
    let _ = if input.autostart {
        auto.enable()
    } else {
        auto.disable()
    };

    let _ = state.wake.lock().unwrap().send(());
    Ok(notes.join(" "))
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// What the app sends, for the person to see (no network).
#[tauri::command]
async fn preview_report(state: tauri::State<'_, State>) -> Result<String, String> {
    let config = config::load(&state.paths);
    if !config.is_set_up() {
        return Err("Not set up yet.".into());
    }
    let report = report::build(&config, &state.paths, config.slug(), Utc::now());
    serde_json::to_string_pretty(&report).map_err(|e| e.to_string())
}

#[tauri::command]
fn open_hub(app: AppHandle) -> Result<(), String> {
    let hub_address = config::load(&app.state::<State>().paths).hub;
    if !hub::is_safe_address(&hub_address) {
        return Err("No Hub address yet.".into());
    }
    app.opener()
        .open_url(hub_address, None::<&str>)
        .map_err(|e| e.to_string())
}

/// Takes the app off this PC: its tasks leave the Hub, and the hook, the
/// start at login and the token go. The settings file stays, no longer the app's.
#[tauri::command]
async fn forget(app: AppHandle, state: tauri::State<'_, State>) -> Result<(), String> {
    let mut config = config::load(&state.paths);
    let tok = state.token.lock().unwrap().clone();
    // An empty report first, so the tasks leave the Hub now: only when the app
    // was the one reporting (with the script's settings, the script still is).
    if config.is_the_apps()
        && let Some(tok) = tok
        && let Ok(client) = hub::Client::new(&config.hub, &tok)
    {
        let _ = client.send(&report::Report::empty(&config.machine));
    }
    let file = hook::claude_settings_file();
    if hook::installed_command(&file).is_some() {
        hook::set(&file, None).map_err(|e| format!("Could not change {}: {e}", file.display()))?;
    }
    let _ = app.autolaunch().disable();
    if config.app {
        token::delete(&state.paths);
        config.app = false;
        let _ = config::save(&state.paths, &config);
    }
    let _ = std::fs::remove_file(state.paths.notices_file());
    app.exit(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(place: &str, waiting_for: Option<&str>, pr: Option<u64>) -> sessions::Seen {
        let at = Utc::now();
        sessions::Seen {
            place: place.into(),
            at,
            last: at,
            session: sessions::Session {
                id: "3f9a1c2e".into(),
                state: "waiting".into(),
                waiting_for: waiting_for.map(String::from),
                started_at: None,
                last_at: crate::text::iso(at),
                pr,
                hub: vec![],
                status: None,
                remote: None,
            },
        }
    }

    #[test]
    fn a_waiting_sessions_line_opens_it_when_linked() {
        assert_eq!(wait_item(None), "open");
        // A line whose id isn't one opens nothing.
        assert_eq!(
            "session:../x"
                .strip_prefix(SESSION_ITEM)
                .and_then(sessions::remote_id),
            None
        );
        let id = wait_item(Some("session_01x"));
        assert_eq!(id, "session:session_01x");
        // What the menu opens for it.
        assert_eq!(
            id.strip_prefix(SESSION_ITEM)
                .and_then(sessions::remote_id)
                .map(|r| sessions::remote_url(&r))
                .as_deref(),
            Some("https://claude.ai/code/session_01x")
        );
    }

    #[test]
    fn waits_say_what_and_where() {
        let q = seen("", Some("question"), Some(3935));
        assert_eq!(wait_text(&q), "the main checkout, a question on #3935");
        assert_eq!(wait_title(&q), "Claude asks you a question");
        let p = seen("avatar-gaze", Some("permission"), None);
        assert_eq!(wait_text(&p), "avatar-gaze, an approval");
        assert_eq!(wait_title(&p), "Claude asks for your approval");
        let old = seen("avatar-gaze", None, None);
        assert_eq!(wait_text(&old), "avatar-gaze");
        assert_eq!(wait_title(&old), "Claude is waiting for you");
    }

    fn act(n: u64, ids: &[(&str, &str)]) -> hub::Act {
        hub::Act {
            act: n,
            reasons: vec!["ci-failed".into(), "conflict".into()],
            notices: ids
                .iter()
                .map(|(id, reason)| hub::Notice {
                    id: (*id).into(),
                    reason: (*reason).into(),
                })
                .collect(),
        }
    }

    #[test]
    fn the_first_answer_primes_then_only_new_notices_are_told() {
        let mut s = Status::default();
        let t = Utc::now();
        // The first answer from a Hub: what is there was there before.
        assert!(new_notices(&mut s, "h", &act(2, &[("a", "ci-failed")]), t).is_empty());
        assert_eq!(s.act, Some(2));
        // The same again: nothing; a new one: that one.
        assert!(new_notices(&mut s, "h", &act(2, &[("a", "ci-failed")]), t).is_empty());
        let fresh = new_notices(
            &mut s,
            "h",
            &act(3, &[("a", "ci-failed"), ("b", "conflict")]),
            t,
        );
        assert_eq!(
            fresh.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
            ["b"]
        );
        // Gone a while and back (a limit, a sync gap): not news, as with Web Push.
        assert!(new_notices(&mut s, "h", &act(1, &[]), t).is_empty());
        assert!(new_notices(&mut s, "h", &act(2, &[("a", "ci-failed")]), t).is_empty());
        // Back after two days: news again.
        let later = t + chrono::Duration::hours(49);
        assert!(new_notices(&mut s, "h", &act(1, &[]), later).is_empty());
        assert_eq!(
            new_notices(&mut s, "h", &act(2, &[("a", "ci-failed")]), later).len(),
            1
        );
        // Another Hub: starts over, primed.
        assert!(new_notices(&mut s, "other", &act(1, &[("z", "ci-failed")]), later).is_empty());
    }

    #[test]
    fn a_reason_just_chosen_is_primed_not_announced() {
        let mut s = Status::default();
        let t = Utc::now();
        let only_ci = hub::Act {
            reasons: vec!["ci-failed".into()],
            ..act(1, &[])
        };
        assert!(new_notices(&mut s, "h", &only_ci, t).is_empty());
        // Conflict ticked in the Hub, three PRs conflict already: nothing told at once.
        let three = [("c1", "conflict"), ("c2", "conflict"), ("c3", "conflict")];
        assert!(new_notices(&mut s, "h", &act(3, &three), t).is_empty());
        // A new conflict after that: told.
        let four = [
            ("c1", "conflict"),
            ("c2", "conflict"),
            ("c3", "conflict"),
            ("c4", "conflict"),
        ];
        assert_eq!(new_notices(&mut s, "h", &act(4, &four), t).len(), 1);
    }

    #[test]
    fn a_count_that_cant_be_had_goes() {
        let mut s = Status {
            act: Some(4),
            ..Status::default()
        };
        // A network hiccup: the count stays a while, and the first failure is the one logged.
        assert!(act_failed(&mut s, &hub::Error::Network("down".into())));
        assert_eq!(s.act, Some(4));
        assert!(!act_failed(&mut s, &hub::Error::Network("down".into())));
        assert!(!act_failed(&mut s, &hub::Error::Network("down".into())));
        assert_eq!(s.act, None);
        // A refused token, a Hub without the count: at once.
        let mut s = Status {
            act: Some(4),
            ..Status::default()
        };
        act_failed(&mut s, &hub::Error::Status(404, String::new()));
        assert_eq!(s.act, None);
    }

    #[test]
    fn notices_say_the_reason_and_nothing_else() {
        assert_eq!(notice_title("ci-failed"), "CI failed on your PR");
        assert_eq!(notice_title("to-test"), "An issue is given to you to test");
        assert_eq!(notice_title("qa-failed"), "Your fix failed the QA's test");
        assert_eq!(
            notice_title("collision"),
            "A task of yours runs into someone else's work"
        );
        assert_eq!(
            notice_title("whatever"),
            "Something needs you in Aurora Hub"
        );
    }

    #[test]
    fn the_tooltip_has_the_count_which_counts_the_waits_too() {
        assert_eq!(tooltip(0, None), "Aurora Hub");
        assert_eq!(tooltip(0, Some(0)), "Aurora Hub");
        assert_eq!(tooltip(0, Some(4)), "Aurora Hub: 4 to act on");
        assert_eq!(tooltip(2, Some(4)), "Aurora Hub: 4 to act on");
        // Before the Hub answers: the waits seen here.
        assert_eq!(
            tooltip(2, None),
            "Aurora Hub: 2 sessions are waiting for you"
        );
    }
}
