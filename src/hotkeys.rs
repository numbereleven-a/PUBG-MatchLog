use std::collections::BTreeMap;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use serde::Serialize;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT,
    MOD_SHIFT, MOD_WIN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, PeekMessageW, PostThreadMessageW, MSG, PM_NOREMOVE, WM_APP, WM_HOTKEY, WM_QUIT,
};

const WM_RELOAD_HOTKEYS: u32 = WM_APP + 1;
const WM_SET_SUSPENDED: u32 = WM_APP + 2;

pub const HK_ID_FEED_FILTER: i32 = 1;
pub const HK_ID_TEAM_SORT: i32 = 2;
pub const HK_ID_HUD_ONLY: i32 = 3;
pub const HK_ID_RESET_MATCH: i32 = 4;
pub const HK_ID_TOGGLE_TAB: i32 = 5;
pub const HK_ID_HIDE_WIPED: i32 = 6;
pub const HK_ID_COMPACT: i32 = 7;
pub const HK_ID_ALWAYS_ON_TOP: i32 = 8;
pub const HK_ID_CYCLE_FORMAT: i32 = 9;
pub const HK_ID_CYCLE_LAYOUT: i32 = 10;
pub const HK_ID_TOGGLE_PAUSE: i32 = 11;
pub const HK_ID_SAVE_MATCH: i32 = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    CycleFeedFilter,
    CycleTeamSort,
    ToggleHudOnly,
    ResetMatch,
    ToggleTab,
    ToggleHideWiped,
    ToggleCompact,
    ToggleAlwaysOnTop,
    CycleFormat,
    CycleLayout,
    TogglePause,
    SaveMatch,
}

