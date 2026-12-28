use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::SYSTEMTIME;
use windows::Win32::System::Time::SystemTimeToTzSpecificLocalTime;

use crate::settings::AppSettings;
use crate::tracker::{
    is_cause_only_weapon, is_weak_name, name_quality, names_similar, normalize_nick_core, should_upgrade_name,
    MatchEvent, MatchTracker, TeamCard,
};

const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionState {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub team_colors: BTreeMap<u8, [u8; 3]>,
    pub schema_version: u32,
    pub match_id: Option<String>,
    #[serde(default)]
    pub archive_key: Option<String>,
    pub date: String,
    pub started_at_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_bind_started_unix: Option<u64>,
    pub updated_at_unix: u64,
    pub team_size: usize,
    pub my_nick: Option<String>,
    pub my_team_id: Option<u8>,
    pub own_roster: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub squad_slots: Option<[Option<String>; 4]>,
    pub hud_alive: Option<u8>,
    pub min_hud_alive: Option<u8>,
    pub max_hud_alive: Option<u8>,
    pub events: Vec<MatchEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unbound: Option<Box<SessionState>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchRecord {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub team_colors: BTreeMap<u8, [u8; 3]>,
    pub schema_version: u32,
    pub match_id: String,
    pub date: String,
    pub started_at_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_bind_started_unix: Option<u64>,
    pub updated_at_unix: u64,
    pub duration_secs: u64,
    pub team_size: usize,
    pub my_nick: Option<String>,
    pub my_team_id: Option<u8>,
    pub own_roster: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub squad_slots: Option<[Option<String>; 4]>,
    /// "win" | "loss" | "unknown"
    pub outcome: String,
    #[serde(default)]
    pub outcome_manual: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hud_alive: Option<u8>,
    pub min_hud_alive: Option<u8>,
    pub max_hud_alive: Option<u8>,
    pub my_kills: u32,
    pub my_knocks: u32,
    pub my_deaths: u32,
    pub my_headshots: u32,
    pub squad_kills: u32,
    pub squad_knocks: u32,
    pub total_events: usize,
    pub events: Vec<MatchEvent>,
    pub teams: Vec<TeamCard>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MatchSummaryRow {
    pub match_id: String,
    pub date: String,
    pub started_at_unix: u64,
    pub duration_secs: u64,
    pub team_size: usize,
    pub my_nick: Option<String>,
    pub my_team_id: Option<u8>,
    pub outcome: String,
    pub min_hud_alive: Option<u8>,
    pub my_kills: u32,
    pub my_knocks: u32,
    pub my_deaths: u32,
    pub my_headshots: u32,
    pub squad_kills: u32,
    pub squad_knocks: u32,
    pub total_events: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct DailyStat {
    pub date: String,
    pub matches: usize,
    pub wins: usize,
    pub losses: usize,
    pub my_kills: u32,
    pub my_knocks: u32,
    pub squad_kills: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct WeaponStat {
    pub name: String,
    pub kills: u32,
    pub knocks: u32,
    pub headshots: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlayerEncounter {
    pub name: String,
    pub matches_seen: usize,
    pub wins_together: usize,
    pub killed_by_me: u32,
    pub killed_me: u32,
    pub total_kills_seen: u32,
    pub fav_weapon: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AnalyticsReport {
    pub archive_dir: String,
    pub period_days: u32,
    pub team_size_filter: usize,
    pub total_matches: usize,
    pub wins: usize,
    pub losses: usize,
    pub unknown_outcomes: usize,
    pub win_rate: f32,
    pub my_kills: u32,
    pub my_knocks: u32,
    pub my_deaths: u32,
    pub my_headshots: u32,
    pub kd_ratio: f32,
    pub avg_kills: f32,
    pub hs_pct: f32,
    pub squad_kills: u32,
    pub squad_knocks: u32,
    pub total_events: usize,
    pub match_series: Vec<MatchSummaryRow>,
    pub daily_series: Vec<DailyStat>,
    pub my_weapons: Vec<WeaponStat>,
    pub lobby_weapons: Vec<WeaponStat>,
    pub frequent_teammates: Vec<PlayerEncounter>,
    pub frequent_opponents: Vec<PlayerEncounter>,
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn unix_to_utc_parts(secs: u64) -> (u16, u16, u16, u16, u16, u16) {
    let days = (secs / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    let sod = secs % 86_400;
    let hh = (sod / 3600) as u16;
    let mm = ((sod % 3600) / 60) as u16;
    let ss = (sod % 60) as u16;
    (year.max(1601) as u16, m as u16, d as u16, hh, mm, ss)
}

fn unix_to_local_systemtime(secs: u64) -> SYSTEMTIME {
    let (year, month, day, hour, minute, second) = unix_to_utc_parts(secs);
    let utc = SYSTEMTIME {
        wYear: year,
        wMonth: month,
        wDayOfWeek: 0,
        wDay: day,
        wHour: hour,
        wMinute: minute,
        wSecond: second,
        wMilliseconds: 0,
    };
    let mut local = SYSTEMTIME::default();
    let ok = unsafe { SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_ok() };
    if ok {
        local
    } else {
        utc
    }
}

/// Converts UNIX timestamp (seconds) to civil YYYY-MM-DD (UTC) using Howard Hinnant's algorithm.
#[cfg(test)]
pub fn unix_to_ymd(secs: u64) -> String {
    let (year, m, d, _, _, _) = unix_to_utc_parts(secs);
    format!("{year:04}-{m:02}-{d:02}")
}

/// Converts UNIX timestamp (seconds) to local PC YYYY-MM-DD (respecting Windows timezone & DST).
pub fn unix_to_local_ymd(secs: u64) -> String {
    let st = unix_to_local_systemtime(secs);
    format!("{:04}-{:02}-{:02}", st.wYear, st.wMonth, st.wDay)
}

/// Converts UNIX timestamp (seconds) to local PC HHMMSS (respecting Windows timezone & DST).
pub fn unix_to_local_hhmmss(secs: u64) -> String {
    let st = unix_to_local_systemtime(secs);
    format!("{:02}{:02}{:02}", st.wHour, st.wMinute, st.wSecond)
}

pub fn resolve_archive_dir(base_dir: &Path, settings: &AppSettings) -> PathBuf {
    let custom = settings.archive_dir.trim();
    if !custom.is_empty() {
        let p = PathBuf::from(custom);
        if p.is_absolute() {
            p
        } else {
            base_dir.join(p)
        }
    } else {
        base_dir.join("matches")
    }
}

pub(crate) fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create_dir_all {}: {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(value).map_err(|e| format!("serialize: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = File::create(&tmp).map_err(|e| format!("create tmp: {e}"))?;
        f.write_all(json.as_bytes())
            .map_err(|e| format!("write tmp: {e}"))?;
        let _ = f.sync_all();
    }
    let mut last_err = None;
    for attempt in 0..4 {
        match fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 3 {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(format!(
        "replace {}: {}",
        path.display(),
        last_err.map(|e| e.to_string()).unwrap_or_default()
    ))
}

impl SessionState {
    pub fn from_tracker(tracker: &MatchTracker) -> Self {
        let now = now_unix_secs();
        let started = tracker.started_at_unix.unwrap_or(now);
        Self {
            team_colors: tracker.team_colors.clone(),
            schema_version: SCHEMA_VERSION,
            match_id: tracker.current_match_id.clone(),
            archive_key: tracker.archive_key.clone(),
            date: unix_to_local_ymd(started),
            started_at_unix: started,
            pre_bind_started_unix: tracker.pre_bind_started_unix,
            updated_at_unix: now,
            team_size: tracker.team_size,
            my_nick: tracker.primary_my_nick(),
            my_team_id: tracker.my_team_id,
            own_roster: tracker.own_roster(),
            squad_slots: Some(tracker.detected_squad_slots().clone()),
            hud_alive: tracker.hud_alive,
            min_hud_alive: tracker.min_hud_alive,
            max_hud_alive: tracker.max_hud_alive,
            events: tracker.events.clone(),
            unbound: tracker.proposed_match.as_deref().map(Self::from_tracker).map(Box::new),
        }
    }
}

pub fn save_session_state(base_dir: &Path, tracker: &MatchTracker) -> Result<(), String> {
    save_recovery_state(base_dir, tracker, None)
}

pub fn save_recovery_state(
    base_dir: &Path,
    tracker: &MatchTracker,
    pending: Option<&SessionState>,
) -> Result<(), String> {
    let state = SessionState::from_tracker(tracker);
    if let Some(pending) = pending {
        let mut recovery = pending.clone();
        recovery.unbound = if state.events.is_empty() {
            None
        } else {
            Some(Box::new(state))
        };
        return atomic_write_json(&base_dir.join("session_state.json"), &recovery);
    }
    atomic_write_json(&base_dir.join("session_state.json"), &state)
}

pub fn load_session_state(base_dir: &Path) -> Option<SessionState> {
    let raw = fs::read_to_string(base_dir.join("session_state.json")).ok()?;
    let clean = raw.trim_start_matches('\u{FEFF}');
    serde_json::from_str::<SessionState>(clean).ok()
}

pub fn clear_session_state(base_dir: &Path) {
    let _ = fs::remove_file(base_dir.join("session_state.json"));
}

fn is_windows_reserved_name(s: &str) -> bool {
    let up = s.to_ascii_uppercase();
    matches!(
        up.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn sanitize_existing_id(id: &str) -> Option<String> {
    let clean: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(32)
        .collect();
    if clean.is_empty() || is_windows_reserved_name(&clean) {
        None
    } else {
        Some(clean)
    }
}

fn sanitize_id_for_filename(id: &str) -> String {
    sanitize_existing_id(id)
        .unwrap_or_else(|| format!("manual_{}", unix_to_local_hhmmss(now_unix_secs())))
}

fn existing_match_record_path(archive_dir: &Path, date: &str, match_id: &str) -> Option<PathBuf> {
    let safe_id = sanitize_existing_id(match_id)?;
    let safe_date: String = date
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '-')
        .take(10)
        .collect();
    if safe_date.len() == 10 {
        let dated = archive_dir.join(&safe_date).join(format!("{safe_id}.json"));
        if dated.is_file() {
            return Some(dated);
        }
    }
    let flat = archive_dir.join(format!("{safe_id}.json"));
    if flat.is_file() {
        return Some(flat);
    }
    if safe_date.len() == 10 {
        Some(archive_dir.join(safe_date).join(format!("{safe_id}.json")))
    } else {
        None
    }
}

struct Attribution {
    atk_is_me: bool,
    vic_is_me: bool,
    atk_is_squad: bool,
    vic_is_squad: bool,
    is_tk: bool,
}

impl MatchRecord {
    fn attribution(&self, ev: &MatchEvent) -> Attribution {
        let (atk_is_me, vic_is_me) = self.my_nick.as_deref()
            .map(|me| ev.matching_sides(me, self.my_team_id)).unwrap_or_default();
        let (a, v) = ev.squad_sides(&self.own_roster, self.my_team_id, self.team_size);
        let atk_is_squad = a || atk_is_me;
        let vic_is_squad = v || vic_is_me;
        let is_tk = ev.attacker_team == Some(ev.victim_team) || (atk_is_squad && vic_is_squad);
        Attribution { atk_is_me, vic_is_me, atk_is_squad, vic_is_squad, is_tk }
    }

    fn recount(&mut self) {
        self.my_kills = 0;
        self.my_knocks = 0;
        self.my_deaths = 0;
        self.my_headshots = 0;
        self.squad_kills = 0;
        self.squad_knocks = 0;
        for ev in &self.events {
            let a = self.attribution(ev);
            if ev.action == "knock" {
                self.my_knocks += u32::from(a.atk_is_me && !a.is_tk);
                self.squad_knocks += u32::from(a.atk_is_squad && !a.is_tk);
            } else {
                self.my_deaths += u32::from(a.vic_is_me);
                self.my_kills += u32::from(a.atk_is_me && !a.is_tk);
                self.my_headshots += u32::from(a.atk_is_me && ev.headshot && !a.is_tk);
                self.squad_kills += u32::from(a.atk_is_squad && !a.is_tk);
            }
        }
    }

    // Older files may include every configured alias, even in Solo.
    fn normalize_roster(mut self) -> Self {
        if self.own_roster.len() > self.team_size {
            if let Some(me) = &self.my_nick {
                if let Some(i) = self.own_roster.iter().position(|n| names_similar(me, n)) {
                    self.own_roster[..=i].rotate_right(1);
                } else {
                    self.own_roster.insert(0, me.clone());
                }
            }
            self.own_roster.truncate(self.team_size);
            self.recount();
        }
        self
    }
}

pub fn build_match_record(
    tracker: &MatchTracker,
    _logical_now_ms: u64,
    existing_manual_outcome: Option<&str>,
) -> MatchRecord {
    let now = now_unix_secs();
    let started = tracker.started_at_unix.unwrap_or(now);
    let date = unix_to_local_ymd(started);
    let match_id = tracker
        .effective_archive_id()
        .unwrap_or_else(|| format!("manual_{}", unix_to_local_hhmmss(started)));
    let (teams, events) = tracker.build_teams_and_canonical_events(false);
    let my_nick = tracker.primary_my_nick();
    let my_team_id = tracker.my_team_id;
    let own_roster = tracker.own_roster();

    let (outcome, outcome_manual) = if let Some(manual) = existing_manual_outcome {
        (manual.to_string(), true)
    } else {
        (infer_outcome(&teams, tracker.min_hud_alive, tracker.hud_alive), false)
    };

    let duration_secs = if let (Some(first), Some(last)) =
        (tracker.events.first(), tracker.events.last())
    {
        (last.at_ms.saturating_sub(first.at_ms) / 1000).max(now.saturating_sub(started))
    } else {
        now.saturating_sub(started)
    };

    let mut record = MatchRecord {
        team_colors: tracker.team_colors.clone(),
        schema_version: SCHEMA_VERSION,
        match_id,
        date,
        started_at_unix: started,
        pre_bind_started_unix: tracker.pre_bind_started_unix,
        updated_at_unix: now,
        duration_secs,
        team_size: tracker.team_size,
        my_nick,
        my_team_id,
        own_roster,
        squad_slots: Some(tracker.detected_squad_slots().clone()),
        outcome,
        outcome_manual,
        hud_alive: tracker.hud_alive,
        min_hud_alive: tracker.min_hud_alive,
        max_hud_alive: tracker.max_hud_alive,
        my_kills: 0,
        my_knocks: 0,
        my_deaths: 0,
        my_headshots: 0,
        squad_kills: 0,
        squad_knocks: 0,
        total_events: events.len(),
        events,
        teams,
    };
    record.recount();
    record
}

fn infer_outcome(
    teams: &[TeamCard],
    min_hud_alive: Option<u8>,
    cur_hud_alive: Option<u8>,
) -> String {
    let my_team = teams.iter().find(|t| t.is_mine);
    if let Some(mt) = my_team {
        if mt.category == "wiped" {
            return "loss".to_string();
        }
        // Only count confirmed live squadmates (never unseen unknown_slots or Player# placeholders)
        // so undermanned teams aren't falsely marked "win" in a 1v1 / top-2 fight.
        let known_alive = mt
            .players
            .iter()
            .filter(|p| p.status != "dead" && !p.name.starts_with("Player#"))
            .count();
        let alive_now = cur_hud_alive.or(min_hud_alive);
        if let Some(ha) = alive_now {
            if ha > 0 && known_alive > 0 && (ha as usize) <= known_alive {
                return "win".to_string();
            }
        }
    }
    "unknown".to_string()
}

pub fn match_record_path(archive_dir: &Path, date: &str, match_id: &str) -> PathBuf {
    let safe_date: String = date
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '-')
        .take(10)
        .collect();
    let folder = if safe_date.len() == 10 {
        safe_date
    } else {
        unix_to_local_ymd(now_unix_secs())
    };
    let safe_id = sanitize_id_for_filename(match_id);
    archive_dir.join(folder).join(format!("{safe_id}.json"))
}

/// Generates a unique archive key after a manual reset while the same on-screen Match ID is still visible,
/// so post-reset events never overwrite the previously archived `<id>.json` history!
pub fn unique_post_reset_archive_key(
    archive_dir: &Path,
    date: &str,
    base_id: &str,
    started_unix: u64,
    queued: &[MatchRecord],
) -> String {
    // Cap base to 18 chars so `<base>_r<hhmmss>_<suffix>` always fits inside the 32-char filename limit.
    let clean_base: String = sanitize_id_for_filename(base_id).chars().take(18).collect();
    let stem = format!("{clean_base}_r{}", unix_to_local_hhmmss(started_unix));
    let mut cand = stem.clone();
    let mut suffix = 2u32;
    while match_record_path(archive_dir, date, &cand).exists()
        || queued.iter().any(|rec| rec.date == date && rec.match_id == cand)
    {
        cand = format!("{stem}_{suffix}");
        suffix += 1;
    }
    cand
}

fn read_manual_outcome(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| parse_record(&raw).ok())
        .and_then(|r| if r.outcome_manual { Some(r.outcome) } else { None })
}

/// Collects candidate temporary `manual_<hhmmss>.json` paths written before Match ID was bound.
pub fn temp_manual_archive_paths(archive_dir: &Path, tracker: &MatchTracker) -> Vec<PathBuf> {
    manual_archive_paths(archive_dir, tracker.started_at_unix, tracker.pre_bind_started_unix)
}

fn manual_archive_paths(
    archive_dir: &Path,
    started: Option<u64>,
    pre_bind_started: Option<u64>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push_for = |ts: u64| {
        let d = unix_to_local_ymd(ts);
        let tid = format!("manual_{}", unix_to_local_hhmmss(ts));
        let p = match_record_path(archive_dir, &d, &tid);
        if !out.contains(&p) {
            out.push(p);
        }
    };
    if let Some(s) = started {
        push_for(s);
    }
    if let Some(pre) = pre_bind_started {
        push_for(pre);
    }
    out
}

const ARCHIVE_BACKUP_FILE: &str = "unsaved_archive_backup.json";

pub fn load_archive_backups(base_dir: &Path) -> Result<Vec<MatchRecord>, String> {
    match fs::read_to_string(base_dir.join(ARCHIVE_BACKUP_FILE)) {
        Ok(raw) => serde_json::from_str(raw.trim_start_matches('\u{FEFF}')).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
    }
}

pub fn save_archive_backups(base_dir: &Path, records: &[MatchRecord]) -> Result<(), String> {
    atomic_write_json(&base_dir.join(ARCHIVE_BACKUP_FILE), &records)
}

fn parse_record(raw: &str) -> serde_json::Result<MatchRecord> {
    serde_json::from_str::<MatchRecord>(raw.trim_start_matches('\u{FEFF}'))
        .map(MatchRecord::normalize_roster)
}

fn try_load_match_detail(
    archive_dir: &Path,
    date: &str,
    match_id: &str,
) -> Result<Option<MatchRecord>, String> {
    let Some(path) = existing_match_record_path(archive_dir, date, match_id) else {
        return Ok(None);
    };
    if !path.is_file() {
        return Ok(None);
    }
    let mut last_err = None;
    for attempt in 0..3 {
        match fs::read_to_string(&path) {
            Ok(raw) => {
                let rec = parse_record(&raw)
                    .map_err(|e| format!("parse {}: {e}", path.display()))?;
                return Ok(Some(rec));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                last_err = Some(e);
                if attempt < 2 {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
    Err(format!(
        "read {}: {}",
        path.display(),
        last_err.map(|e| e.to_string()).unwrap_or_default()
    ))
}

pub fn save_existing_match_record(
    archive_dir: &Path,
    rec: &MatchRecord,
) -> Result<PathBuf, String> {
    let path = match_record_path(archive_dir, &rec.date, &rec.match_id);
    let existing = try_load_match_detail(archive_dir, &rec.date, &rec.match_id)?;
    let record = existing.map_or_else(|| rec.clone(), |existing| {
        if existing.updated_at_unix > rec.updated_at_unix {
            merge_archive_records(rec, &existing)
        } else {
            merge_archive_records(&existing, rec)
        }
    });
    write_match_record(archive_dir, &path, record)
}

fn merge_matching_event(older: &MatchEvent, newer: &MatchEvent, team_size: usize) -> MatchEvent {
    // Keep the newer roster attribution. Even unchanged badges can stop being ours.
    let mut out = newer.clone();
    out.merge_cause(older, team_size);
    if (!out.consensus_locked || is_weak_name(&out.victim_name))
        && should_upgrade_name(&out.victim_name, &older.victim_name)
    {
        out.victim_name = older.victim_name.clone();
    }
    if out.attacker_team.is_none() && older.attacker_team.is_some() {
        out.attacker_team = older.attacker_team;
    }
    if let Some(old_atk) = &older.attacker_name {
        let take_old = match out.attacker_name.as_deref() {
            None => true,
            Some(cur) => (!out.consensus_locked || is_weak_name(cur)) && should_upgrade_name(cur, old_atk),
        };
        if take_old {
            out.attacker_name = Some(old_atk.clone());
        }
    }
    if out.weapon_name.is_none() && older.weapon_name.is_some() {
        out.weapon_name = older.weapon_name.clone();
        out.weapon_icon = older.weapon_icon.clone();
        out.is_wipe_credit = false;
    } else if out.weapon_icon.is_none() && out.weapon_name == older.weapon_name {
        out.weapon_icon = older.weapon_icon.clone();
    }
    out.confirmed_player_attack = out.confirmed_by(newer) || out.confirmed_by(older);
    if out.attacker_width_px == 0 {
        out.attacker_width_px = older.attacker_width_px;
    }
    if out.victim_width_px == 0 {
        out.victim_width_px = older.victim_width_px;
    }
    out.consensus_locked |= older.consensus_locked;
    out.seen_with_death |= older.seen_with_death;
    out.headshot |= older.headshot;
    out.last_seen_ms = out.last_seen_ms.max(older.last_seen_ms);
    out.clear_environment_attacker();
    out
}

pub fn merge_archive_records(older: &MatchRecord, newer: &MatchRecord) -> MatchRecord {
    // Pair older and newer events 1-to-1 (preserving multiplicity for simultaneous identical-key
    // events such as two Player#N deaths in the same frame): exact (at_ms, id) matches first,
    // then remaining identical event_key pairs.
    let mut older_to_newer: Vec<Option<usize>> = vec![None; older.events.len()];
    let mut newer_to_older: Vec<Option<usize>> = vec![None; newer.events.len()];

    let mut by_seq: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
    for (ni, ev) in newer.events.iter().enumerate() {
        by_seq.entry((ev.at_ms, ev.id)).or_default().push(ni);
    }
    for (oi, old) in older.events.iter().enumerate() {
        if let Some(candidates) = by_seq.get(&(old.at_ms, old.id)) {
            if let Some(&ni) = candidates.iter().find(|&&ni| {
                newer_to_older[ni].is_none()
                    && old.compatible_archive_row(&newer.events[ni], newer.my_team_id)
            }) {
                older_to_newer[oi] = Some(ni);
                newer_to_older[ni] = Some(oi);
            }
        }
    }

    let mut by_key: HashMap<_, Vec<usize>> = HashMap::new();
    for (ni, ev) in newer.events.iter().enumerate() {
        if newer_to_older[ni].is_none() {
            by_key.entry(event_key(ev)).or_default().push(ni);
        }
    }
    for (oi, old) in older.events.iter().enumerate() {
        if older_to_newer[oi].is_some() {
            continue;
        }
        if let Some(candidates) = by_key.get_mut(&event_key(old)) {
            if let Some(pos) = candidates.iter().position(|&ni| newer_to_older[ni].is_none()) {
                let ni = candidates.remove(pos);
                older_to_newer[oi] = Some(ni);
                newer_to_older[ni] = Some(oi);
            }
        }
    }

    let mut record = if older_to_newer.iter().all(|m| m.is_some()) {
        let mut merged_events = Vec::with_capacity(newer.events.len());
        let mut events_changed = false;
        for (ni, ev) in newer.events.iter().enumerate() {
            if let Some(oi) = newer_to_older[ni] {
                let merged_ev = merge_matching_event(&older.events[oi], ev, newer.team_size);
                if merged_ev.attacker_width_px != ev.attacker_width_px
                    || merged_ev.victim_width_px != ev.victim_width_px
                    || merged_ev.consensus_locked != ev.consensus_locked
                    || merged_ev.weapon_name != ev.weapon_name
                    || merged_ev.confirmed_player_attack != ev.confirmed_player_attack
                    || merged_ev.seen_with_death != ev.seen_with_death
                    || merged_ev.headshot != ev.headshot
                    || merged_ev.attacker_team != ev.attacker_team
                    || merged_ev.attacker_name != ev.attacker_name
                    || merged_ev.victim_name != ev.victim_name
                    || merged_ev.action != ev.action
                {
                    events_changed = true;
                }
                merged_events.push(merged_ev);
            } else {
                merged_events.push(ev.clone());
            }
        }
        let min_hud = match (older.min_hud_alive, newer.min_hud_alive) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        let max_hud = match (older.max_hud_alive, newer.max_hud_alive) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let cur_hud = newer.hud_alive.or(older.hud_alive);
        let mut roster = newer.own_roster.clone();
        for m in &older.own_roster {
            if !roster.iter().any(|e| names_similar(e, m)) {
                roster.push(m.clone());
            }
        }
        let merged_slots = match (newer.squad_slots.as_ref(), older.squad_slots.as_ref()) {
            (Some(n_slots), Some(o_slots)) => {
                let mut slots = n_slots.clone();
                for (idx, opt) in o_slots.iter().enumerate().take(4) {
                    let Some(raw) = opt.as_deref() else { continue };
                    let clean = raw.trim();
                    if clean.len() < 3 { continue; }
                    if !slots.iter().flatten().any(|e| names_similar(e, clean)) {
                        if slots[idx].is_none() {
                            slots[idx] = Some(clean.to_string());
                        } else if let Some(empty) = slots.iter_mut().find(|s| s.is_none()) {
                            *empty = Some(clean.to_string());
                        }
                    }
                }
                Some(slots)
            }
            (Some(s), None) => {
                let mut slots = s.clone();
                let limit = newer.team_size.min(4);
                for raw in &older.own_roster {
                    let clean = raw.trim();
                    if clean.len() < 3 || slots.iter().flatten().any(|e| names_similar(e, clean)) {
                        continue;
                    }
                    if slots.iter().flatten().count() >= limit {
                        break;
                    }
                    if let Some(empty) = slots.iter_mut().find(|slot| slot.is_none()) {
                        *empty = Some(clean.to_string());
                    }
                }
                Some(slots)
            }
            (None, Some(s)) => Some(s.clone()),
            (None, None) => None,
        };
        let meta_changed = min_hud != newer.min_hud_alive
            || cur_hud != newer.hud_alive
            || roster.len() != newer.own_roster.len()
            || merged_slots != newer.squad_slots
            || (newer.my_team_id.is_none() && older.my_team_id.is_some())
            || (newer.my_nick.is_none() && older.my_nick.is_some());
        if events_changed || meta_changed {
            let mut combined = newer.clone();
            combined.events = merged_events;
            combined.hud_alive = cur_hud;
            combined.min_hud_alive = min_hud;
            combined.max_hud_alive = max_hud;
            combined.own_roster = roster;
            combined.squad_slots = merged_slots.filter(|s| s.iter().any(|x| x.is_some()));
            combined.my_team_id = newer.my_team_id.or(older.my_team_id);
            combined.my_nick = newer.my_nick.clone().or_else(|| older.my_nick.clone());
            let mut tracker = MatchTracker::new(combined.team_size);
            tracker.restore_from_record(&combined);
            if combined.my_nick.is_some() {
                let extra_manual: Vec<String> = combined
                    .own_roster
                    .iter()
                    .filter(|n| {
                        !tracker.own_roster().iter().any(|e| names_similar(e, n))
                    })
                    .cloned()
                    .collect();
                if !extra_manual.is_empty() {
                    tracker.set_manual_nicknames(&extra_manual);
                }
            }
            tracker.hud_alive = combined.hud_alive.or(tracker.min_hud_alive);
            let logical_ms = newer.updated_at_unix.max(older.updated_at_unix) * 1000;
            let mut rebuilt = build_match_record(&tracker, logical_ms, None);
            let event_span_secs = match (rebuilt.events.first(), rebuilt.events.last()) {
                (Some(first), Some(last)) => last.at_ms.saturating_sub(first.at_ms) / 1000,
                _ => 0,
            };
            rebuilt.duration_secs = older
                .duration_secs
                .max(newer.duration_secs)
                .max(event_span_secs);
            rebuilt.updated_at_unix = older.updated_at_unix.max(newer.updated_at_unix);
            rebuilt
        } else {
            let mut rec = newer.clone();
            rec.events = merged_events;
            rec.hud_alive = cur_hud;
            rec.min_hud_alive = min_hud;
            rec.max_hud_alive = max_hud;
            rec.duration_secs = rec.duration_secs.max(older.duration_secs);
            rec
        }
    } else {
        let mut base = older.clone();
        base.my_team_id = newer.my_team_id.or(older.my_team_id);
        base.squad_slots = base.squad_slots.filter(|s| s.iter().any(|x| x.is_some()));
        for (oi, event) in base.events.iter_mut().enumerate() {
            if let Some(ni) = older_to_newer[oi] {
                *event = merge_matching_event(event, &newer.events[ni], newer.team_size);
            }
        }
        let locked_base: Vec<bool> = older_to_newer.iter().map(|m| m.is_some()).collect();
        let mut delta = newer.clone();
        delta.squad_slots = delta.squad_slots.filter(|s| s.iter().any(|x| x.is_some()));
        delta.events = newer
            .events
            .iter()
            .enumerate()
            .filter(|(ni, _)| newer_to_older[*ni].is_none())
            .map(|(_, ev)| ev.clone())
            .collect();
        let mut merged_roster = newer.own_roster.clone();
        for m in &older.own_roster {
            if !merged_roster.iter().any(|e| names_similar(e, m)) {
                merged_roster.push(m.clone());
            }
        }
        let mut tracker = MatchTracker::new(newer.team_size);
        tracker.restore_from_record(&delta);
        tracker.restore_from_record_with_locked(&base, Some(&locked_base));
        if tracker.primary_my_nick().is_some() {
            let extra_manual: Vec<String> = merged_roster
                .iter()
                .filter(|n| !tracker.own_roster().iter().any(|e| names_similar(e, n)))
                .cloned()
                .collect();
            if !extra_manual.is_empty() {
                tracker.set_manual_nicknames(&extra_manual);
            }
        }
        tracker.hud_alive = newer
            .hud_alive
            .or(older.hud_alive)
            .or(tracker.min_hud_alive);
        let logical_ms = newer.updated_at_unix.max(older.updated_at_unix) * 1000;
        let mut merged = build_match_record(&tracker, logical_ms, None);
        let event_span_secs = match (merged.events.first(), merged.events.last()) {
            (Some(first), Some(last)) => last.at_ms.saturating_sub(first.at_ms) / 1000,
            _ => 0,
        };
        merged.duration_secs = older
            .duration_secs
            .max(newer.duration_secs)
            .max(event_span_secs);
        merged.updated_at_unix = older.updated_at_unix.max(newer.updated_at_unix);
        merged
    };
    record.pre_bind_started_unix = newer.pre_bind_started_unix.or(older.pre_bind_started_unix);
    for (&tid, &rgb) in &older.team_colors {
        record.team_colors.entry(tid).or_insert(rgb);
    }
    if newer.outcome_manual || older.outcome_manual {
        record.outcome = if newer.outcome_manual { &newer.outcome } else { &older.outcome }.clone();
        record.outcome_manual = true;
    }
    record.recount();
    record
}

pub fn event_key(event: &MatchEvent) -> (u64, u8, &str, &str, Option<u8>, Option<&str>) {
    let (team, name) = if event.action == "knock" {
        (event.attacker_team, event.attacker_name.as_deref())
    } else {
        (None, None)
    };
    (event.at_ms, event.victim_team, &event.victim_name, &event.action, team, name)
}

pub fn save_match_record(
    archive_dir: &Path,
    tracker: &MatchTracker,
    logical_now_ms: u64,
) -> Result<PathBuf, String> {
    let record = build_match_record(tracker, logical_now_ms, None);
    let path = match_record_path(archive_dir, &record.date, &record.match_id);
    let has_existing = existing_match_record_path(archive_dir, &record.date, &record.match_id)
        .is_some_and(|p| p.is_file());
    if !tracker.use_absolute_ts && has_existing {
        return save_existing_match_record(archive_dir, &record);
    }
    write_match_record(archive_dir, &path, record)
}

fn write_match_record(
    archive_dir: &Path,
    path: &Path,
    mut record: MatchRecord,
) -> Result<PathBuf, String> {
    let mut temp_paths: Vec<PathBuf> = if !record.match_id.starts_with("manual_") {
        manual_archive_paths(archive_dir, Some(record.started_at_unix), record.pre_bind_started_unix)
            .into_iter()
            .filter(|p| p != path && p.is_file())
            .collect()
    } else {
        Vec::new()
    };
    if let Some(safe_id) = sanitize_existing_id(&record.match_id) {
        let flat = archive_dir.join(format!("{safe_id}.json"));
        if flat != path && flat.is_file() && !temp_paths.contains(&flat) {
            temp_paths.push(flat);
        }
    }

    // Preserve manual Win/Loss override from existing final file or migrated temporary `manual_*` file
    let existing_manual = read_manual_outcome(path)
        .or_else(|| temp_paths.iter().find_map(|p| read_manual_outcome(p)));

    if let Some(outcome) = existing_manual {
        record.outcome = outcome;
        record.outcome_manual = true;
    }
    atomic_write_json(path, &record)?;

    // Only after the final file is written atomically, remove superseded pre-bind `manual_*` temp records!
    for tp in temp_paths {
        fs::remove_file(&tp).map_err(|e| format!("remove {}: {e}", tp.display()))?;
    }
    Ok(path.to_path_buf())
}

/// Looks up a previously saved archive record by Match ID (searches today, yesterday, all date dirs, and flat files).
pub fn find_archived_match(archive_dir: &Path, match_id: &str) -> Option<MatchRecord> {
    let safe_id = sanitize_existing_id(match_id)?;
    let target_name = format!("{safe_id}.json");
    let entries = fs::read_dir(archive_dir).ok()?;
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    // Search newest dates first
    dirs.sort();
    dirs.reverse();
    for dir in dirs {
        let cand = dir.join(&target_name);
        if cand.is_file() {
            if let Ok(raw) = fs::read_to_string(&cand) {
                if let Ok(rec) = parse_record(&raw) {
                    return Some(rec);
                }
            }
        }
    }
    let flat = archive_dir.join(&target_name);
    if flat.is_file() {
        if let Ok(raw) = fs::read_to_string(&flat) {
            if let Ok(rec) = parse_record(&raw) {
                return Some(rec);
            }
        }
    }
    None
}

pub fn load_match_detail(archive_dir: &Path, date: &str, match_id: &str) -> Option<MatchRecord> {
    let path = existing_match_record_path(archive_dir, date, match_id)?;
    let raw = fs::read_to_string(path).ok()?;
    parse_record(&raw).ok()
}

pub fn set_match_outcome(
    archive_dir: &Path,
    date: &str,
    match_id: &str,
    outcome: &str,
) -> Result<(), String> {
    let norm = match outcome {
        "win" | "loss" | "unknown" => outcome,
        _ => return Err("Invalid outcome".into()),
    };
    let path = existing_match_record_path(archive_dir, date, match_id)
        .ok_or_else(|| "Invalid match ID".to_string())?;
    let raw = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut rec: MatchRecord =
        serde_json::from_str(raw.trim_start_matches('\u{FEFF}')).map_err(|e| e.to_string())?;
    rec.outcome = norm.to_string();
    rec.outcome_manual = norm != "unknown";
    atomic_write_json(&path, &rec)
}

pub fn delete_match_record(archive_dir: &Path, date: &str, match_id: &str) -> Result<(), String> {
    let Some(path) = existing_match_record_path(archive_dir, date, match_id) else {
        return Ok(());
    };
    if path.is_file() {
        fs::remove_file(&path).map_err(|e| format!("remove {}: {e}", path.display()))?;
    }
    Ok(())
}

pub fn load_all_matches(archive_dir: &Path) -> Vec<MatchRecord> {
    let mut records = Vec::new();
    let Ok(entries) = fs::read_dir(archive_dir) else {
        return records;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Ok(files) = fs::read_dir(&p) {
                for f in files.flatten() {
                    let fp = f.path();
                    if fp.extension().and_then(|s| s.to_str()) == Some("json") {
                        if let Ok(raw) = fs::read_to_string(&fp) {
                            if let Ok(rec) =
                                parse_record(&raw)
                            {
                                records.push(rec);
                            }
                        }
                    }
                }
            }
        } else if p.extension().and_then(|s| s.to_str()) == Some("json") {
            if let Ok(raw) = fs::read_to_string(&p) {
                if let Ok(rec) =
                    parse_record(&raw)
                {
                    records.push(rec);
                }
            }
        }
    }
    records.sort_by_key(|r| r.started_at_unix);
    records
}

fn is_environmental_cause(name: &str, icon: Option<&str>) -> bool {
    if let Some(rel) = icon {
        if rel.starts_with("killfeed/")
            && !matches!(
                rel,
                "killfeed/Vehicle.png"
                    | "killfeed/Vehicle_Explosion.png"
                    | "killfeed/Punch.png"
                    | "killfeed/Melee_Throw.png"
            )
        {
            return true;
        }
    }
    is_cause_only_weapon(Some(name))
}

#[cfg(test)]
fn compute_analytics(archive_dir: &Path, period_days: u32, team_size_filter: usize) -> AnalyticsReport {
    analytics_with_names(archive_dir, period_days, team_size_filter, &Default::default())
}

pub fn analytics_with_names(
    archive_dir: &Path,
    period_days: u32,
    team_size_filter: usize,
    lists: &crate::nicknames::Lists,
) -> AnalyticsReport {
    let now = now_unix_secs();
    let today_local = unix_to_local_ymd(now);
    let min_local_day = if period_days <= 1 {
        today_local.clone()
    } else {
        unix_to_local_ymd(now.saturating_sub((period_days as u64 - 1) * 86_400))
    };

    let all = load_all_matches(archive_dir);
    let filtered: Vec<&MatchRecord> = all
        .iter()
        .filter(|r| {
            let rec_day = if r.started_at_unix > 0 {
                unix_to_local_ymd(r.started_at_unix)
            } else {
                r.date.clone()
            };
            let in_period = if period_days == 0 {
                true
            } else if period_days == 1 {
                rec_day == today_local
            } else {
                rec_day >= min_local_day
            };
            in_period && (team_size_filter == 0 || r.team_size == team_size_filter)
        })
        .collect();

    let mut wins = 0usize;
    let mut losses = 0usize;
    let mut unknown_outcomes = 0usize;
    let mut my_kills = 0u32;
    let mut my_knocks = 0u32;
    let mut my_deaths = 0u32;
    let mut my_headshots = 0u32;
    let mut squad_kills = 0u32;
    let mut squad_knocks = 0u32;
    let mut total_events = 0usize;

    let mut match_series = Vec::with_capacity(filtered.len());
    let mut daily_map: BTreeMap<String, DailyStat> = BTreeMap::new();
    let mut my_weap_map: HashMap<String, WeaponStat> = HashMap::new();
    let mut lobby_weap_map: HashMap<String, WeaponStat> = HashMap::new();

    // Normalized nick -> encounter accumulator
    struct EncAcc {
        display: String,
        matches: HashSet<String>,
        wins_together: usize,
        killed_by_me: u32,
        killed_me: u32,
        total_kills_seen: u32,
        weapons: HashMap<String, u32>,
    }
    let mut teammates_map: HashMap<String, EncAcc> = HashMap::new();
    let mut opponents_map: HashMap<String, EncAcc> = HashMap::new();

    for rec in &filtered {
        match rec.outcome.as_str() {
            "win" => wins += 1,
            "loss" => losses += 1,
            _ => unknown_outcomes += 1,
        }
        my_kills += rec.my_kills;
        my_knocks += rec.my_knocks;
        my_deaths += rec.my_deaths;
        my_headshots += rec.my_headshots;
        squad_kills += rec.squad_kills;
        squad_knocks += rec.squad_knocks;
        total_events += rec.total_events;

        match_series.push(MatchSummaryRow {
            match_id: rec.match_id.clone(),
            date: rec.date.clone(),
            started_at_unix: rec.started_at_unix,
            duration_secs: rec.duration_secs,
            team_size: rec.team_size,
            my_nick: rec.my_nick.clone(),
            my_team_id: rec.my_team_id,
            outcome: rec.outcome.clone(),
            min_hud_alive: rec.min_hud_alive,
            my_kills: rec.my_kills,
            my_knocks: rec.my_knocks,
            my_deaths: rec.my_deaths,
            my_headshots: rec.my_headshots,
            squad_kills: rec.squad_kills,
            squad_knocks: rec.squad_knocks,
            total_events: rec.total_events,
        });

        let day = daily_map.entry(rec.date.clone()).or_insert_with(|| DailyStat {
            date: rec.date.clone(),
            matches: 0,
            wins: 0,
            losses: 0,
            my_kills: 0,
            my_knocks: 0,
            squad_kills: 0,
        });
        day.matches += 1;
        if rec.outcome == "win" {
            day.wins += 1;
        } else if rec.outcome == "loss" {
            day.losses += 1;
        }
        day.my_kills += rec.my_kills;
        day.my_knocks += rec.my_knocks;
        day.squad_kills += rec.squad_kills;

        // Use the display spelling for encounters, but classify self/squad only
        // from the original observations, just as when the match was recorded.
        let display = (!lists.empty()).then(|| {
            let mut shown = (*rec).clone();
            lists.apply(&mut shown.teams, &mut shown.events, &mut shown.own_roster, None);
            shown
        });
        let shown = display.as_ref().unwrap_or(rec);
        let has_teammates = rec.team_size > 1;
        if has_teammates {
            for (original, mate) in rec
                .own_roster
                .iter()
                .zip(&shown.own_roster)
                .take(rec.team_size)
            {
                let core = normalize_nick_core(mate);
                let is_self_mate = rec
                    .my_nick
                    .as_deref()
                    .is_some_and(|me| names_similar(me, original));
                if core.len() < 3 || is_self_mate {
                    continue;
                }
                let matched_key = if teammates_map.contains_key(&core) {
                    core
                } else {
                    teammates_map
                        .iter()
                        .find(|(_, acc)| names_similar(&acc.display, mate))
                        .map(|(k, _)| k.clone())
                        .unwrap_or(core)
                };
                let acc = teammates_map.entry(matched_key).or_insert_with(|| EncAcc {
                    display: mate.clone(),
                    matches: HashSet::new(),
                    wins_together: 0,
                    killed_by_me: 0,
                    killed_me: 0,
                    total_kills_seen: 0,
                    weapons: HashMap::new(),
                });
                if name_quality(mate) > name_quality(&acc.display) {
                    acc.display = mate.clone();
                }
                if acc.matches.insert(format!("{}_{}", rec.date, rec.match_id))
                    && rec.outcome == "win"
                {
                    acc.wins_together += 1;
                }
            }
        }

        let match_key = format!("{}_{}", rec.date, rec.match_id);
        for (original, ev) in rec.events.iter().zip(&shown.events) {
            let Attribution { atk_is_me, vic_is_me, atk_is_squad, vic_is_squad, is_tk } =
                rec.attribution(original);

            if let Some(w) = &ev.weapon_name {
                if !is_tk && !is_environmental_cause(w, ev.weapon_icon.as_deref()) {
                    let lw = lobby_weap_map.entry(w.clone()).or_insert_with(|| WeaponStat {
                        name: w.clone(),
                        kills: 0,
                        knocks: 0,
                        headshots: 0,
                    });
                    if ev.action == "knock" {
                        lw.knocks += 1;
                    } else {
                        lw.kills += 1;
                        if ev.headshot {
                            lw.headshots += 1;
                        }
                    }
                }
                if atk_is_me && !is_tk {
                    let mw = my_weap_map.entry(w.clone()).or_insert_with(|| WeaponStat {
                        name: w.clone(),
                        kills: 0,
                        knocks: 0,
                        headshots: 0,
                    });
                    if ev.action == "knock" {
                        mw.knocks += 1;
                    } else {
                        mw.kills += 1;
                        if ev.headshot {
                            mw.headshots += 1;
                        }
                    }
                }
            }

            // Record attacker encounter
            if let Some(atk_name) = &ev.attacker_name {
                let core = normalize_nick_core(atk_name);
                if core.len() >= 3 && !atk_name.starts_with("Player#") {
                    if atk_is_me || (has_teammates && atk_is_squad) {
                        if !atk_is_me {
                            let matched_key = if teammates_map.contains_key(&core) {
                                core.clone()
                            } else {
                                teammates_map
                                    .iter()
                                    .find(|(_, acc)| names_similar(&acc.display, atk_name))
                                    .map(|(k, _)| k.clone())
                                    .unwrap_or_else(|| core.clone())
                            };
                            let acc = teammates_map.entry(matched_key).or_insert_with(|| EncAcc {
                                display: atk_name.clone(),
                                matches: HashSet::new(),
                                wins_together: 0,
                                killed_by_me: 0,
                                killed_me: 0,
                                total_kills_seen: 0,
                                weapons: HashMap::new(),
                            });
                            if name_quality(atk_name) > name_quality(&acc.display) {
                                acc.display = atk_name.clone();
                            }
                            if acc.matches.insert(match_key.clone()) && rec.outcome == "win" {
                                acc.wins_together += 1;
                            }
                            if ev.action != "knock" && !is_tk {
                                acc.total_kills_seen += 1;
                            }
                            if let Some(w) = &ev.weapon_name {
                                *acc.weapons.entry(w.clone()).or_insert(0) += 1;
                            }
                        }
                    } else {
                        let matched_key = if opponents_map.contains_key(&core) {
                            core.clone()
                        } else {
                            opponents_map
                                .iter()
                                .find(|(_, acc)| names_similar(&acc.display, atk_name))
                                .map(|(k, _)| k.clone())
                                .unwrap_or_else(|| core.clone())
                        };
                        let acc = opponents_map.entry(matched_key).or_insert_with(|| EncAcc {
                            display: atk_name.clone(),
                            matches: HashSet::new(),
                            wins_together: 0,
                            killed_by_me: 0,
                            killed_me: 0,
                            total_kills_seen: 0,
                            weapons: HashMap::new(),
                        });
                        if name_quality(atk_name) > name_quality(&acc.display) {
                            acc.display = atk_name.clone();
                        }
                        acc.matches.insert(match_key.clone());
                        if ev.action != "knock" && !is_tk {
                            acc.total_kills_seen += 1;
                            if vic_is_me {
                                acc.killed_me += 1;
                            }
                        }
                        if let Some(w) = &ev.weapon_name {
                            *acc.weapons.entry(w.clone()).or_insert(0) += 1;
                        }
                    }
                }
            }

            // Record victim encounter (teammate or opponent)
            let vcore = normalize_nick_core(&ev.victim_name);
            if vcore.len() >= 3 && !ev.victim_name.starts_with("Player#") {
                if vic_is_me || (has_teammates && (vic_is_squad || (atk_is_me && is_tk))) {
                    if !vic_is_me {
                        let matched_key = if teammates_map.contains_key(&vcore) {
                            vcore.clone()
                        } else {
                            teammates_map
                                .iter()
                                .find(|(_, acc)| names_similar(&acc.display, &ev.victim_name))
                                .map(|(k, _)| k.clone())
                                .unwrap_or_else(|| vcore.clone())
                        };
                        let acc = teammates_map.entry(matched_key).or_insert_with(|| EncAcc {
                            display: ev.victim_name.clone(),
                            matches: HashSet::new(),
                            wins_together: 0,
                            killed_by_me: 0,
                            killed_me: 0,
                            total_kills_seen: 0,
                            weapons: HashMap::new(),
                        });
                        if name_quality(&ev.victim_name) > name_quality(&acc.display) {
                            acc.display = ev.victim_name.clone();
                        }
                        if acc.matches.insert(match_key.clone()) && rec.outcome == "win" {
                            acc.wins_together += 1;
                        }
                    }
                } else {
                    let matched_key = if opponents_map.contains_key(&vcore) {
                        vcore.clone()
                    } else {
                        opponents_map
                            .iter()
                            .find(|(_, acc)| names_similar(&acc.display, &ev.victim_name))
                            .map(|(k, _)| k.clone())
                            .unwrap_or_else(|| vcore.clone())
                    };
                    let acc = opponents_map.entry(matched_key).or_insert_with(|| EncAcc {
                        display: ev.victim_name.clone(),
                        matches: HashSet::new(),
                        wins_together: 0,
                        killed_by_me: 0,
                        killed_me: 0,
                        total_kills_seen: 0,
                        weapons: HashMap::new(),
                    });
                    if name_quality(&ev.victim_name) > name_quality(&acc.display) {
                        acc.display = ev.victim_name.clone();
                    }
                    acc.matches.insert(match_key.clone());
                    if atk_is_me && !is_tk && ev.action != "knock" {
                        acc.killed_by_me += 1;
                    }
                }
            }
        }
    }

    let total_matches = filtered.len();
    let decided = wins + losses;
    let win_rate = if decided > 0 {
        (wins as f32 * 100.0) / decided as f32
    } else {
        0.0
    };
    let kd_ratio = if my_deaths > 0 {
        my_kills as f32 / my_deaths as f32
    } else {
        my_kills as f32
    };
    let avg_kills = if total_matches > 0 {
        my_kills as f32 / total_matches as f32
    } else {
        0.0
    };
    let hs_pct = if my_kills > 0 {
        (my_headshots as f32 * 100.0) / my_kills as f32
    } else {
        0.0
    };

    let mut my_weapons: Vec<WeaponStat> = my_weap_map.into_values().collect();
    my_weapons.sort_by(|a, b| {
        (b.kills + b.knocks)
            .cmp(&(a.kills + a.knocks))
            .then(b.kills.cmp(&a.kills))
            .then_with(|| a.name.cmp(&b.name))
    });
    my_weapons.truncate(12);

    let mut lobby_weapons: Vec<WeaponStat> = lobby_weap_map.into_values().collect();
    lobby_weapons.sort_by(|a, b| {
        (b.kills + b.knocks)
            .cmp(&(a.kills + a.knocks))
            .then(b.kills.cmp(&a.kills))
            .then_with(|| a.name.cmp(&b.name))
    });
    lobby_weapons.truncate(12);

    let to_encounters = |map: HashMap<String, EncAcc>| -> Vec<PlayerEncounter> {
        let mut list: Vec<PlayerEncounter> = map
            .into_values()
            .map(|a| {
                let fav_weapon = a
                    .weapons
                    .into_iter()
                    .max_by(|(wa, ca), (wb, cb)| ca.cmp(cb).then_with(|| wb.cmp(wa)))
                    .map(|(w, _)| w);
                PlayerEncounter {
                    name: a.display,
                    matches_seen: a.matches.len(),
                    wins_together: a.wins_together,
                    killed_by_me: a.killed_by_me,
                    killed_me: a.killed_me,
                    total_kills_seen: a.total_kills_seen,
                    fav_weapon,
                }
            })
            .collect();
        list.sort_by(|a, b| {
            b.matches_seen
                .cmp(&a.matches_seen)
                .then((b.killed_by_me + b.killed_me).cmp(&(a.killed_by_me + a.killed_me)))
                .then(b.total_kills_seen.cmp(&a.total_kills_seen))
                .then_with(|| a.name.cmp(&b.name))
        });
        list.truncate(20);
        list
    };

    AnalyticsReport {
        archive_dir: archive_dir.to_string_lossy().to_string(),
        period_days,
        team_size_filter,
        total_matches,
        wins,
        losses,
        unknown_outcomes,
        win_rate,
        my_kills,
        my_knocks,
        my_deaths,
        my_headshots,
        kd_ratio,
        avg_kills,
        hs_pct,
        squad_kills,
        squad_knocks,
        total_events,
        match_series,
        daily_series: daily_map.into_values().collect(),
        my_weapons,
        lobby_weapons,
        frequent_teammates: to_encounters(teammates_map),
        frequent_opponents: to_encounters(opponents_map),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_date_conversion_accurate() {
        assert_eq!(unix_to_ymd(0), "1970-01-01");
        assert_eq!(unix_to_ymd(1_704_067_200), "2024-01-01");
        assert_eq!(unix_to_ymd(1_709_164_800), "2024-02-29"); // leap day
        assert_eq!(unix_to_ymd(1_767_225_600), "2026-01-01");
    }

    #[test]
    fn analytics_aggregates_matches_and_recurring_players() {
        let dir = std::env::temp_dir().join(format!("pubg_matchlog_test_{}", now_unix_secs()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let make_ev = |id: u64, at_team: u8, atk: &str, vt: u8, vic: &str, act: &str, weap: &str| {
            MatchEvent {
                id,
                ts_label: "01:00".into(),
                at_ms: id * 1000,
                last_seen_ms: None,
                attacker_width_px: 0,
                victim_width_px: 0,
                consensus_locked: false,
                restored: false,
                weapon_score: 0.0,
                weapon_hits: 0,
                confirmed_player_attack: false,
                seen_with_death: false,
                victim_team_votes: Vec::new(),
                attacker_team_votes: Vec::new(),
                attacker_team: Some(at_team),
                attacker_name: Some(atk.into()),
                victim_team: vt,
                victim_name: vic.into(),
                action: act.into(),
                headshot: act == "kill",
                weapon_name: Some(weap.into()),
                weapon_icon: None,
                is_own_team: at_team == 1 || vt == 1,
                is_wipe_credit: false,
            }
        };

        let mut t1 = MatchTracker::new(2);
        t1.current_match_id = Some("aaa111".into());
        t1.detected_my_nick = Some("HeroOne".into());
        t1.my_team_id = Some(1);
        t1.started_at_unix = Some(now_unix_secs() - 3600);
        t1.hud_alive = Some(2);
        t1.min_hud_alive = Some(2);
        t1.set_manual_nicknames(&["HeroOne".into(), "BuddyTwo".into()]);
        t1.events.push(make_ev(1, 1, "HeroOne", 5, "RivalGuy", "kill", "M416"));
        t1.recompute_own_team();
        save_match_record(&dir, &t1, 5000).unwrap();

        let mut t2 = MatchTracker::new(2);
        t2.current_match_id = Some("bbb222".into());
        t2.detected_my_nick = Some("HeroOne".into());
        t2.started_at_unix = Some(now_unix_secs() - 600);
        t2.set_manual_nicknames(&["HeroOne".into(), "BuddyTwo".into()]);
        t2.events.push(make_ev(1, 5, "RivalGuy", 1, "HeroOne", "kill", "AKM"));
        t2.events.push(make_ev(2, 5, "RivalGuy", 1, "BuddyTwo", "kill", "AKM"));
        t2.recompute_own_team();
        save_match_record(&dir, &t2, 5000).unwrap();

        let report = compute_analytics(&dir, 30, 0);
        assert_eq!(report.total_matches, 2);
        assert_eq!(report.wins, 1);
        assert_eq!(report.losses, 1);
        assert_eq!(report.my_kills, 1);
        assert_eq!(report.my_deaths, 1);
        assert_eq!(report.frequent_teammates.len(), 1);
        assert_eq!(report.frequent_teammates[0].name, "BuddyTwo");
        assert_eq!(report.frequent_teammates[0].matches_seen, 2);
        assert_eq!(report.frequent_opponents[0].name, "RivalGuy");
        assert_eq!(report.frequent_opponents[0].matches_seen, 2);
        assert_eq!(report.frequent_opponents[0].killed_by_me, 1);
        assert_eq!(report.frequent_opponents[0].killed_me, 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn late_match_id_binding_migrates_manual_file_without_doubling() {
        let dir = std::env::temp_dir().join(format!(
            "pubg_matchlog_migrate_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let started = now_unix_secs();
        let mut t = MatchTracker::new(2);
        t.started_at_unix = Some(started);
        t.detected_my_nick = Some("HeroOne".into());
        t.my_team_id = Some(1);
        t.events.push(MatchEvent {
            id: 1,
            ts_label: "00:05".into(),
            at_ms: 5_000,
            last_seen_ms: None,
            attacker_width_px: 0,
            victim_width_px: 0,
            consensus_locked: false,
            restored: false,
            weapon_score: 0.0,
            weapon_hits: 0,
            confirmed_player_attack: false,
            seen_with_death: false,
            victim_team_votes: Vec::new(),
            attacker_team_votes: Vec::new(),
            attacker_team: Some(1),
            attacker_name: Some("HeroOne".into()),
            victim_team: 8,
            victim_name: "TargetOne".into(),
            action: "kill".into(),
            headshot: false,
            weapon_name: Some("M416".into()),
            weapon_icon: None,
            is_own_team: true,
            is_wipe_credit: false,
        });

        // 1. Autosave before Match ID is recognized -> creates manual_<hhmmss>.json
        let manual_path = save_match_record(&dir, &t, 5_000).unwrap();
        assert!(manual_path.is_file());
        assert!(manual_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("manual_"));

        let manual_id = manual_path.file_stem().unwrap().to_str().unwrap();
        let date = unix_to_local_ymd(started);
        set_match_outcome(&dir, &date, manual_id, "win").unwrap();

        // 2. After an archive outage, replay migrates the temporary record and its outcome.
        t.current_match_id = Some("abc123".into());
        let queued = build_match_record(&t, 8_000, None);
        use std::os::windows::fs::OpenOptionsExt;
        let reader = fs::OpenOptions::new().read(true).share_mode(1).open(&manual_path).unwrap();
        assert!(save_existing_match_record(&dir, &queued).is_err());
        drop(reader);
        let final_path = save_existing_match_record(&dir, &queued).unwrap();
        assert!(final_path.is_file());
        assert!(!manual_path.exists());
        let saved = load_match_detail(&dir, &date, "abc123").unwrap();
        assert!(saved.outcome_manual);
        assert_eq!(saved.outcome, "win");

        let report = compute_analytics(&dir, 30, 0);
        assert_eq!(report.total_matches, 1);
        assert_eq!(report.total_events, 1);
        assert_eq!(report.match_series[0].match_id, "abc123");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn teammate_kill_counts_as_squad_only_when_my_nick_unknown() {
        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(2, "PartnerOnly".into())]);
        t.started_at_unix = Some(now_unix_secs());
        t.events.push(MatchEvent {
            id: 1,
            ts_label: "00:10".into(),
            at_ms: 10_000,
            last_seen_ms: None,
            attacker_width_px: 0,
            victim_width_px: 0,
            consensus_locked: false,
            restored: false,
            weapon_score: 0.0,
            weapon_hits: 0,
            confirmed_player_attack: false,
            seen_with_death: false,
            victim_team_votes: Vec::new(),
            attacker_team_votes: Vec::new(),
            attacker_team: Some(4),
            attacker_name: Some("PartnerOnly".into()),
            victim_team: 9,
            victim_name: "OpponentX".into(),
            action: "kill".into(),
            headshot: true,
            weapon_name: Some("AKM".into()),
            weapon_icon: None,
            is_own_team: true,
            is_wipe_credit: false,
        });
        t.recompute_own_team();

        let rec = build_match_record(&t, 10_000, None);
        assert_eq!(rec.my_nick, None);
        assert_eq!(rec.my_kills, 0);
        assert_eq!(rec.my_headshots, 0);
        assert_eq!(rec.squad_kills, 1);

        // Analytics must still count teammate kills & weapons even when my_nick is None
        let dir = std::env::temp_dir().join(format!(
            "pubg_matchlog_teammate_nonick_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        save_match_record(&dir, &t, 10_000).unwrap();
        let report = compute_analytics(&dir, 30, 0);
        assert_eq!(report.frequent_teammates.len(), 1);
        assert_eq!(report.frequent_teammates[0].name, "PartnerOnly");
        assert_eq!(report.frequent_teammates[0].total_kills_seen, 1);
        assert_eq!(report.frequent_teammates[0].fav_weapon.as_deref(), Some("AKM"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn solo_setting_survives_reload_and_archive_filter() {
        let mut settings: crate::settings::AppSettings =
            serde_json::from_str(r#"{"team_size":1}"#).unwrap();
        settings.sanitize();
        assert_eq!(settings.team_size, 1);
        let mut tracker = MatchTracker::new(settings.team_size);
        tracker.current_match_id = Some("abc123".into());
        tracker.set_detected_my_nick("SoloPlayer");
        let record = build_match_record(&tracker, 1_000, None);
        assert_eq!(record.teams[0].estimated_alive, 1);
        assert_eq!(record.teams[0].unknown_slots, 0);
        let mut legacy = record;
        legacy.own_roster.insert(0, "PreviousPartner".into());
        legacy.squad_kills = 99;
        let normalized = parse_record(&serde_json::to_string(&legacy).unwrap()).unwrap();
        assert_eq!(normalized.own_roster, ["SoloPlayer"]);
        assert_eq!(normalized.squad_kills, 0);
        let dir = std::env::temp_dir().join(format!("pubg_solo_{}_{}", std::process::id(), now_unix_secs()));
        save_match_record(&dir, &tracker, 1_000).unwrap();
        assert_eq!(compute_analytics(&dir, 30, 1).total_matches, 1);
        assert_eq!(compute_analytics(&dir, 30, 2).total_matches, 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn undermanned_squad_in_1v1_is_not_marked_as_win() {
        let mut t = MatchTracker::new(2);
        t.detected_my_nick = Some("SoloDuoPlayer".into());
        t.hud_alive = Some(2);
        t.min_hud_alive = Some(2);
        let rec = build_match_record(&t, 10_000, None);
        assert_eq!(rec.outcome, "unknown");

        t.hud_alive = Some(1);
        t.min_hud_alive = Some(1);
        let rec_win = build_match_record(&t, 15_000, None);
        assert_eq!(rec_win.outcome, "win");
    }

    #[test]
    fn merge_archive_records_preserves_finish_to_kill_and_dedupes_over_40_events() {
        let make_ev = |id: u64, vic: &str, act: &str, weap: Option<&str>| MatchEvent {
            id,
            ts_label: "01:00".into(),
            at_ms: id * 61_000,
            last_seen_ms: None,
            attacker_width_px: 0,
            victim_width_px: 0,
            consensus_locked: false,
            restored: false,
            weapon_score: 0.0,
            weapon_hits: 0,
            confirmed_player_attack: false,
            seen_with_death: false,
            victim_team_votes: Vec::new(),
            attacker_team_votes: Vec::new(),
            attacker_team: Some(1),
            attacker_name: Some("HeroOne".into()),
            victim_team: 5,
            victim_name: vic.into(),
            action: act.into(),
            headshot: false,
            weapon_name: weap.map(|s| s.into()),
            weapon_icon: None,
            is_own_team: true,
            is_wipe_credit: weap.is_none(),
        };
        let mut t_old = MatchTracker::new(2);
        t_old.current_match_id = Some("abc123".into());
        t_old.started_at_unix = Some(1_700_000_000);
        t_old.events.push(make_ev(1, "Player#5", "finish", None));
        for i in 2..=45 {
            t_old.events.push(make_ev(i, &format!("Enemy{i:02}"), "kill", Some("M416")));
        }
        let older = build_match_record(&t_old, 45 * 61_000, None);

        let mut newer = older.clone();
        newer.updated_at_unix += 10;
        newer.events[0] = make_ev(1, "UpgradedEnemy", "kill", Some("AKM"));

        let merged = merge_archive_records(&older, &newer);
        assert_eq!(merged.events.len(), 45);
        assert_eq!(merged.events[0].victim_name, "UpgradedEnemy");
        assert_eq!(merged.events[0].action, "kill");
        assert_eq!(merged.events[0].weapon_name.as_deref(), Some("AKM"));
        assert!(!merged.events[0].is_wipe_credit);

        // A later slot consensus can change the attacker name on an already archived knock.
        let mut before = older.clone();
        before.events[0].action = "knock".into();
        before.events[0].attacker_name = Some("SkyXVZer".into());
        let mut after = before.clone();
        after.events[0].attacker_name = Some("SkyABCer".into());
        let merged = merge_archive_records(&before, &after);
        assert_eq!(merged.events.len(), before.events.len());
        assert_eq!(merged.events[0].attacker_name.as_deref(), Some("SkyABCer"));

        // Separated fragments of the same match should keep full event span duration
        let mut frag_a = older.clone();
        frag_a.events = vec![make_ev(1, "AlphaEnemy", "kill", Some("M416"))];
        frag_a.events[0].at_ms = 1_700_000_000_000;
        frag_a.duration_secs = 60;
        let mut frag_b = older.clone();
        frag_b.events = vec![make_ev(2, "BravoEnemy", "kill", Some("AKM"))];
        frag_b.events[0].at_ms = 1_700_000_900_000;
        frag_b.duration_secs = 120;
        let span_merged = merge_archive_records(&frag_a, &frag_b);
        assert_eq!(span_merged.events.len(), 2);
        assert_eq!(span_merged.duration_secs, 900);
    }

    #[test]
    fn analytics_excludes_self_ocr_variants_from_teammates_and_opponents() {
        let dir = std::env::temp_dir().join(format!(
            "pubg_matchlog_self_ocr_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut t = MatchTracker::new(2);
        t.current_match_id = Some("fff111".into());
        t.started_at_unix = Some(now_unix_secs() - 120);
        t.detected_my_nick = Some("HammerFace".into());
        t.set_manual_nicknames(&["HammerFace".into(), "BuddyTwo".into()]);
        t.events.push(MatchEvent {
            id: 1,
            ts_label: "00:10".into(),
            at_ms: 10_000,
            last_seen_ms: None,
            attacker_width_px: 0,
            victim_width_px: 0,
            consensus_locked: false,
            restored: false,
            weapon_score: 0.0,
            weapon_hits: 0,
            confirmed_player_attack: false,
            seen_with_death: false,
            victim_team_votes: Vec::new(),
            attacker_team_votes: Vec::new(),
            attacker_team: Some(3),
            attacker_name: Some("HarnmerFacc".into()), // OCR variant of HammerFace
            victim_team: 9,
            victim_name: "RivalPlayer".into(),
            action: "kill".into(),
            headshot: false,
            weapon_name: Some("M416".into()),
            weapon_icon: None,
            is_own_team: true,
            is_wipe_credit: false,
        });
        t.events.push(MatchEvent {
            id: 2,
            ts_label: "00:20".into(),
            at_ms: 20_000,
            last_seen_ms: None,
            attacker_width_px: 0,
            victim_width_px: 0,
            consensus_locked: false,
            restored: false,
            weapon_score: 0.0,
            weapon_hits: 0,
            confirmed_player_attack: false,
            seen_with_death: false,
            victim_team_votes: Vec::new(),
            attacker_team_votes: Vec::new(),
            attacker_team: Some(9),
            attacker_name: Some("RivalPlayer".into()),
            victim_team: 3,
            victim_name: "HarnmerFacc".into(),
            action: "kill".into(),
            headshot: false,
            weapon_name: Some("AKM".into()),
            weapon_icon: None,
            is_own_team: true,
            is_wipe_credit: false,
        });
        t.recompute_own_team();
        save_match_record(&dir, &t, 20_000).unwrap();

        let report = compute_analytics(&dir, 30, 0);
        assert_eq!(report.my_kills, 1);
        assert_eq!(report.my_deaths, 1);
        assert_eq!(report.frequent_teammates.len(), 1);
        assert_eq!(report.frequent_teammates[0].name, "BuddyTwo");
        assert!(report
            .frequent_opponents
            .iter()
            .all(|o| o.name != "HarnmerFacc" && o.name != "HammerFace"));

        // Teammate OCR variant in a second match must merge in frequent_teammates and stay out of opponents
        let mut t2 = MatchTracker::new(2);
        t2.current_match_id = Some("fff222".into());
        t2.started_at_unix = Some(now_unix_secs() - 60);
        t2.detected_my_nick = Some("HammerFace".into());
        t2.set_manual_nicknames(&["HammerFace".into(), "BuddyTwc".into()]);
        t2.events.push(MatchEvent {
            id: 1,
            ts_label: "00:10".into(),
            at_ms: 10_000,
            last_seen_ms: None,
            attacker_width_px: 0,
            victim_width_px: 0,
            consensus_locked: false,
            restored: false,
            weapon_score: 0.0,
            weapon_hits: 0,
            confirmed_player_attack: false,
            seen_with_death: false,
            victim_team_votes: Vec::new(),
            attacker_team_votes: Vec::new(),
            attacker_team: Some(71), // misread badge on teammate kill
            attacker_name: Some("BuddyTwc".into()),
            victim_team: 9,
            victim_name: "RivalPlayer".into(),
            action: "kill".into(),
            headshot: false,
            weapon_name: Some("M416".into()),
            weapon_icon: None,
            is_own_team: true,
            is_wipe_credit: false,
        });
        t2.my_team_id = Some(3);
        save_match_record(&dir, &t2, 10_000).unwrap();

        let report2 = compute_analytics(&dir, 30, 0);
        assert_eq!(report2.frequent_teammates.len(), 1);
        assert_eq!(report2.frequent_teammates[0].matches_seen, 2);
        assert!(report2
            .frequent_opponents
            .iter()
            .all(|o| o.name != "BuddyTwc" && o.name != "BuddyTwo"));
        // Teammate kill with misread badge must still count in squad_kills
        assert_eq!(report2.squad_kills, 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_archive_preserves_rich_fields_win_and_rejects_reserved_ids() {
        let mut t_old = MatchTracker::new(2);
        t_old.current_match_id = Some("abc123".into());
        t_old.started_at_unix = Some(1_700_000_000);
        t_old.detected_my_nick = Some("HeroOne".into());
        t_old.my_team_id = Some(1);
        t_old.set_manual_nicknames(&["HeroOne".into(), "BuddyTwo".into()]);
        t_old.hud_alive = Some(2);
        t_old.min_hud_alive = Some(2);
        t_old.events.push(MatchEvent {
            id: 1,
            ts_label: "00:10".into(),
            at_ms: 10_000,
            last_seen_ms: Some(12_000),
            attacker_width_px: 0,
            victim_width_px: 0,
            consensus_locked: false,
            restored: false,
            weapon_score: 0.0,
            weapon_hits: 0,
            confirmed_player_attack: false,
            seen_with_death: false,
            victim_team_votes: Vec::new(),
            attacker_team_votes: Vec::new(),
            attacker_team: Some(1),
            attacker_name: Some("HeroOne".into()),
            victim_team: 4,
            victim_name: "x_Oi!b".into(),
            action: "kill".into(),
            headshot: true,
            weapon_name: Some("AWM".into()),
            weapon_icon: Some("weapons/main/Item_Weapon_AWM_C.png".into()),
            is_own_team: true,
            is_wipe_credit: false,
        });
        let older = build_match_record(&t_old, 12_000, None);
        assert_eq!(older.outcome, "win");

        // Newer snapshot has higher min_hud_alive and loosely-upgraded victim name at same at_ms
        let mut newer = older.clone();
        newer.updated_at_unix += 5;
        newer.min_hud_alive = Some(10);
        newer.outcome = "unknown".into();
        newer.events[0].victim_name = "x_Gih".into();
        newer.events[0].headshot = false;

        let merged = merge_archive_records(&older, &newer);
        assert_eq!(merged.events.len(), 1);
        assert_eq!(merged.min_hud_alive, Some(2));
        assert_eq!(merged.outcome, "win");

        // Reserved DOS device names and empty IDs must be rejected on lookup/mutation
        let dir = std::env::temp_dir().join(format!("pubg_matchlog_badid_{}", std::process::id()));
        assert!(load_match_detail(&dir, "2026-12-10", "").is_none());
        assert!(load_match_detail(&dir, "2026-12-10", "..").is_none());
        assert!(load_match_detail(&dir, "2026-12-10", "NUL").is_none());
        assert!(set_match_outcome(&dir, "2026-12-10", "CON", "win").is_err());
    }

    #[test]
    fn merge_preserves_duplicate_key_events_and_solo_analytics_has_no_teammates() {
        let mut t = MatchTracker::new(2);
        t.current_match_id = Some("dup123".into());
        t.started_at_unix = Some(1_700_000_000);
        let make_ph = |id: u64| MatchEvent {
            id,
            ts_label: "00:10".into(),
            at_ms: 10_000,
            last_seen_ms: Some(10_500),
            attacker_width_px: 0,
            victim_width_px: 0,
            consensus_locked: false,
            restored: false,
            weapon_score: 0.0,
            weapon_hits: 0,
            confirmed_player_attack: false,
            seen_with_death: false,
            victim_team_votes: Vec::new(),
            attacker_team_votes: Vec::new(),
            attacker_team: Some(3),
            attacker_name: Some("SniperOne".into()),
            victim_team: 12,
            victim_name: "Player#12".into(),
            action: "kill".into(),
            headshot: false,
            weapon_name: Some("Frag Grenade".into()),
            weapon_icon: Some("weapons/throwable/Item_Weapon_Grenade_C.png".into()),
            is_own_team: false,
            is_wipe_credit: false,
        };
        t.events.push(make_ph(1));
        t.events.push(make_ph(2));
        let older = build_match_record(&t, 12_000, None);
        let mut newer = older.clone();
        newer.updated_at_unix += 5;
        newer.events.pop(); // only 1 of 2 duplicate-key events present in newer
        let merged = merge_archive_records(&older, &newer);
        assert_eq!(merged.events.len(), 2);

        // Solo match with multiple manual nicknames must never report frequent_teammates
        let mut solo = MatchTracker::new(1);
        solo.current_match_id = Some("sol999".into());
        solo.started_at_unix = Some(1_700_000_100);
        solo.detected_my_nick = Some("SoloHero".into());
        solo.set_manual_nicknames(&["SoloHero".into(), "AltAccount".into()]);
        solo.my_team_id = Some(5);
        let solo_dir = std::env::temp_dir().join(format!("pubg_matchlog_solo_an_{}", std::process::id()));
        let _ = fs::remove_dir_all(&solo_dir);
        save_match_record(&solo_dir, &solo, 15_000).unwrap();
        let report = compute_analytics(&solo_dir, 0, 1);
        assert!(report.frequent_teammates.is_empty());
        let _ = fs::remove_dir_all(&solo_dir);
    }

    #[test]
    fn merge_preserves_none_my_nick_legacy_slots_and_newer_team_colors() {
        let mut t = MatchTracker::new(2);
        t.current_match_id = Some("mrg090".into());
        t.started_at_unix = Some(1_700_000_200);
        t.team_colors.insert(12, [10, 20, 30]);
        t.team_colors.insert(7, [70, 80, 90]);
        t.events.push(MatchEvent {
            id: 1,
            ts_label: "00:15".into(),
            at_ms: 15_000,
            last_seen_ms: Some(15_500),
            attacker_width_px: 0,
            victim_width_px: 0,
            consensus_locked: false,
            restored: false,
            weapon_score: 0.0,
            weapon_hits: 0,
            confirmed_player_attack: false,
            seen_with_death: false,
            victim_team_votes: Vec::new(),
            attacker_team_votes: Vec::new(),
            attacker_team: Some(4),
            attacker_name: Some("PartnerOnly".into()),
            victim_team: 12,
            victim_name: "EnemyOne".into(),
            action: "kill".into(),
            headshot: false,
            weapon_name: Some("M416".into()),
            weapon_icon: None,
            is_own_team: true,
            is_wipe_credit: false,
        });

        let mut older = build_match_record(&t, 16_000, None);
        older.my_nick = None;
        older.my_team_id = Some(4);
        older.own_roster = vec!["PartnerOnly".into()];
        older.squad_slots = None; // legacy archive format
        older.min_hud_alive = Some(30);

        let mut newer = older.clone();
        newer.updated_at_unix += 10;
        newer.min_hud_alive = Some(40); // triggers Branch 1 rebuild (meta_changed)
        newer.team_colors.clear();
        newer.team_colors.insert(12, [200, 210, 220]);

        let merged = merge_archive_records(&older, &newer);
        assert_eq!(merged.my_nick, None, "teammate must not be promoted to my_nick");
        assert_eq!(merged.my_kills, 0, "teammate kill must not count as personal kill");
        assert!(
            merged.own_roster.iter().any(|n| n == "PartnerOnly"),
            "legacy own_roster teammate must survive merge"
        );
        assert!(
            merged
                .squad_slots
                .as_ref()
                .is_some_and(|s| s.iter().flatten().any(|n| n == "PartnerOnly")),
            "legacy teammate must be preserved in squad_slots"
        );
        assert_eq!(merged.team_colors.get(&12), Some(&[200, 210, 220]));
        assert_eq!(merged.team_colors.get(&7), Some(&[70, 80, 90]));

        // Branch 2 (non-superset events): older and newer have disjoint events, my_nick stays None
        let mut newer_disjoint = newer.clone();
        newer_disjoint.events[0].id = 2;
        newer_disjoint.events[0].at_ms = 25_000;
        newer_disjoint.events[0].victim_team = 15;
        newer_disjoint.events[0].victim_name = "EnemyTwo".into();
        let merged2 = merge_archive_records(&older, &newer_disjoint);
        assert_eq!(merged2.events.len(), 2);
        assert_eq!(merged2.my_nick, None);
        assert_eq!(merged2.my_kills, 0);
        assert!(merged2.squad_slots.as_ref().is_some_and(|s| s.iter().flatten().any(|n| n == "PartnerOnly")));
        assert_eq!(merged2.team_colors.get(&12), Some(&[200, 210, 220]));
        assert_eq!(merged2.team_colors.get(&7), Some(&[70, 80, 90]));
    }

    #[test]
    fn merge_branch2_preserves_simultaneous_placeholders_my_team_id_and_short_key() {
        let mut t = MatchTracker::new(2);
        t.current_match_id = Some("br2key".into());
        t.started_at_unix = Some(1_700_000_500);
        t.my_team_id = Some(6);
        let make_ph = |id: u64, confirmed_attack: bool| MatchEvent {
            id,
            ts_label: "00:20".into(),
            at_ms: 20_000,
            last_seen_ms: Some(20_500),
            attacker_width_px: 0,
            victim_width_px: 0,
            consensus_locked: false,
            restored: false,
            weapon_score: 0.75,
            weapon_hits: 2,
            confirmed_player_attack: confirmed_attack,
            seen_with_death: false,
            victim_team_votes: Vec::new(),
            attacker_team_votes: Vec::new(),
            attacker_team: Some(6),
            attacker_name: Some("AlphaHero".into()),
            victim_team: 12,
            victim_name: "Player#12".into(),
            action: "kill".into(),
            headshot: false,
            weapon_name: Some("Frag Grenade".into()),
            weapon_icon: None,
            is_own_team: true,
            is_wipe_credit: false,
        };
        t.events.push(make_ph(1, true));
        t.events.push(make_ph(2, false));
        let mut older = build_match_record(&t, 21_000, None);
        older.own_roster = vec!["AlphaHero".into(), "LegacyMate".into()];
        older.squad_slots = None;

        // Disjoint newer snapshot triggers Branch 2, loses my_team_id, and has a distinct event
        let mut newer = older.clone();
        newer.updated_at_unix += 10;
        newer.my_team_id = None;
        newer.squad_slots = Some([Some("AlphaHero".into()), None, None, None]);
        newer.events = vec![MatchEvent {
            id: 3,
            at_ms: 30_000,
            victim_team: 19,
            victim_name: "DistinctEnemy".into(),
            ..make_ph(3, false)
        }];
        let merged = merge_archive_records(&older, &newer);
        assert_eq!(merged.events.len(), 3, "both simultaneous Player#12 events must survive Branch 2");
        assert_eq!(merged.my_team_id, Some(6), "my_team_id must fall back to older when newer is None");
        assert!(merged.events.iter().any(|e| e.confirmed_player_attack));

        // Branch 1A: newer is superset with Some(squad_slots) still backfills legacy older.own_roster
        let mut newer_sup = older.clone();
        newer_sup.updated_at_unix += 20;
        newer_sup.squad_slots = Some([Some("AlphaHero".into()), None, None, None]);
        newer_sup.events[0].confirmed_player_attack = false;
        let merged_1a = merge_archive_records(&older, &newer_sup);
        assert!(merged_1a.events[0].confirmed_player_attack);
        assert!(merged_1a
            .squad_slots
            .as_ref()
            .is_some_and(|s| s.iter().flatten().any(|n| n == "LegacyMate")));

        // Post-reset key on a 32-char base_id must still stay unique and within filename cap
        let dir = std::env::temp_dir().join(format!("pubg_matchlog_longkey_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let long_base = "abcdefghijklmnopqrstuvwxyz123456";
        let k1 = unique_post_reset_archive_key(&dir, "2026-12-27", long_base, 1_700_000_500, &[]);
        assert!(k1.len() <= 32);
        let k2 = unique_post_reset_archive_key(
            &dir,
            "2026-12-27",
            long_base,
            1_700_000_500,
            &[MatchRecord { match_id: k1.clone(), date: "2026-12-27".into(), ..older }],
        );
        assert_ne!(k1, k2);
        assert!(k2.len() <= 32);
        let _ = fs::remove_dir_all(&dir);
    }
}
