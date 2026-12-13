#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

// ---------------------------------------------------------------------------
// State model — kept in sync with desktop/ui/app.js
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase", default)]
struct Settings {
    focus: u32,
    short_break: u32,
    long_break: u32,
    sessions_until_long: u32,
    auto_block: bool,
    auto_start: bool,
    notifications: bool,
    autostart: bool,
    require_passphrase: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            focus: 25,
            short_break: 5,
            long_break: 15,
            sessions_until_long: 4,
            auto_block: true,
            auto_start: false,
            notifications: true,
            autostart: false,
            require_passphrase: false,
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Schedule {
    id: String,
    name: String,
    days: Vec<u32>,
    start: String,
    end: String,
    enabled: bool,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Session {
    ts: i64,
    minutes: u32,
    phase: String,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase", default)]
struct AppState {
    sites: Vec<String>,
    mode: String,
    settings: Settings,
    schedules: Vec<Schedule>,
    history: Vec<Session>,
    cycle: u32,
    /// Scheduled windows the user cancelled, so they are not retried.
    dismissed: Vec<String>,
    /// The one-time "administrator access needed" notice was acknowledged, so
    /// the next status refresh does not bring it back.
    elevation_notice_dismissed: bool,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            sites: Vec::new(),
            mode: "blacklist".to_string(),
            settings: Settings::default(),
            schedules: Vec::new(),
            history: Vec::new(),
            cycle: 0,
            dismissed: Vec::new(),
            elevation_notice_dismissed: false,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BlockStatus {
    active: bool,
    remaining: u64,
    elevated_ready: bool,
    /// Hosts still blocked although the deadline is gone — the GUI may offer to
    /// clean it up even though no countdown is running.
    stale: bool,
    /// Wall-clock time the armed block ends, so the GUI shows the backend's
    /// deadline instead of guessing from its own settings.
    ends_at: u64,
    /// Mode the running block was armed with. The backend owns this, not the UI.
    mode: String,
    /// Domains actually written into the running block.
    sites: Vec<String>,
    /// Last restore failure the watcher has not recovered from yet.
    recovery_error: Option<String>,
    /// Session identifier and start time from the authoritative session record.
    session_id: Option<String>,
    armed_at: u64,
    /// idle | active | expired | pending | recovery_required | unreadable | corrupted
    state: String,
    pending: bool,
    watcher_ready: bool,
    recovery_required: bool,
    /// Why the public status record could not be read, when it could not be.
    status_error: Option<String>,
    /// Non-critical focus-page warning (e.g. port 80 busy).
    focus_page_error: Option<String>,
}

fn phase_name(phase: blocker::SessionPhase) -> &'static str {
    match phase {
        blocker::SessionPhase::Idle => "idle",
        blocker::SessionPhase::Active => "active",
        blocker::SessionPhase::Expired => "expired",
        blocker::SessionPhase::Pending => "pending",
        blocker::SessionPhase::RecoveryRequired => "recovery_required",
        blocker::SessionPhase::Unreadable => "unreadable",
        blocker::SessionPhase::Corrupted => "corrupted",
    }
}

// ---------------------------------------------------------------------------
// State persistence
// ---------------------------------------------------------------------------

fn state_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_config_dir()
        .map_err(|error| error.to_string())?;
    fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    Ok(dir.join("state.json"))
}

/// Identity of the binary that is running. Shown in the sidebar so a stale
/// install is obvious without inspecting files.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BuildInfo {
    version: &'static str,
    commit: &'static str,
    built_at: u64,
}

#[tauri::command]
fn build_info() -> BuildInfo {
    BuildInfo {
        version: env!("CARGO_PKG_VERSION"),
        commit: option_env!("BLOCKER_GIT_COMMIT").unwrap_or("unknown"),
        built_at: option_env!("BLOCKER_BUILT_AT")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
    }
}

#[tauri::command]
fn load_state(app: AppHandle) -> Result<AppState, String> {
    let path = state_path(&app)?;
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AppState::default());
        }
        Err(error) => return Err(format!("Could not read saved settings: {error}")),
    };
    match serde_json::from_str(&raw) {
        Ok(state) => Ok(state),
        Err(error) => {
            // Never silently reset the user's data over a transient/corrupt
            // read. Preserve the file for recovery and report the problem.
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let quarantined = path.with_extension(format!("json.corrupt-{stamp}"));
            let _ = fs::rename(&path, &quarantined);
            Err(format!(
                "Saved settings were unreadable ({error}). The original was kept at {}.",
                quarantined.display()
            ))
        }
    }
}

