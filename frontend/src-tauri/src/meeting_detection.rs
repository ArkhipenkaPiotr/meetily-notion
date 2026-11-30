//! Meeting Detection.
//!
//! A lightweight background monitor that watches the list of running processes
//! and, when it sees a known meeting/conferencing app start (Zoom, Teams,
//! Slack huddles, Webex, …), emits a `meeting-detected` event so the
//! UI can offer a one-click "Start recording". Fully local — no network, no
//! telemetry; just process-name matching via `sysinfo`.
//!
//! On macOS the signal is CoreAudio's per-process input state instead: an app
//! counts only while it actually holds the microphone, so a Slack or Zoom that
//! merely runs in the background never prompts, and browser calls (Google Meet,
//! Teams or Zoom on the web) are noticed through the browser's audio process.
//!
//! Everything is user-configurable and persisted install-locally in
//! `meeting_detection.json`: the poll interval, the list of app keywords to
//! watch, and an "ignored apps" list to suppress false positives.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Runtime};

/// Global run flag for the monitor loop. Setting this to `false` makes the
/// currently-running loop exit on its next tick.
static MONITOR_GENERATION: AtomicU64 = AtomicU64::new(0);
/// Current settings, shared with the running loop so changes apply live.
static SETTINGS: Mutex<Option<MeetingDetectionSettings>> = Mutex::new(None);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MeetingDetectionSettings {
    /// Master on/off switch.
    pub enabled: bool,
    /// How often to scan the process list, in seconds.
    pub interval_secs: u64,
    /// Process-name keywords that indicate a meeting app (matched
    /// case-insensitively as substrings of the executable name).
    pub meeting_apps: Vec<String>,
    /// Process-name keywords to always ignore (suppress false positives).
    pub ignored_apps: Vec<String>,
    /// Also raise a native OS notification (handled on the frontend) in
    /// addition to the in-app prompt.
    pub notify: bool,
}

impl Default for MeetingDetectionSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: if cfg!(target_os = "macos") { 5 } else { 15 },
            meeting_apps: default_meeting_apps(),
            ignored_apps: Vec::new(),
            notify: true,
        }
    }
}

