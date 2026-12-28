use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AppSettings {
    /// "ru" | "en"
    pub language: String,
    /// "monitor" (screen capture; legacy "pubg" values normalize to "monitor")
    pub mode: String,
    /// 1 (Solo) | 2 (Duo) | 4 (Squad)
    pub team_size: usize,
    /// 2 | 4 | 6
    pub capture_fps: u32,
    /// 0-based index into enumerated monitors
    pub monitor_index: usize,
    /// "auto" | "on" | "off"
    pub letterbox_mode: String,
    /// Check for newer releases at startup when public checks are enabled.
    pub check_for_updates: bool,
    pub ppocr_enabled: bool,
    /// Keep window always on top
    pub always_on_top: bool,
    /// "icons" | "text"
    pub format: String,
    /// "both" | "teams" | "log"
    pub layout: String,
    /// "recent" | "kills" | "number"
    pub default_sort: String,
    /// 85 | 100 | 115 | 125
    pub ui_scale: u32,
    /// Hide top KPI cards to save vertical space
    pub compact_mode: bool,
    /// Show only killfeed + team cards (hide header & chrome)
    pub hud_only_mode: bool,
    pub hud_show_scoreboard: bool,
    /// Independent density for killfeed: "minimal" | "standard" | "large"
    pub log_density: String,
    /// Independent density for team cards: "minimal" | "standard" | "large"
    pub teams_density: String,
    /// Hide 0-alive wiped teams from the Teams grid
    pub hide_wiped_teams: bool,
    /// Seconds before an unkilled knock is treated as revived (0 = disabled)
    pub knock_timeout_secs: u64,
    /// Write logs/session_*.log
    pub debug_log_enabled: bool,
    /// Save 600x220 PNGs of missed/ambiguous killfeed rows to logs/frames/
    pub debug_save_frames: bool,
    /// Keep own team card pinned at the top of the teams grid
    pub pin_my_team: bool,
    /// Optional manual nickname(s) for own team matching (comma-separated)
    pub my_nickname: String,
    /// Empty disables hourly imports. Never store the API key itself.
    pub auto_sync_player: String,
    pub pubg_key_file: String,
    /// Match ID change handling: "manual" (default — prompt with pulsing button) | "auto" (auto-archive & reset)
    pub match_id_reset_mode: String,
    /// Enable pulsing highlight on the new Match ID prompt in manual mode
    pub match_alert_pulse_enabled: bool,
    pub confirm_match_actions: bool,
    pub watch_names: String,
    pub watch_limit: u8,
    pub watch_interval_secs: u32,
    pub watch_prominent: bool,
    /// Pulse cycle period in milliseconds (600..=3000)
    pub match_alert_pulse_period_ms: u32,
    /// Pulse duration in seconds (0 = continuous until clicked/dismissed, 5..=120 = timed)
    pub match_alert_pulse_duration_secs: u32,
    /// Pulse glow intensity percentage (20..=100)
    pub match_alert_pulse_intensity: u32,
    /// Archive per-match killfeed JSON files sorted by date & match ID
    pub archive_matches_enabled: bool,
    /// Custom folder for archived match JSONs (empty = <app_dir>/matches)
    pub archive_dir: String,
    /// Global hotkey to cycle Match Log filter: All -> My Personal -> My Squad
    pub hotkey_feed_filter: String,
    /// Global hotkey to cycle Team Cards sort: Recent -> Kills -> Number
    pub hotkey_team_sort: String,
    /// Global hotkey to toggle HUD-only mode (Feed & Teams only)
    pub hotkey_hud_only: String,
    /// Global hotkey to switch between Match and Analytics tabs
    pub hotkey_toggle_tab: String,
    /// Global hotkey to toggle hiding wiped (0-alive) teams
    pub hotkey_hide_wiped: String,
    /// Global hotkey to toggle compact KPI header mode
    pub hotkey_compact: String,
    /// Global hotkey to toggle Always on Top
    pub hotkey_always_on_top: String,
    /// Global hotkey to cycle feed format: Icons <-> Text
    pub hotkey_cycle_format: String,
    /// Global hotkey to cycle panel layout: Both -> Teams -> Feed
    pub hotkey_cycle_layout: String,
    /// Global hotkey to toggle capture/video pause
    pub hotkey_toggle_pause: String,
    /// Global hotkey to manually save current match to JSON archive
    pub hotkey_save_match: String,
    /// Optional global hotkey to reset current match
    pub hotkey_reset_match: String,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            language: "en".to_string(),
            check_for_updates: true,
            ppocr_enabled: true,
            mode: "monitor".to_string(),
            team_size: 2,
            capture_fps: 4,
            monitor_index: 0,
            letterbox_mode: "auto".to_string(),
            always_on_top: false,
            format: "text".to_string(),
            layout: "both".to_string(),
            default_sort: "kills".to_string(),
            ui_scale: 100,
            compact_mode: false,
            hud_only_mode: false,
            hud_show_scoreboard: false,
            log_density: "standard".to_string(),
            teams_density: "standard".to_string(),
            hide_wiped_teams: false,
            knock_timeout_secs: 45,
            debug_log_enabled: true,
            debug_save_frames: false,
            pin_my_team: true,
            my_nickname: String::new(),
            auto_sync_player: String::new(),
            pubg_key_file: String::new(),
            match_id_reset_mode: "manual".to_string(),
            match_alert_pulse_enabled: true,
            confirm_match_actions: true,
            watch_names: String::new(),
            watch_limit: 1,
            watch_interval_secs: 30,
            watch_prominent: true,
            match_alert_pulse_period_ms: 1200,
            match_alert_pulse_duration_secs: 0,
            match_alert_pulse_intensity: 75,
            archive_matches_enabled: true,
            archive_dir: String::new(),
            hotkey_feed_filter: "Ctrl+Alt+F".to_string(),
            hotkey_team_sort: "Ctrl+Alt+S".to_string(),
            hotkey_hud_only: "Ctrl+Alt+H".to_string(),
            hotkey_toggle_tab: String::new(),
            hotkey_hide_wiped: String::new(),
            hotkey_compact: String::new(),
            hotkey_always_on_top: String::new(),
            hotkey_cycle_format: String::new(),
            hotkey_cycle_layout: String::new(),
            hotkey_toggle_pause: String::new(),
            hotkey_save_match: String::new(),
            hotkey_reset_match: String::new(),
        }
    }
}