/// Write settings through a unique temp file and rename, so a crash mid-write
/// cannot leave a truncated state.json.
fn atomic_write(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    let dir = path
        .parent()
        .ok_or_else(|| "State file has no parent.".to_string())?;
    fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!("state.json.tmp-{}-{stamp}", std::process::id()));
    let result = (|| -> Result<(), String> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp).map_err(|error| error.to_string())?;
        use std::io::Write;
        file.write_all(bytes).map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
        drop(file);
        fs::rename(&tmp, path).map_err(|error| error.to_string())?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[tauri::command]
fn save_state(app: AppHandle, state: AppState) -> Result<(), String> {
    let path = state_path(&app)?;
    let raw = serde_json::to_vec_pretty(&state).map_err(|error| error.to_string())?;
    atomic_write(&path, &raw)
}

#[tauri::command]
fn block_status() -> BlockStatus {
    // Read one authoritative snapshot instead of mixing a persisted preference
    // file with session state: those can disagree while a block is running.
    // `session_view` reads the published status record, which the unprivileged
    // desktop process is allowed to read. The privileged `session.json` is
    // root-only, and treating its permission error as "no block" was exactly
    // the bug that made the GUI report a stale, inactive session.
    let view = blocker::session_view();
    let blocked = blocker::hosts::is_blocked();
    let has_session = matches!(
        view.phase,
        blocker::SessionPhase::Active
            | blocker::SessionPhase::Pending
            | blocker::SessionPhase::RecoveryRequired
            | blocker::SessionPhase::Expired
    );
    let active = view.phase == blocker::SessionPhase::Active && view.active && blocked;
    let mode = if has_session {
        view.mode
    } else {
        blocker::load_mode()
    };
    let sites = if has_session {
        view.domains.clone()
    } else {
        blocker::hosts::load_domains()
    };
    let recovery_error = blocker::recovery_error().or_else(|| view.error.clone());

    BlockStatus {
        active,
        remaining: if active { view.remaining } else { 0 },
        elevated_ready: elevation_available(),
        stale: blocked && !active,
        ends_at: if active { view.ends_at } else { 0 },
        mode: mode.as_str().to_string(),
        sites,
        recovery_error,
        session_id: if has_session && !view.session_id.is_empty() {
            Some(view.session_id.clone())
        } else {
            None
        },
        armed_at: if has_session { view.armed_at } else { 0 },
        state: phase_name(view.phase).to_string(),
        pending: view.pending,
        watcher_ready: view.watcher_ready,
        recovery_required: view.recovery_required,
        status_error: view.error,
        focus_page_error: blocker::focus_page_error(),
    }
}

// ---------------------------------------------------------------------------
// Ask the core whether the running session already satisfies a request. This
// compares mode, canonical domains, deadline and the real hosts-file state; the
// frontend must not decide reuse from duration alone.
#[tauri::command]
fn block_satisfies(seconds: u64, sites: Vec<String>, mode: String) -> Option<u64> {
    let mode = blocker::Mode::parse(&mode)?;
    let domains = blocker::hosts::canonicalize_domains(&sites).ok()?;
    blocker::existing_block_satisfies(seconds, &domains, mode)
}

// ---------------------------------------------------------------------------
// Reconcile a block left behind by a reboot or a crash: the hosts file and the
// deadline survive, but the watcher that lifts the block and serves the focus
// page does not. Reports what it did so the UI can say so.
/// Set while a startup recovery is running, and once it has finished.
///
/// The setup hook and the UI both ask for recovery at launch. These flags make
/// that one operation: the second caller gets `busy` or `done` instead of a
/// second elevation prompt, and a failed attempt may be retried.
static RECONCILE_IN_FLIGHT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static RECONCILE_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The single startup recovery operation.
///
/// The public status snapshot is only a hint: migration, journal reconciliation,
/// watcher restoration and expiry are all decided inside the elevated helper from
/// the private authoritative state. Recovery therefore always runs `resume`, and
/// never disarms anything from a snapshot that may be stale.
fn reconcile_once() -> Result<String, String> {
    use std::sync::atomic::Ordering;
    if RECONCILE_DONE.load(Ordering::SeqCst) {
        return Ok("done".to_string());
    }
    if RECONCILE_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return Ok("busy".to_string());
    }
    let result = (|| {
        if blocker::pending_block() == blocker::Pending::None {
            return Ok("none".to_string());
        }
        elevate(&["resume".to_string()])?;
        Ok("resumed".to_string())
    })();
    RECONCILE_IN_FLIGHT.store(false, Ordering::SeqCst);
    if result.is_ok() {
        RECONCILE_DONE.store(true, Ordering::SeqCst);
    }
    result
}

