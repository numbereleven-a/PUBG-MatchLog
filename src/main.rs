#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod capture;
mod debug_log;
mod hotkeys;
mod icons;
mod match_store;
mod nicknames;
mod ocr;
mod parser;
mod ppocr;
mod pubg;
mod settings;
mod tracker;

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::windows::WindowExtWindows;
use tao::window::{Icon as WindowIcon, Window, WindowBuilder};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM};
use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};
use windows::Win32::UI::HiDpi::{
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumThreadWindows, GetWindowLongW, IsWindowVisible, MessageBoxW, SetForegroundWindow,
    SetWindowPos, ShowWindow, GWL_EXSTYLE, HWND_NOTOPMOST, HWND_TOPMOST, MB_ICONERROR, MB_OK,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_RESTORE,
    SW_SHOWNORMAL, WS_EX_TOPMOST,
};
use wry::http::{Response, StatusCode};
use wry::{WebContext, WebViewBuilder};

use crate::capture::{
    enumerate_monitors, ffmpeg_available, probe_video_match_id, probe_video_squad_hud,
    ScreenCapturer, VideoCapturer, VideoFrameRead, MAX_VIDEO_SEEK_SECS,
};
use crate::debug_log::DebugLogger;
use crate::hotkeys::{HotkeyAction, HotkeyBindings, HotkeyManager, HotkeyStatus};
use crate::icons::{resolve_assets_dir, IconBank};
use crate::match_store::{
    analytics_with_names, build_match_record, clear_session_state, find_archived_match_near,
    is_same_match_record, ArchiveTarget,
    load_archive_backups, load_match_detail, load_session_state, matches_resumable_base_id,
    merge_archive_records, now_unix_secs, records_same_match, resolve_archive_dir,
    save_archive_backups, save_existing_match_record, save_match_record, save_recovery_state,
    save_session_state, temp_manual_archive_paths,
    unique_post_reset_archive_key, unique_same_day_archive_key, unix_to_local_hhmmss,
    unix_to_local_ymd, AnalyticsReport, MatchRecord,
};
use crate::ocr::WinOcr;
use crate::parser::{
    parse_alive_counter, parse_bottom_left_squad_hud, parse_bottom_right_match_id, parse_killed_counter, FrameParser,
};
use crate::settings::AppSettings;
use crate::tracker::{MatchIdTransition, MatchTracker, UiSnapshot, VideoUiState};

const GITHUB_REPO_URL: &str = "https://github.com/numbereleven-a/PUBG-MatchLog";

#[derive(Debug, Clone, Serialize)]
struct ToastNotice {
    /// "ok" | "warn" | "error"
    kind: String,
    /// "match_saved" | "match_empty" | "archive_error"
    code: String,
    detail: Option<String>,
}

impl ToastNotice {
    fn ok(code: &str) -> Self {
        Self {
            kind: "ok".to_string(),
            code: code.to_string(),
            detail: None,
        }
    }
    fn warn(code: &str) -> Self {
        Self {
            kind: "warn".to_string(),
            code: code.to_string(),
            detail: None,
        }
    }
    fn error(code: &str, detail: String) -> Self {
        Self {
            kind: "error".to_string(),
            code: code.to_string(),
            detail: Some(detail),
        }
    }
}

struct SignalOnDrop(Arc<(Mutex<bool>, Condvar)>);

impl Drop for SignalOnDrop {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        if let Ok(mut done) = lock.lock() {
            *done = true;
            cvar.notify_all();
        }
    }
}

enum UserEvent {
    Tools(serde_json::Value),
    Imported(Result<pubg::Import, &'static str>),
    SyncTick,
    Synced(Result<serde_json::Value, &'static str>),
    KeyDialogDone(Option<PathBuf>),
    Snapshot(Box<UiSnapshot>),
    Analytics(u64, Box<AnalyticsReport>),
    MatchDetail(Box<Option<MatchRecord>>),
    Toast(ToastNotice),
    Hotkey(HotkeyAction),
    IpcMessage(String),
    VideoDialogDone(Option<PathBuf>),
    ArchiveDirDialogDone(Option<PathBuf>),
}

#[derive(Debug)]
enum WorkerCmd {
    SetMode {
        mode: String,
        rev: u64,
    },
    SelectMonitor {
        index: usize,
        rev: u64,
    },
    AcceptDetectedNewMatch(String),
    DismissDetectedNewMatch(String),
    SetTeamSize {
        size: usize,
        rev: u64,
    },
    SetAlwaysOnTop {
        val: bool,
        rev: u64,
    },
    UpdateSettings {
        settings: Box<AppSettings>,
        rev: u64,
    },
    ResetSettings {
        rev: u64,
    },
    SetArchiveDir(PathBuf),
    SetKeyFile(String),
    OpenArchiveDir,
    SaveMatchNow {
        period_days: u32,
        team_size_filter: usize,
    },
    LoadAnalytics {
        period_days: u32,
        team_size_filter: usize,
    },
    GetMatchDetail(ArchiveTarget),
    SetMatchOutcome {
        target: ArchiveTarget,
        outcome: String,
        period_days: u32,
        team_size_filter: usize,
    },
    DeleteMatchRecord {
        target: ArchiveTarget,
        period_days: u32,
        team_size_filter: usize,
    },
    CaptureRoiPreview,
    ReloadNames,
    AppendNames(Vec<String>),
    PlayVideo(PathBuf),
    VideoTogglePause,
    VideoStop,
    VideoSeek(u64),
    VideoSetSpeed(f64),
    MonitorTogglePause,
    ToggleActivePause,
    LogLine(String),
    OpenLogsDir,
    ClearFeed,
    Reset,
    FinishLobbyMatch,
    RequestSnapshot,
    Shutdown,
}

#[derive(Deserialize)]
struct IpcCommand {
    cmd: String,
    api_key: Option<String>,
    player: Option<String>,
    compare: Option<bool>,
    list: Option<usize>,
    mode: Option<String>,
    monitor_index: Option<usize>,
    size: Option<usize>,
    msg: Option<String>,
    settings: Option<AppSettings>,
    settings_rev: Option<u64>,
    seek_sec: Option<u64>,
    speed: Option<f64>,
    url: Option<String>,
    period_days: Option<u32>,
    team_size_filter: Option<usize>,
    archive_target: Option<ArchiveTarget>,
    match_id: Option<String>,
    outcome: Option<String>,
    recording: Option<bool>,
}

fn bindings_from_settings(s: &AppSettings) -> HotkeyBindings {
    HotkeyBindings {
        feed_filter: s.hotkey_feed_filter.clone(),
        team_sort: s.hotkey_team_sort.clone(),
        hud_only: s.hotkey_hud_only.clone(),
        toggle_tab: s.hotkey_toggle_tab.clone(),
        hide_wiped: s.hotkey_hide_wiped.clone(),
        compact: s.hotkey_compact.clone(),
        always_on_top: s.hotkey_always_on_top.clone(),
        cycle_format: s.hotkey_cycle_format.clone(),
        cycle_layout: s.hotkey_cycle_layout.clone(),
        toggle_pause: s.hotkey_toggle_pause.clone(),
        save_match: s.hotkey_save_match.clone(),
        reset_match: s.hotkey_reset_match.clone(),
    }
}

/// Synchronously applies WS_EX_TOPMOST via Win32 SetWindowPos (avoiding tao's SWP_ASYNCWINDOWPOS quirk)
/// and returns whether WS_EX_TOPMOST is confirmed active on the HWND.
fn apply_always_on_top(window: &Window, on_top: bool) -> bool {
    window.set_always_on_top(on_top);
    let hwnd = HWND(window.hwnd() as *mut _);
    unsafe {
        let insert_after = if on_top { HWND_TOPMOST } else { HWND_NOTOPMOST };
        let _ = SetWindowPos(
            hwnd,
            insert_after,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
        );
        (GetWindowLongW(hwnd, GWL_EXSTYLE) & (WS_EX_TOPMOST.0 as i32)) != 0
    }
}

fn is_safe_external_url(url: &str) -> bool {
    let trimmed = url.trim();
    let allowed = trimmed == GITHUB_REPO_URL
        || trimmed == "https://developer.pubg.com/"
        || trimmed.starts_with("https://github.com/numbereleven-a/PUBG-MatchLog/")
        || trimmed == "https://boosty.to/numbereleven"
        || trimmed.starts_with("https://boosty.to/numbereleven/");
    allowed
        && !trimmed.contains('\\')
        && !trimmed.contains("..")
        && !trimmed.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '"' | '\'' | '&' | '|' | ';' | '<' | '>' | '^' | '%')
        })
}

