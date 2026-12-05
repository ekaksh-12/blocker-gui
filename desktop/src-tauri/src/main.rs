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

#[tauri::command]
fn load_state(app: AppHandle) -> Result<AppState, String> {
    let path = state_path(&app)?;
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(AppState::default()),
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
    let dir = path.parent().ok_or_else(|| "State file has no parent.".to_string())?;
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
    let snapshot = blocker::session_snapshot();
    let blocked = blocker::hosts::is_blocked();
    let active = snapshot.as_ref().is_some_and(|state| state.active) && blocked;
    let mode = snapshot
        .as_ref()
        .map(|state| state.mode.as_str().to_string())
        .unwrap_or_else(|| blocker::load_mode().as_str().to_string());
    let sites = snapshot
        .as_ref()
        .map(|state| state.domains.clone())
        .unwrap_or_else(blocker::hosts::load_domains);

    BlockStatus {
        active,
        remaining: if active {
            snapshot.as_ref().map(|state| state.remaining).unwrap_or(0)
        } else {
            0
        },
        elevated_ready: elevation_available(),
        stale: blocked && !active,
        ends_at: if active {
            snapshot.as_ref().map(|state| state.ends_at).unwrap_or(0)
        } else {
            0
        },
        mode,
        sites,
        recovery_error: blocker::recovery_error(),
        session_id: snapshot.as_ref().map(|state| state.session_id.clone()),
        armed_at: snapshot.as_ref().map(|state| state.armed_at).unwrap_or(0),
    }
}

/// Ask the core whether the running session already satisfies a request. This
/// compares mode, canonical domains, deadline and the real hosts-file state; the
/// frontend must not decide reuse from duration alone.
#[tauri::command]
fn block_satisfies(seconds: u64, sites: Vec<String>, mode: String) -> Option<u64> {
    let mode = blocker::Mode::parse(&mode)?;
    let domains = blocker::hosts::canonicalize_domains(&sites).ok()?;
    blocker::existing_block_satisfies(seconds, &domains, mode)
}