/// Default keyword list. Deliberately excludes bare "meet" to avoid matching
/// this app's own process ("meetily") and unrelated software.
fn default_meeting_apps() -> Vec<String> {
    [
        "zoom",
        "teams",
        "msteams",
        "slack",
        "webex",
        "gotomeeting",
        "bluejeans",
        "chime",
        "skype",
        "ringcentral",
        "whereby",
        "jitsi",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Map a matched keyword to a friendly display name for the notification.
fn friendly_name(keyword: &str) -> String {
    match keyword {
        "zoom" => "Zoom",
        "teams" | "msteams" => "Microsoft Teams",
        "slack" => "Slack",
        "webex" => "Webex",
        "gotomeeting" => "GoToMeeting",
        "bluejeans" => "BlueJeans",
        "chime" => "Amazon Chime",
        "skype" => "Skype",
        "ringcentral" => "RingCentral",
        "whereby" => "Whereby",
        "jitsi" => "Jitsi",
        other => other,
    }
    .to_string()
}

fn config_path() -> std::path::PathBuf {
    crate::paths::install_data_root().join("meeting_detection.json")
}

fn load_settings_from_disk() -> MeetingDetectionSettings {
    let path = config_path();
    if let Ok(bytes) = std::fs::read(&path) {
        if let Ok(mut settings) = serde_json::from_slice::<MeetingDetectionSettings>(&bytes) {
            sanitize_settings(&mut settings);
            return settings;
        }
    }
    MeetingDetectionSettings::default()
}

/// Drop keywords we no longer detect from a loaded config. Discord was removed
/// from the default list, but existing installs may still have it persisted in
/// `meeting_detection.json`; strip it here so it isn't detected anymore.
fn sanitize_settings(settings: &mut MeetingDetectionSettings) {
    settings
        .meeting_apps
        .retain(|k| k.trim().to_lowercase() != "discord");
}

fn save_settings_to_disk(settings: &MeetingDetectionSettings) -> Result<(), String> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let json = serde_json::to_vec_pretty(settings).map_err(|e| e.to_string())?;
    std::fs::write(&path, json).map_err(|e| e.to_string())
}

/// Payload emitted when a meeting app is detected.
#[derive(Clone, Serialize)]
struct MeetingDetectedPayload {
    /// Friendly app name, e.g. "Zoom".
    app: String,
    /// Raw process name that matched, e.g. "zoom.exe".
    process: String,
    /// Whether the user asked for a native notification too.
    notify: bool,
    /// Windows CapabilityAccessManager reports active mic/camera use.
    active_media: bool,
}

#[derive(Clone, Serialize)]
struct MeetingEndedPayload {
    app: String,
    process: String,
}

/// True for our own process — never treat Meetily as a "meeting app".
fn is_self_process(name: &str) -> bool {
    let n = name.to_lowercase();
    n.contains("meetily") || n.contains("meetily-actually")
}

/// Scan the process list once and, if a (non-ignored) meeting app is present,
/// return `(friendly_name, process_name)`.
///
/// On Windows, when CapabilityAccessManager reports mic/camera holders, we only
/// alert if a *known* meeting app is among them. We never invent a name from a
/// random exe (that produced the nonsense "Meetily meeting detected" toast when
/// this app itself held the mic).
fn scan_for_meeting_app(settings: &MeetingDetectionSettings) -> Option<(String, String, bool)> {
    #[cfg(target_os = "macos")]
    {
        return select_macos_meeting_app(settings, macos_mic_holders());
    }
    #[allow(unreachable_code)]
    scan_processes_for_meeting_app(settings)
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
fn scan_processes_for_meeting_app(settings: &MeetingDetectionSettings) -> Option<(String, String, bool)> {
    use sysinfo::System;

    let mut sys = System::new();
    sys.refresh_processes_specifics(sysinfo::ProcessesToUpdate::All, true, sysinfo::ProcessRefreshKind::new());

    #[cfg(windows)]
    let (media_in_use, browser_meeting_pids) = (windows_media_in_use_exes(), windows_browser_meeting_pids());
    #[cfg(not(windows))]
    let (media_in_use, browser_meeting_pids) = (HashSet::new(), HashSet::<u32>::new());

    select_meeting_app(settings, media_in_use, sys.processes().values().map(|process| {
        let name = process.name().to_string_lossy().to_lowercase();
        let browser_meeting = is_browser(&name) && browser_meeting_pids.contains(&process.pid().as_u32());
        (name, browser_meeting)
    }))
}

fn select_meeting_app(
    settings: &MeetingDetectionSettings,
    mut media_in_use: HashSet<String>,
    processes: impl Iterator<Item = (String, bool)>,
) -> Option<(String, String, bool)> {
    let ignored: Vec<String> = settings
        .ignored_apps
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let is_skipped = |name: &str| -> bool {
        if name.is_empty() || is_self_process(name) {
            return true;
        }
        ignored.iter().any(|ig| name.contains(ig))
    };

    // Ignored leases are not evidence either for or against a call. Remaining
    // leases are normalized executable names (including packaged Teams); only
    // the actual holder may supply active_media to Labs auto-start.
    media_in_use.retain(|name| !is_skipped(name));
    for (name, browser_meeting) in processes {
        let active_media = media_in_use.contains(&name);
        if is_skipped(&name) || (!media_in_use.is_empty() && !active_media) {
            continue;
        }
        if active_media && browser_meeting {
            return Some(("Browser meeting".into(), name, true));
        }
        for keyword in &settings.meeting_apps {
            let kw = keyword.trim().to_lowercase();
            if kw.is_empty() {
                continue;
            }
            if process_matches_keyword(&name, &kw) {
                return Some((friendly_name(&kw), name, active_media));
            }
        }
    }
    None
}

/// Windows: executables currently holding microphone or webcam via
/// CapabilityAccessManager NonPackaged consent-store entries
/// (LastUsedTimeStart > LastUsedTimeStop ⇒ in use).
#[cfg(windows)]
fn windows_media_in_use_exes() -> std::collections::HashSet<String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let mut out = std::collections::HashSet::new();
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    for cap in ["microphone", "webcam"] {
        for suffix in ["NonPackaged", ""] {
            let path = format!(
                "Software\\Microsoft\\Windows\\CurrentVersion\\CapabilityAccessManager\\ConsentStore\\{cap}\\{suffix}"
            );
            let Ok(root) = hkcu.open_subkey(&path) else { continue };
            let Ok(keys) = root.enum_keys().collect::<Result<Vec<_>, _>>() else { continue };
            for key_name in keys {
            if key_name.eq_ignore_ascii_case("NonPackaged") { continue; }
            let Ok(sub) = root.open_subkey(&key_name) else {
                continue;
            };
            // Values are FILETIME-like u64; Start > Stop means currently open.
            let start: u64 = sub.get_value("LastUsedTimeStart").unwrap_or(0);
            let stop: u64 = sub.get_value("LastUsedTimeStop").unwrap_or(0);
            if start == 0 {
                continue;
            }
            // 0xFFFFFFFFFFFFFFFF stop means "still in use" on some builds;
            // otherwise start > stop.
            let in_use = stop == u64::MAX || start > stop;
            if !in_use {
                continue;
            }
            // Key names look like C:#Program Files#...#Teams.exe
            let exe = key_name
                .rsplit('#')
                .next()
                .unwrap_or(&key_name)
                .to_lowercase();
            if exe.ends_with(".exe") {
                out.insert(exe);
            } else if key_name.to_lowercase().contains("msteams") {
                // Packaged Teams stores a package family name rather than an exe.
                out.insert("ms-teams.exe".into());
            }
            }
        }
    }
    out
}

fn is_browser(name: &str) -> bool {
    matches!(name, "chrome.exe" | "msedge.exe" | "firefox.exe")
}

#[cfg(windows)]
fn windows_browser_meeting_pids() -> std::collections::HashSet<u32> {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible};
    unsafe extern "system" fn visit(hwnd: HWND, state: isize) -> i32 {
        let matches = &mut *(state as *mut std::collections::HashSet<u32>);
        if IsWindowVisible(hwnd) == 0 { return 1; }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 || len > 1024 { return 1; }
        let mut title = vec![0u16; len as usize + 1];
        let copied = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
        if copied <= 0 { return 1; }
        let title = String::from_utf16_lossy(&title[..copied as usize]).to_lowercase();
        if browser_title_is_meeting(&title) {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid != 0 { matches.insert(pid); }
        }
        1
    }
    let mut matches = std::collections::HashSet::new();
    unsafe { EnumWindows(Some(visit), &mut matches as *mut _ as isize); }
    matches
}