fn sanitize_ipc_log_text(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for ch in s.chars().take(max_chars) {
        if ch == '\r' || ch == '\n' || ch == '\t' {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn log_path_label(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

struct KillOnCloseJob(windows::Win32::Foundation::HANDLE);

impl Drop for KillOnCloseJob {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// Assigns the current process to a Win32 Job Object with `KILL_ON_JOB_CLOSE` so any spawned
/// child processes (e.g. `ffmpeg.exe`) are automatically terminated if shutdown times out.
fn attach_kill_on_close_job() -> Option<KillOnCloseJob> {
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let job = CreateJobObjectW(None, None).ok()?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
        .is_err()
            || AssignProcessToJobObject(job, GetCurrentProcess()).is_err()
        {
            let _ = windows::Win32::Foundation::CloseHandle(job);
            return None;
        }
        Some(KillOnCloseJob(job))
    }
}

const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

fn open_safe_directory_in_explorer(dir: &Path) -> bool {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::process::CommandExt;
    use windows::Win32::System::SystemInformation::GetWindowsDirectoryW;
    if fs::create_dir_all(dir).is_err() || !dir.is_dir() {
        return false;
    }
    let Ok(canon) = fs::canonicalize(dir) else {
        return false;
    };
    if !canon.is_dir() {
        return false;
    }
    // Strip Windows verbatim prefixes (`\\?\UNC\...` -> `\\...`, `\\?\C:\...` -> `C:\...`)
    // because explorer.exe does not accept verbatim paths cleanly.
    let raw = canon.to_string_lossy();
    let clean: String = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
    };
    if clean.starts_with('/') || clean.starts_with('-') {
        return false;
    }
    let mut buf = [0u16; 512];
    let len = unsafe { GetWindowsDirectoryW(Some(&mut buf)) } as usize;
    if len == 0 || len >= buf.len() {
        return false;
    }
    let win_dir = PathBuf::from(std::ffi::OsString::from_wide(&buf[..len]));
    let exe = win_dir.join("explorer.exe");
    Command::new(&exe)
        .arg(&clean)
        .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
        .or_else(|_| Command::new(&exe).arg(&clean).spawn())
        .is_ok()
}

fn open_name_file(dir: &Path, file: &str) -> bool {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::process::CommandExt;
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buf = [0u16; 512];
    let len = unsafe { GetSystemDirectoryW(Some(&mut buf)) } as usize;
    if len == 0 || len >= buf.len() || nicknames::ensure_files(dir).is_err() {
        return false;
    }
    let system = PathBuf::from(std::ffi::OsString::from_wide(&buf[..len]));
    let exe = system.join("notepad.exe");
    let target = dir.join(file);
    Command::new(&exe)
        .arg(&target)
        .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
        .or_else(|_| Command::new(&exe).arg(&target).spawn())
        .is_ok()
}

fn focus_thread_dialog(tid: u32) {
    if tid == 0 {
        return;
    }
    unsafe {
        extern "system" fn cb(hwnd: HWND, _lparam: LPARAM) -> BOOL {
            unsafe {
                if IsWindowVisible(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = SetForegroundWindow(hwnd);
                    return BOOL(0);
                }
                BOOL(1)
            }
        }
        let _ = EnumThreadWindows(tid, Some(cb), LPARAM(0));
    }
}

fn open_safe_external_url(url: &str) {
    let trimmed = url.trim();
    if !is_safe_external_url(trimmed) {
        return;
    }
    let op = HSTRING::from("open");
    let target = HSTRING::from(trimmed);
    unsafe {
        let _ = ShellExecuteW(
            HWND(std::ptr::null_mut()),
            &op,
            &target,
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn resolve_safe_icon_path(icons_root: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty()
        || rel.contains('\\')
        || rel.contains(':')
        || !rel.to_ascii_lowercase().ends_with(".png")
    {
        return None;
    }
    let rel_path = Path::new(rel);
    let mut comps = rel_path.components();
    let mut has_any = false;
    for comp in &mut comps {
        match comp {
            Component::Normal(_) => has_any = true,
            _ => return None,
        }
    }
    if !has_any {
        return None;
    }
    let canon_root = fs::canonicalize(icons_root).ok()?;
    let canon_full = fs::canonicalize(canon_root.join(rel_path)).ok()?;
    if canon_full.starts_with(&canon_root) && canon_full.is_file() {
        Some(canon_full)
    } else {
        None
    }
}

fn show_startup_error_box(message: &str) {
    let title = HSTRING::from("PUBG-MatchLog");
    let text = HSTRING::from(message);
    unsafe {
        let _ = MessageBoxW(
            HWND(std::ptr::null_mut()),
            &text,
            &title,
            MB_OK | MB_ICONERROR,
        );
    }
}

fn elapsed_at_least(last: Option<Instant>, dur: Duration) -> bool {
    last.is_none_or(|t| t.elapsed() >= dur)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn resolve_app_base_dir(assets_dir: &Path) -> PathBuf {
    assets_dir
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn load_window_icon() -> Option<WindowIcon> {
    let bytes = include_bytes!("../assets/app_icon_64.png");
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    WindowIcon::from_rgba(img.into_raw(), w, h).ok()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // CLI headless verification / benchmark mode:
    // pubg-matchlog --bench-video <video.mp4> [--fps 4] [--team-size 2] [--debug-log] [--nicknames-dir <dir>]
    if let Some(pos) = args.iter().position(|a| a == "--bench-video") {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
        let Some(video_arg) = args.get(pos + 1) else {
            eprintln!(
                "Usage: pubg-matchlog --bench-video <path.mp4> [--fps 4] [--team-size 2] [--debug-log] [--nicknames-dir <dir>]"
            );
            std::process::exit(1);
        };
        let fps = args
            .iter()
            .position(|a| a == "--fps")
            .and_then(|i| args.get(i + 1))
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v.clamp(0.5, 60.0))
            .unwrap_or(4.0);
        let team_size = AppSettings::normalize_team_size(
            args.iter()
                .position(|a| a == "--team-size")
                .and_then(|i| args.get(i + 1))
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(2),
        );
        let debug_log = args.iter().any(|a| a == "--debug-log");
        let nicknames_dir = args
            .iter()
            .position(|a| a == "--nicknames-dir")
            .and_then(|i| args.get(i + 1))
            .map(PathBuf::from);
        if let Err(e) = run_bench_video(
            PathBuf::from(video_arg),
            fps,
            team_size,
            debug_log,
            nicknames_dir,
        ) {
            eprintln!("Benchmark error: {e}");
            std::process::exit(1);
        }
        return;
    }

    if let Err(e) = run_gui() {
        eprintln!("PUBG-MatchLog error: {e}");
        show_startup_error_box(&format!("Failed to start PUBG-MatchLog:\n\n{e}"));
        std::process::exit(1);
    }
}

fn run_bench_video(
    video_path: PathBuf,
    fps: f64,
    team_size: usize,
    enable_debug_log: bool,
    nicknames_dir: Option<PathBuf>,
) -> Result<(), String> {
    unsafe {
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
    }
    let assets_dir = resolve_assets_dir()?;
    let base_dir = resolve_app_base_dir(&assets_dir);
    let mut logger = DebugLogger::new(&base_dir, enable_debug_log, enable_debug_log);
    let icons = IconBank::load(&assets_dir)?;
    let ocr = WinOcr::new()?;
    if let Err(e) = ocr.set_ppocr(AppSettings::load(&base_dir)?.ppocr_enabled) {
        eprintln!("PP-OCR unavailable: {e}");
    }
    println!("Killfeed OCR: {}", if ocr.ppocr_active() { "PP-OCRv5 Mobile EN" } else { "Windows OCR" });
    let mut parser = FrameParser::new();
    let mut tracker = MatchTracker::new(team_size);
    tracker.use_absolute_ts = true;

    // Probe bottom-left squad HUD and bottom-right Match ID watermark across gameplay
    // (extra later timestamps handle sustained bright yellow grass/sand or map overlays in the first minute).
    for probe_sec in [1u64, 4, 5, 8, 12, 20, 30, 45, 60, 90, 120, 180, 240] {
        if tracker.squad_needs_retry() {
            if let Some(hud) = probe_video_squad_hud(&video_path, probe_sec) {
                let slots = parse_bottom_left_squad_hud(&hud, &ocr);
                if !slots.is_empty() {
                    tracker.merge_detected_squad_slots(&slots);
                }
            }
        }
        if tracker.current_match_id.is_none() {
            if let Some(mid_frame) = probe_video_match_id(&video_path, probe_sec) {
                if let Some(wm) = parse_bottom_right_match_id(&mid_frame, &ocr) {
                    if let Some(nick) = wm.player_nick.as_deref() {
                        tracker.set_detected_my_nick(nick);
                    }
                    if let MatchIdTransition::Bound(id) = tracker.observe_match_id(&wm.match_id) {
                        tracker.current_match_id = Some(id);
                        tracker.match_status = "active".to_string();
                    }
                }
            }
        }
        if !tracker.squad_needs_retry() && tracker.current_match_id.is_some() {
            break;
        }
    }

    let mut video = VideoCapturer::open(&video_path, fps)?;

    logger.line(&format!(
        "BENCH_START fps={fps:.1} team_size={team_size} icons={}",
        icons.weapon_count()
    ));

    let t0 = Instant::now();
    let mut frame_count = 0u64;
    let mut last_alive_sec: Option<u64> = None;

    loop {
        let (ts_ms, full_frame) = match video.next_frame() {
            VideoFrameRead::Frame(ts_ms, full_frame) => (ts_ms, full_frame),
            VideoFrameRead::Eof => break,
            VideoFrameRead::Error(err) => {
                logger.line(&format!("BENCH_VIDEO_ERR {err}"));
                return Err(err);
            }
        };
        frame_count += 1;
        let cur_sec = ts_ms / 1000;
        let need_alive = last_alive_sec.is_none_or(|s| cur_sec > s);
        let (alive_bar, frame) = full_frame.split_alive_and_killfeed_opt(need_alive);
        if need_alive {
            last_alive_sec = Some(cur_sec);
            if let Some(ab) = alive_bar.as_ref() {
                let alive = parse_alive_counter(ab, &ocr);
                tracker.observe_hud(alive, alive.and_then(|_| parse_killed_counter(ab, &ocr)), ts_ms);
            }
        }
        let rows = parser.parse_frame(
            &frame,
            &icons,
            &ocr,
            if enable_debug_log {
                Some(&mut logger)
            } else {
                None
            },
            ts_ms,
        );
        if let Some(err) = ocr.take_ppocr_error() {
            eprintln!("PP-OCR runtime error (falling back to Windows OCR): {err}");
            logger.line(&format!("PP_OCR_RUNTIME_ERR {err}"));
            parser.clear_cache();
        }
        tracker.ingest_capture(&rows, &parser.knock_badges, ts_ms);
    }

    let elapsed = t0.elapsed();
    let ms_per_frame = if frame_count > 0 {
        elapsed.as_secs_f64() * 1000.0 / frame_count as f64
    } else {
        0.0
    };

    println!(
        "=== BENCHMARK COMPLETE ===\nFrames: {} @ {:.1} fps | Elapsed: {:.2}s ({:.1} ms/frame)\nLoaded weapon/cause icons: {} | WinRT OCR calls: {} | Cached skips: {}\nDetected Match ID: {:?} | My Nick: {:?} | Bottom-left squad: {:?} | Matched my_team_id: {:?} | HUD ALIVE: {:?}",
        frame_count,
        fps,
        elapsed.as_secs_f64(),
        ms_per_frame,
        icons.weapon_count(),
        parser.ocr_calls_total,
        parser.ocr_skipped_cached,
        tracker.current_match_id,
        tracker.primary_my_nick(),
        tracker.detected_squad_names(),
        tracker.my_team_id,
        tracker.hud_alive
    );

    let (mut teams, mut events) = tracker.build_teams_and_canonical_events(true);
    if let Some(dir) = nicknames_dir.as_deref() {
        let lists = nicknames::Lists::load(dir)
            .map_err(|e| format!("Failed to load nicknames from {}: {e}", dir.display()))?;
        let mut own_roster = tracker.own_roster();
        lists.apply(&mut teams, &mut events, &mut own_roster, None);
        println!("Nicknames lists applied from {}: {}", dir.display(), lists.info());
    }
    println!("\n--- MATCH LOG ({} events) ---", events.len());
    for ev in &events {
        let atk = match (&ev.attacker_team, &ev.attacker_name) {
            (Some(t), Some(n)) => format!("[#{t}] {n}"),
            (Some(t), None) => format!("[#{t}] ?"),
            _ => "(env)".to_string(),
        };
        let weap = ev.weapon_name.as_deref().unwrap_or("wipe/bleed");
        let hs = if ev.headshot { " [HS]" } else { "" };
        let own = if ev.is_own_team { " *MY_TEAM*" } else { "" };
        println!(
            "  {} | {} --({} | {}{})--> [#{}] {}{}",
            ev.ts_label, atk, ev.action, weap, hs, ev.victim_team, ev.victim_name, own
        );
    }

    println!("\n--- TEAM CARDS ({} teams) ---", teams.len());
    for t in &teams {
        let players_desc: Vec<String> = t
            .players
            .iter()
            .map(|p| {
                let w = p
                    .weapon
                    .as_deref()
                    .map(|s| format!(" [{s}]"))
                    .unwrap_or_default();
                format!("{} ({}, {}K{})", p.name, p.status, p.kills, w)
            })
            .collect();
        println!(
            "  Team #{:02} | {:7} | {}/{} alive | {}K | {}",
            t.id,
            t.category,
            t.estimated_alive,
            team_size,
            t.total_kills,
            players_desc.join(" | ")
        );
    }

    Ok(())
}

fn run_gui() -> Result<(), String> {
    let assets_dir = resolve_assets_dir()?;
    let base_dir = resolve_app_base_dir(&assets_dir);
    use std::os::windows::fs::OpenOptionsExt;
    let _instance = fs::OpenOptions::new().create(true).write(true).truncate(false)
        .share_mode(0).open(base_dir.join("matchlog.lock"))
        .map_err(|e| format!("Cannot lock application directory: {e}"))?;
    let icons_root = assets_dir.join("icons");
    let initial_settings = loop {
        match AppSettings::load(&base_dir) {
            Ok(settings) => break settings,
            Err(error) => {
                use windows::Win32::UI::WindowsAndMessaging::{IDRETRY, MB_RETRYCANCEL};
                let choice = unsafe {
                    MessageBoxW(HWND::default(), &HSTRING::from(error.as_str()),
                        &HSTRING::from("PUBG-MatchLog"), MB_RETRYCANCEL | MB_ICONERROR)
                };
                if choice != IDRETRY {
                    return Ok(());
                }
            }
        }
    };

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let mut win_builder = WindowBuilder::new()
        .with_title("PUBG-MatchLog")
        .with_inner_size(LogicalSize::new(1200.0, 760.0))
        .with_min_inner_size(LogicalSize::new(520.0, 380.0))
        .with_always_on_top(initial_settings.always_on_top);
    if let Some(ico) = load_window_icon() {
        win_builder = win_builder.with_window_icon(Some(ico));
    }
    let window = win_builder
        .build(&event_loop)
        .map_err(|e| format!("Window creation failed: {e}"))?;

    let ipc_proxy = proxy.clone();
    let icons_dir_for_proto = icons_root.clone();
    let preview_png: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
    let preview_for_proto = Arc::clone(&preview_png);

    let webview_data_dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Pubg-MatchLog")
        .join("WebView2");
    let mut web_ctx = WebContext::new(Some(webview_data_dir));

    let webview = WebViewBuilder::with_web_context(&mut web_ctx)
        .with_custom_protocol("pubgassets".into(), move |_id, request| {
            let raw_path = request.uri().path().trim_start_matches('/');
            let path_part = raw_path.split('?').next().unwrap_or(raw_path);
            if path_part.is_empty() || path_part == "index.html" {
                return Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Type", "text/html; charset=utf-8")
                    .header("Cache-Control", "no-store")
                    .header("X-Content-Type-Options", "nosniff")
                    .header(
                        "Content-Security-Policy",
                        "default-src 'none'; img-src 'self' data:; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src https://api.github.com; base-uri 'none'; object-src 'none'; frame-ancestors 'none'",
                    )
                    .body(include_bytes!("../ui/index.html").to_vec().into())
                    .unwrap();
            }
            if path_part == "roi-preview.png" {
                if let Ok(guard) = preview_for_proto.lock() {
                    if let Some(bytes) = guard.as_ref() {
                        return Response::builder()
                            .status(StatusCode::OK)
                            .header("Content-Type", "image/png")
                            .header("Cache-Control", "no-store")
                            .header("X-Content-Type-Options", "nosniff")
                            .body(bytes.clone().into())
                            .unwrap();
                    }
                }
                return Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .header("X-Content-Type-Options", "nosniff")
                    .body(Vec::new().into())
                    .unwrap();
            }
            let rel = path_part.strip_prefix("icons/").unwrap_or(path_part);
            let Some(full_path) = resolve_safe_icon_path(&icons_dir_for_proto, rel) else {
                return Response::builder()
                    .status(StatusCode::FORBIDDEN)
                    .header("X-Content-Type-Options", "nosniff")
                    .body(Vec::new().into())
                    .unwrap();
            };
            match fs::read(&full_path) {
                Ok(bytes) => Response::builder()
                    .status(StatusCode::OK)
                    .header("Content-Type", "image/png")
                    .header("Cache-Control", "max-age=86400")
                    .header("X-Content-Type-Options", "nosniff")
                    .body(bytes.into())
                    .unwrap(),
                Err(_) => Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .header("X-Content-Type-Options", "nosniff")
                    .body(Vec::new().into())
                    .unwrap(),
            }
        })
        .with_navigation_handler(|uri| uri.starts_with("http://pubgassets.localhost/"))
        .with_new_window_req_handler(|_| false)
        .with_ipc_handler(move |req| {
            if req.uri().to_string().starts_with("http://pubgassets.localhost/") {
                let _ = ipc_proxy.send_event(UserEvent::IpcMessage(req.body().to_string()));
            }
        })
        .with_url("http://pubgassets.localhost/index.html")
        .build(&window)
        .map_err(|e| format!("WebView2 creation failed: {e}"))?;

    // Start global Win32 hotkey manager on dedicated thread
    let hk_proxy = proxy.clone();
    let hotkeys = Arc::new(HotkeyManager::start(
        bindings_from_settings(&initial_settings),
        move |action| {
            let _ = hk_proxy.send_event(UserEvent::Hotkey(action));
        },
    ));

    let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCmd>();
    let shutdown_done = Arc::new((Mutex::new(false), Condvar::new()));
    let worker_done = Arc::clone(&shutdown_done);
    let worker_proxy = proxy.clone();
    let worker_assets = assets_dir.clone();
    let worker_settings = initial_settings.clone();
    let worker_preview = Arc::clone(&preview_png);
    let worker_hotkeys = Arc::clone(&hotkeys);
    let analytics_gen = Arc::new(AtomicU64::new(0));
    let worker_analytics_gen = Arc::clone(&analytics_gen);

    let mut worker_handle = Some(thread::spawn(move || {
        worker_loop(
            worker_assets,
            worker_settings,
            worker_preview,
            worker_hotkeys,
            worker_analytics_gen,
            cmd_rx,
            worker_proxy,
            worker_done,
        );
    }));

    let _child_job = attach_kill_on_close_job();
    let mut always_on_top = initial_settings.always_on_top;
    let mut ui_lang_en = initial_settings.language == "en";
    let mut last_settings_rev: u64 = 0;
    let mut last_archive_dir = resolve_archive_dir(&base_dir, &initial_settings);
    let mut import_cancel: Option<Arc<AtomicBool>> = None;
    let mut sync_cancel: Option<Arc<AtomicBool>> = None;
    let mut sync_player = initial_settings.auto_sync_player.clone();
    let mut key_file = initial_settings.pubg_key_file.clone();
    let mut next_sync = nicknames::AutoNames::load(&base_dir)
        .map(|state| state.next_sync(&sync_player, now_unix_secs())).unwrap_or(0);
    let mut pending_names = Vec::new();
    let mut ui_ready = false;
    let mut file_dialog_open = false;
    let dialog_thread_id = Arc::new(AtomicU32::new(0));
    let dialog_proxy = proxy.clone();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(UserEvent::Tools(data)) => {
                let _ = webview.evaluate_script(&format!("window.applyTools?.({data});"));
            }
            Event::UserEvent(UserEvent::SyncTick) => {
                if !ui_ready || sync_player.is_empty() || sync_cancel.is_some() || import_cancel.is_some()
                    || now_unix_secs() < next_sync {
                    return;
                }
                let cancel = Arc::new(AtomicBool::new(false));
                sync_cancel = Some(cancel.clone());
                let (dir, player, file, events) = (base_dir.clone(), sync_player.clone(), key_file.clone(), proxy.clone());
                let _ = webview.evaluate_script("window.applyTools?.({kind:'sync',busy:true});");
                thread::spawn(move || {
                    let result = pubg::sync(&dir, &player, &file, &cancel);
                    let _ = events.send_event(UserEvent::Synced(result));
                });
            }
            Event::UserEvent(UserEvent::Synced(result)) => {
                let cancelled = sync_cancel.take().is_some_and(|c| c.load(Ordering::Relaxed));
                if result.is_ok() {
                    let _ = cmd_tx.send(WorkerCmd::ReloadNames);
                }
                let reply = if cancelled {
                    json!({"kind":"sync"})
                } else {
                    next_sync = now_unix_secs() + pubg::SYNC_INTERVAL;
                    result.unwrap_or_else(|message| json!({"kind":"sync","message":message,"retry":next_sync}))
                };
                let _ = webview.evaluate_script(&format!("window.applyTools?.({reply});"));
            }
            Event::UserEvent(UserEvent::KeyDialogDone(chosen)) => {
                file_dialog_open = false;
                if always_on_top {
                    let _ = apply_always_on_top(&window, true);
                }
                if let Some(path) = chosen {
                    let raw = path.to_string_lossy();
                    let sanitized = settings::sanitize_safe_path(&raw);
                    if !raw.trim().is_empty() && sanitized.is_empty() {
                        let _ = proxy.send_event(UserEvent::Toast(ToastNotice::error(
                            "archive_error",
                            "Unsupported network or invalid path".to_string(),
                        )));
                    } else {
                        key_file = sanitized.clone();
                        if let Some(c) = &sync_cancel { c.store(true, Ordering::Relaxed); }
                        next_sync = 0;
                        let _ = cmd_tx.send(WorkerCmd::SetKeyFile(sanitized));
                    }
                }
            }
            Event::UserEvent(UserEvent::Imported(result)) => {
                let cancelled = import_cancel.take().is_some_and(|c| c.load(Ordering::Relaxed));
                let reply = match result {
                    _ if cancelled => json!({"kind":"failure", "message":"apiCancelled"}),
                    Ok(batch) => {
                        pending_names = batch.names;
                        batch.report
                    }
                    Err(message) => json!({"kind":"failure", "message":message}),
                };
                let _ = webview.evaluate_script(&format!("window.applyTools?.({reply});"));
            }
            Event::UserEvent(UserEvent::Snapshot(snap)) => {
                if let Ok(json) = serde_json::to_string(snap.as_ref()) {
                    let js = format!("window.applySnapshot && window.applySnapshot({json});");
                    let _ = webview.evaluate_script(&js);
                }
            }
            Event::UserEvent(UserEvent::Analytics(gen, report)) => {
                if analytics_gen.load(Ordering::SeqCst) == gen {
                    if let Ok(json) = serde_json::to_string(report.as_ref()) {
                        let js = format!("window.applyAnalytics && window.applyAnalytics({json});");
                        let _ = webview.evaluate_script(&js);
                    }
                }
            }
            Event::UserEvent(UserEvent::MatchDetail(rec)) => {
                if let Ok(json) = serde_json::to_string(rec.as_ref()) {
                    let js = format!("window.applyMatchDetail && window.applyMatchDetail({json});");
                    let _ = webview.evaluate_script(&js);
                }
            }
            Event::UserEvent(UserEvent::Toast(notice)) => {
                if let Ok(json) = serde_json::to_string(&notice) {
                    let js = format!("window.applyToast && window.applyToast({json});");
                    let _ = webview.evaluate_script(&js);
                }
            }
            Event::UserEvent(UserEvent::Hotkey(action)) => {
                let name = action.as_str();
                let _ = cmd_tx.send(WorkerCmd::LogLine(format!("HOTKEY_TRIGGER action={name}")));
                let js = match action {
                    HotkeyAction::ResetMatch => {
                        format!("window.onHotkeyAction && window.onHotkeyAction({name:?});")
                    }
                    HotkeyAction::ToggleAlwaysOnTop => {
                        always_on_top = !always_on_top;
                        last_settings_rev = last_settings_rev.saturating_add(1);
                        let verified = if file_dialog_open && always_on_top {
                            false
                        } else {
                            apply_always_on_top(&window, always_on_top)
                        };
                        let _ = cmd_tx.send(WorkerCmd::LogLine(format!(
                            "HOTKEY_ALWAYS_ON_TOP val={always_on_top} verified_topmost={verified}"
                        )));
                        let _ = cmd_tx.send(WorkerCmd::SetAlwaysOnTop {
                            val: always_on_top,
                            rev: last_settings_rev,
                        });
                        format!(
                            "window.onHotkeyAction && window.onHotkeyAction({name:?}, {always_on_top}, {last_settings_rev});"
                        )
                    }
                    HotkeyAction::TogglePause => {
                        let _ = cmd_tx.send(WorkerCmd::ToggleActivePause);
                        format!("window.onHotkeyAction && window.onHotkeyAction({name:?});")
                    }
                    _ => format!("window.onHotkeyAction && window.onHotkeyAction({name:?});"),
                };
                let _ = webview.evaluate_script(&js);
            }
            Event::UserEvent(UserEvent::VideoDialogDone(maybe_path)) => {
                file_dialog_open = false;
                if always_on_top {
                    let verified = apply_always_on_top(&window, true);
                    let _ = cmd_tx.send(WorkerCmd::LogLine(format!(
                        "ALWAYS_ON_TOP_RESTORE verified_topmost={verified}"
                    )));
                }
                match maybe_path {
                    Some(path) => {
                        let _ = cmd_tx.send(WorkerCmd::PlayVideo(path));
                    }
                    None => {
                        let _ = cmd_tx.send(WorkerCmd::LogLine("PICK_VIDEO cancelled".to_string()));
                    }
                }
            }
            Event::UserEvent(UserEvent::ArchiveDirDialogDone(maybe_dir)) => {
                file_dialog_open = false;
                if always_on_top {
                    let _ = apply_always_on_top(&window, true);
                }
                if let Some(dir) = maybe_dir {
                    let raw = dir.to_string_lossy();
                    let sanitized = settings::sanitize_safe_path(&raw);
                    if !raw.trim().is_empty() && sanitized.is_empty() {
                        let _ = proxy.send_event(UserEvent::Toast(ToastNotice::error(
                            "archive_error",
                            "Unsupported network or invalid folder path".to_string(),
                        )));
                    } else {
                        let mut tmp = AppSettings::default();
                        tmp.archive_dir = sanitized.clone();
                        last_archive_dir = resolve_archive_dir(&base_dir, &tmp);
                        let _ = cmd_tx.send(WorkerCmd::SetArchiveDir(PathBuf::from(sanitized)));
                    }
                }
            }
            Event::UserEvent(UserEvent::IpcMessage(raw)) => {
                if let Ok(msg) = serde_json::from_str::<IpcCommand>(&raw) {
                    match msg.cmd.as_str() {
                        "ready" => {
                            ui_ready = true;
                            let _ = cmd_tx.send(WorkerCmd::ReloadNames);
                            let _ = cmd_tx.send(WorkerCmd::LogLine("UI_READY".to_string()));
                            let _ = cmd_tx.send(WorkerCmd::RequestSnapshot);
                            if sync_cancel.is_some() {
                                let _ = webview.evaluate_script(
                                    "window.applyTools?.({kind:'sync',busy:true});",
                                );
                            }
                        }
                        "js_error" => {
                            let raw_txt = msg.msg.unwrap_or_else(|| "unknown".into());
                            let txt = sanitize_ipc_log_text(&raw_txt, 512);
                            let _ = cmd_tx.send(WorkerCmd::LogLine(format!("UI_JS_ERROR: {txt}")));
                        }
                        "open_names" => {
                            if let Some((file, _)) = msg.list.and_then(|i| nicknames::FILES.get(i)) {
                                if !open_name_file(&base_dir, file) {
                                    let _ = proxy.send_event(UserEvent::Tools(json!({"kind":"listError"})));
                                }
                            }
                        }
                        "reload_names" => { let _ = cmd_tx.send(WorkerCmd::ReloadNames); }
                        "clear_key_file" => {
                            key_file.clear();
                            if let Some(c) = &sync_cancel { c.store(true, Ordering::Relaxed); }
                            next_sync = 0;
                            let _ = cmd_tx.send(WorkerCmd::SetKeyFile(String::new()));
                        }
                        "sync_names" => {
                            next_sync = 0;
                            let _ = proxy.send_event(UserEvent::SyncTick);
                        }
                        "fetch_names" if sync_cancel.is_some() => {
                            let _ = proxy.send_event(UserEvent::Tools(json!({"kind":"failure","message":"autoBusy"})));
                        }
                        "fetch_names" if import_cancel.is_none() => {
                            pending_names.clear();
                            let cancel = Arc::new(AtomicBool::new(false));
                            import_cancel = Some(cancel.clone());
                            let dir = base_dir.clone();
                            let archive = msg.compare.unwrap_or(false).then(|| last_archive_dir.clone());
                            let events = proxy.clone();
                            let nick = msg.player.unwrap_or_default();
                            let file = key_file.clone();
                            let key = msg.api_key.filter(|s| !s.is_empty());
                            let days = msg.period_days.unwrap_or(14);
                            thread::spawn(move || {
                                let result = nicknames::Lists::load(&dir).map_err(|_| "listError").and_then(|lists| {
                                    let key = match key { Some(value) => value, None => pubg::read_key_in_dir(&dir, &file)? };
                                    pubg::fetch(&nick, &key, days, &lists, archive.as_deref(), &cancel, |done, total| {
                                        let _ = events.send_event(UserEvent::Tools(json!({"kind":"progress","done":done,"total":total})));
                                    })
                                });
                                let _ = events.send_event(UserEvent::Imported(result));
                            });
                        }
                        "cancel_names" => {
                            if let Some(c) = &import_cancel {
                                c.store(true, Ordering::Relaxed);
                                pending_names.clear();
                            } else if !pending_names.is_empty() {
                                pending_names.clear();
                                let _ = webview.evaluate_script(
                                    "window.applyTools?.({kind:'failure',message:'apiCancelled'});",
                                );
                            }
                        }
                        "append_names" => {
                            if pending_names.is_empty() {
                                let _ = webview.evaluate_script(
                                    "window.applyTools?.({kind:'failure',message:'apiCancelled'});",
                                );
                            } else {
                                let _ = cmd_tx.send(WorkerCmd::AppendNames(std::mem::take(&mut pending_names)));
                            }
                        }
                        "clear_feed" => { let _ = cmd_tx.send(WorkerCmd::ClearFeed); }
                        "reset" => {
                            let _ = cmd_tx.send(WorkerCmd::LogLine("IPC_RX cmd=reset".into()));
                            let _ = cmd_tx.send(WorkerCmd::Reset);
                        }
                        "finish_lobby_match" => {
                            let _ = cmd_tx.send(WorkerCmd::LogLine(
                                "IPC_RX cmd=finish_lobby_match".into(),
                            ));
                            let _ = cmd_tx.send(WorkerCmd::FinishLobbyMatch);
                        }
                        "select_monitor" => {
                            if let Some(idx) = msg.monitor_index {
                                let rev = msg.settings_rev.unwrap_or(0);
                                last_settings_rev = last_settings_rev.max(rev);
                                let _ = cmd_tx.send(WorkerCmd::LogLine(format!(
                                    "IPC_RX cmd=select_monitor index={idx}"
                                )));
                                let _ = cmd_tx.send(WorkerCmd::SelectMonitor {
                                    index: idx,
                                    rev: last_settings_rev,
                                });
                            }
                        }
                        "accept_new_match" => {
                            let _ = cmd_tx
                                .send(WorkerCmd::LogLine("IPC_RX cmd=accept_new_match".into()));
                            if let Some(id) = msg.match_id {
                                let _ = cmd_tx.send(WorkerCmd::AcceptDetectedNewMatch(id));
                            }
                        }
                        "dismiss_new_match" => {
                            let _ = cmd_tx
                                .send(WorkerCmd::LogLine("IPC_RX cmd=dismiss_new_match".into()));
                            if let Some(id) = msg.match_id {
                                let _ = cmd_tx.send(WorkerCmd::DismissDetectedNewMatch(id));
                            }
                        }
                        "set_mode" => {
                            if let Some(m) = msg.mode {
                                let rev = msg.settings_rev.unwrap_or(0);
                                last_settings_rev = last_settings_rev.max(rev);
                                let safe_m = sanitize_ipc_log_text(&m, 32);
                                let _ = cmd_tx.send(WorkerCmd::LogLine(format!(
                                    "IPC_RX cmd=set_mode mode={safe_m}"
                                )));
                                let _ = cmd_tx.send(WorkerCmd::SetMode {
                                    mode: m,
                                    rev: last_settings_rev,
                                });
                            }
                        }
                        "set_team_size" => {
                            if let Some(sz) = msg.size {
                                let rev = msg.settings_rev.unwrap_or(0);
                                last_settings_rev = last_settings_rev.max(rev);
                                let _ = cmd_tx.send(WorkerCmd::LogLine(format!(
                                    "IPC_RX cmd=set_team_size size={sz}"
                                )));
                                let _ = cmd_tx.send(WorkerCmd::SetTeamSize {
                                    size: sz,
                                    rev: last_settings_rev,
                                });
                            }
                        }
                        "set_hotkey_recording" => {
                            if let Some(rec) = msg.recording {
                                hotkeys.set_suspended(rec);
                                if !rec {
                                    let _ = cmd_tx.send(WorkerCmd::RequestSnapshot);
                                }
                            }
                        }
                        "update_settings" => {
                            if let Some(mut s) = msg.settings {
                                s.sanitize();
                                if s.auto_sync_player != sync_player {
                                    if let Some(c) = &sync_cancel { c.store(true, Ordering::Relaxed); }
                                    sync_player = s.auto_sync_player.clone();
                                    next_sync = 0;
                                }
                                let stale_topmost = msg
                                    .settings_rev
                                    .is_some_and(|r| r <= last_settings_rev);
                                if stale_topmost {
                                    s.always_on_top = always_on_top;
                                } else {
                                    let rev = msg.settings_rev.unwrap_or(0);
                                    last_settings_rev = last_settings_rev.max(rev);
                                }
                                ui_lang_en = s.language == "en";
                                if s.always_on_top != always_on_top {
                                    always_on_top = s.always_on_top;
                                    if !file_dialog_open || !always_on_top {
                                        let verified = apply_always_on_top(&window, always_on_top);
                                        let _ = cmd_tx.send(WorkerCmd::LogLine(format!(
                                            "ALWAYS_ON_TOP_SET val={always_on_top} verified_topmost={verified}"
                                        )));
                                    }
                                }
                                hotkeys.update(bindings_from_settings(&s));
                                let _ = cmd_tx
                                    .send(WorkerCmd::LogLine("IPC_RX cmd=update_settings".into()));
                                let _ = cmd_tx.send(WorkerCmd::UpdateSettings {
                                    settings: Box::new(s),
                                    rev: last_settings_rev,
                                });
                            }
                        }
                        "reset_settings" => {
                            if let Some(c) = &sync_cancel {
                                c.store(true, Ordering::Relaxed);
                            } else {
                                let _ = proxy.send_event(UserEvent::Tools(json!({"kind":"sync"})));
                            }
                            key_file.clear();
                            sync_player.clear();
                            let def = AppSettings::default();
                            let rev = msg.settings_rev.unwrap_or(0);
                            last_settings_rev = last_settings_rev.max(rev);
                            ui_lang_en = def.language == "en";
                            always_on_top = false;
                            let _ = apply_always_on_top(&window, false);
                            last_archive_dir = resolve_archive_dir(&base_dir, &def);
                            hotkeys.update(bindings_from_settings(&def));
                            let _ = cmd_tx
                                .send(WorkerCmd::LogLine("IPC_RX cmd=reset_settings".into()));
                            let _ = cmd_tx.send(WorkerCmd::ResetSettings {
                                rev: last_settings_rev,
                            });
                        }
                        "pick_archive_dir" | "pick_key_file" => {
                            if file_dialog_open {
                                focus_thread_dialog(dialog_thread_id.load(Ordering::Relaxed));
                                return;
                            }
                            file_dialog_open = true;
                            if always_on_top {
                                let _ = apply_always_on_top(&window, false);
                            }
                            let done_proxy = dialog_proxy.clone();
                            let start_dir = last_archive_dir.clone();
                            let pick_key = msg.cmd == "pick_key_file";
                            let dlg_title = if pick_key {
                                if ui_lang_en { "Select PUBG API key file" } else { "Выберите файл с ключом PUBG API" }
                            } else if ui_lang_en {
                                "Select folder for match JSON archives"
                            } else {
                                "Папка хранения JSON-логов матчей"
                            };
                            let dlg_tid = Arc::clone(&dialog_thread_id);
                            thread::spawn(move || {
                                dlg_tid.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
                                let mut dlg = rfd::FileDialog::new().set_title(dlg_title);
                                if !pick_key && start_dir.is_dir() {
                                    dlg = dlg.set_directory(start_dir);
                                }
                                let event = if pick_key {
                                    UserEvent::KeyDialogDone(dlg.pick_file())
                                } else {
                                    UserEvent::ArchiveDirDialogDone(dlg.pick_folder())
                                };
                                dlg_tid.store(0, Ordering::Relaxed);
                                let _ = done_proxy.send_event(event);
                            });
                        }
                        "open_archive_dir" => {
                            let _ = cmd_tx.send(WorkerCmd::OpenArchiveDir);
                        }
                        "save_match_now" => {
                            let _ = cmd_tx.send(WorkerCmd::SaveMatchNow {
                                period_days: msg.period_days.unwrap_or(0),
                                team_size_filter: msg.team_size_filter.unwrap_or(0),
                            });
                        }
                        "load_analytics" => {
                            let _ = cmd_tx.send(WorkerCmd::LoadAnalytics {
                                period_days: msg.period_days.unwrap_or(0),
                                team_size_filter: msg.team_size_filter.unwrap_or(0),
                            });
                        }
                        "get_match_detail" => {
                            if let Some(target) = msg.archive_target {
                                let _ = cmd_tx.send(WorkerCmd::GetMatchDetail(target));
                            }
                        }
                        "set_match_outcome" => {
                            if let (Some(target), Some(outcome)) = (msg.archive_target, msg.outcome) {
                                let _ = cmd_tx.send(WorkerCmd::SetMatchOutcome {
                                    target,
                                    outcome,
                                    period_days: msg.period_days.unwrap_or(0),
                                    team_size_filter: msg.team_size_filter.unwrap_or(0),
                                });
                            }
                        }
                        "delete_match_record" => {
                            if let Some(target) = msg.archive_target {
                                let _ = cmd_tx.send(WorkerCmd::DeleteMatchRecord {
                                    target,
                                    period_days: msg.period_days.unwrap_or(0),
                                    team_size_filter: msg.team_size_filter.unwrap_or(0),
                                });
                            }
                        }
                        "open_url" => {
                            if let Some(url) = msg.url {
                                open_safe_external_url(&url);
                            }
                        }
                        "video_toggle_pause" => {
                            let _ = cmd_tx
                                .send(WorkerCmd::LogLine("IPC_RX cmd=video_toggle_pause".into()));
                            let _ = cmd_tx.send(WorkerCmd::VideoTogglePause);
                        }
                        "video_stop" => {
                            let _ = cmd_tx
                                .send(WorkerCmd::LogLine("IPC_RX cmd=video_stop".into()));
                            let _ = cmd_tx.send(WorkerCmd::VideoStop);
                        }
                        "video_seek" => {
                            let sec = msg.seek_sec.unwrap_or(0);
                            let _ = cmd_tx.send(WorkerCmd::LogLine(format!(
                                "IPC_RX cmd=video_seek sec={sec}"
                            )));
                            let _ = cmd_tx.send(WorkerCmd::VideoSeek(sec));
                        }
                        "video_set_speed" => {
                            let sp = msg.speed.unwrap_or(1.0);
                            let _ = cmd_tx.send(WorkerCmd::LogLine(format!(
                                "IPC_RX cmd=video_set_speed speed={sp}"
                            )));
                            let _ = cmd_tx.send(WorkerCmd::VideoSetSpeed(sp));
                        }
                        "monitor_toggle_pause" => {
                            let _ = cmd_tx.send(WorkerCmd::LogLine(
                                "IPC_RX cmd=monitor_toggle_pause".into(),
                            ));
                            let _ = cmd_tx.send(WorkerCmd::MonitorTogglePause);
                        }
                        "capture_roi_preview" => {
                            let _ = cmd_tx.send(WorkerCmd::LogLine(
                                "IPC_RX cmd=capture_roi_preview".into(),
                            ));
                            let _ = cmd_tx.send(WorkerCmd::CaptureRoiPreview);
                        }
                        "open_logs_dir" => {
                            let _ = cmd_tx
                                .send(WorkerCmd::LogLine("IPC_RX cmd=open_logs_dir".into()));
                            let _ = cmd_tx.send(WorkerCmd::OpenLogsDir);
                        }
                        "pick_video" => {
                            if file_dialog_open {
                                focus_thread_dialog(dialog_thread_id.load(Ordering::Relaxed));
                                return;
                            }
                            file_dialog_open = true;
                            let _ = cmd_tx.send(WorkerCmd::LogLine("IPC_RX cmd=pick_video".into()));
                            if always_on_top {
                                let _ = apply_always_on_top(&window, false);
                            }
                            let done_proxy = dialog_proxy.clone();
                            let start_dir = find_initial_video_dir(&base_dir);
                            let dlg_title = if ui_lang_en {
                                "Select PUBG test video (1920x1080)"
                            } else {
                                "Выбери тестовое видео PUBG (1920x1080)"
                            };
                            let dlg_tid = Arc::clone(&dialog_thread_id);
                            thread::spawn(move || {
                                dlg_tid.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
                                let mut dlg = rfd::FileDialog::new()
                                    .set_title(dlg_title)
                                    .add_filter("Video files", &["mp4", "mkv", "mov", "avi"])
                                    .add_filter("All files", &["*"]);
                                if let Some(dir) = start_dir {
                                    dlg = dlg.set_directory(dir);
                                }
                                let chosen = dlg.pick_file();
                                dlg_tid.store(0, Ordering::Relaxed);
                                let _ = done_proxy.send_event(UserEvent::VideoDialogDone(chosen));
                            });
                        }
                        _ => {}
                    }
                }
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if let Some(c) = &import_cancel { c.store(true, Ordering::Relaxed); }
                if let Some(c) = &sync_cancel { c.store(true, Ordering::Relaxed); }
                hotkeys.shutdown();
                window.set_visible(false);
                let _ = cmd_tx.send(WorkerCmd::Shutdown);
                // Wait for the worker thread to finish flushing session_state.json & archive JSON
                // before exiting the process (bounded to 5s so shutdown can never hang indefinitely).
                let (lock, cvar) = &*shutdown_done;
                let worker_finished = if let Ok(guard) = lock.lock() {
                    if *guard {
                        true
                    } else {
                        cvar.wait_timeout_while(guard, Duration::from_secs(5), |done| !*done)
                            .map(|(g, _)| *g)
                            .unwrap_or(false)
                    }
                } else {
                    false
                };
                if worker_finished {
                    if let Some(handle) = worker_handle.take() {
                        let _ = handle.join();
                    }
                }
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
}

fn find_initial_video_dir(base_dir: &Path) -> Option<PathBuf> {
    let direct = base_dir.join("video");
    if direct.is_dir() {
        return Some(direct);
    }
    if let Some(parent2) = base_dir.parent().and_then(|p| p.parent()) {
        let up_video = parent2.join("video");
        if up_video.is_dir() {
            return Some(up_video);
        }
    }
    None
}

/// Keeps the worker alive on fatal startup errors (e.g. missing assets or OCR language pack) so
/// WebView2 receives the diagnostic error snapshot once `UI_READY` fires instead of hanging on "Запуск...".
fn run_fatal_error_loop(
    snap: UiSnapshot,
    logs_dir: &Path,
    archive_dir: &Path,
    cmd_rx: Receiver<WorkerCmd>,
    proxy: EventLoopProxy<UserEvent>,
) {
    let _ = proxy.send_event(UserEvent::Snapshot(Box::new(snap.clone())));
    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            WorkerCmd::Shutdown => break,
            WorkerCmd::RequestSnapshot => {
                let _ = proxy.send_event(UserEvent::Snapshot(Box::new(snap.clone())));
            }
            WorkerCmd::OpenLogsDir => {
                let _ = open_safe_directory_in_explorer(logs_dir);
            }
            WorkerCmd::OpenArchiveDir => {
                let _ = open_safe_directory_in_explorer(archive_dir);
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct ArchiveBackups {
    records: Vec<MatchRecord>,
    loaded: bool,
    memory_only: bool,
}

impl ArchiveBackups {
    fn load(&mut self, base_dir: &std::path::Path) -> Result<(), String> {
        if !self.loaded {
            let waiting = load_archive_backups(base_dir)?;
            let during_outage = std::mem::take(&mut self.records);
            for record in waiting.into_iter().chain(during_outage) {
                self.insert(record);
            }
            self.loaded = true;
        }
        Ok(())
    }

    fn insert(&mut self, record: MatchRecord) {
        if let Some(existing) = self
            .records
            .iter_mut()
            .find(|saved| is_same_match_record(saved, &record))
        {
            *existing = if existing.updated_at_unix > record.updated_at_unix {
                merge_archive_records(&record, existing)
            } else {
                merge_archive_records(existing, &record)
            };
        } else {
            self.records.push(record);
        }
    }

    fn find(&self, match_id: &str) -> Option<&MatchRecord> {
        self.find_near(match_id, None)
    }

    fn find_near(&self, match_id: &str, near_unix: Option<u64>) -> Option<&MatchRecord> {
        let matching = || {
            self.records
                .iter()
                .filter(|record| {
                    !record.from_video && matches_resumable_base_id(&record.match_id, match_id)
                })
        };
        if let Some(near) = near_unix.filter(|&t| t > 0) {
            let near_date = unix_to_local_ymd(near);
            if let Some(in_window) = matching()
                .filter(|rec| {
                    records_same_match(&near_date, near, &rec.date, rec.started_at_unix, match_id)
                })
                .max_by(|a, b| {
                    a.updated_at_unix
                        .cmp(&b.updated_at_unix)
                        .then_with(|| a.started_at_unix.cmp(&b.started_at_unix))
                })
            {
                return Some(in_window);
            }
        }
        matching().max_by(|a, b| {
            a.date
                .cmp(&b.date)
                .then_with(|| a.updated_at_unix.cmp(&b.updated_at_unix))
                .then_with(|| a.started_at_unix.cmp(&b.started_at_unix))
        })
    }
}

fn load_resumable_match(
    archive_dir: &std::path::Path,
    backups: &ArchiveBackups,
    match_id: &str,
) -> Option<MatchRecord> {
    load_resumable_match_near(archive_dir, backups, match_id, None)
}

fn load_resumable_match_near(
    archive_dir: &std::path::Path,
    backups: &ArchiveBackups,
    match_id: &str,
    near_unix: Option<u64>,
) -> Option<MatchRecord> {
    let backed = backups.find_near(match_id, near_unix).cloned();
    let archived = find_archived_match_near(archive_dir, match_id, near_unix);
    match (archived, backed) {
        (Some(a), Some(b)) => {
            if a.match_id == b.match_id
                && records_same_match(
                    &a.date,
                    a.started_at_unix,
                    &b.date,
                    b.started_at_unix,
                    &a.match_id,
                )
            {
                Some(if a.updated_at_unix > b.updated_at_unix {
                    merge_archive_records(&b, &a)
                } else {
                    merge_archive_records(&a, &b)
                })
            } else if let Some(near) = near_unix.filter(|&t| t > 0) {
                let near_date = unix_to_local_ymd(near);
                let a_in =
                    records_same_match(&near_date, near, &a.date, a.started_at_unix, match_id);
                let b_in =
                    records_same_match(&near_date, near, &b.date, b.started_at_unix, match_id);
                if a_in && !b_in {
                    Some(a)
                } else if b_in && !a_in {
                    Some(b)
                } else if (a.date.as_str(), a.updated_at_unix) >= (b.date.as_str(), b.updated_at_unix)
                {
                    Some(a)
                } else {
                    Some(b)
                }
            } else if (a.date.as_str(), a.updated_at_unix) >= (b.date.as_str(), b.updated_at_unix) {
                Some(a)
            } else {
                Some(b)
            }
        }
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn restore_live_archive(
    tracker: &mut MatchTracker,
    archive_dir: &Path,
    backups: &ArchiveBackups,
    match_id: &str,
) -> bool {
    let started = tracker.started_at_unix.unwrap_or_else(now_unix_secs);
    let Some(mut rec) = load_resumable_match_near(archive_dir, backups, match_id, Some(started))
    else {
        return false;
    };
    let date = unix_to_local_ymd(started);
    if !records_same_match(&date, started, &rec.date, rec.started_at_unix, match_id) {
        // A reused ID on the same day uses a `_dHHMMSS` key so it stays separate from the earlier
        // game yet remains discoverable if this second game re-binds later.
        if date == rec.date {
            tracker.archive_key = Some(unique_same_day_archive_key(
                archive_dir,
                &date,
                match_id,
                started,
                &backups.records,
            ));
        }
        return false;
    }
    if rec.started_at_unix == 0 {
        rec.started_at_unix = started;
    }
    tracker.restore_from_record(&rec);
    true
}

fn flush_archive_backups(
    base_dir: &std::path::Path,
    archive_dir: &std::path::Path,
    backups: &mut ArchiveBackups,
    logger: &mut DebugLogger,
) {
    if let Err(e) = backups.load(base_dir) {
        logger.line(&format!("ARCHIVE_QUEUE_LOAD_ERR {e}"));
        return;
    }
    let fallback_dir = base_dir.join("pending_matches");
    if fallback_dir.is_dir() {
        for record in crate::match_store::load_all_matches(&fallback_dir) {
            let target = record.target();
            backups.insert(record);
            if let Err(e) = save_archive_backups(base_dir, &backups.records)
                .and_then(|_| target.delete(&fallback_dir, None))
            {
                logger.line(&format!("ARCHIVE_QUEUE_ERR {e}"));
                return;
            }
        }
    }
    if backups.records.is_empty() {
        backups.memory_only = false;
        return;
    }
    // Keep individual failures queued while retrying the other matches.
    let mut remaining = Vec::new();
    for backup in &backups.records {
        match save_existing_match_record(archive_dir, backup) {
            Ok(_) => logger.line(&format!("MATCH_ARCHIVED_RETRY id={}", backup.match_id)),
            Err(e) => {
                logger.line(&format!("ARCHIVE_RETRY_ERR id={} err={e}", backup.match_id));
                remaining.push(backup.clone());
            }
        }
    }
    if let Err(e) = save_archive_backups(base_dir, &remaining) {
        logger.line(&format!("ARCHIVE_QUEUE_ERR {e}"));
    } else {
        backups.records = remaining;
        backups.memory_only = false;
    }
}

fn queue_archive_backup(
    base_dir: &std::path::Path,
    backups: &mut ArchiveBackups,
    record: MatchRecord,
) -> Result<(), String> {
    backups.insert(record.clone());
    match backups
        .load(base_dir)
        .and_then(|_| save_archive_backups(base_dir, &backups.records))
    {
        Ok(()) => {
            backups.memory_only = false;
        }
        Err(queue_error) => {
            if let Err(e) = save_existing_match_record(&base_dir.join("pending_matches"), &record) {
                backups.memory_only = true;
                return Err(format!("{queue_error}; {e}"));
            }
        }
    }
    Ok(())
}

fn archive_superseded_pending_session(
    sess: &crate::match_store::SessionState,
    base_dir: &Path,
    archive_dir: &Path,
    unsaved_archive_backups: &mut ArchiveBackups,
    logger: &mut DebugLogger,
) -> Option<ToastNotice> {
    if sess.events.is_empty() {
        return None;
    }
    let fallback_key = format!("manual_{}", unix_to_local_hhmmss(sess.started_at_unix));
    let key = sess
        .archive_key
        .as_deref()
        .or(sess.match_id.as_deref())
        .unwrap_or(fallback_key.as_str());
    let archived = load_match_detail(archive_dir, &sess.date, key);
    let already_saved = archived.is_some_and(|rec| {
        if rec.from_video || rec.updated_at_unix < sess.updated_at_unix {
            return false;
        }
        let mut need = std::collections::BTreeMap::new();
        for event in &sess.events {
            *need.entry(crate::match_store::event_key(event)).or_insert(0usize) += 1;
        }
        let mut have = std::collections::BTreeMap::new();
        for other in &rec.events {
            *have.entry(crate::match_store::event_key(other)).or_insert(0usize) += 1;
        }
        need.into_iter()
            .all(|(k, cnt)| have.get(&k).copied().unwrap_or(0) >= cnt)
    });
    if already_saved {
        return None;
    }
    let mut previous = MatchTracker::new(sess.team_size);
    previous.restore_from_session(sess);
    let mut record = build_match_record(&previous, sess.updated_at_unix.saturating_mul(1000), None);
    let event_span_secs = match (record.events.first(), record.events.last()) {
        (Some(first), Some(last)) => last.at_ms.saturating_sub(first.at_ms) / 1000,
        _ => 0,
    };
    record.updated_at_unix = sess.updated_at_unix;
    record.duration_secs = sess
        .updated_at_unix
        .saturating_sub(sess.started_at_unix)
        .max(event_span_secs);
    if let Err(e) = queue_archive_backup(base_dir, unsaved_archive_backups, record) {
        logger.line(&format!("ARCHIVE_QUEUE_ERR {e}"));
        return Some(ToastNotice::error("archive_error", e));
    }
    None
}

fn is_session_fresh(sess: &crate::match_store::SessionState, now_unix: u64) -> bool {
    let ref_ts = sess.updated_at_unix.max(sess.started_at_unix);
    ref_ts > 0 && now_unix.saturating_sub(ref_ts) <= 6 * 3600
}

fn any_session_in_chain_fresh(sess: &crate::match_store::SessionState, now_unix: u64) -> bool {
    let mut cur = Some(sess);
    while let Some(node) = cur {
        if is_session_fresh(node, now_unix) {
            return true;
        }
        cur = node.unbound.as_deref();
    }
    false
}

fn flatten_session_chain(
    mut sess: crate::match_store::SessionState,
) -> Vec<crate::match_store::SessionState> {
    let mut out = Vec::new();
    loop {
        let next = sess.unbound.take().map(|b| *b);
        out.push(sess);
        match next {
            Some(n) => sess = n,
            None => break,
        }
    }
    out
}

fn archive_session_chain(
    sess: crate::match_store::SessionState,
    base_dir: &Path,
    archive_dir: &Path,
    settings: &AppSettings,
    unsaved_archive_backups: &mut ArchiveBackups,
    logger: &mut DebugLogger,
) -> Option<ToastNotice> {
    if !settings.archive_matches_enabled {
        return None;
    }
    let mut first_err: Option<ToastNotice> = None;
    for node in flatten_session_chain(sess) {
        if node.events.is_empty() {
            continue;
        }
        if let Some(toast) = archive_superseded_pending_session(
            &node,
            base_dir,
            archive_dir,
            unsaved_archive_backups,
            logger,
        ) {
            if first_err.is_none() {
                first_err = Some(toast);
            }
        }
    }
    first_err
}

fn sync_saved_archive_key(tracker: &mut MatchTracker, saved_path: &Path) {
    if tracker.use_absolute_ts || tracker.current_match_id.is_none() {
        return;
    }
    if let Some(stem) = saved_path.file_stem().and_then(|s| s.to_str()) {
        if !stem.is_empty() && tracker.effective_archive_id().as_deref() != Some(stem) {
            tracker.archive_key = Some(stem.to_string());
        }
    }
}

fn restore_startup_session(
    base_dir: &Path,
    archive_dir: &Path,
    settings: &AppSettings,
    tracker: &mut MatchTracker,
    unsaved_archive_backups: &mut ArchiveBackups,
    logger: &mut DebugLogger,
    now_unix: u64,
) -> (Option<crate::match_store::SessionState>, Option<ToastNotice>) {
    let Some(mut session) = load_session_state(base_dir) else {
        return (None, None);
    };

    // Unbound root session (events captured before Match ID was recognized).
    if session.match_id.is_none() {
        if session.events.is_empty() && session.unbound.is_none() {
            let _ = clear_session_state(base_dir);
            return (None, None);
        }
        if !session.events.is_empty() && is_session_fresh(&session, now_unix) {
            tracker.restore_from_session(&session);
            logger.line(&format!(
                "SESSION_RESTORED_UNBOUND events={}",
                tracker.events.len()
            ));
            return (None, None);
        }
        logger.line(&format!(
            "STALE_UNBOUND_SESSION_ARCHIVED date={} events={}",
            session.date,
            session.events.len()
        ));
        let err = archive_session_chain(
            session,
            base_dir,
            archive_dir,
            settings,
            unsaved_archive_backups,
            logger,
        );
        if err.is_none() {
            let _ = clear_session_state(base_dir);
        }
        return (None, err);
    }

    // A bound chain (A -> B -> C...) contains matches captured while waiting for manual confirmation.
    if session
        .unbound
        .as_ref()
        .is_some_and(|u| u.match_id.is_some())
    {
        if any_session_in_chain_fresh(&session, now_unix) {
            tracker.restore_from_session(&session);
            return (None, None);
        }
        let err = archive_session_chain(
            session,
            base_dir,
            archive_dir,
            settings,
            unsaved_archive_backups,
            logger,
        );
        if err.is_none() {
            let _ = clear_session_state(base_dir);
        }
        return (None, err);
    }

    // Bound pending root with optional unbound tail (events after restart before ID bound).
    let mut err = None;
    if let Some(unbound) = session.unbound.take() {
        if !unbound.events.is_empty() {
            if is_session_fresh(&unbound, now_unix) {
                tracker.restore_from_session(&unbound);
            } else {
                logger.line(&format!(
                    "STALE_UNBOUND_SESSION_ARCHIVED date={} events={}",
                    unbound.date,
                    unbound.events.len()
                ));
                err = archive_session_chain(
                    *unbound,
                    base_dir,
                    archive_dir,
                    settings,
                    unsaved_archive_backups,
                    logger,
                );
            }
        }
    }
    if session.events.is_empty() {
        if err.is_none() {
            let _ = clear_session_state(base_dir);
        }
        return (None, err);
    }
    logger.line(&format!(
        "SESSION_RECOVERY_READY match_id={:?} events={}",
        session.match_id,
        session.events.len()
    ));
    (Some(session), err)
}

fn finish_video_lobby_match(
    archive_dir: &Path,
    settings: &AppSettings,
    tracker: &mut MatchTracker,
    parser: &mut FrameParser,
    video_clock_ms: u64,
    logger: &mut DebugLogger,
) -> Result<Option<PathBuf>, String> {
    let saved = if settings.archive_matches_enabled && !tracker.events.is_empty() {
        let path = save_match_record(archive_dir, tracker, video_clock_ms)?;
        logger.line(&format!(
            "VIDEO_MATCH_ARCHIVED_LOBBY file={}",
            log_path_label(&path)
        ));
        Some(path)
    } else {
        None
    };
    tracker.reset();
    tracker.use_absolute_ts = true;
    parser.clear_cache();
    Ok(saved)
}

fn delete_archived_match_everywhere(
    base_dir: &Path,
    archive_dir: &Path,
    unsaved_archive_backups: &mut ArchiveBackups,
    pending_session: &mut Option<crate::match_store::SessionState>,
    live_tracker: &MatchTracker,
    target: &ArchiveTarget,
) -> Result<(), String> {
    if target.from_video {
        // Video reviews never own live recovery data, even with an identical watermark.
        return target.delete(archive_dir, None);
    }
    unsaved_archive_backups.load(base_dir)?;
    let pending_deleted = pending_session.as_ref().is_some_and(|s| {
        s.archive_key.as_deref().or(s.match_id.as_deref()) == Some(target.match_id.as_str())
            && records_same_match(
                &target.date, target.started_at_unix, &s.date, s.started_at_unix, &target.match_id,
            )
    });
    let active_deleted = live_tracker_matches_deleted(live_tracker, target);
    let remaining: Vec<_> = unsaved_archive_backups.records.iter()
        .filter(|rec| !target.matches(rec)).cloned().collect();
    let queue_changed = remaining.len() != unsaved_archive_backups.records.len();

    // Validate the selection first. Keep the complete archive on disk until
    // neither the retry queue nor crash recovery can recreate this match.
    target.delete_with_cleanup(archive_dir, Some(&base_dir.join("pending_matches")), || {
        if queue_changed {
            save_archive_backups(base_dir, &remaining)?;
        }
        if pending_deleted || active_deleted {
            let survivor = if active_deleted { live_tracker.proposed_match.as_deref() }
                else { Some(live_tracker) };
            let pending = pending_session.as_ref().filter(|_| !pending_deleted);
            if let Some(next) = survivor.filter(|s| !s.events.is_empty() || s.proposed_match.is_some()) {
                save_recovery_state(base_dir, next, pending)?;
            } else if let Some(pending) = pending {
                crate::match_store::atomic_write_json(&base_dir.join("session_state.json"), pending)?;
            } else {
                clear_session_state(base_dir)?;
            }
        }
        Ok(())
    })?;
    if queue_changed {
        unsaved_archive_backups.records = remaining;
        unsaved_archive_backups.memory_only = false;
    }
    if pending_deleted {
        *pending_session = None;
    }
    Ok(())
}

fn live_tracker_matches_deleted(tracker: &MatchTracker, target: &ArchiveTarget) -> bool {
    if target.from_video || tracker.use_absolute_ts || tracker.events.is_empty() {
        return false;
    }
    let Some(started) = tracker.started_at_unix else {
        return false;
    };
    let current_id = tracker
        .effective_archive_id()
        .unwrap_or_else(|| format!("manual_{}", unix_to_local_hhmmss(started)));
    let same_key = current_id == target.match_id
        || (tracker.archive_key.is_none()
            && matches_resumable_base_id(&target.match_id, &current_id)
            && target.started_at_unix == started);
    same_key && records_same_match(
        &unix_to_local_ymd(started), started, &target.date, target.started_at_unix, &current_id,
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_match_watermark(
    tracker: &mut MatchTracker,
    parser: &mut FrameParser,
    settings: &AppSettings,
    base_dir: &Path,
    archive_dir: &Path,
    pending_session: &mut Option<crate::match_store::SessionState>,
    unsaved_archive_backups: &mut ArchiveBackups,
    is_live_mode: bool,
    logical_now_ms: u64,
    wm: crate::parser::MatchWatermark,
    logger: &mut DebugLogger,
) -> (bool, Option<ToastNotice>) {
    let hud_before = tracker.hud_alive;
    let player_changed = if tracker.current_match_id.is_none()
        || tracker.current_match_id.as_deref() == Some(&wm.match_id)
    {
        wm.player_nick.as_deref().is_some_and(|n| tracker.set_detected_my_nick(n))
    } else if tracker.capture_match().current_match_id.as_ref() == Some(&wm.match_id) {
        let candidate = tracker.capture_match_mut();
        let alive_changed = candidate.confirm_current_alive();
        wm.player_nick.as_deref().is_some_and(|n| candidate.set_detected_my_nick(n)) || alive_changed
    } else {
        false
    };

    let proposed_before = tracker.proposed_id().map(str::to_owned);
    let was_provisional = tracker.capture_match().provisional;
    match tracker.observe_match_id(&wm.match_id) {
        MatchIdTransition::None => {
            let buffered = is_live_mode && tracker.buffer_pending_live_match(wm.player_nick);
            let changed = buffered || was_provisional != tracker.capture_match().provisional
                || proposed_before.as_deref() != tracker.proposed_id();
            if changed {
                parser.clear_cache();
            }
            (player_changed || hud_before != tracker.hud_alive || changed, None)
        }
        MatchIdTransition::Bound(id) => {
            let mut toast = None;
            if is_live_mode && tracker.reset_from.take().as_deref() == Some(id.as_str()) {
                let started = tracker.started_at_unix.unwrap_or_else(now_unix_secs);
                let date = unix_to_local_ymd(started);
                let post_reset_key = unique_post_reset_archive_key(
                    archive_dir, &date, &id, started, &unsaved_archive_backups.records,
                );
                tracker.current_match_id = Some(id.clone());
                tracker.archive_key = Some(post_reset_key.clone());
                tracker.started_at_unix = Some(started);
                tracker.match_status = if tracker.events.is_empty() {
                    "new".to_string()
                } else {
                    "active".to_string()
                };
                logger.line(&format!(
                    "MATCH_BOUND_FRESH id={id} archive_key={post_reset_key} (post-manual-reset)"
                ));
                if is_live_mode
                    && settings.archive_matches_enabled
                    && !tracker.events.is_empty()
                    && temp_manual_archive_paths(archive_dir, tracker)
                        .iter()
                        .any(|p| p.is_file())
                {
                    match save_match_record(archive_dir, tracker, logical_now_ms) {
                        Ok(saved) => sync_saved_archive_key(tracker, &saved),
                        Err(e) => {
                            logger.line(&format!("ARCHIVE_MIGRATE_ERR id={post_reset_key} err={e}"));
                            toast = Some(ToastNotice::error("archive_error", e));
                        }
                    }
                }
                return (true, toast);
            }
            tracker.archive_key = None;
            if is_live_mode {
                if let Err(e) = unsaved_archive_backups.load(base_dir) {
                    logger.line(&format!("ARCHIVE_QUEUE_LOAD_ERR {e}"));
                }
                if let Some(sess) = pending_session.as_ref() {
                    let started = tracker.started_at_unix.unwrap_or_else(now_unix_secs);
                    if sess.match_id.as_deref() == Some(id.as_str())
                        && !sess.events.is_empty()
                        && records_same_match(
                            &unix_to_local_ymd(started), started, &sess.date, sess.started_at_unix, &id,
                        )
                    {
                        tracker.restore_from_session(sess);
                        let resume_key = sess.archive_key.as_deref().unwrap_or(&id);
                        let candidate = if settings.archive_matches_enabled {
                            load_resumable_match(archive_dir, unsaved_archive_backups, resume_key)
                        } else {
                            unsaved_archive_backups.find(resume_key).cloned()
                        };
                        if let Some(record) = candidate.filter(|r| {
                            records_same_match(
                                &sess.date,
                                sess.started_at_unix,
                                &r.date,
                                r.started_at_unix,
                                resume_key,
                            )
                        }) {
                            let prev_start = tracker.started_at_unix;
                            tracker.restore_from_record(&record);
                            if let (Some(a), Some(b)) =
                                (prev_start.filter(|&s| s > 0), tracker.started_at_unix)
                            {
                                if b == 0 || a < b {
                                    tracker.started_at_unix = Some(a);
                                }
                            }
                        }
                        *pending_session = None;
                        logger.line(&format!(
                            "MATCH_RESUMED_SESSION id={id} events={}",
                            tracker.events.len()
                        ));
                        if settings.archive_matches_enabled
                            && temp_manual_archive_paths(archive_dir, tracker)
                                .iter()
                                .any(|p| p.is_file())
                        {
                            match save_match_record(archive_dir, tracker, logical_now_ms) {
                                Ok(saved) => sync_saved_archive_key(tracker, &saved),
                                Err(e) => {
                                    logger.line(&format!("ARCHIVE_MIGRATE_ERR id={id} err={e}"));
                                    toast = Some(ToastNotice::error("archive_error", e));
                                }
                            }
                        }
                        return (true, toast);
                    }
                    if settings.archive_matches_enabled {
                        if let Some(t) = archive_superseded_pending_session(
                            sess,
                            base_dir,
                            archive_dir,
                            unsaved_archive_backups,
                            logger,
                        ) {
                            toast = Some(t);
                        }
                    }
                }
                if settings.archive_matches_enabled
                    && restore_live_archive(tracker, archive_dir, unsaved_archive_backups, &id)
                {
                    *pending_session = None;
                    logger.line(&format!(
                        "MATCH_RESUMED_ARCHIVE id={id} events={}",
                        tracker.events.len()
                    ));
                    if temp_manual_archive_paths(archive_dir, tracker)
                        .iter()
                        .any(|p| p.is_file())
                    {
                        match save_match_record(archive_dir, tracker, logical_now_ms) {
                            Ok(saved) => sync_saved_archive_key(tracker, &saved),
                            Err(e) => {
                                logger.line(&format!("ARCHIVE_MIGRATE_ERR id={id} err={e}"));
                                toast = Some(ToastNotice::error("archive_error", e));
                            }
                        }
                    }
                    return (true, toast);
                }
            }
            if is_live_mode {
                *pending_session = None;
            }
            tracker.current_match_id = Some(id.clone());
            tracker.match_status = if tracker.events.is_empty() {
                "new".to_string()
            } else {
                "active".to_string()
            };
            if tracker.started_at_unix.is_none() {
                tracker.started_at_unix = Some(now_unix_secs());
            }
            logger.line(&format!(
                "MATCH_BOUND id={id} ver={} nick={:?}",
                wm.game_version, wm.player_nick
            ));
            // Migrate only the pre-bind file owned by the active capture.
            if settings.archive_matches_enabled
                && !tracker.events.is_empty()
                && if is_live_mode {
                    !temp_manual_archive_paths(archive_dir, tracker).is_empty()
                } else {
                    tracker.video_archive_path.is_some()
                }
            {
                match save_match_record(archive_dir, tracker, logical_now_ms) {
                    Ok(saved) => {
                        sync_saved_archive_key(tracker, &saved);
                        logger.line(&format!(
                            "MATCH_MIGRATED_FROM_MANUAL id={id} file={}",
                            log_path_label(&saved)
                        ));
                    }
                    Err(e) => {
                        logger.line(&format!("ARCHIVE_MIGRATE_ERR id={id} err={e}"));
                        toast = Some(ToastNotice::error("archive_error", e));
                    }
                }
            }
            (true, toast)
        }
        MatchIdTransition::NewMatch { prev, next } => {
            if settings.match_id_reset_mode != "auto" {
                if tracker.dismissed_new_match_id.as_deref() == Some(next.as_str()) {
                    return (tracker.confirm_current_alive() || player_changed, None);
                }
                let mut active = tracker;
                loop {
                    if active.current_match_id.as_ref() == Some(&next) {
                        if active.proposed_match.as_ref().is_some_and(|p| p.proposed_match.is_none()) {
                            active.keep_current_match();
                            parser.clear_cache();
                            return (true, None);
                        }
                        return (player_changed || was_provisional, None);
                    }
                    match active.proposed_match {
                        Some(ref mut later) => active = later,
                        None => break,
                    }
                }
                let mut candidate = active.new_match(next.clone(), wm.player_nick);
                candidate.use_absolute_ts = !is_live_mode;
                active.proposed_match = Some(Box::new(candidate));
                active.dismissed_new_match_id = None;
                parser.clear_cache();
                logger.line(&format!("MATCH_NEW_ID_DETECTED prev={prev} next={next} (manual reset mode)"));
                return (true, None);
            }

            // Switching to auto with outstanding prompts accepts them in order.
            let mut prev_id = prev;
            let mut switch_toast = None;
            while let Some(proposed_id) = tracker.proposed_id().map(str::to_owned) {
                if proposed_id == next {
                    break;
                }
                let (switched, toast) = apply_switch_to_new_match(
                    tracker, parser, settings, base_dir, archive_dir, pending_session,
                    unsaved_archive_backups, is_live_mode,
                    logical_now_ms, &prev_id, &proposed_id, None, logger,
                );
                if !switched {
                    return (true, toast);
                }
                switch_toast = toast.or(switch_toast);
                prev_id = proposed_id;
            }
            let (switched, t2) = apply_switch_to_new_match(
                tracker,
                parser,
                settings,
                base_dir,
                archive_dir,
                pending_session,
                unsaved_archive_backups,
                is_live_mode,
                logical_now_ms,
                &prev_id,
                &next,
                wm.player_nick,
                logger,
            );
            (switched || tracker.proposed_match.is_some(), t2.or(switch_toast))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_switch_to_new_match(
    tracker: &mut MatchTracker,
    parser: &mut FrameParser,
    settings: &AppSettings,
    base_dir: &Path,
    archive_dir: &Path,
    pending_session: &mut Option<crate::match_store::SessionState>,
    unsaved_archive_backups: &mut ArchiveBackups,
    is_live_mode: bool,
    logical_now_ms: u64,
    prev: &str,
    next: &str,
    nick: Option<String>,
    logger: &mut DebugLogger,
) -> (bool, Option<ToastNotice>) {
    let mut toast = None;
    if is_live_mode {
        flush_archive_backups(base_dir, archive_dir, unsaved_archive_backups, logger);
        if settings.archive_matches_enabled && !tracker.events.is_empty() {
            match save_match_record(archive_dir, tracker, logical_now_ms) {
                Ok(saved) => {
                    logger.line(&format!(
                        "MATCH_ARCHIVED prev={prev} file={}",
                        log_path_label(&saved)
                    ));
                }
                Err(e) => {
                    let record = build_match_record(tracker, logical_now_ms, None);
                    if let Err(backup_error) =
                        queue_archive_backup(base_dir, unsaved_archive_backups, record)
                    {
                        logger.line(&format!(
                            "ARCHIVE_QUEUE_ERR prev={prev} err={backup_error}"
                        ));
                        toast = Some(ToastNotice::error("archive_error", backup_error));
                    }
                    logger.line(&format!("ARCHIVE_SAVE_ERR prev={prev} err={e}"));
                    if toast.is_none() {
                        toast = Some(ToastNotice::error("archive_error", e));
                    }
                }
            }
        }
    } else if settings.archive_matches_enabled && !tracker.events.is_empty() {
        if let Err(e) = save_match_record(archive_dir, tracker, logical_now_ms) {
            // Keep the old review available to retry. New frames belong to the candidate.
            if tracker.proposed_match.is_none() {
                tracker.proposed_match = Some(Box::new(tracker.new_match(next.to_string(), nick)));
                parser.clear_cache();
            }
            logger.line(&format!("VIDEO_ARCHIVE_SAVE_ERR prev={prev} err={e}"));
            return (false, Some(ToastNotice::error("archive_error", e)));
        }
    }
    parser.clear_cache();
    if let Some(candidate) = tracker.proposed_match.take() {
        *tracker = *candidate;
        tracker.provisional = false;
    } else {
        *tracker = tracker.new_match(next.to_string(), nick);
    }
    tracker.use_absolute_ts = !is_live_mode;

    let resumed = is_live_mode && settings.archive_matches_enabled
        && restore_live_archive(tracker, archive_dir, unsaved_archive_backups, next);
    if is_live_mode && pending_session.is_none() && !unsaved_archive_backups.memory_only {
        let _ = save_session_state(base_dir, tracker);
    }
    if resumed {
        logger.line(&format!(
            "MATCH_SWITCHED_EXISTING prev={prev} next={next} events={}",
            tracker.events.len()
        ));
    } else {
        logger.line(&format!("MATCH_SWITCHED_NEW prev={prev} next={next}"));
    }
    (true, toast)
}

#[allow(clippy::too_many_arguments)]
fn process_live_capture_step(
    capturer: &mut ScreenCapturer,
    parser: &mut FrameParser,
    tracker: &mut MatchTracker,
    icons: &IconBank,
    ocr: &WinOcr,
    settings: &AppSettings,
    base_dir: &Path,
    archive_dir: &Path,
    pending_session: &mut Option<crate::match_store::SessionState>,
    unsaved_archive_backups: &mut ArchiveBackups,
    last_live_hud_scan: &mut Option<Instant>,
    last_alive_scan: &mut Option<Instant>,
    last_match_id_scan: &mut Option<Instant>,
    frames_since_stats: &mut u64,
    parse_us_since_stats: &mut u64,
    now_ms: u64,
    logger: &mut DebugLogger,
) -> (bool, Option<ToastNotice>) {
    let mut changed = false;
    let mut toast = None;
    let hud_interval = if tracker.capture_match().squad_needs_retry() {
        Duration::from_secs(3)
    } else {
        Duration::from_secs(45)
    };
    let want_hud = elapsed_at_least(*last_live_hud_scan, hud_interval);
    let in_lobby_any = tracker.capture_match().in_lobby();
    let mid_interval = if tracker.current_match_id.is_none() || in_lobby_any {
        Duration::from_secs(2)
    } else {
        Duration::from_secs(5)
    };
    let want_mid = elapsed_at_least(*last_match_id_scan, mid_interval);

    match capturer.capture_roi(want_hud, want_mid) {
        Ok(batch) => {
            if let Some(n) = batch.note {
                logger.line(&format!("CAPTURE_NOTE {n}"));
            }
            if let Some(mid_frame) = batch.match_id {
                *last_match_id_scan = Some(Instant::now());
                if let Some(wm) = parse_bottom_right_match_id(&mid_frame, ocr) {
                    let (wm_changed, wm_toast) = handle_match_watermark(
                        tracker,
                        parser,
                        settings,
                        base_dir,
                        archive_dir,
                        pending_session,
                        unsaved_archive_backups,
                        true,
                        now_ms,
                        wm,
                        logger,
                    );
                    if wm_changed {
                        changed = true;
                    }
                    if wm_toast.is_some() {
                        toast = wm_toast;
                    }
                } else {
                    let buffered = tracker.capture_match().provisional;
                    tracker.observe_match_id("");
                    if buffered && !tracker.capture_match().provisional {
                        parser.clear_cache();
                        changed = true;
                    }
                }
            }
            let root = tracker;
            let tracker = root.capture_match_mut();
            if let Some(hud) = batch.squad_hud {
                *last_live_hud_scan = Some(Instant::now());
                let slots = parse_bottom_left_squad_hud(&hud, ocr);
                if tracker.merge_detected_squad_slots(&slots) {
                    logger.line(&format!(
                        "SQUAD_HUD_DETECTED names={:?}",
                        tracker.detected_squad_names()
                    ));
                    changed = true;
                }
            }
            if let Some(full_frame) = batch.killfeed {
                let need_alive = elapsed_at_least(*last_alive_scan, Duration::from_millis(1200));
                let (alive_bar, frame) = full_frame.split_alive_and_killfeed_opt(need_alive);
                if need_alive {
                    *last_alive_scan = Some(Instant::now());
                    if let Some(ab) = alive_bar.as_ref() {
                        let alive = parse_alive_counter(ab, ocr);
                        let was_lobby = tracker.in_lobby();
                        let toolbar = alive.is_none() && crate::parser::lobby_toolbar_visible(&full_frame);
                        if tracker.observe_lobby(toolbar) {
                            if tracker.has_match_data() && toast.is_none() {
                                toast = Some(ToastNotice::warn("lobby_observed"));
                            }
                            parser.clear_cache();
                        }
                        if tracker.in_lobby() != was_lobby {
                            logger.line(&format!("LOBBY_VISIBLE={}", tracker.in_lobby()));
                            changed = true;
                        }
                        let before = tracker.observed_alive();
                        if tracker.observe_hud(alive, alive.and_then(|_| parse_killed_counter(ab, ocr)), now_ms) {
                            if toast.is_none()
                                && tracker.current_match_id.is_some()
                                && before.zip(tracker.observed_alive()).is_some_and(|(a, b)| b >= a.saturating_add(5))
                            {
                                toast = Some(ToastNotice::warn("alive_jump"));
                            }
                            logger.line(&format!("HUD_ALIVE={:?} KILLED={:?}", tracker.observed_alive(), tracker.hud_killed));
                            changed = true;
                        }
                    }
                }
                if tracker.in_lobby() {
                    return (changed, toast);
                }
                // ALIVE may confirm a jump just after the first ID scan.
                if root.buffer_pending_live_match(None) {
                    parser.clear_cache();
                    changed = true;
                }
                let tracker = root.capture_match_mut();
                let pt0 = Instant::now();
                let rows = parser.parse_frame(&frame, icons, ocr, Some(logger), now_ms);
                if check_ppocr_runtime_error(ocr, parser, logger) {
                    changed = true;
                }
                *parse_us_since_stats += pt0.elapsed().as_micros() as u64;
                *frames_since_stats += 1;
                if tracker.ingest_capture(&rows, &parser.knock_badges, now_ms) {
                    changed = true;
                }
            }
        }
        Err(e) => logger.line_dedup(&format!("CAPTURE_ERR {e}"), Duration::from_secs(30)),
    }
    (changed, toast)
}

fn flush_worker_state_on_shutdown(
    settings: &AppSettings,
    base_dir: &Path,
    archive_dir: &Path,
    tracker: &mut MatchTracker,
    pending_session: Option<&crate::match_store::SessionState>,
    unsaved_archive_backups: &mut ArchiveBackups,
    logger: &mut DebugLogger,
) {
    flush_archive_backups(base_dir, archive_dir, unsaved_archive_backups, logger);
    if !tracker.events.is_empty() || tracker.proposed_match.is_some() {
        if !unsaved_archive_backups.memory_only {
            if let Err(e) = save_recovery_state(base_dir, tracker, pending_session) {
                logger.line(&format!("SHUTDOWN_SESSION_ERR {e}"));
            }
        }
        if pending_session.is_none() && settings.archive_matches_enabled && !tracker.events.is_empty() {
            match save_match_record(archive_dir, tracker, now_unix_ms()) {
                Ok(saved) => {
                    logger.line(&format!("SHUTDOWN_ARCHIVED file={}", log_path_label(&saved)));
                }
                Err(e) => {
                    logger.line(&format!("SHUTDOWN_ARCHIVE_ERR {e}"));
                    let record = build_match_record(tracker, now_unix_ms(), None);
                    if let Err(error) = queue_archive_backup(base_dir, unsaved_archive_backups, record) {
                        logger.line(&format!("ARCHIVE_QUEUE_ERR {error}"));
                    }
                }
            }
        }
    }
    logger.line("APP_SHUTDOWN");
}

fn filter_queued_commands_for_shutdown(queued_cmds: &mut Vec<WorkerCmd>) -> bool {
    if let Some(shut_pos) = queued_cmds
        .iter()
        .position(|c| matches!(c, WorkerCmd::Shutdown))
    {
        queued_cmds.truncate(shut_pos + 1);
        queued_cmds.retain(|c| {
            matches!(
                c,
                WorkerCmd::Shutdown
                    | WorkerCmd::AppendNames(_)
                    | WorkerCmd::LogLine(_)
                    | WorkerCmd::UpdateSettings { .. }
                    | WorkerCmd::ResetSettings { .. }
                    | WorkerCmd::SetMode { .. }
                    | WorkerCmd::SelectMonitor { .. }
                    | WorkerCmd::AcceptDetectedNewMatch(_)
                    | WorkerCmd::DismissDetectedNewMatch(_)
                    | WorkerCmd::SetTeamSize { .. }
                    | WorkerCmd::SetAlwaysOnTop { .. }
                    | WorkerCmd::SetArchiveDir(_)
                    | WorkerCmd::SetKeyFile(_)
                    | WorkerCmd::Reset
                    | WorkerCmd::FinishLobbyMatch
                    | WorkerCmd::SaveMatchNow { .. }
                    | WorkerCmd::SetMatchOutcome { .. }
                    | WorkerCmd::DeleteMatchRecord { .. }
            )
        });
        return true;
    }
    false
}

fn configure_feed_ocr(ocr: &WinOcr, parser: &mut FrameParser, enabled: bool, logger: &mut DebugLogger) {
    if let Err(e) = ocr.set_ppocr(enabled) {
        logger.line(&format!("PP_OCR_INIT_ERR {e}"));
    }
    // Drop cached votes from the previous engine without resetting match history.
    parser.clear_cache();
    logger.line(if ocr.ppocr_active() { "FEED_OCR ppocr_v5_en" } else { "FEED_OCR winrt" });
}

fn check_ppocr_runtime_error(ocr: &WinOcr, parser: &mut FrameParser, logger: &mut DebugLogger) -> bool {
    if let Some(err) = ocr.take_ppocr_error() {
        logger.line(&format!("PP_OCR_RUNTIME_ERR {err}"));
        parser.clear_cache();
        logger.line("FEED_OCR winrt (fallback)");
        true
    } else {
        false
    }
}

fn worker_loop(
    assets_dir: PathBuf,
    mut settings: AppSettings,
    preview_png: Arc<Mutex<Option<Vec<u8>>>>,
    hotkeys: Arc<HotkeyManager>,
    analytics_gen: Arc<AtomicU64>,
    cmd_rx: Receiver<WorkerCmd>,
    proxy: EventLoopProxy<UserEvent>,
    shutdown_done: Arc<(Mutex<bool>, Condvar)>,
) {
    let _signal_on_drop = SignalOnDrop(shutdown_done);
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = RoInitialize(RO_INIT_MULTITHREADED);
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }

    let base_dir = resolve_app_base_dir(&assets_dir);
    let mut archive_dir = resolve_archive_dir(&base_dir, &settings);
    let mut logger = DebugLogger::new(
        &base_dir,
        settings.debug_log_enabled,
        settings.debug_save_frames,
    );
    logger.line(&format!(
        "APP_START version={}",
        env!("CARGO_PKG_VERSION")
    ));

    let has_ffmpeg = ffmpeg_available();

    let icons = match IconBank::load(&assets_dir) {
        Ok(b) => {
            logger.line(&format!("ICONS_LOADED count={}", b.weapon_count()));
            b
        }
        Err(e) => {
            logger.line(&format!("FATAL_ICONS: {e}"));
            let status_label = if settings.language == "en" {
                format!("Assets error: {e}")
            } else {
                format!("Ошибка ассетов: {e}")
            };
            let snap = UiSnapshot {
                team_colors: Default::default(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                mode: settings.mode.clone(),
                status_kind: "error".into(),
                status_label,
                team_size: settings.team_size,
                my_team_id: None,
                my_nick: settings.manual_nicknames().first().cloned(),
                match_id: None,
                detected_new_match_id: None,
                match_status: "none".into(),
                hud_alive: None,
                hud_killed: None,
                enemy_evidence: None,
                own_roster: settings.manual_nicknames(),
                monitor_paused: false,
                video: None,
                ocr_calls: 0,
                ocr_skipped: 0,
                backend_summary: "—".into(),
                ppocr_active: false,
                archive_dir_resolved: archive_dir.to_string_lossy().to_string(),
                hotkey_status: HotkeyStatus::default(),
                ffmpeg_available: has_ffmpeg,
                icons_count: 0,
                roi_preview_seq: 0,
                roi_preview_lobby: false,
                monitors: enumerate_monitors(),
                active_monitor_index: 0,
                settings_rev: 0,
                settings,
                events: Vec::new(),
                teams: Vec::new(),
                feed_event_ids: None,
                personal_event_ids: Vec::new(),
                feed_teams: None,
            };
            run_fatal_error_loop(snap, logger.logs_dir(), &archive_dir, cmd_rx, proxy);
            return;
        }
    };

    let ocr = match WinOcr::new() {
        Ok(o) => {
            logger.line("WINRT_OCR_INIT ok");
            o
        }
        Err(e) => {
            logger.line(&format!("FATAL_OCR: {e}"));
            let status_label = if settings.language == "en" {
                format!("WinRT OCR error: {e}")
            } else {
                format!("Ошибка WinRT OCR: {e}")
            };
            let snap = UiSnapshot {
                team_colors: Default::default(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                mode: settings.mode.clone(),
                status_kind: "error".into(),
                status_label,
                team_size: settings.team_size,
                my_team_id: None,
                my_nick: settings.manual_nicknames().first().cloned(),
                match_id: None,
                detected_new_match_id: None,
                match_status: "none".into(),
                hud_alive: None,
                hud_killed: None,
                enemy_evidence: None,
                own_roster: settings.manual_nicknames(),
                monitor_paused: false,
                video: None,
                ocr_calls: 0,
                ocr_skipped: 0,
                backend_summary: "—".into(),
                ppocr_active: false,
                archive_dir_resolved: archive_dir.to_string_lossy().to_string(),
                hotkey_status: HotkeyStatus::default(),
                ffmpeg_available: has_ffmpeg,
                icons_count: icons.weapon_count(),
                roi_preview_seq: 0,
                roi_preview_lobby: false,
                monitors: enumerate_monitors(),
                active_monitor_index: 0,
                settings_rev: 0,
                settings,
                events: Vec::new(),
                teams: Vec::new(),
                feed_event_ids: None,
                personal_event_ids: Vec::new(),
                feed_teams: None,
            };
            run_fatal_error_loop(snap, logger.logs_dir(), &archive_dir, cmd_rx, proxy);
            return;
        }
    };

    let mut mode = settings.mode.clone(); // "pubg" | "monitor" | "video"
    let mut capturer = ScreenCapturer::new(
        settings.monitor_index,
        settings.effective_letterbox(&mode),
    );
    logger.line(&format!(
        "CAPTURE_BACKEND {}",
        capturer.backend_summary(false)
    ));

    let mut parser = FrameParser::new();
    configure_feed_ocr(&ocr, &mut parser, settings.ppocr_enabled, &mut logger);
    let mut tracker = MatchTracker::new(settings.team_size);
    tracker.set_knock_timeout_secs(settings.knock_timeout_secs);
    tracker.set_manual_nicknames(&settings.manual_nicknames());

    // Load crash-recovery session state (preserving fresh unbound events while archiving stale ones separately!)
    let mut unsaved_archive_backups = ArchiveBackups::default();
    let (mut pending_session, mut startup_toast) = restore_startup_session(
        &base_dir,
        &archive_dir,
        &settings,
        &mut tracker,
        &mut unsaved_archive_backups,
        &mut logger,
        now_unix_secs(),
    );
    let mut preserve_stale_session_file = startup_toast.is_some();
    flush_archive_backups(&base_dir, &archive_dir, &mut unsaved_archive_backups, &mut logger);
    if preserve_stale_session_file
        && !unsaved_archive_backups.memory_only
        && unsaved_archive_backups.records.is_empty()
    {
        if pending_session.is_none()
            && tracker.events.is_empty()
            && tracker.proposed_match.is_none()
        {
            let _ = clear_session_state(&base_dir);
        }
        preserve_stale_session_file = false;
    }
    let mut live_tracker = None;
    let mut last_archive_err_toast: Option<Instant> = None;

    let mut video: Option<VideoCapturer> = None;
    let mut video_path: Option<PathBuf> = None;
    let mut video_label = String::new();
    let mut video_clock_ms = 0u64;
    let mut video_paused = false;
    let mut video_finished = false;
    let mut video_error: Option<String> = None;
    let mut monitor_paused = false;
    let mut video_speed = 1.0f64;
    let mut video_wall_anchor = Instant::now();
    let mut video_ts_anchor_ms = 0u64;
    let mut last_video_hud_probe_sec: Option<u64> = None;
    let mut last_video_mid_probe_sec: Option<u64> = None;
    let mut video_hud_probe_misses: u32 = 0;
    let mut video_mid_probe_misses: u32 = 0;
    let mut last_live_hud_scan: Option<Instant> = None;
    let mut last_alive_scan: Option<Instant> = None;
    let mut last_match_id_scan: Option<Instant> = None;
    let mut last_video_alive_sec: Option<u64> = None;
    let mut roi_preview_seq = 0u64;
    let mut roi_preview_lobby = false;
    let mut settings_rev = 0u64;

    let mut session_dirty = !tracker.events.is_empty();
    let mut archive_dirty = !tracker.events.is_empty();
    let mut last_session_save = Instant::now();
    let mut last_archive_save = Instant::now();
    let mut last_archive_retry = Instant::now();

    let mut last_status_kind = String::new();
    let mut last_status_label = String::new();
    let mut last_push: Option<Instant> = None;
    let mut last_pushed_ocr_calls = 0u64;
    let mut last_pushed_ocr_skipped = 0u64;
    let mut had_active_knocks = false;
    let mut last_stats_log = Instant::now();
    let mut frames_since_stats = 0u64;
    let mut parse_us_since_stats = 0u64;
    let mut queued_cmds: Vec<WorkerCmd> = Vec::new();
    let mut lists = Arc::new(nicknames::Lists::default());
    let mut list_stamp = None;
    let mut auto_reload_retries = 0u8;
    let mut list_check = Instant::now();

    struct AnalyticsJob {
        gen: u64,
        archive_dir: PathBuf,
        period_days: u32,
        team_size_filter: usize,
        lists: Arc<nicknames::Lists>,
    }
    struct AnalyticsQueue {
        pending: Option<AnalyticsJob>,
        shutdown: bool,
    }
    struct AnalyticsGuard(Arc<(Mutex<AnalyticsQueue>, Condvar)>);
    impl Drop for AnalyticsGuard {
        fn drop(&mut self) {
            let (lock, cvar) = &*self.0;
            if let Ok(mut q) = lock.lock() {
                q.shutdown = true;
                cvar.notify_all();
            }
        }
    }
    let analytics_queue = Arc::new((
        Mutex::new(AnalyticsQueue {
            pending: None,
            shutdown: false,
        }),
        Condvar::new(),
    ));
    let _analytics_guard = AnalyticsGuard(Arc::clone(&analytics_queue));
    {
        let queue_bg = Arc::clone(&analytics_queue);
        let proxy_bg = proxy.clone();
        let gen_bg = Arc::clone(&analytics_gen);
        let _ = thread::Builder::new()
            .name("analytics".into())
            .spawn(move || loop {
                let job = {
                    let (lock, cvar) = &*queue_bg;
                    let Ok(mut q) = lock.lock() else { return };
                    loop {
                        if let Some(j) = q.pending.take() {
                            break j;
                        }
                        if q.shutdown {
                            return;
                        }
                        q = match cvar.wait(q) {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                    }
                };
                if gen_bg.load(Ordering::SeqCst) != job.gen {
                    continue;
                }
                let report = analytics_with_names(
                    &job.archive_dir,
                    job.period_days,
                    job.team_size_filter,
                    &job.lists,
                );
                if gen_bg.load(Ordering::SeqCst) == job.gen {
                    let _ = proxy_bg.send_event(UserEvent::Analytics(job.gen, Box::new(report)));
                }
            });
    }

    let spawn_analytics = |archive_dir: &Path,
                           period_days: u32,
                           team_size_filter: usize,
                           lists: &Arc<nicknames::Lists>,
                           analytics_gen: &Arc<AtomicU64>| {
        let my_gen = analytics_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let (lock, cvar) = &*analytics_queue;
        if let Ok(mut q) = lock.lock() {
            q.pending = Some(AnalyticsJob {
                gen: my_gen,
                archive_dir: archive_dir.to_path_buf(),
                period_days,
                team_size_filter,
                lists: Arc::clone(lists),
            });
            cvar.notify_one();
        }
    };

    loop {
        let loop_start = Instant::now();
        let mut force_push = false;

        while let Ok(cmd) = cmd_rx.try_recv() {
            queued_cmds.push(cmd);
        }
        if list_check.elapsed() >= Duration::from_secs(2) {
            list_check = Instant::now();
            if !settings.auto_sync_player.is_empty() {
                let _ = proxy.send_event(UserEvent::SyncTick);
            }
            if list_stamp != Some(nicknames::stamp(&base_dir)) {
                queued_cmds.push(WorkerCmd::ReloadNames);
            }
        }
        // When Shutdown is queued, keep preceding lightweight state/persistence commands up to Shutdown
        // (so edits like nickname onblur, reset, lobby finish, outcome, delete, or archive folder aren't dropped!)
        // while skipping slow/UI-only commands (PlayVideo, LoadAnalytics, CaptureRoiPreview, Open*Dir).
        let shutting_down = filter_queued_commands_for_shutdown(&mut queued_cmds);
        for cmd in queued_cmds.drain(..) {
            // An explicit New Match accepts even a buffered first reading.
            let cmd = match (cmd, tracker.proposed_match.as_ref().and_then(|p| p.current_match_id.as_deref())) {
                (WorkerCmd::Reset, Some(id)) => WorkerCmd::AcceptDetectedNewMatch(id.to_owned()),
                (cmd, _) => cmd,
            };
            match cmd {
                WorkerCmd::Shutdown => {
                    flush_worker_state_on_shutdown(
                        &settings,
                        &base_dir,
                        &archive_dir,
                        live_tracker.as_mut().unwrap_or(&mut tracker),
                        pending_session.as_ref(),
                        &mut unsaved_archive_backups,
                        &mut logger,
                    );
                    return;
                }
                WorkerCmd::LogLine(line) => {
                    logger.line(&line);
                }
                WorkerCmd::RequestSnapshot => {
                    force_push = true;
                    if let Some(toast) = startup_toast.take() {
                        let _ = proxy.send_event(UserEvent::Toast(toast));
                    }
                }
                WorkerCmd::ReloadNames | WorkerCmd::AppendNames(_) => {
                    if let WorkerCmd::AppendNames(names) = cmd {
                        let reply = match nicknames::append(&base_dir, &names) {
                            Ok(added) => json!({"kind":"added", "added":added}),
                            Err(_) => json!({"kind":"failure", "message":"listError"}),
                        };
                        let _ = proxy.send_event(UserEvent::Tools(reply));
                    }
                    let stamp_before = nicknames::stamp(&base_dir);
                    match nicknames::Lists::load_with_prev(&base_dir, Some(&lists)) {
                        Ok(new) => {
                            let transient = new.has_transient_auto_error();
                            lists = Arc::new(new);
                            let _ = proxy.send_event(UserEvent::Tools(lists.info()));
                            force_push = true;
                            if !transient || auto_reload_retries >= 5 {
                                list_stamp = Some(stamp_before);
                                auto_reload_retries = 0;
                            } else {
                                auto_reload_retries = auto_reload_retries.saturating_add(1);
                            }
                        }
                        Err(_) => {
                            let _ = proxy.send_event(UserEvent::Tools(json!({"kind":"listError"})));
                        }
                    }
                }
                WorkerCmd::ClearFeed => { tracker.clear_feed(); force_push = true; }
                WorkerCmd::Reset | WorkerCmd::FinishLobbyMatch => {
                    let is_lobby_finish = matches!(cmd, WorkerCmd::FinishLobbyMatch);
                    if mode == "video" {
                        if is_lobby_finish {
                            match finish_video_lobby_match(
                                &archive_dir,
                                &settings,
                                &mut tracker,
                                &mut parser,
                                video_clock_ms,
                                &mut logger,
                            ) {
                                Ok(saved) => {
                                    last_video_hud_probe_sec = None;
                                    last_video_mid_probe_sec = None;
                                    video_hud_probe_misses = 0;
                                    video_mid_probe_misses = 0;
                                    last_video_alive_sec = None;
                                    let _ = proxy.send_event(UserEvent::Toast(ToastNotice::ok(
                                        if saved.is_some() {
                                            "match_saved"
                                        } else {
                                            "match_reset"
                                        },
                                    )));
                                }
                                Err(e) => {
                                    logger.line(&format!("VIDEO_ARCHIVE_SAVE_ERR_LOBBY {e}"));
                                    let _ = proxy.send_event(UserEvent::Toast(ToastNotice::error(
                                        "archive_error",
                                        e,
                                    )));
                                }
                            }
                            force_push = true;
                        } else {
                            // Video-mode reset must NOT erase the saved live session_state.json or pending recovery!
                            tracker.reset();
                            tracker.use_absolute_ts = true;
                            parser.clear_cache();
                            last_video_hud_probe_sec = None;
                            last_video_mid_probe_sec = None;
                            video_hud_probe_misses = 0;
                            video_mid_probe_misses = 0;
                            last_video_alive_sec = None;
                            logger.line("VIDEO_MATCH_RESET by user");
                            let _ = proxy.send_event(UserEvent::Toast(ToastNotice::ok("match_reset")));
                            force_push = true;
                        }
                    } else {
                        flush_archive_backups(&base_dir, &archive_dir, &mut unsaved_archive_backups, &mut logger);
                        if settings.archive_matches_enabled {
                            if let Some(sess) = pending_session.as_ref() {
                                if let Some(toast) = archive_superseded_pending_session(
                                    sess,
                                    &base_dir,
                                    &archive_dir,
                                    &mut unsaved_archive_backups,
                                    &mut logger,
                                ) {
                                    let _ = proxy.send_event(UserEvent::Toast(toast));
                                    force_push = true;
                                    continue;
                                }
                                flush_archive_backups(
                                    &base_dir,
                                    &archive_dir,
                                    &mut unsaved_archive_backups,
                                    &mut logger,
                                );
                            }
                        }
                        let mut archive_failed = false;
                        if settings.archive_matches_enabled && !tracker.events.is_empty() {
                            match save_match_record(&archive_dir, &mut tracker, now_unix_ms()) {
                                Ok(saved) => {
                                    logger.line(&format!(
                                        "MATCH_ARCHIVED_BEFORE_RESET file={}",
                                        log_path_label(&saved)
                                    ));
                                }
                                Err(e) => {
                                    let record = build_match_record(&tracker, now_unix_ms(), None);
                                    if let Err(backup_error) =
                                        queue_archive_backup(&base_dir, &mut unsaved_archive_backups, record)
                                    {
                                        logger.line(&format!("ARCHIVE_QUEUE_ERR {backup_error}"));
                                        let _ = proxy.send_event(UserEvent::Toast(ToastNotice::error(
                                            "archive_error", backup_error,
                                        )));
                                        force_push = true;
                                        continue;
                                    }
                                    logger.line(&format!("ARCHIVE_SAVE_ERR_RESET {e}"));
                                    archive_failed = true;
                                    let _ = proxy.send_event(UserEvent::Toast(ToastNotice::error(
                                        "archive_error",
                                        e,
                                    )));
                                }
                            }
                        }
                        let reset_from = tracker
                            .current_match_id
                            .clone()
                            .or_else(|| pending_session.as_ref().and_then(|s| s.match_id.clone()));
                        if let Err(e) = clear_session_state(&base_dir) {
                            let _ = proxy.send_event(UserEvent::Toast(ToastNotice::error("archive_error", e)));
                            continue;
                        }
                        pending_session = None;
                        tracker.reset();
                        tracker.reset_from = reset_from;
                        parser.clear_cache();
                        session_dirty = false;
                        archive_dirty = false;
                        last_live_hud_scan = None;
                        last_match_id_scan = None;
                        logger.line("MATCH_RESET by user");
                        if !archive_failed {
                            let _ = proxy.send_event(UserEvent::Toast(ToastNotice::ok("match_reset")));
                        }
                        force_push = true;
                    }
                }
                WorkerCmd::SetTeamSize { size: sz, rev } => {
                    settings_rev = settings_rev.max(rev);
                    let next_size = AppSettings::normalize_team_size(sz);
                    let size_changed = settings.team_size != next_size;
                    settings.team_size = next_size;
                    tracker.set_team_size(settings.team_size);
                    if let Some(live) = live_tracker.as_mut() {
                        live.set_team_size(settings.team_size);
                    }
                    if size_changed && !live_tracker.as_ref().unwrap_or(&tracker).events.is_empty() {
                        session_dirty = true;
                        archive_dirty = true;
                    }
                    if let Err(e) = settings.save(&base_dir) {
                        logger.line(&format!("SETTINGS_SAVE_ERR {e}"));
                    }
                    logger.line(&format!("TEAM_SIZE={}", tracker.team_size));
                    force_push = true;
                }
                WorkerCmd::SetAlwaysOnTop { val, rev } => {
                    settings_rev = settings_rev.max(rev);
                    settings.always_on_top = val;
                    if let Err(e) = settings.save(&base_dir) {
                        logger.line(&format!("SETTINGS_SAVE_ERR {e}"));
                    }
                    logger.line(&format!("ALWAYS_ON_TOP={val}"));
                    force_push = true;
                }
                WorkerCmd::UpdateSettings { settings: mut next, rev } => {
                    settings_rev = settings_rev.max(rev);
                    // File and folder choices are managed by the native dialogs.
                    next.archive_dir = settings.archive_dir.clone();
                    next.pubg_key_file = settings.pubg_key_file.clone();
                    next.sanitize();
                    let next_mode_for_roi = if mode == "video" {
                        next.mode.clone()
                    } else {
                        if mode != next.mode {
                            monitor_paused = false;
                        }
                        mode = next.mode.clone();
                        mode.clone()
                    };
                    let match_meta_changed = next.team_size != settings.team_size
                        || next.my_nickname != settings.my_nickname;
                    tracker.set_team_size(next.team_size);
                    tracker.set_knock_timeout_secs(next.knock_timeout_secs);
                    let nicknames = next.manual_nicknames();
                    tracker.set_manual_nicknames(&nicknames);
                    if let Some(live) = live_tracker.as_mut() {
                        live.set_team_size(next.team_size);
                        live.set_knock_timeout_secs(next.knock_timeout_secs);
                        live.set_manual_nicknames(&nicknames);
                    }
                    if match_meta_changed
                        && !live_tracker.as_ref().unwrap_or(&tracker).events.is_empty()
                    {
                        session_dirty = true;
                        archive_dirty = true;
                    }
                    if logger.enabled != next.debug_log_enabled {
                        logger.set_enabled(next.debug_log_enabled);
                    }
                    if logger.save_miss_frames != next.debug_save_frames {
                        logger.set_save_frames(next.debug_save_frames);
                    }
                    let lb = next.effective_letterbox(&next_mode_for_roi);
                    if let Some(summary) = capturer.configure(next.monitor_index, lb) {
                        logger.line(&format!("CAPTURE_ROI_UPDATE {summary}"));
                    }
                    archive_dir = resolve_archive_dir(&base_dir, &next);
                    flush_archive_backups(&base_dir, &archive_dir, &mut unsaved_archive_backups, &mut logger);
                    if next.ppocr_enabled != settings.ppocr_enabled {
                        configure_feed_ocr(&ocr, &mut parser, next.ppocr_enabled, &mut logger);
                    }
                    settings = *next;
                    if let Err(e) = settings.save(&base_dir) {
                        logger.line(&format!("SETTINGS_SAVE_ERR {e}"));
                    }
                    logger.line(&format!(
                        "SETTINGS_SAVED fps={} mon={} lb={} knock={}s mid_reset={} pulse={}/{}ms/{}s/{}% archive={} scale={}% hud_only={} dens={}/{}",
                        settings.capture_fps,
                        settings.monitor_index,
                        settings.letterbox_mode,
                        settings.knock_timeout_secs,
                        settings.match_id_reset_mode,
                        settings.match_alert_pulse_enabled,
                        settings.match_alert_pulse_period_ms,
                        settings.match_alert_pulse_duration_secs,
                        settings.match_alert_pulse_intensity,
                        settings.archive_matches_enabled,
                        settings.ui_scale,
                        settings.hud_only_mode,
                        settings.log_density,
                        settings.teams_density,
                    ));
                    force_push = true;
                }
                WorkerCmd::ResetSettings { rev } => {
                    settings_rev = settings_rev.max(rev);
                    if let Some(live) = live_tracker.take() {
                        tracker = live;
                        parser.clear_cache();
                        last_live_hud_scan = None;
                        last_match_id_scan = None;
                    }
                    let defaults = AppSettings::default();
                    let match_meta_changed = defaults.team_size != settings.team_size
                        || defaults.my_nickname != settings.my_nickname;
                    settings = defaults;
                    configure_feed_ocr(&ocr, &mut parser, settings.ppocr_enabled, &mut logger);
                    if let Err(e) = settings.save(&base_dir) {
                        logger.line(&format!("SETTINGS_SAVE_ERR {e}"));
                    }
                    archive_dir = resolve_archive_dir(&base_dir, &settings);
                    flush_archive_backups(&base_dir, &archive_dir, &mut unsaved_archive_backups, &mut logger);
                    video = None;
                    video_path = None;
                    video_paused = false;
                    video_finished = false;
                    video_error = None;
                    monitor_paused = false;
                    mode = settings.mode.clone();
                    tracker.use_absolute_ts = false;
                    tracker.set_team_size(settings.team_size);
                    tracker.set_knock_timeout_secs(settings.knock_timeout_secs);
                    tracker.set_manual_nicknames(&settings.manual_nicknames());
                    if match_meta_changed && !tracker.events.is_empty() {
                        session_dirty = true;
                        archive_dirty = true;
                    }
                    logger.set_enabled(settings.debug_log_enabled);
                    logger.set_save_frames(settings.debug_save_frames);
                    let lb = settings.effective_letterbox(&mode);
                    if let Some(summary) = capturer.configure(settings.monitor_index, lb) {
                        logger.line(&format!("CAPTURE_ROI_UPDATE {summary}"));
                    }
                    logger.line("SETTINGS_RESET to defaults");
                    force_push = true;
                }
                WorkerCmd::SetKeyFile(file) => {
                    settings.pubg_key_file = file;
                    settings.sanitize();
                    if settings.save(&base_dir).is_err() {
                        let _ = proxy.send_event(UserEvent::Tools(json!({"kind":"sync","message":"autoSaveError"})));
                    }
                    force_push = true;
                }
                WorkerCmd::SetArchiveDir(dir) => {
                    settings.archive_dir = dir.to_string_lossy().to_string();
                    settings.sanitize();
                    if let Err(e) = settings.save(&base_dir) {
                        logger.line(&format!("SETTINGS_SAVE_ERR {e}"));
                    }
                    archive_dir = resolve_archive_dir(&base_dir, &settings);
                    flush_archive_backups(&base_dir, &archive_dir, &mut unsaved_archive_backups, &mut logger);
                    logger.line(&format!("ARCHIVE_DIR_SET dir={}", log_path_label(&archive_dir)));
                    force_push = true;
                }
                WorkerCmd::OpenArchiveDir => {
                    if !open_safe_directory_in_explorer(&archive_dir) {
                        logger.line(&format!(
                            "OPEN_ARCHIVE_DIR_ERR invalid dir={}",
                            log_path_label(&archive_dir)
                        ));
                    }
                }
                WorkerCmd::SaveMatchNow {
                    period_days,
                    team_size_filter,
                } => {
                    flush_archive_backups(&base_dir, &archive_dir, &mut unsaved_archive_backups, &mut logger);
                    if tracker.events.is_empty() {
                        let _ = proxy.send_event(UserEvent::Toast(ToastNotice::warn("match_empty")));
                    } else {
                        let ts = if mode == "video" {
                            video_clock_ms
                        } else {
                            now_unix_ms()
                        };
                        match save_match_record(&archive_dir, &mut tracker, ts) {
                            Ok(p) => {
                                if mode != "video" {
                                    sync_saved_archive_key(&mut tracker, &p);
                                    archive_dirty = false;
                                    last_archive_save = Instant::now();
                                }
                                logger.line(&format!("MATCH_SAVED_MANUAL file={}", log_path_label(&p)));
                                let _ = proxy
                                    .send_event(UserEvent::Toast(ToastNotice::ok("match_saved")));
                            }
                            Err(e) => {
                                logger.line(&format!("MATCH_SAVE_ERR {e}"));
                                let _ = proxy.send_event(UserEvent::Toast(ToastNotice::error(
                                    "archive_error",
                                    e,
                                )));
                            }
                        }
                    }
                    if !shutting_down {
                        spawn_analytics(&archive_dir, period_days, team_size_filter, &lists, &analytics_gen);
                    }
                }
                WorkerCmd::LoadAnalytics {
                    period_days,
                    team_size_filter,
                } => {
                    flush_archive_backups(&base_dir, &archive_dir, &mut unsaved_archive_backups, &mut logger);
                    if mode != "video"
                        && pending_session.is_none()
                        && settings.archive_matches_enabled
                        && archive_dirty
                        && !tracker.events.is_empty()
                    {
                        match save_match_record(&archive_dir, &mut tracker, now_unix_ms()) {
                            Ok(saved) => {
                                sync_saved_archive_key(&mut tracker, &saved);
                                archive_dirty = false;
                                last_archive_save = Instant::now();
                            }
                            Err(e) => {
                                logger.line(&format!("ARCHIVE_SAVE_ERR {e}"));
                                let _ = proxy.send_event(UserEvent::Toast(ToastNotice::error(
                                    "archive_error",
                                    e,
                                )));
                            }
                        }
                    }
                    if !shutting_down {
                        spawn_analytics(&archive_dir, period_days, team_size_filter, &lists, &analytics_gen);
                    }
                }
                WorkerCmd::GetMatchDetail(target) => {
                    let mut rec = target.detail(&archive_dir).ok();
                    if let Some(record) = &mut rec {
                        lists.apply_with_my_nick(
                            &mut record.teams,
                            &mut record.events,
                            &mut record.own_roster,
                            None,
                            record.my_nick.as_mut(),
                        );
                    }
                    let _ = proxy.send_event(UserEvent::MatchDetail(Box::new(rec)));
                }
                WorkerCmd::SetMatchOutcome {
                    target,
                    outcome,
                    period_days,
                    team_size_filter,
                } => {
                    if let Err(e) = target.set_outcome(&archive_dir, &outcome) {
                        logger.line(&format!("SET_OUTCOME_ERR id={} err={e}", target.match_id));
                        let _ = proxy.send_event(UserEvent::Toast(ToastNotice::error(
                            "archive_error",
                            e,
                        )));
                    }
                    if !shutting_down {
                        spawn_analytics(&archive_dir, period_days, team_size_filter, &lists, &analytics_gen);
                    }
                }
                WorkerCmd::DeleteMatchRecord {
                    target,
                    period_days,
                    team_size_filter,
                } => {
                    let match_id = &target.match_id;
                    let live = live_tracker.as_mut().unwrap_or(&mut tracker);
                    let result = delete_archived_match_everywhere(
                        &base_dir,
                        &archive_dir,
                        &mut unsaved_archive_backups,
                        &mut pending_session,
                        live,
                        &target,
                    );
                    match result {
                        Err(e) => {
                            logger.line(&format!("DELETE_MATCH_ERR id={match_id} err={e}"));
                            let _ = proxy
                                .send_event(UserEvent::Toast(ToastNotice::error("archive_error", e)));
                        }
                        Ok(()) if live_tracker_matches_deleted(live, &target) => {
                            if let Some(next) = live.proposed_match.take() {
                                *live = *next;
                                live.provisional = false;
                                if settings.archive_matches_enabled {
                                    if let Some(next_id) = live.current_match_id.clone() {
                                        restore_live_archive(
                                            live,
                                            &archive_dir,
                                            &unsaved_archive_backups,
                                            &next_id,
                                        );
                                    }
                                }
                                if mode != "video" {
                                    parser.clear_cache();
                                    last_live_hud_scan = None;
                                    last_match_id_scan = None;
                                    force_push = true;
                                }
                                session_dirty = true;
                                archive_dirty = !live.events.is_empty();
                                if !unsaved_archive_backups.memory_only {
                                    let _ = save_recovery_state(&base_dir, live, pending_session.as_ref());
                                }
                                logger.line(&format!(
                                    "MATCH_DELETED_ACTIVE_PROMOTED_PROPOSED id={match_id} next={:?}",
                                    live.current_match_id
                                ));
                            } else {
                                let reset_from = live.current_match_id.take();
                                live.reset();
                                live.reset_from = reset_from;
                                if mode != "video" {
                                    parser.clear_cache();
                                    last_live_hud_scan = None;
                                    last_match_id_scan = None;
                                    force_push = true;
                                }
                                session_dirty = false;
                                archive_dirty = false;
                                logger.line(&format!("MATCH_DELETED_ACTIVE_CLEARED id={match_id}"));
                            }
                        }
                        Ok(()) => {}
                    }
                    if !shutting_down {
                        spawn_analytics(&archive_dir, period_days, team_size_filter, &lists, &analytics_gen);
                    }
                }
                WorkerCmd::CaptureRoiPreview => match capturer.capture_preview_png() {
                    Ok((bytes, frame)) => {
                        roi_preview_lobby = crate::parser::lobby_toolbar_visible(&frame);
                        let preview = parser::preview(&frame, &icons, &ocr, &lists, tracker.my_team_id);
                        check_ppocr_runtime_error(&ocr, &mut parser, &mut logger);
                        if let Ok(mut guard) = preview_png.lock() {
                            *guard = Some(bytes);
                        }
                        roi_preview_seq += 1;
                        let _ = proxy.send_event(UserEvent::Tools(json!({"kind":"preview","seq":roi_preview_seq,"data":preview})));
                        logger.line(&format!(
                            "ROI_PREVIEW_CAPTURED seq={roi_preview_seq} lobby={roi_preview_lobby} ({})",
                            capturer.backend_summary(false)
                        ));
                        force_push = true;
                    }
                    Err(e) => {
                        logger.line(&format!("ROI_PREVIEW_ERR {e}"));
                        let _ = proxy.send_event(UserEvent::Toast(ToastNotice::error(
                            "roi_preview_error",
                            e,
                        )));
                    }
                },
                WorkerCmd::OpenLogsDir => {
                    if !open_safe_directory_in_explorer(logger.logs_dir()) {
                        logger.line(&format!(
                            "OPEN_LOGS_DIR_ERR invalid dir={}",
                            log_path_label(logger.logs_dir())
                        ));
                    }
                }
                WorkerCmd::SetMode { mode: _m, rev } => {
                    settings_rev = settings_rev.max(rev);
                    if let Some(live) = live_tracker.take() {
                        tracker = live;
                        parser.clear_cache();
                    }
                    video = None;
                    video_path = None;
                    video_paused = false;
                    video_finished = false;
                    video_error = None;
                    monitor_paused = false;
                    tracker.use_absolute_ts = false;
                    mode = "monitor".to_string();
                    settings.mode = mode.clone();
                    if let Err(e) = settings.save(&base_dir) {
                        logger.line(&format!("SETTINGS_SAVE_ERR {e}"));
                    }
                    let lb = settings.effective_letterbox(&mode);
                    if let Some(summary) = capturer.configure(settings.monitor_index, lb) {
                        logger.line(&format!("CAPTURE_ROI_UPDATE {summary}"));
                    }
                    last_live_hud_scan = None;
                    last_match_id_scan = None;
                    logger.line("MODE_SWITCH mode=monitor");
                    force_push = true;
                }
                WorkerCmd::SelectMonitor { index, rev } => {
                    settings_rev = settings_rev.max(rev);
                    if let Some(live) = live_tracker.take() {
                        tracker = live;
                        parser.clear_cache();
                    }
                    video = None;
                    video_path = None;
                    video_paused = false;
                    video_finished = false;
                    video_error = None;
                    monitor_paused = false;
                    tracker.use_absolute_ts = false;
                    mode = "monitor".to_string();
                    settings.mode = mode.clone();
                    settings.monitor_index = index;
                    if let Err(e) = settings.save(&base_dir) {
                        logger.line(&format!("SETTINGS_SAVE_ERR {e}"));
                    }
                    let lb = settings.effective_letterbox(&mode);
                    if let Some(summary) = capturer.configure(settings.monitor_index, lb) {
                        logger.line(&format!("CAPTURE_ROI_UPDATE {summary}"));
                    }
                    last_live_hud_scan = None;
                    last_match_id_scan = None;
                    logger.line(&format!("MONITOR_SELECT index={index}"));
                    force_push = true;
                }
                WorkerCmd::AcceptDetectedNewMatch(id) => {
                    if tracker.proposed_match.as_ref().is_some_and(|p| p.current_match_id.as_ref() == Some(&id)) {
                        let prev_id = tracker
                            .current_match_id
                            .clone()
                            .unwrap_or_else(|| "none".to_string());
                        let is_live = mode != "video";
                        let ts = if is_live { now_unix_ms() } else { video_clock_ms };
                        let (_, toast) = apply_switch_to_new_match(
                            &mut tracker,
                            &mut parser,
                            &settings,
                            &base_dir,
                            &archive_dir,
                            &mut pending_session,
                            &mut unsaved_archive_backups,
                            is_live,
                            ts,
                            &prev_id,
                            &id,
                            None,
                            &mut logger,
                        );
                        if is_live {
                            session_dirty = true;
                            archive_dirty = !tracker.events.is_empty();
                            last_live_hud_scan = None;
                            last_match_id_scan = None;
                        } else {
                            last_video_hud_probe_sec = None;
                            last_video_mid_probe_sec = None;
                            video_hud_probe_misses = 0;
                            video_mid_probe_misses = 0;
                        }
                        if let Some(t) = toast {
                            let _ = proxy.send_event(UserEvent::Toast(t));
                        } else {
                            let _ = proxy
                                .send_event(UserEvent::Toast(ToastNotice::ok("match_reset")));
                        }
                        force_push = true;
                    }
                }
                WorkerCmd::DismissDetectedNewMatch(id) => {
                    if tracker.proposed_id() == Some(id.as_str()) {
                        tracker.keep_current_match();
                        if mode != "video" {
                            session_dirty = true;
                            archive_dirty = true;
                        }
                        tracker.dismissed_new_match_id = Some(id.clone());
                        logger.line(&format!("MATCH_NEW_ID_DISMISSED id={id}"));
                        force_push = true;
                    }
                }
                WorkerCmd::PlayVideo(path) => {
                    match VideoCapturer::open_with_first_frame(&path, settings.capture_fps as f64, 0) {
                        Ok(v) => {
                            let mut video_tracker = MatchTracker::new(settings.team_size);
                            video_tracker.set_knock_timeout_secs(settings.knock_timeout_secs);
                            video_tracker.set_manual_nicknames(&settings.manual_nicknames());
                            video_tracker.use_absolute_ts = true;
                            if mode != "video" {
                                if (!tracker.events.is_empty() || tracker.proposed_match.is_some()) && !unsaved_archive_backups.memory_only {
                                    if let Err(e) = save_recovery_state(&base_dir, &tracker, pending_session.as_ref()) {
                                        logger.line(&format!("SESSION_SAVE_ERR {e}"));
                                    }
                                }
                                live_tracker = Some(std::mem::replace(&mut tracker, video_tracker));
                            } else {
                                tracker = video_tracker;
                            }
                            parser.clear_cache();
                            video_label = path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("video")
                                .to_string();
                            if let Some(hud) = probe_video_squad_hud(&path, 2) {
                                let slots = parse_bottom_left_squad_hud(&hud, &ocr);
                                if tracker.merge_detected_squad_slots(&slots) {
                                    logger.line(&format!(
                                        "SQUAD_HUD_DETECTED names={:?}",
                                        tracker.detected_squad_names()
                                    ));
                                }
                            }
                            if let Some(mid_frame) = probe_video_match_id(&path, 2) {
                                if let Some(wm) = parse_bottom_right_match_id(&mid_frame, &ocr) {
                                    // As in live mode, wait for a second probe before binding the ID.
                                    tracker.observe_match_id(&wm.match_id);
                                    if let Some(n) = wm.player_nick.as_deref() {
                                        tracker.set_detected_my_nick(n);
                                    }
                                    logger.line(&format!(
                                        "VIDEO_MATCH_ID id={} nick={:?}",
                                        wm.match_id, wm.player_nick
                                    ));
                                }
                            }
                            video = Some(v);
                            video_path = Some(path);
                            mode = "video".to_string();
                            video_clock_ms = 0;
                            video_paused = false;
                            video_finished = false;
                            video_error = None;
                            video_wall_anchor = Instant::now();
                            video_ts_anchor_ms = 0;
                            last_video_hud_probe_sec = Some(2);
                            last_video_mid_probe_sec = None;
                            video_hud_probe_misses = 0;
                            video_mid_probe_misses = 0;
                            last_video_alive_sec = None;
                            logger.line(&format!(
                                "VIDEO_START file={video_label} fps={} speed={video_speed}",
                                settings.capture_fps
                            ));
                        }
                        Err(e) => {
                            logger.line(&format!("VIDEO_ERROR {e}"));
                            let _ = proxy.send_event(UserEvent::Toast(ToastNotice::error(
                                "video_error", e,
                            )));
                        }
                    }
                    force_push = true;
                }
                WorkerCmd::VideoTogglePause => {
                    if mode == "video" && video.is_some() {
                        video_paused = !video_paused;
                        if !video_paused {
                            video_wall_anchor = Instant::now();
                            video_ts_anchor_ms = video_clock_ms;
                        }
                        logger.line(&format!("VIDEO_PAUSED={video_paused}"));
                        force_push = true;
                    } else if mode == "video" && video_finished {
                        if let Some(path) = video_path.clone() {
                            match VideoCapturer::open_with_first_frame(
                                &path, settings.capture_fps as f64, 0,
                            ) {
                                Ok(v) => {
                                    tracker.reset_for_seek();
                                    parser.clear_cache();
                                    video = Some(v);
                                    video_clock_ms = 0;
                                    video_paused = false;
                                    video_finished = false;
                                    video_error = None;
                                    video_wall_anchor = Instant::now();
                                    video_ts_anchor_ms = 0;
                                    last_video_hud_probe_sec = None;
                                    last_video_mid_probe_sec = None;
                                    video_hud_probe_misses = 0;
                                    video_mid_probe_misses = 0;
                                    last_video_alive_sec = None;
                                    force_push = true;
                                }
                                Err(e) => {
                                    logger.line(&format!("VIDEO_REPLAY_ERR {e}"));
                                    let _ = proxy.send_event(UserEvent::Toast(ToastNotice::error(
                                        "video_error", e,
                                    )));
                                }
                            }
                        }
                    }
                }
                WorkerCmd::VideoStop => {
                    if let Some(live) = live_tracker.take() {
                        tracker = live;
                        parser.clear_cache();
                        last_live_hud_scan = None;
                        last_match_id_scan = None;
                    }
                    video = None;
                    video_path = None;
                    video_paused = false;
                    video_finished = false;
                    video_error = None;
                    mode = settings.mode.clone();
                    tracker.use_absolute_ts = false;
                    logger.line(&format!("VIDEO_STOP return_mode={mode}"));
                    force_push = true;
                }
                WorkerCmd::VideoSeek(raw_start_sec) => {
                    let start_sec = raw_start_sec.min(MAX_VIDEO_SEEK_SECS);
                    if let Some(path) = video_path.clone() {
                        match VideoCapturer::open_with_first_frame(
                            &path, settings.capture_fps as f64, start_sec,
                        ) {
                            Ok(v) => {
                                tracker.reset_for_seek();
                                parser.clear_cache();
                                last_video_hud_probe_sec = None;
                                last_video_mid_probe_sec = None;
                                video_hud_probe_misses = 0;
                                video_mid_probe_misses = 0;
                                if tracker.squad_needs_retry() {
                                    let probe_at = start_sec.saturating_add(1);
                                    if let Some(hud) = probe_video_squad_hud(&path, probe_at) {
                                        let slots = parse_bottom_left_squad_hud(&hud, &ocr);
                                        if tracker.merge_detected_squad_slots(&slots) {
                                            logger.line(&format!(
                                                "SQUAD_HUD_DETECTED names={:?}",
                                                tracker.detected_squad_names()
                                            ));
                                        }
                                    }
                                    last_video_hud_probe_sec = Some(probe_at);
                                }
                                if tracker.current_match_id.is_none() {
                                    let probe_at = start_sec.saturating_add(1);
                                    if let Some(mid_f) = probe_video_match_id(&path, probe_at) {
                                        if let Some(wm) = parse_bottom_right_match_id(&mid_f, &ocr) {
                                            tracker.observe_match_id(&wm.match_id);
                                            if let Some(n) = wm.player_nick.as_deref() {
                                                tracker.set_detected_my_nick(n);
                                            }
                                        }
                                    }
                                }
                                video = Some(v);
                                mode = "video".to_string();
                                tracker.use_absolute_ts = true;
                                video_clock_ms = start_sec.saturating_mul(1000);
                                video_paused = false;
                                video_finished = false;
                                video_error = None;
                                video_wall_anchor = Instant::now();
                                video_ts_anchor_ms = video_clock_ms;
                                last_video_alive_sec = None;
                                logger.line(&format!(
                                    "VIDEO_SEEK file={video_label} start_sec={start_sec}"
                                ));
                            }
                            Err(e) => {
                                logger.line(&format!("VIDEO_SEEK_ERR {e}"));
                                let _ = proxy.send_event(UserEvent::Toast(ToastNotice::error(
                                    "video_error", e,
                                )));
                            }
                        }
                        force_push = true;
                    }
                }
                WorkerCmd::VideoSetSpeed(sp) => {
                    video_speed = if sp <= 0.0 {
                        0.0
                    } else if sp >= 1.5 {
                        2.0
                    } else {
                        1.0
                    };
                    video_wall_anchor = Instant::now();
                    video_ts_anchor_ms = video_clock_ms;
                    logger.line(&format!("VIDEO_SPEED={video_speed}"));
                    force_push = true;
                }
                WorkerCmd::MonitorTogglePause => {
                    if mode == "monitor" {
                        monitor_paused = !monitor_paused;
                        parser.clear_cache();
                        logger.line(&format!("MONITOR_PAUSED={monitor_paused}"));
                        force_push = true;
                    }
                }
                WorkerCmd::ToggleActivePause => {
                    if mode == "monitor" {
                        monitor_paused = !monitor_paused;
                        parser.clear_cache();
                        logger.line(&format!("MONITOR_PAUSED={monitor_paused}"));
                        force_push = true;
                    } else if mode == "video" && video.is_some() {
                        video_paused = !video_paused;
                        if !video_paused {
                            video_wall_anchor = Instant::now();
                            video_ts_anchor_ms = video_clock_ms;
                        }
                        logger.line(&format!("VIDEO_PAUSED={video_paused}"));
                        force_push = true;
                    } else if mode == "video" && video_finished {
                        if let Some(path) = video_path.clone() {
                            match VideoCapturer::open_with_first_frame(
                                &path,
                                settings.capture_fps as f64,
                                0,
                            ) {
                                Ok(v) => {
                                    tracker.reset_for_seek();
                                    parser.clear_cache();
                                    video = Some(v);
                                    video_clock_ms = 0;
                                    video_paused = false;
                                    video_finished = false;
                                    video_error = None;
                                    video_wall_anchor = Instant::now();
                                    video_ts_anchor_ms = 0;
                                    last_video_hud_probe_sec = None;
                                    last_video_mid_probe_sec = None;
                                    video_hud_probe_misses = 0;
                                    video_mid_probe_misses = 0;
                                    last_video_alive_sec = None;
                                    force_push = true;
                                }
                                Err(e) => {
                                    logger.line(&format!("VIDEO_REPLAY_ERR {e}"));
                                    let _ = proxy.send_event(UserEvent::Toast(ToastNotice::error(
                                        "video_error",
                                        e,
                                    )));
                                }
                            }
                        }
                    }
                }
            }
        }

        let is_en = settings.language == "en";
        let mut changed = false;
        let mut custom_sleep_ms: Option<u64> = None;

        let (status_kind, status_label, logical_now_ms) = match mode.as_str() {
            "video" => {
                if video_paused {
                    custom_sleep_ms = Some(60);
                    let sec = video_clock_ms / 1000;
                    let lbl = if is_en {
                        format!("PAUSED · {} ({:02}:{:02})", video_label, sec / 60, sec % 60)
                    } else {
                        format!("ПАУЗА · {} ({:02}:{:02})", video_label, sec / 60, sec % 60)
                    };
                    ("paused".to_string(), lbl, video_clock_ms)
                } else if video.is_some() {
                    let active_fps = video
                        .as_ref()
                        .map(|v| v.fps())
                        .unwrap_or(settings.capture_fps.max(1) as f64);
                    let frame_step_ms = (1000.0 / active_fps.max(1.0)).round().max(100.0) as u64;
                    let next_target_ts = video_clock_ms.saturating_add(frame_step_ms);
                    let ready_to_step =
                        if video_speed <= 0.0 || video_clock_ms == video_ts_anchor_ms {
                            true
                        } else {
                            let due_wall_ms = ((next_target_ts.saturating_sub(video_ts_anchor_ms))
                                as f64
                                / video_speed) as u64;
                            video_wall_anchor.elapsed().as_millis() as u64 >= due_wall_ms
                        };

                    if !ready_to_step {
                        custom_sleep_ms = Some(30);
                        let sec = video_clock_ms / 1000;
                        let lbl = if is_en {
                            format!("VIDEO · {} ({:02}:{:02})", video_label, sec / 60, sec % 60)
                        } else {
                            format!("ВИДЕО · {} ({:02}:{:02})", video_label, sec / 60, sec % 60)
                        };
                        ("video".to_string(), lbl, video_clock_ms)
                    } else {
                        match video.as_mut().map(|v| v.next_frame()).unwrap_or(VideoFrameRead::Eof) {
                            VideoFrameRead::Frame(ts_ms, full_frame) => {
                                if video_clock_ms == video_ts_anchor_ms && ts_ms == video_ts_anchor_ms {
                                    video_wall_anchor = Instant::now();
                                }
                                video_clock_ms = ts_ms;
                                tracker.capture_match_mut().set_capture_clock(ts_ms);
                                let cur_sec = ts_ms / 1000;
                                let need_alive = last_video_alive_sec.map(|s| cur_sec > s).unwrap_or(true);
                                let (alive_bar, frame) = full_frame.split_alive_and_killfeed_opt(need_alive);

                                let in_lobby_any = tracker.capture_match().in_lobby();
                                let mid_probe_step = if tracker.current_match_id.is_some() {
                                    if in_lobby_any { 2u64 } else { 5u64 }
                                } else {
                                    match video_mid_probe_misses {
                                        0..=1 => 5u64,
                                        2..=3 => 15,
                                        4..=5 => 30,
                                        _ => 60,
                                    }
                                };
                                if last_video_mid_probe_sec
                                    .map(|last| cur_sec >= last.saturating_add(mid_probe_step))
                                    .unwrap_or(true)
                                {
                                    last_video_mid_probe_sec = Some(cur_sec);
                                    if let Some(vp) = video_path.as_ref() {
                                        if let Some(mid_f) = probe_video_match_id(vp, cur_sec) {
                                            if let Some(wm) = parse_bottom_right_match_id(&mid_f, &ocr) {
                                                video_mid_probe_misses = 0;
                                                let prev_active_id =
                                                    tracker.capture_match().current_match_id.clone();
                                                let (wm_changed, wm_toast) = handle_match_watermark(
                                                    &mut tracker,
                                                    &mut parser,
                                                    &settings,
                                                    &base_dir,
                                                    &archive_dir,
                                                    &mut pending_session,
                                                    &mut unsaved_archive_backups,
                                                    false,
                                                    ts_ms,
                                                    wm,
                                                    &mut logger,
                                                );
                                                if tracker.capture_match().current_match_id
                                                    != prev_active_id
                                                {
                                                    last_video_hud_probe_sec = None;
                                                    video_hud_probe_misses = 0;
                                                }
                                                if wm_changed {
                                                    changed = true;
                                                }
                                                if let Some(t) = wm_toast {
                                                    let _ = proxy.send_event(UserEvent::Toast(t));
                                                }
                                            } else {
                                                video_mid_probe_misses = video_mid_probe_misses.saturating_add(1);
                                                tracker.observe_match_id("");
                                            }
                                        } else {
                                            video_mid_probe_misses = video_mid_probe_misses.saturating_add(1);
                                            tracker.observe_match_id("");
                                        }
                                    }
                                }

                                let active_tracker = tracker.capture_match_mut();

                                if need_alive {
                                    last_video_alive_sec = Some(cur_sec);
                                    if let Some(ab) = alive_bar.as_ref() {
                                        let alive = parse_alive_counter(ab, &ocr);
                                        let was_lobby = active_tracker.in_lobby();
                                        let toolbar = alive.is_none()
                                            && crate::parser::lobby_toolbar_visible(&full_frame);
                                        if active_tracker.observe_lobby_at(toolbar, ts_ms) {
                                            if active_tracker.has_match_data() {
                                                let _ = proxy.send_event(UserEvent::Toast(
                                                    ToastNotice::warn("lobby_observed"),
                                                ));
                                            }
                                            parser.clear_cache();
                                        }
                                        if active_tracker.in_lobby() != was_lobby {
                                            logger.line(&format!(
                                                "LOBBY_VISIBLE={}",
                                                active_tracker.in_lobby()
                                            ));
                                            changed = true;
                                        }
                                        let before_alive = active_tracker.observed_alive();
                                        if active_tracker.observe_hud(
                                            alive,
                                            alive.and_then(|_| parse_killed_counter(ab, &ocr)),
                                            ts_ms,
                                        ) {
                                            if active_tracker.current_match_id.is_some()
                                                && before_alive
                                                    .zip(active_tracker.observed_alive())
                                                    .is_some_and(|(a, b)| b >= a.saturating_add(5))
                                            {
                                                let _ = proxy.send_event(UserEvent::Toast(
                                                    ToastNotice::warn("alive_jump"),
                                                ));
                                            }
                                            logger.line(&format!(
                                                "HUD_ALIVE={:?} KILLED={:?}",
                                                active_tracker.observed_alive(),
                                                active_tracker.hud_killed
                                            ));
                                            changed = true;
                                        }
                                    }
                                }

                                let hud_probe_step = if active_tracker.squad_needs_retry() {
                                    match video_hud_probe_misses {
                                        0..=1 => 5u64,
                                        2..=3 => 15,
                                        4..=5 => 30,
                                        _ => 60,
                                    }
                                } else {
                                    45
                                };
                                if last_video_hud_probe_sec
                                    .map(|last| cur_sec >= last.saturating_add(hud_probe_step))
                                    .unwrap_or(true)
                                {
                                    last_video_hud_probe_sec = Some(cur_sec);
                                    if let Some(vp) = video_path.as_ref() {
                                        if let Some(hud) = probe_video_squad_hud(vp, cur_sec) {
                                            let slots = parse_bottom_left_squad_hud(&hud, &ocr);
                                            if active_tracker.merge_detected_squad_slots(&slots) {
                                                video_hud_probe_misses = 0;
                                                logger.line(&format!(
                                                    "SQUAD_HUD_DETECTED at={cur_sec}s names={:?}",
                                                    active_tracker.detected_squad_names()
                                                ));
                                                changed = true;
                                            } else {
                                                video_hud_probe_misses = video_hud_probe_misses.saturating_add(1);
                                            }
                                        } else {
                                            video_hud_probe_misses = video_hud_probe_misses.saturating_add(1);
                                        }
                                    }
                                }

                                if !active_tracker.in_lobby() {
                                    let pt0 = Instant::now();
                                    let rows = parser.parse_frame(&frame, &icons, &ocr, Some(&mut logger), ts_ms);
                                    if check_ppocr_runtime_error(&ocr, &mut parser, &mut logger) {
                                        force_push = true;
                                    }
                                    parse_us_since_stats += pt0.elapsed().as_micros() as u64;
                                    frames_since_stats += 1;
                                    if active_tracker.ingest_capture(&rows, &parser.knock_badges, ts_ms) {
                                        changed = true;
                                    }
                                }
                                custom_sleep_ms = Some(if video_speed <= 0.0 { 10 } else { 20 });
                                let sec = ts_ms / 1000;
                                let lbl = if is_en {
                                    format!("VIDEO · {} ({:02}:{:02})", video_label, sec / 60, sec % 60)
                                } else {
                                    format!("ВИДЕО · {} ({:02}:{:02})", video_label, sec / 60, sec % 60)
                                };
                                ("video".to_string(), lbl, ts_ms)
                            }
                            VideoFrameRead::Eof => {
                                video = None;
                                video_finished = true;
                                video_error = None;
                                force_push = true;
                                logger.line(&format!(
                                    "VIDEO_DONE file={video_label} events={} teams={}",
                                    tracker.events.len(),
                                    tracker.build_teams(video_clock_ms).len()
                                ));
                                custom_sleep_ms = Some(120);
                                let lbl = if is_en {
                                    format!("VIDEO FINISHED · {}", video_label)
                                } else {
                                    format!("ВИДЕО ЗАВЕРШЕНО · {}", video_label)
                                };
                                ("waiting".to_string(), lbl, video_clock_ms)
                            }
                            VideoFrameRead::Error(err) => {
                                video = None;
                                video_finished = true;
                                video_error = Some(err.clone());
                                force_push = true;
                                logger.line(&format!(
                                    "VIDEO_ERR file={video_label} err={err} events={} teams={}",
                                    tracker.events.len(),
                                    tracker.build_teams(video_clock_ms).len()
                                ));
                                let _ = proxy.send_event(UserEvent::Toast(ToastNotice::error(
                                    "video_error",
                                    err,
                                )));
                                custom_sleep_ms = Some(120);
                                let lbl = if is_en {
                                    format!("VIDEO ERROR · {}", video_label)
                                } else {
                                    format!("ОШИБКА ВИДЕО · {}", video_label)
                                };
                                ("error".to_string(), lbl, video_clock_ms)
                            }
                        }
                    }
                } else {
                    custom_sleep_ms = Some(120);
                    if video_error.is_some() {
                        let lbl = if is_en {
                            format!("VIDEO ERROR · {}", video_label)
                        } else {
                            format!("ОШИБКА ВИДЕО · {}", video_label)
                        };
                        ("error".to_string(), lbl, video_clock_ms)
                    } else {
                        let lbl = if is_en {
                            format!("VIDEO FINISHED · {}", video_label)
                        } else {
                            format!("ВИДЕО ЗАВЕРШЕНО · {}", video_label)
                        };
                        ("waiting".to_string(), lbl, video_clock_ms)
                    }
                }
            }
            _ => {
                let now_ms = now_unix_ms();
                let mon_num = capturer.active_monitor_index() + 1;
                if monitor_paused {
                    custom_sleep_ms = Some(120);
                    let lbl = if is_en {
                        format!("PAUSED · Monitor {mon_num}")
                    } else {
                        format!("ПАУЗА · Монитор {mon_num}")
                    };
                    ("paused".to_string(), lbl, now_ms)
                } else {
                    let (step_changed, step_toast) = process_live_capture_step(
                        &mut capturer,
                        &mut parser,
                        &mut tracker,
                        &icons,
                        &ocr,
                        &settings,
                        &base_dir,
                        &archive_dir,
                        &mut pending_session,
                        &mut unsaved_archive_backups,
                        &mut last_live_hud_scan,
                        &mut last_alive_scan,
                        &mut last_match_id_scan,
                        &mut frames_since_stats,
                        &mut parse_us_since_stats,
                        now_ms,
                        &mut logger,
                    );
                    if step_changed {
                        changed = true;
                    }
                    if let Some(t) = step_toast {
                        let _ = proxy.send_event(UserEvent::Toast(t));
                    }
                    let lbl = if is_en {
                        format!("LIVE · Monitor {mon_num}")
                    } else {
                        format!("LIVE · Монитор {mon_num}")
                    };
                    ("live".to_string(), lbl, now_ms)
                }
            }
        };

        if mode != "video" {
            let buffering_proposed = tracker.proposed_match.is_some();
            session_dirty |= changed;
            if !buffering_proposed {
                archive_dirty |= changed;
            }
            // Even an unchanged kill or finish gains badge votes for crash recovery.
            // Only knocks need their visibility extended in the canonical archive,
            // and never rewrite Match A's archive while Match B is buffered in proposed_match.
            let capture_tracker = tracker.capture_match();
            for event in capture_tracker.events.iter().rev().take(40) {
                if event.last_seen_ms == Some(logical_now_ms) {
                    session_dirty = true;
                    if !buffering_proposed {
                        archive_dirty |= event.action == "knock";
                    }
                }
            }
        }
        if mode != "video"
            && session_dirty
            && !unsaved_archive_backups.memory_only
            && last_session_save.elapsed() >= Duration::from_secs(4)
        {
            match save_recovery_state(&base_dir, &tracker, pending_session.as_ref()) {
                Ok(()) => session_dirty = false,
                Err(e) => logger.line(&format!("SESSION_SAVE_ERR {e}")),
            }
            last_session_save = Instant::now();
        }
        if (!unsaved_archive_backups.loaded || !unsaved_archive_backups.records.is_empty())
            && last_archive_retry.elapsed() >= Duration::from_secs(15)
        {
            flush_archive_backups(&base_dir, &archive_dir, &mut unsaved_archive_backups, &mut logger);
            if preserve_stale_session_file
                && !unsaved_archive_backups.memory_only
                && unsaved_archive_backups.records.is_empty()
            {
                let live_ref = live_tracker.as_ref().unwrap_or(&tracker);
                if pending_session.is_none()
                    && live_ref.events.is_empty()
                    && live_ref.proposed_match.is_none()
                {
                    let _ = clear_session_state(&base_dir);
                }
                preserve_stale_session_file = false;
            }
            last_archive_retry = Instant::now();
        }
        if mode != "video"
            && pending_session.is_none()
            && archive_dirty
            && settings.archive_matches_enabled
            && !tracker.events.is_empty()
            && last_archive_save.elapsed() >= Duration::from_secs(15)
        {
            match save_match_record(&archive_dir, &mut tracker, logical_now_ms) {
                Ok(saved) => {
                    sync_saved_archive_key(&mut tracker, &saved);
                    archive_dirty = false;
                }
                Err(e) => {
                    logger.line(&format!("ARCHIVE_SAVE_ERR {e}"));
                    let should_notify = last_archive_err_toast
                        .map(|t| t.elapsed() >= Duration::from_secs(60))
                        .unwrap_or(true);
                    if should_notify {
                        last_archive_err_toast = Some(Instant::now());
                        let _ = proxy
                            .send_event(UserEvent::Toast(ToastNotice::error("archive_error", e)));
                    }
                }
            }
            last_archive_save = Instant::now();
        }

        let status_changed = status_kind != last_status_kind || status_label != last_status_label;
        if status_changed && mode != "video" {
            logger.line(&format!("STATE: {} ({})", status_label, status_kind));
        }

        if last_stats_log.elapsed() >= Duration::from_secs(30) && frames_since_stats > 0 {
            let avg_ms = (parse_us_since_stats as f64 / frames_since_stats as f64) / 1000.0;
            logger.line(&format!(
                "STATS frames={} avg_parse_ms={:.2} ocr_total={} ocr_cached={} events={}",
                frames_since_stats,
                avg_ms,
                parser.ocr_calls_total,
                parser.ocr_skipped_cached,
                tracker.events.len()
            ));
            frames_since_stats = 0;
            parse_us_since_stats = 0;
            last_stats_log = Instant::now();
        }

        let ocr_counters_changed = parser.ocr_calls_total != last_pushed_ocr_calls
            || parser.ocr_skipped_cached != last_pushed_ocr_skipped;
        let has_active_knocks = tracker.has_active_knocks(logical_now_ms);
        if had_active_knocks && !has_active_knocks {
            force_push = true;
        }
        let fast_tick_needed =
            (mode == "video" && !video_paused && !video_finished) || has_active_knocks;
        let periodic = (fast_tick_needed && elapsed_at_least(last_push, Duration::from_secs(1)))
            || (ocr_counters_changed && elapsed_at_least(last_push, Duration::from_secs(5)));

        if force_push || changed || status_changed || periodic {
            last_status_kind = status_kind.clone();
            last_status_label = status_label.clone();
            last_push = Some(Instant::now());
            last_pushed_ocr_calls = parser.ocr_calls_total;
            last_pushed_ocr_skipped = parser.ocr_skipped_cached;
            had_active_knocks = has_active_knocks;
            let video_ui = if mode == "video" && video_path.is_some() {
                Some(VideoUiState {
                    file: video_label.clone(),
                    paused: video_paused,
                    finished: video_finished,
                    pos_sec: video_clock_ms / 1000,
                    speed: video_speed,
                })
            } else {
                None
            };
            let mut snap = tracker.snapshot(
                &mode,
                &status_kind,
                &status_label,
                monitor_paused,
                video_ui,
                parser.ocr_calls_total,
                parser.ocr_skipped_cached,
                &capturer.backend_summary(is_en),
                &archive_dir.to_string_lossy(),
                hotkeys.status(),
                has_ffmpeg,
                icons.weapon_count(),
                roi_preview_seq,
                roi_preview_lobby,
                capturer.monitors(),
                capturer.active_monitor_index(),
                settings_rev,
                &settings,
                logical_now_ms,
            );
            snap.ppocr_active = ocr.ppocr_active();
            lists.apply_with_my_nick(
                &mut snap.teams,
                &mut snap.events,
                &mut snap.own_roster,
                snap.feed_teams.as_deref_mut(),
                snap.my_nick.as_mut(),
            );
            let _ = proxy.send_event(UserEvent::Snapshot(Box::new(snap)));
        }

        // Accurate FPS pacing via recv_timeout so Shutdown & UI commands wake the worker immediately
        let target_ms = (1000 / settings.capture_fps.clamp(1, 10) as u64).max(120);
        let sleep_ms = match custom_sleep_ms {
            Some(ms) => ms,
            None => target_ms
                .saturating_sub(loop_start.elapsed().as_millis() as u64)
                .max(15),
        };
        match cmd_rx.recv_timeout(Duration::from_millis(sleep_ms)) {
            Ok(cmd) => queued_cmds.push(cmd),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                flush_worker_state_on_shutdown(
                    &settings,
                    &base_dir,
                    &archive_dir,
                    live_tracker.as_mut().unwrap_or(&mut tracker),
                    pending_session.as_ref(),
                    &mut unsaved_archive_backups,
                    &mut logger,
                );
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::match_store::find_archived_match;
    use crate::icons::StatusKind;
    use crate::parser::{MatchWatermark, ParsedRow};

    fn make_row(atk_team: u8, atk: &str, vic_team: u8, vic: &str) -> ParsedRow {
        ParsedRow {
            row_slot: 0,
            attacker_color: None,
            victim_color: [0; 3],
            attacker_team: Some(atk_team),
            attacker_name: Some(atk.into()),
            victim_team: vic_team,
            victim_name: vic.into(),
            action: StatusKind::Kill,
            headshot: false,
            weapon_name: Some("M416".into()),
            weapon_icon: None,
            weapon_score: 0.85,
            is_cause_only: false,
            attacker_width_px: 60,
            victim_width_px: 60,
            consensus_verified: false,
            cached_attack: false,
        }
    }

    fn wm(id: &str) -> MatchWatermark {
        MatchWatermark {
            player_nick: Some("LocalHero".into()),
            game_version: "34.1.1.25".into(),
            match_id: id.into(),
        }
    }

    #[test]
    fn manual_reset_same_match_id_preserves_previous_archive() {
        let root = std::env::temp_dir().join(format!(
            "pubg_matchlog_reset_key_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&root);
        let archive_dir = root.join("matches");
        fs::create_dir_all(&archive_dir).unwrap();

        let settings = AppSettings {
            archive_matches_enabled: true,
            ..AppSettings::default()
        };
        let mut tracker = MatchTracker::new(2);
        let mut parser = FrameParser::new();
        let mut pending_session = None;
        let mut unsaved_backup = ArchiveBackups::default();
        let mut logger = DebugLogger::new(&root, false, false);

        // Bind c5f84c and archive 1st event
        handle_match_watermark(
            &mut tracker,
            &mut parser,
            &settings,
            &root,
            &archive_dir,
            &mut pending_session,
            &mut unsaved_backup,
            true,
            1_000,
            wm("c5f84c"),
            &mut logger,
        );
        handle_match_watermark(
            &mut tracker,
            &mut parser,
            &settings,
            &root,
            &archive_dir,
            &mut pending_session,
            &mut unsaved_backup,
            true,
            2_000,
            wm("c5f84c"),
            &mut logger,
        );
        let r1 = make_row(1, "LocalHero", 5, "FirstVictim");
        tracker.ingest_frame(std::slice::from_ref(&r1), 3_000);
        tracker.ingest_frame(&[r1], 3_250);
        let orig_path = save_match_record(&archive_dir, &mut tracker, 3_250).unwrap();

        // Simulate user manual reset while c5f84c is still on screen
        let reset_from = tracker.current_match_id.clone();
        tracker.reset();
        tracker.reset_from = reset_from;

        // Restart with a new event before the watermark is readable again.
        let r2 = make_row(1, "LocalHero", 9, "SecondVictim");
        tracker.ingest_frame(std::slice::from_ref(&r2), 4_000);
        tracker.ingest_frame(&[r2], 4_250);
        save_session_state(&root, &tracker).unwrap();
        tracker = MatchTracker::new(2);
        (pending_session, _) = restore_startup_session(
            &root, &archive_dir, &settings, &mut tracker, &mut unsaved_backup, &mut logger, now_unix_secs(),
        );

        // c5f84c re-binds after 2 reads -> must get a distinct archive_key
        handle_match_watermark(
            &mut tracker,
            &mut parser,
            &settings,
            &root,
            &archive_dir,
            &mut pending_session,
            &mut unsaved_backup,
            true,
            5_000,
            wm("c5f84c"),
            &mut logger,
        );
        handle_match_watermark(
            &mut tracker,
            &mut parser,
            &settings,
            &root,
            &archive_dir,
            &mut pending_session,
            &mut unsaved_backup,
            true,
            6_000,
            wm("c5f84c"),
            &mut logger,
        );
        assert_eq!(tracker.current_match_id.as_deref(), Some("c5f84c"));
        assert!(tracker
            .archive_key
            .as_deref()
            .is_some_and(|k| k.starts_with("c5f84c_r")));

        let post_path = save_match_record(&archive_dir, &mut tracker, 7_250).unwrap();

        assert_ne!(orig_path, post_path);
        let orig_rec: MatchRecord =
            serde_json::from_str(&fs::read_to_string(&orig_path).unwrap()).unwrap();
        let post_rec: MatchRecord =
            serde_json::from_str(&fs::read_to_string(&post_path).unwrap()).unwrap();
        assert_eq!(orig_rec.events.len(), 1);
        assert_eq!(orig_rec.events[0].victim_name, "FirstVictim");
        assert_eq!(post_rec.events.len(), 1);
        assert_eq!(post_rec.events[0].victim_name, "SecondVictim");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn archive_errors_queue_both_matches_across_restart() {
        let root = std::env::temp_dir().join(format!(
            "pubg_matchlog_err_preserve_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        // Point archive_dir at a regular file so create_dir_all fails deterministically
        let blocked_archive = root.join("not_a_dir");
        fs::write(&blocked_archive, "blocker").unwrap();

        let settings = AppSettings {
            archive_matches_enabled: true,
            match_id_reset_mode: "auto".into(),
            ..AppSettings::default()
        };
        let mut tracker = MatchTracker::new(2);
        tracker.current_match_id = Some("aaa111".into());
        tracker.started_at_unix = Some(now_unix_secs());
        let r1 = make_row(1, "LocalHero", 5, "SavedVictim");
        tracker.set_detected_my_nick("LocalHero");
        tracker.ingest_frame(std::slice::from_ref(&r1), 1_000);
        tracker.ingest_frame(&[r1], 1_250);
        for (i, val) in [1, 1, 96, 96, 95, 93].into_iter().enumerate() {
            tracker.observe_hud(Some(val), None, i as u64 * 1200);
        }

        let mut parser = FrameParser::new();
        let mut pending_session = None;
        let mut unsaved_backup = ArchiveBackups::default();
        let mut logger = DebugLogger::new(&root, false, false);

        // Two reads of next match bbb222 trigger NewMatch while archive_dir is broken
        handle_match_watermark(
            &mut tracker,
            &mut parser,
            &settings,
            &root,
            &blocked_archive,
            &mut pending_session,
            &mut unsaved_backup,
            true,
            5_000,
            wm("bbb222"),
            &mut logger,
        );
        let (_, toast) = handle_match_watermark(
            &mut tracker,
            &mut parser,
            &settings,
            &root,
            &blocked_archive,
            &mut pending_session,
            &mut unsaved_backup,
            true,
            6_000,
            wm("bbb222"),
            &mut logger,
        );

        assert_eq!(toast.as_ref().map(|t| t.code.as_str()), Some("archive_error"));
        let previous = unsaved_backup.find("aaa111").unwrap();
        assert_eq!(previous.outcome, "win");
        assert_eq!(previous.max_hud_alive, Some(1));
        assert_eq!(tracker.hud_alive, Some(93));
        assert_eq!(tracker.max_hud_alive, Some(96));
        let row = make_row(1, "LocalHero", 6, "OtherVictim");
        tracker.ingest_frame(std::slice::from_ref(&row), 7_000);
        tracker.ingest_frame(&[row], 7_250);
        for ts in [8_000, 9_000] {
            handle_match_watermark(
                &mut tracker, &mut parser, &settings, &root, &blocked_archive,
                &mut pending_session, &mut unsaved_backup,
                true, ts, wm("ccc333"), &mut logger,
            );
        }
        let current = load_session_state(&root).unwrap();
        assert_eq!(current.match_id.as_deref(), Some("ccc333"));

        // Reload the durable queue before retrying, as after restarting the application.
        let mut reloaded = ArchiveBackups::default();
        reloaded.load(&root).unwrap();
        assert_eq!(reloaded.records.len(), 2);
        let good_archive = root.join("good_matches");
        flush_archive_backups(&root, &good_archive, &mut reloaded, &mut logger);
        assert!(reloaded.records.is_empty());
        assert!(load_archive_backups(&root).unwrap().is_empty());
        for (id, victim) in [("aaa111", "SavedVictim"), ("bbb222", "OtherVictim")] {
            let archived = find_archived_match(&good_archive, id).unwrap();
            assert_eq!(archived.events.len(), 1);
            assert_eq!(archived.events[0].victim_name, victim);
        }

        for ts in [10_000, 11_000] {
            handle_match_watermark(
                &mut tracker, &mut parser, &settings, &root, &blocked_archive,
                &mut pending_session, &mut unsaved_backup,
                true, ts, wm("aaa111"), &mut logger,
            );
        }
        assert_eq!(tracker.events.len(), 1);
        assert_eq!(tracker.events[0].victim_name, "SavedVictim");
        let row = make_row(1, "LocalHero", 7, "RevisitedVictim");
        tracker.ingest_frame(std::slice::from_ref(&row), 12_000);
        tracker.ingest_frame(&[row], 12_250);
        for ts in [13_000, 14_000] {
            handle_match_watermark(
                &mut tracker, &mut parser, &settings, &root, &blocked_archive,
                &mut pending_session, &mut unsaved_backup,
                true, ts, wm("ccc333"), &mut logger,
            );
        }
        flush_archive_backups(&root, &good_archive, &mut unsaved_backup, &mut logger);
        let archived = find_archived_match(&good_archive, "aaa111").unwrap();
        assert_eq!(archived.events.len(), 2);
        assert_eq!(archived.events[1].victim_name, "RevisitedVictim");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn overlapping_archive_snapshots_keep_events_and_later_headshots() {
        let mut tracker = MatchTracker::new(2);
        tracker.current_match_id = Some("aaa111".into());
        let row = make_row(1, "LocalHero", 5, "FirstVictim");
        tracker.ingest_frame(std::slice::from_ref(&row), 1_000);
        tracker.ingest_frame(&[row], 1_250);
        let mut older = build_match_record(&tracker, 1_250, None);
        let seed = older.events[0].clone();
        older.events = (1..=41).map(|id| {
            let mut event = seed.clone();
            event.id = id;
            event.at_ms = id * 61_000;
            event
        }).collect();
        let mut resumed = MatchTracker::new(2);
        resumed.restore_from_record(&older);
        resumed.restore_from_record(&older);
        assert_eq!(resumed.events.len(), 41);
        let mut recent = older.clone();
        recent.events.remove(0);
        recent.events[0].headshot = true;
        let merged = merge_archive_records(&older, &recent);
        assert_eq!(merged.events.len(), 41);
        assert!(merged.events[1].headshot);
    }

    #[test]
    fn archive_replay_survives_locked_queue_and_one_unwritable_target() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = std::env::temp_dir().join(format!(
            "pubg_matchlog_locked_queue_{}_{}", std::process::id(), now_unix_secs()
        ));
        let archive = root.join("matches");
        fs::create_dir_all(&root).unwrap();
        let settings = AppSettings {
            archive_matches_enabled: true,
            match_id_reset_mode: "auto".into(),
            ..AppSettings::default()
        };
        fs::write(&archive, "offline").unwrap();
        let mut tracker = MatchTracker::new(2);
        tracker.current_match_id = Some("aaa111".into());
        let row = make_row(2, "LocalHero", 5, "FirstVictim");
        tracker.ingest_frame(std::slice::from_ref(&row), 1_000);
        tracker.ingest_frame(&[row], 1_250);

        let mut logger = DebugLogger::new(&root, false, false);
        flush_worker_state_on_shutdown(
            &settings, &root, &archive, &mut tracker, None, &mut ArchiveBackups::default(), &mut logger,
        );
        let first = load_archive_backups(&root).unwrap().pop().unwrap();
        assert_eq!(first.match_id, "aaa111");

        let lock = fs::OpenOptions::new().read(true).share_mode(0)
            .open(root.join("unsaved_archive_backup.json")).unwrap();
        let mut restarted = ArchiveBackups::default();
        flush_archive_backups(&root, &archive, &mut restarted, &mut logger);
        assert!(!restarted.loaded);
        // The archive and the queue are both blocked during a confirmed match transition.
        tracker.current_match_id = Some("bbb222".into());
        let mut parser = FrameParser::new();
        for ts in [3_000, 4_000] {
            handle_match_watermark(
                &mut tracker, &mut parser, &settings, &root, &archive, &mut None,
                &mut restarted, true, ts, wm("ccc333"), &mut logger,
            );
        }
        assert_eq!(tracker.current_match_id.as_deref(), Some("ccc333"));
        assert!(tracker.events.is_empty());
        assert_eq!(restarted.records[0].match_id, "bbb222");
        assert_eq!(crate::match_store::load_all_matches(&root.join("pending_matches")).len(), 1);
        restarted = ArchiveBackups::default();
        drop(lock);

        fs::remove_file(&archive).unwrap();
        let blocked = crate::match_store::match_record_path(&archive, &first.date, &first.match_id);
        fs::create_dir_all(&blocked).unwrap();
        flush_archive_backups(&root, &archive, &mut restarted, &mut logger);
        assert!(find_archived_match(&archive, "bbb222").is_some());
        assert_eq!(load_archive_backups(&root).unwrap()[0].match_id, "aaa111");

        fs::remove_dir(&blocked).unwrap();
        flush_archive_backups(&root, &archive, &mut restarted, &mut logger);
        assert!(find_archived_match(&archive, "aaa111").is_some());
        assert!(load_archive_backups(&root).unwrap().is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shutdown_flush_writes_session_and_archive_before_return() {
        let root = std::env::temp_dir().join(format!(
            "pubg_matchlog_shutdown_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&root);
        let archive_dir = root.join("matches");
        fs::create_dir_all(&root).unwrap();

        let settings = AppSettings {
            archive_matches_enabled: true,
            ..AppSettings::default()
        };
        let mut tracker = MatchTracker::new(2);
        tracker.current_match_id = Some("def456".into());
        tracker.started_at_unix = Some(now_unix_secs());
        let r1 = make_row(2, "LocalHero", 8, "ExitVictim");
        tracker.ingest_frame(std::slice::from_ref(&r1), 1_000);
        tracker.ingest_frame(&[r1], 1_250);

        let mut unsaved_backup = ArchiveBackups::default();
        let mut logger = DebugLogger::new(&root, false, false);
        flush_worker_state_on_shutdown(
            &settings,
            &root,
            &archive_dir,
            &mut tracker,
            None,
            &mut unsaved_backup,
            &mut logger,
        );

        let sess = load_session_state(&root).unwrap();
        assert_eq!(sess.events.len(), 1);
        let r2 = make_row(2, "LocalHero", 9, "PendingVictim");
        let mut unbound = MatchTracker::new(2);
        unbound.ingest_frame(std::slice::from_ref(&r2), 3_000);
        unbound.ingest_frame(&[r2], 3_250);
        flush_worker_state_on_shutdown(
            &settings, &root, &archive_dir, &mut unbound, Some(&sess), &mut unsaved_backup, &mut logger,
        );
        let preserved = load_session_state(&root).unwrap();
        assert_eq!(preserved.match_id, sess.match_id);
        assert_eq!(preserved.events[0].victim_name, "ExitVictim");
        let mut restarted = MatchTracker::new(2);
        restarted.restore_from_session(preserved.unbound.as_deref().unwrap());
        restarted.restore_from_session(&preserved);
        assert_eq!(restarted.events.len(), 2);
        assert!(restarted.events.iter().any(|e| e.victim_name == "PendingVictim"));
        let rec = find_archived_match(&archive_dir, "def456").unwrap();
        assert_eq!(rec.events.len(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn icon_protocol_path_blocks_traversal_and_absolute_paths() {
        let root = std::env::temp_dir().join(format!(
            "pubg_matchlog_proto_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&root);
        let icons = root.join("icons");
        fs::create_dir_all(icons.join("killfeed")).unwrap();
        let valid_png = icons.join("killfeed").join("Headshot.png");
        fs::write(&valid_png, b"png").unwrap();
        let secret_txt = root.join("secret.png");
        fs::write(&secret_txt, b"secret").unwrap();

        assert!(resolve_safe_icon_path(&icons, "killfeed/Headshot.png").is_some());
        assert!(resolve_safe_icon_path(&icons, "../secret.png").is_none());
        assert!(resolve_safe_icon_path(&icons, "/Windows/win.ini").is_none());
        assert!(resolve_safe_icon_path(&icons, "C:/Windows/win.ini").is_none());
        assert!(resolve_safe_icon_path(&icons, r"killfeed\Headshot.png").is_none());
        assert!(resolve_safe_icon_path(&icons, "killfeed/Headshot.txt").is_none());
        assert!(resolve_safe_icon_path(&icons, "").is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn external_url_validator_rejects_shell_and_whitespace() {
        assert!(is_safe_external_url("https://github.com/numbereleven-a/PUBG-MatchLog"));
        assert!(is_safe_external_url("https://github.com/numbereleven-a/PUBG-MatchLog/releases/latest"));
        assert!(is_safe_external_url("https://boosty.to/numbereleven"));
        assert!(!is_safe_external_url("https://boosty.to/example"));
        assert!(!is_safe_external_url("https://t.me/foo"));
        assert!(!is_safe_external_url("https://t.me/foo %COMSPEC%"));
        assert!(!is_safe_external_url("https://t.me/foo%20bar"));
        assert!(!is_safe_external_url("https://evil.example.com/"));
        assert!(!is_safe_external_url(
            "https://github.com/numbereleven-a/PUBG-MatchLog/../../other/repo"
        ));
        assert!(!is_safe_external_url("https://t.me/foo\\bar"));
    }

    #[test]
    fn manual_reset_mode_binds_id_ignores_hamming_glitches_and_prompts_without_wiping() {
        let root = std::env::temp_dir().join(format!(
            "pubg_matchlog_manual_mid_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&root);
        let archive_dir = root.join("matches");
        fs::create_dir_all(&root).unwrap();
        let settings = AppSettings {
            match_id_reset_mode: "manual".into(),
            archive_matches_enabled: true,
            ..AppSettings::default()
        };
        let mut tracker = MatchTracker::new(2);
        let mut parser = FrameParser::new();
        let mut pending_session = None;
        let mut unsaved_backup = ArchiveBackups::default();
        let mut logger = DebugLogger::new(&root, false, false);

        // 1. First Match ID always binds after 2 reads even in manual reset mode
        for ts in [1_000, 2_000] {
            handle_match_watermark(
                &mut tracker, &mut parser, &settings, &root, &archive_dir,
                &mut pending_session, &mut unsaved_backup,
                true, ts, wm("c5f84c"), &mut logger,
            );
        }
        assert_eq!(tracker.current_match_id.as_deref(), Some("c5f84c"));
        let r1 = make_row(1, "LocalHero", 5, "AlphaTarget");
        tracker.ingest_frame(std::slice::from_ref(&r1), 3_000);
        tracker.ingest_frame(&[r1], 3_250);
        tracker.hud_alive = Some(40);
        tracker.min_hud_alive = Some(40);

        // 2. 1-2 char static-background OCR glitches (Hamming <= 2) must be ignored completely
        for ts in [5_000, 6_000, 7_000] {
            handle_match_watermark(
                &mut tracker, &mut parser, &settings, &root, &archive_dir,
                &mut pending_session, &mut unsaved_backup,
                true, ts, wm("c5f84e"), &mut logger,
            );
        }
        assert_eq!(tracker.proposed_id(), None);
        assert_eq!(tracker.events.len(), 1);

        // 3. Genuinely different Match ID (Hamming >= 3) after 2 reads flags alert WITHOUT wiping events
        for ts in [9_000, 10_000] {
            handle_match_watermark(
                &mut tracker, &mut parser, &settings, &root, &archive_dir,
                &mut pending_session, &mut unsaved_backup,
                true, ts, wm("quvz7x"), &mut logger,
            );
        }
        assert_eq!(tracker.current_match_id.as_deref(), Some("c5f84c"));
        assert_eq!(tracker.proposed_id(), Some("quvz7x"));
        assert_eq!(tracker.events.len(), 1);

        let next_row = make_row(9, "SecondPlayer", 12, "NewVictim");
        tracker.ingest_frame(std::slice::from_ref(&next_row), 10_250);
        tracker.ingest_frame(&[next_row], 10_500);
        save_session_state(&root, &tracker).unwrap();
        let checkpoint = load_session_state(&root).unwrap();
        let mut dismissed = MatchTracker::new(2);
        dismissed.restore_from_session(&checkpoint);
        dismissed.keep_current_match();
        assert_eq!(dismissed.current_match_id.as_deref(), Some("c5f84c"));
        assert_eq!(dismissed.events.len(), 2);

        tracker = MatchTracker::new(2);
        tracker.restore_from_session(&checkpoint);
        assert_eq!(tracker.proposed_id(), Some("quvz7x"));
        // 4. Accepting the prompt archives previous match and switches cleanly to the new Match ID
        apply_switch_to_new_match(
            &mut tracker, &mut parser, &settings, &root, &archive_dir,
            &mut pending_session, &mut unsaved_backup,
            true, 11_000, "c5f84c", "quvz7x", Some("LocalHero".into()), &mut logger,
        );
        assert_eq!(tracker.current_match_id.as_deref(), Some("quvz7x"));
        assert_eq!(tracker.proposed_id(), None);
        assert_eq!(tracker.events.len(), 1);
        assert_eq!(tracker.events[0].victim_name, "NewVictim");
        let archived = find_archived_match(&archive_dir, "c5f84c").unwrap();
        assert_eq!(archived.events.len(), 1);
        assert_eq!(archived.events[0].victim_name, "AlphaTarget");

        // 5. A confirmed ALIVE jump allows a nearby ID, but belongs to the candidate.
        for (i, val) in [12, 12, 94, 94].into_iter().enumerate() {
            tracker.observe_hud(Some(val), None, 11000 + i as u64 * 1200);
        }
        for ts in [15_000, 16_000] {
            handle_match_watermark(
                &mut tracker, &mut parser, &settings, &root, &archive_dir,
                &mut pending_session, &mut unsaved_backup,
                true, ts, wm("quvz7y"), &mut logger,
            );
            if ts == 15_000 {
                assert_eq!(tracker.proposed_id(), None);
                let first = make_row(22, "OrangeLeaf", 9, "LocalHero");
                tracker.ingest_frame(std::slice::from_ref(&first), ts + 250);
                tracker.ingest_frame(&[first], ts + 500);
            }
        }
        assert_eq!(tracker.events.len(), 1);
        assert_eq!(tracker.capture_match().events.len(), 1);
        assert_eq!(tracker.proposed_id(), Some("quvz7y"));
        assert_eq!(tracker.hud_alive, Some(12));
        assert_eq!(tracker.proposed_match.as_ref().unwrap().hud_alive, Some(94));
        tracker.keep_current_match();
        assert_eq!(tracker.hud_alive, Some(94));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn archive_backups_insert_orders_by_timestamp_and_clears_memory_only() {
        let root = std::env::temp_dir().join(format!(
            "pubg_matchlog_bk_order_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let mut t = MatchTracker::new(2);
        t.current_match_id = Some("abc123".into());
        t.started_at_unix = Some(1_700_000_000);
        let r1 = make_row(1, "LocalHero", 5, "EnemyOne");
        t.ingest_frame(std::slice::from_ref(&r1), 1_000);
        t.ingest_frame(&[r1], 1_250);

        let mut older = build_match_record(&t, 1_250, None);
        older.updated_at_unix = 1_700_000_100;
        older.events[0].headshot = false;
        older.duration_secs = 120;

        let mut newer = older.clone();
        newer.updated_at_unix = 1_700_000_200;
        newer.events[0].headshot = true;
        newer.duration_secs = 90;

        let mut backups = ArchiveBackups {
            records: Vec::new(),
            loaded: true,
            memory_only: true,
        };
        backups.insert(newer);
        // Inserting an older snapshot after a newer one must not overwrite newer fields
        queue_archive_backup(&root, &mut backups, older).unwrap();
        assert!(!backups.memory_only);
        assert_eq!(backups.records.len(), 1);
        assert!(backups.records[0].events[0].headshot);
        assert_eq!(backups.records[0].duration_secs, 120);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn save_recovery_state_omits_empty_unbound_and_pending_duration_keeps_event_span() {
        let root = std::env::temp_dir().join(format!(
            "pubg_matchlog_empty_unbound_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&root);
        let archive_dir = root.join("matches");
        fs::create_dir_all(&root).unwrap();

        let mut prev = MatchTracker::new(2);
        prev.current_match_id = Some("abc123".into());
        prev.started_at_unix = Some(1_700_000_000);
        let r1 = make_row(1, "LocalHero", 5, "AlphaEnemy");
        let r2 = make_row(1, "LocalHero", 6, "BravoEnemy");
        prev.ingest_frame(std::slice::from_ref(&r1), 1_700_000_000_000);
        prev.ingest_frame(&[r1], 1_700_000_000_250);
        prev.ingest_frame(std::slice::from_ref(&r2), 1_700_000_600_000);
        prev.ingest_frame(&[r2], 1_700_000_600_250);
        save_session_state(&root, &prev).unwrap();

        let mut pending = load_session_state(&root).unwrap();
        pending.updated_at_unix = pending.started_at_unix; // simulate clock rollback

        // Saving recovery state while live tracker has 0 events must NOT persist an empty unbound block
        let mut empty_live = MatchTracker::new(2);
        empty_live.hud_alive = Some(88);
        save_recovery_state(&root, &empty_live, Some(&pending)).unwrap();
        let reloaded = load_session_state(&root).unwrap();
        assert!(reloaded.unbound.is_none());

        // Archiving superseded pending session must still preserve full event span duration (600s)
        let mut backups = ArchiveBackups::default();
        let mut logger = DebugLogger::new(&root, false, false);
        assert!(archive_superseded_pending_session(
            &pending,
            &root,
            &archive_dir,
            &mut backups,
            &mut logger
        )
        .is_none());
        assert_eq!(backups.records.len(), 1);
        assert_eq!(backups.records[0].duration_secs, 600);

        let mut target = backups.records[0].target();
        assert!(live_tracker_matches_deleted(&prev, &target));
        assert!(!live_tracker_matches_deleted(&empty_live, &target));
        target.match_id = "zzz999".into();
        assert!(!live_tracker_matches_deleted(&prev, &target));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn manual_reset_keeps_rounds_separate_until_acceptance() {
        let root = std::env::temp_dir().join(format!(
            "pubg_matchlog_3rd_match_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&root);
        let archive_dir = root.join("matches");
        fs::create_dir_all(&root).unwrap();

        let settings = AppSettings {
            match_id_reset_mode: "manual".into(),
            archive_matches_enabled: false,
            ..AppSettings::default()
        };
        let mut tracker = MatchTracker::new(2);
        let mut parser = FrameParser::new();
        let mut pending_session = None;
        let mut unsaved_backup = ArchiveBackups::default();
        let mut logger = DebugLogger::new(&root, false, false);
        let wm = |id: &str| MatchWatermark {
            player_nick: Some("LocalHero".into()),
            game_version: "2612.1.1.47".into(),
            match_id: id.into(),
        };

        // Match A
        for ts in [1_000, 2_000] {
            handle_match_watermark(
                &mut tracker, &mut parser, &settings, &root, &archive_dir,
                &mut pending_session, &mut unsaved_backup,
                true, ts, wm("aaa111"), &mut logger,
            );
        }
        let ra = make_row(1, "LocalHero", 5, "VictimA");
        tracker.ingest_frame(std::slice::from_ref(&ra), 2_250);
        tracker.ingest_frame(&[ra], 2_500);

        // Match B proposed with its own event (not accepted by user)
        for ts in [5_000, 6_000] {
            handle_match_watermark(
                &mut tracker, &mut parser, &settings, &root, &archive_dir,
                &mut pending_session, &mut unsaved_backup,
                true, ts, wm("bbb222"), &mut logger,
            );
        }
        let rb = make_row(1, "LocalHero", 7, "VictimB");
        tracker.ingest_frame(std::slice::from_ref(&rb), 6_250);
        tracker.ingest_frame(&[rb], 6_500);

        for ts in [7_000, 8_000] {
            handle_match_watermark(
                &mut tracker, &mut parser, &settings, &root, &archive_dir,
                &mut pending_session, &mut unsaved_backup,
                true, ts, wm("bbb223"), &mut logger,
            );
        }
        assert_eq!(tracker.capture_match().current_match_id.as_deref(), Some("bbb222"));
        for ts in [10_000, 11_000] {
            handle_match_watermark(
                &mut tracker, &mut parser, &settings, &root, &archive_dir,
                &mut pending_session, &mut unsaved_backup,
                true, ts, wm("ccc333"), &mut logger,
            );
        }
        // A single stale read must not fold the pending rounds into A.
        tracker.observe_match_id("aaa111");
        assert_eq!(tracker.proposed_id(), Some("bbb222"));
        // A confirmed return to the immediate parent retracts only the last prompt.
        for (ts, id) in [(11050, "bbb222"), (11100, "bbb222"), (11150, "ccc333"), (11200, "ccc333")] {
            handle_match_watermark(
                &mut tracker, &mut parser, &settings, &root, &archive_dir,
                &mut pending_session, &mut unsaved_backup,
                true, ts, wm(id), &mut logger,
            );
            if ts == 11100 {
                assert_eq!(tracker.capture_match().current_match_id.as_deref(), Some("bbb222"));
            }
        }
        let rc = make_row(2, "ThirdHero", 6, "VictimC");
        for at in [11_250, 11_500] {
            tracker.ingest_frame(std::slice::from_ref(&rc), at);
        }
        save_session_state(&root, &tracker).unwrap();
        tracker = MatchTracker::new(2);
        tracker.restore_from_session(&load_session_state(&root).unwrap());
        assert_eq!(tracker.current_match_id.as_deref(), Some("aaa111"));
        assert_eq!(tracker.events[0].victim_name, "VictimA");
        assert_eq!(tracker.proposed_id(), Some("bbb222"));
        assert_eq!(tracker.capture_match().events[0].victim_name, "VictimC");
        assert!(find_archived_match(&archive_dir, "aaa111").is_none());
        let settings = AppSettings { archive_matches_enabled: true, ..settings };
        apply_switch_to_new_match(
            &mut tracker, &mut parser, &settings, &root, &archive_dir,
            &mut pending_session, &mut unsaved_backup,
            true, 12_000, "aaa111", "bbb222", None, &mut logger,
        );
        assert_eq!(tracker.current_match_id.as_deref(), Some("bbb222"));
        assert_eq!(tracker.proposed_id(), Some("ccc333"));
        assert_eq!(tracker.events.len(), 1);
        assert_eq!(tracker.events[0].victim_name, "VictimB");
        let archived_a = find_archived_match(&archive_dir, "aaa111").expect("Match A must be archived");
        assert_eq!(archived_a.events.len(), 1);
        assert_eq!(archived_a.events[0].victim_name, "VictimA");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn video_watermark_does_not_wipe_live_pending_session_or_manual_reset_guard() {
        let root = std::env::temp_dir().join(format!(
            "pubg_matchlog_vod_live_guard_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let archive_dir = root.join("matches");
        fs::create_dir_all(&archive_dir).unwrap();
        let settings = AppSettings::default();
        let mut logger = DebugLogger::new(&root, false, false);
        let mut parser = FrameParser::new();
        let mut unsaved_backup = ArchiveBackups::default();

        // Live crashed session pending recovery + live manual-reset guard
        let mut live_t = MatchTracker::new(2);
        live_t.current_match_id = Some("aaa111".into());
        live_t.started_at_unix = Some(1_700_000_000);
        let mut pending_session = Some(crate::match_store::SessionState::from_tracker(&live_t));
        live_t.reset_from = Some("aaa111".to_string());

        // Now open a VOD and bind VOD match ID "vod999" (is_live_mode = false)
        let mut vod_t = MatchTracker::new(2);
        vod_t.use_absolute_ts = true;
        let row = make_row(1, "SilverOak", 2, "BlueFinch");
        for ts in [1_000, 1_250] {
            vod_t.ingest_frame(std::slice::from_ref(&row), ts);
        }
        let unbound = save_match_record(&archive_dir, &mut vod_t, 2_000).unwrap();
        let saved = crate::match_store::load_all_matches(&archive_dir).pop().unwrap();
        saved.target().set_outcome(&archive_dir, "win").unwrap();
        let wm_vod = crate::parser::MatchWatermark {
            player_nick: Some("VodStreamer".into()),
            game_version: "39.1".into(),
            match_id: "vod999".into(),
        };
        for ts in [5_000, 10_000] {
            handle_match_watermark(
                &mut vod_t,
                &mut parser,
                &settings,
                &root,
                &archive_dir,
                &mut pending_session,
                &mut unsaved_backup,
                false,
                ts,
                wm_vod.clone(),
                &mut logger,
            );
        }
        assert_eq!(vod_t.current_match_id.as_deref(), Some("vod999"));
        assert!(
            pending_session.as_ref().and_then(|s| s.match_id.as_deref()) == Some("aaa111"),
            "VOD playback must preserve live pending_session"
        );
        assert_eq!(
            live_t.reset_from.as_deref(),
            Some("aaa111"),
            "VOD playback must preserve live manually_reset_match_id"
        );
        finish_video_lobby_match(
            &archive_dir, &settings, &mut vod_t, &mut parser, 12_000, &mut logger,
        ).unwrap();
        assert!(!unbound.exists());
        let info = analytics_with_names(&archive_dir, 0, 0, &Default::default());
        assert_eq!((info.total_matches, info.total_events, info.wins), (1, 1, 1));
        assert_eq!(info.match_series[0].match_id, "vod999");
        assert!(info.match_series[0].from_video);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn video_switch_archives_before_replacing_the_tracker_and_can_retry() {
        let root = std::env::temp_dir().join(format!("matchlog_video_switch_{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        for mode in ["auto", "manual"] {
            let archive = root.join(mode);
            let settings = AppSettings {
                match_id_reset_mode: mode.into(), archive_matches_enabled: true, ..Default::default()
            };
            let mut parser = FrameParser::new();
            let mut logger = DebugLogger::new(&root, false, false);
            let mut tracker = MatchTracker::new(2);
            tracker.current_match_id = Some("abc123".into());
            tracker.use_absolute_ts = true;
            let row = make_row(1, "SilverOak", 2, "BlueFinch");
            for ts in [1_000, 1_250] {
                tracker.ingest_frame(std::slice::from_ref(&row), ts);
            }
            if mode == "auto" {
                fs::write(&archive, "blocked").unwrap();
            }
            for ts in [5_000, 10_000] {
                tracker.set_capture_clock(ts);
                handle_match_watermark(
                    &mut tracker, &mut parser, &settings, &root, &archive, &mut None,
                    &mut ArchiveBackups::default(), false, ts, wm("xyz987"), &mut logger,
                );
            }
            assert_eq!(tracker.proposed_id(), Some("xyz987"));
            assert_eq!(tracker.events.len(), 1);
            let second = make_row(4, "OliveLeaf", 3, "CoralFox");
            for ts in [11_000, 11_250] {
                tracker.capture_match_mut().ingest_frame(std::slice::from_ref(&second), ts);
            }
            if mode == "auto" {
                fs::remove_file(&archive).unwrap();
            }
            let (switched, toast) = apply_switch_to_new_match(
                &mut tracker, &mut parser, &settings, &root, &archive, &mut None,
                &mut ArchiveBackups::default(), false, 20_000, "abc123", "xyz987", None, &mut logger,
            );
            assert!(switched && toast.is_none());
            assert_eq!(tracker.events[0].victim_name, "CoralFox");
            let saved = crate::match_store::load_all_matches(&archive);
            assert_eq!(saved.len(), 1);
            assert!(saved[0].from_video);
            assert_eq!(saved[0].match_id, "abc123");
            assert_eq!(saved[0].events[0].victim_name, "BlueFinch");
            assert_eq!(saved[0].duration_secs, 9);
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn reused_match_id_keeps_live_and_old_events_separate_on_disk() {
        let root = std::env::temp_dir().join(format!("match_id_reuse_{}", std::process::id()));
        let archive = root.join("matches");
        let mut logger = DebugLogger::new(&root, false, false);
        let now = now_unix_secs();
        let mut old = MatchTracker::new(2);
        old.current_match_id = Some("abc123".into());
        let old_start = now - 7 * 86400;
        let early = make_row(9, "EarlyFox", 10, "BlueFinch");
        for at in [old_start * 1000, old_start * 1000 + 250] {
            old.ingest_frame(std::slice::from_ref(&early), at);
        }
        old.started_at_unix = Some(old_start);
        let mut rec = build_match_record(&old, old_start * 1000 + 250, None);
        rec.duration_secs = 60;
        rec.updated_at_unix = old_start + 60;
        let old_path = save_existing_match_record(&archive, &rec).unwrap();
        let old_bytes = fs::read(&old_path).unwrap();
        let mut live = MatchTracker::new(2);
        let mut parser = FrameParser::new();
        let mut backups = ArchiveBackups::default();
        let settings = AppSettings { archive_matches_enabled: true, ..Default::default() };
        let kill = make_row(2, "NewFox", 3, "NewPlayer");
        for at in [now * 1000, now * 1000 + 250] {
            live.ingest_frame(std::slice::from_ref(&kill), at);
        }
        for at in [now * 1000 + 1000, now * 1000 + 2000] {
            handle_match_watermark(
                &mut live, &mut parser, &settings, &root, &archive, &mut None,
                &mut backups, true, at, wm("abc123"), &mut logger,
            );
        }
        assert_eq!(live.current_match_id.as_deref(), Some("abc123"));
        assert_eq!(live.events.len(), 1);
        assert_eq!(live.events[0].victim_name, "NewPlayer");
        let new_path = save_match_record(&archive, &mut live, now * 1000 + 2000).unwrap();
        assert_ne!(old_path, new_path);
        assert_eq!(fs::read(old_path).unwrap(), old_bytes);
        assert_eq!(crate::match_store::load_all_matches(&archive).len(), 2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resumable_match_merges_archive_and_backup_across_midnight() {
        let root = std::env::temp_dir().join(format!(
            "pubg_matchlog_resumable_merge_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let archive_dir = root.join("matches");
        fs::create_dir_all(&archive_dir).unwrap();

        let make_ev = |id: u64, at_ms: u64, victim: &str| crate::tracker::MatchEvent {
            id,
            ts_label: "00:10".into(),
            at_ms,
            last_seen_ms: Some(at_ms),
            attacker_width_px: 0,
            victim_width_px: 0,
            consensus_locked: false,
            restored: false,
            weapon_score: 0.9,
            weapon_hits: 2,
            confirmed_player_attack: true,
            seen_with_death: false,
            victim_team_votes: Vec::new(),
            attacker_team_votes: vec![(10, 2)],
            attacker_team: Some(10),
            attacker_name: Some("AlphaOne".into()),
            victim_team: 20,
            victim_name: victim.into(),
            action: "kill".into(),
            headshot: false,
            weapon_name: Some("M416".into()),
            weapon_icon: None,
            is_own_team: false,
            is_wipe_credit: false,
        };

        let mut t_early = MatchTracker::new(2);
        t_early.current_match_id = Some("abc123".into());
        t_early.started_at_unix = Some(1_700_000_100);
        t_early.events.push(make_ev(1, 10_000, "VictimEarly"));
        let mut rec_early = crate::match_store::build_match_record(&t_early, 10_000, None);
        rec_early.date = "2026-12-27".into();
        rec_early.updated_at_unix = 1_700_000_200;
        save_existing_match_record(&archive_dir, &rec_early).unwrap();

        let mut t_late = MatchTracker::new(2);
        t_late.current_match_id = Some("abc123".into());
        t_late.started_at_unix = Some(1_700_000_700);
        t_late.events.push(make_ev(1, 50_000, "VictimLate"));
        let mut rec_late = crate::match_store::build_match_record(&t_late, 50_000, None);
        rec_late.date = "2026-12-28".into();
        rec_late.updated_at_unix = 1_700_000_900;

        let mut backups = ArchiveBackups::default();
        backups.insert(rec_early.clone());
        backups.insert(rec_late.clone());
        assert_eq!(
            backups.records.len(),
            1,
            "cross-midnight backups for the same match_id within 6h must merge"
        );
        assert_eq!(backups.records[0].date, "2026-12-27");

        let mut frag_backups = ArchiveBackups::default();
        frag_backups.insert(rec_late);
        let resumed = load_resumable_match(&archive_dir, &frag_backups, "abc123").unwrap();
        let victims: Vec<&str> = resumed.events.iter().map(|e| e.victim_name.as_str()).collect();
        assert!(victims.contains(&"VictimEarly"));
        assert!(victims.contains(&"VictimLate"));

        // ArchiveBackups::load deduplicates legacy cross-midnight entries in unsaved_archive_backup.json
        save_archive_backups(&root, &[rec_early.clone(), frag_backups.records[0].clone()]).unwrap();
        let mut loaded_bk = ArchiveBackups::default();
        loaded_bk.load(&root).unwrap();
        assert_eq!(loaded_bk.records.len(), 1);
        assert_eq!(loaded_bk.find("abc123").unwrap().events.len(), 2);

        // load_resumable_match does NOT merge unrelated matches >6h apart with a reused 6-char ID
        let mut distant = rec_early.clone();
        distant.date = "2026-10-01".into();
        distant.started_at_unix = 1_696_161_600;
        distant.updated_at_unix = 1_696_161_700;
        distant.match_id = "dup777".into();
        distant.events = vec![make_ev(1, 10_000, "OldMonthVictim")];
        save_existing_match_record(&archive_dir, &distant).unwrap();
        let mut recent_dup = distant.clone();
        recent_dup.date = "2026-12-28".into();
        recent_dup.started_at_unix = 1_703_775_600;
        recent_dup.updated_at_unix = 1_703_775_700;
        recent_dup.events = vec![make_ev(1, 20_000, "NewMonthVictim")];
        let mut dup_bk = ArchiveBackups::default();
        dup_bk.insert(recent_dup);
        let picked = load_resumable_match(&archive_dir, &dup_bk, "dup777").unwrap();
        assert_eq!(picked.date, "2026-12-28");
        assert_eq!(picked.events.len(), 1);
        assert_eq!(picked.events[0].victim_name, "NewMonthVictim");

        // pending_session resume merges newer archived events and preserves earlier started_at_unix
        let mut sess_t = MatchTracker::new(2);
        sess_t.current_match_id = Some("abc123".into());
        sess_t.started_at_unix = Some(1_700_000_050);
        sess_t.events.push(make_ev(1, 10_000, "VictimEarly"));
        let mut pend_sess = Some(crate::match_store::SessionState::from_tracker(&sess_t));
        pend_sess.as_mut().unwrap().date = "2026-12-27".into();
        let mut live_resume = MatchTracker::new(2);
        live_resume.started_at_unix = sess_t.started_at_unix;
        let mut parser = FrameParser::new();
        let settings = AppSettings::default();
        let mut logger = DebugLogger::new(&root, false, false);
        let mut empty_bk = ArchiveBackups::default();
        empty_bk.loaded = true;
        save_existing_match_record(&archive_dir, &frag_backups.records[0]).unwrap();
        let wm = crate::parser::MatchWatermark {
            player_nick: None,
            game_version: "39.1".into(),
            match_id: "abc123".into(),
        };
        for ts in [0, 1000] {
            handle_match_watermark(
                &mut live_resume,
                &mut parser,
                &settings,
                &root,
                &archive_dir,
                &mut pend_sess,
                &mut empty_bk,
                true,
                ts,
                wm.clone(),
                &mut logger,
            );
        }
        let resumed_vics: Vec<&str> = live_resume.events.iter().map(|e| e.victim_name.as_str()).collect();
        assert!(resumed_vics.contains(&"VictimEarly"));
        assert!(resumed_vics.contains(&"VictimLate"));
        assert_eq!(live_resume.started_at_unix, Some(1_700_000_050));

        // pending_session resume keeps non-zero started_at_unix when archive has legacy 0,
        // and preserves record.pre_bind_started_unix without clobbering it with sess.started_at_unix
        let mut legacy_zero = rec_early.clone();
        legacy_zero.match_id = "leg000".into();
        legacy_zero.date = "2026-12-27".into();
        legacy_zero.started_at_unix = 0;
        legacy_zero.pre_bind_started_unix = Some(1_700_000_333);
        save_existing_match_record(&archive_dir, &legacy_zero).unwrap();
        let mut sess_leg = MatchTracker::new(2);
        sess_leg.current_match_id = Some("leg000".into());
        sess_leg.started_at_unix = Some(1_700_000_111);
        sess_leg.events.push(make_ev(1, 10_000, "VictimLegacy"));
        let mut pend_leg = Some(crate::match_store::SessionState::from_tracker(&sess_leg));
        pend_leg.as_mut().unwrap().date = "2026-12-27".into();
        let mut live_leg = MatchTracker::new(2);
        live_leg.started_at_unix = sess_leg.started_at_unix;
        let wm_leg = crate::parser::MatchWatermark {
            player_nick: None,
            game_version: "39.1".into(),
            match_id: "leg000".into(),
        };
        for ts in [0, 1000] {
            handle_match_watermark(
                &mut live_leg,
                &mut parser,
                &settings,
                &root,
                &archive_dir,
                &mut pend_leg,
                &mut empty_bk,
                true,
                ts,
                wm_leg.clone(),
                &mut logger,
            );
        }
        assert_eq!(live_leg.started_at_unix, Some(1_700_000_111));
        assert_eq!(live_leg.pre_bind_started_unix, Some(1_700_000_333));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn regression_v0990_stale_unbound_lobby_video_delete_and_same_day_rebind() {
        let root = std::env::temp_dir().join(format!(
            "pubg_matchlog_v0990_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let archive_dir = root.join("matches");
        fs::create_dir_all(&archive_dir).unwrap();
        let settings = AppSettings::default();
        let mut logger = DebugLogger::new(&root, false, false);
        let mut parser = FrameParser::new();

        let make_ev = |id: u64, at_ms: u64, victim: &str| crate::tracker::MatchEvent {
            id,
            ts_label: "00:10".into(),
            at_ms,
            last_seen_ms: Some(at_ms),
            attacker_width_px: 0,
            victim_width_px: 0,
            consensus_locked: false,
            restored: false,
            weapon_score: 0.9,
            weapon_hits: 2,
            confirmed_player_attack: true,
            seen_with_death: false,
            victim_team_votes: Vec::new(),
            attacker_team_votes: vec![(10, 2)],
            attacker_team: Some(10),
            attacker_name: Some("AlphaOne".into()),
            victim_team: 20,
            victim_name: victim.into(),
            action: "kill".into(),
            headshot: false,
            weapon_name: Some("M416".into()),
            weapon_icon: None,
            is_own_team: false,
            is_wipe_credit: false,
        };

        // 1) Stale week-old unbound session must NOT leak into a newly bound game (archived separately instead)
        let now = now_unix_secs();
        let week_ago = now.saturating_sub(7 * 86_400);
        let mut old_bound = MatchTracker::new(2);
        old_bound.current_match_id = Some("old111".into());
        old_bound.started_at_unix = Some(week_ago);
        old_bound.events.push(make_ev(1, 5_000, "OldBoundVictim"));
        let mut old_sess = crate::match_store::SessionState::from_tracker(&old_bound);
        old_sess.updated_at_unix = week_ago + 60;

        let mut old_unbound = MatchTracker::new(2);
        old_unbound.started_at_unix = Some(week_ago + 120);
        old_unbound.events.push(make_ev(1, 5_000, "OldUnboundVictim"));
        let mut old_unb_state = crate::match_store::SessionState::from_tracker(&old_unbound);
        old_unb_state.updated_at_unix = week_ago + 180;
        old_sess.unbound = Some(Box::new(old_unb_state));
        fs::write(
            root.join("session_state.json"),
            serde_json::to_string_pretty(&old_sess).unwrap(),
        )
        .unwrap();

        let mut fresh_t = MatchTracker::new(2);
        let mut backups = ArchiveBackups::default();
        let (mut pend, startup_err) = restore_startup_session(
            &root,
            &archive_dir,
            &settings,
            &mut fresh_t,
            &mut backups,
            &mut logger,
            now,
        );
        assert!(startup_err.is_none());
        flush_archive_backups(&root, &archive_dir, &mut backups, &mut logger);
        assert!(fresh_t.events.is_empty(), "stale week-old unbound events must not load into tracker");
        assert!(fresh_t.started_at_unix.is_none());

        fresh_t.events.push(make_ev(1, 2_000, "NewGameVictim"));
        fresh_t.started_at_unix = Some(now);
        let wm_new = crate::parser::MatchWatermark {
            player_nick: None,
            game_version: "39.1".into(),
            match_id: "new222".into(),
        };
        for ts in [0, 1000] {
            handle_match_watermark(
                &mut fresh_t,
                &mut parser,
                &settings,
                &root,
                &archive_dir,
                &mut pend,
                &mut backups,
                true,
                ts,
                wm_new.clone(),
                &mut logger,
            );
        }
        let saved_new = save_match_record(&archive_dir, &mut fresh_t, 5_000).unwrap();
        let rec_new: MatchRecord =
            serde_json::from_str(&fs::read_to_string(&saved_new).unwrap()).unwrap();
        assert_eq!(rec_new.events.len(), 1);
        assert_eq!(rec_new.events[0].victim_name, "NewGameVictim");
        assert_eq!(rec_new.date, unix_to_local_ymd(now));
        assert!(rec_new.duration_secs < 60, "duration must not inherit week-old start");
        let all_after_stale = crate::match_store::load_all_matches(&archive_dir);
        assert!(
            all_after_stale
                .iter()
                .any(|m| m.events.iter().any(|e| e.victim_name == "OldUnboundVictim")),
            "stale unbound events must be archived separately"
        );

        // Fresh (<6h) unbound events STILL restore into tracker across a quick restart
        let mut recent_unb = old_sess.clone();
        recent_unb.started_at_unix = now.saturating_sub(600);
        recent_unb.updated_at_unix = now.saturating_sub(300);
        let mut recent_child = crate::match_store::SessionState::from_tracker(&old_unbound);
        recent_child.started_at_unix = now.saturating_sub(120);
        recent_child.updated_at_unix = now.saturating_sub(60);
        recent_unb.unbound = Some(Box::new(recent_child));
        fs::write(
            root.join("session_state.json"),
            serde_json::to_string_pretty(&recent_unb).unwrap(),
        )
        .unwrap();
        let mut quick_t = MatchTracker::new(2);
        let (_, quick_err) = restore_startup_session(
            &root,
            &archive_dir,
            &settings,
            &mut quick_t,
            &mut backups,
            &mut logger,
            now,
        );
        assert!(quick_err.is_none());
        assert_eq!(quick_t.events.len(), 1, "fresh unbound events must still restore");

        // 2) Lobby finish in video mode saves review (without overwriting live match) and keeps events on error
        let mut vod_t = MatchTracker::new(2);
        vod_t.use_absolute_ts = true;
        vod_t.current_match_id = Some("new222".into());
        vod_t.started_at_unix = Some(now);
        vod_t.events.push(make_ev(1, 10_000, "VodLobbyVictim"));
        // Error path: pass a file path as archive_dir so save fails -> events MUST stay intact
        let bad_dir = root.join("not_a_dir");
        fs::write(&bad_dir, "blocker").unwrap();
        assert!(
            finish_video_lobby_match(&bad_dir, &settings, &mut vod_t, &mut parser, 25_000, &mut logger)
                .is_err()
        );
        assert_eq!(vod_t.events.len(), 1, "failed video lobby save must preserve events");
        // Success path: archives separately from live `new222.json` and clears tracker
        let vod_saved = finish_video_lobby_match(
            &archive_dir,
            &settings,
            &mut vod_t,
            &mut parser,
            25_000,
            &mut logger,
        )
        .unwrap()
        .unwrap();
        assert_ne!(vod_saved, saved_new);
        assert!(vod_t.events.is_empty());
        let live_intact: MatchRecord =
            serde_json::from_str(&fs::read_to_string(&saved_new).unwrap()).unwrap();
        assert_eq!(live_intact.events[0].victim_name, "NewGameVictim");

        // 3) Same-day reused Match ID (8h apart) re-bound 2m later resumes Game 2 instead of creating Game 3
        let mut day_base = 1_700_006_400u64;
        while unix_to_local_ymd(day_base) != unix_to_local_ymd(day_base + 8 * 3600) {
            day_base += 4 * 3600;
        }
        {
            let mut g1 = MatchTracker::new(2);
            g1.current_match_id = Some("sam888".into());
            g1.started_at_unix = Some(day_base);
            g1.events.push(make_ev(1, 5_000, "Game1Victim"));
            save_match_record(&archive_dir, &mut g1, 5_000).unwrap();

            let mut g2 = MatchTracker::new(2);
            g2.started_at_unix = Some(day_base + 8 * 3600);
            let mut empty_bk = ArchiveBackups::default();
            empty_bk.loaded = true;
            assert!(!restore_live_archive(&mut g2, &archive_dir, &empty_bk, "sam888"));
            assert!(g2.archive_key.as_deref().is_some_and(|k| k.starts_with("sam888_d")));
            g2.current_match_id = Some("sam888".into());
            g2.events.push(make_ev(1, 5_000, "Game2Victim1"));
            save_match_record(&archive_dir, &mut g2, 5_000).unwrap();

            let mut g2_rebind = MatchTracker::new(2);
            g2_rebind.started_at_unix = Some(day_base + 8 * 3600 + 120);
            assert!(
                restore_live_archive(&mut g2_rebind, &archive_dir, &empty_bk, "sam888"),
                "re-binding Game 2 after 2 minutes must resume Game 2's `_d*` file"
            );
            assert_eq!(g2_rebind.current_match_id.as_deref(), Some("sam888"));
            assert_eq!(g2_rebind.archive_key, g2.archive_key);
            g2_rebind.events.push(make_ev(2, 15_000, "Game2Victim2"));
            save_match_record(&archive_dir, &mut g2_rebind, 15_000).unwrap();

            let sam_matches: Vec<_> = crate::match_store::load_all_matches(&archive_dir)
                .into_iter()
                .filter(|m| m.match_id.starts_with("sam888"))
                .collect();
            assert_eq!(sam_matches.len(), 2, "must have exactly 2 matches, never a 3rd");
            let counts: Vec<usize> = sam_matches.iter().map(|m| m.events.len()).collect();
            assert_eq!(counts, vec![1, 2]);
        }

        // 4) Deleting a merged cross-midnight match purges BOTH disk fragments AND queued backups
        let mut dm1 = MatchTracker::new(2);
        dm1.current_match_id = Some("xdel77".into());
        dm1.started_at_unix = Some(1_700_086_100);
        dm1.events.push(make_ev(1, 5_000, "CrossEarly"));
        let mut r_dm1 = build_match_record(&dm1, 5_000, None);
        r_dm1.date = "2026-12-27".into();
        r_dm1.updated_at_unix = 1_700_086_200;
        let mut r_dm2 = r_dm1.clone();
        r_dm2.date = "2026-12-28".into();
        r_dm2.started_at_unix = 1_700_086_700;
        r_dm2.updated_at_unix = 1_700_086_900;
        r_dm2.events = vec![make_ev(2, 15_000, "CrossLate")];
        fs::create_dir_all(archive_dir.join("2026-12-27")).unwrap();
        fs::create_dir_all(archive_dir.join("2026-12-28")).unwrap();
        fs::write(
            archive_dir.join("2026-12-27").join("xdel77.json"),
            serde_json::to_string_pretty(&r_dm1).unwrap(),
        )
        .unwrap();
        fs::write(
            archive_dir.join("2026-12-28").join("xdel77.json"),
            serde_json::to_string_pretty(&r_dm2).unwrap(),
        )
        .unwrap();
        let mut del_bk = ArchiveBackups::default();
        del_bk.loaded = true;
        del_bk.records.push(r_dm2);
        let mut no_pend = None;
        delete_archived_match_everywhere(
            &root,
            &archive_dir,
            &mut del_bk,
            &mut no_pend,
            &fresh_t,
            &r_dm1.target(),
        )
        .unwrap();
        assert!(del_bk.records.is_empty(), "post-midnight backup must be purged too");
        assert!(
            crate::match_store::load_all_matches(&archive_dir)
                .iter()
                .all(|m| m.match_id != "xdel77"),
            "deleted merged match must not reappear"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn regression_v0991_recovery_delete_and_shutdown_queue() {
        let root = std::env::temp_dir().join(format!(
            "pubg_matchlog_v0991_main_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&root);
        let archive_dir = root.join("matches");
        fs::create_dir_all(&root).unwrap();
        let settings = AppSettings {
            archive_matches_enabled: true,
            ..AppSettings::default()
        };
        let mut logger = DebugLogger::new(&root, false, false);
        let now = now_unix_secs();

        // Item 1: fresh unbound root session (no Match ID) restores its events on restart
        {
            let mut unb = MatchTracker::new(2);
            unb.started_at_unix = Some(now.saturating_sub(30));
            let r = make_row(1, "LocalHero", 5, "PreBindVictim");
            unb.ingest_frame(std::slice::from_ref(&r), 1_000);
            unb.ingest_frame(&[r], 1_250);
            save_session_state(&root, &unb).unwrap();

            let mut restored = MatchTracker::new(2);
            let mut bk = ArchiveBackups::default();
            let (pend, toast) = restore_startup_session(
                &root, &archive_dir, &settings, &mut restored, &mut bk, &mut logger, now,
            );
            assert!(pend.is_none());
            assert!(toast.is_none());
            assert_eq!(restored.events.len(), 1);
            assert_eq!(restored.events[0].victim_name, "PreBindVictim");

            // Stale (>6h) unbound root archives separately instead of polluting next game
            let mut stale = MatchTracker::new(2);
            let (pend_s, toast_s) = restore_startup_session(
                &root, &archive_dir, &settings, &mut stale, &mut bk, &mut logger, now + 7 * 3600,
            );
            assert!(pend_s.is_none());
            assert!(toast_s.is_none());
            assert!(stale.events.is_empty());
            flush_archive_backups(&root, &archive_dir, &mut bk, &mut logger);
            assert!(crate::match_store::load_all_matches(&archive_dir)
                .iter()
                .any(|m| m.events.iter().any(|e| e.victim_name == "PreBindVictim")));
        }

        // Item 2: stale 3-match unconfirmed chain A -> B -> C archives ALL 3 matches
        let chain_dir = root.join("chain_matches");
        let make_bound_node = |id: &str, vic: &str, ts: u64| {
            let mut t = MatchTracker::new(2);
            t.current_match_id = Some(id.into());
            t.started_at_unix = Some(ts);
            let r = make_row(1, "LocalHero", 5, vic);
            t.ingest_frame(std::slice::from_ref(&r), 1_000);
            t.ingest_frame(&[r], 1_250);
            let mut s = crate::match_store::SessionState::from_tracker(&t);
            s.updated_at_unix = ts + 60;
            s
        };
        let old_ts = now.saturating_sub(7 * 3600);
        let mut s_a = make_bound_node("chn111", "ChainVicA", old_ts);
        let mut s_b = make_bound_node("chn222", "ChainVicB", old_ts + 300);
        let s_c = make_bound_node("chn333", "ChainVicC", old_ts + 600);
        s_b.unbound = Some(Box::new(s_c));
        s_a.unbound = Some(Box::new(s_b));
        fs::write(
            root.join("session_state.json"),
            serde_json::to_string_pretty(&s_a).unwrap(),
        )
        .unwrap();
        {
            let mut t = MatchTracker::new(2);
            let mut bk = ArchiveBackups::default();
            let (pend, toast) = restore_startup_session(
                &root, &chain_dir, &settings, &mut t, &mut bk, &mut logger, now,
            );
            assert!(pend.is_none());
            assert!(toast.is_none());
            assert!(!root.join("session_state.json").exists());
            flush_archive_backups(&root, &chain_dir, &mut bk, &mut logger);
            let all = crate::match_store::load_all_matches(&chain_dir);
            for expected in ["ChainVicA", "ChainVicB", "ChainVicC"] {
                assert!(
                    all.iter().any(|m| m.events.iter().any(|e| e.victim_name == expected)),
                    "missing {expected} from archived 3-match chain"
                );
            }
        }

        // Item 3: when both backup queue and pending_matches fail, session_state.json is preserved,
        // warning toast is returned, and retrying later archives cleanly without duplicates.
        let fail_root = root.join("fail_backup");
        let fail_arch = fail_root.join("matches");
        fs::create_dir_all(&fail_root).unwrap();
        let mut f_a = make_bound_node("fal111", "FailVicA", old_ts);
        let f_b = make_bound_node("fal222", "FailVicB", old_ts + 300);
        f_a.unbound = Some(Box::new(f_b));
        let sess_path = fail_root.join("session_state.json");
        fs::write(&sess_path, serde_json::to_string_pretty(&f_a).unwrap()).unwrap();
        // Block both unsaved_archive_backup.json (as dir) and pending_matches (as file)
        fs::create_dir_all(fail_root.join("unsaved_archive_backup.json")).unwrap();
        fs::write(fail_root.join("pending_matches"), "blocker").unwrap();
        {
            let mut t = MatchTracker::new(2);
            let mut bk = ArchiveBackups::default();
            let (pend, toast) = restore_startup_session(
                &fail_root, &fail_arch, &settings, &mut t, &mut bk, &mut logger, now,
            );
            assert!(pend.is_none());
            assert_eq!(toast.as_ref().map(|n| n.code.as_str()), Some("archive_error"));
            assert!(sess_path.is_file(), "session_state.json must NOT be deleted on backup failure");
            assert_eq!(bk.records.len(), 2);

            // Unblock storage and retry startup recovery: both archive with no duplicates
            fs::remove_dir(fail_root.join("unsaved_archive_backup.json")).unwrap();
            fs::remove_file(fail_root.join("pending_matches")).unwrap();
            let mut t2 = MatchTracker::new(2);
            let mut bk2 = ArchiveBackups::default();
            let (_, toast2) = restore_startup_session(
                &fail_root, &fail_arch, &settings, &mut t2, &mut bk2, &mut logger, now,
            );
            assert!(toast2.is_none());
            assert!(!sess_path.exists());
            flush_archive_backups(&fail_root, &fail_arch, &mut bk2, &mut logger);
            let archived = crate::match_store::load_all_matches(&fail_arch);
            assert_eq!(archived.len(), 2);
        }

        // Item 4: deleting a video match with same date & ID must NOT match/reset the live monitor tracker;
        // deleting the live match's `_d` key DOES match it.
        let del_arch = root.join("del_matches");
        let mut vod = MatchTracker::new(2);
        vod.use_absolute_ts = true;
        vod.current_match_id = Some("sam444".into());
        vod.started_at_unix = Some(now);
        let rv = make_row(1, "LocalHero", 5, "VodTarget");
        vod.ingest_frame(std::slice::from_ref(&rv), 1_000);
        vod.ingest_frame(&[rv], 1_250);
        let vod_path = save_match_record(&del_arch, &mut vod, 5_000).unwrap();

        let mut live = MatchTracker::new(2);
        live.current_match_id = Some("sam444".into());
        live.started_at_unix = Some(now);
        let rl = make_row(1, "LocalHero", 6, "LiveTarget");
        live.ingest_frame(std::slice::from_ref(&rl), 2_000);
        live.ingest_frame(&[rl], 2_250);
        let live_path = save_match_record(&del_arch, &mut live, 6_000).unwrap();
        sync_saved_archive_key(&mut live, &live_path);
        assert_ne!(vod_path, live_path);
        let live_key = live_path.file_stem().unwrap().to_string_lossy().to_string();
        assert!(live_key.starts_with("sam444_d"));

        let date_str = unix_to_local_ymd(now);
        let mut bk_del = ArchiveBackups::default();
        let mut no_pend = None;
        let deleted_vid = load_match_detail(&del_arch, &date_str, "sam444").unwrap().target();
        // A locked or stale video row must never select the live recovery file instead.
        use std::os::windows::fs::OpenOptionsExt;
        let mut pending = build_match_record(&live, 6_000, None);
        pending.match_id = "sam444".into();
        let backup = save_existing_match_record(&root.join("pending_matches"), &pending).unwrap();
        let lock = fs::OpenOptions::new().read(true).share_mode(0).open(&vod_path).unwrap();
        assert!(delete_archived_match_everywhere(
            &root, &del_arch, &mut bk_del, &mut no_pend, &live, &deleted_vid,
        ).is_err());
        drop(lock);
        assert!(backup.is_file());
        delete_archived_match_everywhere(
            &root, &del_arch, &mut bk_del, &mut no_pend, &live, &deleted_vid,
        )
        .unwrap();
        assert!(!vod_path.exists());
        assert!(delete_archived_match_everywhere(
            &root, &del_arch, &mut bk_del, &mut no_pend, &live, &deleted_vid,
        ).is_err());
        assert!(backup.is_file());
        assert!(live_path.is_file());
        assert!(
            !live_tracker_matches_deleted(&live, &deleted_vid),
            "deleting video must NOT reset live monitor tracker"
        );
        let deleted_live = load_match_detail(&del_arch, &date_str, &live_key).unwrap().target();
        save_session_state(&root, &live).unwrap();
        let lock = fs::OpenOptions::new().read(true).share_mode(3)
            .open(root.join("session_state.json")).unwrap();
        assert!(delete_archived_match_everywhere(
            &root, &del_arch, &mut bk_del, &mut no_pend, &live, &deleted_live,
        ).is_err());
        assert!(live_path.is_file());
        drop(lock);
        delete_archived_match_everywhere(
            &root, &del_arch, &mut bk_del, &mut no_pend, &live, &deleted_live,
        )
        .unwrap();
        assert!(!root.join("session_state.json").exists());
        assert!(
            live_tracker_matches_deleted(&live, &deleted_live),
            "deleting live match's `_d` file MUST match live tracker"
        );

        // Item 10: [FinishLobbyMatch, Shutdown] preserves FinishLobbyMatch before Shutdown
        let mut cmds = vec![WorkerCmd::FinishLobbyMatch, WorkerCmd::Shutdown];
        assert!(filter_queued_commands_for_shutdown(&mut cmds));
        assert_eq!(cmds.len(), 2);
        assert!(matches!(cmds[0], WorkerCmd::FinishLobbyMatch));
        assert!(matches!(cmds[1], WorkerCmd::Shutdown));

        let _ = fs::remove_dir_all(&root);
    }
}