impl AppSettings {
    pub fn normalize_team_size(size: usize) -> usize {
        match size {
            1 => 1,
            0 | 2 => 2,
            _ => 4,
        }
    }

    pub fn load(base_dir: &Path) -> Self {
        let path = base_dir.join("settings.json");
        let mut raw = None;
        let mut last_err = None;
        for attempt in 0..5 {
            match fs::read_to_string(&path) {
                Ok(s) => {
                    raw = Some(s);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 4 {
                        thread::sleep(Duration::from_millis(25));
                    }
                }
            }
        }
        let Some(raw) = raw else {
            if last_err.is_some()
                && fs::metadata(&path).map(|m| m.len() > 0).unwrap_or(false)
            {
                let _ = fs::copy(&path, base_dir.join("settings.json.corrupt"));
            }
            return Self::default();
        };
        let clean = raw.trim_start_matches('\u{FEFF}');
        let mut s: Self = match serde_json::from_str(clean) {
            Ok(parsed) => parsed,
            Err(_) => {
                if !clean.trim().is_empty() {
                    let _ = fs::copy(&path, base_dir.join("settings.json.corrupt"));
                }
                Self::default()
            }
        };
        s.sanitize();
        s
    }

    pub fn save(&self, base_dir: &Path) -> Result<(), String> {
        fs::create_dir_all(base_dir)
            .map_err(|e| format!("create_dir_all {}: {e}", base_dir.display()))?;
        let path = base_dir.join("settings.json");
        let tmp = base_dir.join("settings.json.tmp");
        let json =
            serde_json::to_string_pretty(self).map_err(|e| format!("serialize settings: {e}"))?;
        {
            let mut f = File::create(&tmp)
                .map_err(|e| format!("create {}: {e}", tmp.display()))?;
            f.write_all(json.as_bytes())
                .map_err(|e| format!("write {}: {e}", tmp.display()))?;
            let _ = f.sync_all();
        }
        let mut last_err = None;
        for attempt in 0..5 {
            match fs::rename(&tmp, &path) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 4 {
                        thread::sleep(Duration::from_millis(25));
                    }
                }
            }
        }
        let _ = fs::remove_file(&tmp);
        Err(format!(
            "save {}: {}",
            path.display(),
            last_err.map(|e| e.to_string()).unwrap_or_default()
        ))
    }

    pub fn sanitize(&mut self) {
        if self.language != "ru" && self.language != "en" {
            self.language = "en".to_string();
        }
        self.mode = "monitor".to_string();
        if self.match_id_reset_mode != "manual" && self.match_id_reset_mode != "auto" {
            self.match_id_reset_mode = "manual".to_string();
        }
        self.watch_interval_secs = self.watch_interval_secs.clamp(1, 3600);
        let cleaned_sync = crate::nicknames::bare(self.auto_sync_player.trim()).to_string();
        if crate::nicknames::valid(&cleaned_sync) {
            self.auto_sync_player = cleaned_sync;
        } else {
            self.auto_sync_player.clear();
        }
        self.match_alert_pulse_period_ms = self.match_alert_pulse_period_ms.clamp(600, 3000);
        self.match_alert_pulse_duration_secs = if self.match_alert_pulse_duration_secs == 0 {
            0
        } else {
            self.match_alert_pulse_duration_secs.clamp(5, 120)
        };
        self.match_alert_pulse_intensity = self.match_alert_pulse_intensity.clamp(20, 100);
        self.team_size = Self::normalize_team_size(self.team_size);
        self.capture_fps = match self.capture_fps {
            0..=2 => 2,
            3..=4 => 4,
            _ => 6,
        };
        if self.letterbox_mode != "auto"
            && self.letterbox_mode != "on"
            && self.letterbox_mode != "off"
        {
            self.letterbox_mode = "auto".to_string();
        }
        if self.format != "icons" && self.format != "text" {
            self.format = "text".to_string();
        }
        if self.layout != "both" && self.layout != "teams" && self.layout != "log" {
            self.layout = "both".to_string();
        }
        if self.default_sort != "recent"
            && self.default_sort != "kills"
            && self.default_sort != "number"
        {
            self.default_sort = "kills".to_string();
        }
        self.ui_scale = match self.ui_scale {
            0..=92 => 85,
            93..=107 => 100,
            108..=120 => 115,
            _ => 125,
        };
        if !matches!(self.log_density.as_str(), "minimal" | "standard" | "large") {
            self.log_density = "standard".to_string();
        }
        if !matches!(self.teams_density.as_str(), "minimal" | "standard" | "large") {
            self.teams_density = "standard".to_string();
        }
        self.knock_timeout_secs = match self.knock_timeout_secs {
            0 => 0,
            30 | 45 => 45,
            60 => 60,
            90 => 90,
            100 => 100,
            _ => 45,
        };
        self.my_nickname = self
            .my_nickname
            .trim()
            .chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .take(120)
            .collect();
        self.watch_names = self
            .watch_names
            .trim()
            .chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .take(2048)
            .collect();
        self.pubg_key_file = sanitize_safe_path(&self.pubg_key_file);
        self.archive_dir = sanitize_safe_path(&self.archive_dir);
        self.hotkey_feed_filter = sanitize_hotkey_str(&self.hotkey_feed_filter);
        self.hotkey_team_sort = sanitize_hotkey_str(&self.hotkey_team_sort);
        self.hotkey_hud_only = sanitize_hotkey_str(&self.hotkey_hud_only);
        self.hotkey_toggle_tab = sanitize_hotkey_str(&self.hotkey_toggle_tab);
        self.hotkey_hide_wiped = sanitize_hotkey_str(&self.hotkey_hide_wiped);
        self.hotkey_compact = sanitize_hotkey_str(&self.hotkey_compact);
        self.hotkey_always_on_top = sanitize_hotkey_str(&self.hotkey_always_on_top);
        self.hotkey_cycle_format = sanitize_hotkey_str(&self.hotkey_cycle_format);
        self.hotkey_cycle_layout = sanitize_hotkey_str(&self.hotkey_cycle_layout);
        self.hotkey_toggle_pause = sanitize_hotkey_str(&self.hotkey_toggle_pause);
        self.hotkey_save_match = sanitize_hotkey_str(&self.hotkey_save_match);
        self.hotkey_reset_match = sanitize_hotkey_str(&self.hotkey_reset_match);
    }

    pub fn manual_nicknames(&self) -> Vec<String> {
        self.my_nickname
            .split([',', ';', '\n'])
            .map(|s| s.trim())
            .filter(|s| s.chars().count() >= 2)
            .map(|s| s.to_string())
            .collect()
    }

    pub fn effective_letterbox(&self, _active_mode: &str) -> bool {
        self.letterbox_mode != "off"
    }
}