/// Reconcile a block left behind by a reboot or a crash: the hosts file and the
/// deadline survive, but the watcher that lifts the block and serves the focus
/// page does not. Reports what it did so the UI can say so.
#[tauri::command]
async fn reconcile_block() -> Result<String, String> {
    match blocker::pending_block() {
        blocker::Pending::None => Ok("none".to_string()),
        blocker::Pending::Expired => {
            tauri::async_runtime::spawn_blocking(move || {
                elevate(&["clear".to_string(), "0".to_string()])?;
                wait_until(false)
            })
            .await
            .map_err(|error| error.to_string())??;
            Ok("cleaned".to_string())
        }
        blocker::Pending::Active => {
            tauri::async_runtime::spawn_blocking(move || elevate(&["resume".to_string()]))
                .await
                .map_err(|error| error.to_string())??;
            Ok("resumed".to_string())
        }
    }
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
    path.push(format!("blocker-sites-{}-{}.txt", std::process::id(), stamp));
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
        if let Some(code) = status.code() {
            if code == 126 || code == 127 {
                return Err("Authorization was cancelled.".to_string());
            }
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
    format!("'{}'", value.replace('\'', "'\\''"))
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
async fn apply_block(seconds: u64, sites: Vec<String>, mode: String, absolute_deadline: Option<u64>) -> Result<(), String> {
    if seconds == 0 {
        return Err("Pick a block length first.".to_string());
    }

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

    if let Some(deadline) = absolute_deadline {
        if deadline <= blocker::now_secs() {
            return Err("The scheduled window already ended; the block was not started.".to_string());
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
        if let Some(deadline) = absolute_deadline {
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

/// Ask an elevated helper to prove it can reach the hosts file without changing
/// it. A permission test must never replace a running block.
#[tauri::command]
async fn test_elevation() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || elevate(&["probe".to_string()]))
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

#[tauri::command]
async fn clear_block(keystrokes: u64) -> Result<(), String> {
    // Same rule the elevated helper applies; checked here too so a locked early
    // exit fails with a clear message instead of a password prompt.
    blocker::check_passphrase(keystrokes)?;
    tauri::async_runtime::spawn_blocking(move || {
        elevate(&["clear".to_string(), keystrokes.to_string()])?;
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
    let _ = app
        .notification()
        .builder()
        .title(title)
        .body(body)
        .show();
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
        Some("apply") => {
            let seconds = args
                .get(1)
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
            if seconds == 0 {
                eprintln!("Missing block length; the block was not started.");
                return 1;
            }

            let domains_path = args.get(2).cloned().unwrap_or_default();
            let mut raw = None;
            for _ in 0..20 {
                if let Ok(content) = fs::read_to_string(&domains_path) {
                    raw = Some(content);
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            // A missing or unreadable list must abort: falling through with an
            // empty list would block nothing in blacklist mode and the entire
            // bundled list in whitelist mode.
            let Some(raw) = raw else {
                eprintln!("Could not read the domain list; the block was not started.");
                return 1;
            };

            // Validate every domain at the privileged boundary — never trust
            // the frontend. An invalid entry aborts the whole request instead of
            // being dropped: dropping one changes the meaning of a whitelist.
            let raw_domains: Vec<String> = raw
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect();
            let domains = match blocker::hosts::canonicalize_domains(&raw_domains) {
                Ok(domains) => domains,
                Err(error) => {
                    eprintln!("The domain list was empty or invalid ({error}); the block was not started.");
                    return 1;
                }
            };

            let mode = args
                .get(3)
                .and_then(|value| blocker::Mode::parse(value))
                .unwrap_or(blocker::Mode::Blacklist);

            // Optional absolute deadline (arg 4) - if provided, block ends at this exact wall-clock time
            let absolute_deadline = args.get(4).and_then(|v| v.parse::<u64>().ok());

            let session = match blocker::arm_block_with_deadline(seconds, absolute_deadline, &domains, mode) {
                Ok(session) => session,
                Err(error) => {
                    eprintln!("Could not arm the block: {error}");
                    return 1;
                }
            };

            // Without a watcher nothing would ever lift the block, so a failed
            // launch rolls the block back instead of reporting success. Commit
            // only after the watcher proves it reached its polling loop; a
            // spawned-but-dead watcher must not leave the transaction open.
            if let Err(error) = blocker::spawn_detached(
                &blocker::current_exe(),
                &["--elevated", "wait", session.as_str()],
            ) {
                eprintln!("Could not start the unlock watcher: {error}. Rolling back.");
                if let Err(rollback) = blocker::rollback_transaction_for_session(&session) {
                    eprintln!("Could not roll back the block: {rollback}");
                }
                return 1;
            }
            if !blocker::wait_for_watcher_ready(&session, Duration::from_secs(10)) {
                eprintln!("The unlock watcher did not start. Rolling back.");
                if let Err(rollback) = blocker::rollback_transaction_for_session(&session) {
                    eprintln!("Could not roll back the block: {rollback}");
                }
                return 1;
            }
            match blocker::finalize_transaction(&session) {
                Ok(true) => 0,
                Ok(false) => {
                    eprintln!("The block transaction could not be committed. Rolling back.");
                    let _ = blocker::rollback_transaction_for_session(&session);
                    1
                }
                Err(error) => {
                    eprintln!("Could not commit the block: {error}. Rolling back.");
                    let _ = blocker::rollback_transaction_for_session(&session);
                    1
                }
            }
        }
        Some("probe") => match probe_permissions() {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error}");
                1
            }
        },
        Some("clear") => {
            let keystrokes = args
                .get(1)
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
            if let Err(error) = blocker::check_passphrase(keystrokes) {
                eprintln!("{error}");
                return 1;
            }
            match blocker::disarm_block() {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("Could not clear the block: {error}");
                    1
                }
            }
        }
        Some("passphrase") => {
            let required = args.get(1).map(String::as_str) == Some("1");
            match blocker::save_passphrase_required(required) {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("Could not save the passphrase setting: {error}");
                    1
                }
            }
        }
        Some("passphrase_len") => {
            let len = args
                .get(1)
                .and_then(|value| value.parse::<u16>().ok())
                .unwrap_or(blocker::PASSPHRASE_LEN);
            match blocker::save_passphrase_len(len) {
                Ok(()) => 0,
                Err(error) => {
                    eprintln!("Could not save the passphrase length: {error}");
                    1
                }
            }
        }
        Some("resume") => {
            // Still armed? Re-launch the watcher (as root) so the countdown ends
            // the block and the focus page is served again. Otherwise nothing to do.
            let armed = blocker::remaining_seconds().map(|left| left > 0).unwrap_or(false);
            if !armed || !blocker::hosts::is_blocked() {
                return 0;
            }
            let session = blocker::current_session_id().unwrap_or_default();
            if let Err(error) = blocker::spawn_detached(
                &blocker::current_exe(),
                &["--elevated", "wait", session.as_str()],
            ) {
                eprintln!("Could not restore the unlock watcher: {error}");
                return 1;
            }
            if !session.is_empty()
                && !blocker::wait_for_watcher_ready(&session, Duration::from_secs(10))
            {
                eprintln!("The unlock watcher did not start; the block may not lift on schedule.");
                return 1;
            }
            0
        }
        Some("wait") => {
            blocker::wait_unlock(args.get(1).cloned());
            0
        }
        _ => 2,
    }
}

/// Prove the elevated helper can read the hosts file and write beside it, with
/// no change to the hosts file itself.
fn probe_permissions() -> Result<(), String> {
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
    if matches!(args.get(1).map(String::as_str), Some("kill") | Some("--kill")) {
        blocker::kill_all();
        std::process::exit(0);
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .invoke_handler(tauri::generate_handler![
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