#[tauri::command]
async fn reconcile_block() -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(reconcile_once)
        .await
        .map_err(|error| error.to_string())?
}

// ---------------------------------------------------------------------------
// Privileged operations
// ---------------------------------------------------------------------------

fn temp_domains_file(sites: &[String]) -> Result<PathBuf, String> {
    let mut path = std::env::temp_dir();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    path.push(format!(
        "blocker-sites-{}-{}.txt",
        std::process::id(),
        stamp
    ));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path).map_err(|error| error.to_string())?;
    use std::io::Write;
    file.write_all(sites.join("\n").as_bytes())
        .map_err(|error| error.to_string())?;
    file.sync_all().map_err(|error| error.to_string())?;
    Ok(path)
}

fn wait_until(expected_active: bool) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if blocker::hosts::is_blocked() == expected_active {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(if expected_active {
                "The block did not take effect. Your account needs permission to edit the hosts file."
                    .to_string()
            } else {
                "The block is still active.".to_string()
            });
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[cfg(target_os = "linux")]
fn elevation_available() -> bool {
    which("pkexec").is_some() || which("sudo").is_some()
}

#[cfg(not(target_os = "linux"))]
fn elevation_available() -> bool {
    true
}

#[cfg(target_os = "linux")]
fn which(binary: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(binary))
            .find(|candidate| candidate.is_file())
    })
}

#[cfg(target_os = "linux")]
fn elevate(args: &[String]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;

    if which("pkexec").is_some() {
        let status = std::process::Command::new("pkexec")
            .arg(&exe)
            .arg("--elevated")
            .args(args)
            .status()
            .map_err(|error| error.to_string())?;
        if status.success() {
            return Ok(());
        }
        if matches!(status.code(), Some(126 | 127)) {
            return Err("Authorization was cancelled.".to_string());
        }
    }

    let status = std::process::Command::new("sudo")
        .arg("-n")
        .arg(&exe)
        .arg("--elevated")
        .args(args)
        .status()
        .map_err(|error| error.to_string())?;

    if status.success() {
        Ok(())
    } else {
        Err("Administrator approval is required to edit the hosts file.".to_string())
    }
}

#[cfg(target_os = "macos")]
fn elevate(args: &[String]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut parts = vec![shell_quote(&exe.to_string_lossy())];
    for arg in args {
        parts.push(shell_quote(arg));
    }
    let script = format!(
        "do shell script \"{}\" with administrator privileges",
        parts.join(" ")
    );
    let status = std::process::Command::new("osascript")
        .args(["-e", &script])
        .status()
        .map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err("Administrator approval was cancelled.".to_string())
    }
}

#[cfg(target_os = "macos")]
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "\\'\\'"))
}