#[cfg(windows)]
fn browser_title_is_meeting(title: &str) -> bool {
    let title = title.to_lowercase();
    ["google meet", "meet.google.com", "zoom meeting", "zoom.us/j/", "meeting | microsoft teams", "teams.microsoft.com", "slack huddle"]
        .iter().any(|needle| title.contains(needle))
}

/// Bundle-id prefixes of call apps whose microphone use means "in a call".
/// Browsers cover web meetings; Safari captures through the WebKit GPU process.
/// The CoreAudio approach is adapted from christian97dd/meetily (MIT).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const MACOS_CALL_APPS: &[(&str, &str)] = &[
    ("us.zoom.", "Zoom"),
    ("com.microsoft.teams", "Microsoft Teams"),
    ("com.tinyspeck.slackmacgap", "Slack"),
    ("com.hnc.discord", "Discord"),
    ("com.apple.facetime", "FaceTime"),
    ("ru.keepcoder.telegram", "Telegram"),
    ("org.telegram.", "Telegram"),
    ("com.tdesktop.telegram", "Telegram"),
    ("net.whatsapp.", "WhatsApp"),
    ("desktop.whatsapp", "WhatsApp"),
    ("com.cisco.webex", "Webex"),
    ("cisco-systems.spark", "Webex"),
    ("com.skype.", "Skype"),
    ("com.ringcentral.", "RingCentral"),
    ("com.google.chrome", "Browser call"),
    ("com.brave.browser", "Browser call"),
    ("com.microsoft.edgemac", "Browser call"),
    ("company.thebrowser.", "Browser call"),
    ("org.mozilla.firefox", "Browser call"),
    ("com.apple.safari", "Browser call"),
    ("com.apple.webkit", "Browser call"),
    ("com.operasoftware.", "Browser call"),
    ("com.vivaldi.", "Browser call"),
    ("ru.yandex.desktop.yandex-browser", "Browser call"),
];

