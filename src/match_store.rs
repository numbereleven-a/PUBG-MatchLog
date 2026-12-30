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
    is_cause_only_weapon, is_weak_name, name_quality, names_similar, normalize_nick_core, same_spelling, should_upgrade_name,
    MatchEvent, MatchTracker, TeamCard,
};

const SCHEMA_VERSION: u32 = 1;

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionState {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub team_colors: BTreeMap<u8, [u8; 3]>,
    pub schema_version: u32,
    pub match_id: Option<String>,
    #[serde(default)]
    pub archive_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_from: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub provisional: bool,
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
    #[serde(default, skip_serializing_if = "is_false")]
    pub from_video: bool,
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
    pub from_video: bool,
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

fn max_days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Shifts a civil `YYYY-MM-DD` date by `delta_days` without relying on local timezone/DST offsets.
fn shift_civil_ymd(ymd: &str, delta_days: i64) -> Option<String> {
    let mut parts = ymd.split('-');
    let ys = parts.next()?;
    let ms = parts.next()?;
    let ds = parts.next()?;
    if parts.next().is_some()
        || ys.len() != 4
        || ms.len() != 2
        || ds.len() != 2
        || !ys.bytes().all(|b| b.is_ascii_digit())
        || !ms.bytes().all(|b| b.is_ascii_digit())
        || !ds.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let y: i64 = ys.parse().ok()?;
    let m: u32 = ms.parse().ok()?;
    let d: u32 = ds.parse().ok()?;
    if !(1601..=9999).contains(&y)
        || !(1..=12).contains(&m)
        || d == 0
        || d > max_days_in_month(y, m)
    {
        return None;
    }
    let y_adj = y - i64::from(m <= 2);
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = (y_adj - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + (d as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = (era * 146_097 + (doe as i64) - 719_468).checked_add(delta_days)?;

    let z = days.checked_add(719_468)?;
    if z < 0 {
        return None;
    }
    let era2 = z / 146_097;
    let doe2 = (z - era2 * 146_097) as u64;
    let yoe2 = (doe2 - doe2 / 1460 + doe2 / 36524 - doe2 / 146_096) / 365;
    let y2 = yoe2 as i64 + era2 * 400;
    let doy2 = doe2 - (365 * yoe2 + yoe2 / 4 - yoe2 / 100);
    let mp2 = (5 * doy2 + 2) / 153;
    let d2 = doy2 - (153 * mp2 + 2) / 5 + 1;
    let m2 = if mp2 < 10 { mp2 + 3 } else { mp2 - 9 };
    let year2 = y2 + i64::from(m2 <= 2);
    if !(1601..=9999).contains(&year2) {
        return None;
    }
    Some(format!("{year2:04}-{m2:02}-{d2:02}"))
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
            reset_from: tracker.reset_from.clone(),
            provisional: tracker.provisional,
            date: unix_to_local_ymd(started),
            started_at_unix: started,
            pre_bind_started_unix: tracker.pre_bind_started_unix,
            updated_at_unix: tracker.proposed_match.as_ref()
                .and_then(|next| next.started_at_unix).unwrap_or(now).min(now),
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

pub fn clear_session_state(base_dir: &Path) -> Result<(), String> {
    match fs::remove_file(base_dir.join("session_state.json")) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("remove session_state.json: {e}")),
    }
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
        let flat_matches_date = safe_date.len() != 10
            || fs::read_to_string(&flat)
                .ok()
                .and_then(|raw| parse_record(&raw).ok())
                .is_some_and(|rec| rec.date == safe_date);
        if flat_matches_date {
            return Some(flat);
        }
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
            .map(|me| ev.personal_sides(me, self.my_team_id, &self.own_roster)).unwrap_or_default();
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
    logical_now_ms: u64,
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

    let end = tracker.proposed_match.as_ref()
        .and_then(|next| next.started_at_unix).unwrap_or(now).min(now);
    let duration_secs = if tracker.use_absolute_ts {
        let logical_now_ms = tracker.video_end_ms(logical_now_ms);
        let end_ms = tracker
            .events
            .last()
            .map(|e| e.at_ms.max(logical_now_ms))
            .unwrap_or(logical_now_ms);
        let first_ev_ms = tracker.events.first().map(|e| e.at_ms);
        let origin_ms = match (tracker.match_start_ms(), first_ev_ms) {
            (Some(s), Some(f)) => s.min(f),
            (Some(s), None) => s,
            (None, Some(f)) => f,
            (None, None) => end_ms,
        };
        end_ms.saturating_sub(origin_ms) / 1000
    } else if let (Some(first), Some(last)) = (tracker.events.first(), tracker.events.last()) {
        (last.at_ms.saturating_sub(first.at_ms) / 1000).max(end.saturating_sub(started))
    } else {
        end.saturating_sub(started)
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
        from_video: tracker.use_absolute_ts,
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
            if ha > 0 && known_alive > 0 && (ha as usize) == known_alive {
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

fn suffixed_archive_key(base_id: &str, tag: char, started_unix: u64) -> String {
    // Leave room for the time and a numeric suffix in the 32-character filename limit.
    let clean_base: String = sanitize_id_for_filename(base_id).chars().take(18).collect();
    format!("{clean_base}_{tag}{}", unix_to_local_hhmmss(started_unix))
}

fn dated_archive_key(base_id: &str, started_unix: u64) -> String {
    suffixed_archive_key(base_id, 'd', started_unix)
}

fn video_archive_key(base_id: &str, started_unix: u64) -> String {
    suffixed_archive_key(base_id, 'v', started_unix)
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
    let stem = suffixed_archive_key(base_id, 'r', started_unix);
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

/// Generates a unique archive key when the same on-screen Match ID is reused on the same day
/// by a distinct live game (> 6h apart), while keeping it discoverable on subsequent re-binds.
pub fn unique_same_day_archive_key(
    archive_dir: &Path,
    date: &str,
    base_id: &str,
    started_unix: u64,
    queued: &[MatchRecord],
) -> String {
    let stem = dated_archive_key(base_id, started_unix);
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
    if tracker.use_absolute_ts {
        return Vec::new();
    }
    manual_archive_paths(archive_dir, tracker.started_at_unix, tracker.pre_bind_started_unix)
        .into_iter()
        .filter(|p| is_owned_live_manual_temp(p, tracker.started_at_unix, tracker.pre_bind_started_unix))
        .collect()
}

fn is_owned_live_manual_temp(
    path: &Path,
    started: Option<u64>,
    pre_bind_started: Option<u64>,
) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(rec) = parse_record(&raw) else {
        return false;
    };
    !rec.from_video
        && rec.match_id.starts_with("manual_")
        && (started.is_some_and(|s| s > 0 && rec.started_at_unix == s)
            || pre_bind_started.is_some_and(|s| s > 0 && rec.started_at_unix == s))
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

pub(crate) fn quarantine_corrupt_file(path: &Path) -> Result<(), String> {
    use windows::core::HSTRING;
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};
    use windows::Win32::Storage::FileSystem::MoveFileW;

    let src = HSTRING::from(path);
    let mut suffix = 0u32;
    loop {
        let mut dst = path.as_os_str().to_os_string();
        dst.push(".corrupt");
        if suffix > 0 {
            dst.push(format!(".{suffix}"));
        }
        // MoveFileW never replaces a destination, even if another writer just created it.
        match unsafe { MoveFileW(&src, &HSTRING::from(dst)) } {
            Ok(()) => return Ok(()),
            Err(e) if e.code() == ERROR_ALREADY_EXISTS.to_hresult()
                || e.code() == ERROR_FILE_EXISTS.to_hresult() => suffix += 1,
            Err(e) => return Err(format!("quarantine {}: {e}", path.display())),
        }
    }
}

pub fn load_archive_backups(base_dir: &Path) -> Result<Vec<MatchRecord>, String> {
    let path = base_dir.join(ARCHIVE_BACKUP_FILE);
    let mut last_err = None;
    for attempt in 0..3 {
        match fs::read_to_string(&path) {
            Ok(raw) => match serde_json::from_str(raw.trim_start_matches('\u{FEFF}')) {
                Ok(records) => return Ok(records),
                Err(_) => {
                    quarantine_corrupt_file(&path)?;
                    return Ok(Vec::new());
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                quarantine_corrupt_file(&path)?;
                return Ok(Vec::new());
            }
            Err(e) => {
                last_err = Some(e);
                if attempt < 2 {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
    Err(last_err.map(|e| e.to_string()).unwrap_or_default())
}

pub fn save_archive_backups(base_dir: &Path, records: &[MatchRecord]) -> Result<(), String> {
    atomic_write_json(&base_dir.join(ARCHIVE_BACKUP_FILE), &records)
}

fn parse_record(raw: &str) -> serde_json::Result<MatchRecord> {
    serde_json::from_str::<MatchRecord>(raw.trim_start_matches('\u{FEFF}'))
        .map(MatchRecord::normalize_roster)
}

fn try_load_match_detail_at(path: &Path) -> Result<Option<MatchRecord>, String> {
    if !path.is_file() {
        return Ok(None);
    }
    let mut last_err = None;
    for attempt in 0..3 {
        match fs::read_to_string(path) {
            Ok(raw) => match parse_record(&raw) {
                Ok(rec) => return Ok(Some(rec)),
                Err(_) => {
                    quarantine_corrupt_file(path)?;
                    return Ok(None);
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                quarantine_corrupt_file(path)?;
                return Ok(None);
            }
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

pub(crate) fn records_same_match(
    a_date: &str,
    a_started: u64,
    b_date: &str,
    b_started: u64,
    match_id: &str,
) -> bool {
    if match_id.starts_with("manual_") || a_started == 0 || b_started == 0 {
        return a_date == b_date;
    }
    a_started.abs_diff(b_started) <= 6 * 3600
}

pub(crate) fn is_same_match_record(a: &MatchRecord, b: &MatchRecord) -> bool {
    if a.from_video != b.from_video || a.match_id != b.match_id {
        return false;
    }
    if a.from_video {
        return a.date == b.date && a.started_at_unix == b.started_at_unix;
    }
    records_same_match(
        &a.date,
        a.started_at_unix,
        &b.date,
        b.started_at_unix,
        &a.match_id,
    )
}

pub fn save_existing_match_record(
    archive_dir: &Path,
    rec: &MatchRecord,
) -> Result<PathBuf, String> {
    let mut loaded_paths: Vec<PathBuf> = Vec::new();
    let mut record = rec.clone();

    let dated_path = match_record_path(archive_dir, &rec.date, &rec.match_id);
    if let Some(existing) = try_load_match_detail_at(&dated_path)? {
        if is_same_match_record(&existing, rec) {
            loaded_paths.push(dated_path.clone());
            record = if existing.updated_at_unix > record.updated_at_unix {
                merge_archive_records(&record, &existing)
            } else {
                merge_archive_records(&existing, &record)
            };
        } else {
            // Manual saves can bypass live restore. Reuse the same separate file on retries,
            // stepping past any unrelated file occupying the stem.
            let stem = dated_archive_key(&rec.match_id, rec.started_at_unix);
            let mut cand = stem.clone();
            let mut suffix = 2u32;
            loop {
                let cand_path = match_record_path(archive_dir, &rec.date, &cand);
                if let Some(cand_rec) = try_load_match_detail_at(&cand_path)? {
                    let mut probe = rec.clone();
                    probe.match_id = cand.clone();
                    if is_same_match_record(&cand_rec, &probe) {
                        break;
                    }
                    cand = format!("{stem}_{suffix}");
                    suffix += 1;
                } else {
                    break;
                }
            }
            record.match_id = cand;
        }
    }
    if let Some(safe_id) = sanitize_existing_id(&record.match_id) {
        let flat = archive_dir.join(format!("{safe_id}.json"));
        if flat != dated_path && flat.is_file() {
            if let Some(flat_rec) = try_load_match_detail_at(&flat)? {
                if is_same_match_record(&flat_rec, &record) {
                    loaded_paths.push(flat);
                    record = if flat_rec.updated_at_unix > record.updated_at_unix {
                        merge_archive_records(&record, &flat_rec)
                    } else {
                        merge_archive_records(&flat_rec, &record)
                    };
                }
            }
        }
    }

    // For real Match IDs, also check both adjacent civil days (DST-independent) in case a
    // cross-midnight outage wrote fragments on either side of midnight.
    if !rec.match_id.starts_with("manual_") && rec.started_at_unix > 0 {
        if let Some(safe_id) = sanitize_existing_id(&record.match_id) {
            for delta in [-1i64, 1i64] {
                let Some(adj_day) = shift_civil_ymd(&rec.date, delta) else {
                    continue;
                };
                let adj_path = archive_dir.join(&adj_day).join(format!("{safe_id}.json"));
                if loaded_paths.iter().any(|p| p == &adj_path) || !adj_path.is_file() {
                    continue;
                }
                if let Some(adj_rec) = try_load_match_detail_at(&adj_path)? {
                    if is_same_match_record(&adj_rec, &record) {
                        loaded_paths.push(adj_path);
                        record = if adj_rec.updated_at_unix > record.updated_at_unix {
                            merge_archive_records(&record, &adj_rec)
                        } else {
                            merge_archive_records(&adj_rec, &record)
                        };
                    }
                }
            }
        }
    }

    let mut path = match_record_path(archive_dir, &record.date, &record.match_id);
    for _ in 0..3 {
        if loaded_paths.iter().any(|p| p == &path) || !path.is_file() {
            break;
        }
        let Some(target_existing) = try_load_match_detail_at(&path)? else {
            break;
        };
        if !is_same_match_record(&target_existing, &record) {
            return Err(format!("archive key already in use: {}", record.match_id));
        }
        loaded_paths.push(path.clone());
        record = if target_existing.updated_at_unix > record.updated_at_unix {
            merge_archive_records(&record, &target_existing)
        } else {
            merge_archive_records(&target_existing, &record)
        };
        path = match_record_path(archive_dir, &record.date, &record.match_id);
    }

    let written = write_match_record(archive_dir, &path, record)?;
    for old in loaded_paths {
        if old != written && old.is_file() {
            match fs::remove_file(&old) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("remove {}: {e}", old.display())),
            }
        }
    }
    Ok(written)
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
    // A replacement identity supersedes the old personal nickname and its
    // inferred team. Preserve independent HUD evidence for actual teammates.
    let mut corrected;
    let older = if older.my_nick.as_ref().zip(newer.my_nick.as_ref()).is_some_and(|(old, new)| {
        !names_similar(old, new) && !newer.own_roster.iter().any(|n| same_spelling(n, old))
    }) {
        corrected = older.clone();
        let old = corrected.my_nick.take().unwrap();
        corrected.my_team_id = None;
        corrected.own_roster.retain(|n| !same_spelling(n, &old));
        &corrected
    } else {
        older
    };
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
            tracker.use_absolute_ts = combined.from_video;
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
            rebuilt.updated_at_unix = older.updated_at_unix.max(newer.updated_at_unix);
            rebuilt
        } else {
            let mut rec = newer.clone();
            rec.events = merged_events;
            rec.hud_alive = cur_hud;
            rec.min_hud_alive = min_hud;
            rec.max_hud_alive = max_hud;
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
        tracker.use_absolute_ts = older.from_video && newer.from_video;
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
        merged.updated_at_unix = older.updated_at_unix.max(newer.updated_at_unix);
        merged
    };
    let (earliest_started, earliest_date) = match (older.started_at_unix, newer.started_at_unix) {
        (0, b) => (b, newer.date.as_str()),
        (a, 0) => (a, older.date.as_str()),
        (a, b) if a <= b => (a, older.date.as_str()),
        (_, b) => (b, newer.date.as_str()),
    };
    record.started_at_unix = earliest_started;
    // Measure both ends from the shared start, including quiet time outside the feed.
    let end_offset = |r: &MatchRecord| {
        r.started_at_unix.saturating_sub(earliest_started).saturating_add(r.duration_secs)
    };
    let event_span = match (record.events.first(), record.events.last()) {
        (Some(first), Some(last)) => last.at_ms.saturating_sub(first.at_ms) / 1000,
        _ => 0,
    };
    record.duration_secs = end_offset(older).max(end_offset(newer)).max(event_span);
    if !earliest_date.is_empty() {
        record.date = earliest_date.to_string();
    }
    record.from_video = older.from_video && newer.from_video;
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
    tracker: &mut MatchTracker,
    logical_now_ms: u64,
) -> Result<PathBuf, String> {
    if !tracker.use_absolute_ts {
        let record = build_match_record(tracker, logical_now_ms, None);
        return save_existing_match_record(archive_dir, &record);
    }

    tracker.started_at_unix.get_or_insert_with(now_unix_secs);
    let mut record = build_match_record(tracker, logical_now_ms, None);
    let mut path = match_record_path(archive_dir, &record.date, &record.match_id);
    // Only this tracker can claim a previous save. A seek or new review drops that
    // association even if the watermark and start second happen to be identical.
    let mut migrate = None;
    if let Some(previous) = tracker.video_archive_path.as_ref().filter(|p| p.parent() == path.parent()) {
        if let Some(saved) = read_archive_file(previous)? {
            if saved.from_video
                && saved.started_at_unix == record.started_at_unix
                && saved.date == record.date
                && previous.file_stem().and_then(|s| s.to_str()) == Some(saved.match_id.as_str())
            {
                if tracker.current_match_id.is_none() || !saved.match_id.starts_with("manual_") {
                    record.match_id = saved.match_id;
                    return write_match_record(archive_dir, previous, record);
                }
                if saved.outcome_manual {
                    record.outcome = saved.outcome;
                    record.outcome_manual = true;
                }
                migrate = Some(previous);
            }
        }
    }

    if path.try_exists().map_err(|e| e.to_string())? {
        let stem = video_archive_key(&record.match_id, record.started_at_unix);
        record.match_id = stem.clone();
        let mut suffix = 2;
        loop {
            path = match_record_path(archive_dir, &record.date, &record.match_id);
            if !path.try_exists().map_err(|e| e.to_string())? {
                break;
            }
            record.match_id = format!("{stem}_{suffix}");
            suffix += 1;
        }
    }
    atomic_write_json(&path, &record)?;
    if let Some(previous) = migrate {
        if let Err(e) = remove_archive_file(previous) {
            // The old save is still intact. Undo the new copy so retrying is idempotent.
            remove_archive_file(&path)?;
            return Err(e);
        }
    }
    tracker.video_archive_path = Some(path.clone());
    Ok(path)
}

fn write_match_record(
    archive_dir: &Path,
    path: &Path,
    mut record: MatchRecord,
) -> Result<PathBuf, String> {
    let mut temp_paths: Vec<PathBuf> = if !record.from_video && !record.match_id.starts_with("manual_") {
        manual_archive_paths(archive_dir, Some(record.started_at_unix), record.pre_bind_started_unix)
            .into_iter()
            .filter(|p| {
                p != path
                    && p.is_file()
                    && is_owned_live_manual_temp(
                        p,
                        Some(record.started_at_unix),
                        record.pre_bind_started_unix,
                    )
            })
            .collect()
    } else {
        Vec::new()
    };
    if !record.from_video {
        if let Some(safe_id) = sanitize_existing_id(&record.match_id) {
            let flat = archive_dir.join(format!("{safe_id}.json"));
            if flat != path && flat.is_file() && !temp_paths.contains(&flat) {
                if fs::read_to_string(&flat)
                    .ok()
                    .and_then(|raw| parse_record(&raw).ok())
                    .is_some_and(|flat_rec| is_same_match_record(&flat_rec, &record))
                {
                    temp_paths.push(flat);
                }
            }
        }
    }

    // Preserve manual Win/Loss override from existing final file or migrated temporary `manual_*` file
    // only when the incoming record does not already carry a manual override.
    if !record.outcome_manual {
        let existing_manual = read_manual_outcome(path)
            .or_else(|| temp_paths.iter().find_map(|p| read_manual_outcome(p)));

        if let Some(outcome) = existing_manual {
            record.outcome = outcome;
            record.outcome_manual = true;
        }
    }
    atomic_write_json(path, &record)?;

    // Only after the final file is written atomically, remove superseded pre-bind `manual_*` temp records!
    for tp in temp_paths {
        fs::remove_file(&tp).map_err(|e| format!("remove {}: {e}", tp.display()))?;
    }
    Ok(path.to_path_buf())
}

pub(crate) fn matches_resumable_base_id(rec_id: &str, query_id: &str) -> bool {
    if rec_id == query_id {
        return true;
    }
    if query_id.starts_with("manual_")
        || query_id.contains("_r")
        || query_id.contains("_d")
        || query_id.contains("_v")
    {
        return false;
    }
    rec_id
        .strip_prefix(query_id)
        .is_some_and(|rest| rest.starts_with("_d"))
}

/// Looks up a previously saved live archive record by Match ID (including same-day `_d*` keys
/// created on ID reuse, while ignoring explicit manual-reset `_r*` keys and video analyses).
/// Merges any same-match fragments across midnight and prefers a record within the 6h window of `near_unix`.
pub fn find_archived_match_near(
    archive_dir: &Path,
    match_id: &str,
    near_unix: Option<u64>,
) -> Option<MatchRecord> {
    let safe_id = sanitize_existing_id(match_id)?;
    let exact_name = format!("{safe_id}.json");
    let allow_same_day_keys = !match_id.starts_with("manual_")
        && !match_id.contains("_r")
        && !match_id.contains("_d")
        && !match_id.contains("_v");
    let same_day_prefix = format!("{safe_id}_d");
    let entries = fs::read_dir(archive_dir).ok()?;
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    // Search newest dates first, then legacy flat file
    dirs.sort();
    dirs.reverse();
    let mut candidates: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        let exact = dir.join(&exact_name);
        if exact.is_file() {
            candidates.push(exact);
        }
        if allow_same_day_keys {
            if let Ok(files) = fs::read_dir(&dir) {
                let mut extra: Vec<PathBuf> = files
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_file()
                            && p.extension().and_then(|s| s.to_str()) == Some("json")
                            && p.file_stem()
                                .and_then(|s| s.to_str())
                                .is_some_and(|stem| stem.starts_with(&same_day_prefix))
                    })
                    .collect();
                extra.sort();
                extra.reverse();
                candidates.extend(extra);
            }
        }
    }
    let flat = archive_dir.join(&exact_name);
    if flat.is_file() {
        candidates.push(flat);
    }

    let mut groups: Vec<MatchRecord> = Vec::new();
    for cand in candidates {
        let Ok(raw) = fs::read_to_string(&cand) else {
            continue;
        };
        let Ok(rec) = parse_record(&raw) else {
            continue;
        };
        if rec.from_video || !matches_resumable_base_id(&rec.match_id, match_id) {
            continue;
        }
        if let Some(existing) = groups.iter_mut().find(|cur| is_same_match_record(cur, &rec)) {
            *existing = if existing.updated_at_unix > rec.updated_at_unix {
                merge_archive_records(&rec, existing)
            } else {
                merge_archive_records(existing, &rec)
            };
        } else {
            groups.push(rec);
        }
    }
    if let Some(near) = near_unix.filter(|&t| t > 0) {
        let near_date = unix_to_local_ymd(near);
        if let Some(in_window) = groups
            .iter()
            .filter(|rec| {
                records_same_match(&near_date, near, &rec.date, rec.started_at_unix, match_id)
            })
            .max_by(|a, b| {
                a.updated_at_unix
                    .cmp(&b.updated_at_unix)
                    .then_with(|| a.started_at_unix.cmp(&b.started_at_unix))
            })
            .cloned()
        {
            return Some(in_window);
        }
    }
    groups.into_iter().max_by(|a, b| {
        a.date
            .cmp(&b.date)
            .then_with(|| a.updated_at_unix.cmp(&b.updated_at_unix))
            .then_with(|| a.started_at_unix.cmp(&b.started_at_unix))
    })
}

/// Looks up a previously saved live archive record by Match ID (searches all date dirs newest-first and flat files,
/// merging any same-match fragments across midnight so a stale locked duplicate never hides earlier/newer events).
#[cfg(test)]
pub fn find_archived_match(archive_dir: &Path, match_id: &str) -> Option<MatchRecord> {
    find_archived_match_near(archive_dir, match_id, None)
}

pub fn load_match_detail(archive_dir: &Path, date: &str, match_id: &str) -> Option<MatchRecord> {
    let path = existing_match_record_path(archive_dir, date, match_id)?;
    let raw = fs::read_to_string(path).ok()?;
    parse_record(&raw).ok()
}

// Mutations must distinguish a missing file from an unreadable or damaged one.
// Unlike the automatic save path, a user selection never quarantines a file.
fn read_archive_file(path: &Path) -> Result<Option<MatchRecord>, String> {
    match fs::read_to_string(path) {
        Ok(raw) => parse_record(&raw).map(Some).map_err(|e| format!("read {}: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

fn remove_archive_file(path: &Path) -> Result<(), String> {
    fs::remove_file(path).map_err(|e| format!("remove {}: {e}", path.display()))
}

#[derive(Debug, Clone, Deserialize)]
pub struct ArchiveTarget {
    pub date: String,
    pub match_id: String,
    pub started_at_unix: u64,
    pub from_video: bool,
}

impl MatchRecord {
    pub fn target(&self) -> ArchiveTarget {
        ArchiveTarget {
            date: self.date.clone(),
            match_id: self.match_id.clone(),
            started_at_unix: self.started_at_unix,
            from_video: self.from_video,
        }
    }
}

struct SelectedMatch {
    primary: PathBuf,
    record: MatchRecord,
    fragments: Vec<PathBuf>,
}

impl SelectedMatch {
    fn consolidate(&self) -> Result<(), String> {
        if !self.fragments.is_empty() {
            // Leave all events in the primary file if any older copy is locked.
            atomic_write_json(&self.primary, &self.record)?;
            for path in &self.fragments {
                remove_archive_file(path)?;
            }
        }
        Ok(())
    }
}

impl ArchiveTarget {
    pub fn matches(&self, rec: &MatchRecord) -> bool {
        self.match_id == rec.match_id && self.from_video == rec.from_video
            && if self.from_video {
                self.date == rec.date && self.started_at_unix == rec.started_at_unix
            } else {
                records_same_match(
                    &self.date, self.started_at_unix, &rec.date, rec.started_at_unix, &self.match_id,
                )
            }
    }

    fn fragments(&self, dir: &Path) -> Result<Vec<(PathBuf, MatchRecord)>, String> {
        if sanitize_existing_id(&self.match_id).as_ref() != Some(&self.match_id)
            || shift_civil_ymd(&self.date, 0).is_none()
        {
            return Err("Invalid archive selection".into());
        }
        let name = format!("{}.json", self.match_id);
        let mut paths = vec![dir.join(&self.date).join(&name), dir.join(&name)];
        if !self.from_video && !self.match_id.starts_with("manual_") {
            for delta in [-1, 1] {
                if let Some(day) = shift_civil_ymd(&self.date, delta) {
                    paths.push(dir.join(day).join(&name));
                }
            }
        }
        let mut records = Vec::new();
        for path in paths {
            if let Some(rec) = read_archive_file(&path)?.filter(|r| self.matches(r)) {
                records.push((path, rec));
            }
        }
        Ok(records)
    }

    fn select(&self, dir: &Path) -> Result<SelectedMatch, String> {
        let mut files = self.fragments(dir)?;
        // An adjacent fragment or a queued copy cannot authenticate a stale table row.
        let index = files.iter().position(|(_, r)| {
            r.date == self.date && r.started_at_unix == self.started_at_unix
        }).ok_or_else(|| "Archive entry changed or no longer exists".to_string())?;
        let (primary, mut record) = files.remove(index);
        files.sort_by_key(|(_, r)| r.started_at_unix);
        let mut fragments = Vec::new();
        for (path, other) in files {
            record = if record.updated_at_unix > other.updated_at_unix {
                merge_archive_records(&other, &record)
            } else {
                merge_archive_records(&record, &other)
            };
            fragments.push(path);
        }
        if record.started_at_unix != self.started_at_unix || record.date != self.date {
            return Err("Archive entry changed, refresh the list".into());
        }
        Ok(SelectedMatch { primary, record, fragments })
    }

    pub fn detail(&self, dir: &Path) -> Result<MatchRecord, String> {
        Ok(self.select(dir)?.record)
    }

    pub fn set_outcome(&self, dir: &Path, outcome: &str) -> Result<(), String> {
        if !matches!(outcome, "win" | "loss" | "unknown") {
            return Err("Invalid outcome".into());
        }
        let mut selected = self.select(dir)?;
        selected.consolidate()?;
        selected.record.outcome = outcome.to_string();
        selected.record.outcome_manual = outcome != "unknown";
        atomic_write_json(&selected.primary, &selected.record)
    }

    pub fn delete(&self, dir: &Path, pending_dir: Option<&Path>) -> Result<(), String> {
        self.delete_with_cleanup(dir, pending_dir, || Ok(()))
    }

    pub fn delete_with_cleanup(
        &self, dir: &Path, pending_dir: Option<&Path>,
        cleanup: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let selected = self.select(dir)?;
        let pending = match pending_dir {
            Some(dir) if !self.from_video => self.fragments(dir)?,
            _ => Vec::new(),
        };
        selected.consolidate()?;
        for (path, _) in pending {
            remove_archive_file(&path)?;
        }
        cleanup()?;
        remove_archive_file(&selected.primary)
    }
}

pub(crate) fn load_archive_files(archive_dir: &Path) -> Vec<MatchRecord> {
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
    records
}

pub fn load_all_matches(archive_dir: &Path) -> Vec<MatchRecord> {
    // A merged file and its locked predecessor can coexist until the next save.
    // Reconcile them before filtering by date or counting events.
    let mut files = load_archive_files(archive_dir);
    files.sort_by(|a, b| {
        a.from_video
            .cmp(&b.from_video)
            .then_with(|| a.match_id.cmp(&b.match_id))
            .then_with(|| a.started_at_unix.cmp(&b.started_at_unix))
    });
    let mut matches: Vec<MatchRecord> = Vec::new();
    for rec in files {
        if let Some(prev) = matches.last_mut().filter(|p| is_same_match_record(p, &rec)) {
            *prev = if prev.updated_at_unix > rec.updated_at_unix {
                merge_archive_records(&rec, prev)
            } else {
                merge_archive_records(prev, &rec)
            };
        } else {
            matches.push(rec);
        }
    }
    matches.sort_by_key(|r| r.started_at_unix);
    matches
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
            from_video: rec.from_video,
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
                    .is_some_and(|me| same_spelling(me, original)
                        || (!rec.own_roster.iter().any(|n| same_spelling(n, me))
                            && names_similar(me, original)));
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
        // Each opponent in a match owns one distinct encounter entry. Across
        // matches allow a unique spelling correction, independent of badge.
        let mut assigned: HashMap<_, String> = HashMap::new();
        let mut opponent_key = |map: &HashMap<String, EncAcc>, team: Option<u8>, raw: &str, name: &str| {
            let identity = (team, crate::nicknames::bare(raw).to_ascii_lowercase());
            if let Some(key) = assigned.get(&identity) {
                return key.clone();
            }
            let spelling = crate::nicknames::bare(name).to_ascii_lowercase();
            let key = if assigned.values().any(|key| key == &spelling) {
                format!("{spelling}/{}", assigned.len())
            } else if map.contains_key(&spelling) {
                spelling
            } else {
                let mut options = map.iter().filter(|(_, acc)| {
                    !acc.matches.contains(&match_key) && names_similar(&acc.display, name)
                });
                match (options.next(), options.next()) {
                    (Some((key, _)), None) => key.clone(),
                    _ => spelling,
                }
            };
            assigned.insert(identity, key.clone());
            key
        };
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
                        let matched_key = opponent_key(&opponents_map, original.attacker_team,
                            original.attacker_name.as_deref().unwrap_or(atk_name), atk_name);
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
                    let matched_key = opponent_key(&opponents_map, Some(original.victim_team),
                        &original.victim_name, &ev.victim_name);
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
        save_match_record(&dir, &mut t1, 5000).unwrap();

        let mut t2 = MatchTracker::new(2);
        t2.current_match_id = Some("bbb222".into());
        t2.detected_my_nick = Some("HeroOne".into());
        t2.started_at_unix = Some(now_unix_secs() - 600);
        t2.set_manual_nicknames(&["HeroOne".into(), "BuddyTwo".into()]);
        t2.events.push(make_ev(1, 5, "RivalGuy", 1, "HeroOne", "kill", "AKM"));
        t2.events.push(make_ev(2, 5, "RivalGuy", 1, "BuddyTwo", "kill", "AKM"));
        t2.recompute_own_team();
        save_match_record(&dir, &mut t2, 5000).unwrap();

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
        let manual_path = save_match_record(&dir, &mut t, 5_000).unwrap();
        assert!(manual_path.is_file());
        assert!(manual_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("manual_"));

        let manual_id = manual_path.file_stem().unwrap().to_str().unwrap();
        let date = unix_to_local_ymd(started);
        let manual = load_match_detail(&dir, &date, manual_id).unwrap();
        manual.target().set_outcome(&dir, "win").unwrap();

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
        save_match_record(&dir, &mut t, 10_000).unwrap();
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
        save_match_record(&dir, &mut tracker, 1_000).unwrap();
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
        save_match_record(&dir, &mut t, 20_000).unwrap();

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
        save_match_record(&dir, &mut t2, 10_000).unwrap();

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
        let mut invalid = older.target();
        invalid.match_id = "CON".into();
        assert!(invalid.set_outcome(&dir, "win").is_err());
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
        save_match_record(&solo_dir, &mut solo, 15_000).unwrap();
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

    #[test]
    fn corrupt_backup_and_match_files_quarantine_and_merge_keeps_earliest_start() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("pubg_matchlog_corrupt_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // 1) Corrupt unsaved_archive_backup.json gets quarantined instead of bricking saves/deletes
        fs::write(dir.join(ARCHIVE_BACKUP_FILE), "{corrupt json").unwrap();
        let backups = load_archive_backups(&dir).unwrap();
        assert!(backups.is_empty());
        assert!(dir.join(format!("{ARCHIVE_BACKUP_FILE}.corrupt")).is_file());

        // 2) Corrupt match archive file gets quarantined so saving a valid record succeeds
        let archive_dir = dir.join("matches");
        let day_dir = archive_dir.join("2026-12-28");
        fs::create_dir_all(&day_dir).unwrap();
        fs::write(day_dir.join("abc123.json"), "{truncated").unwrap();
        let mut t = MatchTracker::new(2);
        t.current_match_id = Some("abc123".into());
        t.started_at_unix = Some(1_700_001_000);
        let mut rec = build_match_record(&t, 10_000, None);
        rec.date = "2026-12-28".into();
        rec.match_id = "abc123".into();
        save_existing_match_record(&archive_dir, &rec).unwrap();
        assert!(day_dir.join("abc123.json.corrupt").is_file());
        assert!(load_match_detail(&archive_dir, "2026-12-28", "abc123").is_some());

        let damaged = day_dir.join("abc123.json");
        let previous = day_dir.join("abc123.json.corrupt");
        fs::write(&damaged, "{partial").unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(0).open(&previous).unwrap();
        save_existing_match_record(&archive_dir, &rec).unwrap();
        drop(held);
        assert_eq!(fs::read_to_string(&previous).unwrap(), "{truncated");
        assert_eq!(fs::read_to_string(day_dir.join("abc123.json.corrupt.1")).unwrap(), "{partial");

        fs::write(&damaged, "{locked").unwrap();
        let held = fs::OpenOptions::new().read(true).share_mode(1).open(&damaged).unwrap();
        assert!(save_existing_match_record(&archive_dir, &rec).is_err());
        drop(held);
        assert_eq!(fs::read_to_string(&damaged).unwrap(), "{locked");
        save_existing_match_record(&archive_dir, &rec).unwrap();

        // 3) merge_archive_records preserves the earlier non-zero started_at_unix
        let mut older = rec.clone();
        older.started_at_unix = 1_700_000_100;
        older.updated_at_unix = 1_700_000_200;
        older.duration_secs = 100;
        let mut newer = rec.clone();
        newer.started_at_unix = 1_700_001_000;
        newer.updated_at_unix = 1_700_001_200;
        newer.duration_secs = 200;
        let merged = merge_archive_records(&older, &newer);
        assert_eq!(merged.started_at_unix, 1_700_000_100);
        assert_eq!(merged.duration_secs, 1_100);

        // 4) Non-UTF-8 corrupt backup and match files are quarantined cleanly
        fs::write(dir.join(ARCHIVE_BACKUP_FILE), [0xFF, 0xFE, 0x00, 0x80]).unwrap();
        assert!(load_archive_backups(&dir).unwrap().is_empty());
        fs::write(day_dir.join("badutf.json"), [0xFF, 0xFE, 0x81]).unwrap();
        let mut rec_utf = rec.clone();
        rec_utf.match_id = "badutf".into();
        save_existing_match_record(&archive_dir, &rec_utf).unwrap();
        assert!(day_dir.join("badutf.json.corrupt").is_file());

        // 5) Midnight-crossing merge keeps record.date aligned with earliest started_at_unix
        let mut pre_mid = rec.clone();
        pre_mid.date = "2026-12-27".into();
        pre_mid.started_at_unix = 1_700_000_100;
        pre_mid.updated_at_unix = 1_700_000_200;
        let mut post_mid = rec.clone();
        post_mid.date = "2026-12-28".into();
        post_mid.started_at_unix = 1_700_000_900;
        post_mid.updated_at_unix = 1_700_001_200;
        let merged_mid = merge_archive_records(&pre_mid, &post_mid);
        assert_eq!(merged_mid.started_at_unix, 1_700_000_100);
        assert_eq!(merged_mid.date, "2026-12-27");

        // 6) save_existing_match_record migrating across dates merges with existing target-date file
        // and removes the superseded source-date file so Analytics never double-counts
        let mut target_prev = pre_mid.clone();
        target_prev.match_id = "mid123".into();
        target_prev.outcome = "win".into();
        target_prev.outcome_manual = true;
        save_existing_match_record(&archive_dir, &target_prev).unwrap();
        let mut stale_next_day = pre_mid.clone();
        stale_next_day.match_id = "mid123".into();
        stale_next_day.date = "2026-12-27".into();
        let stale_path = archive_dir.join("2026-12-28").join("mid123.json");
        atomic_write_json(&stale_path, &stale_next_day).unwrap();
        let mut incoming_next_day = post_mid.clone();
        incoming_next_day.match_id = "mid123".into();
        let written = save_existing_match_record(&archive_dir, &incoming_next_day).unwrap();
        assert_eq!(written, archive_dir.join("2026-12-27").join("mid123.json"));
        assert!(!stale_path.exists(), "superseded post-midnight duplicate must be removed");
        let loaded_mid = load_match_detail(&archive_dir, "2026-12-27", "mid123").unwrap();
        assert_eq!(loaded_mid.outcome, "win");
        assert!(loaded_mid.outcome_manual);

        // 7) Newer outcome_manual override must NOT be clobbered by older on-disk manual outcome
        let mut old_manual = rec.clone();
        old_manual.match_id = "man123".into();
        old_manual.date = "2026-12-28".into();
        old_manual.outcome = "loss".into();
        old_manual.outcome_manual = true;
        old_manual.updated_at_unix = 100;
        save_existing_match_record(&archive_dir, &old_manual).unwrap();
        let mut new_manual = old_manual.clone();
        new_manual.outcome = "win".into();
        new_manual.outcome_manual = true;
        new_manual.updated_at_unix = 200;
        save_existing_match_record(&archive_dir, &new_manual).unwrap();
        let loaded_man = load_match_detail(&archive_dir, "2026-12-28", "man123").unwrap();
        assert_eq!(loaded_man.outcome, "win");
        assert!(loaded_man.outcome_manual);

        // 8) Cross-midnight backup save when rec.date has no file merges into adjacent previous-day file
        let mut prev_day_rec = rec.clone();
        prev_day_rec.match_id = "xmid01".into();
        prev_day_rec.started_at_unix = 1_700_086_100;
        prev_day_rec.updated_at_unix = 1_700_086_200;
        prev_day_rec.date = unix_to_local_ymd(prev_day_rec.started_at_unix.saturating_sub(86_400));
        let prev_day_path = save_existing_match_record(&archive_dir, &prev_day_rec).unwrap();
        let mut next_day_rec = prev_day_rec.clone();
        next_day_rec.started_at_unix = prev_day_rec.started_at_unix + 600;
        next_day_rec.updated_at_unix = prev_day_rec.updated_at_unix + 700;
        next_day_rec.date = unix_to_local_ymd(next_day_rec.started_at_unix);
        assert_ne!(next_day_rec.date, prev_day_rec.date);
        let written_xmid = save_existing_match_record(&archive_dir, &next_day_rec).unwrap();
        assert_eq!(written_xmid, prev_day_path);
        assert!(!archive_dir.join(&next_day_rec.date).join("xmid01.json").exists());

        // 9) Windows read lock on superseded file returns Err instead of silently leaving duplicates
        let mut lock_prev = pre_mid.clone();
        lock_prev.match_id = "lck123".into();
        save_existing_match_record(&archive_dir, &lock_prev).unwrap();
        let lock_stale_path = archive_dir.join("2026-12-28").join("lck123.json");
        atomic_write_json(&lock_stale_path, &lock_prev).unwrap();
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&lock_stale_path)
            .unwrap();
        let mut lock_incoming = post_mid.clone();
        lock_incoming.match_id = "lck123".into();
        assert!(save_existing_match_record(&archive_dir, &lock_incoming).is_err());
        assert_eq!(load_all_matches(&archive_dir).iter().filter(|r| r.match_id == "lck123").count(), 1);
        drop(held);
        save_existing_match_record(&archive_dir, &lock_incoming).unwrap();
        assert!(!lock_stale_path.exists());

        // 10) Symmetric cross-midnight merge (next_day saved first, then prev_day replayed) + civil DST date shift
        assert_eq!(shift_civil_ymd("2026-03-30", -1).as_deref(), Some("2026-03-29"));
        assert_eq!(shift_civil_ymd("2024-03-01", -1).as_deref(), Some("2024-02-29"));
        assert_eq!(shift_civil_ymd("2026-12-31", 1).as_deref(), Some("2027-01-01"));
        let mut sym_next = next_day_rec.clone();
        sym_next.match_id = "xmid02".into();
        sym_next.date = "2026-12-28".into();
        sym_next.started_at_unix = 1_700_086_700;
        sym_next.updated_at_unix = 1_700_086_900;
        let sym_next_path = save_existing_match_record(&archive_dir, &sym_next).unwrap();
        assert!(sym_next_path.is_file());
        let mut sym_prev = prev_day_rec.clone();
        sym_prev.match_id = "xmid02".into();
        sym_prev.date = "2026-12-27".into();
        sym_prev.started_at_unix = 1_700_086_100;
        sym_prev.updated_at_unix = 1_700_086_200;
        let sym_written = save_existing_match_record(&archive_dir, &sym_prev).unwrap();
        assert_eq!(sym_written, archive_dir.join("2026-12-27").join("xmid02.json"));
        assert!(!sym_next_path.exists(), "post-midnight duplicate must be removed when prev-day record arrives");

        // 11) Live save_match_record after midnight reconciles into previous-day file instead of creating duplicate
        let mut live_prev = rec.clone();
        live_prev.match_id = "xmid03".into();
        live_prev.started_at_unix = 1_700_086_100;
        live_prev.updated_at_unix = 1_700_086_200;
        live_prev.date = shift_civil_ymd(&unix_to_local_ymd(live_prev.started_at_unix + 600), -1).unwrap();
        let live_prev_path = save_existing_match_record(&archive_dir, &live_prev).unwrap();
        let mut live_t = MatchTracker::new(2);
        live_t.current_match_id = Some("xmid03".into());
        live_t.started_at_unix = Some(live_prev.started_at_unix + 600);
        let live_written = save_match_record(&archive_dir, &mut live_t, 5_000).unwrap();
        assert_eq!(live_written, live_prev_path);

        // 12) shift_civil_ymd rejects overflow years, malformed signs, and impossible dates
        assert_eq!(shift_civil_ymd("99999999999999999-01-01", 1), None);
        assert_eq!(shift_civil_ymd("+2026-+01-+01", 1), None);
        assert_eq!(shift_civil_ymd("2026-02-29", 0), None);
        assert_eq!(shift_civil_ymd("2026-04-31", 0), None);
        assert_eq!(shift_civil_ymd("2024-02-29", 1).as_deref(), Some("2024-03-01"));

        // 13) find_archived_match merges split cross-midnight fragments & prefers newer prev-day record over stale duplicate
        let mut frag_prev = pre_mid.clone();
        frag_prev.match_id = "fnd123".into();
        frag_prev.date = "2026-12-27".into();
        frag_prev.started_at_unix = 1_700_086_100;
        frag_prev.updated_at_unix = 1_700_087_200;
        frag_prev.outcome = "win".into();
        frag_prev.outcome_manual = true;
        atomic_write_json(&archive_dir.join("2026-12-27").join("fnd123.json"), &frag_prev).unwrap();
        let mut frag_next = post_mid.clone();
        frag_next.match_id = "fnd123".into();
        frag_next.date = "2026-12-28".into();
        frag_next.started_at_unix = 1_700_086_700;
        frag_next.updated_at_unix = 1_700_086_800;
        frag_next.outcome = "unknown".into();
        frag_next.outcome_manual = false;
        atomic_write_json(&archive_dir.join("2026-12-28").join("fnd123.json"), &frag_next).unwrap();
        let found_cross = find_archived_match(&archive_dir, "fnd123").unwrap();
        assert_eq!(found_cross.date, "2026-12-27");
        assert_eq!(found_cross.outcome, "win");
        assert!(found_cross.outcome_manual);
        let matches = load_all_matches(&archive_dir);
        assert_eq!(matches.iter().filter(|r| r.match_id == "fnd123").count(), 1);

        // 14) Legacy flat archive from an unrelated date must NOT be merged into or deleted by a reused 6-char ID,
        // while a same-date flat archive still migrates and cleans up properly
        let mut old_flat = pre_mid.clone();
        old_flat.match_id = "dup777".into();
        old_flat.date = "2026-10-01".into();
        old_flat.started_at_unix = 1_696_161_600;
        old_flat.updated_at_unix = 1_696_161_700;
        old_flat.outcome = "loss".into();
        old_flat.outcome_manual = true;
        let old_flat_path = archive_dir.join("dup777.json");
        atomic_write_json(&old_flat_path, &old_flat).unwrap();

        let mut recent_reused = post_mid.clone();
        recent_reused.match_id = "dup777".into();
        recent_reused.date = "2026-12-28".into();
        recent_reused.started_at_unix = 1_703_775_600;
        recent_reused.updated_at_unix = 1_703_775_700;
        recent_reused.outcome = "unknown".into();
        recent_reused.outcome_manual = false;
        let recent_written = save_existing_match_record(&archive_dir, &recent_reused).unwrap();
        assert_eq!(recent_written, archive_dir.join("2026-12-28").join("dup777.json"));
        assert!(old_flat_path.is_file(), "unrelated legacy flat file must stay intact");
        let loaded_recent = load_match_detail(&archive_dir, "2026-12-28", "dup777").unwrap();
        assert_eq!(loaded_recent.date, "2026-12-28");
        assert_eq!(loaded_recent.outcome, "unknown");
        assert!(!loaded_recent.outcome_manual);
        assert_eq!(load_all_matches(&archive_dir).iter().filter(|r| r.match_id == "dup777").count(), 2);

        // A manual save with auto-archiving disabled can reuse an ID on the same day.
        let mut later = recent_reused.clone();
        later.started_at_unix += 8 * 3600;
        later.updated_at_unix += 8 * 3600;
        let later_path = save_existing_match_record(&archive_dir, &later).unwrap();
        assert_ne!(later_path, recent_written);
        assert_eq!(save_existing_match_record(&archive_dir, &later).unwrap(), later_path);
        assert_eq!(load_match_detail(&archive_dir, &later.date, &later.match_id).unwrap().started_at_unix,
            recent_reused.started_at_unix);

        let mut same_flat = recent_reused.clone();
        same_flat.match_id = "flat01".into();
        same_flat.outcome = "win".into();
        same_flat.outcome_manual = true;
        let same_flat_path = archive_dir.join("flat01.json");
        atomic_write_json(&same_flat_path, &same_flat).unwrap();
        let mut same_incoming = recent_reused.clone();
        same_incoming.match_id = "flat01".into();
        same_incoming.updated_at_unix = recent_reused.updated_at_unix + 100;
        let migrated_flat = save_existing_match_record(&archive_dir, &same_incoming).unwrap();
        assert_eq!(migrated_flat, archive_dir.join("2026-12-28").join("flat01.json"));
        assert!(!same_flat_path.exists(), "same-match flat file must be cleaned up after migration");
        let loaded_flat = load_match_detail(&archive_dir, "2026-12-28", "flat01").unwrap();
        assert_eq!(loaded_flat.outcome, "win");
        assert!(loaded_flat.outcome_manual);

        // 15) existing_match_record_path (load/set_outcome/delete) must NOT fall back to an unrelated-date flat file
        recent_reused.target().delete(&archive_dir, None).unwrap();
        assert!(!archive_dir.join("2026-12-28").join("dup777.json").exists());
        assert!(recent_reused.target().delete(&archive_dir, None).is_err());
        assert!(old_flat_path.is_file(), "repeated delete on 2026-12-28 must not delete 2026-10-01 flat file");
        assert!(load_match_detail(&archive_dir, "2026-12-28", "dup777").is_none());
        assert!(recent_reused.target().set_outcome(&archive_dir, "win").is_err());
        let old_still = load_match_detail(&archive_dir, "2026-10-01", "dup777").unwrap();
        assert_eq!(old_still.outcome, "loss");

        // 16) Video save must NOT overwrite live match of same date & ID; repeated saves update video's own file,
        // and video duration tracks logical video clock rather than wall-clock pause time
        let mut live_v = MatchTracker::new(2);
        live_v.current_match_id = Some("vid123".into());
        live_v.started_at_unix = Some(now_unix_secs().saturating_sub(120));
        let make_ev = |id: u64, at_ms: u64, vic: &str| MatchEvent {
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
            victim_name: vic.into(),
            action: "kill".into(),
            headshot: false,
            weapon_name: Some("M416".into()),
            weapon_icon: None,
            is_own_team: false,
            is_wipe_credit: false,
        };
        live_v.events.push(make_ev(1, 5_000, "LiveVictim1"));
        live_v.events.push(make_ev(2, 12_000, "LiveVictim2"));
        let live_path = save_match_record(&archive_dir, &mut live_v, 12_000).unwrap();

        let mut vod_v = MatchTracker::new(2);
        vod_v.use_absolute_ts = true;
        vod_v.current_match_id = Some("vid123".into());
        vod_v.started_at_unix = live_v.started_at_unix; // simulated 120s wall clock elapsed with pause
        vod_v.events.push(make_ev(1, 0, "LiveVictim1"));
        let vod_path_1 = save_match_record(&archive_dir, &mut vod_v, 20_000).unwrap();
        assert_ne!(vod_path_1, live_path, "video save must not overwrite live match file");
        let live_after = parse_record(&fs::read_to_string(&live_path).unwrap()).unwrap();
        assert_eq!(live_after.events.len(), 2, "live match must keep both kills intact");
        let vod_after_1 = parse_record(&fs::read_to_string(&vod_path_1).unwrap()).unwrap();
        assert!(vod_after_1.from_video);
        assert_eq!(vod_after_1.duration_secs, 20, "video duration must ignore 120s wall-clock pause");
        live_after.target().delete(&archive_dir, None).unwrap();
        vod_v.events.push(make_ev(2, 35_000, "VodVictim2"));
        let vod_path_2 = save_match_record(&archive_dir, &mut vod_v, 40_000).unwrap();
        assert_eq!(vod_path_2, vod_path_1, "repeated saves of same video review update its own file");
        let vod_after_2 = parse_record(&fs::read_to_string(&vod_path_2).unwrap()).unwrap();
        assert_eq!(vod_after_2.events.len(), 2);
        assert_eq!(vod_after_2.duration_secs, 40);
        assert!(!live_path.exists(), "a freed base ID must not duplicate the video");
        // A new review in the same second must not replace the first review.
        vod_v.reset_for_seek();
        vod_v.current_match_id = Some("vid123".into());
        vod_v.started_at_unix = live_v.started_at_unix;
        vod_v.events.push(make_ev(1, 45_000, "AfterSeek"));
        let fresh = save_match_record(&archive_dir, &mut vod_v, 46_000).unwrap();
        vod_v.reset_for_seek();
        vod_v.current_match_id = Some("vid123".into());
        vod_v.started_at_unix = live_v.started_at_unix;
        vod_v.events.push(make_ev(1, 55_000, "AnotherSeek"));
        let other = save_match_record(&archive_dir, &mut vod_v, 56_000).unwrap();
        assert_ne!(other, fresh);
        assert_ne!(other, vod_path_1);
        assert_eq!(read_archive_file(&fresh).unwrap().unwrap().events[0].victim_name, "AfterSeek");

        // 17) Deleting a merged cross-midnight match removes ALL fragments and keeps unrelated matches with same ID
        let mut del_a = pre_mid.clone();
        del_a.match_id = "del999".into();
        del_a.date = "2026-12-27".into();
        del_a.started_at_unix = 1_700_086_100;
        del_a.updated_at_unix = 1_700_086_200;
        del_a.events = vec![make_ev(1, 5_000, "EarlyFinch")];
        let del_a_path = archive_dir.join("2026-12-27").join("del999.json");
        atomic_write_json(&del_a_path, &del_a).unwrap();
        let mut del_b = post_mid.clone();
        del_b.match_id = "del999".into();
        del_b.date = "2026-12-28".into();
        del_b.started_at_unix = 1_700_086_700;
        del_b.updated_at_unix = 1_700_086_900;
        del_b.events = vec![make_ev(2, 9_000, "LateFalcon")];
        del_b.outcome = "win".into();
        del_b.outcome_manual = true;
        let del_b_path = archive_dir.join("2026-12-28").join("del999.json");
        atomic_write_json(&del_b_path, &del_b).unwrap();
        let mut del_other = pre_mid.clone();
        del_other.match_id = "del999".into();
        del_other.date = "2026-10-01".into();
        del_other.started_at_unix = 1_696_161_600;
        del_other.updated_at_unix = 1_696_161_700;
        let del_other_path = archive_dir.join("2026-10-01").join("del999.json");
        atomic_write_json(&del_other_path, &del_other).unwrap();
        for share in [0, 3] {
            let held = fs::OpenOptions::new().read(true).share_mode(share).open(&del_b_path).unwrap();
            assert!(del_a.target().delete(&archive_dir, None).is_err());
            drop(held);
            assert!(del_a_path.exists() && del_b_path.exists());
            assert_eq!(del_a.target().detail(&archive_dir).unwrap().events.len(), 2);
        }
        for outcome in ["loss", "unknown"] {
            del_a.target().set_outcome(&archive_dir, outcome).unwrap();
            let all = load_all_matches(&archive_dir);
            let row = all.iter().find(|r| del_a.target().matches(r)).unwrap();
            assert_eq!(row.outcome, outcome);
            assert_eq!(row.total_events, 2);
            assert!(!del_b_path.exists());
            atomic_write_json(&del_b_path, &del_b).unwrap();
        }
        del_a.target().delete(&archive_dir, None).unwrap();
        assert!(!del_a_path.exists());
        assert!(!del_b_path.exists(), "cross-midnight second fragment must be deleted too");
        assert!(del_other_path.is_file(), "unrelated earlier match with same ID must survive");
        assert_eq!(load_all_matches(&archive_dir).iter().filter(|r| r.match_id == "del999").count(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn regression_v0991_video_isolation_and_outcome_conflict() {
        let dir = std::env::temp_dir().join(format!(
            "pubg_matchlog_v0991_ms_{}_{}",
            std::process::id(),
            now_unix_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let make_ev = |id: u64, at_ms: u64, vic: &str| MatchEvent {
            id,
            ts_label: "00:10".into(),
            at_ms,
            last_seen_ms: Some(at_ms + 250),
            attacker_width_px: 0,
            victim_width_px: 0,
            consensus_locked: false,
            restored: false,
            weapon_score: 0.85,
            weapon_hits: 2,
            confirmed_player_attack: true,
            seen_with_death: false,
            victim_team_votes: Vec::new(),
            attacker_team_votes: vec![(10, 2)],
            attacker_team: Some(10),
            attacker_name: Some("AlphaOne".into()),
            victim_team: 20,
            victim_name: vic.into(),
            action: "kill".into(),
            headshot: false,
            weapon_name: Some("M416".into()),
            weapon_icon: None,
            is_own_team: false,
            is_wipe_credit: false,
        };

        // Item 5a/5b: two independent video reviews with same Match ID across midnight (60s apart)
        // must remain 2 distinct records with from_video = true and delete independently.
        let mut t_v1 = MatchTracker::new(2);
        t_v1.use_absolute_ts = true;
        t_v1.current_match_id = Some("midvid".into());
        t_v1.started_at_unix = Some(1_700_086_170);
        t_v1.events.push(make_ev(1, 5_000, "VodVictimA"));
        let mut rec_v1 = build_match_record(&t_v1, 10_000, None);
        rec_v1.date = "2026-12-27".into();
        let p_v1 = dir.join("2026-12-27").join("midvid.json");
        atomic_write_json(&p_v1, &rec_v1).unwrap();

        let mut t_v2 = MatchTracker::new(2);
        t_v2.use_absolute_ts = true;
        t_v2.current_match_id = Some("midvid".into());
        t_v2.started_at_unix = Some(1_700_086_230);
        t_v2.events.push(make_ev(1, 8_000, "VodVictimB"));
        let mut rec_v2 = build_match_record(&t_v2, 12_000, None);
        rec_v2.date = "2026-12-28".into();
        let p_v2 = dir.join("2026-12-28").join("midvid.json");
        atomic_write_json(&p_v2, &rec_v2).unwrap();

        let loaded = load_all_matches(&dir);
        let vids: Vec<_> = loaded.iter().filter(|r| r.match_id == "midvid").collect();
        assert_eq!(vids.len(), 2, "distinct video reviews must not merge across midnight");
        assert!(vids.iter().all(|r| r.from_video), "from_video must stay true");

        rec_v1.target().delete(&dir, None).unwrap();
        assert!(!p_v1.exists());
        assert!(p_v2.is_file(), "deleting first video review must not delete second review");

        // Item 5c: saving a bound live monitor match must NOT delete an unbound video `manual_*`
        // started in the exact same second.
        let shared_start = 1_700_100_000u64;
        let mut vod_unb = MatchTracker::new(2);
        vod_unb.use_absolute_ts = true;
        vod_unb.started_at_unix = Some(shared_start);
        vod_unb.events.push(make_ev(1, 4_000, "UnboundVodVictim"));
        let vod_manual_path = save_match_record(&dir, &mut vod_unb, 10_000).unwrap();
        assert!(vod_manual_path.is_file());

        let mut live_bound = MatchTracker::new(2);
        live_bound.current_match_id = Some("liv991".into());
        live_bound.started_at_unix = Some(shared_start);
        live_bound.events.push(make_ev(1, 4_000, "LiveVictim"));
        assert!(temp_manual_archive_paths(&dir, &live_bound).is_empty());
        let live_path = save_match_record(&dir, &mut live_bound, 10_000).unwrap();
        assert!(live_path.is_file());
        assert!(
            vod_manual_path.is_file(),
            "live monitor save must not delete video manual_* file from same second"
        );

        // Item 7: Duo with 2 known alive squadmates and ALIVE == 1 is contradictory -> outcome "unknown"
        let mut conflict = MatchTracker::new(2);
        conflict.current_match_id = Some("out991".into());
        conflict.started_at_unix = Some(shared_start + 60);
        conflict.set_detected_my_nick("CedarWolf");
        conflict.merge_detected_squad_slots(&[(0, "CedarWolf".into()), (1, "BlueHeron".into())]);
        conflict.my_team_id = Some(37);
        conflict.events.push(MatchEvent {
            attacker_team: Some(37),
            attacker_name: Some("CedarWolf".into()),
            is_own_team: true,
            ..make_ev(1, 5_000, "EnemyOne")
        });
        conflict.hud_alive = Some(1);
        conflict.min_hud_alive = Some(1);
        let rec_conflict = build_match_record(&conflict, 10_000, None);
        assert_eq!(rec_conflict.outcome, "unknown");
        // Exact match (ALIVE == 2 with 2 alive own) -> "win"
        conflict.hud_alive = Some(2);
        conflict.min_hud_alive = Some(2);
        let rec_win = build_match_record(&conflict, 10_000, None);
        assert_eq!(rec_win.outcome, "win");
        // Manual override still takes precedence even when conflicted
        conflict.hud_alive = Some(1);
        conflict.min_hud_alive = Some(1);
        let rec_manual = build_match_record(&conflict, 10_000, Some("win"));
        assert_eq!(rec_manual.outcome, "win");
        assert!(rec_manual.outcome_manual);

        let _ = fs::remove_dir_all(&dir);
    }
}