#[cfg(target_os = "windows")]
fn elevate(args: &[String]) -> Result<(), String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, INFINITE, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };

    if args.iter().any(|arg| arg.contains('"')) {
        return Err("Unexpected character in the elevation request.".to_string());
    }

    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut parameters = String::from("--elevated");
    for arg in args {
        parameters.push_str(&format!(" \"{}\"", arg));
    }

    let wide = |value: &str| -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        std::ffi::OsStr::new(value)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };

    let verb = wide("runas");
    let file = wide(&exe.to_string_lossy());
    let params = wide(&parameters);

    // Unlike ShellExecuteW, this hands back the process handle so the caller can
    // wait for the helper and see whether it actually succeeded. Nothing that
    // depends on the helper having run may happen before this returns.
    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params.as_ptr();
    info.nShow = 1;

    let started = unsafe { ShellExecuteExW(&mut info) };
    if started == 0 {
        return Err("Administrator approval was cancelled.".to_string());
    }
    if info.hProcess.is_null() {
        return Err("The elevated helper did not start.".to_string());
    }

    let waited = unsafe { WaitForSingleObject(info.hProcess, INFINITE) };
    let mut exit_code: u32 = 1;
    let read_exit = unsafe { GetExitCodeProcess(info.hProcess, &mut exit_code) };
    unsafe {
        CloseHandle(info.hProcess);
    }

    if waited != 0 {
        return Err("Could not wait for the elevated helper to finish.".to_string());
    }
    if read_exit == 0 {
        return Err("Could not read the elevated helper's exit code.".to_string());
    }
    if exit_code != 0 {
        return Err(format!(
            "The elevated helper failed (exit code {}).",
            exit_code
        ));
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn elevate(_args: &[String]) -> Result<(), String> {
    Err("Editing the hosts file is not supported on this platform.".to_string())
}

#[tauri::command]
async fn apply_block(
    seconds: u64,
    sites: Vec<String>,
    mode: String,
    deadline_unix_seconds: Option<u64>,
) -> Result<(), String> {
    if seconds == 0 {
        return Err("Pick a block length first.".to_string());
    }
    let seconds = seconds.min(365 * 24 * 3600);

    // Validate at the Tauri boundary using the same authoritative pipeline as
    // the elevated helper. Invalid entries are rejected, never silently dropped:
    // dropping an entry changes the meaning of a whitelist.
    let domains: Vec<String> = blocker::hosts::canonicalize_domains(&sites).map_err(|error| {
        if sites.is_empty() {
            if mode == "whitelist" {
                "Add at least one site to allow before blocking.".to_string()
            } else {
                "Add at least one site before blocking.".to_string()
            }
        } else {
            format!("One or more sites are invalid: {error}")
        }
    })?;
    if domains.is_empty() {
        return Err("Add at least one site before blocking.".to_string());
    }

    let mode = match blocker::Mode::parse(&mode) {
        Some(mode) => mode,
        None => return Err("Unknown block mode.".to_string()),
    };

    // Field names carry their units all the way from the DOM to the helper: the
    // old `absoluteDeadline` was milliseconds and was rejected as out of range.
    if let Some(deadline) = deadline_unix_seconds {
        let now = blocker::now_secs();
        if deadline <= now {
            return Err(
                "The scheduled window already ended; the block was not started.".to_string(),
            );
        }
        let year = 365u64 * 24 * 3600;
        if deadline > now.saturating_add(year) {
            return Err(
                "That deadline is further away than one year; the block was not started."
                    .to_string(),
            );
        }
    }

    if BLOCK_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return Err("A block request is already running.".to_string());
    }
    let guard = InFlight;

    tauri::async_runtime::spawn_blocking(move || {
        let _guard = guard;
        let file = temp_domains_file(&domains)?;
        let mut args = vec![
            "apply".to_string(),
            seconds.to_string(),
            file.to_string_lossy().into_owned(),
            mode.as_str().to_string(),
        ];
        if let Some(deadline) = deadline_unix_seconds {
            args.push(deadline.to_string());
        }
        let result = elevate(&args);
        // The elevated helper has finished by the time `elevate` returns, so the
        // list can never disappear while it is still being read.
        let _ = fs::remove_file(&file);
        result?;
        wait_until(true)
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Only one block request may run at a time, so a double click cannot start two
/// elevations with different durations.
static BLOCK_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct InFlight;

impl Drop for InFlight {
    fn drop(&mut self) {
        BLOCK_IN_FLIGHT.store(false, Ordering::SeqCst);
    }
}

/// Ask an elevated helper to prove it can read the hosts file without changing
/// it. A permission test must never replace a running block.
#[tauri::command]
async fn test_elevation() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || elevate(&["probe".to_string()]))
        .await
        .map_err(|error| error.to_string())?
}

// ---------------------------------------------------------------------------
// Clear a block (requires the keystroke passphrase).
#[tauri::command]
async fn clear_block(keystrokes: u64, session_id: Option<String>) -> Result<(), String> {
    // Same rule the elevated helper applies; checked here too so a locked early
    // exit fails with a clear message instead of a password prompt.
    blocker::check_passphrase(keystrokes)?;
    let expected = session_id.filter(|value| !value.is_empty());
    tauri::async_runtime::spawn_blocking(move || {
        let mut args = vec!["clear".to_string(), keystrokes.to_string()];
        if let Some(expected) = expected {
            args.push(expected);
        }
        elevate(&args)?;
        wait_until(false)
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
fn passphrase_len() -> u16 {
    blocker::passphrase_len()
}

#[tauri::command]
async fn set_passphrase_len(len: u16) -> Result<(), String> {
    let len = len.clamp(blocker::PASSPHRASE_LEN_MIN, blocker::PASSPHRASE_LEN_MAX);
    tauri::async_runtime::spawn_blocking(move || {
        elevate(&["passphrase_len".to_string(), len.to_string()])
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
fn passphrase_required() -> bool {
    blocker::passphrase_required()
}

#[tauri::command]
async fn set_require_passphrase(required: bool) -> Result<(), String> {
    let flag = if required { "1" } else { "0" };
    tauri::async_runtime::spawn_blocking(move || {
        elevate(&["passphrase".to_string(), flag.to_string()])
    })
    .await
    .map_err(|error| error.to_string())?
}

// ---------------------------------------------------------------------------
// Notifications and autostart
// ---------------------------------------------------------------------------

#[tauri::command]
fn notify(app: AppHandle, title: String, body: String) {
    use tauri_plugin_notification::NotificationExt;
    let _ = app.notification().builder().title(title).body(body).show();
}

#[tauri::command]
fn set_autostart(app: AppHandle, enabled: bool) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;
    let manager = app.autolaunch();
    if enabled {
        manager.enable()
    } else {
        manager.disable()
    }
    .map_err(|error| error.to_string())
}

#[tauri::command]
fn autostart_enabled(app: AppHandle) -> bool {
    use tauri_plugin_autostart::ManagerExt;
    app.autolaunch().is_enabled().unwrap_or(false)
}

/// Open the folder holding state.json so the user can look at their own data.
#[tauri::command]
fn open_data_folder(app: AppHandle) -> Result<(), String> {
    let dir = app
        .path()
        .app_config_dir()
        .map_err(|error| error.to_string())?;
    fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    reveal_folder(&dir)
}

#[cfg(target_os = "linux")]
fn reveal_folder(path: &std::path::Path) -> Result<(), String> {
    std::process::Command::new("xdg-open")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[cfg(target_os = "macos")]
fn reveal_folder(path: &std::path::Path) -> Result<(), String> {
    std::process::Command::new("open")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[cfg(target_os = "windows")]
fn reveal_folder(path: &std::path::Path) -> Result<(), String> {
    std::process::Command::new("explorer")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn reveal_folder(_path: &std::path::Path) -> Result<(), String> {
    Err("Opening folders is not supported on this platform.".to_string())
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Runs inside the elevated helper process (re-launched by pkexec / osascript /
/// UAC) and never starts the GUI.
fn run_elevated_helper(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("apply") => match helper_apply(&args[1..]) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error}");
                1
            }
        },
        Some("probe") => match probe_permissions() {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error}");
                1
            }
        },
        Some("clear") => match helper_clear(&args[1..]) {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error}");
                1
            }
        },
        Some("passphrase") => match args.get(1).map(String::as_str) {
            Some("1") | Some("0") => {
                let required = args[1] == "1";
                match blocker::save_passphrase_required(required) {
                    Ok(()) => 0,
                    Err(error) => {
                        eprintln!("Could not save the passphrase setting: {error}");
                        1
                    }
                }
            }
            other => {
                eprintln!(
                    "Malformed passphrase setting '{}'; expected 1 or 0.",
                    other.unwrap_or("")
                );
                1
            }
        },
        Some("passphrase_len") => match args.get(1).map(|value| value.parse::<u16>()) {
            Some(Ok(len))
                if (blocker::PASSPHRASE_LEN_MIN..=blocker::PASSPHRASE_LEN_MAX).contains(&len) =>
            {
                match blocker::save_passphrase_len(len) {
                    Ok(()) => 0,
                    Err(error) => {
                        eprintln!("Could not save the passphrase length: {error}");
                        1
                    }
                }
            }
            _ => {
                eprintln!(
                    "Malformed passphrase length; expected a number between {} and {}.",
                    blocker::PASSPHRASE_LEN_MIN,
                    blocker::PASSPHRASE_LEN_MAX
                );
                1
            }
        },
        Some("resume") => match helper_resume() {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error}");
                1
            }
        },
        Some("wait") => {
            blocker::wait_unlock(args.get(1).cloned());
            0
        }
        _ => 2,
    }
}

/// The launcher this binary must use for every watcher it starts.
/// This executable only recognises `--elevated wait <session>`; any other
/// argument falls through to ordinary Tauri initialisation and would open a GUI
/// window instead of a watcher.
fn watcher_launcher() -> blocker::ProcessWatcherLauncher {
    blocker::ProcessWatcherLauncher::desktop()
}

/// Start the detached watcher that this binary knows how to run.
fn spawn_watcher_process(session: &str) -> Result<(), String> {
    blocker::WatcherLauncher::spawn(&watcher_launcher(), session)
        .map_err(|error| format!("Could not start the unlock watcher: {error}"))
}

// ---------------------------------------------------------------------------
// Roll back a failed replacement and restore the previous session's ability to
// expire automatically.
/// This delegates to the shared watcher-aware rollback in the core library, and
/// supplies this binary's own watcher command line so the restored session can
/// actually be watched. The outcome is logged; a pending recovery is already
/// recorded for the GUI to display.
fn rollback_and_restore(session: &str) -> blocker::RecoveryOutcome {
    match blocker::rollback_and_restore_watcher(session, &watcher_launcher()) {
        Ok(outcome) => {
            if !outcome.recovery.is_healthy() {
                eprintln!("Rollback: {}", outcome.recovery.describe());
            }
            outcome.recovery
        }
        Err(error) => {
            eprintln!("Could not roll back the block: {error}");
            blocker::RecoveryOutcome::RollbackFailed {
                reason: error.to_string(),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// `apply <seconds> <domains-file> <mode> [deadline-unix-seconds]`
/// Runs inside the elevated helper. Every argument is validated strictly: an
// invalid mode must never silently become a blacklist, and a malformed deadline
// must never silently become "no deadline".
fn helper_apply(args: &[String]) -> Result<(), String> {
    if args.len() < 3 || args.len() > 4 {
        return Err("The elevated block request had the wrong number of arguments.".to_string());
    }

    let seconds = args[0]
        .parse::<u64>()
        .map_err(|_| "Malformed block length; the block was not started.".to_string())?;
    if seconds == 0 {
        return Err("Missing block length; the block was not started.".to_string());
    }

    let domains_path = args[1].as_str();
    if domains_path.is_empty() {
        return Err("Missing domain list; the block was not started.".to_string());
    }
    let mut raw = None;
    for _ in 0..20 {
        if let Ok(content) = fs::read_to_string(domains_path) {
            raw = Some(content);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    // A missing or unreadable list must abort: falling through with an empty
    // list would block nothing in blacklist mode and the entire bundled list in
    // whitelist mode.
    let Some(raw) = raw else {
        return Err("Could not read the domain list; the block was not started.".to_string());
    };

    // Validate every domain at the privileged boundary — never trust the
    // frontend. An invalid entry aborts the whole request instead of being
    // dropped: dropping one changes the meaning of a whitelist.
    let raw_domains: Vec<String> = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    let domains = blocker::hosts::canonicalize_domains(&raw_domains).map_err(|error| {
        format!("The domain list was empty or invalid ({error}); the block was not started.")
    })?;

    let mode = blocker::Mode::parse(&args[2]).ok_or_else(|| {
        format!(
            "Unknown block mode '{}'; the block was not started.",
            args[2]
        )
    })?;

    let deadline = match args.get(3) {
        None => None,
        Some(value) => {
            let parsed = value.parse::<u64>().map_err(|_| {
                format!("Malformed absolute deadline '{value}'; the block was not started.")
            })?;
            if parsed == 0 {
                return Err("Malformed absolute deadline; the block was not started.".to_string());
            }
            Some(parsed)
        }
    };

    let outcome = blocker::arm_block_reusing(seconds, deadline, &domains, mode)
        .map_err(|error| format!("Could not arm the block: {error}"))?;

    if outcome.reused {
        // The running session already covers this request; a second watcher
        // would be a duplicate, so nothing is replaced or restarted.
        return Ok(());
    }
    let session = outcome.session_id;

    if blocker::watcher_is_ready(&session) {
        return commit_session(&session);
    }

    // Without a watcher nothing would ever lift the block, so a failed launch
    // rolls the block back instead of reporting success. Commit only after the
    // watcher proves it reached its polling loop; a spawned-but-dead watcher
    // must not leave the transaction open.
    if let Err(error) = spawn_watcher_process(&session) {
        eprintln!("{error}. Rolling back.");
        rollback_and_restore(&session);
        return Err("Could not start the unlock watcher; the block was not started.".to_string());
    }
    if !blocker::wait_for_watcher_ready(&session, Duration::from_secs(10)) {
        eprintln!("The unlock watcher did not start. Rolling back.");
        rollback_and_restore(&session);
        return Err("The unlock watcher did not start; the block was not started.".to_string());
    }

    commit_session(&session)
}

fn commit_session(session: &str) -> Result<(), String> {
    match blocker::finalize_transaction_detailed(session) {
        Ok(outcome) if outcome.is_committed() => {
            if let blocker::FinalizeOutcome::Committed { cleanup_warnings } = &outcome
                && !cleanup_warnings.is_empty()
            {
                eprintln!(
                    "The block was committed with cleanup warnings: {}",
                    cleanup_warnings.join("; ")
                );
            }
            Ok(())
        }
        // The block is live and only its watcher is missing. Rolling back here
        // would destroy a committed session, so report the pending recovery.
        Ok(outcome @ blocker::FinalizeOutcome::RecoveryPending { .. }) => {
            eprintln!("{}", outcome.describe());
            Err(outcome.describe())
        }
        // Another session owns the block: do not touch it.
        Ok(blocker::FinalizeOutcome::Superseded) => Err(
            "Another block is active; this request was not committed and nothing was changed."
                .to_string(),
        ),
        Ok(outcome) => {
            rollback_and_restore(session);
            Err(format!("{}.", outcome.describe()))
        }
        Err(error) => {
            rollback_and_restore(session);
            Err(format!("Could not commit the block: {error}"))
        }
    }
}

// ---------------------------------------------------------------------------
// `clear <keystrokes> [expected-session-id]`
// The passphrase check and the disarm happen under one exclusive lock, so no
// other process can replace the session in between.
fn helper_clear(args: &[String]) -> Result<(), String> {
    if args.is_empty() || args.len() > 2 {
        return Err("The elevated stop request had the wrong number of arguments.".to_string());
    }
    let typed = args[0]
        .parse::<u64>()
        .map_err(|_| "Malformed keystroke count; nothing was stopped.".to_string())?;
    let expected = args
        .get(1)
        .map(String::as_str)
        .filter(|value| !value.is_empty());
    blocker::check_passphrase_and_disarm_for(expected, typed)
        .map_err(|error| format!("Could not clear the block: {error}"))
}

// ---------------------------------------------------------------------------
// One-shot startup recovery, run from the Tauri setup hook exactly once per
// launch rather than from status polling.
//
// A reboot keeps `/etc/hosts` and the deadline but kills the watcher, so a
// block left behind can never lift itself: an armed one runs out its countdown
// with nobody to lift it, and one whose deadline already passed stays on
// indefinitely. The elevated `resume` path handles both — it re-arms the
// watcher for a live session and disarms a session whose deadline has passed —
// as well as replaying an interrupted transaction.
fn reconcile_leftover_block() {
    if let Err(error) = reconcile_once() {
        eprintln!("Startup recovery did not finish: {error}");
    }
}

// ---------------------------------------------------------------------------
// Privileged startup reconciliation: migrate legacy files, reconcile an
// interrupted transaction, then restore the watcher for a live session.
fn helper_resume() -> Result<(), String> {
    let state = blocker::reconcile_startup()
        .map_err(|error| format!("Could not reconcile the previous block: {error}"))?;
    match state {
        blocker::StartupState::Idle | blocker::StartupState::RolledBack => Ok(()),
        blocker::StartupState::Active {
            watcher_missing: false,
            ..
        } => Ok(()),
        blocker::StartupState::Active {
            session,
            watcher_missing: true,
        }
        | blocker::StartupState::AwaitingWatcher(session) => {
            spawn_watcher_process(&session)?;
            if !blocker::wait_for_watcher_ready(&session, Duration::from_secs(10)) {
                return Err(
                    "The unlock watcher did not start; the block may not lift on schedule."
                        .to_string(),
                );
            }
            commit_session(&session)
        }
    }
}

// ---------------------------------------------------------------------------
// Prove the elevated helper can read the hosts file and write beside it, with
// no change to the hosts file itself.
fn probe_permissions() -> Result<(), String> {
    // Validate the privileged state directory before anything else uses it.
    blocker::paths::ensure_state_dir()
        .map_err(|error| format!("The Blocker state directory is not safe to use: {error}"))?;
    let hosts = blocker::paths::hosts_path();
    fs::read_to_string(&hosts)
        .map_err(|error| format!("Could not read {}: {error}", hosts.display()))?;
    let dir = hosts
        .parent()
        .ok_or_else(|| "The hosts file has no parent directory.".to_string())?;
    let probe = dir.join("hosts.blocker-probe");
    fs::write(&probe, b"probe")
        .map_err(|error| format!("Could not write to {}: {error}", dir.display()))?;
    let _ = fs::remove_file(&probe);
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--elevated") {
        std::process::exit(run_elevated_helper(&args[2..]));
    }
    // Emergency stop without opening the window:
    // `Blocker kill` (sudo / Administrator terminal).
    if matches!(
        args.get(1).map(String::as_str),
        Some("kill") | Some("--kill")
    ) {
        blocker::kill_all();
        std::process::exit(0);
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        // Recover any block a restart left behind before the UI is used. The
        // work involves an elevation prompt, so it runs off the main thread and
        // the window opens immediately.
        .setup(|_app| {
            std::thread::spawn(reconcile_leftover_block);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            build_info,
            load_state,
            save_state,
            block_status,
            block_satisfies,
            reconcile_block,
            apply_block,
            test_elevation,
            clear_block,
            passphrase_len,
            passphrase_required,
            set_require_passphrase,
            set_passphrase_len,
            notify,
            set_autostart,
            autostart_enabled,
            open_data_folder
        ])
        .run(tauri::generate_context!())
        .expect("error while running Blocker");
}

// ---------------------------------------------------------------------------
// The elevated helper parses raw command-line arguments, so a malformed request
// must be refused before any state is read or written.
#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    /// A readable domain list for the checks that run after the list is read.
    /// Each test uses its own file so they can run in parallel.
    fn domain_list(name: &str) -> String {
        let path = std::env::temp_dir().join(format!(
            "blocker-helper-args-{}-{name}.txt",
            std::process::id()
        ));
        fs::write(&path, "youtube.com\n").expect("write the domain list");
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn apply_rejects_wrong_argument_counts() {
        for values in [
            args(&[]),
            args(&["60", "domains.txt"]),
            args(&["60", "domains.txt", "blacklist", "0", "extra"]),
        ] {
            let error = helper_apply(&values).expect_err("wrong count must fail");
            assert!(
                error.contains("wrong number of arguments"),
                "unexpected error: {error}"
            );
        }
    }

    #[test]
    fn apply_rejects_a_malformed_length() {
        let error = helper_apply(&args(&["abc", "domains.txt", "blacklist"]))
            .expect_err("a non-numeric length must fail");
        assert!(error.contains("Malformed block length"), "{error}");

        let error = helper_apply(&args(&["0", "domains.txt", "blacklist"]))
            .expect_err("a zero length must fail");
        assert!(error.contains("Missing block length"), "{error}");
    }

    #[test]
    fn apply_rejects_a_missing_domain_list_path() {
        let error = helper_apply(&args(&["60", "", "blacklist"]))
            .expect_err("an empty path must fail");
        assert!(error.contains("Missing domain list"), "{error}");
    }

    #[test]
    fn apply_rejects_an_unknown_mode() {
        let list = domain_list("mode");
        let error = helper_apply(&args(&["60", list.as_str(), "blocklist"]))
            .expect_err("an unknown mode must fail");
        let _ = fs::remove_file(&list);
        assert!(error.contains("Unknown block mode 'blocklist'"), "{error}");
    }

    #[test]
    fn apply_rejects_a_malformed_deadline() {
        let list = domain_list("deadline");
        let error = helper_apply(&args(&["60", list.as_str(), "blacklist", "soon"]))
            .expect_err("a non-numeric deadline must fail");
        assert!(error.contains("Malformed absolute deadline"), "{error}");

        let error = helper_apply(&args(&["60", list.as_str(), "blacklist", "0"]))
            .expect_err("a zero deadline must fail");
        let _ = fs::remove_file(&list);
        assert!(error.contains("Malformed absolute deadline"), "{error}");
    }

    #[test]
    fn clear_rejects_wrong_argument_counts() {
        for values in [args(&[]), args(&["0", "session", "extra"])] {
            let error = helper_clear(&values).expect_err("wrong count must fail");
            assert!(
                error.contains("wrong number of arguments"),
                "unexpected error: {error}"
            );
        }
    }

    #[test]
    fn clear_rejects_a_malformed_keystroke_count() {
        let error = helper_clear(&args(&["ten"])).expect_err("a non-numeric count must fail");
        assert!(error.contains("Malformed keystroke count"), "{error}");
    }
}