/// Apps currently capturing microphone input, as (lowercase bundle id,
/// lowercase process name). This app is excluded.
#[cfg(target_os = "macos")]
fn macos_mic_holders() -> Vec<(String, String)> {
    use cidre::core_audio as ca;
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

    let own_pid = std::process::id() as i32;
    let processes = match ca::System::processes() {
        Ok(processes) => processes,
        Err(error) => {
            log::warn!("Meeting detection: could not list CoreAudio processes: {:?}", error);
            return Vec::new();
        }
    };
    let holders: Vec<(i32, String)> = processes
        .into_iter()
        .filter(|process| process.is_running_input().unwrap_or(false))
        .filter_map(|process| {
            let pid = process.pid().ok()?;
            if pid == own_pid {
                return None;
            }
            let bundle = process.bundle_id().ok().map(|id| id.to_string()).unwrap_or_default();
            Some((pid, bundle.to_lowercase()))
        })
        .collect();
    if holders.is_empty() {
        return Vec::new();
    }
    let mut system = System::new();
    let pids: Vec<Pid> = holders.iter().map(|(pid, _)| Pid::from_u32(*pid as u32)).collect();
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&pids), true, ProcessRefreshKind::new());
    holders
        .into_iter()
        .map(|(pid, bundle)| {
            let name = system
                .process(Pid::from_u32(pid as u32))
                .map(|process| process.name().to_string_lossy().to_lowercase())
                .unwrap_or_default();
            (bundle, name)
        })
        .collect()
}

/// Picks the call app among the microphone holders. Known call apps and
/// browsers match by bundle id; the user's keyword list matches the bundle id
/// or process name. Ignored keywords win over both.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn select_macos_meeting_app(
    settings: &MeetingDetectionSettings,
    holders: Vec<(String, String)>,
) -> Option<(String, String, bool)> {
    let ignored: Vec<String> = settings
        .ignored_apps
        .iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    for (bundle, name) in holders {
        if bundle.starts_with("com.meetily") || is_self_process(&name) {
            continue;
        }
        if ignored.iter().any(|ig| bundle.contains(ig) || name.contains(ig)) {
            continue;
        }
        let label = if name.is_empty() { bundle.clone() } else { name.clone() };
        if let Some((_, friendly)) = MACOS_CALL_APPS.iter().find(|(prefix, _)| bundle.starts_with(prefix)) {
            return Some((friendly.to_string(), label, true));
        }
        for keyword in &settings.meeting_apps {
            let kw = keyword.trim().to_lowercase();
            if !kw.is_empty() && (process_matches_keyword(&name, &kw) || process_matches_keyword(&bundle, &kw)) {
                return Some((friendly_name(&kw), label, true));
            }
        }
    }
    None
}

/// Does a process name match a meeting-app keyword?
///
/// We deliberately do NOT use a raw substring test. Naive `contains("teams")`
/// famously matches `steamservice.exe` (Steam) — `s[teams]ervice` — and reports
/// a phantom "Microsoft Teams meeting." Instead we split the process name into
/// alphanumeric tokens (so `.exe`, `-`, `_`, spaces, and digits are boundaries)
/// and require a *token* to start with the keyword. This keeps forgiving
/// matches that should work — `ms-teams.exe` -> ["ms","teams"], `webexmta.exe`
/// -> ["webexmta"] — while rejecting keywords buried mid-word like the Steam
/// service.
fn process_matches_keyword(process_name: &str, keyword: &str) -> bool {
    process_name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| !token.is_empty() && token.starts_with(keyword))
}

/// Live check of the CoreAudio query on this Mac. Ignored by default; run with
/// `cargo test -p meetily --lib meeting_detection::live -- --ignored --nocapture`
/// while a call app holds the microphone to see it reported.
#[cfg(all(test, target_os = "macos"))]
mod live {
    #[test]
    #[ignore = "Queries the live CoreAudio process list"]
    fn lists_audio_processes_and_microphone_holders() {
        use cidre::core_audio as ca;
        let processes = ca::System::processes().expect("CoreAudio process list");
        let mut bundles: Vec<String> = processes
            .iter()
            .filter_map(|p| p.bundle_id().ok().map(|id| id.to_string()))
            .collect();
        bundles.sort();
        bundles.dedup();
        println!("audio processes ({}): {:?}", bundles.len(), bundles);
        let holders = super::macos_mic_holders();
        println!("microphone holders now: {:?}", holders);
        println!(
            "would prompt: {:?}",
            super::select_macos_meeting_app(&super::MeetingDetectionSettings::default(), holders)
        );
        assert!(!processes.is_empty(), "CoreAudio returned no processes");
    }
}

#[cfg(test)]
mod macos_selection_tests {
    use super::{select_macos_meeting_app, MeetingDetectionSettings};

    fn holder(bundle: &str, name: &str) -> (String, String) {
        (bundle.to_lowercase(), name.to_lowercase())
    }