impl HotkeyAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CycleFeedFilter => "feed_filter",
            Self::CycleTeamSort => "team_sort",
            Self::ToggleHudOnly => "hud_only",
            Self::ResetMatch => "reset_match",
            Self::ToggleTab => "toggle_tab",
            Self::ToggleHideWiped => "hide_wiped",
            Self::ToggleCompact => "compact",
            Self::ToggleAlwaysOnTop => "always_on_top",
            Self::CycleFormat => "cycle_format",
            Self::CycleLayout => "cycle_layout",
            Self::TogglePause => "toggle_pause",
            Self::SaveMatch => "save_match",
        }
    }

    fn from_id(id: i32) -> Option<Self> {
        match id {
            HK_ID_FEED_FILTER => Some(Self::CycleFeedFilter),
            HK_ID_TEAM_SORT => Some(Self::CycleTeamSort),
            HK_ID_HUD_ONLY => Some(Self::ToggleHudOnly),
            HK_ID_RESET_MATCH => Some(Self::ResetMatch),
            HK_ID_TOGGLE_TAB => Some(Self::ToggleTab),
            HK_ID_HIDE_WIPED => Some(Self::ToggleHideWiped),
            HK_ID_COMPACT => Some(Self::ToggleCompact),
            HK_ID_ALWAYS_ON_TOP => Some(Self::ToggleAlwaysOnTop),
            HK_ID_CYCLE_FORMAT => Some(Self::CycleFormat),
            HK_ID_CYCLE_LAYOUT => Some(Self::CycleLayout),
            HK_ID_TOGGLE_PAUSE => Some(Self::TogglePause),
            HK_ID_SAVE_MATCH => Some(Self::SaveMatch),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HotkeyBindings {
    pub feed_filter: String,
    pub team_sort: String,
    pub hud_only: String,
    pub toggle_tab: String,
    pub hide_wiped: String,
    pub compact: String,
    pub always_on_top: String,
    pub cycle_format: String,
    pub cycle_layout: String,
    pub toggle_pause: String,
    pub save_match: String,
    pub reset_match: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct HotkeyStatus {
    pub ok: BTreeMap<String, bool>,
    pub errors: Vec<String>,
}

pub struct HotkeyManager {
    thread: Mutex<Option<(u32, thread::JoinHandle<()>)>>,
    shared_bindings: Arc<Mutex<HotkeyBindings>>,
    shared_status: Arc<Mutex<HotkeyStatus>>,
    reload_sync: Arc<(Mutex<(u64, u64)>, Condvar)>,
}

impl HotkeyManager {
    pub fn start<F>(initial: HotkeyBindings, on_trigger: F) -> Self
    where
        F: Fn(HotkeyAction) + Send + 'static,
    {
        let shared_bindings = Arc::new(Mutex::new(initial));
        let shared_status = Arc::new(Mutex::new(HotkeyStatus::default()));
        let reload_sync = Arc::new((Mutex::new((0u64, 0u64)), Condvar::new()));
        let b_clone = Arc::clone(&shared_bindings);
        let s_clone = Arc::clone(&shared_status);
        let sync_clone = Arc::clone(&reload_sync);
        let (tid_tx, tid_rx) = mpsc::sync_channel::<u32>(1);

        let handle = thread::spawn(move || unsafe {
            // Force Windows to create a message queue for this thread before signaling thread ID
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, HWND(std::ptr::null_mut()), 0, 0, PM_NOREMOVE);
            let tid = GetCurrentThreadId();
            let mut suspended = false;

            apply_registrations(&b_clone, &s_clone, true);
            let _ = tid_tx.send(tid);

            while GetMessageW(&mut msg, HWND(std::ptr::null_mut()), 0, 0).0 > 0 {
                if msg.message == WM_HOTKEY {
                    if !suspended {
                        if let Some(action) = HotkeyAction::from_id(msg.wParam.0 as i32) {
                            on_trigger(action);
                        }
                    }
                } else if msg.message == WM_RELOAD_HOTKEYS {
                    apply_registrations(&b_clone, &s_clone, !suspended);
                    let seq = msg.lParam.0 as u64;
                    let (lock, cvar) = &*sync_clone;
                    if let Ok(mut state) = lock.lock() {
                        state.1 = state.1.max(seq);
                        cvar.notify_all();
                    }
                } else if msg.message == WM_SET_SUSPENDED {
                    let want = msg.wParam.0 != 0;
                    if want != suspended {
                        suspended = want;
                        if suspended {
                            unregister_all();
                        } else {
                            apply_registrations(&b_clone, &s_clone, true);
                        }
                    }
                    let seq = msg.lParam.0 as u64;
                    let (lock, cvar) = &*sync_clone;
                    if let Ok(mut state) = lock.lock() {
                        state.1 = state.1.max(seq);
                        cvar.notify_all();
                    }
                }
            }

            unregister_all();
            let (lock, cvar) = &*sync_clone;
            if let Ok(mut state) = lock.lock() {
                state.1 = state.0;
                cvar.notify_all();
            }
        });

        let thread_id = tid_rx.recv().unwrap_or(0);
        let thread = if thread_id != 0 {
            Some((thread_id, handle))
        } else {
            let _ = handle.join();
            None
        };
        Self {
            thread: Mutex::new(thread),
            shared_bindings,
            shared_status,
            reload_sync,
        }
    }

    fn post_and_wait(&self, msg: u32, wparam: usize) {
        let (lock, cvar) = &*self.reload_sync;
        let mut guard = lock.lock().ok();
        let target = if let Some(ref mut g) = guard {
            g.0 = g.0.saturating_add(1);
            g.0
        } else {
            return;
        };
        let posted = {
            let thread_guard = self.thread.lock().ok();
            match thread_guard.as_ref().and_then(|g| g.as_ref()) {
                Some((tid, _)) if *tid != 0 => unsafe {
                    PostThreadMessageW(*tid, msg, WPARAM(wparam), LPARAM(target as isize)).is_ok()
                },
                _ => false,
            }
        };
        if posted {
            if let Some(g) = guard {
                let _ = cvar.wait_timeout_while(g, Duration::from_millis(250), |state| {
                    state.1 < target
                });
            }
        }
    }

    pub fn update(&self, next: HotkeyBindings) {
        let mut changed = false;
        if let Ok(mut guard) = self.shared_bindings.lock() {
            if *guard != next {
                *guard = next;
                changed = true;
            }
        }
        if !changed {
            return;
        }
        self.post_and_wait(WM_RELOAD_HOTKEYS, 0);
    }

    /// Temporarily unregisters all global hotkeys while recording a new combo in Settings,
    /// then re-registers them when recording ends.
    pub fn set_suspended(&self, suspended: bool) {
        self.post_and_wait(WM_SET_SUSPENDED, usize::from(suspended));
    }

    pub fn status(&self) -> HotkeyStatus {
        self.shared_status
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn shutdown(&self) {
        let taken = self.thread.lock().ok().and_then(|mut g| g.take());
        if let Some((tid, handle)) = taken {
            let mut posted = false;
            if tid != 0 {
                for attempt in 0..3 {
                    if unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)).is_ok() } {
                        posted = true;
                        break;
                    }
                    if attempt < 2 {
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            }
            let current_tid = unsafe { GetCurrentThreadId() };
            if posted && current_tid != tid {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for HotkeyManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

unsafe fn unregister_all() {
    for id in [
        HK_ID_FEED_FILTER,
        HK_ID_TEAM_SORT,
        HK_ID_HUD_ONLY,
        HK_ID_RESET_MATCH,
        HK_ID_TOGGLE_TAB,
        HK_ID_HIDE_WIPED,
        HK_ID_COMPACT,
        HK_ID_ALWAYS_ON_TOP,
        HK_ID_CYCLE_FORMAT,
        HK_ID_CYCLE_LAYOUT,
        HK_ID_TOGGLE_PAUSE,
        HK_ID_SAVE_MATCH,
    ] {
        let _ = UnregisterHotKey(HWND(std::ptr::null_mut()), id);
    }
}

unsafe fn apply_registrations(
    bindings: &Arc<Mutex<HotkeyBindings>>,
    status_arc: &Arc<Mutex<HotkeyStatus>>,
    register: bool,
) {
    if register {
        unregister_all();
    }
    let cfg = bindings
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();

    let mut st = HotkeyStatus {
        ok: BTreeMap::new(),
        errors: Vec::new(),
    };

    let entries: [(i32, &str, &str); 12] = [
        (HK_ID_FEED_FILTER, "feed_filter", &cfg.feed_filter),
        (HK_ID_TEAM_SORT, "team_sort", &cfg.team_sort),
        (HK_ID_HUD_ONLY, "hud_only", &cfg.hud_only),
        (HK_ID_TOGGLE_TAB, "toggle_tab", &cfg.toggle_tab),
        (HK_ID_HIDE_WIPED, "hide_wiped", &cfg.hide_wiped),
        (HK_ID_COMPACT, "compact", &cfg.compact),
        (HK_ID_ALWAYS_ON_TOP, "always_on_top", &cfg.always_on_top),
        (HK_ID_CYCLE_FORMAT, "cycle_format", &cfg.cycle_format),
        (HK_ID_CYCLE_LAYOUT, "cycle_layout", &cfg.cycle_layout),
        (HK_ID_TOGGLE_PAUSE, "toggle_pause", &cfg.toggle_pause),
        (HK_ID_SAVE_MATCH, "save_match", &cfg.save_match),
        (HK_ID_RESET_MATCH, "reset_match", &cfg.reset_match),
    ];

    for (id, label, spec) in entries {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            st.ok.insert(label.to_string(), true);
            continue;
        }
        match parse_hotkey(trimmed) {
            Some((mods, vk)) => {
                if !register {
                    st.ok.insert(label.to_string(), true);
                    continue;
                }
                let res = RegisterHotKey(
                    HWND(std::ptr::null_mut()),
                    id,
                    mods | MOD_NOREPEAT,
                    vk,
                );
                if res.is_ok() {
                    st.ok.insert(label.to_string(), true);
                } else {
                    st.ok.insert(label.to_string(), false);
                    st.errors.push(format!("{label} ({trimmed}): busy/unavailable"));
                }
            }
            None => {
                st.ok.insert(label.to_string(), false);
                st.errors.push(format!("{label} ({trimmed}): invalid combo"));
            }
        }
    }

    if let Ok(mut guard) = status_arc.lock() {
        *guard = st;
    }
}

/// Parses a human-readable hotkey combo like "Ctrl+Alt+F", "Shift+F8", "Numpad1", "F10" into Win32 (modifiers, vk).
pub fn parse_hotkey(spec: &str) -> Option<(HOT_KEY_MODIFIERS, u32)> {
    let normalized = spec.trim();
    if normalized.is_empty() {
        return None;
    }
    let mut mods = HOT_KEY_MODIFIERS(0);
    let mut vk: Option<u32> = None;

    // Handle trailing literal '+' (e.g. "Numpad+", "Ctrl+Numpad+") without breaking split('+')
    let mut work = normalized.to_string();
    let lower = normalized.to_ascii_lowercase();
    if lower.ends_with("numpad+") {
        let keep = normalized.len() - 1;
        work.truncate(keep);
        work.push_str("Add");
    }

    for raw_part in work.split('+') {
        let part = raw_part.trim().to_ascii_uppercase();
        if part.is_empty() {
            return None;
        }
        match part.as_str() {
            "CTRL" | "CONTROL" => mods |= MOD_CONTROL,
            "ALT" => mods |= MOD_ALT,
            "SHIFT" => mods |= MOD_SHIFT,
            "WIN" | "META" | "SUPER" => mods |= MOD_WIN,
            other => {
                if vk.is_some() {
                    return None;
                }
                vk = parse_vk(other);
                vk?;
            }
        }
    }

    let key = vk?;
    // Allow standalone Function keys (F1..F24) and Numpad keys (0..9, *, +, -, /, .) without modifier,
    // otherwise require at least 1 modifier so single letter/number keys can't hijack in-game controls!
    let is_standalone_safe = (0x70..=0x87).contains(&key) || (0x60..=0x6F).contains(&key);
    if mods.0 == 0 && !is_standalone_safe {
        return None;
    }
    Some((mods, key))
}

fn parse_vk(token: &str) -> Option<u32> {
    if token.len() == 1 {
        let b = token.as_bytes()[0];
        if b.is_ascii_uppercase() || b.is_ascii_digit() {
            return Some(b as u32);
        }
    }
    if let Some(num) = token.strip_prefix('F') {
        if let Ok(n) = num.parse::<u32>() {
            if (1..=24).contains(&n) {
                return Some(0x6F + n); // VK_F1 = 0x70
            }
        }
    }
    if let Some(num) = token.strip_prefix("NUMPAD") {
        if let Ok(n) = num.parse::<u32>() {
            if n <= 9 {
                return Some(0x60 + n); // VK_NUMPAD0 = 0x60
            }
        }
        return match num {
            "MUL" | "MULTIPLY" | "*" => Some(0x6A),
            "ADD" | "+" => Some(0x6B),
            "SUB" | "SUBTRACT" | "-" => Some(0x6D),
            "DEC" | "DECIMAL" | "." => Some(0x6E),
            "DIV" | "DIVIDE" | "/" => Some(0x6F),
            _ => None,
        };
    }
    match token {
        "SPACE" => Some(0x20),
        "TAB" => Some(0x09),
        "HOME" => Some(0x24),
        "END" => Some(0x23),
        "INSERT" | "INS" => Some(0x2D),
        "DELETE" | "DEL" => Some(0x2E),
        "PAGEUP" | "PGUP" => Some(0x21),
        "PAGEDOWN" | "PGDN" => Some(0x22),
        "UP" => Some(0x26),
        "DOWN" => Some(0x28),
        "LEFT" => Some(0x25),
        "RIGHT" => Some(0x27),
        "PAUSE" => Some(0x13),
        "BACKQUOTE" | "`" | "~" => Some(0xC0),
        "MINUS" | "-" => Some(0xBD),
        "EQUAL" | "=" => Some(0xBB),
        "[" => Some(0xDB),
        "]" => Some(0xDD),
        "SEMICOLON" | ";" => Some(0xBA),
        "COMMA" | "," => Some(0xBC),
        "PERIOD" | "." => Some(0xBE),
        "SLASH" | "/" => Some(0xBF),
        "BACKSLASH" | "\\" => Some(0xDC),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_combos() {
        let (m, vk) = parse_hotkey("Ctrl+Alt+F").unwrap();
        assert_eq!(m, MOD_CONTROL | MOD_ALT);
        assert_eq!(vk, b'F' as u32);

        let (m2, vk2) = parse_hotkey("F9").unwrap();
        assert_eq!(m2.0, 0);
        assert_eq!(vk2, 0x78);

        let (m3, vk3) = parse_hotkey("Alt+Shift+1").unwrap();
        assert_eq!(m3, MOD_ALT | MOD_SHIFT);
        assert_eq!(vk3, b'1' as u32);

        let (m4, vk4) = parse_hotkey("Numpad1").unwrap();
        assert_eq!(m4.0, 0);
        assert_eq!(vk4, 0x61);

        let (m5, vk5) = parse_hotkey("NumpadAdd").unwrap();
        assert_eq!(m5.0, 0);
        assert_eq!(vk5, 0x6B);

        let (m6, vk6) = parse_hotkey("Numpad+").unwrap();
        assert_eq!(m6.0, 0);
        assert_eq!(vk6, 0x6B);

        let (m7, vk7) = parse_hotkey("Ctrl+Numpad+").unwrap();
        assert_eq!(m7, MOD_CONTROL);
        assert_eq!(vk7, 0x6B);
    }

    #[test]
    fn rejects_unmodified_letter_keys() {
        assert!(parse_hotkey("F").is_none());
        assert!(parse_hotkey("W").is_none());
        assert!(parse_hotkey("Ctrl+").is_none());
        assert!(parse_hotkey("").is_none());
    }
}