pub(crate) fn sanitize_safe_path(raw: &str) -> String {
    use std::path::{Component, Prefix};
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > 1024
        || trimmed.chars().any(|c| c.is_control())
    {
        return String::new();
    }
    let mut saw_disk_prefix = false;
    let mut saw_root = false;
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::ParentDir => return String::new(),
            Component::Prefix(p) => match p.kind() {
                Prefix::Disk(_) => saw_disk_prefix = true,
                _ => return String::new(),
            },
            Component::RootDir => {
                if !saw_disk_prefix {
                    return String::new();
                }
                saw_root = true;
            }
            Component::CurDir | Component::Normal(_) => {}
        }
    }
    if saw_disk_prefix && !saw_root {
        return String::new();
    }
    trimmed.to_string()
}

fn sanitize_hotkey_str(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_clamps_invalid_values() {
        let mut s = AppSettings {
            language: "de".into(),
            mode: "weird".into(),
            team_size: 9,
            capture_fps: 99,
            letterbox_mode: "bad".into(),
            format: "xml".into(),
            layout: "grid".into(),
            default_sort: "alpha".into(),
            ui_scale: 50,
            log_density: "huge".into(),
            teams_density: "tiny".into(),
            knock_timeout_secs: 777,
            match_id_reset_mode: "invalid".into(),
            match_alert_pulse_period_ms: 100,
            match_alert_pulse_duration_secs: 999,
            match_alert_pulse_intensity: 5,
            ..AppSettings::default()
        };
        s.sanitize();
        assert_eq!(s.language, "en");
        assert_eq!(s.mode, "monitor");
        assert_eq!(s.team_size, 4);
        assert_eq!(s.capture_fps, 6);
        assert_eq!(s.letterbox_mode, "auto");
        assert_eq!(s.format, "text");
        assert_eq!(s.layout, "both");
        assert_eq!(s.default_sort, "kills");
        assert_eq!(s.ui_scale, 85);
        assert_eq!(s.log_density, "standard");
        assert_eq!(s.teams_density, "standard");
        assert_eq!(s.knock_timeout_secs, 45);
        assert_eq!(s.match_id_reset_mode, "manual");
        assert_eq!(s.match_alert_pulse_period_ms, 600);
        assert_eq!(s.match_alert_pulse_duration_secs, 120);
        assert_eq!(s.match_alert_pulse_intensity, 20);

        let mut p = AppSettings {
            archive_dir: r"\\evil\share\matches".into(),
            pubg_key_file: "   ".into(),
            watch_names: "A\x00B\r\nC".into(),
            hotkey_feed_filter: "Ctrl+\x00Alt+F".into(),
            ..AppSettings::default()
        };
        p.sanitize();
        assert_eq!(p.archive_dir, "");
        assert_eq!(p.pubg_key_file, "");
        assert_eq!(p.watch_names, "AB\nC");
        assert_eq!(p.hotkey_feed_filter, "Ctrl+Alt+F");

        let mut traversal = AppSettings {
            archive_dir: r"..\outside".into(),
            pubg_key_file: "a".repeat(1025),
            ..AppSettings::default()
        };
        traversal.sanitize();
        assert_eq!(traversal.archive_dir, "");
        assert_eq!(traversal.pubg_key_file, "");

        let mut valid_paths = AppSettings {
            archive_dir: r"C:\Games\PubgMatches".into(),
            pubg_key_file: r"  C:\Keys\pubg.txt  ".into(),
            ..AppSettings::default()
        };
        valid_paths.sanitize();
        assert_eq!(valid_paths.archive_dir, r"C:\Games\PubgMatches");
        assert_eq!(valid_paths.pubg_key_file, r"C:\Keys\pubg.txt");
    }

    #[test]
    fn backwards_compatible_json_load() {
        let legacy = r#"{"language":"ru","mode":"pubg","pause_on_alttab":true,"auto_detect_match":true,"format":"icons","knock_timeout_secs":45,"team_size":4,"capture_fps":6}"#;
        let mut s: AppSettings = serde_json::from_str(legacy).unwrap();
        s.sanitize();
        assert_eq!(s.language, "ru");
        assert_eq!(s.mode, "monitor");
        assert_eq!(s.format, "icons");
        assert!(s.check_for_updates);
        assert!(s.ppocr_enabled);
        s.ppocr_enabled = false;
        let saved = serde_json::to_string(&s).unwrap();
        assert!(!serde_json::from_str::<AppSettings>(&saved).unwrap().ppocr_enabled);
        assert_eq!(s.team_size, 4);
        assert_eq!(s.capture_fps, 6);
        assert_eq!(s.match_id_reset_mode, "manual");
        assert!(s.match_alert_pulse_enabled);
        assert!(s.archive_matches_enabled);
        assert_eq!(s.log_density, "standard");
        assert_eq!(s.teams_density, "standard");
        assert_eq!(s.hotkey_feed_filter, "Ctrl+Alt+F");
        assert_eq!(s.hotkey_team_sort, "Ctrl+Alt+S");
    }

    #[test]
    fn manual_nicknames_counts_unicode_chars_not_bytes() {
        let s = AppSettings {
            my_nickname: "Я, A, Ян, HeroOne".into(),
            ..AppSettings::default()
        };
        assert_eq!(s.manual_nicknames(), vec!["Ян", "HeroOne"]);
    }
}