    #[test]
    fn call_apps_and_browsers_count_only_while_holding_the_mic() {
        let settings = MeetingDetectionSettings::default();
        assert_eq!(select_macos_meeting_app(&settings, vec![]), None);
        let zoom = select_macos_meeting_app(&settings, vec![holder("us.zoom.xos", "zoom.us")]).unwrap();
        assert_eq!((zoom.0.as_str(), zoom.2), ("Zoom", true));
        let chrome = select_macos_meeting_app(&settings, vec![holder("com.google.Chrome.helper", "Google Chrome Helper")]).unwrap();
        assert_eq!(chrome.0, "Browser call");
        let tg = select_macos_meeting_app(&settings, vec![holder("ru.keepcoder.Telegram", "Telegram")]).unwrap();
        assert_eq!(tg.0, "Telegram");
    }

    #[test]
    fn unrelated_holders_self_and_ignored_apps_do_not_count() {
        let mut settings = MeetingDetectionSettings::default();
        assert_eq!(select_macos_meeting_app(&settings, vec![holder("com.apple.VoiceMemos", "VoiceMemos")]), None);
        assert_eq!(select_macos_meeting_app(&settings, vec![holder("com.meetily.ai", "meetily")]), None);
        settings.ignored_apps = vec!["telegram".into()];
        assert_eq!(select_macos_meeting_app(&settings, vec![holder("ru.keepcoder.Telegram", "Telegram")]), None);
        settings.meeting_apps.push("voicememos".into());
        assert!(select_macos_meeting_app(&settings, vec![holder("com.apple.VoiceMemos", "VoiceMemos")]).is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::{is_self_process, process_matches_keyword};

    #[test]
    fn ignored_holders_do_not_block_a_prompt_or_authorize_auto_start() {
        let mut settings = super::MeetingDetectionSettings::default();
        settings.ignored_apps = vec![" LGHub ".into()];
        let scan = |holders: &[&str]| super::select_meeting_app(
            &settings, holders.iter().map(|s| s.to_string()).collect(),
            ["lghub_agent.exe", "ms-teams.exe"].into_iter().map(|s| (s.into(), false)),
        );
        let teams = |active| Some(("Microsoft Teams".into(), "ms-teams.exe".into(), active));
        assert_eq!(scan(&["lghub_agent.exe", "meetily.exe"]), teams(false));
        assert_eq!(scan(&["lghub_agent.exe", "ms-teams.exe"]), teams(true));
        assert_eq!(scan(&["other-recorder.exe"]), None);
        assert_eq!(scan(&["ms-teams-updater.exe"]), None);
    }

    #[test]
    fn never_treats_meetily_as_a_meeting() {
        assert!(is_self_process("meetily.exe"));
        assert!(is_self_process("Meetily - Actually Free.exe"));
        assert!(!is_self_process("ms-teams.exe"));
    }

    #[test]
    fn matches_real_meeting_apps() {
        assert!(process_matches_keyword("teams.exe", "teams"));
        assert!(process_matches_keyword("ms-teams.exe", "teams"));
        assert!(process_matches_keyword("msteams.exe", "msteams"));
        assert!(process_matches_keyword("zoom.exe", "zoom"));
        assert!(process_matches_keyword("webexmta.exe", "webex"));
        assert!(process_matches_keyword("slack.exe", "slack"));
    }

    #[test]
    fn rejects_mid_word_false_positives() {
        // The reported bug: Steam's service is not a Teams meeting.
        assert!(!process_matches_keyword("steamservice.exe", "teams"));
        assert!(!process_matches_keyword("steam.exe", "teams"));
        assert!(!process_matches_keyword("steamwebhelper.exe", "teams"));
    }

    #[cfg(windows)]
    #[test]
    fn browser_title_requires_meeting_context() {
        assert!(super::browser_title_is_meeting("Google Meet - Project Sync"));
        assert!(super::browser_title_is_meeting("Meeting | Microsoft Teams - Edge"));
        assert!(!super::browser_title_is_meeting("Meetily documentation - Chrome"));
        assert!(!super::browser_title_is_meeting("Microsoft Teams home - Edge"));
    }
}

/// Start (or restart) the background monitor with the given settings.
fn start_monitor<R: Runtime>(app: &AppHandle<R>) {
    // A generation token prevents an old sleeping loop from reviving after a restart.
    let generation = MONITOR_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;

    let settings = {
        let guard = SETTINGS.lock().unwrap();
        guard.clone().unwrap_or_default()
    };
    if !settings.enabled {
        log::info!("Meeting detection disabled; monitor not started");
        return;
    }

    let app = app.clone();

    tauri::async_runtime::spawn(async move {
        log::info!("🔍 Meeting detection monitor started");
        // Whether we've already alerted for the currently-ongoing meeting app,
        // so we prompt once per meeting rather than every tick.
        let mut alerted: Option<(String, String, bool)> = None;
        let mut missing_since: Option<std::time::Instant> = None;
        let mut pending: Option<(String, String, bool)> = None;

        // Give the loop a moment before the first heavy scan.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;

        while MONITOR_GENERATION.load(Ordering::SeqCst) == generation {
            let current = {
                let guard = SETTINGS.lock().unwrap();
                guard.clone().unwrap_or_default()
            };
            if !current.enabled {
                break;
            }

            let scan_settings = current.clone();
            let scan = match tokio::task::spawn_blocking(move || scan_for_meeting_app(&scan_settings)).await {
                Ok(scan) => scan,
                Err(error) => { log::warn!("Meeting detection scan failed: {error}"); None }
            };
            if MONITOR_GENERATION.load(Ordering::SeqCst) != generation { break; }
            // A process-only fallback must not keep a formerly active meeting
            // alive after its microphone lease ends while the app stays open.
            let scan = match (alerted.as_ref(), scan) {
                (Some((_, process, true)), Some((_, candidate, false))) if process == &candidate => None,
                (_, other) => other,
            };
            // macOS: a microphone holder must persist across two scans before it
            // counts, so a short voice message or dictation never prompts.
            let scan = if cfg!(target_os = "macos") && alerted.is_none() {
                let confirmed = scan.is_some() && scan == pending;
                pending = scan.clone();
                if confirmed { scan } else { None }
            } else {
                scan
            };
            match scan {
                Some((friendly, process, active_media)) => {
                    missing_since = None;
                    if alerted.as_ref() != Some(&(friendly.clone(), process.clone(), active_media)) {
                        alerted = Some((friendly.clone(), process.clone(), active_media));
                        log::info!("🔔 Meeting app detected: {} ({})", friendly, process);
                        let _ = app.emit(
                            "meeting-detected",
                            MeetingDetectedPayload {
                                app: friendly,
                                process,
                                notify: current.notify,
                                active_media,
                            },
                        );
                    }
                }
                None => {
                    if let Some((app_name, process, _)) = &alerted {
                        let since = missing_since.get_or_insert_with(std::time::Instant::now);
                        if since.elapsed() >= std::time::Duration::from_secs(45) {
                            let _ = app.emit("meeting-ended", MeetingEndedPayload { app: app_name.clone(), process: process.clone() });
                            alerted = None;
                            missing_since = None;
                        }
                    }
                }
            }

            let interval = current.interval_secs.clamp(3, 3600);
            tokio::time::sleep(std::time::Duration::from_secs(interval)).await;
        }

        log::info!("🔍 Meeting detection monitor stopped");
    });
}

/// Called once at app startup to load persisted settings and start the monitor
/// if the user had it enabled.
pub fn initialize<R: Runtime>(app: &AppHandle<R>) {
    let settings = load_settings_from_disk();
    {
        let mut guard = SETTINGS.lock().unwrap();
        *guard = Some(settings.clone());
    }
    if settings.enabled {
        start_monitor(app);
    }
}

// ============================================================================
// Tauri commands
// ============================================================================

#[tauri::command]
pub async fn get_meeting_detection_settings() -> Result<MeetingDetectionSettings, String> {
    let guard = SETTINGS.lock().unwrap();
    Ok(guard.clone().unwrap_or_else(load_settings_from_disk))
}

#[tauri::command]
pub async fn set_meeting_detection_settings<R: Runtime>(
    app: AppHandle<R>,
    settings: MeetingDetectionSettings,
) -> Result<(), String> {
    // Sanity-clamp the interval.
    let mut settings = settings;
    settings.interval_secs = settings.interval_secs.clamp(3, 3600);

    save_settings_to_disk(&settings)?;
    {
        let mut guard = SETTINGS.lock().unwrap();
        *guard = Some(settings.clone());
    }

    // Apply immediately: (re)start or stop the monitor.
    if settings.enabled {
        start_monitor(&app);
    } else {
        MONITOR_GENERATION.fetch_add(1, Ordering::SeqCst);
    }
    Ok(())
}

/// Manually (re)start the monitor using current settings.
#[tauri::command]
pub async fn start_meeting_detection<R: Runtime>(app: AppHandle<R>) -> Result<(), String> {
    start_monitor(&app);
    Ok(())
}

/// Manually stop the monitor.
#[tauri::command]
pub async fn stop_meeting_detection() -> Result<(), String> {
    MONITOR_GENERATION.fetch_add(1, Ordering::SeqCst);
    Ok(())
}
