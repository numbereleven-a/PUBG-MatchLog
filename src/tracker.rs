use std::collections::BTreeMap;
use serde::{Deserialize, Serialize};

use crate::capture::MonitorInfo;
use crate::hotkeys::HotkeyStatus;
use crate::icons::StatusKind;
use crate::match_store::{now_unix_secs, MatchRecord, SessionState};
use crate::parser::ParsedRow;
use crate::settings::AppSettings;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchEvent {
    pub id: u64,
    pub ts_label: String,
    pub at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_ms: Option<u64>,
    #[serde(default)]
    pub(crate) attacker_width_px: u16,
    #[serde(default)]
    pub(crate) victim_width_px: u16,
    #[serde(default)]
    pub(crate) consensus_locked: bool,
    #[serde(skip)]
    pub(crate) restored: bool,
    #[serde(skip)]
    pub(crate) weapon_score: f32,
    #[serde(skip)]
    pub(crate) weapon_hits: u32,
    #[serde(default)]
    pub(crate) confirmed_player_attack: bool,
    #[serde(default)]
    pub(crate) seen_with_death: bool,
    // Recovery checkpoints keep the raw votes. Cards and archives use canonical events.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) victim_team_votes: Vec<(u8, u32, u32)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) attacker_team_votes: Vec<(u8, u32)>,
    pub attacker_team: Option<u8>,
    pub attacker_name: Option<String>,
    pub victim_team: u8,
    pub victim_name: String,
    /// "knock" | "kill" | "finish"
    pub action: String,
    pub headshot: bool,
    pub weapon_name: Option<String>,
    pub weapon_icon: Option<String>,
    pub is_own_team: bool,
    pub is_wipe_credit: bool,
}

// Only independent, readable attacks can overturn a recorded environmental
// cause. The same requirements apply to live rows and persisted events.
fn player_attack_fields(team: Option<u8>, name: Option<&str>, weapon: Option<&str>, victim: &str) -> bool {
    team.is_some() && weapon.is_some() && !is_cause_only_weapon(weapon)
        && !is_phantom_cause_attacker(name) && name.is_some_and(|s| count_bad_chars(s) == 0)
        && !is_weak_name(victim) && count_bad_chars(victim) == 0
}

impl MatchEvent {
    // Confirmation belongs to one attack, not to the row ID by itself.
    pub(crate) fn confirmed_by(&self, source: &Self) -> bool {
        source.confirmed_player_attack
            && self.attacker_team == source.attacker_team
            && self.attacker_name == source.attacker_name
            && self.weapon_name == source.weapon_name
            && self.victim_team == source.victim_team
            && !is_cause_only_weapon(self.weapon_name.as_deref())
    }

    fn can_correct_cause(&self, cause: &Self, team_size: usize) -> bool {
        self.confirmed_player_attack
            && player_attack_fields(
                self.attacker_team,
                self.attacker_name.as_deref(),
                self.weapon_name.as_deref(),
                &self.victim_name,
            )
            && self.attacker_team.is_some_and(|id| !implausible_badge(id, team_size))
            && !implausible_badge(self.victim_team, team_size)
            && (self.victim_team == cause.victim_team
                || names_similar(&self.victim_name, &cause.victim_name))
    }

    // Resolve a zone/player disagreement identically for checkpoints and archives.
    // Copy the entire winning attack so names, badges and weapons stay together.
    pub(crate) fn merge_cause(&mut self, other: &Self, team_size: usize) {
        let cause = is_cause_only_weapon(self.weapon_name.as_deref());
        if cause == is_cause_only_weapon(other.weapon_name.as_deref()) {
            return;
        }
        let take_other = if cause {
            other.can_correct_cause(self, team_size)
        } else {
            !self.can_correct_cause(other, team_size)
        };
        if take_other {
            self.weapon_name.clone_from(&other.weapon_name);
            self.weapon_icon.clone_from(&other.weapon_icon);
            self.weapon_score = other.weapon_score;
            self.weapon_hits = other.weapon_hits;
            self.attacker_team_votes.clone_from(&other.attacker_team_votes);
            self.attacker_team = other.attacker_team;
            self.attacker_name.clone_from(&other.attacker_name);
            self.attacker_width_px = other.attacker_width_px;
            self.headshot = other.headshot;
            self.is_wipe_credit = false;
            self.confirmed_player_attack = other.confirmed_player_attack;
        }
        self.clear_environment_attacker();
    }

    fn separate_knock(&self, team: Option<u8>, name: Option<&str>, seen_with_death: bool) -> bool {
        seen_with_death || self.attacker_team.zip(team).is_some_and(|(a, b)| a != b)
            || !attacker_names_compatible(self.attacker_name.as_deref(), name)
    }

    // A short nickname alone is not enough to cross two plausible badges.
    // Our own exact roster match can also have a provisional or impossible badge.
    fn matches_knock_victim(&self, name: &str, team: u8, team_size: usize, roster: &[String]) -> bool {
        !is_weak_name(name) && !is_weak_name(&self.victim_name)
            && (team == self.victim_team
                || ((implausible_badge(team, team_size) || implausible_badge(self.victim_team, team_size))
                    && exact_roster_match(&roster[..roster.len().min(team_size)], name).is_some()
                    && strip_clan_prefix(name).eq_ignore_ascii_case(strip_clan_prefix(&self.victim_name)))
                || (normalize_nick_core(name).len() >= 6 && normalize_nick_core(&self.victim_name).len() >= 6))
            && names_similar(name, &self.victim_name)
    }

    // The kill icon can briefly look like a weaponless knock. Use the same
    // rule when an older autosave and the corrected journal are combined.
    fn phantom_of(&self, death: &MatchEvent, team_size: usize, roster: &[String]) -> bool {
        self.action == "knock" && self.weapon_name.is_none()
            && death.action != "knock" && death.weapon_name.is_some()
            && self.at_ms.abs_diff(death.at_ms) <= 1_000
            && !death.separate_knock(self.attacker_team, self.attacker_name.as_deref(), self.seen_with_death)
            && death.matches_knock_victim(&self.victim_name, self.victim_team, team_size, roster)
    }

    pub(crate) fn clear_environment_attacker(&mut self) {
        if is_cause_only_weapon(self.weapon_name.as_deref()) {
            self.confirmed_player_attack = false;
            self.attacker_team = None;
            self.attacker_team_votes.clear();
            self.attacker_name = None;
            self.attacker_width_px = 0;
            self.headshot = false;
            self.is_wipe_credit = false;
        }
    }

    fn last_seen(&self) -> u64 {
        self.last_seen_ms.unwrap_or(self.at_ms)
    }

    fn can_match_at(&self, now_ms: u64) -> bool {
        let since_last = now_ms.saturating_sub(self.last_seen());
        match self.action.as_str() {
            "knock" if self.last_seen_ms.is_none() => since_last <= 10_000, // Legacy first observation only.
            "knock" if self.restored => since_last <= 6_000, // Four-second recovery checkpoint plus OCR gap.
            // A knock stays visible ~6-8s and reviving takes 10s in PUBG: within 7.5s of first
            // sighting it cannot be a fresh re-knock (covers brief sky/smoke occlusion), while after
            // 7.5s a >2s unseen gap cleanly permits a genuine post-revive re-knock.
            "knock" => same_knock_window(self.at_ms, self.last_seen(), now_ms),
            _ => since_last <= 45_000,
        }
    }

    fn observe(&mut self, now_ms: u64, row: &ParsedRow, seen_with_death: bool) {
        self.seen_with_death |= seen_with_death;
        self.last_seen_ms = Some(now_ms);
        self.restored = false;
        if self.attacker_width_px == 0 && !is_cause_only_weapon(self.weapon_name.as_deref()) {
            self.attacker_width_px = row.attacker_width_px;
        }
        if self.victim_width_px == 0 {
            self.victim_width_px = row.victim_width_px;
        }
    }

    fn seed_victim_votes(&mut self, team_size: usize) {
        // Old checkpoints and archives lack frame votes. Preserve a plausible
        // saved badge against the first two noisy frames.
        if self.victim_team_votes.is_empty() {
            let team = self.victim_team;
            self.victim_team_votes.push(if implausible_badge(team, team_size) {
                (team, 1, 0)
            } else {
                (team, 6, 2)
            });
        }
    }

    fn merge_badge_votes(&mut self, live: &Self, team_size: usize) {
        // Startup frames precede the Match ID binding. Add their votes once.
        // Overlapping checkpoints can contain the very same observations.
        let separate = self.last_seen() < live.at_ms || live.last_seen() < self.at_ms;
        let combine = |a: u32, b: u32| if separate { a.saturating_add(b) } else { a.max(b) };
        if !live.victim_team_votes.is_empty() {
            // Always seed when empty (e.g. canonical archive events have cleared votes) so a single
            // noisy live vote cannot overwrite a saved plausible badge on overlapping checkpoints.
            self.seed_victim_votes(team_size);
            for &(team, weight, clean) in &live.victim_team_votes {
                if let Some(v) = self.victim_team_votes.iter_mut().find(|v| v.0 == team) {
                    v.1 = combine(v.1, weight);
                    v.2 = combine(v.2, clean);
                } else {
                    self.victim_team_votes.push((team, weight, clean));
                }
            }
            self.victim_team = best_voted_team(&self.victim_team_votes, self.victim_team, team_size);
        }
        if live.attacker_team_votes.is_empty() || is_cause_only_weapon(self.weapon_name.as_deref())
            || !(self.attacker_compatible(live.attacker_team, live.attacker_name.as_deref())
                || self.same_incomplete_knock(live))
        {
            return;
        }
        seed_attacker_votes(&mut self.attacker_team_votes, self.attacker_team, team_size);
        for &(team, hits) in &live.attacker_team_votes {
            if let Some(v) = self.attacker_team_votes.iter_mut().find(|v| v.0 == team) {
                v.1 = combine(v.1, hits);
            } else {
                self.attacker_team_votes.push((team, hits));
            }
        }
        self.attacker_team = best_voted_attacker(&self.attacker_team_votes, self.attacker_team, team_size);
    }

    pub(crate) fn compatible_archive_row(&self, newer: &Self, my_team: Option<u8>) -> bool {
        let compatible_name = |old: &str, new: &str| {
            old == new || should_canonicalize_event_name(old, new, true)
                || should_canonicalize_event_name(new, old, true)
        };
        // For the same event ID and time, both roster and repeated feed reads can
        // correct a badge. A placeholder alone cannot link two different teams.
        let compatible_player = |old_team: Option<u8>, new_team: Option<u8>,
                                 old_name: Option<&str>, new_name: Option<&str>| {
            let names = old_name.zip(new_name);
            if old_team.zip(new_team).is_some_and(|(a, b)| a != b) {
                return same_named_attacker(old_name, new_name)
                    || (new_team == my_team && newer.is_own_team
                        && names.is_some_and(|(old, new)| matches_roster_badge(old, new)));
            }
            names.is_none_or(|(a, b)| compatible_name(a, b))
        };
        let same_incomplete_after_victim = self.action == "knock"
            && newer.action == "knock"
            && (self.attacker_name.is_none() || newer.attacker_name.is_none())
            && same_knock_target(
                &self.victim_name,
                self.weapon_name.as_deref(),
                &newer.victim_name,
                newer.weapon_name.as_deref(),
            );
        (self.action == "knock") == (newer.action == "knock")
            && compatible_player(
                Some(self.victim_team), Some(newer.victim_team),
                Some(&self.victim_name), Some(&newer.victim_name),
            )
            && (compatible_player(
                self.attacker_team, newer.attacker_team,
                self.attacker_name.as_deref(), newer.attacker_name.as_deref(),
            ) || same_incomplete_after_victim)
    }

    // A missing attacker name cannot establish identity across badges.
    // An exact victim can link a missing weapon to a clearer frame of the same knock.
    fn incomplete_knock_matches(
        &self, team: u8, victim: &str, weapon: Option<&str>, attacker: Option<&str>,
    ) -> bool {
        self.action == "knock" && self.victim_team == team
            && (self.attacker_name.is_none() || attacker.is_none())
            && same_knock_target(&self.victim_name, self.weapon_name.as_deref(), victim, weapon)
    }

    fn same_incomplete_knock(&self, other: &Self) -> bool {
        other.action == "knock" && self.incomplete_knock_matches(
            other.victim_team, &other.victim_name, other.weapon_name.as_deref(), other.attacker_name.as_deref(),
        )
    }

    fn attacker_compatible(&self, team: Option<u8>, name: Option<&str>) -> bool {
        if !attacker_names_compatible(self.attacker_name.as_deref(), name) {
            return false;
        }
        if self.attacker_team == team || self.attacker_team.is_none() || team.is_none() {
            return true;
        }
        // Allow a transient attacker badge flicker (e.g. #30 <-> #33, #42 <-> #47) when both observations
        // carry the same non-weak attacker nickname (>=5 core chars, no conflicting clan tags).
        same_named_attacker(self.attacker_name.as_deref(), name)
    }

    /// One nickname cannot represent both sides of an encounter between different teams.
    pub(crate) fn matching_sides(&self, nick: &str, team: Option<u8>) -> (bool, bool) {
        let matches = |s: &str, badge: Option<u8>| {
            if team.is_some() && badge.is_some() && badge != team {
                matches_roster_badge(s, nick)
            } else {
                s.len() >= 3 && !s.starts_with("Player#") && names_similar(nick, s)
            }
        };
        let attacker = self.attacker_name.as_deref().is_some_and(|s| matches(s, self.attacker_team));
        let victim = matches(&self.victim_name, Some(self.victim_team));
        if attacker && victim && self.attacker_team.is_some_and(|id| id != self.victim_team) {
            if team == self.attacker_team || team == Some(self.victim_team) {
                return (team == self.attacker_team, team == Some(self.victim_team));
            }
            let exact = |s: &str| strip_clan_prefix(nick).eq_ignore_ascii_case(strip_clan_prefix(s));
            let exact_attacker = self.attacker_name.as_deref().is_some_and(exact);
            let exact_victim = exact(&self.victim_name);
            return (exact_attacker && !exact_victim, exact_victim && !exact_attacker);
        }
        (attacker, victim)
    }

    pub(crate) fn personal_sides(
        &self, nick: &str, team: Option<u8>, roster: &[String],
    ) -> (bool, bool) {
        let (a, v) = self.matching_sides(nick, team);
        let teammate = |name: &str| exact_roster_match(roster, name)
            .is_some_and(|other| !same_spelling(other, nick));
        (a && !self.attacker_name.as_deref().is_some_and(teammate),
         v && !teammate(&self.victim_name))
    }

    pub(crate) fn squad_sides(&self, roster: &[String], team: Option<u8>, size: usize) -> (bool, bool) {
        let roster = &roster[..size.min(roster.len())];
        let (attacker, victim) = self.roster_sides(roster, team);
        if size != 1 || roster.is_empty() {
            return (attacker, victim);
        }
        // A plausible rival name in Solo outweighs a flickering team badge.
        let rival = |n: &str| !is_weak_name(n) && count_bad_chars(n) == 0
            && normalize_nick_core(n).len() >= 4 && !roster.iter().any(|r| names_similar(r, n));
        (attacker && !self.attacker_name.as_deref().is_some_and(rival), victim && !rival(&self.victim_name))
    }

    fn roster_sides(&self, roster: &[String], team: Option<u8>) -> (bool, bool) {
        let mut attacker = team.is_some() && self.attacker_team == team;
        let mut victim = Some(self.victim_team) == team;
        for nick in roster {
            let (a, v) = self.matching_sides(nick, team);
            attacker |= a;
            victim |= v;
        }
        (attacker, victim)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlayerCard {
    pub name: String,
    /// "alive" | "knocked" | "dead" | "recalled"
    pub status: String,
    pub kills: u32,
    pub knocks: u32,
    pub weapon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub knocked_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamCard {
    pub id: u8,
    pub is_mine: bool,
    pub players: Vec<PlayerCard>,
    pub dead_count: usize,
    pub knocked_count: usize,
    pub estimated_alive: usize,
    pub unknown_slots: usize,
    pub confirmed_unknown_alive: bool,
    pub total_kills: u32,
    /// "alive" | "partial" | "wiped"
    pub category: String,
    pub last_activity_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct VideoUiState {
    pub file: String,
    pub paused: bool,
    pub finished: bool,
    pub pos_sec: u64,
    pub speed: f64, // 1.0 | 2.0 | 0.0 (max)
}

#[derive(Debug, Clone, Serialize)]
pub struct UiSnapshot {
    pub team_colors: BTreeMap<u8, [u8; 3]>,
    pub feed_event_ids: Option<Vec<u64>>,
    pub personal_event_ids: Vec<u64>,
    pub feed_teams: Option<Vec<TeamCard>>,
    pub version: String,
    pub mode: String,
    pub status_kind: String, // "live" | "paused" | "waiting" | "video"
    pub status_label: String,
    pub team_size: usize,
    pub my_team_id: Option<u8>,
    pub my_nick: Option<String>,
    pub match_id: Option<String>,
    /// Newly detected Match ID awaiting manual confirmation in manual reset mode
    pub detected_new_match_id: Option<String>,
    /// "none" | "new" | "active" | "resumed"
    pub match_status: String,
    pub hud_alive: Option<u8>,
    pub hud_killed: Option<u8>,
    pub enemy_evidence: Option<EnemyEvidence>,
    pub own_roster: Vec<String>,
    pub monitor_paused: bool,
    pub video: Option<VideoUiState>,
    pub ocr_calls: u64,
    pub ocr_skipped: u64,
    pub backend_summary: String,
    pub ppocr_active: bool,
    pub archive_dir_resolved: String,
    pub hotkey_status: HotkeyStatus,
    pub ffmpeg_available: bool,
    pub icons_count: usize,
    pub roi_preview_seq: u64,
    pub roi_preview_lobby: bool,
    pub monitors: Vec<MonitorInfo>,
    pub active_monitor_index: usize,
    pub settings_rev: u64,
    pub settings: AppSettings,
    pub events: Vec<MatchEvent>,
    pub teams: Vec<TeamCard>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatchIdTransition {
    None,
    Bound(String),
    NewMatch { prev: String, next: String },
}

impl ParsedRow {
    fn confirms_attack(&self, old: &Self, team_size: usize) -> bool {
        self.clean_player_attack() && old.clean_player_attack()
            && self.attacker_team.is_some_and(|id| !implausible_badge(id, team_size))
            && self.attacker_team == old.attacker_team && self.attacker_name == old.attacker_name
            && self.weapon_name == old.weapon_name && self.victim_team == old.victim_team
            && names_similar(&self.victim_name, &old.victim_name)
    }

    // Alternating icons in one slot never establish two separate rows.
    fn seen_with_death(&self, rows: &[Self]) -> bool {
        self.action == StatusKind::Knock && !is_weak_name(&self.victim_name)
            && rows.iter().any(|other| other.action == StatusKind::Kill
                && other.row_slot != self.row_slot && !is_weak_name(&other.victim_name)
                && names_similar(&self.victim_name, &other.victim_name))
    }

    fn badge_only_knock(&self) -> bool {
        self.action == StatusKind::Knock && !self.is_cause_only
            && is_weak_name(&self.victim_name)
            && self.attacker_name.as_deref().is_none_or(is_weak_name)
    }

    pub(crate) fn independent_read(&self) -> bool {
        !self.cached_attack
    }

    pub(crate) fn clean_player_attack(&self) -> bool {
        self.independent_read() && !self.is_cause_only && player_attack_fields(
            self.attacker_team, self.attacker_name.as_deref(), self.weapon_name.as_deref(), &self.victim_name,
        )
    }

    pub(crate) fn required_hits(&self) -> u32 {
        if self.attacker_team.is_none() && self.weapon_name.is_some() && !self.is_cause_only
            && !is_weak_name(&self.victim_name) && count_bad_chars(&self.victim_name) == 0
            && self.attacker_name.as_deref().is_some_and(|a| !is_weak_name(a))
        {
            3
        } else if is_degraded_row(self) {
            4
        } else {
            2
        }
    }
}

struct PendingEvent {
    id: u64,
    first_seen_ms: u64,
    last_seen_ms: u64,
    hits: u32,
    weapon_hits: u32,
    last_attack: Option<ParsedRow>,
    seen_with_death: bool,
    attacker_votes: Vec<(String, u32)>,
    victim_votes: Vec<(String, u32)>,
    victim_team_votes: Vec<(u8, u32, u32)>,
    attacker_team_votes: Vec<(u8, u32)>,
    row: ParsedRow,
}

#[derive(Clone, Copy)]
struct AliveReadings {
    current: u8,
    min: u8,
    max: u8,
}

#[derive(Debug, Clone, Serialize)]
pub struct EnemyEvidence {
    cap: usize,
    // A conflicting set can identify candidates, but cannot exclude any team.
    confirmed_count: Option<usize>,
    // None means there is no fresh HUD window. An empty list means no sightings yet.
    sightings: Option<Vec<EnemySighting>>,
}

#[derive(Debug, Clone, Serialize)]
struct EnemySighting {
    team: u8,
    // Display dictionaries change names, never the canonical player order.
    slot: Option<usize>,
    victim: bool,
    at_ms: u64,
    in_feed: bool,
}

#[derive(Debug, Clone, Copy)]
enum BoundaryHint {
    Wall(std::time::Instant),
    RecordingMs(u64),
}

pub(crate) const ROW_GAP_MS: u64 = 1_800;
const HUD_GAP_MS: u64 = 4_000;

fn same_knock_window(first: u64, last: u64, now: u64) -> bool {
    now.saturating_sub(last) <= 2_000 || now.saturating_sub(first) <= 7_500
}

fn same_knock_target(old: &str, old_weapon: Option<&str>, new: &str, weapon: Option<&str>) -> bool {
    !is_weak_name(old)
        && !is_weak_name(new)
        && (old.eq_ignore_ascii_case(new) || names_similar(old, new))
        && !is_cause_only_weapon(old_weapon)
        && !is_cause_only_weapon(weapon)
        && old_weapon.zip(weapon).is_none_or(|(a, b)| a == b)
}

// Each parsed row has one claim. A promotion carries both IDs for this frame.
#[derive(Default)]
struct FrameClaims {
    events: Vec<(usize, u64)>,
    pending: Vec<(usize, u64)>,
}

#[derive(Default)]
struct EventSlots {
    attacker: Option<(u8, usize)>,
    victim: Option<(u8, usize)>,
    finish: bool,
}

impl EventSlots {
    fn apply_action(&self, event: &mut MatchEvent) {
        if event.action != "knock" {
            let action = if self.finish { "finish" } else { "kill" };
            if event.action != action {
                event.action = action.to_owned();
            }
        }
    }
}

struct KnockRead {
    slot: usize,
    event_id: Option<u64>,
    pending_id: Option<u64>,
    badges: Option<(u8, u8)>,
    confirmed_badges: Option<(u8, u8)>,
    first_ms: u64,
    vote_start_ms: u64,
    last_ms: u64,
    hits: u8,
    hidden: bool,
    rejected: bool,
}

impl KnockRead {
    // Both the journal and Alive consume the same decision. A single
    // conflicting digit cannot replace a three-frame badge confirmation.
    fn attacker(&self, victim: u8, team_size: usize, current: Option<u8>,
                votes: &[(u8, u32)], named: bool) -> Option<u8> {
        let (team, target) = self.confirmed_badges?;
        if target != victim { return None; }
        let threshold = if named { 2 } else { 3 };
        current.filter(|&id| !implausible_badge(id, team_size)
            && votes.iter().any(|&(t, n)| t == id && n >= threshold))
            .or_else(|| (!implausible_badge(team, team_size)).then_some(team))
    }

    fn same_observation(&self, newer: &Self) -> bool {
        if self.event_id.is_some() || newer.event_id.is_some() {
            return self.event_id == newer.event_id;
        }
        self.recent(newer.first_ms)
            && ((self.confirmed_badges.is_some() && self.confirmed_badges == newer.confirmed_badges)
                || (self.slot == newer.slot && self.badges.is_some() && self.badges == newer.badges))
    }

    fn recent(&self, now_ms: u64) -> bool {
        if self.event_id.is_none() && self.confirmed_badges.is_none() {
            return now_ms.saturating_sub(self.last_ms) <= ROW_GAP_MS;
        }
        same_knock_window(self.first_ms, self.last_ms, now_ms)
    }

    // Called only when no journal ID matched. An already claimed row cannot
    // supply votes to another slot, even if both badges look identical.
    fn can_follow(
        &self, slot: usize, pair: Option<(u8, u8)>, parsed: bool,
        claims: &FrameClaims, badges: &[(usize, u8, u8)], now_ms: u64,
    ) -> bool {
        if !self.recent(now_ms) || self.last_ms == now_ms {
            return false;
        }
        // The journal has already tried to match parsed rows by player. A different
        // pending ID represents a different knock even when both targets are teammates.
        if self.event_id.is_some_and(|id| parsed || claims.events.iter().any(|c| c.1 == id))
            || self.pending_id.is_some_and(|id| parsed || claims.pending.iter().any(|c| c.1 == id))
        {
            return false;
        }
        // A newly inserted row can displace an anonymous one down the feed.
        // Match an unchanged pair in its new slot before treating it as a typo.
        if let Some((a, v)) = self.badges {
            if self.slot != slot && badges.contains(&(self.slot, a, v)) {
                return false;
            }
            if pair == self.badges {
                return true;
            }
            if now_ms.saturating_sub(self.last_ms) > ROW_GAP_MS {
                return false;
            }
            if self.hidden && pair.is_some() {
                return false;
            }
            if badges.iter().any(|&(_, x, y)| (x, y) == (a, v)) {
                return false;
            }
        }
        self.slot == slot && (self.event_id.is_none() || self.badges.is_none())
            && pair.zip(self.badges).is_none_or(|(new, old)| new.1 == old.1)
    }

    fn observe_badges(&mut self, pair: (u8, u8), now_ms: u64, team_size: usize) -> bool {
        // Keep the last confirmed pair during flicker. Three consistent new
        // reads can correct it in place even if neither name ever becomes legible,
        // but an implausible attacker badge must never replace a plausible confirmed one.
        if self.badges == Some(pair) && self.hits >= 3 {
            return false;
        }
        if self.badges != Some(pair) || now_ms.saturating_sub(self.vote_start_ms) > ROW_GAP_MS {
            self.badges = Some(pair);
            self.hits = 0;
            self.vote_start_ms = now_ms;
        }
        self.hits += 1;
        if self.hits != 3 {
            return false;
        }
        if self
            .confirmed_badges
            .is_some_and(|(old_a, _)| !implausible_badge(old_a, team_size))
            && implausible_badge(pair.0, team_size)
        {
            return false;
        }
        let previous = self.confirmed_badges.replace(pair);
        !self.hidden && !self.rejected && previous != Some(pair)
            && (self.event_id.is_none() || previous.is_none())
    }
}

pub struct MatchTracker {
    pub team_colors: BTreeMap<u8, [u8; 3]>,
    pub team_size: usize,
    pub knock_timeout_secs: u64,
    pub use_absolute_ts: bool,
    pub(crate) video_archive_path: Option<std::path::PathBuf>,
    pub current_match_id: Option<String>,
    /// Distinct archive key used when a match was manually reset while the same on-screen Match ID remained visible.
    pub archive_key: Option<String>,
    pub reset_from: Option<String>,
    pub provisional: bool,
    /// Preserves the original pre-bind start timestamp if restore replaced `started_at_unix`, so temp `manual_*` files still migrate.
    pub pre_bind_started_unix: Option<u64>,
    pub match_status: String,
    pending_match_id: Option<(String, u8)>,
    pending_match_id_misses: u8,
    pub proposed_match: Option<Box<MatchTracker>>,
    pub dismissed_new_match_id: Option<String>,
    pub detected_my_nick: Option<String>,
    pending_my_nick: Option<(String, u8)>,
    pub my_team_id: Option<u8>,
    pub hud_alive: Option<u8>,
    pub min_hud_alive: Option<u8>,
    pub max_hud_alive: Option<u8>,
    boundary_hint: Option<BoundaryHint>,
    boundary_alive: Option<AliveReadings>,
    // Two hits to enter and two misses to leave. Values 2 and 3 mean visible.
    lobby_samples: u8,
    pub hud_killed: Option<u8>,
    pending_killed: Option<u8>,
    last_capture_ms: u64,
    last_alive_sample: Option<(u8, u64)>,
    alive_since_ms: Option<u64>,
    alive_count_since_ms: Option<u64>,
    explained_death_ids: std::collections::BTreeSet<u64>,
    squad_knocks: Vec<KnockRead>,
    pub feed_from_id: Option<u64>,
    pending_alive: Option<(u8, u64)>,
    pub started_at_unix: Option<u64>,
    pub manual_nicknames: Vec<String>,
    detected_squad_slots: [Option<String>; 4],
    pending_squad_slots: [Option<String>; 4],
    pub events: Vec<MatchEvent>,
    pending: Vec<PendingEvent>,
    // At most one previous clean player reading per recent event.
    player_rechecks: BTreeMap<u64, (u64, ParsedRow)>,
    next_id: u64,
    next_pending_id: u64,
    start_ms: Option<u64>,
}

impl MatchTracker {
    pub fn new(team_size: usize) -> Self {
        Self {
            team_size: team_size.clamp(1, 4),
            knock_timeout_secs: 45,
            use_absolute_ts: false,
            video_archive_path: None,
            team_colors: BTreeMap::new(),
            current_match_id: None,
            archive_key: None,
            reset_from: None,
            provisional: false,
            pre_bind_started_unix: None,
            match_status: "none".to_string(),
            pending_match_id: None,
            pending_match_id_misses: 0,
            proposed_match: None,
            dismissed_new_match_id: None,
            detected_my_nick: None,
            pending_my_nick: None,
            my_team_id: None,
            hud_alive: None,
            min_hud_alive: None,
            max_hud_alive: None,
            boundary_hint: None,
            boundary_alive: None,
            lobby_samples: 0,
            hud_killed: None,
            pending_killed: None,
            last_capture_ms: 0,
            last_alive_sample: None,
            alive_since_ms: None,
            alive_count_since_ms: None,
            explained_death_ids: std::collections::BTreeSet::new(),
            squad_knocks: Vec::new(),
            feed_from_id: None,
            pending_alive: None,
            started_at_unix: None,
            manual_nicknames: Vec::new(),
            detected_squad_slots: Default::default(),
            pending_squad_slots: Default::default(),
            events: Vec::new(),
            pending: Vec::new(),
            player_rechecks: BTreeMap::new(),
            next_id: 1,
            next_pending_id: 1,
            start_ms: None,
        }
    }

    pub fn effective_archive_id(&self) -> Option<String> {
        self.archive_key
            .clone()
            .or_else(|| self.current_match_id.clone())
    }

    pub fn proposed_id(&self) -> Option<&str> {
        let next = self.proposed_match.as_ref()?;
        if next.provisional { None } else { next.current_match_id.as_deref() }
    }

    // The UI stays on the last accepted match. Capture follows the newest
    // pending ID, including when another round starts before confirmation.
    pub fn capture_match(&self) -> &Self {
        let mut current = self;
        while let Some(next) = current.proposed_match.as_deref() {
            current = next;
        }
        current
    }

    pub fn capture_match_mut(&mut self) -> &mut Self {
        let mut current = self;
        while let Some(ref mut next) = current.proposed_match {
            current = next;
        }
        current
    }

    pub fn keep_current_match(&mut self) {
        if let Some(mut captured) = self.proposed_match.take() {
            // The candidate was a false alarm. Merge observations made while the prompt was open.
            let had_captured_cut = captured.feed_from_id.is_some();
            let self_max_id = self.events.iter().map(|e| e.id).max().unwrap_or(0);
            let self_hud_alive = self.hud_alive;
            let captured_hud_alive = captured.hud_alive;
            // Equal counters alone cannot bridge an OCR gap or a later count change.
            let continuous = self.last_alive_sample.is_some_and(|(_, last)| {
                let first = captured
                    .alive_since_ms
                    .or((captured.last_capture_ms > 0).then_some(captured.last_capture_ms))
                    .unwrap_or(self.last_capture_ms);
                first >= last
                    && first - last <= HUD_GAP_MS
                    && captured.alive_since_ms == captured.alive_count_since_ms
                    && captured.boundary_alive.is_none()
            });
            if let Some(ref nick) = self.detected_my_nick {
                captured.detected_my_nick = Some(nick.clone());
            }
            let later = captured.proposed_match.take();
            let mut session = SessionState::from_tracker(self);
            session.my_nick = self.detected_my_nick.clone();
            let restored_remaps = captured.restore_from_session_with_remaps(&session);
            captured.proposed_match = later;
            if !had_captured_cut {
                captured.feed_from_id = self.feed_from_id.map(|cut| cut.min(self_max_id + 1));
            }
            captured.pre_bind_started_unix = self.pre_bind_started_unix;
            captured.match_status = self.match_status.clone();
            captured.knock_timeout_secs = self.knock_timeout_secs;
            captured.use_absolute_ts = self.use_absolute_ts;
            captured.video_archive_path = self.video_archive_path.take();
            captured.hud_killed = captured.hud_killed.or(self.hud_killed);
            captured.last_capture_ms = captured.last_capture_ms.max(self.last_capture_ms);
            if continuous && (captured_hud_alive.is_none() || captured_hud_alive == self_hud_alive) {
                captured.alive_since_ms = self.alive_since_ms;
                captured.alive_count_since_ms = self.alive_count_since_ms;
                captured.last_alive_sample = captured.last_alive_sample.or(self.last_alive_sample);
            }
            captured.explained_death_ids.extend(
                self.explained_death_ids
                    .iter()
                    .map(|id| restored_remaps.get(id).copied().unwrap_or(*id)),
            );
            // restore_from_session has already mapped captured rows onto our event IDs.
            // Keep the latest slot, but don't lose an earlier confirmation or a log reset.
            let mut claimed = vec![false; captured.squad_knocks.len()];
            for mut read in self.squad_knocks.drain(..) {
                if let Some(id) = read.event_id {
                    read.event_id = Some(restored_remaps.get(&id).copied().unwrap_or(id));
                }
                let matched = captured.squad_knocks.iter().take(claimed.len()).enumerate()
                    .filter(|(i, r)| !claimed[*i] && read.same_observation(r))
                    .max_by_key(|(_, r)| (r.slot == read.slot, r.last_ms))
                    .map(|(i, _)| i);
                if let Some(i) = matched {
                    claimed[i] = true;
                    let current = &mut captured.squad_knocks[i];
                    current.first_ms = current.first_ms.min(read.first_ms);
                    current.hidden |= read.hidden;
                    current.rejected |= read.rejected;
                    current.confirmed_badges = current.confirmed_badges.or(read.confirmed_badges);
                    current.badges = current.badges.or(read.badges);
                    continue;
                }
                // Pending IDs are local to the tracker that observed the row.
                read.pending_id = None;
                if had_captured_cut
                    && read
                        .event_id
                        .is_none_or(|id| captured.feed_from_id.is_some_and(|cut| id < cut))
                {
                    read.hidden = true;
                }
                captured.squad_knocks.push(read);
            }
            *self = *captured;
        }
    }

    fn reset_hud_evidence(&mut self) {
        self.player_rechecks.clear();
        self.team_colors.clear();
        self.lobby_samples = 0;
        self.hud_killed = None;
        self.pending_killed = None;
        self.last_capture_ms = 0;
        self.last_alive_sample = None;
        self.alive_since_ms = None;
        self.alive_count_since_ms = None;
        self.explained_death_ids.clear();
        self.squad_knocks.clear();
    }

    pub fn reset(&mut self) {
        self.reset_from = None;
        self.provisional = false;
        self.boundary_hint = None;
        self.boundary_alive = None;
        self.reset_hud_evidence();
        self.feed_from_id = None;
        self.events.clear();
        self.pending.clear();
        self.current_match_id = None;
        self.video_archive_path = None;
        self.archive_key = None;
        self.pre_bind_started_unix = None;
        self.match_status = "none".to_string();
        self.pending_match_id = None;
        self.pending_match_id_misses = 0;
        self.proposed_match = None;
        self.dismissed_new_match_id = None;
        self.detected_my_nick = None;
        self.pending_my_nick = None;
        self.my_team_id = None;
        self.hud_alive = None;
        self.min_hud_alive = None;
        self.max_hud_alive = None;
        self.pending_alive = None;
        self.started_at_unix = None;
        self.detected_squad_slots = Default::default();
        self.pending_squad_slots = Default::default();
        self.next_id = 1;
        self.next_pending_id = 1;
        self.start_ms = None;
    }

    pub fn new_match(&mut self, new_match_id: String, nick: Option<String>) -> Self {
        let mut next = Self::new(self.team_size);
        next.knock_timeout_secs = self.knock_timeout_secs;
        next.use_absolute_ts = self.use_absolute_ts;
        next.set_manual_nicknames(&self.manual_nicknames);
        next.current_match_id = Some(new_match_id);
        next.match_status = "new".to_string();
        next.started_at_unix = Some(now_unix_secs());
        if let Some(n) = nick {
            next.set_detected_my_nick(&n);
        }
        if self.has_boundary_hint() {
            if let Some(val) = self.boundary_alive.take() {
                next.record_alive(val);
            }
        }
        next
    }

    pub fn reset_for_seek(&mut self) {
        // A recording may span rounds. Re-probe the watermark and HUD at the
        // new position, keeping only configuration and the video clock mode.
        self.reset();
    }

    pub fn restore_from_session(&mut self, s: &SessionState) {
        let _ = self.restore_from_session_with_remaps(s);
    }

    fn restore_from_session_with_remaps(&mut self, s: &SessionState) -> BTreeMap<u64, u64> {
        self.reset_from = s.reset_from.clone();
        self.provisional = false;
        self.team_colors.extend(&s.team_colors);
        let remaps = self.restore_and_merge(
            s.match_id.clone(),
            s.archive_key.clone(),
            s.started_at_unix,
            s.my_nick.as_deref(),
            s.my_team_id,
            s.hud_alive,
            s.min_hud_alive,
            s.max_hud_alive,
            s.squad_slots.as_ref(),
            &s.own_roster,
            &s.events,
            None,
        );
        self.pre_bind_started_unix = self.pre_bind_started_unix.or(s.pre_bind_started_unix);
        if let Some(proposed) = s.unbound.as_deref().filter(|p| p.match_id.is_some()) {
            let mut candidate = Self::new(self.team_size);
            candidate.knock_timeout_secs = self.knock_timeout_secs;
            candidate.use_absolute_ts = self.use_absolute_ts;
            candidate.set_manual_nicknames(&self.manual_nicknames);
            candidate.restore_from_session(proposed);
            candidate.provisional = proposed.provisional;
            self.proposed_match = Some(Box::new(candidate));
        }
        remaps
    }

    pub fn restore_from_record(&mut self, r: &MatchRecord) {
        self.restore_from_record_with_locked(r, None);
    }

    pub(crate) fn restore_from_record_with_locked(
        &mut self,
        r: &MatchRecord,
        locked_restored: Option<&[bool]>,
    ) {
        for (&tid, &rgb) in &r.team_colors {
            self.team_colors.entry(tid).or_insert(rgb);
        }
        let on_screen_id = r
            .match_id
            .split_once("_r")
            .or_else(|| r.match_id.split_once("_d"))
            .or_else(|| r.match_id.split_once("_v"))
            .map(|(id, _)| id)
            .filter(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_else(|| r.match_id.clone());
        let archive_key = if r.match_id != on_screen_id {
            Some(r.match_id.clone())
        } else {
            None
        };
        let _ = self.restore_and_merge(
            Some(on_screen_id),
            archive_key,
            r.started_at_unix,
            r.my_nick.as_deref(),
            r.my_team_id,
            r.hud_alive.or(r.min_hud_alive),
            r.min_hud_alive,
            r.max_hud_alive,
            r.squad_slots.as_ref(),
            &r.own_roster,
            &r.events,
            locked_restored,
        );
        self.pre_bind_started_unix = self.pre_bind_started_unix.or(r.pre_bind_started_unix);
    }

    #[allow(clippy::too_many_arguments)]
    fn restore_and_merge(
        &mut self,
        match_id: Option<String>,
        archive_key: Option<String>,
        started_at_unix: u64,
        restored_nick: Option<&str>,
        restored_team_id: Option<u8>,
        restored_hud_alive: Option<u8>,
        restored_min_alive: Option<u8>,
        restored_max_alive: Option<u8>,
        restored_slots: Option<&[Option<String>; 4]>,
        restored_roster: &[String],
        restored_events: &[MatchEvent],
        locked_restored: Option<&[bool]>,
    ) -> BTreeMap<u64, u64> {
        // Capture any live state observed since startup BEFORE replacing with restored history,
        // so events received while waiting for 2 Match ID reads are merged instead of dropped!
        let prev_started = self.started_at_unix;
        let live_events = std::mem::take(&mut self.events);
        let live_hud_alive = self.hud_alive;
        let live_min_alive = self.min_hud_alive;
        let live_max_alive = self.max_hud_alive;
        let live_squad = self.detected_squad_slots.clone();
        let live_team_id = self.my_team_id;

        if self.current_match_id.is_none()
            && prev_started.is_some()
            && prev_started != Some(started_at_unix)
        {
            self.pre_bind_started_unix = self.pre_bind_started_unix.or(prev_started);
        }
        self.current_match_id = match_id;
        self.archive_key = archive_key;
        self.match_status = "resumed".to_string();
        self.pending_match_id = None;
        // Merging an archive into a just accepted match must keep later prompts.
        self.started_at_unix = Some(started_at_unix);
        if let Some(n) = restored_nick.map(str::trim).filter(|n| normalize_nick_core(n).len() >= 3) {
            let in_saved_roster = restored_roster.is_empty()
                || restored_roster.iter().any(|r| names_similar(r, n));
            if in_saved_roster {
                let adopt = match self.detected_my_nick.as_deref() {
                    None => true,
                    Some(cur) if names_similar(cur, n) => is_better_nick(cur, n),
                    Some(_) => false,
                };
                if adopt {
                    self.detected_my_nick = Some(n.to_string());
                    self.pending_my_nick = None;
                }
            }
        }
        self.my_team_id = restored_team_id.filter(|&id| !implausible_badge(id, self.team_size))
            .or(live_team_id);
        self.hud_alive = live_hud_alive.or(restored_hud_alive);
        self.min_hud_alive = match (restored_min_alive, live_min_alive) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.max_hud_alive = match (restored_max_alive, live_max_alive) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };

        let mut merged_slots = live_squad;
        if let Some(slots) = restored_slots {
            for (idx, opt) in slots.iter().enumerate().take(4) {
                let Some(raw) = opt.as_deref() else {
                    continue;
                };
                let clean = raw.trim();
                if clean.len() < 3 {
                    continue;
                }
                let separate = slots.iter().enumerate().any(|(i, n)| i != idx
                    && n.as_deref().is_some_and(|s| names_similar(s, clean) && !same_spelling(s, clean)));
                if let Some(existing) = merged_slots
                    .iter_mut()
                    .flatten()
                    .find(|e| same_spelling(e, clean) || (!separate && names_similar(e, clean)))
                {
                    if is_better_nick(existing, clean) {
                        *existing = clean.to_string();
                    }
                } else if merged_slots[idx].is_none() {
                    merged_slots[idx] = Some(clean.to_string());
                } else if let Some(empty) = merged_slots.iter_mut().find(|s| s.is_none()) {
                    *empty = Some(clean.to_string());
                }
            }
        } else {
            // Legacy session/archive without explicit squad_slots: avoid baking purely manual
            // settings aliases into live detected_squad_slots so real teammates aren't evicted.
            for raw in restored_roster {
                let clean = raw.trim();
                if clean.len() < 3 {
                    continue;
                }
                let manual_only = self.manual_nicknames.iter().any(|m| names_similar(m, clean))
                    && !self
                        .detected_my_nick
                        .as_deref()
                        .is_some_and(|me| names_similar(me, clean));
                if manual_only {
                    continue;
                }
                if let Some(existing) = merged_slots
                    .iter_mut()
                    .flatten()
                    .find(|e| names_similar(e, clean))
                {
                    if is_better_nick(existing, clean) {
                        *existing = clean.to_string();
                    }
                } else if let Some(empty) = merged_slots.iter_mut().find(|s| s.is_none()) {
                    *empty = Some(clean.to_string());
                }
            }
        }
        self.detected_squad_slots = merged_slots;
        self.pending_squad_slots = Default::default();

        self.events = restored_events.to_vec();
        for event in &mut self.events {
            event.clear_environment_attacker();
            event.restored = true;
            if event.weapon_name.is_some() && event.weapon_score == 0.0 {
                // Seed restored confirmed weapons so a single weak post-restart misread cannot overwrite them.
                event.weapon_score = 0.75;
                event.weapon_hits = event.weapon_hits.max(2);
            }
        }
        self.next_id = self.events.iter().map(|e| e.id).max().unwrap_or(0) + 1;
        let first_live_id = self.next_id;
        // IDs follow confirmation order, which can differ from the chronological
        // order of a late-confirmed knock. Shift the cut and live IDs together.
        let previous_cut = self.feed_from_id;
        let mut matched_restored = match locked_restored {
            Some(mask) if mask.len() == restored_events.len() => mask.to_vec(),
            _ => vec![false; restored_events.len()],
        };
        let mut event_ids = BTreeMap::new();
        let mut restored_id_remaps = BTreeMap::new();

        for mut live_ev in live_events {
            let live_id = live_ev.id;
            let is_knock = live_ev.action == "knock";
            let mut merged_into = None;
            let saved = &self.events[..restored_events.len()];
            let exact = saved.iter().enumerate().find(|(idx, existing)| {
                !matched_restored[*idx]
                    && crate::match_store::event_key(existing) == crate::match_store::event_key(&live_ev)
            });
            for (idx, existing) in exact.into_iter().chain(saved.iter().enumerate().rev()) {
                if matched_restored[idx] || (existing.action == "knock") != is_knock {
                    continue;
                }
                if existing.id == live_ev.id && existing.at_ms == live_ev.at_ms
                    && (existing.attacker_team != live_ev.attacker_team || existing.victim_team != live_ev.victim_team)
                    && (live_ev.compatible_archive_row(existing, restored_team_id)
                        || existing.compatible_archive_row(&live_ev, live_team_id))
                {
                    merged_into = Some(idx);
                    break;
                }
                let atk_ok = existing.attacker_compatible(live_ev.attacker_team, live_ev.attacker_name.as_deref())
                    || existing.same_incomplete_knock(&live_ev);
                if is_knock {
                    let (earlier, later) = if existing.at_ms <= live_ev.at_ms {
                        (existing, &live_ev)
                    } else {
                        (&live_ev, existing)
                    };
                    if !atk_ok || !earlier.can_match_at(later.at_ms) {
                        continue;
                    }
                } else if existing.at_ms.abs_diff(live_ev.at_ms) > 45_000 {
                    continue;
                }
                let same_team = existing.victim_team == live_ev.victim_team;
                let vic_sim = names_similar(&existing.victim_name, &live_ev.victim_name);
                let weak = is_weak_name(&existing.victim_name) || is_weak_name(&live_ev.victim_name);
                let weap_ok = existing.weapon_name == live_ev.weapon_name
                    || existing.weapon_name.is_none()
                    || live_ev.weapon_name.is_none();
                let weak_in_window = weak
                    && atk_ok
                    && weap_ok
                    && existing.at_ms.abs_diff(live_ev.at_ms) <= 12_000;
                let same_ts_loose = same_team
                    && existing.at_ms == live_ev.at_ms
                    && atk_ok
                    && weap_ok
                    && names_loosely_related(&existing.victim_name, &live_ev.victim_name);
                if (same_team && ((!weak && vic_sim) || weak_in_window || same_ts_loose))
                    || (!weak
                        && vic_sim
                        && atk_ok
                        && weap_ok
                        && normalize_nick_core(&live_ev.victim_name).len() >= 6)
                {
                    merged_into = Some(idx);
                    break;
                }
            }
            if let Some(idx) = merged_into {
                matched_restored[idx] = true;
                let prev_vic_team = self.events[idx].victim_team;
                let prev_atk_team = self.events[idx].attacker_team;
                let prev_atk_name = self.events[idx].attacker_name.clone();
                self.events[idx].merge_badge_votes(&live_ev, self.team_size);
                let ex = &mut self.events[idx];
                ex.merge_cause(&live_ev, self.team_size);
                let ex_is_cause = is_cause_only_weapon(ex.weapon_name.as_deref());
                if previous_cut.is_some_and(|cut| live_ev.id >= cut) {
                    let old_restored_id = ex.id;
                    let new_id = first_live_id + live_ev.id - 1;
                    ex.id = new_id;
                    restored_id_remaps.insert(old_restored_id, new_id);
                }
                event_ids.insert(live_id, ex.id);
                if should_upgrade_name(&ex.victim_name, &live_ev.victim_name) {
                    ex.victim_name.clone_from(&live_ev.victim_name);
                }
                if !ex_is_cause && ex.attacker_team.is_none() && live_ev.attacker_team.is_some() {
                    ex.attacker_team = live_ev.attacker_team;
                }
                if !ex_is_cause {
                    if let Some(new_atk) = &live_ev.attacker_name {
                        let replace = ex
                            .attacker_name
                            .as_deref()
                            .map(|old| should_upgrade_name(old, new_atk))
                            .unwrap_or(true);
                        if replace {
                            ex.attacker_name = Some(new_atk.clone());
                        }
                    }
                }
                if live_ev.weapon_name.is_some() && ex.weapon_name.is_none() {
                    ex.weapon_name = live_ev.weapon_name.clone();
                    ex.weapon_icon = live_ev.weapon_icon.clone();
                    ex.weapon_score = live_ev.weapon_score;
                    ex.weapon_hits = live_ev.weapon_hits.max(1);
                    ex.is_wipe_credit = false;
                }
                let identity_mutated = ex.victim_team != prev_vic_team
                    || ex.attacker_team != prev_atk_team
                    || ex.attacker_name != prev_atk_name;
                if identity_mutated {
                    ex.confirmed_player_attack = false;
                }
                if ex.confirmed_by(&live_ev) {
                    ex.confirmed_player_attack = true;
                }
                ex.seen_with_death |= live_ev.seen_with_death;
                ex.headshot |= live_ev.headshot;
                ex.last_seen_ms = ex.last_seen_ms.max(live_ev.last_seen_ms);
                ex.restored = live_ev.restored;
                if ex.attacker_width_px == 0 {
                    ex.attacker_width_px = live_ev.attacker_width_px;
                }
                if ex.victim_width_px == 0 {
                    ex.victim_width_px = live_ev.victim_width_px;
                }
                ex.consensus_locked |= live_ev.consensus_locked;
                ex.clear_environment_attacker();
            } else {
                if previous_cut.is_some() {
                    live_ev.id += first_live_id - 1;
                } else {
                    live_ev.id = self.next_id;
                    self.next_id += 1;
                }
                event_ids.insert(live_id, live_ev.id);
                self.events.push(live_ev);
            }
        }
        self.explained_death_ids = self.explained_death_ids.iter()
            .filter_map(|id| event_ids.get(id).copied()).collect();
        self.player_rechecks = std::mem::take(&mut self.player_rechecks).into_iter()
            .filter_map(|(id, check)| Some((*event_ids.get(&id)?, check))).collect();
        self.squad_knocks.retain_mut(|read| {
            if let Some(id) = read.event_id {
                let Some(&new_id) = event_ids.get(&id) else { return false };
                read.event_id = Some(new_id);
            }
            true
        });

        if let Some(cut) = previous_cut {
            // A hidden live row may have merged into a saved row without consuming an ID.
            self.next_id = self.events.iter().map(|e| e.id).max().unwrap_or(0) + 1;
            self.feed_from_id = Some((first_live_id + cut - 1).min(self.next_id));
        }

        // Keep chronological order and consistent relative timestamps across restored + newly merged events
        self.events.sort_by_key(|e| e.at_ms);
        self.discard_phantom_knocks(&self.own_roster());
        self.start_ms = self.events.first().map(|e| e.at_ms);
        let base_ms = self.start_ms.unwrap_or(0);
        for e in &mut self.events {
            if !self.use_absolute_ts {
                let rel_sec = e.at_ms.saturating_sub(base_ms) / 1000;
                e.ts_label = format!("{:02}:{:02}", rel_sec / 60, rel_sec % 60);
            }
        }
        self.recompute_own_team();
        restored_id_remaps
    }

    pub fn set_detected_my_nick(&mut self, nick: &str) -> bool {
        let clean = nick.trim();
        if normalize_nick_core(clean).len() < 3 {
            return false;
        }
        let winning_nick: Option<String> = match &self.detected_my_nick {
            None => {
                self.pending_my_nick = None;
                Some(clean.to_string())
            }
            Some(cur) if cur.eq_ignore_ascii_case(clean) => {
                self.pending_my_nick = None;
                None
            }
            Some(cur) if names_similar(cur, clean) => {
                self.pending_my_nick = None;
                is_better_nick(cur, clean).then(|| clean.to_string())
            }
            Some(_) => {
                // Dissimilar nickname (e.g. single-frame watermark glitch vs account/stream switch):
                // require 2 consistent reads before replacing a confirmed detected_my_nick.
                let confirmed = if let Some((prev, hits)) = &mut self.pending_my_nick {
                    if names_similar(prev, clean) {
                        *hits += 1;
                        if is_better_nick(prev, clean) {
                            *prev = clean.to_string();
                        }
                        *hits >= 2
                    } else {
                        self.pending_my_nick = Some((clean.to_string(), 1));
                        false
                    }
                } else {
                    self.pending_my_nick = Some((clean.to_string(), 1));
                    false
                };
                if confirmed {
                    self.pending_my_nick.take().map(|(best, _)| best)
                } else {
                    None
                }
            }
        };
        if let Some(best) = winning_nick {
            let previous = self.primary_my_nick();
            self.detected_my_nick = Some(best);
            self.recompute_after_identity_change(previous);
            true
        } else {
            false
        }
    }

    // Route live rows away from the completed game while the watermark is
    // being verified. A single reading must not open the switch prompt.
    pub fn buffer_pending_live_match(&mut self, nick: Option<String>) -> bool {
        let Some((id, _)) = &self.pending_match_id else { return false };
        if self.dismissed_new_match_id.as_ref() == Some(id)
            || self.current_match_id.as_ref() == Some(id)
        {
            return false;
        }
        let active = self.capture_match();
        if active.provisional || active.current_match_id.is_none()
            || active.current_match_id.as_ref() == Some(id) || !active.has_boundary_hint()
        {
            return false;
        }
        let id = id.clone();
        let active = self.capture_match_mut();
        let mut next = active.new_match(id, nick);
        next.provisional = true;
        active.proposed_match = Some(Box::new(next));
        true
    }

    fn provisional_parent(&mut self) -> Option<&mut Self> {
        let mut current = self;
        loop {
            if current.proposed_match.as_ref()?.provisional {
                return Some(current);
            }
            current = current.proposed_match.as_deref_mut()?;
        }
    }

    /// 2-read stability filter + Hamming-distance OCR guard for the six-character alphanumeric bottom-right Match ID watermark.
    /// Rejects 1-2 char static-background OCR glitches mid-match (unless a recent confirmed ALIVE jump or lobby sighting indicates a boundary),
    /// and returns a confirmed transition once a genuinely new Match ID is observed twice in a row.
    pub fn observe_match_id(&mut self, raw_id: &str) -> MatchIdTransition {
        let id = raw_id.trim().to_ascii_lowercase();
        if id.len() != 6 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
            // Tolerate 1-2 transient OCR misses (e.g. smoke/bright sand) before expiring a pending ID
            self.pending_match_id_misses = self.pending_match_id_misses.saturating_add(1);
            if self.pending_match_id_misses >= 3 {
                self.pending_match_id = None;
                self.pending_match_id_misses = 0;
                if let Some(parent) = self.provisional_parent() {
                    parent.keep_current_match();
                }
            }
            return MatchIdTransition::None;
        }
        self.pending_match_id_misses = 0;
        let repeated = self.pending_match_id.as_ref().is_some_and(|(prev, _)| prev == &id);
        let previous_id = self.current_match_id.as_ref() == Some(&id);
        if let Some(parent) = self.provisional_parent() {
            if parent.current_match_id.as_ref() == Some(&id) {
                parent.keep_current_match();
                self.pending_match_id = None;
            } else if previous_id {
                // A stale root ID cannot replace a later buffered round.
                self.pending_match_id = None;
                return MatchIdTransition::None;
            } else if let Some(next) = parent.proposed_match.as_mut() {
                // Correcting the first read must not create another game.
                next.current_match_id = Some(id.clone());
                next.provisional = !repeated;
            }
        }
        if previous_id {
            // A stale watermark must not merge two pending rounds. Retract a
            // single candidate only after two readings of its parent ID.
            if let Some(candidate) = &self.proposed_match {
                if candidate.proposed_match.is_some() {
                    self.pending_match_id = None;
                    return MatchIdTransition::None;
                }
                if !self.pending_match_id.as_ref().is_some_and(|(prev, _)| prev == &id) {
                    self.pending_match_id = Some((id, 1));
                    return MatchIdTransition::None;
                }
            }
            self.pending_match_id = None;
            self.keep_current_match();
            self.boundary_hint = None;
            self.lobby_samples = 0;
            self.confirm_current_alive();
            self.dismissed_new_match_id = None;
            if self.match_status == "new" && !self.events.is_empty() {
                self.match_status = "active".to_string();
            }
            return MatchIdTransition::None;
        }
        let active = self.capture_match();
        if let Some(cur) = active.current_match_id.as_deref() {
            // Only a boundary observed in this round authorizes a nearby ID.
            // A lobby seen before the first prompt cannot authorize a third match.
            let close = match_id_hamming(cur, &id) <= 2
                || self.current_match_id.as_deref().is_some_and(|old| match_id_hamming(old, &id) <= 2);
            if cur != id && close && !active.has_boundary_hint() {
                self.pending_match_id = None;
                return MatchIdTransition::None;
            }
        }
        if let Some((prev, hits)) = &mut self.pending_match_id {
            if *prev == id {
                *hits += 1;
                if *hits >= 2 {
                    self.pending_match_id = None;
                    return match self.current_match_id.clone() {
                        None => MatchIdTransition::Bound(id),
                        Some(old) => MatchIdTransition::NewMatch {
                            prev: old,
                            next: id,
                        },
                    };
                }
                return MatchIdTransition::None;
            }
        }
        self.pending_match_id = Some((id, 1));
        MatchIdTransition::None
    }

    /// Returns the best known personal nickname of the local player (for "Only My Events" filtering & analytics).
    /// Prefers bottom-right watermark nick (upgraded with bottom-left squad HUD clan-tag spelling if matching)
    /// or the user's manually configured nickname. Never guesses from arbitrary squad HUD slots (could be a teammate!).
    pub fn primary_my_nick(&self) -> Option<String> {
        if let Some(me) = &self.detected_my_nick {
            if let Some(better) = self.personal_hud_slot(me).filter(|s| is_better_nick(me, s)) {
                return Some(better.clone());
            }
            return Some(self.with_confirmed_clan(me).to_owned());
        }
        self.manual_nicknames
            .iter()
            .find(|n| normalize_nick_core(n).len() >= 3)
            .map(|n| self.with_confirmed_clan(n).to_owned())
    }

    // The watermark can omit a tag. Use it only after repeated sightings of the
    // exact spelling on our team, never from a fuzzy match on a different badge.
    fn with_confirmed_clan<'a>(&'a self, nick: &'a str) -> &'a str {
        let Some(team) = self.my_team_id else { return nick };
        if extract_clan_tag(nick).is_some() {
            return nick;
        }
        let mut counts: BTreeMap<&'a str, usize> = BTreeMap::new();
        let mut first_seen: Option<&'a str> = None;
        let mut total = 0usize;
        for event in &self.events {
            let players = [
                (event.attacker_team, event.attacker_name.as_deref()),
                (Some(event.victim_team), Some(event.victim_name.as_str())),
            ];
            for (badge, name) in players {
                let Some(name) = name else { continue };
                if badge != Some(team) || !name.starts_with('[')
                    || !strip_clan_prefix(name).eq_ignore_ascii_case(nick)
                    || extract_clan_tag(name).is_none()
                {
                    continue;
                }
                if first_seen.is_some_and(|first| conflicting_clans(first, name)) {
                    return nick;
                }
                if first_seen.is_none() {
                    first_seen = Some(name);
                }
                *counts.entry(name).or_default() += 1;
                total += 1;
            }
        }
        if total < 2 {
            return nick;
        }
        counts
            .into_iter()
            .max_by_key(|&(name, cnt)| (cnt, name_quality(name)))
            .map(|(name, _)| name)
            .unwrap_or(nick)
    }

    fn set_boundary_hint(&mut self, now_ms: u64) {
        self.boundary_hint = Some(if self.use_absolute_ts {
            BoundaryHint::RecordingMs(now_ms)
        } else {
            BoundaryHint::Wall(std::time::Instant::now())
        });
    }

    pub fn set_capture_clock(&mut self, now_ms: u64) {
        self.last_capture_ms = now_ms;
    }

    pub fn video_end_ms(&self, now_ms: u64) -> u64 {
        // While the confirmation is open, playback advances on the proposed match.
        if self.proposed_match.is_some() {
            self.last_capture_ms
        } else {
            now_ms
        }
    }

    fn has_boundary_hint(&self) -> bool {
        match self.boundary_hint {
            Some(BoundaryHint::Wall(t)) => t.elapsed().as_secs() < 180,
            Some(BoundaryHint::RecordingMs(ms)) => {
                self.last_capture_ms >= ms && self.last_capture_ms.saturating_sub(ms) < 180_000
            }
            None => false,
        }
    }

    pub fn observed_alive(&self) -> Option<u8> {
        self.boundary_alive.map(|a| a.current).or(self.hud_alive)
    }

    pub fn confirm_current_alive(&mut self) -> bool {
        if let Some(val) = self.boundary_alive.take() {
            self.record_alive(val);
            return true;
        }
        false
    }

    // Keep the last accepted reading separate from an unverified OCR change.
    // A single missed or misread counter must not repopulate the entire grid.
    fn update_hud_alive(&mut self, val: u8, now_ms: u64) {
        if !self.has_boundary_hint() {
            self.confirm_current_alive();
        }
        let current = self.observed_alive();
        let previous = self.last_alive_sample.filter(|&(_, at)| now_ms.saturating_sub(at) <= HUD_GAP_MS);
        if previous.is_none()
            && !self.in_lobby()
            && self.last_alive_sample.is_some_and(|(_, at)| now_ms.saturating_sub(at) > HUD_GAP_MS)
        {
            self.last_alive_sample = None;
            self.alive_since_ms = None;
            self.alive_count_since_ms = None;
        }
        let mut newly_explained_ids: Vec<u64> = Vec::new();
        let explained = previous.is_some_and(|(prev, at)| {
            if prev <= val || prev - val > 6 { return false; }
            let need = (prev - val) as usize;
            let collect = |since_ms: u64, cross_boundary: bool| {
                let mut deaths = std::collections::BTreeSet::new();
                let mut ids = Vec::new();
                for e in self.events.iter().rev().take_while(|e| e.at_ms >= since_ms) {
                    if e.action == "knock"
                        || e.victim_name.starts_with("Player#")
                        || self.explained_death_ids.contains(&e.id)
                    {
                        continue;
                    }
                    if cross_boundary
                        && e.at_ms < at
                        && !e.last_seen_ms.is_some_and(|l| l >= at)
                        && at.saturating_sub(e.at_ms) > 600
                    {
                        continue;
                    }
                    deaths.insert((e.victim_team, e.victim_name.as_str()));
                    ids.push(e.id);
                }
                (deaths.len(), ids)
            };
            let (strict_len, strict_ids) = collect(at, false);
            if strict_len == need {
                newly_explained_ids = strict_ids;
                return true;
            }
            if strict_len < need {
                // Include deaths whose 1st frame preceded the previous HUD poll and
                // confirmed across the boundary, without reaching before the current count began.
                let lookback = at
                    .saturating_sub(1_000)
                    .max(self.alive_count_since_ms.unwrap_or(0));
                let (ext_len, ext_ids) = collect(lookback, true);
                if ext_len == need {
                    newly_explained_ids = ext_ids;
                    return true;
                }
            }
            false
        });
        if explained {
            self.explained_death_ids.extend(newly_explained_ids);
        }
        let mut since = now_ms;
        if current != Some(val) && !explained {
            // A second reading may be lower during a burst of deaths. An
            // opposite-direction reading must never confirm an isolated spike.
            let confirmed = self.pending_alive.filter(|&(pending, at)| {
                now_ms.saturating_sub(at) <= HUD_GAP_MS && (pending == val ||
                    (pending > val && pending - val <= 3
                        && current.is_none_or(|cur| (val > cur) == (pending > cur))))
            });
            let Some((pending, at)) = confirmed else {
                self.pending_alive = Some((val, now_ms));
                return;
            };
            if pending == val { since = at; }
        }
        if current != Some(val) {
            self.apply_confirmed_alive(val, now_ms);
        } else {
            self.pending_alive = None;
        }
        if self.boundary_alive.is_some() {
            self.last_alive_sample = None;
            self.alive_since_ms = None;
            self.alive_count_since_ms = None;
            return;
        }
        if previous.is_none() || current != Some(val) {
            self.alive_count_since_ms = Some(since);
        }
        if previous.is_none() || (current != Some(val) && !explained) {
            self.alive_since_ms = Some(since);
        }
        self.last_alive_sample = Some((val, now_ms));
    }

    fn apply_confirmed_alive(&mut self, val: u8, now_ms: u64) {
        self.pending_alive = None;
        // The HUD can show the next game's population before its watermark is stable.
        // Keep both the outcome and the extrema of the previous game intact.
        let jump = self.current_match_id.is_some()
            && self.observed_alive().is_some_and(|n| val >= n.saturating_add(5));
        if jump {
            self.set_boundary_hint(now_ms);
        }
        let reading = AliveReadings { current: val, min: val, max: val };
        if let Some(counts) = self.boundary_alive.as_mut() {
            counts.current = val;
            counts.min = counts.min.min(val);
            counts.max = counts.max.max(val);
        } else if jump {
            self.boundary_alive = Some(reading);
        } else {
            self.record_alive(reading);
        }
    }

    fn record_alive(&mut self, counts: AliveReadings) {
        self.hud_alive = Some(counts.current);
        self.min_hud_alive = Some(self.min_hud_alive.map_or(counts.min, |m| m.min(counts.min)));
        self.max_hud_alive = Some(self.max_hud_alive.map_or(counts.max, |m| m.max(counts.max)));
    }

    pub fn in_lobby(&self) -> bool {
        self.lobby_samples >= 2
    }

    pub fn has_match_data(&self) -> bool {
        self.current_match_id.is_some() || !self.events.is_empty() || self.hud_alive.is_some()
    }

    pub fn observe_lobby(&mut self, visible: bool) -> bool {
        self.observe_lobby_at(visible, self.last_capture_ms)
    }

    pub fn observe_lobby_at(&mut self, visible: bool, now_ms: u64) -> bool {
        self.last_capture_ms = now_ms;
        let previous = self.lobby_samples;
        self.lobby_samples = match (previous, visible) {
            (0, true) => 1,
            (_, true) => 3,
            (3, false) => 2,
            _ => 0,
        };
        if self.in_lobby() && self.has_match_data() {
            self.set_boundary_hint(now_ms);
        }
        previous < 2 && self.in_lobby()
    }

    // The inventory describes the current POV. Never synthesize feed entries from it.
    pub fn observe_hud(&mut self, alive: Option<u8>, killed: Option<u8>, now_ms: u64) -> bool {
        self.last_capture_ms = now_ms;
        let before = (self.hud_alive, self.observed_alive(), self.alive_since_ms, self.hud_killed);
        let pending = self.pending_killed.take();
        if let Some(val @ 1..=100) = alive {
            let recent = self.pending_alive.or(self.last_alive_sample)
                .is_some_and(|(_, at)| now_ms.saturating_sub(at) <= HUD_GAP_MS);
            self.update_hud_alive(val, now_ms);
            if self.boundary_alive.is_none() {
                if killed.is_some() && killed == pending && recent {
                    self.hud_killed = killed;
                }
                self.pending_killed = killed;
            }
        } else if !self.in_lobby()
            && self.last_alive_sample.is_some_and(|(_, at)| now_ms.saturating_sub(at) > HUD_GAP_MS)
        {
            self.last_alive_sample = None;
            self.alive_since_ms = None;
            self.alive_count_since_ms = None;
        }
        before != (self.hud_alive, self.observed_alive(), self.alive_since_ms, self.hud_killed)
    }

    pub fn clear_feed(&mut self) {
        self.feed_from_id = Some(self.next_id);
        // Keep matching rows still on screen so the next capture cannot
        // count them again as new anonymous attacks.
        for read in &mut self.squad_knocks {
            if read.event_id.is_some() || read.badges.is_some() {
                read.hidden = true;
            }
        }
        if let Some(candidate) = &mut self.proposed_match {
            candidate.clear_feed();
        }
    }

    pub fn set_team_size(&mut self, size: usize) {
        let size = size.clamp(1, 4);
        if self.team_size != size {
            self.team_size = size;
            self.recompute_own_team();
        }
        if let Some(candidate) = &mut self.proposed_match {
            candidate.set_team_size(size);
        }
    }

    pub fn set_knock_timeout_secs(&mut self, secs: u64) {
        self.knock_timeout_secs = secs;
        if let Some(candidate) = &mut self.proposed_match {
            candidate.set_knock_timeout_secs(secs);
        }
    }

    pub fn set_manual_nicknames(&mut self, names: &[String]) {
        if let Some(candidate) = &mut self.proposed_match {
            candidate.set_manual_nicknames(names);
        }
        let previous = self.primary_my_nick();
        self.manual_nicknames = names.to_vec();
        self.recompute_after_identity_change(previous);
    }

    fn recompute_after_identity_change(&mut self, previous: Option<String>) {
        if let Some(old) = previous {
            if !self.own_roster().iter().any(|name| names_similar(&old, name)) {
                self.my_team_id = None;
            }
        }
        self.recompute_own_team();
    }

    pub fn match_start_ms(&self) -> Option<u64> {
        self.start_ms
    }

    pub fn detected_squad_slots(&self) -> &[Option<String>; 4] {
        &self.detected_squad_slots
    }

    pub fn detected_squad_names(&self) -> Vec<String> {
        self.detected_squad_slots
            .iter()
            .filter_map(|s| s.clone())
            .collect()
    }

    /// Retry incomplete slots and verify a possible correction on the next HUD scan.
    pub fn squad_needs_retry(&self) -> bool {
        let good_count = self
            .detected_squad_slots
            .iter()
            .filter_map(|s| s.as_deref())
            .filter(|s| is_good_squad_name(s))
            .count();
        good_count < self.team_size || self.pending_squad_slots.iter().any(Option::is_some)
    }

    /// Merges newly OCR'd bottom-left HUD teammates by fixed HUD slot (0..3) without ever erasing
    /// previously confirmed names when Inventory/Map hides the corner. Automatically upgrades partial
    /// reads (e.g. "ITAGI" -> "[TAG] PlayerOne") on retry!
    pub fn merge_detected_squad_slots(&mut self, slots: &[(usize, String)]) -> bool {
        let mut changed = false;
        let previous = std::mem::take(&mut self.pending_squad_slots);
        for (slot_idx, raw) in slots {
            if *slot_idx >= 4 {
                continue;
            }
            let clean = raw.trim();
            if clean.len() < 3 {
                continue;
            }
            // Keep similar spellings in separate slots after a repeated simultaneous read.
            let distinct_pair = slots.iter().any(|(i, other)| {
                i != slot_idx && *i < 4 && is_good_squad_name(other) && is_good_squad_name(clean)
                    && names_similar(other, clean) && !same_spelling(other, clean)
                    && self.detected_squad_slots[*i].as_deref().is_some_and(|s| same_spelling(s, other))
            });
            if distinct_pair && self.detected_squad_slots[*slot_idx].is_none()
                && !previous[*slot_idx].as_deref().is_some_and(|s| same_spelling(s, clean))
            {
                self.pending_squad_slots[*slot_idx] = Some(clean.to_owned());
                continue;
            }
            let own_slot = self.detected_squad_slots[*slot_idx].as_deref().is_some_and(|n| same_spelling(n, clean));
            if let Some(other_idx) = self
                .detected_squad_slots
                .iter()
                .enumerate()
                .find_map(|(i, s)| {
                    (i != *slot_idx && s.as_deref().is_some_and(|e| {
                        same_spelling(e, clean) || (!distinct_pair && !own_slot && names_similar(e, clean))
                    }))
                        .then_some(i)
                })
            {
                if let Some(existing) = &mut self.detected_squad_slots[other_idx] {
                    if is_better_nick(existing, clean) {
                        *existing = clean.to_string();
                        changed = true;
                    }
                }
                continue;
            }
            let existing_action = match self.detected_squad_slots[*slot_idx].as_deref() {
                None => 0u8, // insert into slot_idx
                Some(existing) if names_similar(existing, clean) || is_weak_name(existing) => {
                    if is_better_nick(existing, clean) {
                        1 // upgrade in place
                    } else {
                        3 // keep existing
                    }
                }
                Some(existing) => {
                    let occupied = self.detected_squad_slots.iter().flatten().count();
                    let protected_existing = self
                        .detected_my_nick
                        .as_deref()
                        .is_some_and(|me| names_similar(me, existing))
                        || self
                            .events
                            .iter()
                            .any(|e| e.action != "knock" && names_similar(&e.victim_name, existing));
                    if occupied < self.team_size && self.detected_squad_slots.iter().any(|s| s.is_none()) {
                        2 // preserve distinct restored player, place new player in free slot within team_size
                    } else if protected_existing {
                        3 // A spectator's HUD cannot replace a known dead player or our watermark.
                    } else if !is_good_squad_name(existing)
                        && !is_weak_name(clean)
                        && (is_good_squad_name(clean) || name_quality(clean) > name_quality(existing))
                    {
                        1
                    } else if !is_good_squad_name(clean) {
                        3
                    } else if previous[*slot_idx].as_deref().is_some_and(|n| names_similar(n, clean)) {
                        1
                    } else {
                        self.pending_squad_slots[*slot_idx] = Some(clean.to_owned());
                        3
                    }
                }
            };
            match existing_action {
                0 | 1 => {
                    self.detected_squad_slots[*slot_idx] = Some(clean.to_string());
                    changed = true;
                }
                2 => {
                    if let Some(empty) = self.detected_squad_slots.iter_mut().find(|s| s.is_none()) {
                        *empty = Some(clean.to_string());
                        changed = true;
                    }
                }
                _ => {}
            }
        }
        if changed {
            self.recompute_own_team();
        }
        changed
    }

    fn personal_hud_slot(&self, me: &str) -> Option<&String> {
        self.detected_squad_slots.iter().flatten()
            .filter(|s| names_similar(s, me))
            .max_by_key(|s| (same_spelling(s, me), is_better_nick(me, s)))
    }

    pub fn own_roster(&self) -> Vec<String> {
        let mut out = Vec::new();
        let personal_slot = self.detected_my_nick.as_deref().and_then(|me| self.personal_hud_slot(me));
        if self.detected_my_nick.is_some() {
            out.extend(self.primary_my_nick());
        }
        for n in self.detected_squad_slots.iter().flatten() {
            if out.len() == self.team_size {
                break;
            }
            if personal_slot != Some(n) && normalize_nick_core(n).len() >= 3
                && exact_roster_match(&out, n).is_none()
            {
                out.push(self.with_confirmed_clan(n).to_owned());
            }
        }
        for n in &self.manual_nicknames {
            if out.len() == self.team_size {
                break;
            }
            if normalize_nick_core(n).len() >= 3 && !out.iter().any(|e| names_similar(e, n)) {
                out.push(self.with_confirmed_clan(n).to_owned());
            }
        }
        out
    }

    fn roster_match<'a>(&self, roster: &'a [String], name: &str, badge: u8) -> Option<&'a String> {
        let outlier = implausible_badge(badge, self.team_size);
        // An impossible badge cannot identify a rival. Keep exact short names
        // attached to the squad both before and after its real number is known.
        if outlier || self.my_team_id == Some(badge) {
            if let Some(exact) = exact_roster_match(roster, name) {
                return Some(exact);
            }
        }
        self.my_team_id?;
        roster.iter().find(|nick| matches_roster_badge(name, nick)).or_else(|| {
            if !outlier { return None; }
            let mut matches = roster.iter().filter(|nick| matches_noisy_roster_name(name, nick));
            let first = matches.next()?;
            matches.next().is_none().then_some(first)
        })
    }

    fn victim_team(&self, name: &str, badge: u8, attacker: Option<u8>) -> u8 {
        let mine = self.my_team_id.unwrap_or(0);
        if badge != mine && attacker != Some(mine)
            && self.roster_match(&self.own_roster(), name, badge).is_some()
        {
            mine
        } else {
            badge
        }
    }

    pub fn recompute_own_team(&mut self) {
        self.update_own_team();
        self.refresh_finishes();
    }

    fn update_own_team(&mut self) {
        let active = self.own_roster();
        let roster = active.as_slice();
        // Fuzzy reads can establish a provisional number, but cannot outvote
        // a roster match just because a similarly named opponent is active.
        let mut votes: BTreeMap<(bool, u8), (usize, usize)> = BTreeMap::new();
        // In Solo mode each team ID has exactly 1 player: track how many clean non-own events
        // prove a team ID actually belongs to another player (prevents badge misread #57->#52
        // from stealing opponent #52's kills as *MY_TEAM*).
        let mut solo_other_clean: BTreeMap<u8, usize> = BTreeMap::new();
        for (idx, ev) in self.events.iter().enumerate() {
            let (attacker, victim) = ev.roster_sides(roster, None);
            let mut vote = |id, name: &str| {
                if implausible_badge(id, self.team_size) {
                    return;
                }
                let strong = roster.iter().any(|nick| matches_roster_badge(name, nick))
                    || exact_roster_match(roster, name).is_some();
                let entry = votes.entry((strong, id)).or_default();
                entry.0 += 1;
                entry.1 = idx;
            };
            if attacker {
                if let (Some(id), Some(name)) = (ev.attacker_team, ev.attacker_name.as_deref()) {
                    vote(id, name);
                }
            } else if self.team_size == 1 && !roster.is_empty() {
                if let (Some(id), Some(name)) = (ev.attacker_team, ev.attacker_name.as_deref()) {
                    if !is_weak_name(name)
                        && count_bad_chars(name) == 0
                        && normalize_nick_core(name).len() >= 4
                    {
                        *solo_other_clean.entry(id).or_default() += 1;
                    }
                }
            }
            if victim {
                vote(ev.victim_team, &ev.victim_name);
            } else if self.team_size == 1 && !roster.is_empty() {
                let name = &ev.victim_name;
                if !is_weak_name(name)
                    && count_bad_chars(name) == 0
                    && normalize_nick_core(name).len() >= 4
                {
                    *solo_other_clean.entry(ev.victim_team).or_default() += 1;
                }
            }
        }
        let detected_id = votes
            .into_iter()
            .filter(|((_, id), _)| {
                !(self.team_size == 1 && solo_other_clean.get(id).copied().unwrap_or(0) >= 2)
            })
            .max_by_key(|((strong, id), (count, last))| {
                (*strong, *count, Some(*id) == self.my_team_id, *last)
            })
            .map(|((_, id), _)| id);
        self.my_team_id = detected_id.or_else(|| self.my_team_id.filter(|&id| {
            !roster.is_empty() && !implausible_badge(id, self.team_size)
                && !(self.team_size == 1 && solo_other_clean.get(&id).copied().unwrap_or(0) >= 2)
        }));
        if let Some(mine) = self.my_team_id {
            for r in &mut self.squad_knocks {
                if let Some((a, v)) = r.confirmed_badges {
                    if v == 0 {
                        r.confirmed_badges = Some((a, mine));
                    }
                }
                if let Some((a, v)) = r.badges {
                    if v == 0 {
                        r.badges = Some((a, mine));
                    }
                }
            }
        }
        for ev in &mut self.events {
            let (attacker, victim) = ev.squad_sides(roster, self.my_team_id, self.team_size);
            ev.is_own_team = attacker || victim;
        }
    }

    pub fn ingest_capture(&mut self, rows: &[ParsedRow], badges: &[(usize, u8, u8)], now_ms: u64) -> bool {
        if let Some(candidate) = &mut self.proposed_match {
            return candidate.ingest_capture(rows, badges, now_ms);
        }
        self.last_capture_ms = now_ms;
        let mut claims = FrameClaims::default();
        let journal_changed = self.ingest_rows(rows, now_ms, &mut claims);
        let mut changed = journal_changed;
        self.squad_knocks.retain(|read| {
            if read.recent(now_ms) {
                return true;
            }
            if read.hidden
                && read.event_id.zip(self.feed_from_id).is_some_and(|(id, cut)| id >= cut)
            {
                return true;
            }
            // A late journal confirmation must keep its original observation time,
            // even if the HUD count changed while the name was still unreadable.
            // Keep hidden reads while still inside the active ALIVE window so
            // Reset Log preserves match-wide enemy evidence until normal expiry.
            !read.rejected && self.alive_since_ms.is_some_and(|since| {
                (read.event_id.is_some() && read.last_ms >= since)
                    || (read.confirmed_badges.is_some() && read.first_ms >= since)
            })
        });

        // Use the journal's claims even on frames without a strong icon. Reserve
        // identified rows before matching any of the badge-only observations.
        let parsed = rows.iter().filter(|r| r.action == StatusKind::Knock && !r.badge_only_knock())
            .map(|r| r.row_slot);
        let anonymous = badges.iter().map(|b| b.0)
            .filter(|&s| !rows.iter().any(|r| r.row_slot == s && !r.badge_only_knock()));
        let mut recovered_team = false;
        for slot in parsed.chain(anonymous) {
            // Victory screen recovery may scan the same slot twice.
            if self.squad_knocks.iter().any(|r| r.slot == slot && r.last_ms == now_ms) {
                continue;
            }
            let mut pair = badges.iter().rev().find(|b| b.0 == slot && b.1 != b.2).map(|b| (b.1, b.2));
            let mut event_id = claims.events.iter().find(|c| c.0 == slot).map(|c| c.1);
            let pending_id = claims.pending.iter().find(|c| c.0 == slot).map(|c| c.1);
            // Two identical badge pairs may have coexisted in separate slots.
            // Continue the tracked row before looking for a saved journal entry.
            if event_id.is_none() && pending_id.is_none() {
                if let Some((a, v)) = pair {
                    let tracked = self.squad_knocks.iter()
                        .filter(|r| r.badges == pair && r.can_follow(slot, pair, false, &claims, badges, now_ms))
                        .max_by_key(|r| (r.slot == slot, r.last_ms));
                    let candidate = match tracked {
                        Some(r) => r.event_id,
                        None => self.events.iter().rev().find(|e| {
                            e.action == "knock" && e.attacker_team == Some(a)
                                && (e.victim_team == v || self.victim_team(&e.victim_name, e.victim_team, e.attacker_team) == v)
                                && e.can_match_at(now_ms) && !claims.events.iter().any(|c| c.1 == e.id)
                                && !self.squad_knocks.iter().any(|r| r.event_id == Some(e.id)
                                    && r.slot != slot && badges.contains(&(r.slot, a, v)))
                        }).map(|e| e.id),
                    };
                    if let Some(e) = candidate.and_then(|id| self.events.iter_mut().rev().find(|e| e.id == id)) {
                        event_id = Some(e.id);
                        claims.events.push((slot, e.id));
                        e.last_seen_ms = Some(now_ms);
                        e.restored = false;
                    }
                }
            }
            let pending = pending_id.and_then(|id| self.pending.iter().find(|p| p.id == id));
            let rejected = event_id.is_none() && pending_id.is_some()
                && pending.is_none_or(|p| self.impossible_knock(&p.row, p.first_seen_ms, p.seen_with_death));
            // Correct the target on both sides of promotion. A raw #87
            // must not replace the roster's #37 when the fourth frame arrives.
            let target = event_id.and_then(|id| self.events.iter().rev().find(|e| e.id == id))
                .map(|e| (&e.victim_name, e.victim_team, e.attacker_team))
                .or_else(|| pending.map(|p| (&p.row.victim_name, p.row.victim_team, p.row.attacker_team)))
                .map(|(name, badge, attacker)| {
                    let corrected = self.victim_team(name, badge, attacker);
                    if let Some((a, v)) = pair {
                        if v == badge { pair = Some((a, corrected)); }
                    }
                    corrected
                });
            let reads = &mut self.squad_knocks;
            let owner = reads.iter().position(|r| {
                (event_id.is_some() && r.event_id == event_id)
                    || (pending_id.is_some() && r.pending_id == pending_id)
            });
            let index = owner.or_else(|| {
                let parsed = event_id.is_some() || pending_id.is_some();
                // A weak icon cannot add votes, but a legible badge can still
                // disprove an association with an earlier anonymous row.
                let observed = pair.or_else(|| pending.and_then(|p| {
                    p.row.attacker_team.zip(target)
                }));
                reads.iter().enumerate()
                    .filter(|(_, r)| {
                        (observed.is_some() || target.zip(r.badges).is_none_or(|(v, (_, old))| v == old))
                            && r.can_follow(slot, observed, parsed, &claims, badges, now_ms)
                    })
                    .max_by_key(|(_, r)| (r.badges == observed, r.slot == slot, r.last_ms))
                    .map(|(i, _)| i)
            });
            let read = if let Some(i) = index {
                if reads[i].last_ms == now_ms { continue; }
                &mut reads[i]
            } else {
                if pair.is_none() && event_id.is_none() && pending_id.is_none() { continue; }
                reads.push(KnockRead {
                    slot, event_id, pending_id, badges: None, confirmed_badges: None,
                    first_ms: now_ms, vote_start_ms: now_ms, last_ms: now_ms,
                    hits: 0, hidden: false, rejected: false,
                });
                reads.last_mut().unwrap()
            };
            read.slot = slot;
            read.last_ms = now_ms;
            if let Some(id) = event_id {
                read.event_id = Some(id);
                read.pending_id = None;
                read.rejected = false;
                read.hidden |= self.feed_from_id.is_some_and(|cut| id < cut);
            } else if pending_id.is_some() {
                read.pending_id = pending_id;
                changed |= read.rejected != rejected && !read.hidden && read.confirmed_badges.is_some();
                read.rejected = rejected;
            }
            if let Some(pair) = pair {
                changed |= read.observe_badges(pair, now_ms, self.team_size)
                    && self.alive_since_ms.is_some_and(|since| read.first_ms >= since);
            }
            if let Some(id) = read.event_id {
                let Some(e) = self.events.iter_mut().rev().find(|e| e.id == id) else { continue };
                read.first_ms = e.at_ms;
                let Some(target) = target else { continue };
                if is_cause_only_weapon(e.weapon_name.as_deref()) { continue; }
                if let Some(team) = read.attacker(target, self.team_size, e.attacker_team,
                    &e.attacker_team_votes, e.attacker_name.as_deref().is_some_and(|n| !is_weak_name(n)))
                {
                    if e.attacker_team != Some(team) {
                        e.confirmed_player_attack = false;
                        recovered_team = true;
                        e.attacker_team = Some(team);
                        if let Some((_, hits)) = e.attacker_team_votes.iter_mut().find(|(t, _)| *t == team) {
                            *hits = (*hits).max(3);
                        } else {
                            e.attacker_team_votes.push((team, 3));
                        }
                    }
                    read.confirmed_badges = Some((team, target));
                }
            }
        }
        if recovered_team {
            self.update_own_team();
        }
        if journal_changed || recovered_team {
            self.refresh_finishes();
        }
        changed || recovered_team
    }

    fn visible_in_feed(&self, id: u64) -> bool {
        self.feed_from_id.is_none_or(|cut| id >= cut
            && !self.squad_knocks.iter().any(|r| r.hidden && r.event_id == Some(id)))
    }

    // The journal remains historical. Only its visible, canonical events can
    // prove current activity. A badge-only knock has no player identity yet.
    fn enemy_evidence(
        &self,
        teams: &[TeamCard],
        events: &[MatchEvent],
        slots: &[EventSlots],
    ) -> Option<EnemyEvidence> {
        let squad = teams.iter().find(|t| t.is_mine)?;
        let mine = squad.id;
        let own = squad.players.iter()
            .filter(|p| p.status != "dead" && !p.name.starts_with("Player#")).count();
        let cap = (self.hud_alive? as usize).checked_sub(own)?;
        let Some(since) = self.alive_since_ms else {
            return Some(EnemyEvidence { cap, confirmed_count: None, sightings: None });
        };
        let current = self.alive_count_since_ms.unwrap_or(since);
        let recent_indexed = || {
            events
                .iter()
                .enumerate()
                .rev()
                .take_while(move |(_, e)| e.at_ms >= since)
        };
        let last_any_death = recent_indexed()
            .find(|(_, e)| e.action != "knock" && e.victim_team != mine)
            .map(|(_, e)| e.at_ms);
        let last_credited_death = recent_indexed()
            .find(|(_, e)| e.action != "knock" && !e.is_wipe_credit && e.victim_team != mine)
            .map(|(_, e)| e.at_ms);
        // The player slot is stable even if the display dictionary changes a nickname.
        // Keep only the newest sighting per player, plus one unnamed candidate per team.
        let mut sightings = BTreeMap::new();
        let mut add = |team: u8,
                       event: Option<&MatchEvent>,
                       resolved_slot: Option<usize>,
                       victim: bool,
                       at_ms: u64,
                       on_us: bool,
                       in_feed: bool| {
            if team == mine || implausible_badge(team, self.team_size) || at_ms < since {
                return;
            }
            let card = teams.iter().find(|t| t.id == team);
            if card.is_some_and(|t| t.category == "wiped") {
                return;
            }
            let name = event.and_then(|e| if victim { Some(e.victim_name.as_str()) } else { e.attacker_name.as_deref() });
            let slot = resolved_slot
                .filter(|&i| card.is_some_and(|t| i < t.players.len()))
                .or_else(|| card.zip(name).and_then(|(t, n)| t.players.iter().position(|p| p.name == n)));
            if let Some((t, i)) = card.zip(slot) {
                if t.players[i].status == "dead" {
                    return;
                }
            } else if !on_us {
                return;
            }
            // With several opponents left, an explained drop invalidates only
            // the player who died. An anonymous team cannot survive a death
            // on that same team without another sighting.
            if slot.is_none() && recent_indexed().any(|(_, e)| {
                e.at_ms >= at_ms && e.action != "knock" && e.victim_team == team
            }) {
                return;
            }
            if cap <= 1 {
                let attacked_us = (!victim && event.is_some_and(|e| e.victim_team == mine))
                    || (on_us && slot.is_none());
                let attacker_of_last_death = !victim
                    && event.is_some_and(|e| e.action != "knock" && e.victim_team != mine)
                    && last_any_death.is_some_and(|d| {
                        at_ms == d
                            || (last_credited_death == Some(at_ms)
                                && d.saturating_sub(at_ms) <= 2_000
                                && recent_indexed().any(|(_, w)| {
                                    w.at_ms == d
                                        && w.is_wipe_credit
                                        && (w.attacker_team == Some(team)
                                            || event.is_some_and(|ev| w.victim_team == ev.victim_team))
                                }))
                    });
                // Equal timestamps cannot establish the order of the two icons.
                let stale = if attacked_us {
                    last_any_death.is_some_and(|death| at_ms <= death)
                } else if attacker_of_last_death {
                    false
                } else {
                    at_ms < current
                };
                if stale {
                    return;
                }
            }
            let entry = sightings.entry((team, slot)).or_insert(EnemySighting {
                team,
                slot,
                victim,
                at_ms,
                in_feed,
            });
            if at_ms > entry.at_ms {
                *entry = EnemySighting {
                    team,
                    slot,
                    victim,
                    at_ms,
                    in_feed: entry.in_feed || in_feed,
                };
            } else if in_feed {
                entry.in_feed = true;
            }
        };
        for (ev_idx, e) in recent_indexed().filter(|(_, e)| !e.is_wipe_credit) {
            let knock = e.action == "knock";
            let on_us = knock && e.victim_team == mine;
            let at = e.at_ms;
            let visible = self.visible_in_feed(e.id);
            let ev_slots = slots.get(ev_idx);
            if let Some(team) = e.attacker_team {
                if e.attacker_name.as_deref().is_some_and(|n| !is_weak_name(n)) {
                    let atk_slot = ev_slots
                        .and_then(|s| s.attacker)
                        .filter(|&(t, _)| t == team)
                        .map(|(_, i)| i);
                    add(team, Some(e), atk_slot, false, at, on_us, visible);
                } else if on_us && self.squad_knocks.iter().any(|r| {
                    // The linked journal identity owns the current victim team.
                    // A provisional badge may have changed since the three votes.
                    r.event_id == Some(e.id) && r.confirmed_badges.is_some_and(|(a, _)| a == team)
                }) {
                    add(team, None, None, false, at, true, visible);
                }
            }
            if knock && !is_weak_name(&e.victim_name) {
                let vic_slot = ev_slots
                    .and_then(|s| s.victim)
                    .filter(|&(t, _)| t == e.victim_team)
                    .map(|(_, i)| i);
                add(e.victim_team, Some(e), vic_slot, true, at, false, visible);
            }
        }
        for r in &self.squad_knocks {
            if r.rejected || r.event_id.is_some() {
                continue;
            }
            if let Some((team, victim)) = r.confirmed_badges {
                let target = r.pending_id.and_then(|id| self.pending.iter().find(|p| p.id == id))
                    .map(|p| self.victim_team(&p.row.victim_name, p.row.victim_team, p.row.attacker_team))
                    .unwrap_or(victim);
                if target == mine {
                    add(team, None, None, false, r.first_ms, true, !r.hidden);
                }
            }
        }
        let distinct = |current_only: bool| {
            let mut selected: Vec<EnemySighting> = sightings.values()
                .filter(|s| !current_only || s.at_ms >= current).cloned().collect();
            // Count a team-only read once, even if a member is already known.
            // Its timestamp still matters for Recent. Apply this only after
            // filtering by time so it cannot renew a stale player sighting.
            let mut named = std::collections::BTreeSet::new();
            for s in selected.iter_mut().filter(|s| s.slot.is_some()) {
                named.insert(s.team);
                if let Some(anonymous) = sightings
                    .get(&(s.team, None))
                    .filter(|a| !current_only || a.at_ms >= current)
                {
                    s.at_ms = s.at_ms.max(anonymous.at_ms);
                    s.in_feed |= anonymous.in_feed;
                }
            }
            selected.retain(|s| s.slot.is_some() || !named.contains(&s.team));
            selected
        };
        let mut selected = distinct(false);
        if cap > 1 && selected.len() > cap && current > since {
            selected = distinct(true);
        }
        let confirmed_count = (selected.len() <= cap).then_some(selected.len());
        Some(EnemyEvidence { cap, confirmed_count, sightings: Some(selected) })
    }

    #[cfg(test)]
    pub fn ingest_frame(&mut self, rows: &[ParsedRow], now_ms: u64) -> bool {
        self.ingest_capture(rows, &[], now_ms)
    }

    fn ingest_rows(
        &mut self,
        rows: &[ParsedRow],
        now_ms: u64,
        claims: &mut FrameClaims,
    ) -> bool {
        // Expire stale single-frame ghosts older than 1.8s
        self.player_rechecks.retain(|_, (at, _)| now_ms.saturating_sub(*at) <= ROW_GAP_MS);
        self.pending.retain(|p| now_ms.saturating_sub(p.last_seen_ms) <= ROW_GAP_MS
            || (p.row.action == StatusKind::Knock && self.squad_knocks.iter().any(|r| {
                r.pending_id == Some(p.id) && r.confirmed_badges.is_some() && r.recent(now_ms)
            })));

        if rows.is_empty() {
            return false;
        }
        if self.start_ms.is_none() {
            self.start_ms = Some(now_ms);
        }
        if self.started_at_unix.is_none() {
            self.started_at_unix = Some(now_unix_secs());
        }
        let mut changed = false;
        // A weapon and two badges alone cannot identify a player. Keep these
        // frames in KnockRead until at least one side becomes readable.
        let mut handled: Vec<_> = rows.iter().map(ParsedRow::badge_only_knock).collect();

        // Pass 1: Claim unambiguous strong confirmed-event matches FIRST (bottom-to-top).
        // This guarantees a co-occurring degraded/placeholder row in another slot of the SAME frame
        // can NEVER accidentally merge into a different killfeed entry still visible on screen!
        for (idx, row) in rows.iter().enumerate().rev() {
            if handled[idx] {
                continue;
            }
            if let Some((ev_id, upgraded)) =
                self.try_claim_strong_confirmed(row, now_ms, &claims.events, row.seen_with_death(rows))
            {
                claims.events.push((row.row_slot, ev_id));
                handled[idx] = true;
                if upgraded {
                    changed = true;
                }
            }
        }

        // Pass 2: PUBG pushes newest events at slot 0 (top), so iterate bottom-to-top to keep chronological order
        for (idx, row) in rows.iter().enumerate().rev() {
            if handled[idx] {
                continue;
            }
            if self.ingest_row(row, now_ms, &mut claims.events, &mut claims.pending, row.seen_with_death(rows)) {
                changed = true;
            }
        }
        changed
    }

    fn try_claim_strong_confirmed(
        &mut self,
        row: &ParsedRow,
        now_ms: u64,
        claimed_events: &[(usize, u64)],
        seen_with_death: bool,
    ) -> Option<(u64, bool)> {
        if is_weak_name(&row.victim_name) {
            return None;
        }
        let is_knock = row.action == StatusKind::Knock;
        let start = self.events.len().saturating_sub(40);
        for idx in (start..self.events.len()).rev() {
            let ev_id = self.events[idx].id;
            if claimed_events.iter().any(|&(_, id)| id == ev_id) {
                continue;
            }
            let ev = &mut self.events[idx];
            if (ev.action == "knock") != is_knock || !ev.can_match_at(now_ms) {
                continue;
            }
            if is_knock && !ev.attacker_compatible(row.attacker_team, row.attacker_name.as_deref()) {
                if !ev.incomplete_knock_matches(
                    row.victim_team, &row.victim_name, row.weapon_name.as_deref(), row.attacker_name.as_deref(),
                ) {
                    continue;
                }
            }
            if ev.victim_team == row.victim_team
                && !is_weak_name(&ev.victim_name)
                && names_similar(&ev.victim_name, &row.victim_name)
            {
                ev.observe(now_ms, row, seen_with_death);
                let upgraded = self.upgrade_confirmed_event(idx, row);
                return Some((ev_id, upgraded));
            }
        }
        None
    }

    // Lock the first usable fill of each confirmed badge for this match.
    // Ignore near-black borders and white digits, which carry no team colour.
    fn remember_badge(&mut self, id: u8, rgb: [u8; 3]) -> bool {
        if rgb.iter().all(|&v| v < 24) || rgb.iter().all(|&v| v > 230) {
            return false;
        }
        if let std::collections::btree_map::Entry::Vacant(slot) = self.team_colors.entry(id) {
            slot.insert(rgb);
            return true;
        }
        false
    }

    // Both promotion and later upgrades use this gate. A single competing
    // icon, a clipped zone label, or a different opponent cannot undo a cause.
    fn confirms_player_attack(&mut self, id: u64, row: &ParsedRow, now_ms: u64) -> bool {
        let previous = self.player_rechecks.remove(&id);
        if !row.clean_player_attack() || row.attacker_team.is_some_and(|t| implausible_badge(t, self.team_size)) {
            return false;
        }
        if previous.is_some_and(|(at, old)| at < now_ms && row.confirms_attack(&old, self.team_size)) {
            return true;
        }
        self.player_rechecks.insert(id, (now_ms, row.clone()));
        false
    }

    fn upgrade_confirmed_event(&mut self, idx: usize, row: &ParsedRow) -> bool {
        if !row.independent_read() {
            // The row is still visible, but its cached fields add no new votes.
            return false;
        }
        let ev = &self.events[idx];
        let previous_attacker = ev.attacker_team;
        let cause = is_cause_only_weapon(ev.weapon_name.as_deref());
        let (id, last_seen) = (ev.id, ev.last_seen());
        let verified = self.confirms_player_attack(id, row, last_seen);
        let recovered = cause && verified;
        if recovered {
            let ev = &mut self.events[idx];
            ev.weapon_name.clone_from(&row.weapon_name);
            ev.weapon_icon.clone_from(&row.weapon_icon);
            ev.weapon_score = row.weapon_score;
            ev.weapon_hits = 2;
            ev.attacker_width_px = row.attacker_width_px;
        }
        let ev_already_cause = cause && !recovered;
        let mut upgraded = self.events[idx].victim_team == row.victim_team
            && self.remember_badge(row.victim_team, row.victim_color);
        upgraded |= recovered;
        let team_size = self.team_size;
        let mut victim_team_changed = false;
        {
            let ev = &mut self.events[idx];
            ev.seed_victim_votes(team_size);
            record_team_vote(&mut ev.victim_team_votes, row.victim_team, row, team_size);
            let voted_team = best_voted_team(&ev.victim_team_votes, ev.victim_team, team_size);
            if voted_team != ev.victim_team {
                ev.victim_team = voted_team;
                victim_team_changed = true;
                upgraded = true;
            }
            let consensus_vic = !ev.consensus_locked
                && row.consensus_verified
                && can_consensus_replace(&ev.victim_name, &row.victim_name);
            let clipped_vic = !ev.consensus_locked
                && is_clipped_edge_upgrade(&ev.victim_name, &row.victim_name);
            if should_upgrade_name(&ev.victim_name, &row.victim_name) || consensus_vic || clipped_vic
            {
                if ev.victim_name != row.victim_name {
                    ev.victim_name = row.victim_name.clone();
                    upgraded = true;
                }
            }
            if !ev_already_cause && !row.is_cause_only {
                ev.attacker_team = vote_attacker_team(
                    &mut ev.attacker_team_votes, ev.attacker_team, ev.attacker_name.as_deref(), row, team_size,
                );
                if let Some(new_atk) = &row.attacker_name {
                    let replace_atk = match ev.attacker_name.as_deref() {
                        None => true,
                        Some(old_atk) => {
                            should_upgrade_name(old_atk, new_atk)
                                || (!ev.consensus_locked
                                    && (is_clipped_edge_upgrade(old_atk, new_atk)
                                        || (row.consensus_verified
                                            && can_consensus_replace(old_atk, new_atk))))
                        }
                    };
                    if replace_atk && ev.attacker_name.as_deref() != Some(new_atk.as_str()) {
                        ev.confirmed_player_attack = false;
                        ev.attacker_name = Some(new_atk.clone());
                        upgraded = true;
                    }
                }
            }
            if row.consensus_verified && !ev.consensus_locked {
                ev.consensus_locked = true;
                upgraded = true;
            }
            if row.weapon_name.is_some() && !recovered {
                if ev.weapon_name == row.weapon_name {
                    ev.weapon_score = ev.weapon_score.max(row.weapon_score);
                    ev.weapon_hits = ev.weapon_hits.saturating_add(1);
                } else {
                    let ev_clean = !is_weak_name(&ev.victim_name)
                        && count_bad_chars(&ev.victim_name) == 0
                        && (ev.attacker_team.is_none()
                            || ev.attacker_name.as_deref().is_some_and(|a| !is_weak_name(a)));
                    if can_replace_weapon(
                        ev.weapon_name.as_deref(), ev.attacker_name.as_deref(),
                        ev.weapon_score, ev.weapon_hits, ev_clean, row,
                    ) {
                        ev.confirmed_player_attack = false;
                        ev.weapon_name = row.weapon_name.clone();
                        ev.weapon_icon = row.weapon_icon.clone();
                        ev.weapon_score = row.weapon_score;
                        ev.weapon_hits = 1;
                        ev.is_wipe_credit = false;
                        ev.clear_environment_attacker();
                        upgraded = true;
                    }
                }
            }
            if !ev.headshot && row.headshot && !ev_already_cause && !row.is_cause_only {
                ev.headshot = true;
                upgraded = true;
            }
        }
        let attacker_changed = self.events[idx].attacker_team != previous_attacker;
        let event = &mut self.events[idx];
        if attacker_changed || victim_team_changed {
            event.confirmed_player_attack = false;
        }
        if verified && !event.confirmed_player_attack && event.attacker_team == row.attacker_team
            && event.attacker_name == row.attacker_name && event.weapon_name == row.weapon_name
            && event.victim_team == row.victim_team
        {
            event.confirmed_player_attack = true;
            upgraded = true;
        }
        upgraded |= attacker_changed;
        if self.events[idx].attacker_team == row.attacker_team {
            if let Some((id, rgb)) = row.attacker_team.zip(row.attacker_color) {
                upgraded |= self.remember_badge(id, rgb);
            }
        }
        if victim_team_changed && self.events[idx].victim_team == row.victim_team {
            self.remember_badge(row.victim_team, row.victim_color);
        }
        if upgraded {
            let ev_ref = &self.events[idx];
            let roster = self.own_roster();
            let by_name = ev_ref.roster_sides(&roster, None) != (false, false);
            if ev_ref.action != "knock" && ev_ref.weapon_name.is_some() && self.discard_phantom_knocks(&roster) {
                self.update_own_team();
                return true;
            }
            let solo_own_conflict = self.team_size == 1
                && self
                    .my_team_id
                    .is_some_and(|id| self.events[idx].attacker_team == Some(id) || self.events[idx].victim_team == id);
            if attacker_changed
                || victim_team_changed
                || self.my_team_id.is_none()
                || by_name
                || self.events[idx].is_own_team
                || self.events[idx].attacker_team.is_none()
                || solo_own_conflict
            {
                self.update_own_team();
            } else if self
                .my_team_id
                .is_some_and(|id| self.events[idx].attacker_team == Some(id) || self.events[idx].victim_team == id)
            {
                self.events[idx].is_own_team = true;
            }
        }
        upgraded
    }

    fn ingest_row(
        &mut self,
        row: &ParsedRow,
        now_ms: u64,
        claimed_events: &mut Vec<(usize, u64)>,
        claimed_pending: &mut Vec<(usize, u64)>,
        seen_with_death: bool,
    ) -> bool {
        let is_knock = row.action == StatusKind::Knock;

        // 1. Check already-confirmed recent events (up to 40 back) for duplicates/upgrades.
        // Uses `last_seen_ms` so persistent/paused on-screen rows never re-emit after a fixed timeout,
        // `claimed_events` so distinct co-occurring rows in the same frame NEVER merge,
        // and physical-impossibility windows (same player cannot die twice within 45s).
        let start = self.events.len().saturating_sub(40);
        let mut matched_ev_idx = None;
        for idx in (start..self.events.len()).rev() {
            let ev_id = self.events[idx].id;
            if claimed_events.iter().any(|&(_, id)| id == ev_id) {
                continue;
            }
            let ev = &self.events[idx];
            let since_last_seen = now_ms.saturating_sub(ev.last_seen());
            let since_first = now_ms.saturating_sub(ev.at_ms);
            if !ev.can_match_at(now_ms) {
                continue;
            }
            let ev_is_knock = ev.action == "knock";
            let attacker_ok = ev.attacker_compatible(row.attacker_team, row.attacker_name.as_deref());
            if ev_is_knock != is_knock {
                continue;
            }

            let vic_match = names_similar(&ev.victim_name, &row.victim_name);
            let same_team = ev.victim_team == row.victim_team;
            let weak_victim = is_weak_name(&ev.victim_name) || is_weak_name(&row.victim_name);
            let weapons_compat = ev.weapon_name == row.weapon_name
                || ev.weapon_name.is_none()
                || row.weapon_name.is_none();
            let same_width = ev.victim_width_px > 0
                && row.victim_width_px > 0
                && ev.victim_width_px.abs_diff(row.victim_width_px) <= 6;

            let same_player = same_team && !weak_victim && vic_match;
            let same_atk_team =
                ev.attacker_team.is_some() && ev.attacker_team == row.attacker_team;
            let mut knock_atk_glitch_ok = false;
            if is_knock && !attacker_ok {
                // A still-visible knock can get a different attacker badge, weapon flicker, or a
                // transient attacker OCR glitch on the next frame (e.g. clipped "ecax" vs "COcaX",
                // glued clan fragments "RGJ"/"BKGJ"/"FKGI" vs "[KG] rEyo_-", or noisy "[VJI] Yjjjcq-tp"
                // vs "[VIT] Yjqjclto"). In PUBG a revive takes 10s, so the same victim cannot be
                // freshly knocked twice within 7.5s by a noisy/glitched read from the same team.
                let weapons_or_hs_compat = weapons_compat || (ev.headshot && row.headshot);
                let vic_ok = same_player
                    || (same_team
                        && !weak_victim
                        && names_loosely_related(&ev.victim_name, &row.victim_name));
                if !vic_ok || weak_victim || since_last_seen > 5_000 {
                    continue;
                }
                if ev.attacker_name.is_none() || row.attacker_name.is_none() {
                    if same_team
                        && !row.is_cause_only
                        && same_knock_window(ev.at_ms, ev.last_seen(), now_ms)
                        && same_knock_target(
                            &ev.victim_name,
                            ev.weapon_name.as_deref(),
                            &row.victim_name,
                            row.weapon_name.as_deref(),
                        )
                    {
                        knock_atk_glitch_ok = true;
                    } else {
                        continue;
                    }
                } else {
                    let (old, new) = (
                        ev.attacker_name.as_deref().unwrap(),
                        row.attacker_name.as_deref().unwrap(),
                    );
                    if distinct_clean_trailing_digits(old, new) {
                        continue;
                    }
                    if same_atk_team {
                        let short_caps_glitch = |s: &str| {
                            let c = normalize_nick_core(s);
                            c.len() <= 3 && s.chars().all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit())
                        };
                        let noisy_or_tail = |a: &str, b: &str| {
                            let ca = normalize_nick_core(a);
                            let cb = normalize_nick_core(b);
                            let tail_match = ca.len().min(cb.len()) >= 4
                                && (ca.ends_with(&cb) || cb.ends_with(&ca)
                                    || ca.contains(&cb) || cb.contains(&ca));
                            tail_match
                                || (ev.headshot
                                    && row.headshot
                                    && (count_bad_chars(a) > 0 || count_bad_chars(b) > 0))
                        };
                        let short_prefix_glitch = |a: &str, b: &str| {
                            let ca = normalize_nick_core(a);
                            let cb = normalize_nick_core(b);
                            (ca.len() == 3 && cb.len() >= 6 && cb.starts_with(&ca[..2]))
                                || (cb.len() == 3 && ca.len() >= 6 && ca.starts_with(&cb[..2]))
                        };
                        let related = (!conflicting_clans(old, new)
                            && (names_loosely_related(old, new)
                                || short_caps_glitch(old)
                                || short_caps_glitch(new)
                                || (same_player && short_prefix_glitch(old, new))))
                            || noisy_or_tail(old, new);
                        let same_vic_noisy = same_player
                            && since_first <= 7_500
                            && is_noisy_attacker_glitch(old, new);
                        let same_atk_box = same_player
                            && since_first <= 7_500
                            && normalize_nick_core(&ev.victim_name).len() >= 5
                            && ev.attacker_width_px > 0
                            && row.attacker_width_px > 0
                            && ev.attacker_width_px.abs_diff(row.attacker_width_px) <= 8
                            && (weapons_or_hs_compat || same_width);
                        let strict_geom_ok = (weapons_or_hs_compat && same_width && since_last_seen <= 4_000 && related)
                            || (same_vic_noisy && (same_width || ev.victim_width_px == 0 || row.victim_width_px == 0))
                            || same_atk_box;
                        if !strict_geom_ok {
                            continue;
                        }
                        knock_atk_glitch_ok = true;
                    } else {
                        if !weapons_or_hs_compat
                            || !same_width
                            || since_last_seen > 4_000
                            || ev.attacker_width_px == 0
                            || row.attacker_width_px == 0
                            || ev.attacker_width_px.abs_diff(row.attacker_width_px) > 8
                        {
                            continue;
                        }
                        let same_roster_member = self.own_roster().iter().any(|nick| {
                            matches_roster_badge(old, nick) && matches_roster_badge(new, nick)
                        });
                        if !same_roster_member && !same_named_attacker(Some(old), Some(new)) {
                            continue;
                        }
                        knock_atk_glitch_ok = true;
                    }
                }
            }
            let same_atk_name = same_named_attacker(ev.attacker_name.as_deref(), row.attacker_name.as_deref());
            let vic_core_len = normalize_nick_core(&row.victim_name).len();
            let same_vic_clan = extract_clan_tag(&ev.victim_name)
                .zip(extract_clan_tag(&row.victim_name))
                .is_some_and(|(a, b)| a == b);
            let min_cross_len = if same_vic_clan { 4 } else { 5 };
            let strong_name_match = !weak_victim
                && vic_match
                && ((attacker_ok
                    && (same_team
                        || weapons_compat
                        || (!is_knock && same_atk_team)
                        || (ev.headshot && row.headshot))
                    && (vic_core_len >= 6 || (same_vic_clan && vic_core_len >= 4))
                    && since_last_seen <= 9_000)
                    || (vic_core_len >= min_cross_len
                        && since_last_seen <= 8_000
                        && (same_atk_name
                            || (attacker_ok
                                && (weapons_compat || (!is_knock && same_atk_team))
                                && (same_width || same_atk_team || same_vic_clan)))));
            let has_placeholder_or_tag = ev.victim_name.starts_with("Player#")
                || row.victim_name.starts_with("Player#")
                || is_clan_tag_only(&ev.victim_name)
                || is_clan_tag_only(&row.victim_name);
            let weak_victim_merge = same_team
                && weak_victim
                && since_last_seen <= 8_000
                && since_first <= 12_000
                && (attacker_ok || (!is_knock && same_atk_team && same_width && weapons_compat && since_last_seen <= 4_000))
                && (has_placeholder_or_tag
                    || same_width
                    || names_loosely_related(&ev.victim_name, &row.victim_name))
                && (weapons_compat || same_width || same_atk_team);
            let geometry_ocr_merge = same_team
                && same_width
                && since_last_seen <= 6_000
                && since_first <= 10_000
                && (attacker_ok || knock_atk_glitch_ok)
                && (weapons_compat
                    || (ev.headshot && row.headshot)
                    || (is_knock && same_atk_team && since_last_seen <= 2_500))
                && names_loosely_related(&ev.victim_name, &row.victim_name);
            let solo_death_guard = !is_knock && self.team_size == 1 && same_team;

            if same_player
                || strong_name_match
                || weak_victim_merge
                || geometry_ocr_merge
                || solo_death_guard
            {
                matched_ev_idx = Some(idx);
                break;
            }
        }

        if let Some(idx) = matched_ev_idx {
            let ev_id = self.events[idx].id;
            claimed_events.push((row.row_slot, ev_id));
            self.events[idx].observe(now_ms, row, seen_with_death);
            return self.upgrade_confirmed_event(idx, row);
        }

        // 2. Multi-frame stability gate: 2 frames for clean rows, 4 frames for degraded/placeholder rows
        // so transient fade-in / missing-weapon / missing-attacker frames upgrade in pending first!
        let mut matched_idx = None;
        let mut switched_to_cause = false;
        for (i, p) in self.pending.iter_mut().enumerate() {
            if claimed_pending.iter().any(|&(_, id)| id == p.id) {
                continue;
            }
            let p_is_knock = p.row.action == StatusKind::Knock;
            if p_is_knock != is_knock {
                continue;
            }
            let same_team = p.row.victim_team == row.victim_team;
            let vic_sim = names_similar(&p.row.victim_name, &row.victim_name);
            let weak_victim = is_weak_name(&p.row.victim_name) || is_weak_name(&row.victim_name);
            let atk_teams_compat = p.row.attacker_team == row.attacker_team
                || p.row.attacker_team.is_none()
                || row.attacker_team.is_none();
            let atk_names_compat = attacker_names_compatible(
                p.row.attacker_name.as_deref(),
                row.attacker_name.as_deref(),
            );
            let weapons_compat = p.row.weapon_name == row.weapon_name
                || p.row.weapon_name.is_none()
                || row.weapon_name.is_none();
            let same_width = p.row.victim_width_px > 0
                && row.victim_width_px > 0
                && p.row.victim_width_px.abs_diff(row.victim_width_px) <= 6;
            let same_team_atk_glitch = p.row.attacker_team.is_some()
                && p.row.attacker_team == row.attacker_team
                && !p.row.attacker_name.as_deref().zip(row.attacker_name.as_deref())
                    .is_some_and(|(a, b)| distinct_clean_trailing_digits(a, b))
                && same_team
                && vic_sim
                && !weak_victim
                && (same_width || p.row.victim_width_px == 0 || row.victim_width_px == 0)
                && ((p.row.attacker_width_px > 0
                    && row.attacker_width_px > 0
                    && p.row.attacker_width_px.abs_diff(row.attacker_width_px) <= 8
                    && (weapons_compat || (p.row.headshot && row.headshot) || same_width))
                    || p.row
                        .attacker_name
                        .as_deref()
                        .zip(row.attacker_name.as_deref())
                        .is_some_and(|(a, b)| {
                            (!conflicting_clans(a, b) && names_loosely_related(a, b))
                                || is_noisy_attacker_glitch(a, b)
                        }));
            let p_same_atk_name = same_named_attacker(p.row.attacker_name.as_deref(), row.attacker_name.as_deref());
            let recovered_attacker = is_knock
                && same_team
                && !weak_victim
                && (p.row.attacker_name.is_none() || row.attacker_name.is_none())
                && !p.row.is_cause_only
                && !row.is_cause_only
                && same_knock_target(
                    &p.row.victim_name,
                    p.row.weapon_name.as_deref(),
                    &row.victim_name,
                    row.weapon_name.as_deref(),
                );
            if is_knock && !((atk_teams_compat && atk_names_compat) || same_team_atk_glitch
                || recovered_attacker
                || (p_same_atk_name && same_team && vic_sim && !weak_victim && weapons_compat)) {
                continue;
            }

            let has_placeholder_or_tag = p.row.victim_name.starts_with("Player#")
                || row.victim_name.starts_with("Player#")
                || is_clan_tag_only(&p.row.victim_name)
                || is_clan_tag_only(&row.victim_name);
            let weak_compat = same_team
                && weak_victim
                && (has_placeholder_or_tag
                    || same_width
                    || names_loosely_related(&p.row.victim_name, &row.victim_name))
                && ((atk_teams_compat && atk_names_compat && weapons_compat)
                    || (same_width && atk_teams_compat && atk_names_compat)
                    || (p.row.attacker_team.is_some()
                        && p.row.attacker_team == row.attacker_team
                        && atk_names_compat));
            let geom_compat = same_team
                && same_width
                && atk_teams_compat
                && atk_names_compat
                && (weapons_compat || (p.row.headshot && row.headshot))
                && names_loosely_related(&p.row.victim_name, &row.victim_name);

            let p_same_vic_clan = extract_clan_tag(&p.row.victim_name)
                .zip(extract_clan_tag(&row.victim_name))
                .is_some_and(|(a, b)| a == b);
            let p_min_len = if p_same_vic_clan { 4 } else { 5 };
            // A clipped headshot with neither weapon nor attacker name can
            // misread the number. Only the complete reading of that same row
            // can correct it, before the victim reaches the journal.
            let recovered_number = is_knock && same_team && same_width
                && p.row.row_slot == row.row_slot && p.row.headshot && row.headshot
                && p.row.attacker_team == row.attacker_team && row.attacker_team.is_some()
                && p.row.attacker_name.is_none() && p.row.weapon_name.is_none()
                && row.attacker_name.is_some() && row.weapon_name.is_some()
                && distinct_clean_trailing_digits(&p.row.victim_name, &row.victim_name);
            if recovered_number
                || (same_team && ((!weak_victim && vic_sim) || weak_compat || geom_compat))
                || (!weak_victim
                    && vic_sim
                    && ((atk_teams_compat
                        && atk_names_compat
                        && weapons_compat
                        && normalize_nick_core(&row.victim_name).len() >= p_min_len
                        && (same_width || p_same_vic_clan || normalize_nick_core(&row.victim_name).len() >= 6))
                        || (p_same_atk_name && normalize_nick_core(&row.victim_name).len() >= p_min_len)))
            {
                if !row.independent_read() || p.last_seen_ms == now_ms {
                    p.last_attack = None;
                    claimed_pending.push((row.row_slot, p.id));
                    return false;
                }
                // A single player read followed by a zone cannot prove a kill.
                // Start a fresh cause vote and drop unconfirmed player fields, while remembering
                // the prior clean player read in `last_attack` for 1 frame so a stray Zone glitch
                // between two matching PvP reads (`PvP -> Zone -> PvP`) cannot steal the kill.
                if row.is_cause_only && !p.row.is_cause_only {
                    switched_to_cause = true;
                    p.hits = 0;
                    p.row = row.clone();
                    p.weapon_hits = 0;
                    p.attacker_votes.clear();
                    p.attacker_team_votes.clear();
                } else if p.row.is_cause_only
                    && !row.is_cause_only
                    && p.last_attack
                        .as_ref()
                        .is_some_and(|old| row.confirms_attack(old, self.team_size))
                {
                    p.row = row.clone();
                    p.weapon_hits = 1;
                    p.attacker_votes.clear();
                    p.attacker_team_votes.clear();
                    if let Some(ref atk) = row.attacker_name {
                        if !atk.is_empty() && !atk.starts_with("Player#") {
                            record_vote(&mut p.attacker_votes, atk);
                        }
                    }
                    if let Some(team) = row.attacker_team {
                        p.attacker_team_votes.push((team, 1));
                    }
                }
                p.hits += 1;
                p.seen_with_death |= seen_with_death;
                if !row.clean_player_attack() && !switched_to_cause {
                    p.last_attack = None;
                }
                p.last_seen_ms = now_ms;
                claimed_pending.push((row.row_slot, p.id));
                if recovered_number {
                    p.victim_votes.clear();
                    p.row.victim_name.clone_from(&row.victim_name);
                }
                if !row.victim_name.is_empty() && !row.victim_name.starts_with("Player#") {
                    record_vote(&mut p.victim_votes, &row.victim_name);
                }
                record_team_vote(&mut p.victim_team_votes, row.victim_team, row, self.team_size);
                let voted_team = best_voted_team(&p.victim_team_votes, p.row.victim_team, self.team_size);
                if voted_team != p.row.victim_team {
                    p.row.victim_team = voted_team;
                    if voted_team == row.victim_team {
                        p.row.victim_color = row.victim_color;
                    }
                }
                if let Some(ref atk) = row.attacker_name {
                    if !atk.is_empty() && !atk.starts_with("Player#") {
                        record_vote(&mut p.attacker_votes, atk);
                    }
                }
                // Merge best fields across frames
                if should_upgrade_name(&p.row.victim_name, &row.victim_name)
                    || is_clipped_edge_upgrade(&p.row.victim_name, &row.victim_name)
                    || (row.consensus_verified
                        && can_consensus_replace(&p.row.victim_name, &row.victim_name))
                {
                    p.row.victim_name = row.victim_name.clone();
                }
                if !p.row.is_cause_only && !row.is_cause_only {
                    p.row.attacker_team = vote_attacker_team(
                        &mut p.attacker_team_votes, p.row.attacker_team, p.row.attacker_name.as_deref(), row, self.team_size,
                    );
                    if p.row.attacker_team == row.attacker_team && row.attacker_color.is_some() {
                        p.row.attacker_color = row.attacker_color;
                    }
                    if let Some(new_atk) = &row.attacker_name {
                        let replace_atk = match p.row.attacker_name.as_deref() {
                            None => true,
                            Some(old_atk) => {
                                should_upgrade_name(old_atk, new_atk)
                                    || is_clipped_edge_upgrade(old_atk, new_atk)
                                    || (row.consensus_verified && can_consensus_replace(old_atk, new_atk))
                            }
                        };
                        if replace_atk {
                            p.row.attacker_name = Some(new_atk.clone());
                        }
                    }
                }
                if row.weapon_name.is_some() {
                    if p.row.weapon_name == row.weapon_name {
                        p.row.weapon_score = p.row.weapon_score.max(row.weapon_score);
                        p.weapon_hits = p.weapon_hits.saturating_add(1);
                    } else {
                        if can_replace_weapon(
                            p.row.weapon_name.as_deref(), p.row.attacker_name.as_deref(),
                            p.row.weapon_score, p.weapon_hits, !is_degraded_row(&p.row), row,
                        ) {
                            p.row.weapon_name = row.weapon_name.clone();
                            p.row.weapon_icon = row.weapon_icon.clone();
                            p.row.weapon_score = row.weapon_score;
                            p.row.is_cause_only = row.is_cause_only;
                            p.weapon_hits = 1;
                        }
                    }
                }
                if p.row.is_cause_only {
                    p.row.attacker_team = None;
                    p.row.attacker_name = None;
                    p.row.attacker_color = None;
                    p.row.attacker_width_px = 0;
                    p.row.headshot = false;
                    p.attacker_votes.clear();
                    p.attacker_team_votes.clear();
                } else if !row.is_cause_only {
                    if p.row.attacker_width_px == 0 && row.attacker_width_px > 0 {
                        p.row.attacker_width_px = row.attacker_width_px;
                    }
                    p.row.headshot |= row.headshot;
                }
                if p.row.victim_width_px == 0 && row.victim_width_px > 0 {
                    p.row.victim_width_px = row.victim_width_px;
                }
                p.row.consensus_verified |= row.consensus_verified;
                matched_idx = Some(i);
                break;
            }
        }

        let ready = if let Some(idx) = matched_idx {
            let required_hits = self.pending[idx].row.required_hits();
            if self.pending[idx].hits >= required_hits {
                Some(self.pending.remove(idx))
            } else {
                if row.clean_player_attack() {
                    self.pending[idx].last_attack = Some(row.clone());
                } else if !switched_to_cause {
                    self.pending[idx].last_attack = None;
                }
                None
            }
        } else {
            if !row.independent_read() {
                return false;
            }
            let pid = self.next_pending_id;
            self.next_pending_id += 1;
            claimed_pending.push((row.row_slot, pid));
            let mut victim_votes = Vec::with_capacity(4);
            if !row.victim_name.is_empty() && !row.victim_name.starts_with("Player#") {
                victim_votes.push((row.victim_name.clone(), 1));
            }
            let mut attacker_votes = Vec::with_capacity(4);
            if let Some(ref atk) = row.attacker_name {
                if !atk.is_empty() && !atk.starts_with("Player#") {
                    attacker_votes.push((atk.clone(), 1));
                }
            }
            let mut victim_team_votes = Vec::with_capacity(2);
            record_team_vote(&mut victim_team_votes, row.victim_team, row, self.team_size);
            let mut attacker_team_votes = Vec::new();
            if let Some(team) = row.attacker_team {
                attacker_team_votes.push((team, 1));
            }
            self.pending.push(PendingEvent {
                id: pid,
                first_seen_ms: now_ms,
                last_seen_ms: now_ms,
                hits: 1,
                weapon_hits: if row.weapon_name.is_some() { 1 } else { 0 },
                seen_with_death,
                last_attack: row.clean_player_attack().then(|| row.clone()),
                attacker_votes,
                victim_votes,
                victim_team_votes,
                attacker_team_votes,
                row: row.clone(),
            });
            None
        };

        let Some(mut confirmed) = ready else {
            return false;
        };

        let mut r = confirmed.row;
        if r.victim_team == row.victim_team {
            self.remember_badge(row.victim_team, row.victim_color);
        }
        if r.attacker_team == row.attacker_team {
            if let Some((id, rgb)) = row.attacker_team.zip(row.attacker_color) {
                self.remember_badge(id, rgb);
            }
        }
        if !r.consensus_verified {
            if let Some(best_vic) = resolve_name_consensus(&confirmed.victim_votes) {
                if can_consensus_replace(&r.victim_name, &best_vic) {
                    r.victim_name = best_vic;
                }
            }
            if let Some(best_atk) = resolve_name_consensus(&confirmed.attacker_votes) {
                let take = r
                    .attacker_name
                    .as_deref()
                    .map(|cur| can_consensus_replace(cur, &best_atk))
                    .unwrap_or(true);
                if take {
                    r.attacker_name = Some(best_atk);
                }
            }
        }
        let is_knock = r.action == StatusKind::Knock;
        // A high-confidence badge pair can precede both readable names.
        // Bind it once to the journal ID. Re-reading the name must not
        // restart the observation window or lose the already verified team.
        let mut ev_ms = confirmed.first_seen_ms;
        if is_knock && !r.is_cause_only {
            if let Some(read) = self.squad_knocks.iter().find(|r| r.pending_id == Some(confirmed.id)) {
                if read.confirmed_badges.is_some() {
                    let target = self.victim_team(&r.victim_name, r.victim_team, r.attacker_team);
                    if let Some(team) = read.attacker(target, self.team_size, r.attacker_team,
                        &confirmed.attacker_team_votes, r.attacker_name.as_deref().is_some_and(|n| !is_weak_name(n))) {
                        ev_ms = ev_ms.min(read.first_ms);
                        if r.attacker_team != Some(team) {
                            r.attacker_team = Some(team);
                            if let Some((_, hits)) = confirmed
                                .attacker_team_votes
                                .iter_mut()
                                .find(|(t, _)| *t == team)
                            {
                                *hits = (*hits).max(3);
                            } else {
                                confirmed.attacker_team_votes.push((team, 3));
                            }
                        }
                    }
                }
            }
        }
        let is_wipe_credit = !is_knock && r.weapon_name.is_none();

        if is_knock && self.impossible_knock(&r, ev_ms, confirmed.seen_with_death) {
            return false;
        }
        if self.start_ms.is_some_and(|start| ev_ms < start) {
            self.start_ms = Some(ev_ms);
            if !self.use_absolute_ts {
                for event in &mut self.events {
                    let elapsed = event.at_ms.saturating_sub(ev_ms) / 1000;
                    event.ts_label = format!("{:02}:{:02}", elapsed / 60, elapsed % 60);
                }
            }
        }

        let action_str = if is_knock {
            "knock".to_string()
        } else if is_wipe_credit {
            "finish".to_string()
        } else {
            "kill".to_string()
        };

        let rel_sec = if self.use_absolute_ts {
            ev_ms / 1000
        } else {
            ev_ms.saturating_sub(self.start_ms.unwrap_or(ev_ms)) / 1000
        };
        let ts_label = format!("{:02}:{:02}", rel_sec / 60, rel_sec % 60);

        let ev_id = self.next_id;
        let confirmed_player_attack = confirmed.last_attack.as_ref()
            .is_some_and(|old| row.confirms_attack(old, self.team_size))
            && r.attacker_team == row.attacker_team && r.attacker_name == row.attacker_name
            && r.weapon_name == row.weapon_name && r.victim_team == row.victim_team;
        if !confirmed_player_attack && row.clean_player_attack() {
            self.confirms_player_attack(ev_id, row, now_ms);
        }
        let ev_width = r.victim_width_px;
        let mut ev = MatchEvent {
            id: ev_id,
            ts_label,
            at_ms: ev_ms,
            last_seen_ms: Some(now_ms),
            attacker_width_px: r.attacker_width_px,
            victim_width_px: ev_width,
            consensus_locked: r.consensus_verified,
            restored: false,
            weapon_score: r.weapon_score,
            weapon_hits: confirmed.weapon_hits,
            confirmed_player_attack,
            seen_with_death: confirmed.seen_with_death,
            victim_team_votes: confirmed.victim_team_votes,
            attacker_team_votes: confirmed.attacker_team_votes,
            attacker_team: r.attacker_team,
            attacker_name: r.attacker_name,
            victim_team: r.victim_team,
            victim_name: r.victim_name,
            action: action_str,
            headshot: r.headshot,
            weapon_name: r.weapon_name,
            weapon_icon: r.weapon_icon,
            is_own_team: false,
            is_wipe_credit,
        };
        let roster = self.own_roster();
        let (atk_is_own, vic_is_own) = ev.squad_sides(&roster, self.my_team_id, self.team_size);
        ev.is_own_team = atk_is_own || vic_is_own;
        self.next_id += 1;
        claimed_events.push((row.row_slot, ev_id));

        // Drop stale earlier-frame OCR flickers of this exact event still sitting in `pending`
        // (preserving any pending row that was ACTUALLY seen in the current frame alongside it!).
        let ev_vic_team = ev.victim_team;
        let ev_vic_name = ev.victim_name.clone();
        let ev_atk_team = ev.attacker_team;
        let ev_atk_name = ev.attacker_name.clone();
        let ev_weap = ev.weapon_name.clone();
        let ev_hs = ev.headshot;
        let knock_reads = &mut self.squad_knocks;
        self.pending.retain(|p| {
            if p.last_seen_ms == now_ms {
                return true;
            }
            // When a clean death confirms, purge any stale pending weaponless knock of the same victim
            // (typical kill-'X' misread as 'xName' + weaponless Knock right before the kill confirmed).
            if !is_knock
                && p.row.action == StatusKind::Knock
                && p.row.weapon_name.is_none()
                && !p.row.is_cause_only
                && p.first_seen_ms.abs_diff(ev.at_ms) <= 1_000
                && !ev.separate_knock(p.row.attacker_team, p.row.attacker_name.as_deref(),
                    p.seen_with_death)
                && ev.matches_knock_victim(&p.row.victim_name, p.row.victim_team, self.team_size, &roster)
            {
                // This was a kill misread as a knock. Do not retain its
                // three-frame badge confirmation as an independent sighting.
                for read in knock_reads.iter_mut().filter(|r| r.pending_id == Some(p.id)) {
                    read.rejected = true;
                }
                return false;
            }
            if (p.row.action == StatusKind::Knock) != is_knock || p.row.victim_team != ev_vic_team {
                return true;
            }
            let vic_sim = names_similar(&p.row.victim_name, &ev_vic_name);
            let weak = is_weak_name(&p.row.victim_name) || is_weak_name(&ev_vic_name);
            let atk_ok = (p.row.attacker_team == ev_atk_team
                || p.row.attacker_team.is_none()
                || ev_atk_team.is_none())
                && attacker_names_compatible(
                    p.row.attacker_name.as_deref(),
                    ev_atk_name.as_deref(),
                );
            let weap_ok = p.row.weapon_name == ev_weap
                || p.row.weapon_name.is_none()
                || ev_weap.is_none()
                || (p.row.headshot && ev_hs);
            let same_w = p.row.victim_width_px > 0
                && ev_width > 0
                && p.row.victim_width_px.abs_diff(ev_width) <= 6;
            let same_team_atk_glitch = ev_atk_team.is_some()
                && p.row.attacker_team == ev_atk_team
                && vic_sim
                && !weak
                && (same_w || p.row.victim_width_px == 0 || ev_width == 0)
                && p.row
                    .attacker_name
                    .as_deref()
                    .zip(ev_atk_name.as_deref())
                    .is_some_and(|(a, b)| {
                        (!conflicting_clans(a, b) && names_loosely_related(a, b))
                            || is_noisy_attacker_glitch(a, b)
                    });
            if is_knock && !(atk_ok || same_team_atk_glitch) {
                return true;
            }
            let same_ghost = (!weak && vic_sim)
                || (weak && atk_ok)
                || (same_w && atk_ok && weap_ok && names_loosely_related(&p.row.victim_name, &ev_vic_name));
            if same_ghost {
                for read in knock_reads.iter_mut().filter(|r| r.pending_id == Some(p.id)) {
                    read.rejected = true;
                }
            }
            !same_ghost
        });

        // Cleanup runs on the ordered history, including late weapon upgrades.
        let insert_idx = self
            .events
            .iter()
            .rposition(|existing| existing.at_ms <= ev.at_ms)
            .map(|i| i + 1)
            .unwrap_or(0);
        self.events.insert(insert_idx, ev);
        if self.match_status == "new" {
            self.match_status = "active".to_string();
        }
        let solo_own_conflict_check = self.team_size == 1
            && self
                .my_team_id
                .is_some_and(|id| ev_atk_team == Some(id) || ev_vic_team == id);
        let removed = !is_knock && ev_weap.is_some() && self.discard_phantom_knocks(&roster);
        if removed || atk_is_own || vic_is_own || solo_own_conflict_check {
            self.update_own_team();
        }
        true
    }

    fn discard_phantom_knocks(&mut self, roster: &[String]) -> bool {
        let mut removed = Vec::new();
        for knock in self.events.iter().filter(|e| e.action == "knock" && e.weapon_name.is_none()) {
            let start = self.events.partition_point(|e| e.at_ms < knock.at_ms.saturating_sub(1_000));
            if self.events[start..].iter()
                .take_while(|e| e.at_ms <= knock.at_ms.saturating_add(1_000))
                .any(|e| knock.phantom_of(e, self.team_size, roster))
            {
                removed.push(knock.id);
            }
        }
        if removed.is_empty() {
            return false;
        }
        self.events.retain(|e| !removed.contains(&e.id));
        self.squad_knocks.retain(|r| r.event_id.is_none_or(|id| !removed.contains(&id)));
        true
    }

    // Both the pending badge confirmation and the journal must reject a knock
    // on a recently dead player. A weaponless misread may precede the real kill.
    fn impossible_knock(&self, r: &ParsedRow, at: u64, seen_with_death: bool) -> bool {
        if is_weak_name(&r.victim_name) {
            return false;
        }
        let roster = self.own_roster();
        let weaponless = r.weapon_name.is_none() && !r.is_cause_only;
        self.events.iter().rev().take(40).any(|e| {
            e.action != "knock"
                && ((at > e.at_ms && at - e.at_ms < 45_000)
                    || (weaponless && at.abs_diff(e.at_ms) <= 1_000
                        && !e.separate_knock(r.attacker_team, r.attacker_name.as_deref(), seen_with_death)))
                && e.matches_knock_victim(&r.victim_name, r.victim_team, self.team_size, &roster)
        })
    }

    // Reclassify from the same chronological slot replay used for cards.
    // Replaying once handles late OCR, roster corrections and restored history.
    fn refresh_finishes(&mut self) {
        if !self.events.iter().any(|e| e.action != "knock") {
            return;
        }
        let observations = self.events_for_cards();
        let (_, slots) = self.resolve_teams_core(observations.iter(), None, false);
        for (event, slot) in self.events.iter_mut().zip(slots) {
            slot.apply_action(event);
        }
    }

    /// Returns true if any player currently has an unexpired live knock timer.
    pub fn has_active_knocks(&self, now_ms: u64) -> bool {
        if self.knock_timeout_secs == 0 {
            return false;
        }
        let has_recent = self.events.iter().any(|e| {
            e.action == "knock"
                && now_ms.saturating_sub(e.at_ms) / 1000 < self.knock_timeout_secs
        });
        has_recent && self.build_teams(now_ms).iter().any(|t| t.knocked_count > 0)
    }

    /// Rebuilds canonical team cards from chronological match events (guarantees zero state drift).
    pub fn build_teams(&self, now_ms: u64) -> Vec<TeamCard> {
        self.resolve_teams_core(self.events_for_cards().iter(), Some(now_ms), false).0
    }

    /// Rebuilds canonical team cards AND returns a copy of `self.events` with each player's OCR
    /// variants unified to their team slot's consensus canonical name.
    pub fn build_teams_and_canonical_events(
        &self,
        upgrade_placeholders: bool,
    ) -> (Vec<TeamCard>, Vec<MatchEvent>) {
        self.canonical_cards(self.events_for_cards(), upgrade_placeholders, None)
    }

    fn events_for_cards(&self) -> Vec<MatchEvent> {
        let mut observations = self.events.clone();
        let roster = self.own_roster();
        if !roster.is_empty() {
            let team = self.my_team_id.unwrap_or(0);
            // Collect exact plausible non-own-team sightings first so an implausible-badge
            // misread of a similarly named rival (e.g. `#87 SilverFalconY` when `#17 SilverFalconY`
            // was observed) is never collapsed onto our own squadmate (`#37 SilverFalconX`).
            let mut rival_plausible: Vec<(usize, u8, String)> = Vec::new();
            if let Some(my_id) = self.my_team_id {
                for (i, e) in observations.iter().enumerate() {
                    if e.victim_team != my_id
                        && !implausible_badge(e.victim_team, self.team_size)
                        && !is_weak_name(&e.victim_name)
                    {
                        rival_plausible.push((i, e.victim_team, e.victim_name.clone()));
                    }
                    if let (Some(at), Some(an)) = (e.attacker_team, e.attacker_name.as_deref()) {
                        if at != my_id
                            && !implausible_badge(at, self.team_size)
                            && !is_weak_name(an)
                        {
                            rival_plausible.push((i, at, an.to_string()));
                        }
                    }
                }
            }
            let is_exact_rival = |row: usize, name: &str| -> bool {
                let bare = strip_clan_prefix(name);
                !bare.is_empty()
                    && rival_plausible.iter().any(|(src, _, known)| {
                        *src != row && strip_clan_prefix(known).eq_ignore_ascii_case(bare)
                    })
            };

            // The whole roster votes for one badge. Correct individual observations
            // even before each teammate has been seen twice under that badge.
            // Process both sides per event in one pass so a misread-badge self-kill/teamkill
            // is never split into a cross-team kill.
            for (i, e) in observations.iter_mut().enumerate() {
                let atk_badge = e.attacker_team.unwrap_or(0);
                let atk_outlier = e.attacker_team.is_some_and(|t| implausible_badge(t, self.team_size));
                let vic_outlier = implausible_badge(e.victim_team, self.team_size);
                let atk_exact = e
                    .attacker_name
                    .as_deref()
                    .and_then(|name| exact_roster_match(&roster, name));
                let vic_exact = exact_roster_match(&roster, &e.victim_name);

                let mut atk_nick = e.attacker_name.as_deref().and_then(|name| {
                    if atk_outlier && atk_exact.is_none() && is_exact_rival(i, name) {
                        None
                    } else {
                        self.roster_match(&roster, name, atk_badge)
                    }
                });
                let mut vic_nick = if vic_outlier
                    && vic_exact.is_none()
                    && is_exact_rival(i, &e.victim_name)
                {
                    None
                } else {
                    self.roster_match(&roster, &e.victim_name, e.victim_team)
                };
                let same_orig_team = e.attacker_team == Some(e.victim_team);
                let both_plausible_same_member = e
                    .attacker_team
                    .is_some_and(|a| !implausible_badge(a, self.team_size))
                    && !implausible_badge(e.victim_team, self.team_size)
                    && atk_nick == vic_nick;
                // Opposing plausible badges matching the same roster member are independent rival evidence.
                if atk_nick.is_some()
                    && vic_nick.is_some()
                    && !same_orig_team
                    && both_plausible_same_member
                {
                    continue;
                }
                // If both sides matched the SAME roster member across different badges and their
                // raw bare names differ (e.g. rival `#87 SilverFalconY` vs our `#37 SilverFalconX`),
                // do not turn a cross-team kill into a self-kill: keep the exact/plausible own side
                // and let the implausible fuzzy side resolve against plausible rivals below.
                if !same_orig_team
                    && atk_nick.is_some()
                    && atk_nick == vic_nick
                    && e.attacker_name.as_deref().is_some_and(|an| {
                        !strip_clan_prefix(an).eq_ignore_ascii_case(strip_clan_prefix(&e.victim_name))
                    })
                {
                    let vic_stronger = (vic_exact.is_some() && atk_exact.is_none())
                        || (!vic_outlier && atk_outlier);
                    let atk_stronger = (atk_exact.is_some() && vic_exact.is_none())
                        || (!atk_outlier && vic_outlier);
                    if vic_stronger && !atk_stronger {
                        atk_nick = None;
                    } else if atk_stronger && !vic_stronger {
                        vic_nick = None;
                    } else {
                        continue;
                    }
                }
                if (same_orig_team || (atk_nick.is_some() && vic_nick.is_some()))
                    && (atk_nick.is_some() || vic_nick.is_some())
                {
                    if e.victim_team != team || e.attacker_team != Some(team) {
                        e.attacker_team = Some(team);
                        e.victim_team = team;
                        e.is_own_team = true;
                    }
                    if let Some(nick) = atk_nick {
                        e.attacker_name = Some(nick.clone());
                    }
                    if let Some(nick) = vic_nick {
                        e.victim_name = nick.clone();
                    }
                    continue;
                }
                if let Some(nick) = atk_nick {
                    if e.attacker_team != Some(team) && e.victim_team != team {
                        e.attacker_team = Some(team);
                        e.attacker_name = Some(nick.clone());
                        e.is_own_team = true;
                    }
                }
                if let Some(nick) = vic_nick {
                    if e.victim_team != team && e.attacker_team != Some(team) {
                        e.victim_team = team;
                        e.victim_name = nick.clone();
                        e.is_own_team = true;
                    }
                }
            }
        }
        // In Duo/Squad modes, snap impossible badge misreads (>60 in Duo, >35 in Squad)
        // back to a player's already-observed plausible team.
        let team_size = self.team_size;
        if team_size > 1
            && observations.iter().any(|e| {
                implausible_badge(e.victim_team, team_size)
                    || e.attacker_team
                        .is_some_and(|t| implausible_badge(t, team_size))
            })
        {
            let mut plausible_players = Vec::new();
            let mut push_plausible = |source: usize, tid: u8, name: &str| {
                if !implausible_badge(tid, team_size)
                    && !is_weak_name(name)
                    && normalize_nick_core(name).len() >= 5
                {
                    plausible_players.push((source, tid, name.to_string()));
                }
            };
            for (i, e) in observations.iter().enumerate() {
                push_plausible(i, e.victim_team, &e.victim_name);
                if let (Some(at), Some(an)) = (e.attacker_team, e.attacker_name.as_deref()) {
                    push_plausible(i, at, an);
                }
            }
            let lookup_plausible = |row: usize, name: &str, opponent: Option<u8>| -> Option<u8> {
                if is_weak_name(name) || normalize_nick_core(name).len() < 5 {
                    return None;
                }
                let mut found: Option<u8> = None;
                for (source, tid, known) in &plausible_players {
                    // The other side of this row cannot corroborate a badge. A fuzzy
                    // match to a rival seen elsewhere must not turn a kill into team damage.
                    if *source == row || (Some(*tid) == opponent
                        && !strip_clan_prefix(known).eq_ignore_ascii_case(strip_clan_prefix(name)))
                    {
                        continue;
                    }
                    if names_similar(name, known) {
                        match found {
                            None => found = Some(*tid),
                            Some(prev) if prev == *tid => {}
                            Some(_) => return None,
                        }
                    }
                }
                found
            };
            for (i, e) in observations.iter_mut().enumerate() {
                if implausible_badge(e.victim_team, team_size) {
                    if let Some(real_t) = lookup_plausible(i, &e.victim_name, e.attacker_team) {
                        e.victim_team = real_t;
                    }
                }
                if let (Some(at), Some(an)) = (e.attacker_team, e.attacker_name.as_deref()) {
                    if implausible_badge(at, team_size) {
                        if let Some(real_t) = lookup_plausible(i, an, Some(e.victim_team)) {
                            e.attacker_team = Some(real_t);
                        }
                    }
                }
            }
        }
        observations
    }

    fn canonical_cards(
        &self,
        observations: Vec<MatchEvent>,
        upgrade_placeholders: bool,
        now_ms: Option<u64>,
    ) -> (Vec<TeamCard>, Vec<MatchEvent>) {
        let (cards, events, _) =
            self.canonical_cards_with_slots(observations, upgrade_placeholders, now_ms);
        (cards, events)
    }

    fn canonical_cards_with_slots(
        &self,
        observations: Vec<MatchEvent>,
        upgrade_placeholders: bool,
        now_ms: Option<u64>,
    ) -> (Vec<TeamCard>, Vec<MatchEvent>, Vec<EventSlots>) {
        let (cards, slot_map) = self.resolve_teams_core(observations.iter(), now_ms, false);
        let mut team_idx_map: BTreeMap<u8, usize> = BTreeMap::new();
        for (i, c) in cards.iter().enumerate() {
            team_idx_map.insert(c.id, i);
        }
        let lookup_name = |tid: u8, pidx: usize| -> Option<&str> {
            let ti = *team_idx_map.get(&tid)?;
            cards.get(ti)?.players.get(pidx).map(|p| p.name.as_str())
        };

        let mut out_events = Vec::with_capacity(self.events.len());
        for (mut copy, slot) in observations.into_iter().zip(&slot_map) {
            slot.apply_action(&mut copy);
            if copy.action == "knock" {
                if slot.attacker.is_none() && copy.attacker_name.as_deref().is_some_and(is_weak_name) {
                    copy.attacker_name = None;
                }
                if slot.victim.is_none() {
                    copy.victim_name = format!("Player#{}", copy.victim_team);
                }
            }
            copy.victim_team_votes.clear();
            copy.attacker_team_votes.clear();
            if let (Some((tid, pidx)), Some(orig_atk)) = (slot.attacker, copy.attacker_name.as_deref()) {
                if let Some(canon) = lookup_name(tid, pidx) {
                    if should_canonicalize_event_name(orig_atk, canon, upgrade_placeholders) {
                        copy.attacker_name = Some(canon.to_string());
                    }
                }
            }
            if let Some(canon) = slot.victim.and_then(|(team, idx)| lookup_name(team, idx)) {
                if should_canonicalize_event_name(&copy.victim_name, canon, upgrade_placeholders) {
                    copy.victim_name = canon.to_string();
                }
            }
            out_events.push(copy);
        }
        (cards, out_events, slot_map)
    }

    fn resolve_teams_core<'a>(
        &self,
        events: impl Iterator<Item = &'a MatchEvent>,
        now_ms: Option<u64>,
        feed_stats: bool,
    ) -> (Vec<TeamCard>, Vec<EventSlots>) {
        struct PlayerState {
            name: String,
            canonical: bool,
            status: String,
            kills: u32,
            knocks: u32,
            weapon: Option<String>,
            weapon_is_secondary: bool,
            dead_at_ms: Option<u64>,
            knocked_at_ms: Option<u64>,
            votes: Vec<(String, u32)>,
            widths_px: Vec<u16>,
            clan_tag: Option<String>,
        }
        struct TeamState {
            id: u8,
            players: Vec<PlayerState>,
            last_activity_ms: u64,
            confirmed_unknown_alive: bool,
            unnamed_knocks: Vec<u64>,
        }

        let mut teams: BTreeMap<u8, TeamState> = BTreeMap::new();

        // Pre-seed our own team card immediately once we know our roster (from bottom-left HUD,
        // bottom-right watermark nick, or manual nick), even BEFORE any killfeed event reveals our team number!
        let roster = self.own_roster();
        if !roster.is_empty() {
            let own_key = self.my_team_id.unwrap_or(0);
            let players = roster
                .into_iter()
                .take(self.team_size)
                .map(|name| {
                    let clan_tag = extract_clan_tag(&name);
                    let votes = vec![(name.clone(), 2)];
                    PlayerState {
                        name,
                        canonical: true,
                        status: "alive".to_string(),
                        kills: 0,
                        knocks: 0,
                        weapon: None,
                        weapon_is_secondary: false,
                        dead_at_ms: None,
                        knocked_at_ms: None,
                        votes,
                        widths_px: Vec::new(),
                        clan_tag,
                    }
                })
                .collect();
            teams.insert(
                own_key,
                TeamState {
                    id: own_key,
                    players,
                    last_activity_ms: 0,
                    confirmed_unknown_alive: false,
                    unnamed_knocks: Vec::new(),
                },
            );
        }

        #[derive(Clone, Copy)]
        enum SlotLookup {
            Attacker { is_wipe_credit: bool },
            KnockVictim,
            DeathVictim { is_finish: bool },
        }

        let status_compat_score = |p: &PlayerState, ev_at_ms: u64, role: SlotLookup| -> i32 {
            let died_recently = p.status == "dead"
                && p.dead_at_ms
                    .is_some_and(|d| ev_at_ms.saturating_sub(d) < 45_000);
            match role {
                SlotLookup::Attacker { is_wipe_credit } => match p.status.as_str() {
                    "alive" | "recalled" => 40,
                    "knocked" => 10,
                    "dead" if is_wipe_credit => 0,
                    "dead" if died_recently => -70,
                    "dead" => -25,
                    _ => 0,
                },
                SlotLookup::DeathVictim { is_finish: true } => match p.status.as_str() {
                    "knocked" => 55,
                    "alive" | "recalled" => 15,
                    "dead" if died_recently => -80,
                    "dead" => -30,
                    _ => 0,
                },
                SlotLookup::DeathVictim { is_finish: false } | SlotLookup::KnockVictim => {
                    match p.status.as_str() {
                        "alive" | "recalled" => 40,
                        "knocked" => 5,
                        "dead" if died_recently => -80,
                        "dead" => -30,
                        _ => 0,
                    }
                }
            }
        };

        let width_compat_score = |p: &PlayerState, width_px: u16| -> i32 {
            if width_px == 0 {
                return 0;
            }
            let Some(med) = median_width(&p.widths_px) else {
                return 0;
            };
            let diff = med.abs_diff(width_px);
            if diff <= 4 {
                26
            } else if diff <= 8 {
                14
            } else if diff <= 14 {
                4
            } else if diff >= 24 {
                -16
            } else {
                0
            }
        };

        let slot_match_score =
            |p: &PlayerState, raw_name: &str, width_px: u16, ev_at_ms: u64, role: SlotLookup| -> i32 {
                let mut score = status_compat_score(p, ev_at_ms, role) + width_compat_score(p, width_px);
                let core_new = normalize_nick_core(raw_name);
                if core_new.is_empty() || p.name.starts_with("Player#") {
                    return score;
                }

                let mut best_core_ref = normalize_nick_core(&p.name);
                let mut best_dist = if best_core_ref.is_empty() {
                    usize::MAX / 2
                } else {
                    ocr_weighted_distance(&core_new, &best_core_ref)
                };
                for (v, _) in &p.votes {
                    if is_weak_name(v) {
                        continue;
                    }
                    let vc = normalize_nick_core(v);
                    if vc.is_empty() {
                        continue;
                    }
                    let d = ocr_weighted_distance(&core_new, &vc);
                    if d < best_dist {
                        best_dist = d;
                        best_core_ref = vc;
                    }
                }

                if !best_core_ref.is_empty() {
                    let max_l = core_new.len().max(best_core_ref.len());
                    let sim = 1.0 - (best_dist as f32 / (max_l * 2) as f32).clamp(0.0, 1.0);
                    score += (sim * 80.0).round() as i32;

                    let (s1, s2, e1, e2) = edge_anchors_compat(&core_new, &best_core_ref);
                    if s2 {
                        score += 14;
                    } else if s1 {
                        score += 8;
                    }
                    if e2 {
                        score += 14;
                    } else if e1 {
                        score += 8;
                    }
                    if has_shared_trigram(&core_new, &best_core_ref) {
                        score += 12;
                    }
                    let len_diff = core_new.len().abs_diff(best_core_ref.len());
                    if len_diff <= 1 {
                        score += 8;
                    } else if len_diff == 2 {
                        score += 4;
                    } else if len_diff >= 6 {
                        score -= 8;
                    }
                }

                if let (Some(c_new), Some(c_old)) = (extract_clan_tag(raw_name), p.clan_tag.as_deref()) {
                    if c_new == c_old {
                        score += 12;
                    } else {
                        score -= 10;
                    }
                }
                score
            };

        let record_slot_observation = |p: &mut PlayerState, raw_name: &str, width_px: u16, allow_vote: bool| {
            let is_placeholder = raw_name.starts_with("Player#");
            if width_px > 0 && (p.widths_px.is_empty() || allow_vote) {
                p.widths_px.push(width_px);
            }
            if !is_placeholder && allow_vote {
                record_vote(&mut p.votes, raw_name);
                if p.clan_tag.is_none() {
                    p.clan_tag = extract_clan_tag(raw_name);
                }
                if !p.canonical {
                    if let Some(best) = resolve_name_consensus(&p.votes) {
                        p.name = best;
                    }
                }
            }
        };

        let find_or_add_player = |t: &mut TeamState,
                                  raw_name: &str,
                                  width_px: u16,
                                  ev_at_ms: u64,
                                  max_size: usize,
                                  consensus_verified: bool,
                                  role: SlotLookup|
         -> usize {
            let is_placeholder = raw_name.starts_with("Player#");

            // 1. Exact or fuzzy match against existing non-placeholder players in THIS team.
            // Score all matching candidates so similar-named teammates still resolve to the best slot.
            if !is_placeholder {
                let core_new = normalize_nick_core(raw_name);
                let mut best_match: Option<(usize, bool, i32)> = None;
                for (idx, p) in t.players.iter().enumerate() {
                    if p.name.starts_with("Player#") || distinct_clean_trailing_digits(&p.name, raw_name) {
                        continue;
                    }
                    let sim = names_similar(&p.name, raw_name)
                        || p.votes
                            .iter()
                            .any(|(v, _)| !is_weak_name(v) && names_similar(v, raw_name));
                    if !sim {
                        continue;
                    }
                    let p_core = normalize_nick_core(&p.name);
                    let exact = !core_new.is_empty()
                        && (p_core == core_new || p.name.eq_ignore_ascii_case(raw_name));
                    let near_exact = exact
                        || (core_new.len() >= 6
                            && p_core.len() >= 6
                            && ocr_weighted_distance(&core_new, &p_core) <= 2
                            && !conflicting_clans(&p.name, raw_name));
                    if !near_exact
                        && t.players.len() < max_size
                        && status_compat_score(p, ev_at_ms, role) < -40
                    {
                        continue;
                    }
                    let sc = slot_match_score(p, raw_name, width_px, ev_at_ms, role);
                    if best_match
                        .map(|(_, b_ex, b_sc)| (exact, sc) > (b_ex, b_sc))
                        .unwrap_or(true)
                    {
                        best_match = Some((idx, exact, sc));
                    }
                }
                if let Some((idx, _, _)) = best_match {
                    record_slot_observation(&mut t.players[idx], raw_name, width_px, true);
                    return idx;
                }
            }

            // 2. Placeholder ("Player#N"): match by event role & pixel width so dead placeholders aren't
            // reused when slots remain and finishes target knocked teammates instead of alive teammates!
            if is_placeholder {
                let pick_best_by_width = |indices: Vec<usize>| -> Option<usize> {
                    if indices.is_empty() {
                        return None;
                    }
                    if width_px == 0 || indices.len() == 1 {
                        return Some(indices[0]);
                    }
                    indices
                        .into_iter()
                        .max_by_key(|&i| width_compat_score(&t.players[i], width_px))
                };
                let picked = match role {
                    SlotLookup::DeathVictim { is_finish } => {
                        pick_best_by_width(
                            t.players
                                .iter()
                                .enumerate()
                                .filter_map(|(i, p)| {
                                    (p.name.starts_with("Player#") && p.status == "knocked").then_some(i)
                                })
                                .collect(),
                        )
                        .or_else(|| {
                            if is_finish && t.players.len() >= max_size {
                                pick_best_by_width(
                                    t.players
                                        .iter()
                                        .enumerate()
                                        .filter_map(|(i, p)| (p.status == "knocked").then_some(i))
                                        .collect(),
                                )
                            } else {
                                None
                            }
                        })
                        .or_else(|| {
                            pick_best_by_width(
                                t.players
                                    .iter()
                                    .enumerate()
                                    .filter_map(|(i, p)| {
                                        (p.name.starts_with("Player#") && p.status != "dead").then_some(i)
                                    })
                                    .collect(),
                            )
                        })
                        .or_else(|| {
                            if t.players.len() >= max_size {
                                pick_best_by_width(
                                    t.players
                                        .iter()
                                        .enumerate()
                                        .filter_map(|(i, p)| (p.status == "knocked").then_some(i))
                                        .collect(),
                                )
                                .or_else(|| {
                                    pick_best_by_width(
                                        t.players
                                            .iter()
                                            .enumerate()
                                            .filter_map(|(i, p)| (p.status != "dead").then_some(i))
                                            .collect(),
                                    )
                                })
                                .or(Some(0))
                            } else {
                                None
                            }
                        })
                    }
                    SlotLookup::KnockVictim => unreachable!("unnamed knocks have no player slot"),
                    SlotLookup::Attacker { .. } => pick_best_by_width(
                        t.players
                            .iter()
                            .enumerate()
                            .filter_map(|(i, p)| {
                                (p.name.starts_with("Player#")
                                    && p.status != "dead"
                                    && p.status != "knocked")
                                    .then_some(i)
                            })
                            .collect(),
                    )
                    .or_else(|| {
                        pick_best_by_width(
                            t.players
                                .iter()
                                .enumerate()
                                .filter_map(|(i, p)| {
                                    (p.name.starts_with("Player#") && p.status != "dead").then_some(i)
                                })
                                .collect(),
                        )
                    })
                    .or_else(|| {
                        if t.players.len() >= max_size {
                            pick_best_by_width(
                                t.players
                                    .iter()
                                    .enumerate()
                                    .filter_map(|(i, p)| {
                                        (p.status != "dead" && p.status != "knocked").then_some(i)
                                    })
                                    .collect(),
                            )
                            .or_else(|| {
                                pick_best_by_width(
                                    t.players
                                        .iter()
                                        .enumerate()
                                        .filter_map(|(i, p)| (p.status != "dead").then_some(i))
                                        .collect(),
                                )
                            })
                            .or(Some(0))
                        } else {
                            None
                        }
                    }),
                };
                if let Some(idx) = picked {
                    if width_px > 0 && t.players[idx].widths_px.is_empty() {
                        t.players[idx].widths_px.push(width_px);
                    }
                    return idx;
                }
            }

            // 3. Hard cap at max_size (Duo=2, Squad=4): NEVER push a 3rd player into Duo or 5th into Squad!
            // Prioritize status/role compatibility, OCR-weighted similarity, structural anchors, and pixel width.
            if t.players.len() >= max_size {
                if !is_placeholder {
                    let best_ph = t
                        .players
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| p.name.starts_with("Player#"))
                        .max_by_key(|(_, p)| {
                            status_compat_score(p, ev_at_ms, role) + width_compat_score(p, width_px)
                        });
                    if let Some((ph_idx, ph)) = best_ph {
                        let ph_status = status_compat_score(ph, ev_at_ms, role);
                        let best_other_status = t
                            .players
                            .iter()
                            .enumerate()
                            .filter(|(i, _)| *i != ph_idx)
                            .map(|(_, p)| status_compat_score(p, ev_at_ms, role))
                            .max()
                            .unwrap_or(i32::MIN);
                        if ph_status >= 0 || ph_status >= best_other_status {
                            t.players[ph_idx].name = raw_name.to_string();
                            record_slot_observation(&mut t.players[ph_idx], raw_name, width_px, true);
                            return ph_idx;
                        }
                    }
                }

                let mut best_idx = 0usize;
                let mut best_score = i32::MIN;
                for (idx, p) in t.players.iter().enumerate() {
                    let sc = slot_match_score(p, raw_name, width_px, ev_at_ms, role);
                    if sc > best_score {
                        best_score = sc;
                        best_idx = idx;
                    }
                }
                let p = &mut t.players[best_idx];
                let related = !is_placeholder
                    && (names_similar(&p.name, raw_name) || names_loosely_related(&p.name, raw_name));
                record_slot_observation(p, raw_name, width_px, related || p.votes.is_empty());
                return best_idx;
            }

            // 4. Under capacity: upgrade an existing status-compatible placeholder or merge unmistakable
            // OCR garbles of an already-known teammate without falsely merging distinct clean teammates.
            if !is_placeholder && !t.players.is_empty() {
                if matches!(role, SlotLookup::DeathVictim { is_finish: true }) {
                    if let Some(ph_idx) = t
                        .players
                        .iter()
                        .position(|p| p.name.starts_with("Player#") && p.status == "knocked")
                    {
                        t.players[ph_idx].name = raw_name.to_string();
                        record_slot_observation(&mut t.players[ph_idx], raw_name, width_px, true);
                        return ph_idx;
                    }
                } else if width_px > 0 {
                    if let Some(ph_idx) = t.players.iter().position(|p| {
                        p.name.starts_with("Player#")
                            && p.status != "dead"
                            && median_width(&p.widths_px)
                                .is_some_and(|mw| mw.abs_diff(width_px) <= 6)
                    }) {
                        t.players[ph_idx].name = raw_name.to_string();
                        record_slot_observation(&mut t.players[ph_idx], raw_name, width_px, true);
                        return ph_idx;
                    }
                }

                let raw_core = normalize_nick_core(raw_name);
                let mut relaxed_match: Option<(usize, i32)> = None;
                for (idx, p) in t.players.iter().enumerate() {
                    if p.name.starts_with("Player#") || distinct_clean_trailing_digits(&p.name, raw_name) {
                        continue;
                    }
                    let st_sc = status_compat_score(p, ev_at_ms, role);
                    if st_sc < -40 {
                        continue;
                    }
                    let width_diff = if width_px > 0 {
                        median_width(&p.widths_px).map(|mw| mw.abs_diff(width_px))
                    } else {
                        None
                    };
                    let width_ok_loose = width_diff.is_none_or(|d| d <= 8);
                    let noisy = is_weak_name(raw_name)
                        || count_bad_chars(raw_name) > 0
                        || is_weak_name(&p.name);
                    let finish_on_knocked =
                        matches!(role, SlotLookup::DeathVictim { is_finish: true })
                            && p.status == "knocked";
                    let p_core = normalize_nick_core(&p.name);
                    let strong_visual_mid_garble = if raw_core.len() >= 5 && p_core.len() >= 5 {
                        let (_, s2, _, e2) = edge_anchors_compat(&raw_core, &p_core);
                        let max_l = raw_core.len().max(p_core.len());
                        s2 && e2
                            && raw_core.len().abs_diff(p_core.len()) <= 2
                            && width_diff.is_some_and(|d| d <= 5)
                            && ocr_weighted_distance(&raw_core, &p_core) <= max_l
                    } else {
                        false
                    };
                    let qualifies = (width_ok_loose
                        && (noisy || finish_on_knocked)
                        && names_loosely_related(&p.name, raw_name))
                        || strong_visual_mid_garble;
                    if qualifies && (!consensus_verified || noisy) {
                        let sc = slot_match_score(p, raw_name, width_px, ev_at_ms, role);
                        if relaxed_match.map(|(_, b)| sc > b).unwrap_or(true) {
                            relaxed_match = Some((idx, sc));
                        }
                    }
                }
                if let Some((idx, _)) = relaxed_match {
                    let p = &mut t.players[idx];
                    let allow_vote = !is_weak_name(raw_name) && count_bad_chars(raw_name) == 0;
                    record_slot_observation(p, raw_name, width_px, allow_vote);
                    return idx;
                }

                // Reject ultra-short or garbled OCR fragments on attackers if a status-compatible
                // canonical slot exists (never blindly assign to slot 0 or kill an unrelated canonical
                // teammate when open seats remain).
                let is_garbled_fragment =
                    raw_core.len() <= 2 || count_bad_chars(raw_name) > 0 || is_clan_tag_only(raw_name);
                if raw_core.len() <= 3
                    && is_garbled_fragment
                    && matches!(role, SlotLookup::Attacker { .. })
                    && t.players.iter().any(|p| p.canonical)
                {
                    if let Some((best_idx, _)) = t
                        .players
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| p.canonical && status_compat_score(p, ev_at_ms, role) >= 0)
                        .max_by_key(|(_, p)| slot_match_score(p, raw_name, width_px, ev_at_ms, role))
                    {
                        return best_idx;
                    }
                }
            }

            // A previously unseen teammate just appeared -> clear stale confirmed_unknown_alive flag
            t.confirmed_unknown_alive = false;
            let mut votes = Vec::with_capacity(4);
            if !is_placeholder {
                votes.push((raw_name.to_string(), 1));
            }
            let mut widths_px = Vec::with_capacity(4);
            if width_px > 0 {
                widths_px.push(width_px);
            }
            t.players.push(PlayerState {
                name: raw_name.to_string(),
                canonical: false,
                status: "alive".to_string(),
                kills: 0,
                knocks: 0,
                weapon: None,
                weapon_is_secondary: false,
                dead_at_ms: None,
                knocked_at_ms: None,
                votes,
                widths_px,
                clan_tag: if is_placeholder {
                    None
                } else {
                    extract_clan_tag(raw_name)
                },
            });
            t.players.len() - 1
        };

        let mut slot_map: Vec<EventSlots> = Vec::new();

        for ev in events {
            // A stale knock can no longer explain a finish. With auto-clear disabled,
            // keep its last observation for the card until that player's next action.
            for team in teams.values_mut() {
                if self.knock_timeout_secs != 0 {
                    team.unnamed_knocks
                        .retain(|&k_ms| ev.at_ms.saturating_sub(k_ms) < 120_000);
                }
                for p in &mut team.players {
                    if p.status == "knocked"
                        && p.knocked_at_ms
                            .is_some_and(|k_ms| ev.at_ms.saturating_sub(k_ms) >= 120_000)
                    {
                        p.status = "alive".to_string();
                        if self.knock_timeout_secs != 0 {
                            p.knocked_at_ms = None;
                        }
                    }
                }
            }
            // Reset Log resets scoring and visibility, not player lifetimes.
            let score = !feed_stats || self.visible_in_feed(ev.id);
            let mut atk_slot = None;
            // Attacker update
            if let Some(atk_team) = ev.attacker_team {
                let is_teamkill = atk_team == ev.victim_team;
                let t = teams.entry(atk_team).or_insert_with(|| TeamState {
                    id: atk_team,
                    players: Vec::new(),
                    last_activity_ms: ev.at_ms,
                    confirmed_unknown_alive: false,
                    unnamed_knocks: Vec::new(),
                });
                t.last_activity_ms = t.last_activity_ms.max(ev.at_ms);

                // A team badge is evidence of activity, not a player slot.
                if ev.action != "knock" || ev.attacker_name.as_deref().is_some_and(|n| !is_weak_name(n)) {
                    let atk_label = ev
                        .attacker_name
                        .clone()
                        .unwrap_or_else(|| format!("Player#{}", atk_team));
                    let pidx = find_or_add_player(
                        t,
                        &atk_label,
                        ev.attacker_width_px,
                        ev.at_ms,
                        self.team_size,
                        ev.consensus_locked,
                        SlotLookup::Attacker {
                            is_wipe_credit: ev.is_wipe_credit,
                        },
                    );
                    atk_slot = Some((atk_team, pidx));
                    let p = &mut t.players[pidx];
                    let is_self_event = is_teamkill
                        && (names_similar(&p.name, &ev.victim_name)
                            || p.votes
                                .iter()
                                .any(|(v, _)| names_similar(v, &ev.victim_name)));

                    // CRITICAL EDGE CASE: A wipe-finish credit without weapon (X only) or a posthumous
                    // grenade/trade kill within 45s of death must NOT falsely mark a dead player as recalled!
                    if !ev.is_wipe_credit {
                        if p.status == "dead" {
                            let recalled_possible =
                                p.dead_at_ms.is_none_or(|d| ev.at_ms.saturating_sub(d) >= 45_000);
                            if recalled_possible {
                                p.status = "recalled".to_string();
                                p.dead_at_ms = None;
                            }
                        } else if p.knocked_at_ms.is_some() && !is_self_event {
                            p.status = "alive".to_string();
                            p.knocked_at_ms = None;
                        }
                    }
                    if let Some(w) = ev.weapon_name.as_ref().filter(|_| score) {
                        let incoming_secondary =
                            is_secondary_card_weapon(w, ev.weapon_icon.as_deref());
                        if !incoming_secondary || p.weapon.is_none() || p.weapon_is_secondary {
                            p.weapon = Some(w.clone());
                            p.weapon_is_secondary = incoming_secondary;
                        }
                    }
                    // Do not inflate kills/knocks on friendly fire or self-grenade
                    if score && !is_teamkill {
                        if ev.action == "knock" {
                            p.knocks += 1;
                        } else {
                            p.kills += 1;
                        }
                    }
                }
            }

            // Victim update
            let vt = teams.entry(ev.victim_team).or_insert_with(|| TeamState {
                id: ev.victim_team,
                players: Vec::new(),
                last_activity_ms: ev.at_ms,
                confirmed_unknown_alive: false,
                unnamed_knocks: Vec::new(),
            });
            vt.last_activity_ms = vt.last_activity_ms.max(ev.at_ms);
            if ev.action == "knock" && is_weak_name(&ev.victim_name) {
                // A later readable frame will update this event and rebuild the
                // card. Until then keep the timer without guessing a nickname.
                vt.unnamed_knocks.push(ev.at_ms);
                slot_map.push(EventSlots { attacker: atk_slot, ..Default::default() });
                continue;
            }
            // HUD timeouts only affect the display. A subsequent attack or death
            // clears the knock in this replay, even across a badge correction.
            let wipe = ev.is_wipe_credit || ev.weapon_name.is_none();
            let finish_hint = wipe
                || (ev.action != "knock"
                    && !is_weak_name(&ev.victim_name)
                    && vt.players.iter().any(|p| {
                        p.status == "knocked"
                            && (names_similar(&p.name, &ev.victim_name)
                                || p.votes
                                    .iter()
                                    .any(|(v, _)| names_similar(v, &ev.victim_name)))
                    }));
            let vrole = if ev.action == "knock" {
                SlotLookup::KnockVictim
            } else {
                SlotLookup::DeathVictim {
                    is_finish: finish_hint,
                }
            };
            let vidx = find_or_add_player(
                vt,
                &ev.victim_name,
                ev.victim_width_px,
                ev.at_ms,
                self.team_size,
                ev.consensus_locked,
                vrole,
            );
            slot_map.push(EventSlots {
                attacker: atk_slot,
                victim: Some((ev.victim_team, vidx)),
                finish: ev.action != "knock" && (wipe || vt.players[vidx].status == "knocked"),
            });

            if ev.action == "knock" {
                let died_recently = vt.players[vidx].status == "dead"
                    && vt.players[vidx]
                        .dead_at_ms
                        .is_some_and(|d| ev.at_ms.saturating_sub(d) < 45_000);
                if !died_recently {
                    vt.players[vidx].status = "knocked".to_string();
                    vt.players[vidx].dead_at_ms = None;
                    vt.players[vidx].knocked_at_ms = Some(ev.at_ms);
                    let other_standing = vt
                        .players
                        .iter()
                        .enumerate()
                        .any(|(i, p)| i != vidx && p.status != "dead" && p.status != "knocked");
                    if vt.players.len() < self.team_size && !other_standing {
                        vt.confirmed_unknown_alive = true;
                    }
                }
            } else {
                if vt.players[vidx].knocked_at_ms.is_none() {
                    vt.unnamed_knocks.pop();
                }
                vt.players[vidx].status = "dead".to_string();
                vt.players[vidx].dead_at_ms = Some(ev.at_ms);
                vt.players[vidx].knocked_at_ms = None;
            }
        }

        let mut cards = Vec::with_capacity(teams.len());
        for (_, t) in teams {
            let mut players_out = Vec::with_capacity(t.players.len());
            let mut dead_count = 0usize;
            let mut knocked_count = 0usize;
            let mut known_alive = 0usize;
            let mut total_kills = 0u32;

            for p in &t.players {
                let (card_status, knocked_secs) = if p.knocked_at_ms.is_some() {
                    match (now_ms, p.knocked_at_ms, self.knock_timeout_secs) {
                        (Some(now), Some(k_ms), timeout) if timeout > 0 => {
                            let elapsed = now.saturating_sub(k_ms) / 1000;
                            if elapsed >= timeout {
                                ("alive".to_string(), None)
                            } else {
                                ("knocked".to_string(), Some(elapsed.max(1)))
                            }
                        }
                        _ => ("knocked".to_string(), None),
                    }
                } else {
                    (p.status.clone(), None)
                };
                match card_status.as_str() {
                    "dead" => dead_count += 1,
                    "knocked" => {
                        knocked_count += 1;
                        known_alive += 1;
                    }
                    _ => known_alive += 1,
                }
                total_kills += p.kills;

                players_out.push(PlayerCard {
                    name: p.name.clone(),
                    status: card_status,
                    kills: p.kills,
                    knocks: p.knocks,
                    weapon: p.weapon.clone(),
                    knocked_secs,
                });
            }

            let unknown_slots = self.team_size.saturating_sub(t.players.len());
            let estimated_alive = if dead_count >= self.team_size {
                0
            } else {
                (known_alive + unknown_slots).min(self.team_size)
            };

            knocked_count += t.unnamed_knocks.iter().filter(|&&at| {
                self.knock_timeout_secs == 0 || now_ms.is_none_or(|now| {
                    now.saturating_sub(at) / 1000 < self.knock_timeout_secs
                })
            }).count();
            knocked_count = knocked_count.min(estimated_alive);
            let category = if estimated_alive == 0 {
                "wiped".to_string()
            } else if dead_count > 0 {
                "partial".to_string()
            } else {
                "alive".to_string()
            };

            cards.push(TeamCard {
                id: t.id,
                is_mine: t.id == self.my_team_id.unwrap_or(0),
                players: players_out,
                dead_count,
                knocked_count,
                estimated_alive,
                unknown_slots: if estimated_alive == 0 {
                    0
                } else {
                    unknown_slots
                },
                confirmed_unknown_alive: t.confirmed_unknown_alive
                    && estimated_alive > 0
                    && unknown_slots > 0,
                total_kills,
                category,
                last_activity_ms: t.last_activity_ms,
            });
        }

        (cards, slot_map)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn snapshot(
        &self,
        mode: &str,
        status_kind: &str,
        status_label: &str,
        monitor_paused: bool,
        video_state: Option<VideoUiState>,
        ocr_calls: u64,
        ocr_skipped: u64,
        backend_summary: &str,
        archive_dir_resolved: &str,
        hotkey_status: HotkeyStatus,
        ffmpeg_available: bool,
        icons_count: usize,
        roi_preview_seq: u64,
        roi_preview_lobby: bool,
        monitors: &[MonitorInfo],
        active_monitor_index: usize,
        settings_rev: u64,
        settings: &AppSettings,
        now_ms: u64,
    ) -> UiSnapshot {
        let observations = self.events_for_cards();
        let (feed_event_ids, feed_teams) = if self.feed_from_id.is_some() {
            let recent: Vec<_> = observations.iter().filter(|e| self.visible_in_feed(e.id)).collect();
            let mut cards = self.resolve_teams_core(observations.iter(), Some(now_ms), true).0;
            cards.retain(|t| recent.iter().any(|e| e.victim_team == t.id || e.attacker_team == Some(t.id)));
            (Some(recent.iter().map(|e| e.id).collect()), Some(cards))
        } else {
            (None, None)
        };
        let (teams, events, slot_map) =
            self.canonical_cards_with_slots(observations, true, Some(now_ms));
        let my_nick = self.primary_my_nick();
        let own_roster = self.own_roster();
        let personal_event_ids = events.iter().filter(|e| my_nick.as_ref().is_some_and(|me| {
            let (a, v) = e.personal_sides(me, self.my_team_id, &own_roster);
            a || v
        })).map(|e| e.id).collect();
        UiSnapshot {
            personal_event_ids,
            team_colors: self.team_colors.clone(),
            feed_event_ids,
            feed_teams,
            version: env!("CARGO_PKG_VERSION").to_string(),
            mode: mode.to_string(),
            status_kind: status_kind.to_string(),
            status_label: status_label.to_string(),
            team_size: self.team_size,
            my_team_id: self.my_team_id,
            my_nick,
            match_id: self.current_match_id.clone(),
            detected_new_match_id: self.proposed_id().map(str::to_owned),
            match_status: if self.capture_match().in_lobby() {
                if self.has_match_data() { "lobby".into() } else { "idle_lobby".into() }
            } else {
                self.match_status.clone()
            },
            hud_alive: self.hud_alive,
            hud_killed: self.hud_killed,
            enemy_evidence: self.enemy_evidence(&teams, &events, &slot_map),
            own_roster,
            monitor_paused,
            video: video_state,
            ocr_calls,
            ocr_skipped,
            backend_summary: backend_summary.to_string(),
            ppocr_active: false,
            archive_dir_resolved: archive_dir_resolved.to_string(),
            hotkey_status,
            ffmpeg_available,
            icons_count,
            roi_preview_seq,
            roi_preview_lobby,
            monitors: monitors.to_vec(),
            active_monitor_index,
            settings_rev,
            settings: settings.clone(),
            events,
            teams,
        }
    }
}

fn is_secondary_card_weapon(name: &str, icon: Option<&str>) -> bool {
    if let Some(rel) = icon {
        if rel.starts_with("weapons/throwable/")
            || rel.starts_with("weapons/melee/")
            || rel.starts_with("killfeed/")
        {
            return true;
        }
    }
    matches!(
        name,
        "Frag Grenade"
            | "Bluezone Grenade"
            | "Molotov Cocktail"
            | "C4"
            | "Sticky Bomb"
            | "Flashbang"
            | "Smoke Grenade"
            | "Decoy Grenade"
            | "Spike Trap"
            | "Panzerfaust"
            | "Pan"
            | "Crowbar"
            | "Machete"
            | "Sickle"
            | "Vehicle"
            | "Vehicle Explosion"
            | "Punch"
            | "Melee Throw"
            | "Bluezone"
            | "Redzone"
            | "Blackzone"
            | "Fall"
            | "Drown"
            | "Train"
            | "Ferry"
    )
}

fn is_clan_tag_only(s: &str) -> bool {
    let trimmed = s.trim();
    if !(3..=7).contains(&trimmed.len()) || trimmed.contains(' ') {
        return false;
    }
    // Broken bracket clan tag: "[BGPI", "O<GBI", "[BOP!", "(TAG|"
    if (trimmed.contains('[') && !trimmed.contains(']'))
        || trimmed.contains('<')
        || trimmed.contains('>')
        || trimmed.contains('!')
    {
        return true;
    }
    // Bracket-swapped all-uppercase clan tag: "ICMEI", "ITAGI", "1BOP1" (I/1/| wrapping 2..=4 uppercase/digits)
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 4
        && matches!(bytes[0], b'I' | b'i' | b'l' | b'1' | b'|' | b'[' | b'(')
        && matches!(*bytes.last().unwrap(), b'I' | b'i' | b'l' | b'j' | b'1' | b'|' | b']' | b')')
    {
        let inner = &bytes[1..bytes.len() - 1];
        if inner.iter().all(|b| b.is_ascii_alphanumeric()) {
            let upper_or_digit = inner
                .iter()
                .filter(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                .count();
            if upper_or_digit == inner.len() || (inner.len() >= 3 && upper_or_digit >= 2) {
                return true;
            }
        }
    }
    false
}

pub(crate) fn is_weak_name(s: &str) -> bool {
    if s.starts_with("Player#") {
        return true;
    }
    if is_clan_tag_only(s) {
        return true;
    }
    let core = normalize_nick_core(s);
    if core.len() < 3 {
        return true;
    }
    let bad = count_bad_chars(s);
    // Valid PUBG nicknames never contain 2+ non-ASCII / stray punctuation characters (e.g. "l?00ZiNL;€", "ÉÄBo-").
    if bad >= 2 {
        return true;
    }
    // Bare 3-char ALL-CAPS tokens with no clan tag (e.g. "RGJ" from garbled "[KG]") are weak OCR fragments;
    // also treat <=4-digit pure numeric fragments (e.g. "2114" from "2114-test-2114" or "3666" from "[6666]")
    // and leading-punctuation 3-char fragments (e.g. "-h95" from "Mytnx25") as weak OCR fragments,
    // while preserving clean mixed-case or clan-tagged 3-char player nicknames (e.g. "[CLN] Fox", "X_99").
    let has_clan = s.starts_with('[') && s.contains("] ");
    if !has_clan && core.len() == 3 && s.chars().all(|c| c.is_ascii_uppercase()) {
        return true;
    }
    let raw_alnum: String = strip_clan_prefix(s)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if !has_clan
        && !raw_alnum.is_empty()
        && raw_alnum.len() <= 4
        && raw_alnum.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    if !has_clan && core.len() <= 3 && s.starts_with(['-', '_']) {
        return true;
    }
    // Pure vertical-stroke OCR noise (e.g. "iiiiil" -> core "iiiiii") is never a valid nickname
    if core.bytes().all(|b| b == b'i') {
        return true;
    }
    core.len() == 3 && bad > 0
}

fn is_glued_clan_fragment(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.starts_with('[') && trimmed.contains("] ") {
        return false;
    }
    let core = normalize_nick_core(trimmed);
    (2..=4).contains(&core.len())
        && trimmed.chars().all(|c| {
            c.is_ascii_uppercase()
                || c.is_ascii_digit()
                || matches!(c, '!' | '<' | '>' | '|' | '[' | ']' | '(' | ')')
        })
}

fn has_unbalanced_brackets(s: &str) -> bool {
    s.chars().filter(|&c| c == '[').count() != s.chars().filter(|&c| c == ']').count()
}

fn is_noisy_attacker_glitch(old: &str, new: &str) -> bool {
    is_weak_name(old)
        || is_weak_name(new)
        || is_glued_clan_fragment(old)
        || is_glued_clan_fragment(new)
        || count_bad_chars(old) > 0
        || count_bad_chars(new) > 0
        || has_unbalanced_brackets(old)
        || has_unbalanced_brackets(new)
        || (!conflicting_clans(old, new) && names_loosely_related(old, new))
}

fn is_degraded_row(row: &ParsedRow) -> bool {
    if is_weak_name(&row.victim_name) || count_bad_chars(&row.victim_name) > 0 {
        return true;
    }
    // Left attacker badge detected yet attacker nickname failed OCR -> wait for cleaner frames
    if row.attacker_team.is_some() && row.attacker_name.is_none() {
        return true;
    }
    // In PUBG, a headshot icon never appears without a weapon icon -> weapon matching temporarily missed
    if row.headshot && row.weapon_name.is_none() {
        return true;
    }
    // PvP weapon matched, yet left attacker badge hasn't been read yet
    if row.attacker_team.is_none() && row.weapon_name.is_some() && !row.is_cause_only {
        return true;
    }
    false
}

pub(crate) fn same_spelling(a: &str, b: &str) -> bool {
    strip_clan_prefix(a).eq_ignore_ascii_case(strip_clan_prefix(b)) && !conflicting_clans(a, b)
}

fn exact_roster_match<'a>(roster: &'a [String], name: &str) -> Option<&'a String> {
    roster.iter().find(|nick| same_spelling(nick, name))
}

fn implausible_badge(team: u8, team_size: usize) -> bool {
    team == 0 || team > match team_size {
        4 => 35,
        2 => 60,
        _ => 100,
    }
}

fn same_named_attacker(a: Option<&str>, b: Option<&str>) -> bool {
    a.zip(b).is_some_and(|(a, b)| {
        if is_weak_name(a) || is_weak_name(b) || conflicting_clans(a, b) {
            return false;
        }
        let ca = normalize_nick_core(a);
        let cb = normalize_nick_core(b);
        if ca.len() >= 5 && cb.len() >= 5 {
            names_similar(a, b)
        } else {
            ca.len() >= 3 && count_bad_chars(a) == 0 && count_bad_chars(b) == 0 && ca == cb
        }
    })
}

fn vote_attacker_team(
    votes: &mut Vec<(u8, u32)>, current: Option<u8>, name: Option<&str>, row: &ParsedRow, team_size: usize,
) -> Option<u8> {
    let Some(id) = row.attacker_team else { return current };
    // Keep an anonymous badge as the tie-breaker when the attacker's
    // name first appears. Two matching named frames can then correct it.
    if current.is_some_and(|old| old != id) && name.is_some_and(|n| !is_weak_name(n))
        && !same_named_attacker(name, row.attacker_name.as_deref())
    {
        return current;
    }
    seed_attacker_votes(votes, current, team_size);
    if name.is_none_or(is_weak_name)
        && row.attacker_name.as_deref().is_some_and(|s| !is_weak_name(s))
    {
        votes.retain(|&(t, _)| Some(t) == current);
        for (_, hits) in votes.iter_mut() { *hits = 1; }
    }
    if let Some((_, n)) = votes.iter_mut().find(|(t, _)| *t == id) {
        *n = n.saturating_add(1);
    } else {
        votes.push((id, 1));
    }
    best_voted_attacker(votes, current, team_size).or(Some(id))
}

fn seed_attacker_votes(votes: &mut Vec<(u8, u32)>, current: Option<u8>, team_size: usize) {
    // Legacy checkpoints and archives lack attacker_team_votes: seed the persisted badge
    // so 2 noisy reads cannot overwrite a plausible restored badge, while an implausible
    // restored badge still yields to 2 plausible reads.
    if let Some(cur) = current {
        if !votes.iter().any(|(t, _)| *t == cur) {
            let seed = if implausible_badge(cur, team_size) { 1 } else { 2 };
            votes.push((cur, seed));
        }
    }
}

fn best_voted_attacker(votes: &[(u8, u32)], current: Option<u8>, team_size: usize) -> Option<u8> {
    let current_plausible = current.is_some_and(|cur| !implausible_badge(cur, team_size));
    // Repeated plausible reads beat a cached outlier. Never let an implausible
    // badge replace a plausible current badge, and keep current on ties.
    votes
        .iter()
        .filter(|&&(t, hits)| hits >= 2 && !(current_plausible && implausible_badge(t, team_size)))
        .max_by_key(|&&(t, hits)| (!implausible_badge(t, team_size), hits, Some(t) == current))
        .map(|&(t, _)| t)
        .or(current)
}

/// Clean rows with full >=5-char nicknames outweigh transient degraded/clipped fade-in badge glitches;
/// implausible team numbers (>35 in Squad, >60 in Duo) receive minimal weight so valid reads always win.
fn record_team_vote(votes: &mut Vec<(u8, u32, u32)>, team: u8, row: &ParsedRow, team_size: usize) {
    let implausible = implausible_badge(team, team_size);
    let degraded = is_degraded_row(row);
    let core_len = normalize_nick_core(&row.victim_name).len();
    let (weight, clean_full) = if implausible {
        (1u32, 0u32)
    } else if !degraded && core_len >= 5 {
        (3u32, 1u32)
    } else if !degraded {
        (2u32, 0u32)
    } else {
        (1u32, 0u32)
    };
    if let Some(entry) = votes.iter_mut().find(|(t, _, _)| *t == team) {
        entry.1 = entry.1.saturating_add(weight);
        entry.2 = entry.2.saturating_add(clean_full);
    } else {
        votes.push((team, weight, clean_full));
    }
}

fn best_voted_team(votes: &[(u8, u32, u32)], current: u8, team_size: usize) -> u8 {
    let current_plausible = !implausible_badge(current, team_size);
    let mut best_team = current;
    let mut best_key = votes
        .iter()
        .find(|(t, _, _)| *t == current)
        .map(|&(_, w, c)| (current_plausible, w, c))
        .unwrap_or((current_plausible, 0, 0));
    for &(t, w, c) in votes {
        let plausible = !implausible_badge(t, team_size);
        if current_plausible && !plausible {
            continue;
        }
        let key = (plausible, w, c);
        if key > best_key {
            best_key = key;
            best_team = t;
        }
    }
    best_team
}

fn attacker_names_compatible(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        // The same visible row may have a fluctuating OCR tag. Require the exact nick
        // when the tags disagree, in addition to the caller's badge and timing checks.
        (Some(na), Some(nb)) if !is_weak_name(na) && !is_weak_name(nb) => {
            strip_clan_prefix(na).eq_ignore_ascii_case(strip_clan_prefix(nb)) || names_similar(na, nb)
        }
        _ => true,
    }
}

pub(crate) fn should_upgrade_name(old: &str, new: &str) -> bool {
    if distinct_clean_trailing_digits(old, new) {
        return false;
    }
    if is_weak_name(old) && !is_weak_name(new) {
        return true;
    }
    if is_weak_name(new) && !is_weak_name(old) {
        return false;
    }
    let old_clan = old.starts_with('[') && old.contains("] ");
    let new_clan = new.starts_with('[') && new.contains("] ");
    let old_bad = count_bad_chars(old);
    let new_bad = count_bad_chars(new);
    if !old_clan && new_clan && new_bad <= old_bad {
        return true;
    }
    let old_alnum = old.chars().filter(|c| c.is_ascii_alphanumeric()).count();
    let new_alnum = new.chars().filter(|c| c.is_ascii_alphanumeric()).count();
    if new_bad < old_bad && new_alnum + 1 >= old_alnum {
        return true;
    }
    // Avoid overwriting a clean full name just because OCR split 'm'->'rn' or doubled a letter (+1..2 chars)
    name_quality(new) >= name_quality(old) + 5
}

/// True when `new` cleanly recovers a single clipped leading letter from `old`
/// (e.g. `"ecax"` -> `"CecaX"`, `"mran4233"` -> `"Imran4233"`), while rejecting
/// icon/bracket bleed before an uppercase initial (`"BaSkan66"` -> `"QBaSkan66"`)
/// and doubled-letter OCR stutters.
fn is_clipped_edge_upgrade(old: &str, new: &str) -> bool {
    if count_bad_chars(old) > 0 || count_bad_chars(new) > 0 {
        return false;
    }
    let old_clan = old.starts_with('[') && old.contains("] ");
    let new_clan = new.starts_with('[') && new.contains("] ");
    if old_clan != new_clan {
        return false;
    }
    if old_clan && extract_clan_tag(old) != extract_clan_tag(new) {
        return false;
    }
    let old_core = strip_clan_prefix(old);
    let new_core = strip_clan_prefix(new);
    if old_core.len() < 3 || new_core.len() != old_core.len() + 1 {
        return false;
    }
    let (old_bytes, new_bytes) = (old_core.as_bytes(), new_core.as_bytes());
    let added = new_bytes[0];
    let next = old_bytes[0];
    added.is_ascii_alphabetic()
        && next.is_ascii_lowercase()
        && !added.eq_ignore_ascii_case(&next)
        && new_bytes[1..].eq_ignore_ascii_case(old_bytes)
}

fn count_bad_chars(s: &str) -> usize {
    s.chars()
        .filter(|c| !c.is_ascii_alphanumeric() && !matches!(c, '[' | ']' | ' ' | '_' | '-'))
        .count()
}

fn has_ordered_compat_pair(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let mut bi = 0usize;
    let mut matched = 0usize;
    for &ac in ab {
        while bi < bb.len() {
            let bc = bb[bi];
            bi += 1;
            if ocr_chars_compat(ac, bc) {
                matched += 1;
                if matched >= 2 {
                    return true;
                }
                break;
            }
        }
    }
    false
}

pub(crate) fn distinct_clean_trailing_digits(a: &str, b: &str) -> bool {
    if !a.trim_end().ends_with(|c: char| c.is_ascii_digit()) || !b.trim_end().ends_with(|c: char| c.is_ascii_digit()) {
        return false;
    }
    let sa = strip_clan_prefix(a).trim();
    let sb = strip_clan_prefix(b).trim();
    let pa = sa.trim_end_matches(|c: char| c.is_ascii_digit());
    let pb = sb.trim_end_matches(|c: char| c.is_ascii_digit());
    let same_prefix = !pa.is_empty()
        && !pb.is_empty()
        && (pa.eq_ignore_ascii_case(pb) || normalize_nick_core(pa) == normalize_nick_core(pb));
    same_prefix
        && sa[pa.len()..] != sb[pb.len()..]
        && count_bad_chars(pa) == 0
        && count_bad_chars(pb) == 0
}

fn conflicting_clans(a: &str, b: &str) -> bool {
    extract_clan_tag(a).zip(extract_clan_tag(b)).is_some_and(|(x, y)| {
        if x == y {
            return false;
        }
        let na = normalize_nick_core(a).replace("ij", "u");
        let nb = normalize_nick_core(b).replace("ij", "u");
        let max_core = na.len().max(nb.len());
        let core_dist = ocr_weighted_distance(&na, &nb);
        let same_or_near_core =
            na == nb || (na.len().min(nb.len()) >= 4 && core_dist <= max_core);
        let tx_raw = normalize_nick_core(&x);
        let ty_raw = normalize_nick_core(&y);
        let tx_u = tx_raw.replace("ij", "u");
        let ty_u = ty_raw.replace("ij", "u");
        let tag_dist = ocr_weighted_distance(&tx_raw, &ty_raw)
            .min(ocr_weighted_distance(&tx_u, &ty_u));
        if same_or_near_core {
            if x.replace('1', "I") == y.replace('1', "I") {
                return false;
            }
            // Allow OCR-compatible glitches inside clan tags when the bare nickname matches
            // (e.g. "[RM37]" vs "[BM37]", "[465]" vs "[1465]", "[VIT]" vs "[LVIT]", "[EUZ]" vs "[ELJZ]",
            // "[KPLI]" vs "[KPLJ]"/"[KPU]", "[00]" vs "[DD]", "[MFM]" vs "[MEM]", "[rAK]" vs "[FAK]").
            if tx_raw.len().abs_diff(ty_raw.len()) <= 1 && tag_dist <= 2 {
                return false;
            }
            // For strong >=6-char bare nicknames, tolerate up to 2 OCR tag edits (e.g. "[VJI]" vs "[LVIT]",
            // "[KPLI]" vs "[KPU]") provided the tags share >=2 ordered OCR-compatible characters.
            if na.len().min(nb.len()) >= 6
                && tx_raw.len().abs_diff(ty_raw.len()) <= 1
                && tag_dist <= 4
                && (has_ordered_compat_pair(&tx_raw, &ty_raw)
                    || has_ordered_compat_pair(&tx_u, &ty_u))
            {
                return false;
            }
        }
        // Split-bracket clan tag recovery (e.g. "[KA] Iuoftefclxfcpde" vs "[KALE] oftefctxfcpre",
        // "[SO] felujsx_Jej_" vs "[SOUL] Uisx_Jej_"): one tag is an OCR prefix of the other and the
        // missing tag suffix was glued onto the front of the shorter-tagged nickname.
        let split_tag_matches =
            |short_t: &str, long_t: &str, glued_nick: &str, clean_nick: &str| -> bool {
                if short_t.len() < 2
                    || long_t.len() <= short_t.len()
                    || clean_nick.len() < 5
                    || glued_nick.len() <= clean_nick.len()
                {
                    return false;
                }
                let extra = glued_nick.len() - clean_nick.len();
                if !(1..=4).contains(&extra) {
                    return false;
                }
                if ocr_weighted_distance(&long_t[..short_t.len()], short_t) > 1 {
                    return false;
                }
                let rem_tag = &long_t[short_t.len()..];
                let (glued_prefix, tail) = glued_nick.split_at(extra);
                ocr_weighted_distance(glued_prefix, rem_tag) <= 3
                    && ocr_weighted_distance(tail, clean_nick) <= clean_nick.len()
            };
        if split_tag_matches(&tx_raw, &ty_raw, &na, &nb)
            || split_tag_matches(&ty_raw, &tx_raw, &nb, &na)
        {
            return false;
        }
        true
    })
}

fn matches_noisy_roster_name(name: &str, nick: &str) -> bool {
    if distinct_clean_trailing_digits(name, nick) || conflicting_clans(name, nick) {
        return false;
    }
    let (x, y) = (normalize_nick_core(name), normalize_nick_core(nick));
    // A close spelling alone can repair an impossible badge, never a plausible rival.
    if x.len().min(y.len()) >= 12 && x.len().abs_diff(y.len()) <= 1
        && ocr_weighted_distance(&x, &y) <= 4
    {
        return true;
    }
    let Some((a, b)) = extract_clan_tag(name).zip(extract_clan_tag(nick)) else { return false };
    let (a, b) = (normalize_nick_core(&a), normalize_nick_core(&b));
    // One visually confusable letter with the same tag, or a clipped
    // closing bracket spilling into a long HUD nickname.
    (a == b && x.len() >= 6 && x.len() == y.len() && ocr_weighted_distance(&x, &y) <= 1)
        || (x.len() >= 12 && a.len() == b.len() + 1 && a.starts_with(&b)
            && y.strip_suffix(&x).is_some_and(|prefix| (1..=2).contains(&prefix.len())))
}

fn matches_roster_badge(name: &str, nick: &str) -> bool {
    if name.starts_with("Player#") || nick.starts_with("Player#")
        || distinct_clean_trailing_digits(name, nick) || conflicting_clans(name, nick)
    {
        return false;
    }
    let core = normalize_nick_core(name);
    let key = normalize_nick_core(nick);
    let (long, short, raw, other) = if core.len() > key.len() {
        (&core, &key, name, nick)
    } else {
        (&key, &core, nick, name)
    };
    if short.len() < 4 {
        return false;
    }
    if core == key {
        return true;
    }
    // Across plausible badges, a fuzzy long nick needs a matching clan
    // and a single visually confusable letter.
    let extra = long.len() - short.len();
    if short.len() >= 12 && extra == 0 && ocr_weighted_distance(long, short) == 1
        && extract_clan_tag(name).zip(extract_clan_tag(nick))
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(&b))
    {
        return true;
    }
    // Either HUD or feed can glue the clan tag to the name and read brackets as I/l/1.
    if extra == 1 && other.starts_with('[') && !other.contains(']') && long.starts_with('i') {
        // Both closing brackets were read as I. Require a matching tag before
        // tolerating any OCR errors in the remaining nickname.
        return (3..=6).any(|end| {
            short.len() >= end + 12 && short.as_bytes()[end - 1] == b'i'
                && long[1..=end] == short[..end]
                && ocr_weighted_distance(&long[end + 1..], &short[end..]) <= 4
        });
    }
    if !(2..=7).contains(&extra) || raw.contains(']') {
        return false;
    }
    let (prefix, tail) = long.split_at(extra);
    let raw_opens = raw.starts_with(['[', '(']);
    let glued = extra >= 4
        && prefix.starts_with('i')
        && matches!(prefix.as_bytes().last(), Some(b'i' | b'j'));
    if !raw_opens && !glued {
        return false;
    }
    if let Some(tag) = extract_clan_tag(other) {
        let norm_tag = normalize_nick_core(&tag);
        let mut tag_ok = prefix.contains(&norm_tag);
        if !tag_ok && tail == short && short.len() >= 5 {
            // Allow 1 OCR char glitch inside a glued clan tag (e.g. "[A1]" -> "[Atl" / "IAtJ")
            // when the core nickname tail matches verbatim.
            let stripped = if glued {
                &prefix[1..prefix.len() - 1]
            } else if prefix.len() == norm_tag.len() + 1
                && matches!(prefix.as_bytes().last(), Some(b'i' | b'j'))
            {
                &prefix[..norm_tag.len()]
            } else {
                prefix
            };
            tag_ok = stripped.len() == norm_tag.len()
                && ocr_weighted_distance(stripped, &norm_tag) <= 2;
        }
        if !tag_ok {
            return false;
        }
        return tail == short || (short.len() >= 12 && ocr_weighted_distance(tail, short) <= 4);
    }
    tail == short
}

/// Compare nickname cores with OCR tolerance, respecting two legible clan tags.
pub fn names_similar(a: &str, b: &str) -> bool {
    if a.starts_with("Player#") || b.starts_with("Player#") {
        return false;
    }
    if distinct_clean_trailing_digits(a, b) || conflicting_clans(a, b) {
        return false;
    }
    let na = normalize_nick_core(a);
    let nb = normalize_nick_core(b);
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    if na == nb {
        return true;
    }
    if na.len() >= 4 && nb.len() >= 4 && (na.contains(&nb) || nb.contains(&na)) {
        return true;
    }
    let max_len = na.len().max(nb.len());
    let dist2x = ocr_weighted_distance(&na, &nb);
    // Proportional OCR-weighted tolerance (~33% of max length, capped at 5 normal edits = 10 half-points):
    // tolerates condensed-font OCR glitches (rn<->m, e<->c, stuttered letters) without merging distinct players!
    let limit2x = if max_len >= 4 {
        (max_len / 3).clamp(1, 5) * 2
    } else {
        0
    };
    if dist2x <= limit2x {
        return true;
    }
    // Glued clan-tag suffix match: if OCR glued a 2..7 char clan tag onto the front of a nickname
    // (e.g. "ivippiayerone" vs "playerone"), compare the FULL shorter name against the suffix of the longer one.
    // This avoids falsely merging two distinct same-length players who merely share a suffix like "Gaming"/"TTV"!
    let (shorter, longer) = if na.len() <= nb.len() {
        (na.as_str(), nb.as_str())
    } else {
        (nb.as_str(), na.as_str())
    };
    let len_diff = longer.len() - shorter.len();
    if shorter.len() >= 5 && (2..=7).contains(&len_diff) {
        let tail_limit2x = (shorter.len() / 3).clamp(1, 4) * 2;
        let base_off = longer.len() - shorter.len();
        for delta in [0isize, -1, 1] {
            let off = base_off as isize + delta;
            if off >= 2 && (off as usize) < longer.len() {
                let tail = &longer[off as usize..];
                if ocr_weighted_distance(shorter, tail) <= tail_limit2x {
                    return true;
                }
            }
        }
    }
    false
}

/// Relaxed visual similarity used ONLY when victim team, exact victim-strip pixel width (+-6px),
/// attacker consistency, and killfeed timing all already confirm the same single on-screen row.
fn names_loosely_related(a: &str, b: &str) -> bool {
    if distinct_clean_trailing_digits(a, b) {
        return false;
    }
    if names_similar(a, b) {
        return true;
    }
    let na = normalize_nick_core(a);
    let nb = normalize_nick_core(b);
    if na.len() < 3 || nb.len() < 3 {
        return false;
    }
    let max_len = na.len().max(nb.len());
    let dist2x = ocr_weighted_distance(&na, &nb);
    let has_anchor = ocr_chars_compat(na.as_bytes()[0], nb.as_bytes()[0])
        || ocr_chars_compat(*na.as_bytes().last().unwrap(), *nb.as_bytes().last().unwrap())
        || has_shared_trigram(&na, &nb);
    if has_anchor && dist2x <= max_len {
        return true;
    }
    // Same-row middle-dropped OCR garble (e.g. "Sjrgos" vs "Sjhocbrrds"): both 2-char start
    // AND trailing edge anchor match on identical pixel width.
    let (_, s2, e1, _) = edge_anchors_compat(&na, &nb);
    if s2 && e1 && na.len().min(nb.len()) >= 4 && dist2x <= max_len + 4 {
        return true;
    }
    let (shorter, longer) = if na.len() <= nb.len() {
        (na.as_str(), nb.as_str())
    } else {
        (nb.as_str(), na.as_str())
    };
    let len_diff = longer.len() - shorter.len();
    if shorter.len() >= 5 && (2..=7).contains(&len_diff) {
        let tail = &longer[longer.len() - shorter.len()..];
        if ocr_weighted_distance(shorter, tail) <= shorter.len() {
            return true;
        }
    }
    false
}

fn has_shared_trigram(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() < 3 || bb.len() < 3 {
        return false;
    }
    for win in ab.windows(3) {
        if bb.windows(3).any(|w| w == win) {
            return true;
        }
    }
    false
}

pub(crate) fn strip_clan_prefix(s: &str) -> &str {
    let trimmed = s.trim();
    if let Some(first) = trimmed.chars().next() {
        if matches!(first, '[' | '(') {
            let rest = &trimmed[first.len_utf8()..];
            if let Some((before, after)) = rest.split_once(']') {
                // Handle OCR-split clan tag like "[TO] MO]BJCXJYJOBF" where a second ']' closes the real tag
                if let Some((mid, tail)) = after.split_once(']') {
                    let mid_t = mid.trim();
                    if before.trim().len() <= 3
                        && (1..=3).contains(&mid_t.len())
                        && mid_t.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                        && tail.trim().chars().filter(|c| c.is_ascii_alphanumeric()).count() >= 3
                    {
                        return strip_stray_leading_token(tail.trim());
                    }
                }
                return strip_stray_leading_token(after.trim());
            }
            // Fallback when closing ']' was misread as '/', ')', '!', '|' after a 2..=5 char tag
            for (byte_idx, ch) in rest.char_indices() {
                if byte_idx > 7 {
                    break;
                }
                if byte_idx >= 2 && matches!(ch, '/' | ')' | '!' | '|') {
                    let after = rest[byte_idx + ch.len_utf8()..].trim();
                    if after.chars().filter(|c| c.is_ascii_alphanumeric()).count() >= 3 {
                        return strip_stray_leading_token(after);
                    }
                }
            }
            return trimmed;
        }
    }
    if let Some((_, after)) = trimmed.split_once(' ') {
        if after.trim().chars().filter(|c| c.is_ascii_alphanumeric()).count() >= 3 {
            return strip_stray_leading_token(after.trim());
        }
    }
    trimmed
}

fn strip_stray_leading_token(s: &str) -> &str {
    if let Some((tok, rest)) = s.split_once(' ') {
        if tok.len() == 1
            && matches!(tok.as_bytes()[0], b'I' | b'l' | b'|' | b'!' | b'1' | b']')
            && rest.trim().len() >= 3
        {
            return rest.trim();
        }
    }
    s
}

pub fn normalize_nick_core(s: &str) -> String {
    let base = strip_clan_prefix(s);
    let mut mapped = String::with_capacity(base.len());
    for ch in base.chars() {
        let c = match ch {
            'ä' | 'á' | 'à' | 'â' | 'Ä' | 'Á' | 'À' | 'Â' => 'a',
            'ö' | 'ó' | 'ò' | 'ô' | 'Ö' | 'Ó' | 'Ò' | 'Ô' => 'o',
            'ü' | 'ú' | 'ù' | 'û' | 'Ü' | 'Ú' | 'Ù' | 'Û' => 'u',
            'ë' | 'é' | 'è' | 'ê' | 'Ë' | 'É' | 'È' | 'Ê' => 'e',
            'ï' | 'í' | 'ì' | 'î' | 'Ï' | 'Í' | 'Ì' | 'Î' => 'i',
            'ß' => 'b',
            other if other.is_ascii_alphanumeric() => other.to_ascii_lowercase(),
            _ => continue,
        };
        let norm = match c {
            '1' | 'l' | 'i' => 'i',
            '0' | 'o' => 'o',
            'q' => 'g',
            other => other,
        };
        mapped.push(norm);
    }
    // Classic condensed-font OCR visual ligatures: "rn" <-> "m", "vv" <-> "w"
    mapped.replace("rn", "m").replace("vv", "w")
}

fn ocr_chars_compat(a: u8, b: u8) -> bool {
    if a == b {
        return true;
    }
    let (x, y) = if a < b { (a, b) } else { (b, a) };
    matches!(
        (x, y),
        (b'c', b'e')
            | (b'c', b'o')
            | (b'e', b'o')
            | (b'e', b'f')
            | (b'm', b'n')
            | (b'u', b'v')
            | (b'n', b'u')
            | (b'h', b'n')
            | (b'f', b'r')
            | (b'f', b't')
            | (b'r', b't')
            | (b'i', b'j')
            | (b'i', b't')
            | (b'v', b'y')
            | (b'5', b's')
            | (b'8', b'b')
            | (b'6', b'b')
            | (b'2', b'z')
            | (b'9', b'g')
            | (b'4', b'a')
            | (b'3', b'e')
            | (b'3', b'b')
            | (b'd', b'o')
            | (b'k', b'x')
    )
}

/// 2x-scaled edit distance: normal insert/delete/sub = 2, visually confusable condensed-font pair = 1,
/// and extra stuttered duplicate character (e.g. "tt" vs "t") = 1.
pub(crate) fn ocr_weighted_distance(a: &str, b: &str) -> usize {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let m = bb.len();
    if m < 64 {
        let mut prev = [0usize; 64];
        let mut curr = [0usize; 64];
        for j in 1..=m {
            let ins_cost = if j >= 2 && bb[j - 1] == bb[j - 2] { 1 } else { 2 };
            prev[j] = prev[j - 1] + ins_cost;
        }
        for i in 1..=ab.len() {
            let del_cost = if i >= 2 && ab[i - 1] == ab[i - 2] { 1 } else { 2 };
            curr[0] = prev[0] + del_cost;
            for j in 1..=m {
                let ins_cost = if j >= 2 && bb[j - 1] == bb[j - 2] { 1 } else { 2 };
                let sub_cost = if ab[i - 1] == bb[j - 1] {
                    0
                } else if ocr_chars_compat(ab[i - 1], bb[j - 1]) {
                    1
                } else {
                    2
                };
                curr[j] = (prev[j] + del_cost)
                    .min(curr[j - 1] + ins_cost)
                    .min(prev[j - 1] + sub_cost);
            }
            std::mem::swap(&mut prev, &mut curr);
        }
        return prev[m];
    }
    let mut prev = vec![0usize; m + 1];
    for j in 1..=m {
        let ins_cost = if j >= 2 && bb[j - 1] == bb[j - 2] { 1 } else { 2 };
        prev[j] = prev[j - 1] + ins_cost;
    }
    let mut curr = vec![0usize; m + 1];
    for i in 1..=ab.len() {
        let del_cost = if i >= 2 && ab[i - 1] == ab[i - 2] { 1 } else { 2 };
        curr[0] = prev[0] + del_cost;
        for j in 1..=m {
            let ins_cost = if j >= 2 && bb[j - 1] == bb[j - 2] { 1 } else { 2 };
            let sub_cost = if ab[i - 1] == bb[j - 1] {
                0
            } else if ocr_chars_compat(ab[i - 1], bb[j - 1]) {
                1
            } else {
                2
            };
            curr[j] = (prev[j] + del_cost)
                .min(curr[j - 1] + ins_cost)
                .min(prev[j - 1] + sub_cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[m]
}

fn is_good_squad_name(s: &str) -> bool {
    if is_weak_name(s) || count_bad_chars(s) > 0 {
        return false;
    }
    let core = normalize_nick_core(s);
    if core.len() < 3 {
        return false;
    }
    let has_clan = s.starts_with('[') && s.contains("] ");
    if !has_clan
        && s.len() <= 5
        && s.chars().all(|c| c.is_ascii_uppercase() || matches!(c, '[' | ']'))
    {
        return false;
    }
    has_clan || core.len() >= 4 || (core.len() == 3 && !s.chars().all(|c| c.is_ascii_uppercase()))
}

pub(crate) fn name_quality(s: &str) -> usize {
    if s.starts_with("Player#") {
        return 1;
    }
    let alnum = s.chars().filter(|c| c.is_ascii_alphanumeric()).count();
    let has_clean_clan = s.starts_with('[') && s.contains("] ");
    let bad = count_bad_chars(s);
    (alnum * 2 + if has_clean_clan { 6 } else { 0 }).saturating_sub(bad * 3)
}

fn is_better_nick(old: &str, new: &str) -> bool {
    (!is_weak_name(new) || is_weak_name(old))
        && ((is_weak_name(old) && !is_weak_name(new)) || name_quality(new) > name_quality(old))
}

fn record_vote(votes: &mut Vec<(String, u32)>, name: &str) {
    if let Some((_, count)) = votes.iter_mut().find(|(s, _)| s == name) {
        *count = count.saturating_add(1);
    } else {
        votes.push((name.to_string(), 1));
    }
}

fn can_consensus_replace(old: &str, new: &str) -> bool {
    if new.is_empty() || new.starts_with("Player#") || distinct_clean_trailing_digits(old, new) {
        return false;
    }
    if is_weak_name(new) && !is_weak_name(old) {
        return false;
    }
    if !is_weak_name(old) && count_bad_chars(new) > count_bad_chars(old) {
        return false;
    }
    let old_clan = old.starts_with('[') && old.contains("] ");
    let new_clan = new.starts_with('[') && new.contains("] ");
    if old_clan && !new_clan && !is_weak_name(old) {
        return false;
    }
    true
}

/// Resolves the best nickname from weighted OCR observations using vote consensus and
/// per-character majority voting when >= 3 clean observations share the dominant length.
pub(crate) fn resolve_name_consensus(votes: &[(String, u32)]) -> Option<String> {
    let valid: Vec<(&str, u32)> = votes
        .iter()
        .filter(|(s, c)| *c > 0 && !s.is_empty() && !s.starts_with("Player#"))
        .map(|(s, c)| (s.as_str(), *c))
        .collect();
    if valid.is_empty() {
        return None;
    }

    let has_non_weak = valid.iter().any(|(s, _)| !is_weak_name(s));
    let pool: Vec<(&str, u32)> = if has_non_weak {
        valid.into_iter().filter(|(s, _)| !is_weak_name(s)).collect()
    } else {
        valid
    };

    let has_clean = pool.iter().any(|(s, _)| count_bad_chars(s) == 0);
    let clean_pool: Vec<(&str, u32)> = if has_clean {
        pool.into_iter()
            .filter(|(s, _)| count_bad_chars(s) == 0)
            .collect()
    } else {
        pool
    };

    let total_votes: u32 = clean_pool.iter().map(|(_, c)| *c).sum();

    // Per-character majority voting when >= 3 clean observations share the dominant char length:
    // reconstructs the true nickname even when each sample has a 1-char OCR typo at a different index.
    if total_votes >= 3 {
        let mut len_groups: BTreeMap<usize, (u32, u32, usize)> = BTreeMap::new();
        for &(s, c) in &clean_pool {
            let clen = s.chars().count();
            let q = name_quality(s);
            let entry = len_groups.entry(clen).or_insert((0, 0, 0));
            entry.0 = entry.0.saturating_add(c);
            entry.1 = entry.1.max(c);
            entry.2 = entry.2.max(q);
        }
        if let Some((dom_len, (dom_votes, _, _))) =
            len_groups.into_iter().max_by_key(|(_, v)| *v)
        {
            if dom_len >= 3 && dom_votes >= 3 && dom_votes * 2 >= total_votes {
                let same_len: Vec<(Vec<char>, u32, usize)> = clean_pool
                    .iter()
                    .filter(|(s, _)| s.chars().count() == dom_len)
                    .map(|(s, c)| (s.chars().collect(), *c, name_quality(s)))
                    .collect();
                let fallback = same_len
                    .iter()
                    .max_by_key(|(_, c, q)| (*c, *q))
                    .unwrap();
                let mut built = String::with_capacity(dom_len);
                for pos in 0..dom_len {
                    let mut char_counts: Vec<(char, u32)> = Vec::new();
                    for (chars, c, _) in &same_len {
                        let ch = chars[pos];
                        if let Some((_, cnt)) = char_counts.iter_mut().find(|(x, _)| *x == ch) {
                            *cnt = cnt.saturating_add(*c);
                        } else {
                            char_counts.push((ch, *c));
                        }
                    }
                    let max_c = char_counts.iter().map(|(_, c)| *c).max().unwrap_or(0);
                    let winners: Vec<char> = char_counts
                        .iter()
                        .filter(|(_, c)| *c == max_c)
                        .map(|(ch, _)| *ch)
                        .collect();
                    let chosen = if winners.len() == 1 {
                        winners[0]
                    } else if winners.contains(&fallback.0[pos]) {
                        fallback.0[pos]
                    } else {
                        winners[0]
                    };
                    built.push(chosen);
                }
                let balanced_brackets = built.chars().filter(|&c| c == '[').count()
                    == built.chars().filter(|&c| c == ']').count();
                let fb_str: String = fallback.0.iter().collect();
                if balanced_brackets
                    && !is_weak_name(&built)
                    && count_bad_chars(&built) <= count_bad_chars(&fb_str)
                {
                    let built_has_clan = (built.starts_with('[') && built.contains("] "))
                        || extract_clan_tag(&built).is_some()
                        || built.contains(' ');
                    if !built_has_clan {
                        let built_core = normalize_nick_core(&built);
                        if let Some((clan_cand, _)) = clean_pool
                            .iter()
                            .filter(|(s, c)| {
                                s.starts_with('[')
                                    && s.contains("] ")
                                    && *c * 2 >= dom_votes
                                    && names_similar(s, &built)
                                    && normalize_nick_core(strip_clan_prefix(s)) == built_core
                            })
                            .max_by_key(|(s, c)| (*c, name_quality(s)))
                        {
                            if let Some((tag, _)) = clan_cand.split_once("] ") {
                                return Some(format!("{tag}] {built}"));
                            }
                        }
                    }
                    return Some(built);
                }
            }
        }
    }

    // General vote-weighted selection (preserves clean clan tags and first-read stability on ties)
    let score_cand = |s: &str, count: u32| -> i32 {
        let has_clan = s.starts_with('[') && s.contains("] ");
        (count as i32) * 20 + if has_clan { 14 } else { 0 } - (count_bad_chars(s) as i32) * 15
    };
    let mut best_s = clean_pool[0].0;
    let mut best_sc = score_cand(clean_pool[0].0, clean_pool[0].1);
    for &(s, c) in clean_pool.iter().skip(1) {
        let sc = score_cand(s, c);
        if sc > best_sc
            || (sc == best_sc
                && (should_upgrade_name(best_s, s) || is_clipped_edge_upgrade(best_s, s)))
        {
            best_s = s;
            best_sc = sc;
        }
    }
    Some(best_s.to_string())
}

fn extract_clan_tag(s: &str) -> Option<String> {
    let trimmed = s.trim();
    let rest = trimmed.strip_prefix('[')?;
    let (tag, after) = rest.split_once(']')?;
    let clean = tag.trim();
    if let Some((mid, tail)) = after.split_once(']') {
        let mid_t = mid.trim();
        if clean.len() <= 3
            && (1..=3).contains(&mid_t.len())
            && clean.bytes().all(|b| b.is_ascii_alphanumeric())
            && mid_t.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            && !tail.trim().is_empty()
        {
            let combined = format!("{clean}{mid_t}");
            if (2..=5).contains(&combined.len()) {
                return Some(combined.to_ascii_uppercase());
            }
        }
    }
    if (2..=5).contains(&clean.len())
        && clean.bytes().all(|b| b.is_ascii_alphanumeric())
        && !after.trim().is_empty()
    {
        Some(clean.to_ascii_uppercase())
    } else {
        None
    }
}

fn median_width(widths: &[u16]) -> Option<u16> {
    if widths.is_empty() {
        return None;
    }
    let mut sorted: Vec<u16> = widths.iter().copied().filter(|&w| w > 0).collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_unstable();
    Some(sorted[sorted.len() / 2])
}

fn edge_anchors_compat(a: &str, b: &str) -> (bool, bool, bool, bool) {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.is_empty() || bb.is_empty() {
        return (false, false, false, false);
    }
    let s1 = ocr_chars_compat(ab[0], bb[0]);
    let s2 = s1 && ab.len() >= 2 && bb.len() >= 2 && ocr_chars_compat(ab[1], bb[1]);
    let e1 = ocr_chars_compat(ab[ab.len() - 1], bb[bb.len() - 1]);
    let e2 = e1
        && ab.len() >= 2
        && bb.len() >= 2
        && ocr_chars_compat(ab[ab.len() - 2], bb[bb.len() - 2]);
    (s1, s2, e1, e2)
}

fn should_canonicalize_event_name(orig: &str, canonical: &str, upgrade_placeholders: bool) -> bool {
    if canonical.is_empty() || canonical.starts_with("Player#") || orig == canonical {
        return false;
    }
    if orig.starts_with("Player#") {
        return upgrade_placeholders;
    }
    names_similar(orig, canonical)
        || names_loosely_related(orig, canonical)
        || is_weak_name(orig)
        || count_bad_chars(orig) > 0
}

pub(crate) fn match_id_hamming(a: &str, b: &str) -> usize {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let common = ab.len().min(bb.len());
    let mut diff = ab.len().abs_diff(bb.len());
    for i in 0..common {
        if ab[i] != bb[i] {
            diff += 1;
        }
    }
    diff
}

pub(crate) fn is_cause_only_weapon(name: Option<&str>) -> bool {
    matches!(
        name,
        Some("Bluezone" | "Redzone" | "Blackzone" | "Fall" | "Drown" | "Train" | "Ferry")
    )
}

fn can_replace_weapon(
    weapon: Option<&str>, attacker: Option<&str>, score: f32, hits: u32, clean: bool, row: &ParsedRow,
) -> bool {
    let margin = if hits >= 3 { 0.12 } else { 0.05 };
    // A score advantage alone cannot turn a player kill into an environmental death, or vice versa.
    if row.is_cause_only {
        if is_cause_only_weapon(weapon) {
            return row.weapon_score >= score + margin;
        }
        return (weapon.is_none() && attacker.is_none())
            || (row.weapon_score >= 0.75 && is_phantom_cause_attacker(attacker));
    }
    weapon.is_none() || (!is_cause_only_weapon(weapon)
        && (!is_degraded_row(row) || !clean) && row.weapon_score >= score + margin)
}

fn is_phantom_cause_attacker(name: Option<&str>) -> bool {
    let Some(n) = name else {
        return true;
    };
    is_weak_name(n)
        || count_bad_chars(n) > 0
        || matches!(n.to_ascii_lowercase().as_str(), "zone" | "playzone" | "bluezone" | "redzone" | "blackzone")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(
        atk_team: Option<u8>,
        atk_name: Option<&str>,
        vic_team: u8,
        vic_name: &str,
        action: StatusKind,
        weapon: Option<&str>,
    ) -> ParsedRow {
        ParsedRow {
            row_slot: 0,
            attacker_color: None,
            victim_color: [0; 3],
            attacker_team: atk_team,
            attacker_name: atk_name.map(|s| s.to_string()),
            victim_team: vic_team,
            victim_name: vic_name.to_string(),
            action,
            headshot: false,
            weapon_name: weapon.map(|s| s.to_string()),
            weapon_icon: None,
            weapon_score: if weapon.is_some() { 0.80 } else { 0.0 },
            is_cause_only: false,
            attacker_width_px: 0,
            victim_width_px: 0,
            consensus_verified: false,
            cached_attack: false,
        }
    }

    #[test]
    fn badge_colors_follow_confirmed_teams_and_stay_with_the_match() {
        let mut t = MatchTracker::new(2);
        let mut hit = row(Some(7), Some("Birch"), 9, "Pine", StatusKind::Kill, Some("M416"));
        hit.attacker_color = Some([40, 90, 175]);
        hit.victim_color = [215, 72, 48];
        t.ingest_frame(std::slice::from_ref(&hit), 1000);
        assert!(t.team_colors.is_empty());
        t.ingest_frame(std::slice::from_ref(&hit), 1250);
        hit.victim_color = [100, 48, 36];
        t.ingest_frame(&[hit], 1500);
        assert_eq!(t.team_colors[&7], [40, 90, 175]);
        assert_eq!(t.team_colors[&9], [215, 72, 48]);
        let state = serde_json::to_string(&SessionState::from_tracker(&t)).unwrap();
        let mut resumed = MatchTracker::new(2);
        resumed.restore_from_session(&serde_json::from_str(&state).unwrap());
        assert_eq!(resumed.team_colors, t.team_colors);
        resumed.reset();
        assert!(resumed.team_colors.is_empty());
    }

    fn sightings(t: &MatchTracker) -> Vec<EnemySighting> {
        let (cards, events, slots) = t.canonical_cards_with_slots(t.events_for_cards(), true, None);
        t.enemy_evidence(&cards, &events, &slots).and_then(|e| e.sightings).unwrap_or_default()
    }

    fn attackers(t: &MatchTracker) -> Vec<u8> {
        let mut teams: Vec<_> = sightings(t).into_iter().filter(|s| !s.victim).map(|a| a.team).collect();
        teams.sort_unstable();
        teams.dedup();
        teams
    }

    fn feed_attackers(t: &MatchTracker) -> Vec<u8> {
        let mut teams: Vec<_> = sightings(t)
            .into_iter()
            .filter(|s| !s.victim && s.in_feed)
            .map(|a| a.team)
            .collect();
        teams.sort_unstable();
        teams.dedup();
        teams
    }

    #[test]
    fn provisional_target_survives_badge_binding_and_short_name_finish() {
        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(0, "CedarWolf".into()), (1, "[GL] Fox".into())]);
        t.observe_hud(Some(3), None, 0);
        t.observe_hud(Some(3), None, 1200);
        let hit = row(Some(35), None, 87, "[GL] Fox", StatusKind::Knock, Some("M416"));
        for at in [1500, 1750, 2000, 2250] {
            t.ingest_capture(std::slice::from_ref(&hit), &[(0, 35, 87)], at);
            if at >= 2000 { assert_eq!(attackers(&t), [35]); }
        }
        assert_eq!(t.my_team_id, None);
        let death = row(Some(35), Some("SilverBirch"), 37, "[GL] Fox", StatusKind::Kill, Some("AKM"));
        for at in [3750, 4000] { t.ingest_frame(std::slice::from_ref(&death), at); }
        assert_eq!(t.my_team_id, Some(37));
        assert_eq!(t.events[1].action, "finish");
        let (cards, events, slots) = t.canonical_cards_with_slots(t.events_for_cards(), true, None);
        assert!(events.iter().all(|e| e.victim_team == 37));
        assert_eq!(cards.iter().find(|c| c.is_mine).unwrap().dead_count, 1);
        assert_eq!(t.enemy_evidence(&cards, &events, &slots).unwrap().cap, 2);
        // A later misread of the same target under #87 must not add another knock.
        assert!(t.impossible_knock(&hit, 5000, false));
    }

    #[test]
    fn short_name_death_stays_on_our_squad_when_a_teammate_identifies_it() {
        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(0, "CedarWolf".into()), (1, "[GL] Fox".into())]);
        let death = row(Some(35), Some("Spruce"), 87, "[GL] Fox", StatusKind::Kill, Some("M416"));
        let bind = row(Some(37), Some("CedarWolf"), 12, "AmberFinch", StatusKind::Kill, Some("AKM"));
        for (ms, r) in [(1000, death), (4000, bind)] {
            t.ingest_frame(std::slice::from_ref(&r), ms);
            t.ingest_frame(&[r], ms + 250);
            let cards = t.build_teams(ms + 250);
            assert_eq!(cards.iter().find(|c| c.is_mine).unwrap().dead_count, 1);
            assert!(!cards.iter().any(|c| c.id == 87));
        }
        assert_eq!(t.my_team_id, Some(37));
    }

    #[test]
    fn anonymous_knock_does_not_pick_a_player_from_a_full_duo() {
        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(0, "CedarWolf".into()), (1, "AmberFinch".into())]);
        t.my_team_id = Some(37);
        let outgoing = row(Some(37), None, 8, "SilverBirch", StatusKind::Knock, Some("AKM"));
        let incoming = row(Some(35), Some("PineTree"), 37, "Player#37", StatusKind::Knock, Some("M416"));
        for (ms, r) in [(1000, outgoing), (4000, incoming)] {
            for i in 0..4 { t.ingest_frame(std::slice::from_ref(&r), ms + i * 250); }
        }
        let (cards, events) = t.build_teams_and_canonical_events(true);
        let mine = cards.iter().find(|c| c.is_mine).unwrap();
        assert_eq!(mine.knocked_count, 1);
        assert!(mine.players.iter().all(|p| p.knocks == 0 && p.weapon.is_none() && p.status == "alive"));
        assert_eq!(events[1].victim_name, "Player#37");
        assert_eq!(t.build_teams(50000).iter().find(|c| c.is_mine).unwrap().knocked_count, 0);
    }

    #[test]
    fn squad_knock_confirms_a_team_without_assigning_names_or_reusing_a_lingering_row() {
        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(0, "CedarWolf".into()), (1, "BlueHeron".into())]);
        t.my_team_id = Some(37);
        t.observe_hud(Some(3), None, 0);
        t.observe_hud(Some(3), None, 1200);
        let badges = [(0, 35, 37), (1, 35, 37), (2, 7, 9), (3, 37, 37)];
        assert!(!t.ingest_capture(&[], &badges, 1500));
        assert!(!t.ingest_capture(&[], &badges, 1750));
        assert!(attackers(&t).is_empty());
        assert!(t.ingest_capture(&[], &badges, 2000));
        assert_eq!(attackers(&t), vec![35]);
        assert!(t.events.is_empty());
        t.observe_hud(Some(2), None, 2400);
        t.observe_hud(Some(2), None, 3600);
        for at in [3700, 3950, 4200] {
            t.ingest_capture(&[], &badges, at);
        }
        assert!(attackers(&t).is_empty());
        for at in [6500, 6750, 7000] {
            t.ingest_capture(&[], &badges, at);
        }
        assert!(attackers(&t).is_empty());
        t.observe_hud(Some(2), None, 7100);
        for at in [9500, 9750, 10000] {
            t.ingest_capture(&[], &badges, at);
        }
        assert_eq!(attackers(&t), vec![35]);
        for at in [10250, 10500] {
            t.ingest_capture(&[], &[(0, 33, 37), (1, 33, 37)], at);
            assert_eq!(attackers(&t), [35]);
        }
        t.ingest_capture(&[], &[(0, 33, 37), (1, 33, 37)], 10750);
        assert_eq!(attackers(&t), [33]);
        t.observe_hud(None, None, 11500);
        assert!(attackers(&t).is_empty());
    }

    #[test]
    fn corrected_squad_knock_has_one_attacker_in_alive_and_archive() {
        use crate::match_store::{build_match_record, merge_archive_records};
        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(0, "BlueHeron".into()), (1, "CedarWolf".into())]);
        t.observe_hud(Some(3), None, 0);
        t.observe_hud(Some(3), None, 1200);
        let mut hit = row(Some(33), Some("SilverFox"), 37, "BlueHeron", StatusKind::Knock, Some("M416"));
        t.my_team_id = Some(37);
        for at in [1500, 1750, 2000] {
            t.ingest_capture(std::slice::from_ref(&hit), &[(0, 33, 37)], at);
        }
        let older = build_match_record(&t, 2000, None);
        assert_eq!(attackers(&t), [33]);
        hit.attacker_team = Some(35);
        for at in [2250, 2500, 2750, 3000, 3250] {
            t.ingest_capture(std::slice::from_ref(&hit), &[(0, 35, 37)], at);
            assert_eq!(attackers(&t), [t.events[0].attacker_team.unwrap()]);
        }
        let newer = build_match_record(&t, 3250, None);
        let merged = merge_archive_records(&older, &newer);
        assert_eq!(merged.events.len(), 1);
        assert_eq!(merged.events[0].attacker_team, Some(35));
        assert!(!merged.teams.iter().any(|team| team.id == 33));

        // A later badge-only sighting of #33 needs its own three frames.
        t.ingest_capture(&[], &[(0, 33, 37)], 7000);
        t.ingest_capture(&[], &[(0, 33, 37)], 7250);
        assert_eq!(attackers(&t), [35]);
        t.ingest_capture(&[], &[(0, 33, 37)], 7500);
        assert_eq!(attackers(&t), [33, 35]);
    }

    #[test]
    fn a_badge_only_knock_acquires_one_journal_identity() {
        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(0, "CedarWolf".into()), (1, "BlueHeron".into())]);
        t.my_team_id = Some(37);
        t.observe_hud(Some(3), None, 0);
        t.observe_hud(Some(3), None, 1200);
        let blurred = row(Some(33), None, 37, "Player#37", StatusKind::Knock, Some("M416"));
        for at in [1250, 1500, 1750, 2000] {
            t.ingest_capture(std::slice::from_ref(&blurred), &[(0, 33, 37)], at);
        }
        assert!(t.events.is_empty());
        assert_eq!(attackers(&t), [33]);
        let hit = row(Some(35), Some("SilverFox"), 37, "BlueHeron", StatusKind::Knock, Some("M416"));
        for at in [2250, 2500] {
            t.ingest_capture(std::slice::from_ref(&hit), &[(0, 35, 37)], at);
        }
        assert_eq!(t.events.len(), 1);
        assert_eq!(attackers(&t), [35]);
        // The name can disappear again while the same row remains on screen.
        for at in [2750, 3000, 3250] {
            t.ingest_capture(&[], &[(0, 35, 37)], at);
        }
        assert_eq!(sightings(&t).len(), 1);
    }

    #[test]
    fn badge_confirmation_and_late_attacker_share_one_knock() {
        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(0, "CedarWolf".into()), (1, "BlueHeron".into())]);
        t.my_team_id = Some(37);
        t.observe_hud(Some(3), None, 0);
        t.observe_hud(Some(3), None, 1200);
        let mut blurred = row(Some(33), None, 37, "BlueHeron", StatusKind::Knock, None);
        for at in [1500, 1750, 2000] {
            t.ingest_capture(std::slice::from_ref(&blurred), &[(0, 33, 37)], at);
        }
        let clear = row(Some(35), Some("SilverFox"), 37, "BlueHeron", StatusKind::Knock, Some("M416"));
        for at in [2250, 2500] {
            t.ingest_capture(std::slice::from_ref(&clear), &[(0, 35, 37)], at);
        }
        assert_eq!(t.events.len(), 1);
        assert_eq!((t.events[0].at_ms, t.events[0].attacker_team), (1500, Some(35)));
        assert_eq!(attackers(&t), [35]);

        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(0, "CedarWolf".into()), (1, "BlueHeron".into())]);
        t.my_team_id = Some(37);
        t.observe_hud(Some(3), None, 0);
        t.observe_hud(Some(3), None, 1200);
        for at in [1500, 1750, 2000] {
            t.ingest_capture(&[], &[(0, 35, 37)], at);
        }
        blurred.weapon_name = Some("M416".into());
        t.ingest_capture(std::slice::from_ref(&blurred), &[(0, 33, 37)], 2250);
        blurred.attacker_team = None;
        for at in [2500, 2750, 3000] {
            t.ingest_frame(std::slice::from_ref(&blurred), at);
        }
        assert_eq!(t.events.len(), 1);
        assert_eq!(t.events[0].attacker_team, Some(35));
        assert_eq!(attackers(&t), [35]);
    }

    #[test]
    fn a_late_name_keeps_the_badge_and_survives_an_unrelated_death() {
        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(0, "CedarWolf".into()), (1, "BlueHeron".into())]);
        t.my_team_id = Some(37);
        t.observe_hud(Some(5), None, 0);
        t.observe_hud(Some(5), None, 1200);
        for ms in [1500, 1750, 2000] {
            t.ingest_capture(&[], &[(0, 35, 37)], ms);
        }
        let hit = row(None, Some("SilverFox"), 37, "BlueHeron", StatusKind::Knock, Some("M416"));
        for ms in [2250, 2500, 2750] {
            t.ingest_frame(std::slice::from_ref(&hit), ms);
            assert_eq!(attackers(&t), [35]);
        }
        assert_eq!(t.events.len(), 1);
        assert_eq!((t.events[0].attacker_team, t.events[0].at_ms), (Some(35), 1500));
        let kill = row(Some(8), Some("Willow"), 9, "Ash", StatusKind::Kill, Some("AUG"));
        t.ingest_frame(std::slice::from_ref(&kill), 3200);
        t.ingest_frame(&[kill], 3450);
        t.observe_hud(Some(4), None, 3600);
        assert_eq!(t.hud_alive, Some(4));
        assert_eq!(attackers(&t), [8, 35]);
        for ms in [4800, 5050, 5300] {
            t.ingest_capture(&[], &[(1, 35, 37)], ms);
        }
        assert_eq!(sightings(&t).len(), 2);
        assert!(sightings(&t).iter().all(|s| s.slot.is_some()));
        // A later HUD drop without any corresponding death starts a new window.
        t.observe_hud(Some(3), None, 5500);
        t.observe_hud(Some(3), None, 6500);
        assert!(attackers(&t).is_empty());
        assert_eq!(t.events.len(), 2);
    }

    #[test]
    fn pending_badges_follow_the_journal_through_a_slot_and_badge_change() {
        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(0, "CedarWolf".into()), (1, "BlueHeron".into())]);
        let own = row(Some(37), Some("CedarWolf"), 11, "SunTower", StatusKind::Kill, Some("AUG"));
        t.ingest_frame(std::slice::from_ref(&own), 250);
        t.ingest_frame(&[own], 500);
        t.observe_hud(Some(3), None, 600);
        t.observe_hud(Some(3), None, 1200);
        let mut hit = row(Some(35), None, 87, "BlueHeron", StatusKind::Knock, Some("M416"));
        // The badge pass precedes the parser's consensus. Three initial reads
        // disagree with the journal, which needs four frames without a name.
        for at in [1500, 1750, 2000] {
            t.ingest_capture(std::slice::from_ref(&hit), &[(0, 33, 87)], at);
        }
        assert_eq!(t.events.len(), 1);
        assert_eq!(attackers(&t), [33]);
        hit.row_slot = 1;
        t.ingest_capture(std::slice::from_ref(&hit), &[(1, 35, 87)], 2250);
        let (_, events) = t.build_teams_and_canonical_events(true);
        assert_eq!(events[1].victim_team, 37);
        let known = sightings(&t);
        assert_eq!(known.len(), 1);
        assert_eq!((known[0].team, known[0].at_ms), (35, 1500));
        assert_eq!(events[1].attacker_team, Some(known[0].team));
        // A dismissed Match ID prompt may have captured the same nameless knock
        // with too few strong badge samples to qualify on its own.
        t.proposed_match = Some(Box::new(MatchTracker::new(2)));
        for at in [2500, 2750, 3000, 3250] {
            t.ingest_capture(std::slice::from_ref(&hit), &[], at);
        }
        t.keep_current_match();
        assert_eq!(t.events.len(), 2);
        assert_eq!(attackers(&t), [35]);
        let earlier = crate::match_store::build_match_record(&t, 3250, None);
        hit.attacker_team = Some(25);
        hit.attacker_name = Some("SilverFox".into());
        for at in (3500..=6000).step_by(250) {
            t.ingest_capture(std::slice::from_ref(&hit), &[(1, 25, 87)], at);
        }
        assert_eq!(t.events.len(), 2);
        assert_eq!(attackers(&t), [25]);
        let latest = crate::match_store::build_match_record(&t, 6000, None);
        let merged = crate::match_store::merge_archive_records(&earlier, &latest);
        assert_eq!(merged.events.len(), 2);
        assert_eq!(merged.events[1].attacker_team, Some(25));
    }

    #[test]
    fn clearing_a_badge_only_row_also_hides_its_late_journal_entry() {
        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(0, "BlueHeron".into()), (1, "CedarWolf".into())]);
        t.my_team_id = Some(37);
        t.observe_hud(Some(3), None, 0);
        t.observe_hud(Some(3), None, 1200);
        for at in [1500, 1750, 2000] {
            t.ingest_capture(&[], &[(0, 35, 37)], at);
        }
        assert_eq!(attackers(&t), [35]);
        t.clear_feed();
        for at in [2250, 2500, 2750] {
            t.ingest_capture(&[], &[(1, 35, 37)], at);
            assert_eq!(attackers(&t), [35], "Reset Log must keep match-wide enemy evidence");
            assert!(feed_attackers(&t).is_empty(), "Reset Log must hide cleared badge from feed");
        }
        let mut hit = row(Some(35), Some("SilverFox"), 37, "BlueHeron", StatusKind::Knock, Some("M416"));
        hit.row_slot = 1;
        for at in [3000, 3250] {
            t.ingest_capture(std::slice::from_ref(&hit), &[(1, 35, 37)], at);
        }
        assert_eq!(t.events.len(), 1);
        assert!(!t.visible_in_feed(t.events[0].id));
        assert_eq!(attackers(&t), [35]);
        assert!(feed_attackers(&t).is_empty());
        for at in [6000, 6250, 6500] {
            t.ingest_capture(&[], &[(0, 35, 37)], at);
        }
        assert_eq!(attackers(&t), [35]);
        assert!(feed_attackers(&t).is_empty());
        for at in [11000, 11250, 11500] {
            t.ingest_capture(&[], &[(0, 35, 37)], at);
        }
        assert_eq!(attackers(&t), [35]);
        assert_eq!(feed_attackers(&t), [35]);
        assert!(!t.visible_in_feed(t.events[0].id));
    }

    #[test]
    fn reset_does_not_hide_a_different_victim_in_the_same_slot() {
        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(0, "CedarWolf".into()), (1, "BlueHeron".into())]);
        t.my_team_id = Some(37);
        t.observe_hud(Some(4), None, 0);
        t.observe_hud(Some(4), None, 1200);
        let old = row(Some(33), None, 37, "CedarWolf", StatusKind::Knock, Some("M416"));
        for ms in [1500, 1750, 2000] {
            t.ingest_capture(std::slice::from_ref(&old), &[(0, 33, 37)], ms);
        }
        t.clear_feed();
        let new = row(Some(35), Some("SilverFox"), 37, "BlueHeron", StatusKind::Knock, Some("M416"));
        for ms in [2250, 2500] {
            t.ingest_capture(std::slice::from_ref(&new), &[(0, 35, 37)], ms);
        }
        assert_eq!(t.events.len(), 1);
        assert!(t.visible_in_feed(t.events[0].id));
        assert_eq!(t.events[0].at_ms, 2250);
        assert_eq!(attackers(&t), [33, 35]);
        assert_eq!(feed_attackers(&t), [35]);
    }

    #[test]
    fn lingering_knock_cannot_claim_the_last_enemy_after_a_badge_glitch() {
        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(0, "BlueHeron".into()), (1, "CedarWolf".into())]);
        t.my_team_id = Some(37);
        t.observe_hud(Some(4), None, 1000);
        t.observe_hud(Some(4), None, 2200);
        let mut hit = row(Some(33), Some("SilverFox"), 37, "BlueHeron", StatusKind::Knock, Some("M416"));
        let death = row(Some(37), Some("CedarWolf"), 33, "SilverFox", StatusKind::Kill, Some("AKM"));
        for at in [2400, 2650, 2900, 3150] {
            t.ingest_capture(std::slice::from_ref(&hit), &[(0, 33, 37)], at);
        }
        assert_eq!(attackers(&t), [33]);
        hit.row_slot = 1;
        for at in [3450, 3700] {
            t.ingest_capture(&[death.clone(), hit.clone()], &[(1, 33, 37)], at);
        }
        t.observe_hud(Some(3), None, 3800);
        assert_eq!(t.hud_alive, Some(3));
        hit.attacker_team = Some(38);
        for at in [3950, 4200, 4450] {
            t.ingest_capture(&[death.clone(), hit.clone()], &[(1, 38, 37)], at);
        }
        assert_eq!(t.events.len(), 2);
        assert!(attackers(&t).is_empty());
        for at in [6750, 7000, 7250] {
            t.ingest_capture(&[], &[(0, 33, 37)], at);
            assert!(attackers(&t).is_empty());
        }
    }

    #[test]
    fn a_knock_seen_in_the_same_frame_as_an_enemy_death_cannot_decide_the_last_enemy() {
        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(0, "CedarWolf".into()), (1, "BlueHeron".into())]);
        t.my_team_id = Some(37);
        t.observe_hud(Some(4), None, 1000);
        t.observe_hud(Some(4), None, 2200);
        let death = row(Some(37), Some("CedarWolf"), 33, "SilverFox", StatusKind::Kill, Some("AKM"));
        let mut hit = row(Some(33), Some("SilverFox"), 37, "BlueHeron", StatusKind::Knock, Some("M416"));
        hit.row_slot = 1;
        let rows = [death, hit];
        for at in [2400, 2650, 2900] {
            t.ingest_capture(&rows, &[(1, 33, 37)], at);
        }
        t.observe_hud(Some(3), None, 3100);
        assert_eq!(t.hud_alive, Some(3));
        assert_eq!(t.events[0].at_ms, t.events[1].at_ms);
        assert!(attackers(&t).is_empty());
    }

    #[test]
    fn same_badges_in_two_slots_keep_the_new_knock_after_reset() {
        let mut t = MatchTracker::new(4);
        t.merge_detected_squad_slots(&[(0, "BlueHeron".into()), (1, "CedarWolf".into()), (2, "AmberOak".into())]);
        t.observe_hud(Some(4), None, 0);
        t.observe_hud(Some(4), None, 1200);
        let mut old = row(Some(25), Some("SilverFox"), 17, "BlueHeron", StatusKind::Knock, Some("M416"));
        for ms in [1500, 1750] {
            t.ingest_capture(std::slice::from_ref(&old), &[(0, 25, 17)], ms);
        }
        t.clear_feed();
        old.row_slot = 1;
        for ms in [3000, 3250] {
            t.ingest_capture(std::slice::from_ref(&old), &[(0, 25, 17), (1, 25, 17)], ms);
        }
        assert_eq!(attackers(&t), [25]);
        assert!(feed_attackers(&t).is_empty());
        t.ingest_capture(&[], &[(0, 25, 17)], 3500);
        assert_eq!(attackers(&t), [25]);
        assert_eq!(feed_attackers(&t), [25]);
        assert_eq!(sightings(&t)[0].at_ms, 3000);
        assert_eq!(t.events[0].last_seen_ms, Some(3250));
    }

    #[test]
    fn simultaneous_anonymous_knock_survives_another_rows_badge_glitch() {
        let mut t = MatchTracker::new(4);
        t.merge_detected_squad_slots(&[(0, "BlueHeron".into()), (1, "CedarWolf".into()), (2, "AmberOak".into())]);
        t.my_team_id = Some(17);
        t.observe_hud(Some(5), None, 1000);
        t.observe_hud(Some(5), None, 2200);
        let mut hit = row(Some(25), Some("SilverFox"), 17, "BlueHeron", StatusKind::Knock, Some("M416"));
        for at in [2400, 2650, 2900] {
            t.ingest_capture(std::slice::from_ref(&hit), &[(0, 25, 17)], at);
        }
        hit.row_slot = 1;
        for at in [3150, 3400, 3650, 3900, 4150, 4400, 4650] {
            let team = if at == 3900 || at == 4400 { 23 } else { 25 };
            hit.attacker_team = Some(team);
            let badges = [(0, 23, 17), (1, team, 17)];
            // #23 is briefly unreadable just as #25's badge flickers to #23.
            let visible = if at == 4400 { &badges[1..] } else { &badges[..] };
            t.ingest_capture(std::slice::from_ref(&hit), visible, at);
            if at >= 3650 {
                assert_eq!(attackers(&t), [23, 25]);
            }
        }
        assert_eq!(t.events.len(), 1);
    }

    #[test]
    fn anonymous_knock_survives_own_death_but_not_enemy_death() {
        let mut t = MatchTracker::new(2);
        t.set_detected_my_nick("CedarWolf");
        t.merge_detected_squad_slots(&[(0, "BlueHeron".into()), (1, "CedarWolf".into())]);
        let own = row(Some(37), Some("CedarWolf"), 11, "SunTower", StatusKind::Kill, Some("AUG"));
        for at in [250, 500] {
            t.ingest_frame(std::slice::from_ref(&own), at);
        }
        t.observe_hud(Some(3), None, 600);
        t.observe_hud(Some(3), None, 1200);
        for at in [1500, 1750, 2000] {
            t.ingest_capture(&[], &[(0, 35, 37)], at);
        }
        // The journal corrects our teammate's misread #87 to #37.
        for (at, team, victim, alive) in [(2200, 87, "BlueHeron", 2), (3500, 35, "SilverFox", 1)] {
            let mut death = row(None, None, team, victim, StatusKind::Kill, Some("Bluezone"));
            death.is_cause_only = true;
            t.ingest_frame(std::slice::from_ref(&death), at);
            t.ingest_frame(&[death], at + 250);
            t.observe_hud(Some(alive), None, at + 500);
            assert_eq!(t.hud_alive, Some(alive));
            assert_eq!(attackers(&t), if alive == 2 { vec![35] } else { vec![] });
        }
        assert_eq!(t.events.len(), 3);
        // Three badges cannot resurrect a knock rejected by the journal.
        let stale = row(Some(33), None, 37, "BlueHeron", StatusKind::Knock, Some("AKM"));
        for at in [4200, 4450, 4700, 4950, 5200] {
            t.ingest_capture(std::slice::from_ref(&stale), &[(0, 33, 37)], at);
            assert!(attackers(&t).is_empty());
        }
        assert_eq!(t.events.len(), 3);
    }

    #[test]
    fn hud_samples_keep_evidence_through_noise_and_confirmed_deaths() {
        let mut t = MatchTracker::new(2);
        t.observe_hud(Some(10), Some(8), 0);
        assert_eq!((t.alive_since_ms, t.hud_killed), (None, None));
        t.observe_hud(Some(10), Some(8), 1200);
        assert_eq!((t.alive_since_ms, t.hud_killed), (Some(0), Some(8)));
        t.observe_hud(Some(10), Some(18), 2400);
        t.observe_hud(Some(9), None, 3600);
        assert_eq!((t.alive_since_ms, t.hud_killed), (Some(0), Some(8)));
        t.observe_hud(Some(9), None, 4800);
        assert_eq!(t.alive_since_ms, Some(3600));
        let death = row(Some(8), Some("Birch"), 9, "Pine", StatusKind::Kill, Some("M416"));
        t.ingest_frame(std::slice::from_ref(&death), 5000);
        t.ingest_frame(&[death], 5250);
        t.observe_hud(Some(8), None, 6000);
        assert_eq!(t.alive_since_ms, Some(3600));
        assert_eq!(t.alive_count_since_ms, Some(6000));
        t.observe_hud(Some(7), None, 7200);
        assert_eq!(t.hud_alive, Some(8));
        t.observe_hud(Some(8), None, 8400);
        t.observe_hud(None, None, 9600);
        t.observe_hud(Some(10), None, 10800);
        t.observe_hud(Some(8), None, 12000);
        assert_eq!((t.hud_alive, t.min_hud_alive, t.alive_since_ms), (Some(8), Some(8), Some(3600)));
        t.observe_hud(None, None, 17000);
        assert_eq!(t.alive_since_ms, None);
        t.use_absolute_ts = true;
        t.current_match_id = Some("old123".into());
        t.archive_key = Some("old123_r1".into());
        t.set_detected_my_nick("PlayerOne");
        t.merge_detected_squad_slots(&[(1, "PlayerOne".into())]);
        t.reset_for_seek();
        assert_eq!(t.hud_killed, None);
        assert!(t.current_match_id.is_none() && t.effective_archive_id().is_none());
        assert!(t.started_at_unix.is_none() && t.detected_my_nick.is_none());
        assert!(t.use_absolute_ts && t.detected_squad_names().is_empty());
    }

    #[test]
    fn nearby_id_requires_boundary_and_reconnect_preserves_match() {
        let mut t = MatchTracker::new(2);
        t.current_match_id = Some("123abc".into());
        assert!(!t.observe_lobby(true));
        assert!(t.observe_lobby(true));
        assert!(!t.observe_lobby(false));
        assert!(t.in_lobby());
        assert!(!t.observe_lobby(true));
        t.observe_lobby(false);
        t.observe_lobby(false);
        assert!(!t.in_lobby());
        assert_eq!(t.observe_match_id("123abc"), MatchIdTransition::None);
        for _ in 0..2 {
            assert_eq!(t.observe_match_id("123abd"), MatchIdTransition::None);
        }
        for (i, val) in [32, 32, 41, 41].into_iter().enumerate() {
            t.observe_hud(Some(val), None, i as u64 * 1200);
        }
        assert_eq!(t.hud_alive, Some(32));
        t.observe_match_id("123abc");
        assert_eq!(t.hud_alive, Some(41));
        t.observe_hud(Some(32), None, 4800);
        t.observe_hud(Some(32), None, 6000);
        assert!(!t.observe_hud(Some(37), None, 7200));
        assert!(t.observe_hud(Some(37), None, 8400));
        assert_eq!(t.observe_match_id("123abd"), MatchIdTransition::None);
        assert_eq!(t.observe_match_id("123abd"), MatchIdTransition::NewMatch {
            prev: "123abc".into(), next: "123abd".into(),
        });
    }

    #[test]
    fn similar_duo_slots_keep_personal_kills_and_enemy_count_after_restore() {
        let mut t = MatchTracker::new(2);
        t.set_detected_my_nick("NorthWolf");
        for _ in 0..2 {
            t.merge_detected_squad_slots(&[(2, "NorthWolf".into()), (3, "SouthWolf".into())]);
        }
        for (at, nick, team, victim) in [(1000, "NorthWolf", 17, "RedLeaf"), (5000, "SouthWolf", 14, "GoldenOak")] {
            let kill = row(Some(37), Some(nick), team, victim, StatusKind::Kill, Some("M416"));
            t.ingest_frame(std::slice::from_ref(&kill), at);
            t.ingest_frame(&[kill], at + 250);
        }
        let mut restored = MatchTracker::new(2);
        restored.restore_from_session(&SessionState::from_tracker(&t));
        for at in [6000, 7250] {
            restored.observe_hud(Some(3), None, at);
        }
        let snap = restored.snapshot(
            "monitor", "live", "", false, None, 0, 0, "", "", HotkeyStatus::default(),
            false, 0, 0, false, &[], 0, 0, &AppSettings::default(), 7500,
        );
        assert_eq!(snap.enemy_evidence.unwrap().cap, 1);
        assert_eq!(snap.personal_event_ids, [snap.events[0].id]);
        let record = crate::match_store::build_match_record(&restored, 7500, None);
        assert_eq!((record.my_kills, record.squad_kills), (1, 2));
    }

    #[test]
    fn clearing_feed_restarts_cards_while_preserving_the_match() {
        let mut t = MatchTracker::new(2);
        let snapshot = |t: &MatchTracker| t.snapshot(
            "monitor", "active", "", false, None, 0, 0, "", "", HotkeyStatus::default(),
            false, 0, 0, false, &[], 0, 0, &AppSettings::default(), 0,
        );
        let before = row(Some(8), Some("Birch"), 9, "Pine", StatusKind::Kill, Some("M416"));
        t.ingest_frame(std::slice::from_ref(&before), 1000);
        t.ingest_frame(&[before], 1250);
        t.clear_feed();
        // A pre-bind event may already exist in the recovered session.
        let saved = SessionState::from_tracker(&t);
        t.restore_from_session(&saved);
        t.proposed_match = Some(Box::new(MatchTracker::new(2)));
        t.keep_current_match();
        let cleared = snapshot(&t);
        assert!(cleared.feed_teams.unwrap().is_empty());
        assert_eq!(cleared.events.len(), 1);
        let after = row(Some(8), Some("Birch"), 10, "Cedar", StatusKind::Kill, Some("M416"));
        t.ingest_frame(std::slice::from_ref(&after), 9000);
        t.ingest_frame(&[after], 9250);
        let current = snapshot(&t);
        let visible = current.feed_teams.unwrap();
        assert_eq!(visible.iter().find(|c| c.id == 8).unwrap().total_kills, 1);
        assert!(visible.iter().all(|c| c.id != 9));
        assert_eq!(current.teams.iter().find(|c| c.id == 8).unwrap().total_kills, 2);
        let last = row(Some(8), Some("Birch"), 9, "Willow", StatusKind::Kill, Some("M416"));
        for at in [10000, 10250] { t.ingest_frame(std::slice::from_ref(&last), at); }
        let cards = snapshot(&t).feed_teams.unwrap();
        let wiped = cards.iter().find(|c| c.id == 9).unwrap();
        assert_eq!((wiped.category.as_str(), wiped.dead_count), ("wiped", 2));
    }

    #[test]
    fn repeated_attacker_badges_correct_a_knock_without_changing_the_victim() {
        let mut t = MatchTracker::new(2);
        let mut r = row(Some(87), Some("SilverFox"), 25, "BlueHeron", StatusKind::Knock, Some("M416"));
        for (i, badge) in [87, 37, 87, 87, 37, 87].into_iter().enumerate() {
            r.attacker_team = Some(badge);
            r.attacker_color = Some([badge, 0, 0]);
            t.ingest_frame(std::slice::from_ref(&r), 1000 + i as u64 * 250);
        }
        assert_eq!(t.events.len(), 1);
        assert_eq!(t.events[0].attacker_team, Some(37));
        assert_eq!(t.team_colors.get(&37), Some(&[37, 0, 0]));
        assert_eq!(t.events[0].victim_team, 25);
    }

    #[test]
    fn noisy_roster_correction_is_limited_to_outlier_badges() {
        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(0, "[XL] SrcenFox".into()), (1, "[12R] JJLongSyntheticFox".into())]);
        for (i, (team, name)) in [
            (37, "[XL] SrcenFox"), (87, "[XI] -SreenFox"),
            (87, "[12RU] LongSyntheticFox"), (15, "[XI] SreenFox"),
            (88, "[ZZ] SreenFox"),
        ].into_iter().enumerate() {
            let target = ["BlueHeron", "RedFinch", "GreyWolf", "SwiftDeer", "GreenToad"][i];
            let r = row(Some(team), Some(name), 20 + i as u8, target, StatusKind::Kill, Some("M416"));
            let ms = (1 + i as u64) * 5000;
            t.ingest_frame(std::slice::from_ref(&r), ms);
            t.ingest_frame(&[r], ms + 250);
        }
        let (cards, events) = t.build_teams_and_canonical_events(true);
        assert_eq!(t.my_team_id, Some(37));
        assert!(!cards.iter().any(|c| c.id == 87));
        assert_eq!(events.iter().map(|e| e.attacker_team.unwrap()).collect::<Vec<_>>(), [37,37,37,15,88]);
    }

    #[test]
    fn confirmed_roster_corrects_outlier_badge_in_feed_and_cards() {
        let mut t = MatchTracker::new(2);
        t.set_detected_my_nick("[AX] PilotSix");
        for (i,(team, pilot, target)) in [(18, "[AX] PilotSix", "OneFox"),
                                          (18, "PilotSix", "TwoCat"),
                                          (1, "[AXlPilotSix", "RedHen")].into_iter().enumerate() {
            let r = row(Some(team), Some(pilot), 10+i as u8, target, StatusKind::Kill, Some("M416"));
            let ms = (1+i as u64)*4000;
            t.ingest_frame(std::slice::from_ref(&r),ms);
            t.ingest_frame(&[r],ms+250);
        }
        assert_eq!(t.my_team_id, Some(18));
        let (cards, events) = t.build_teams_and_canonical_events(true);
        assert_eq!(events.len(),3);
        assert_eq!(events[2].attacker_team,Some(18));
        assert!(!cards.iter().any(|c| c.id == 1));
        assert_eq!(t.events[2].attacker_team,Some(1));
    }

    #[test]
    fn squad_badge_drift_keeps_one_card_from_the_first_conflict() {
        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(0, "[R1] PilotSix".into()), (1, "1ABCDILongSyntheticFox".into())]);
        let rows = [
            row(Some(37), Some("[RI] PilotSix"), 10, "BlueHeron", StatusKind::Kill, None),
            row(Some(87), Some("[ABCD] LongSynthetlcFox"), 11, "RedFinch", StatusKind::Kill, None),
            row(Some(37), Some("[ABCD] LongSynthcticFox"), 12, "GreyWolf", StatusKind::Kill, None),
            row(Some(87), Some("[R1] PilotSix"), 13, "FoxHound", StatusKind::Kill, None),
            row(Some(1), Some("[ABCDlLongSynthcticFox"), 18, "SwiftDeer", StatusKind::Kill, None),
            row(Some(7), Some("CedarLeaf"), 1, "LongSyntheticFox", StatusKind::Knock, None),
            row(Some(7), Some("[BB] PilotSix"), 14, "BlackBird", StatusKind::Kill, None),
            row(Some(7), Some("PilotSixPro"), 15, "BlueJay", StatusKind::Kill, None),
            row(Some(7), Some("PilotSixPro"), 16, "GreenToad", StatusKind::Kill, None),
            row(Some(7), Some("PilotSixPro"), 17, "PurpleCrane", StatusKind::Kill, None),
        ];
        for (i, r) in rows.iter().enumerate() {
            let ms = (1 + i as u64) * 4000;
            t.ingest_frame(std::slice::from_ref(r), ms);
            t.ingest_frame(std::slice::from_ref(r), ms + 250);
            assert_eq!(t.my_team_id, Some(37), "row {i}");
            let (cards, _) = t.build_teams_and_canonical_events(true);
            assert!(!cards.iter().any(|c| matches!(c.id, 87 | 1)), "row {i}");
        }
        let (cards, events) = t.build_teams_and_canonical_events(false);
        let own = cards.iter().find(|c| c.is_mine).unwrap();
        assert_eq!((own.total_kills, own.knocked_count), (5, 1));
        assert_eq!(own.players.iter().map(|p| p.kills).collect::<Vec<_>>(), [2, 3]);
        assert_eq!(events[5].victim_team, 37);
        assert!(events[6..].iter().all(|e| e.attacker_team == Some(7) && !e.is_own_team));
        assert_eq!(t.events[1].attacker_team, Some(87));
    }

    #[test]
    fn squad_badge_drift_does_not_repeat_a_visible_knock() {
        let mut t = MatchTracker::new(2);
        t.set_detected_my_nick("[R1] PilotSix");
        let mut r = row(Some(7), Some("[RIlPilotSix"), 6, "RiverStone", StatusKind::Knock, None);
        r.attacker_width_px = 120;
        r.victim_width_px = 114;
        for ms in [1000, 1250] {
            t.ingest_frame(std::slice::from_ref(&r), ms);
        }
        r.attacker_team = Some(32);
        r.attacker_name = Some("IRIIPilotSix".into());
        r.victim_name = "[BC] RiverStone".into();
        for ms in [1510, 1770] {
            t.ingest_frame(std::slice::from_ref(&r), ms);
        }
        assert_eq!(t.events.len(), 1);
        r.attacker_name = Some("OtherPlayer".into());
        for ms in [2030, 2290] {
            t.ingest_frame(std::slice::from_ref(&r), ms);
        }
        assert_eq!(t.events.len(), 2);
    }

    #[test]
    fn archive_merges_the_same_knock_after_badge_correction() {
        use crate::match_store::{build_match_record, merge_archive_records};
        let mut t = MatchTracker::new(2);
        t.set_detected_my_nick("PilotSix");
        let knock = row(Some(1), Some("PilotSix"), 10, "FirstVictim", StatusKind::Knock, Some("M416"));
        t.ingest_frame(std::slice::from_ref(&knock), 1_000);
        t.ingest_frame(&[knock], 1_250);
        let other = row(Some(1), Some("SilverFox"), 6, "CedarLeaf", StatusKind::Kill, Some("M416"));
        t.ingest_frame(std::slice::from_ref(&other), 9_000);
        t.ingest_frame(&[other], 9_250);
        let older = build_match_record(&t, 9_250, None);
        assert_eq!(older.events[0].attacker_team, Some(1));
        assert!(older.events[1].is_own_team);
        for (ms, team, victim) in [(20_000, 11, "SecondVictim"), (26_000, 12, "LastVictim")] {
            let r = row(Some(18), Some("PilotSix"), team, victim, StatusKind::Kill, Some("M416"));
            t.ingest_frame(std::slice::from_ref(&r), ms);
            t.ingest_frame(&[r], ms + 250);
        }
        let newer = build_match_record(&t, 26_250, None);
        let merged = merge_archive_records(&older, &newer);
        assert_eq!(merged.events.len(), 4);
        assert_eq!(merged.my_knocks, 1);
        assert_eq!(merged.events[0].attacker_team, Some(18));
        assert_eq!(merged.events[1].attacker_team, Some(1));
        assert!(!merged.events[1].is_own_team);
        t.restore_from_record(&merged);
        assert_eq!(t.events.len(), 4);
    }

    #[test]
    fn similar_opponents_cannot_take_our_badge_or_kills() {
        let mut t = MatchTracker::new(2);
        t.set_detected_my_nick("CrimsonFalcon22");
        for (ms, id, attacker, team, victim) in [
            (1000, 18, "CrimsonFalcon22", 2, "BlueHeron"),
            (6000, 25, "CrimsonFalcon23", 3, "CedarWolf"),
            (11000, 25, "CrimsonFalcon23", 4, "SlateRoof"),
            (16000, 25, "CrimsonFalcon2X", 5, "LemonTree"),
            (21000, 25, "CrimsonFalcon2X", 6, "RiverStone"),
        ] {
            let hit = row(Some(id), Some(attacker), team, victim, StatusKind::Kill, Some("M416"));
            t.ingest_frame(std::slice::from_ref(&hit), ms);
            t.ingest_frame(&[hit], ms + 250);
        }
        let record = crate::match_store::build_match_record(&t, 22000, None);
        assert_eq!(record.my_team_id, Some(18));
        assert_eq!((record.my_kills, record.squad_kills), (1, 1));
        assert!(record.events[1..].iter().all(|e| e.attacker_team == Some(25) && !e.is_own_team));
    }

    #[test]
    fn solo_opponent_with_a_similar_nick_and_different_clan_stays_distinct() {
        let mut t = MatchTracker::new(1);
        let me = "[AA] PilotSix";
        t.set_detected_my_nick(me);
        for (ms, team, victim) in [(1_000, 10, "FirstVictim"), (6_000, 11, "SecondVictim"),
                                   (12_000, 12, "[BB] P1lotSix")] {
            let mut r = row(Some(18), Some(me), team, victim, StatusKind::Kill, Some("M416"));
            r.consensus_verified = true;
            t.ingest_frame(std::slice::from_ref(&r), ms);
            t.ingest_frame(&[r], ms + 250);
        }
        t.observe_hud(Some(1), None, 0);
        t.observe_hud(Some(1), None, 1200);
        let record = crate::match_store::build_match_record(&t, 12_250, None);
        assert_eq!(record.events[2].victim_team, 12);
        assert_eq!(record.events[2].victim_name, "[BB] P1lotSix");
        assert_eq!((record.my_kills, record.my_deaths), (3, 0));
        assert_eq!(record.outcome, "win");

        // The watermark can omit the clan tag even when the feed shows both tags.
        t.detected_my_nick = Some("PilotSix".into());
        t.recompute_own_team();
        let untagged = crate::match_store::build_match_record(&t, 12_250, None);
        assert_eq!((untagged.my_kills, untagged.my_deaths), (3, 0));

        // Also disambiguate a third party's kill when our name is absent from that row.
        t.events[2].attacker_team = Some(26);
        t.events[2].attacker_name = Some("Cedar".into());
        t.recompute_own_team();
        let other = crate::match_store::build_match_record(&t, 12_250, None);
        assert_eq!(other.events[2].victim_team, 12);
        assert_eq!((other.my_kills, other.my_deaths), (2, 0));
    }

    #[test]
    fn double_kill_same_team_same_weapon_not_swallowed() {
        let mut t = MatchTracker::new(2);
        let r1 = row(Some(8), Some("Sprayer"), 40, "AlphaVictim", StatusKind::Kill, Some("M416"));
        let r2 = row(Some(8), Some("Sprayer"), 40, "OmegaVictim", StatusKind::Kill, Some("M416"));

        // Confirm first kill over 2 frames
        t.ingest_frame(std::slice::from_ref(&r1), 1_000);
        assert!(t.ingest_frame(std::slice::from_ref(&r1), 1_250));
        // Confirm second kill on SAME victim team with SAME weapon 1s later
        t.ingest_frame(&[r2.clone(), r1.clone()], 2_000);
        assert!(t.ingest_frame(&[r2, r1], 2_250));

        assert_eq!(t.events.len(), 2);
        let teams = t.build_teams(3_000);
        let t40 = teams.iter().find(|c| c.id == 40).unwrap();
        assert_eq!(t40.category, "wiped");
        assert_eq!(t40.dead_count, 2);
    }

    #[test]
    fn same_width_numbered_teammates_die_separately() {
        let mut t = MatchTracker::new(2);
        let mut r = row(Some(8), Some("Sprayer"), 12, "Falcon12", StatusKind::Kill, Some("M416"));
        r.victim_width_px = 80;
        // The second row replaces the first. No simultaneous row protects against a false merge.
        for (ms, name) in [(1_000, "Falcon12"), (1_500, "Falcon13")] {
            r.victim_name = name.into();
            t.ingest_frame(std::slice::from_ref(&r), ms);
            t.ingest_frame(std::slice::from_ref(&r), ms + 250);
        }
        assert_eq!(t.events.len(), 2);
        let victim_team = t.build_teams(2_000).into_iter().find(|c| c.id == 12).unwrap();
        assert_eq!(victim_team.dead_count, 2);
    }

    #[test]
    fn simultaneous_squad_wipe_credits_keep_both_finishes() {
        let mut t = MatchTracker::new(4);
        let k1 = row(Some(3), Some("Cleaner"), 12, "AlphaBravo", StatusKind::Knock, Some("AKM"));
        let k2 = row(Some(3), Some("Cleaner"), 12, "CharlieDelta", StatusKind::Knock, Some("AKM"));
        let w1 = row(Some(3), Some("Cleaner"), 12, "AlphaBravo", StatusKind::Kill, None);
        let w2 = row(Some(3), Some("Cleaner"), 12, "CharlieDelta", StatusKind::Kill, None);

        t.ingest_frame(std::slice::from_ref(&k1), 1_000);
        t.ingest_frame(std::slice::from_ref(&k1), 1_250);
        t.ingest_frame(std::slice::from_ref(&k2), 2_000);
        t.ingest_frame(std::slice::from_ref(&k2), 2_250);
        t.ingest_frame(&[w2.clone(), w1.clone()], 5_000);
        t.ingest_frame(&[w2, w1], 5_250);

        let finishes: Vec<_> = t.events.iter().filter(|e| e.action == "finish").collect();
        assert_eq!(finishes.len(), 2);
        let teams = t.build_teams(6_000);
        let t12 = teams.iter().find(|c| c.id == 12).unwrap();
        assert_eq!(t12.dead_count, 2);
        assert_eq!(t12.knocked_count, 0);
    }

    #[test]
    fn distinct_players_sharing_suffix_not_merged() {
        assert!(!names_similar("AlexGaming", "IvanGaming"));
        assert!(!names_similar("AlphaVictim", "OmegaVictim"));
        // Glued clan tag + 1 OCR typo still matches cleanly!
        assert!(names_similar("ITAGPiayerOne", "PlayerOne"));
        assert!(names_similar("[TAG] BravoTV", "[TAG] BraaoTV"));
    }

    #[test]
    fn match_id_requires_two_consistent_reads() {
        let mut t = MatchTracker::new(2);
        assert_eq!(t.observe_match_id("a1b2c3"), MatchIdTransition::None);
        assert_eq!(
            t.observe_match_id("a1b2c3"),
            MatchIdTransition::Bound("a1b2c3".into())
        );
        t.current_match_id = Some("a1b2c3".into());
        // Single-frame OCR glitch ignored
        assert_eq!(t.observe_match_id("deadbe"), MatchIdTransition::None);
        assert_eq!(t.observe_match_id("a1b2c4"), MatchIdTransition::None);
        assert_eq!(t.observe_match_id("deadbe"), MatchIdTransition::None);
        // Same match returns None
        assert_eq!(t.observe_match_id("a1b2c3"), MatchIdTransition::None);
        // Two consecutive reads of new match triggers transition
        assert_eq!(t.observe_match_id("112233"), MatchIdTransition::None);
        assert_eq!(
            t.observe_match_id("112233"),
            MatchIdTransition::NewMatch {
                prev: "a1b2c3".into(),
                next: "112233".into(),
            }
        );
    }

    #[test]
    fn degraded_placeholder_and_ocr_ligature_merge_into_single_kill() {
        let mut t = MatchTracker::new(2);
        let mut degraded = row(Some(1), Some("ITAGI"), 2, "Player#2", StatusKind::Kill, None);
        degraded.headshot = true;
        degraded.victim_width_px = 62;

        let mut clean = row(
            Some(1),
            Some("[TAG] Striker"),
            2,
            "CometFace",
            StatusKind::Kill,
            Some("Mk47 Mutant"),
        );
        clean.headshot = true;
        clean.victim_width_px = 62;

        let mut ocr_glitch = row(
            Some(1),
            Some("[TAG] Striker"),
            2,
            "Cornettfacc",
            StatusKind::Kill,
            Some("Mk47 Mutant"),
        );
        ocr_glitch.headshot = true;
        ocr_glitch.victim_width_px = 62;

        // Two degraded frames must stay pending (not commit premature Player#2!)
        assert!(!t.ingest_frame(std::slice::from_ref(&degraded), 1_000));
        assert!(!t.ingest_frame(std::slice::from_ref(&degraded), 1_250));
        assert_eq!(t.events.len(), 0);

        // Clean read upgrades the pending entry and confirms a single clean kill
        assert!(t.ingest_frame(std::slice::from_ref(&clean), 1_500));
        assert_eq!(t.events.len(), 1);
        assert_eq!(t.events[0].action, "kill");
        assert_eq!(t.events[0].weapon_name.as_deref(), Some("Mk47 Mutant"));
        assert_eq!(t.events[0].victim_name, "CometFace");

        // Subsequent OCR-glitched frames (rn->m, tt->t, c->e) must NOT duplicate or corrupt clean name
        t.ingest_frame(std::slice::from_ref(&ocr_glitch), 1_750);
        t.ingest_frame(std::slice::from_ref(&ocr_glitch), 2_000);
        assert_eq!(t.events.len(), 1);
        assert_eq!(t.events[0].victim_name, "CometFace");

        let teams = t.build_teams(3_000);
        let t1 = teams.iter().find(|c| c.id == 1).unwrap();
        let t2 = teams.iter().find(|c| c.id == 2).unwrap();
        assert_eq!(t1.total_kills, 1);
        assert_eq!(t2.dead_count, 1);
    }

    #[test]
    fn persistent_on_screen_row_never_reemits_while_visible() {
        let mut t = MatchTracker::new(2);
        let k = row(Some(9), Some("Sniper"), 24, "TargetOne", StatusKind::Knock, Some("Kar98k"));

        // Continuously visible for 30 seconds (e.g. paused video or slow late-game feed)
        for sec in 0..30u64 {
            t.ingest_frame(std::slice::from_ref(&k), 1_000 + sec * 1_000);
        }
        assert_eq!(t.events.len(), 1);

        // Two OCR misses at 6 FPS do not repeat the visible knock.
        t.ingest_frame(&[], 30_167);
        t.ingest_frame(&[], 30_334);
        t.ingest_frame(std::slice::from_ref(&k), 30_501);
        t.ingest_frame(std::slice::from_ref(&k), 30_668);
        assert_eq!(t.events.len(), 1);
        // The same names can describe a fresh knock after the row leaves the feed.
        t.ingest_frame(&[], 31_000);
        t.ingest_frame(&[], 34_000);
        t.ingest_frame(std::slice::from_ref(&k), 34_250);
        t.ingest_frame(std::slice::from_ref(&k), 34_500);
        assert_eq!(t.events.len(), 2);
        // A capture pause has no intervening empty frames.
        t.ingest_frame(std::slice::from_ref(&k), 94_500);
        t.ingest_frame(std::slice::from_ref(&k), 94_750);
        let teams = t.build_teams(120_000);
        assert_eq!(teams.iter().find(|team| team.id == 24).unwrap().players[0].status, "knocked");
        assert_eq!(t.events.len(), 3);
    }

    #[test]
    fn co_occurring_placeholder_never_swallows_second_teammate() {
        let mut t = MatchTracker::new(2);
        let r1 = row(Some(8), Some("Sprayer"), 40, "AlphaVictim", StatusKind::Kill, Some("M416"));
        let r2_weak = row(Some(8), Some("Sprayer"), 40, "Player#40", StatusKind::Kill, Some("M416"));
        let r2_clean = row(Some(8), Some("Sprayer"), 40, "OmegaVictim", StatusKind::Kill, Some("M416"));

        t.ingest_frame(std::slice::from_ref(&r1), 1_000);
        assert!(t.ingest_frame(std::slice::from_ref(&r1), 1_250));
        assert_eq!(t.events.len(), 1);

        // Both rows appear in the SAME frame: slot 1 is AlphaVictim, slot 0 is Player#40 (actually OmegaVictim)
        t.ingest_frame(&[r2_weak, r1.clone()], 2_000);
        assert!(t.ingest_frame(&[r2_clean, r1], 2_250));
        assert_eq!(t.events.len(), 2);
        assert_eq!(t.events[0].victim_name, "AlphaVictim");
        assert_eq!(t.events[1].victim_name, "OmegaVictim");
    }

    #[test]
    fn stale_pending_ocr_flicker_dropped_when_row_confirms() {
        let mut t = MatchTracker::new(2);
        let mut v1 = row(Some(43), Some("AttackerX"), 4, "x_Oi1b", StatusKind::Kill, None);
        v1.victim_width_px = 54;
        let mut v2 = row(Some(43), Some("AttackerX"), 4, "x_Gilh", StatusKind::Kill, None);
        v2.victim_width_px = 54;

        t.ingest_frame(std::slice::from_ref(&v1), 10_000);
        t.ingest_frame(std::slice::from_ref(&v2), 10_250);
        t.ingest_frame(std::slice::from_ref(&v2), 10_500);
        assert_eq!(t.events.len(), 1);

        // Flickering back to v1 on subsequent frames must NOT produce a duplicate event
        t.ingest_frame(std::slice::from_ref(&v1), 10_750);
        t.ingest_frame(std::slice::from_ref(&v1), 11_000);
        assert_eq!(t.events.len(), 1);
    }

    #[test]
    fn same_player_death_blocked_within_45s_window() {
        let mut t = MatchTracker::new(2);
        let kill = row(Some(5), Some("Hunter"), 17, "VictimAlpha", StatusKind::Kill, Some("M416"));

        t.ingest_frame(std::slice::from_ref(&kill), 1_000);
        assert!(t.ingest_frame(std::slice::from_ref(&kill), 1_250));
        assert_eq!(t.events.len(), 1);

        // Same player cannot die again 20 seconds later (faster than any Blue Chip recall)
        t.ingest_frame(std::slice::from_ref(&kill), 21_000);
        t.ingest_frame(std::slice::from_ref(&kill), 21_250);
        assert_eq!(t.events.len(), 1);

        // After 60+ seconds (recalled!), a second death IS allowed
        t.ingest_frame(std::slice::from_ref(&kill), 85_000);
        assert!(t.ingest_frame(std::slice::from_ref(&kill), 85_250));
        assert_eq!(t.events.len(), 2);
    }

    #[test]
    fn restored_victim_badge_keeps_votes_and_resists_a_single_misread() {
        let mut t = MatchTracker::new(2);
        let mut hit = row(Some(33), Some("SilverFox"), 12, "BlueHeron", StatusKind::Kill, Some("M416"));
        for i in 0..10 {
            t.ingest_frame(std::slice::from_ref(&hit), 1000 + i * 250);
        }
        let mut saved = serde_json::to_value(SessionState::from_tracker(&t)).unwrap();
        hit.victim_team = 17;
        for legacy in [false, true] {
            if legacy {
                saved["events"][0].as_object_mut().unwrap().remove("victim_team_votes");
            }
            let mut resumed = MatchTracker::new(2);
            resumed.restore_from_session(&serde_json::from_value(saved.clone()).unwrap());
            for i in 0..=10 {
                resumed.ingest_frame(std::slice::from_ref(&hit), 3500 + i * 250);
                assert_eq!(resumed.events.len(), 1);
                let keep = if legacy { 2 } else { 10 };
                assert_eq!(resumed.events[0].victim_team, if i < keep { 12 } else { 17 });
            }
        }
    }

    #[test]
    fn late_match_id_keeps_startup_votes_without_counting_a_checkpoint_twice() {
        let mut before = MatchTracker::new(2);
        before.current_match_id = Some("abc123".into());
        let mut hit = row(Some(33), Some("SilverFox"), 12, "BlueHeron", StatusKind::Kill, Some("M416"));
        for at in [1000, 1250] {
            before.ingest_frame(std::slice::from_ref(&hit), at);
        }
        let saved = SessionState::from_tracker(&before);
        let mut resumed = MatchTracker::new(2);
        for at in (2000..4500).step_by(250) {
            resumed.ingest_frame(std::slice::from_ref(&hit), at);
        }
        resumed.restore_from_session(&saved);
        resumed.restore_from_session(&saved);
        hit.victim_team = 17;
        hit.attacker_team = Some(35);
        for i in 0..=12 {
            resumed.ingest_frame(std::slice::from_ref(&hit), 4500 + 250 * i);
            assert_eq!(resumed.events.len(), 1);
            let event = &resumed.events[0];
            let expected = if i < 12 { (Some(33), 12) } else { (Some(35), 17) };
            assert_eq!((event.attacker_team, event.victim_team), expected);
        }
    }

    #[test]
    fn restored_knocks_reuse_visible_rows_and_keep_distinct_attackers() {
        let knock = row(Some(1), Some("[A1] ArcherOne"), 2, "TargetSix", StatusKind::Knock, Some("M416"));
        let second = row(Some(3), Some("BravoTwo"), 2, "TargetSix", StatusKind::Knock, Some("AKM"));
        let mut original = MatchTracker::new(2);
        for at in (1_000..=16_000).step_by(250) {
            original.ingest_frame(std::slice::from_ref(&knock), at);
        }
        let record = crate::match_store::build_match_record(&original, 16_000, None);
        let json = serde_json::to_string(&record).unwrap();
        let saved: MatchRecord = serde_json::from_str(&json).unwrap();
        let mut resumed = MatchTracker::new(2);
        resumed.restore_from_record(&saved);
        let mut flicker = knock.clone();
        flicker.attacker_name = Some("[AL] ArcherOne".into());
        for at in [20_000, 20_250] {
            resumed.ingest_frame(std::slice::from_ref(&flicker), at);
        }
        assert_eq!(resumed.events.len(), 1);
        assert_eq!(resumed.events[0].last_seen_ms, Some(20_250));

        // One lingering row and a distinct attacker are both confirmed before the match ID binds.
        let mut unbound = MatchTracker::new(2);
        for at in [16_250, 16_500] {
            unbound.ingest_frame(std::slice::from_ref(&knock), at);
        }
        for at in [17_000, 17_250] {
            unbound.ingest_frame(std::slice::from_ref(&second), at);
        }
        unbound.restore_from_record(&saved);
        assert_eq!(unbound.events.len(), 2);
        assert_eq!(unbound.events[0].last_seen_ms, Some(16_500));
        assert_eq!(unbound.events[1].attacker_team, Some(3));

        let mut other_only = MatchTracker::new(2);
        for at in [1_000, 1_250] {
            other_only.ingest_frame(std::slice::from_ref(&second), at);
        }
        let other_record = crate::match_store::build_match_record(&other_only, 1_250, None);
        let merged = crate::match_store::merge_archive_records(&saved, &other_record);
        assert_eq!(merged.events.len(), 2);
        assert_ne!(merged.events[0].attacker_team, merged.events[1].attacker_team);

        let mut old_json = serde_json::to_value(&saved).unwrap();
        old_json["events"][0].as_object_mut().unwrap().remove("last_seen_ms");
        let mut legacy = MatchTracker::new(2);
        legacy.restore_from_record(&serde_json::from_value(old_json).unwrap());
        for at in [4_167, 4_334] {
            legacy.ingest_frame(std::slice::from_ref(&knock), at);
        }
        assert_eq!(legacy.events.len(), 1);
    }

    #[test]
    fn late_death_uses_knock_state_including_evidence_of_revival() {
        let knock = row(Some(1), Some("ArcherOne"), 2, "TargetSix", StatusKind::Knock, Some("M416"));
        let activity = row(Some(2), Some("TargetSix"), 4, "ScoutNine", StatusKind::Knock, Some("AKM"));
        let death = row(Some(3), Some("BravoTwo"), 2, "TargetSix", StatusKind::Kill, Some("M416"));
        for revived in [false, true] {
            let mut t = MatchTracker::new(2);
            for at in [1_000, 1_250] {
                t.ingest_frame(std::slice::from_ref(&knock), at);
            }
            if revived {
                for at in [75_000, 75_250] {
                    t.ingest_frame(std::slice::from_ref(&activity), at);
                }
            }
            let saved = crate::match_store::build_match_record(&t, 80_000, None);
            let mut unbound = MatchTracker::new(2);
            for at in [81_000, 81_250] {
                t.ingest_frame(std::slice::from_ref(&death), at);
                unbound.ingest_frame(std::slice::from_ref(&death), at);
            }
            unbound.restore_from_record(&saved);
            let expected = if revived { "kill" } else { "finish" };
            assert_eq!(t.events.last().unwrap().action, expected);
            assert_eq!(unbound.events.last().unwrap().action, expected);
        }
    }

    #[test]
    fn autosave_before_a_phantom_knock_correction_cannot_restore_it() {
        use crate::match_store::{build_match_record, merge_archive_records};
        let mut t = MatchTracker::new(2);
        let phantom = row(Some(8), Some("SilverFox"), 9, "CedarWolf", StatusKind::Knock, None);
        let kill = row(Some(8), Some("SilverFox"), 9, "CedarWolf", StatusKind::Kill, Some("M416"));
        t.ingest_frame(std::slice::from_ref(&phantom), 15_000);
        t.ingest_frame(std::slice::from_ref(&phantom), 15_250);
        let saved = build_match_record(&t, 15_250, None);
        assert_eq!(saved.events[0].action, "knock");
        t.ingest_frame(std::slice::from_ref(&kill), 15_500);
        // The icon flickered in one slot. No two rows were ever visible together.
        t.ingest_frame(&[phantom], 15_750);
        t.ingest_frame(&[kill], 16_000);
        let corrected = build_match_record(&t, 16_000, None);
        let merged = merge_archive_records(&saved, &corrected);
        for rec in [&corrected, &merged] {
            assert_eq!(rec.events.len(), 1);
            assert_eq!(rec.events[0].action, "kill");
            assert_eq!(rec.teams.iter().find(|c| c.id == 8).unwrap().players[0].knocks, 0);
        }
    }

    #[test]
    fn quick_finish_preserves_a_separate_weaponless_knock() {
        for other in [false, true] {
            let mut t = MatchTracker::new(2);
            let mut hit = row(Some(8), Some("SilverFox"), 9, "CedarWolf", StatusKind::Knock, None);
            let mut kill = hit.clone();
            kill.action = StatusKind::Kill;
            kill.weapon_name = Some("M416".into());
            if other {
                kill.attacker_team = Some(10);
                kill.attacker_name = Some("BlueHeron".into());
            }
            for at in [1000, 1250] { t.ingest_frame(std::slice::from_ref(&hit), at); }
            hit.row_slot = 1;
            let rows = if other { vec![kill] } else { vec![kill, hit] };
            for at in [1500, 1750] { t.ingest_frame(&rows, at); }
            let mut resumed = MatchTracker::new(2);
            resumed.restore_from_session(&SessionState::from_tracker(&t));
            for tracker in [&t, &resumed] {
                assert_eq!(tracker.events.len(), 2);
                assert_eq!(tracker.events[0].action, "knock");
                assert_eq!(tracker.events[1].action, "finish");
            }
        }
    }

    #[test]
    fn stale_knock_after_death_never_resurrects_wiped_team() {
        let mut t = MatchTracker::new(2);
        let d1 = row(Some(17), Some("Cleaner"), 3, "AlphaOne", StatusKind::Kill, None);
        let d2 = row(Some(17), Some("Cleaner"), 3, "BravoTwo", StatusKind::Kill, None);
        let late_knock = row(
            Some(17),
            Some("Cleaner"),
            3,
            "Player#3",
            StatusKind::Knock,
            Some("Frag Grenade"),
        );

        t.ingest_frame(&[d2.clone(), d1.clone()], 1_000);
        t.ingest_frame(&[d2, d1], 1_250);
        // Delayed knock row lingers 3 seconds after both teammates died
        for i in 0..4u64 {
            t.ingest_frame(std::slice::from_ref(&late_knock), 4_000 + i * 250);
        }

        let teams = t.build_teams(6_000);
        let t3 = teams.iter().find(|c| c.id == 3).unwrap();
        assert_eq!(t3.category, "wiped");
        assert_eq!(t3.dead_count, 2);
        assert_eq!(t3.knocked_count, 0);
    }

    #[test]
    fn garbled_clan_tags_and_ocr_ligatures_handled_safely() {
        assert!(names_similar("HammerFace", "HarnmerFacc"));
        assert!(names_similar("[TAG/bravo_99", "[TAG] bravo_99"));
        assert!(names_similar("(TAG!verttank", "[TAG] I vet-tank"));
        assert!(names_similar("ITAGIBravoHero", "[TAG] BravoHero"));
        assert!(is_weak_name("[TAGI"));
        assert!(is_weak_name("ITAGI"));
        assert!(is_weak_name("[TAG] 4"));
        assert!(is_weak_name("Player#7"));
        assert!(!is_weak_name("Hero"));
        assert!(!names_similar("[TAG] AlphaOne", "[TAG] BravoTwo"));
    }

    #[test]
    fn primary_my_nick_does_not_guess_from_squad_slots() {
        let mut t = MatchTracker::new(2);
        // Only teammate's slot was read from bottom-left squad HUD; own nick not yet known
        t.merge_detected_squad_slots(&[(2, "PartnerOnly".to_string())]);
        assert_eq!(t.primary_my_nick(), None);
        // Squad roster still tracks the teammate so team ID & squad stats work
        assert_eq!(t.own_roster(), vec!["PartnerOnly".to_string()]);
        let k = row(
            Some(9),
            Some("PartnerOnly"),
            14,
            "EnemyTarget",
            StatusKind::Kill,
            Some("M416"),
        );
        t.ingest_frame(std::slice::from_ref(&k), 1_000);
        t.ingest_frame(std::slice::from_ref(&k), 1_250);
        assert_eq!(t.my_team_id, Some(9));
        assert!(t.events[0].is_own_team);

        // Once watermark or manual nick arrives, primary_my_nick resolves cleanly
        t.set_detected_my_nick("LocalPlayer");
        assert_eq!(t.primary_my_nick().as_deref(), Some("LocalPlayer"));
    }

    #[test]
    fn restore_from_session_merges_post_startup_events_without_duplicates() {
        let mut before = MatchTracker::new(2);
        before.current_match_id = Some("a1b2c3".into());
        before.started_at_unix = Some(1_700_000_000);
        let e1 = row(Some(1), Some("HeroOne"), 5, "EnemyAlpha", StatusKind::Kill, Some("M416"));
        let e2 = row(Some(1), Some("HeroOne"), 6, "EnemyBravo", StatusKind::Kill, Some("AKM"));
        before.ingest_frame(std::slice::from_ref(&e1), 10_000);
        before.ingest_frame(std::slice::from_ref(&e1), 10_250);
        before.ingest_frame(std::slice::from_ref(&e2), 20_000);
        before.ingest_frame(std::slice::from_ref(&e2), 20_250);

        let saved_session = SessionState {
            unbound: None,
            team_colors: BTreeMap::new(),
            schema_version: 1,
            match_id: Some("a1b2c3".into()),
            archive_key: None,
            reset_from: None,
            provisional: false,
            date: "2023-11-14".into(),
            started_at_unix: 1_700_000_000,
            pre_bind_started_unix: None,
            updated_at_unix: 1_700_000_025,
            team_size: 2,
            my_nick: Some("HeroOne".into()),
            my_team_id: Some(1),
            own_roster: vec!["HeroOne".into()],
            squad_slots: None,
            hud_alive: Some(40),
            min_hud_alive: Some(40),
            max_hud_alive: Some(80),
            events: before.events.clone(),
        };

        // After restart, before Match ID finishes 2 reads, tracker sees both a lingering e2 and a brand-new e3
        let mut after = MatchTracker::new(2);
        let e3 = row(Some(1), Some("HeroOne"), 7, "EnemyGamma", StatusKind::Kill, Some("AUG A3"));
        after.ingest_frame(std::slice::from_ref(&e2), 22_000);
        after.ingest_frame(std::slice::from_ref(&e2), 22_250);
        after.ingest_frame(std::slice::from_ref(&e3), 35_000);
        after.ingest_frame(std::slice::from_ref(&e3), 35_250);
        assert_eq!(after.events.len(), 2);

        after.restore_from_session(&saved_session);
        assert_eq!(after.events.len(), 3);
        let victims: Vec<&str> = after.events.iter().map(|e| e.victim_name.as_str()).collect();
        assert_eq!(victims, vec!["EnemyAlpha", "EnemyBravo", "EnemyGamma"]);
    }

    #[test]
    fn clean_three_char_teammate_nick_gets_own_slot() {
        let mut t = MatchTracker::new(2);
        t.set_detected_my_nick("HeroPlayer");
        t.my_team_id = Some(5);
        let k = row(Some(9), Some("EnemyOne"), 5, "[CLN] Fox", StatusKind::Kill, Some("AKM"));
        for i in 0..4u64 {
            t.ingest_frame(std::slice::from_ref(&k), 1_000 + i * 250);
        }
        assert_eq!(t.events.len(), 1);
        let teams = t.build_teams(3_000);
        let my_t = teams.iter().find(|c| c.id == 5).unwrap();
        assert_eq!(my_t.players.len(), 2);
        assert_eq!(my_t.players[0].name, "HeroPlayer");
        assert_eq!(my_t.players[0].status, "alive");
        assert_eq!(my_t.players[1].name, "[CLN] Fox");
        assert_eq!(my_t.players[1].status, "dead");
    }

    #[test]
    fn recompute_own_team_uses_majority_vote_and_preserves_restored_id() {
        let mut t = MatchTracker::new(2);
        t.set_detected_my_nick("HeroOne");
        t.my_team_id = Some(11);
        t.recompute_own_team();
        assert_eq!(t.my_team_id, Some(11));

        // 1 misread badge (#71) vs 2 correct reads (#11) -> majority vote picks #11
        let bad = row(Some(71), Some("HeroOne"), 3, "VictimAlpha", StatusKind::Kill, Some("M416"));
        let ok1 = row(Some(11), Some("HeroOne"), 4, "HunterBravo", StatusKind::Kill, Some("M416"));
        let ok2 = row(Some(11), Some("HeroOne"), 6, "SniperDelta", StatusKind::Kill, Some("M416"));
        t.ingest_frame(std::slice::from_ref(&bad), 1_000);
        t.ingest_frame(std::slice::from_ref(&bad), 1_250);
        assert_eq!(t.my_team_id, Some(11));
        t.ingest_frame(std::slice::from_ref(&ok1), 2_000);
        t.ingest_frame(std::slice::from_ref(&ok1), 2_250);
        t.ingest_frame(std::slice::from_ref(&ok2), 3_000);
        t.ingest_frame(std::slice::from_ref(&ok2), 3_250);
        assert_eq!(t.events.len(), 3);
        assert_eq!(t.my_team_id, Some(11));
        for (ms, victim) in [(5000, "SilverFox"), (6000, "BlueHeron"), (7000, "RedFinch")] {
            let wrong = row(Some(87), Some("HeroOne"), 7, victim, StatusKind::Kill, Some("M416"));
            t.ingest_frame(std::slice::from_ref(&wrong), ms);
            t.ingest_frame(&[wrong], ms + 250);
        }
        assert_eq!(t.my_team_id, Some(11));
        assert!(t.build_teams(7500).iter().all(|c| c.id != 87));
    }

    #[test]
    fn upgrade_confirmed_event_marks_is_own_team_when_attacker_arrives_late() {
        let mut t = MatchTracker::new(2);
        t.set_detected_my_nick("HeroOne");
        t.my_team_id = Some(4);
        let initial = row(None, None, 9, "TargetGuy", StatusKind::Kill, None);
        let upgraded = row(Some(4), Some("HeroOne"), 9, "TargetGuy", StatusKind::Kill, Some("M416"));
        t.ingest_frame(std::slice::from_ref(&initial), 1_000);
        t.ingest_frame(std::slice::from_ref(&initial), 1_250);
        assert_eq!(t.events.len(), 1);
        assert!(!t.events[0].is_own_team);

        t.ingest_frame(std::slice::from_ref(&upgraded), 1_500);
        assert_eq!(t.events[0].attacker_team, Some(4));
        assert!(t.events[0].is_own_team);
    }

    #[test]
    fn restore_and_merge_dedupes_hud_slots_and_preserves_distinct_teammates() {
        let mut t = MatchTracker::new(4);
        // Live HUD read physical slots 2 and 3 before Match ID bound
        t.merge_detected_squad_slots(&[
            (2, "[TAG] HeroOne".to_string()),
            (3, "BuddyTwo".to_string()),
        ]);
        let sess = SessionState {
            unbound: None,
            team_colors: BTreeMap::new(),
            schema_version: 1,
            match_id: Some("a1b2c3".into()),
            archive_key: None,
            reset_from: None,
            provisional: false,
            date: "2026-12-10".into(),
            started_at_unix: 1_700_000_000,
            pre_bind_started_unix: None,
            updated_at_unix: 1_700_000_010,
            team_size: 4,
            my_nick: Some("HeroOne".into()),
            my_team_id: Some(7),
            own_roster: vec!["HeroOne".into(), "BuddyTwo".into(), "ThirdMate".into()],
            squad_slots: None,
            hud_alive: Some(50),
            min_hud_alive: Some(50),
            max_hud_alive: Some(90),
            events: Vec::new(),
        };
        t.restore_from_session(&sess);
        // Only 3 unique players -> Squad still needs retry for 4th teammate (no duplicates!)
        assert_eq!(t.detected_squad_names().len(), 3);
        assert!(t.squad_needs_retry());
        assert!(t.own_roster().iter().any(|n| n == "[TAG] HeroOne"));
        assert!(t.own_roster().iter().any(|n| n == "ThirdMate"));

        // Distinct 4th teammate arriving at occupied slot 0 should take the remaining free slot
        assert!(t.merge_detected_squad_slots(&[(0, "FourthMate".to_string())]));
        assert_eq!(t.detected_squad_names().len(), 4);
        assert!(!t.squad_needs_retry());

        // Weak clan-tag-only read in a slot still upgrades in place
        let mut t2 = MatchTracker::new(2);
        t2.merge_detected_squad_slots(&[(2, "ITAGI".to_string())]);
        t2.merge_detected_squad_slots(&[(2, "[TAG] PlayerOne".to_string())]);
        assert_eq!(t2.detected_squad_names(), vec!["[TAG] PlayerOne".to_string()]);
    }

    #[test]
    fn restore_preserves_finish_after_knock_against_post_restart_kill_read() {
        let mut before = MatchTracker::new(2);
        before.current_match_id = Some("a1b2c3".into());
        before.started_at_unix = Some(1_700_000_000);
        let knock = row(Some(1), Some("HeroOne"), 5, "EnemyAlpha", StatusKind::Knock, Some("M416"));
        let fin = row(Some(1), Some("HeroOne"), 5, "EnemyAlpha", StatusKind::Kill, Some("M416"));
        before.ingest_frame(std::slice::from_ref(&knock), 10_000);
        before.ingest_frame(std::slice::from_ref(&knock), 10_250);
        before.ingest_frame(std::slice::from_ref(&fin), 18_000);
        before.ingest_frame(std::slice::from_ref(&fin), 18_250);
        assert_eq!(before.events.len(), 2);
        assert_eq!(before.events[1].action, "finish");

        let saved_session = SessionState {
            unbound: None,
            team_colors: BTreeMap::new(),
            schema_version: 1,
            match_id: Some("a1b2c3".into()),
            archive_key: None,
            reset_from: None,
            provisional: false,
            date: "2026-12-10".into(),
            started_at_unix: 1_700_000_000,
            pre_bind_started_unix: None,
            updated_at_unix: 1_700_000_020,
            team_size: 2,
            my_nick: Some("HeroOne".into()),
            my_team_id: Some(1),
            own_roster: vec!["HeroOne".into()],
            squad_slots: None,
            hud_alive: Some(50),
            min_hud_alive: Some(50),
            max_hud_alive: Some(80),
            events: before.events.clone(),
        };

        // After restart, before Match ID binds, the same on-screen kill row is read without seeing the prior knock
        let mut after = MatchTracker::new(2);
        after.ingest_frame(std::slice::from_ref(&fin), 20_000);
        after.ingest_frame(std::slice::from_ref(&fin), 20_250);
        assert_eq!(after.events.len(), 1);
        assert_eq!(after.events[0].action, "kill");

        after.restore_from_session(&saved_session);
        assert_eq!(after.events.len(), 2);
        assert_eq!(after.events[0].action, "knock");
        assert_eq!(after.events[1].action, "finish");
    }

    #[test]
    fn upgrade_confirmed_event_recomputes_my_team_id_majority_vote() {
        let mut t = MatchTracker::new(2);
        t.set_detected_my_nick("HeroOne");
        // No plausible badge yet. Avoid assigning the whole roster to #71.
        let bad = row(Some(71), Some("HeroOne"), 3, "AlphaTarget", StatusKind::Kill, Some("M416"));
        t.ingest_frame(std::slice::from_ref(&bad), 1_000);
        t.ingest_frame(std::slice::from_ref(&bad), 1_250);
        assert_eq!(t.my_team_id, None);
        let cards = t.build_teams(1250);
        assert!(cards.iter().all(|c| c.id != 71));
        assert_eq!(cards.iter().find(|c| c.is_mine).unwrap().total_kills, 1);

        // Two events first confirm without attacker, then upgrade with real team #11 + HeroOne
        let init1 = row(None, None, 4, "BravoScout", StatusKind::Kill, None);
        let upg1 = row(Some(11), Some("HeroOne"), 4, "BravoScout", StatusKind::Kill, Some("M416"));
        let init2 = row(None, None, 6, "DeltaSniper", StatusKind::Kill, None);
        let upg2 = row(Some(11), Some("HeroOne"), 6, "DeltaSniper", StatusKind::Kill, Some("M416"));
        t.ingest_frame(std::slice::from_ref(&init1), 2_000);
        t.ingest_frame(std::slice::from_ref(&init1), 2_250);
        t.ingest_frame(std::slice::from_ref(&upg1), 2_500);
        t.ingest_frame(std::slice::from_ref(&init2), 3_000);
        t.ingest_frame(std::slice::from_ref(&init2), 3_250);
        t.ingest_frame(std::slice::from_ref(&upg2), 3_500);
        assert_eq!(t.events.len(), 3);
        assert_eq!(t.my_team_id, Some(11));
    }

    #[test]
    fn team_card_weapon_keeps_last_firearm_over_throwables() {
        let mut t = MatchTracker::new(2);
        // Player 1: knocks with M416, finishes with Frag Grenade -> card keeps M416, then upgrades to AWM
        let k1 = row(Some(4), Some("AlphaGunner"), 10, "FalconOne", StatusKind::Knock, Some("M416"));
        let mut f1 = row(Some(4), Some("AlphaGunner"), 10, "FalconOne", StatusKind::Kill, Some("Frag Grenade"));
        f1.weapon_icon = Some("weapons/throwable/Item_Weapon_Grenade_C.png".into());
        let k2 = row(Some(4), Some("AlphaGunner"), 11, "ShadowWolf", StatusKind::Kill, Some("AWM"));
        let mut g2 = row(Some(4), Some("AlphaGunner"), 12, "IronBison", StatusKind::Knock, Some("Molotov Cocktail"));
        g2.weapon_icon = Some("weapons/throwable/Item_Weapon_Molotov_C.png".into());
        let mut v2 = row(Some(4), Some("AlphaGunner"), 15, "CobraHawk", StatusKind::Kill, Some("Vehicle"));
        v2.weapon_icon = Some("killfeed/Vehicle.png".into());

        // Player 2: starts with Frag Grenade only -> shows fallback Frag Grenade, then upgrades to AKM
        let mut p2_g = row(Some(4), Some("NadeStarter"), 13, "StormViper", StatusKind::Kill, Some("Frag Grenade"));
        p2_g.weapon_icon = Some("weapons/throwable/Item_Weapon_Grenade_C.png".into());
        let p2_gun = row(Some(4), Some("NadeStarter"), 14, "FrostTiger", StatusKind::Knock, Some("AKM"));

        for (r, ts) in [(k1, 1_000), (f1, 3_000), (p2_g, 5_000)] {
            t.ingest_frame(std::slice::from_ref(&r), ts);
            t.ingest_frame(&[r], ts + 250);
        }
        let teams_mid = t.build_teams(6_000);
        let t4_mid = teams_mid.iter().find(|c| c.id == 4).unwrap();
        let alpha_mid = t4_mid.players.iter().find(|p| p.name == "AlphaGunner").unwrap();
        let nade_mid = t4_mid.players.iter().find(|p| p.name == "NadeStarter").unwrap();
        assert_eq!(alpha_mid.weapon.as_deref(), Some("M416"));
        assert_eq!(nade_mid.weapon.as_deref(), Some("Frag Grenade"));

        for (r, ts) in [(k2, 8_000), (g2, 10_000), (v2, 12_000), (p2_gun, 14_000)] {
            t.ingest_frame(std::slice::from_ref(&r), ts);
            t.ingest_frame(&[r], ts + 250);
        }
        let teams_end = t.build_teams(15_000);
        let t4_end = teams_end.iter().find(|c| c.id == 4).unwrap();
        let alpha_end = t4_end.players.iter().find(|p| p.name == "AlphaGunner").unwrap();
        let nade_end = t4_end.players.iter().find(|p| p.name == "NadeStarter").unwrap();
        assert_eq!(alpha_end.weapon.as_deref(), Some("AWM"));
        assert_eq!(nade_end.weapon.as_deref(), Some("AKM"));
    }

    #[test]
    fn out_of_order_degraded_confirmation_preserves_chronology() {
        let mut t = MatchTracker::new(2);
        // Degraded knock at t=1000 needs 4 hits; clean kill on same victim at t=1250 confirms in 2 hits
        let mut deg_knock = row(None, None, 10, "FalconOne", StatusKind::Knock, Some("M416"));
        deg_knock.is_cause_only = false;
        let clean_kill = row(Some(3), Some("Cleaner"), 10, "FalconOne", StatusKind::Kill, Some("M416"));

        t.ingest_frame(std::slice::from_ref(&deg_knock), 1_000);
        t.ingest_frame(&[clean_kill.clone(), deg_knock.clone()], 1_250);
        assert!(t.ingest_frame(&[clean_kill, deg_knock.clone()], 1_500));
        assert_eq!(t.events.len(), 1);
        assert_eq!(t.events[0].action, "kill");

        // 4th hit confirms the earlier knock at t=1000 -> must insert BEFORE t=1250 and upgrade kill -> finish
        t.clear_feed();
        assert!(t.ingest_frame(std::slice::from_ref(&deg_knock), 1_750));
        assert_eq!(t.events.len(), 2);
        assert_eq!(t.events[0].at_ms, 1_000);
        assert_eq!(t.events[0].action, "knock");
        assert_eq!(t.events[1].at_ms, 1_250);
        assert_eq!(t.events[1].action, "finish");

        let mut saved = MatchTracker::new(2);
        let earlier = row(Some(6), Some("Birch"), 9, "Pine", StatusKind::Kill, Some("M416"));
        saved.ingest_frame(std::slice::from_ref(&earlier), 100);
        saved.ingest_frame(&[earlier], 350);
        t.restore_from_session(&SessionState::from_tracker(&saved));
        let visible: Vec<_> = t.events.iter().filter(|e| e.id >= t.feed_from_id.unwrap()).collect();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].action, "knock");
    }

    #[test]
    fn clean_three_char_nick_not_swallowed_by_teammate_kill() {
        let mut t = MatchTracker::new(2);
        let k1 = row(Some(8), Some("Sprayer"), 5, "[CLN] Fox", StatusKind::Kill, Some("M416"));
        let k2 = row(Some(8), Some("Sprayer"), 5, "AlphaSniper", StatusKind::Kill, Some("M416"));

        t.ingest_frame(std::slice::from_ref(&k1), 1_000);
        assert!(t.ingest_frame(std::slice::from_ref(&k1), 1_250));
        t.ingest_frame(&[], 5_000);
        t.ingest_frame(std::slice::from_ref(&k2), 6_000);
        assert!(t.ingest_frame(std::slice::from_ref(&k2), 6_250));

        assert_eq!(t.events.len(), 2);
        let teams = t.build_teams(7_000);
        let t5 = teams.iter().find(|c| c.id == 5).unwrap();
        assert_eq!(t5.dead_count, 2);
        assert_eq!(t5.category, "wiped");
        let t8 = teams.iter().find(|c| c.id == 8).unwrap();
        assert_eq!(t8.total_kills, 2);
    }

    #[test]
    fn placeholder_slots_and_confirmed_unknown_alive_behave_accurately() {
        // 1. Finish on [Alpha(alive), Bravo(knocked)] via placeholder Player#5 must kill Bravo, not Alpha
        let mut t = MatchTracker::new(2);
        let a_act = row(Some(5), Some("AlphaPlayer"), 9, "OtherVictim", StatusKind::Knock, Some("M416"));
        let b_kn = row(Some(8), Some("AttackerX"), 5, "BravoPlayer", StatusKind::Knock, Some("AKM"));
        let b_fin = row(Some(8), Some("AttackerX"), 5, "Player#5", StatusKind::Kill, None);
        for (r, ts) in [(a_act, 1_000), (b_kn, 2_000)] {
            t.ingest_frame(std::slice::from_ref(&r), ts);
            t.ingest_frame(&[r], ts + 250);
        }
        for i in 0..4u64 {
            t.ingest_frame(std::slice::from_ref(&b_fin), 4_000 + i * 250);
        }
        let teams = t.build_teams(6_000);
        let t5 = teams.iter().find(|c| c.id == 5).unwrap();
        let alpha = t5.players.iter().find(|p| p.name == "AlphaPlayer").unwrap();
        let bravo = t5.players.iter().find(|p| p.name == "BravoPlayer").unwrap();
        assert_eq!(alpha.status, "alive");
        assert_eq!(bravo.status, "dead");

        // 2. Squad with 2 known players: P1 alive + P2 knocked does NOT set confirmed_unknown_alive
        let mut sq = MatchTracker::new(4);
        let p1 = row(Some(7), Some("SquadLead"), 2, "TargetOne", StatusKind::Knock, Some("M416"));
        let p2 = row(Some(3), Some("SniperGuy"), 7, "SquadMate", StatusKind::Knock, Some("Kar98k"));
        for (r, ts) in [(p1, 1_000), (p2, 2_000)] {
            sq.ingest_frame(std::slice::from_ref(&r), ts);
            sq.ingest_frame(&[r], ts + 250);
        }
        let sq_teams = sq.build_teams(3_000);
        let t7 = sq_teams.iter().find(|c| c.id == 7).unwrap();
        assert!(!t7.confirmed_unknown_alive);
    }

    #[test]
    fn reset_clears_detected_my_nick_and_glitches_require_two_reads() {
        let mut t = MatchTracker::new(2);
        assert!(t.set_detected_my_nick("HeroOne"));
        assert_eq!(t.detected_my_nick.as_deref(), Some("HeroOne"));
        // Single-frame longer dissimilar OCR glitch must NOT wedge detected_my_nick
        assert!(!t.set_detected_my_nick("GlitchGarbage9999"));
        assert_eq!(t.detected_my_nick.as_deref(), Some("HeroOne"));
        // Two consistent reads of a real new account DO switch it
        assert!(!t.set_detected_my_nick("SecondAccount"));
        assert!(t.set_detected_my_nick("SecondAccount"));
        assert_eq!(t.detected_my_nick.as_deref(), Some("SecondAccount"));
        // reset() clears detected_my_nick
        t.reset();
        assert_eq!(t.detected_my_nick, None);
    }

    #[test]
    fn name_consensus_reconstructs_per_char_and_preserves_clan_tags() {
        // 3 samples each with a different 1-char OCR typo -> reconstructs exact "SagexTV"
        let votes = vec![
            ("SaqexTV".to_string(), 1),
            ("SagekTV".to_string(), 1),
            ("SagexTv".to_string(), 1),
        ];
        assert_eq!(resolve_name_consensus(&votes).as_deref(), Some("SagexTV"));

        // Majority vote beats an outlier longer OCR stutter
        let majority = vec![
            ("CometFace".to_string(), 3),
            ("Cornettfacc".to_string(), 1),
        ];
        assert_eq!(resolve_name_consensus(&majority).as_deref(), Some("CometFace"));

        // Preserves clean clan tag prefix when supported alongside core votes
        let with_clan = vec![
            ("[FRAC] SagexTV".to_string(), 2),
            ("SaqexTV".to_string(), 1),
            ("SagexTV".to_string(), 2),
        ];
        assert_eq!(
            resolve_name_consensus(&with_clan).as_deref(),
            Some("[FRAC] SagexTV")
        );
    }

    #[test]
    fn ambiguous_attacker_keeps_kills_after_session_reload() {
        let mut tracker = MatchTracker::new(2);
        for (i, (name, width, victim)) in [
            ("AAAAAA", 58, "Falcon"), ("BBBBBB", 98, "Mountain"), ("XZXZXZ", 98, "Rival"),
        ].into_iter().enumerate() {
            let mut r = row(Some(1), Some(name), 12 + i as u8, victim, StatusKind::Kill, Some("M416"));
            r.attacker_width_px = width;
            let at = 1000 + i as u64 * 7000;
            tracker.ingest_frame(std::slice::from_ref(&r), at);
            tracker.ingest_frame(&[r], at + 250);
        }

        let json = serde_json::to_string(&SessionState::from_tracker(&tracker)).unwrap();
        let mut resumed = MatchTracker::new(2);
        resumed.restore_from_session(&serde_json::from_str(&json).unwrap());
        for t in [&tracker, &resumed] {
            let teams = t.build_teams(16_000);
            let duo = teams.iter().find(|c| c.id == 1).unwrap();
            assert_eq!(duo.players[0].kills, 1);
            assert_eq!(duo.players[1].kills, 2);
        }
    }

    #[test]
    fn full_team_scoring_prefers_alive_slot_width_anchors_and_supports_recall() {
        let mut t = MatchTracker::new(2);
        // Team #11 Duo: AlphaOne (width 62) dies at t=5s; LongSniperGuy (width 98) stays alive
        let mut k_alpha = row(Some(11), Some("AlphaOne"), 20, "FalconOne", StatusKind::Kill, Some("AKM"));
        k_alpha.attacker_width_px = 62;
        let mut d_alpha = row(Some(9), Some("KillerNine"), 11, "AlphaOne", StatusKind::Kill, Some("M416"));
        d_alpha.victim_width_px = 62;
        let mut k_sniper = row(
            Some(11),
            Some("LongSniperGuy"),
            21,
            "ShadowWolf",
            StatusKind::Kill,
            Some("Kar98k"),
        );
        k_sniper.attacker_width_px = 98;

        for (r, ts) in [(k_alpha, 1_000), (d_alpha, 5_000), (k_sniper, 7_000)] {
            t.ingest_frame(std::slice::from_ref(&r), ts);
            t.ingest_frame(&[r], ts + 250);
        }

        // At t=12s (7s after AlphaOne died), team #11 gets a kill with a heavily garbled OCR nick
        // matching LongSniperGuy's pixel width -> must go to ALIVE LongSniperGuy, NOT dead AlphaOne!
        let mut garbled = row(Some(11), Some("$13x_q!"), 22, "IronBison", StatusKind::Kill, Some("Kar98k"));
        garbled.attacker_width_px = 97;
        t.ingest_frame(std::slice::from_ref(&garbled), 12_000);
        t.ingest_frame(&[garbled], 12_250);

        let (teams_mid, events_mid) = t.build_teams_and_canonical_events(true);
        let t11 = teams_mid.iter().find(|c| c.id == 11).unwrap();
        let alpha = t11.players.iter().find(|p| p.name == "AlphaOne").unwrap();
        let sniper = t11.players.iter().find(|p| p.name == "LongSniperGuy").unwrap();
        assert_eq!(alpha.status, "dead");
        assert_eq!(alpha.kills, 1);
        assert_eq!(sniper.status, "alive");
        assert_eq!(sniper.kills, 2);
        // Garbled attacker name in the Match Log is canonicalized to LongSniperGuy
        assert_eq!(events_mid.last().unwrap().attacker_name.as_deref(), Some("LongSniperGuy"));

        // After 60s (Blue Chip recall window), exact AlphaOne kill must still mark AlphaOne recalled
        let mut recalled = row(Some(11), Some("AlphaOne"), 23, "CobraHawk", StatusKind::Kill, Some("M416"));
        recalled.attacker_width_px = 62;
        t.ingest_frame(std::slice::from_ref(&recalled), 70_000);
        t.ingest_frame(&[recalled], 70_250);

        let teams_end = t.build_teams(71_000);
        let t11_end = teams_end.iter().find(|c| c.id == 11).unwrap();
        let alpha_end = t11_end.players.iter().find(|p| p.name == "AlphaOne").unwrap();
        assert_eq!(alpha_end.status, "recalled");
        assert_eq!(alpha_end.kills, 2);
    }

    #[test]
    fn match_log_canonicalizes_slot_consensus_without_merging_distinct_teammates() {
        let mut t = MatchTracker::new(2);
        // Team #11 player 1 gets 3 events with different 1-char OCR typos (all 7 chars, same width)
        // -> per-char consensus unifies to "SagexTV" across cards & feed!
        let mut e1 = row(Some(11), Some("SaqexTV"), 30, "FalconOne", StatusKind::Kill, Some("M416"));
        e1.attacker_width_px = 58;
        let mut e2 = row(Some(11), Some("SagekTV"), 31, "ShadowWolf", StatusKind::Kill, Some("M416"));
        e2.attacker_width_px = 59;
        let mut e3 = row(Some(11), Some("SagexTv"), 32, "IronBison", StatusKind::Kill, Some("M416"));
        e3.attacker_width_px = 58;
        // Distinct clean teammate sharing suffix on team #15 must NEVER merge into a single slot
        let mut d1 = row(Some(15), Some("TeamLionTV"), 33, "StormViper", StatusKind::Kill, Some("AKM"));
        d1.attacker_width_px = 76;
        d1.consensus_verified = true;
        let mut d2 = row(Some(15), Some("TeamBearTV"), 34, "FrostTiger", StatusKind::Kill, Some("AKM"));
        d2.attacker_width_px = 76;
        d2.consensus_verified = true;

        for (r, ts) in [
            (e1, 1_000),
            (e2, 4_000),
            (e3, 7_000),
            (d1, 10_000),
            (d2, 13_000),
        ] {
            t.ingest_frame(std::slice::from_ref(&r), ts);
            t.ingest_frame(&[r], ts + 250);
        }

        let (teams, canon_events) = t.build_teams_and_canonical_events(true);
        let t11 = teams.iter().find(|c| c.id == 11).unwrap();
        assert_eq!(t11.players.len(), 1);
        assert_eq!(t11.players[0].name, "SagexTV");
        assert_eq!(t11.players[0].kills, 3);
        for ev in canon_events.iter().filter(|e| e.attacker_team == Some(11)) {
            assert_eq!(ev.attacker_name.as_deref(), Some("SagexTV"));
        }

        let t15 = teams.iter().find(|c| c.id == 15).unwrap();
        assert_eq!(t15.players.len(), 2);
        assert!(t15.players.iter().any(|p| p.name == "TeamLionTV"));
        assert!(t15.players.iter().any(|p| p.name == "TeamBearTV"));
    }

    #[test]
    fn roster_badge_correction_keeps_teamkills_same_team_and_restore_preserves_live_slots() {
        let mut t = MatchTracker::new(2);
        t.detected_my_nick = Some("HeroOne".into());
        t.merge_detected_squad_slots(&[(0, "HeroOne".into()), (1, "BuddyTwo".into())]);
        // Establish own team #18 via majority events before a misread-badge (#1) teamkill
        for (i, vic) in [(2u8, "EnemyAlpha"), (3, "EnemyBravo")] {
            let k = row(Some(18), Some("HeroOne"), i, vic, StatusKind::Kill, Some("M416"));
            t.ingest_frame(std::slice::from_ref(&k), 1_000 + i as u64 * 1_000);
            t.ingest_frame(&[k], 1_250 + i as u64 * 1_000);
        }
        assert_eq!(t.my_team_id, Some(18));
        // Teamkill where both badges were misread as #1 must stay same-team (#18 -> #18)
        let tk = row(Some(1), Some("HeroOne"), 1, "BuddyTwo", StatusKind::Kill, Some("Frag Grenade"));
        t.ingest_frame(std::slice::from_ref(&tk), 6_000);
        t.ingest_frame(&[tk], 6_250);
        let (teams, events) = t.build_teams_and_canonical_events(true);
        let tk_ev = events.last().unwrap();
        assert_eq!(tk_ev.attacker_team, Some(18));
        assert_eq!(tk_ev.victim_team, 18);
        assert!(teams.iter().all(|c| c.id != 1));
        let mine = teams.iter().find(|c| c.id == 18).unwrap();
        assert_eq!(mine.total_kills, 2);
        assert!(mine.players.iter().any(|p| p.name == "BuddyTwo" && p.status == "dead"));

        // Restoring session with extra manual_nicknames must not bake OldFriend into detected_squad_slots
        let mut live = MatchTracker::new(2);
        live.set_manual_nicknames(&["HeroOne".into(), "OldFriend".into()]);
        live.detected_my_nick = Some("HeroOne".into());
        let saved = SessionState::from_tracker(&live);
        let mut restored = MatchTracker::new(2);
        restored.set_manual_nicknames(&["HeroOne".into(), "OldFriend".into()]);
        restored.restore_from_session(&saved);
        assert!(restored.detected_squad_names().is_empty());
        assert!(restored.squad_needs_retry());
    }

    #[test]
    fn glued_clan_tag_ocr_glitch_and_drifting_knock_badge_do_not_spawn_phantom_team() {
        assert!(matches_roster_badge("[AtlRecrent", "[A1] Recrent"));
        assert!(matches_roster_badge("IAtJRecrent", "[A1] Recrent"));
        assert!(matches_roster_badge("(AllRecrent", "[A1] Recrent"));
        assert!(matches_roster_badge(
            "[42] RUIKomandirgrjbovlO",
            "[42] RUIKornandtrqrjbovlO"
        ));
        assert!(!matches_roster_badge("[BB] Recrent", "[A1] Recrent"));
        assert!(!matches_roster_badge("[BBlRecrent", "[A1] Recrent"));

        // Reproduce lingering knock shifting slots with >1s OCR gap and badge drift (#37 -> #32)
        let mut t = MatchTracker::new(2);
        t.merge_detected_squad_slots(&[(0, "[A1] Recrent".into())]);
        let mut k1 = row(Some(37), Some("[AllRecrent"), 6, "[VI-H] SirTireless", StatusKind::Knock, None);
        k1.attacker_width_px = 92;
        k1.victim_width_px = 110;
        t.ingest_frame(std::slice::from_ref(&k1), 10_000);
        k1.attacker_name = Some("Recrent".into());
        t.ingest_frame(std::slice::from_ref(&k1), 10_530);
        assert_eq!(t.events.len(), 1);

        // 1.05s later on shifted slot, badge drifts to #32 and glued tag glitches to [AtlRecrent
        let mut k_drift = k1.clone();
        k_drift.attacker_team = Some(32);
        k_drift.attacker_name = Some("[AtlRecrent".into());
        k_drift.victim_name = "[VI-H] StrTtreless".into();
        t.ingest_frame(std::slice::from_ref(&k_drift), 11_580);
        t.ingest_frame(std::slice::from_ref(&k_drift), 12_100);
        assert_eq!(t.events.len(), 1);
        let (cards, _) = t.build_teams_and_canonical_events(true);
        assert!(!cards.iter().any(|c| c.id == 32));

        // Non-own-squad enemy knock whose attacker badge drifts (#19 -> #13) also stays deduplicated
        let mut e1 = row(Some(19), Some("[SOS] frogqfx"), 36, "AZOV_TOP", StatusKind::Knock, Some("Micro Uzi"));
        e1.attacker_width_px = 96;
        e1.victim_width_px = 70;
        t.ingest_frame(std::slice::from_ref(&e1), 20_000);
        t.ingest_frame(std::slice::from_ref(&e1), 20_250);
        let mut e_drift = e1.clone();
        e_drift.attacker_team = Some(13);
        e_drift.attacker_name = Some("[SOS] froqqfx".into());
        t.ingest_frame(std::slice::from_ref(&e_drift), 21_500);
        t.ingest_frame(std::slice::from_ref(&e_drift), 21_750);
        assert_eq!(t.events.len(), 2);
        let (cards2, _) = t.build_teams_and_canonical_events(true);
        assert!(!cards2.iter().any(|c| c.id == 13));
    }

    #[test]
    fn clipped_attacker_and_same_team_ocr_glitch_do_not_duplicate_knock() {
        assert!(is_clipped_edge_upgrade("ecax", "CecaX"));
        assert!(is_clipped_edge_upgrade("mran4233", "Imran4233"));
        assert!(!is_clipped_edge_upgrade("BaSkan66", "QBaSkan66"));
        assert!(!is_clipped_edge_upgrade("ecax", "eecax"));
        assert_eq!(
            resolve_name_consensus(&[("ecax".to_string(), 1), ("CecaX".to_string(), 1)]).as_deref(),
            Some("CecaX")
        );

        // Scenario 1: clipped initial read ("ecax"), then "CecaX", then "COcaX" glitch, then consensus
        let mut t = MatchTracker::new(2);
        let mut f_no_atk = row(Some(12), None, 48, "BaSkan06", StatusKind::Knock, None);
        f_no_atk.headshot = true;
        f_no_atk.victim_width_px = 77;
        for ms in [10_000, 10_250, 10_500] {
            t.ingest_frame(std::slice::from_ref(&f_no_atk), ms);
        }
        let mut f_clipped = row(Some(12), Some("ecax"), 48, "BaSkan66", StatusKind::Knock, Some("MP9"));
        f_clipped.headshot = true;
        f_clipped.attacker_width_px = 97;
        f_clipped.victim_width_px = 77;
        t.ingest_frame(std::slice::from_ref(&f_clipped), 10_750);
        assert_eq!(t.events.len(), 1);

        let mut f_clean = row(Some(12), Some("CecaX"), 48, "BaSkan66", StatusKind::Knock, None);
        f_clean.attacker_width_px = 119;
        f_clean.victim_width_px = 77;
        t.ingest_frame(std::slice::from_ref(&f_clean), 11_250);
        assert_eq!(t.events[0].attacker_name.as_deref(), Some("CecaX"));

        let mut f_glitch = row(Some(12), Some("COcaX"), 48, "BaSkan66", StatusKind::Knock, None);
        f_glitch.attacker_width_px = 119;
        f_glitch.victim_width_px = 77;
        t.ingest_frame(std::slice::from_ref(&f_glitch), 11_510);
        t.ingest_frame(std::slice::from_ref(&f_glitch), 11_760);

        let mut f_verified = f_clean.clone();
        f_verified.consensus_verified = true;
        t.ingest_frame(std::slice::from_ref(&f_verified), 12_020);

        // Trailing icon bleed ("QBaSkan66") must never overwrite the locked victim name
        let mut f_bleed = row(Some(12), None, 48, "QBaSkan66", StatusKind::Knock, None);
        f_bleed.victim_width_px = 77;
        t.ingest_frame(std::slice::from_ref(&f_bleed), 12_270);

        assert_eq!(t.events.len(), 1);
        assert_eq!(t.events[0].attacker_name.as_deref(), Some("CecaX"));
        assert_eq!(t.events[0].victim_name, "BaSkan66");

        // Scenario 2: clipped "ecax" goes straight to "COcaX" without an intervening "CecaX" frame
        let mut t2 = MatchTracker::new(2);
        t2.ingest_frame(std::slice::from_ref(&f_clipped), 10_000);
        t2.ingest_frame(std::slice::from_ref(&f_clipped), 10_250);
        assert_eq!(t2.events.len(), 1);
        t2.ingest_frame(std::slice::from_ref(&f_glitch), 10_510);
        t2.ingest_frame(std::slice::from_ref(&f_glitch), 10_760);
        t2.ingest_frame(std::slice::from_ref(&f_clean), 11_010);
        assert_eq!(t2.events.len(), 1);
        assert_eq!(t2.events[0].attacker_name.as_deref(), Some("CecaX"));

        // Distinct same-team attacker with unrelated name still stays distinct
        let mut f_other = row(Some(12), Some("OtherTeammate"), 48, "BaSkan66", StatusKind::Knock, None);
        f_other.victim_width_px = 77;
        t2.ingest_frame(std::slice::from_ref(&f_other), 11_260);
        t2.ingest_frame(std::slice::from_ref(&f_other), 11_510);
        assert_eq!(t2.events.len(), 2);
    }

    #[test]
    fn clan_ocr_typo_and_death_flicker_do_not_split_or_duplicate() {
        assert!(!conflicting_clans("[RM37] Xjbnremjc_37", "[BM37] Xjbnremjc_37"));
        assert!(!conflicting_clans("[8B] Xr3gjDcK6if_cNfh", "[BB] Xr3qjDoK61f-cNfh"));
        assert!(!conflicting_clans("[ZOOZ] NL7X", "[2002] NLiX"));
        assert!(conflicting_clans("[ABC] PlayerOne", "[XYZ] PlayerOne"));
        assert!(is_clan_tag_only("ILIVEi"));
        assert!(is_clan_tag_only("iLivEi"));
        assert!(is_clan_tag_only("ILIVEI"));
        assert!(is_weak_name("ÉÄBo-"));

        // Simultaneous victim badge flicker (#30 -> #33) + weapon flicker (Kar98k -> Mosin-Nagant)
        let mut t = MatchTracker::new(2);
        let mut k1 = row(
            Some(13),
            Some("[LIVE] EjnxitDjcwje"),
            30,
            "[8B] Xr3gjDcK6if_cNfh",
            StatusKind::Kill,
            Some("Kar98k"),
        );
        k1.headshot = true;
        t.ingest_frame(std::slice::from_ref(&k1), 146_000);
        t.ingest_frame(std::slice::from_ref(&k1), 146_250);
        assert_eq!(t.events.len(), 1);

        let mut k2 = row(
            Some(13),
            Some("[LIVE] EjnxitDjcwje"),
            33,
            "[BB] Xr3qjDoK61f-cNfh",
            StatusKind::Kill,
            Some("Mosin-Nagant"),
        );
        k2.headshot = true;
        t.ingest_frame(std::slice::from_ref(&k2), 149_500);
        t.ingest_frame(std::slice::from_ref(&k2), 149_750);
        assert_eq!(t.events.len(), 1);

        // Short 3-char all-caps attacker glitch ("RGJ") + weapon flicker on same HS knock merges cleanly
        let mut n1 = row(Some(28), Some("RGJ"), 22, "Sjtisxbj", StatusKind::Knock, Some("MG3"));
        n1.headshot = true;
        n1.victim_width_px = 60;
        t.ingest_frame(std::slice::from_ref(&n1), 206_000);
        t.ingest_frame(std::slice::from_ref(&n1), 206_250);
        assert_eq!(t.events.len(), 2);

        let mut n2 = row(Some(28), Some("[KG] rEyo_-"), 22, "Sjttsxbj", StatusKind::Knock, Some("AUG A3"));
        n2.headshot = true;
        n2.victim_width_px = 60;
        t.ingest_frame(std::slice::from_ref(&n2), 207_000);
        t.ingest_frame(std::slice::from_ref(&n2), 207_250);
        assert_eq!(t.events.len(), 2);
    }

    #[test]
    fn post_death_stale_knock_dropped_and_higher_score_weapon_upgrades() {
        let mut t = MatchTracker::new(4);
        // 1. Victim finishes/dies at t=10s -> lingering knock first seen at t=11s is dropped
        let death = row(Some(8), Some("[POP] Xrjpsxot00786"), 3, "WFHF08", StatusKind::Kill, None);
        t.ingest_frame(std::slice::from_ref(&death), 10_000);
        t.ingest_frame(std::slice::from_ref(&death), 10_250);
        assert_eq!(t.events.len(), 1);

        let stale_knock = row(Some(8), Some("[POP] Xrjpsxot00786"), 3, "WFHF08", StatusKind::Knock, None);
        t.ingest_frame(std::slice::from_ref(&stale_knock), 11_000);
        t.ingest_frame(std::slice::from_ref(&stale_knock), 11_250);
        assert_eq!(t.events.len(), 1, "stale knock first seen after death must be dropped");

        // 2. Weak first-frame weapon (AKM 0.65) upgrades to stronger later weapon (ACE32 0.81)
        let mut w1 = row(Some(8), Some("[ROB] Txr_Eipresxid"), 7, "Ulynbjcggfy88", StatusKind::Kill, Some("AKM"));
        w1.weapon_score = 0.65;
        t.ingest_frame(std::slice::from_ref(&w1), 20_000);
        t.ingest_frame(std::slice::from_ref(&w1), 20_250);
        assert_eq!(t.events.len(), 2);
        assert_eq!(t.events[1].weapon_name.as_deref(), Some("AKM"));

        let mut w2 = row(Some(8), Some("[ROB] Txr_Eipresxid"), 7, "Ulynbjcggfy88", StatusKind::Kill, Some("ACE32"));
        w2.weapon_score = 0.81;
        t.ingest_frame(std::slice::from_ref(&w2), 20_500);
        assert_eq!(t.events[1].weapon_name.as_deref(), Some("ACE32"));

        // 3. Bluezone cause overrides phantom weapon + team badge when attacker name was None
        let mut bz1 = row(Some(8), None, 13, "NjoHFhiC96", StatusKind::Knock, Some("Win94"));
        bz1.weapon_score = 0.66;
        for ts in [30_000, 30_250, 30_500, 30_750] {
            t.ingest_frame(std::slice::from_ref(&bz1), ts);
        }
        assert_eq!(t.events.len(), 3);
        let mut bz2 = row(None, None, 13, "NjoHFhiC96", StatusKind::Knock, Some("Bluezone"));
        bz2.is_cause_only = true;
        bz2.weapon_score = 0.77;
        t.ingest_frame(std::slice::from_ref(&bz2), 31_000);
        assert_eq!(t.events[2].weapon_name.as_deref(), Some("Bluezone"));
        assert_eq!(t.events[2].attacker_team, None);
    }

    #[test]
    fn noisy_gray_knock_weapon_and_name_flicker_deduplicates_cleanly() {
        let mut t = MatchTracker::new(4);
        let mut f1 = row(Some(18), Some("[6666] Djpsmipwjy_"), 2, "Sjrgos", StatusKind::Knock, Some("S12K"));
        f1.victim_width_px = 76;
        f1.weapon_score = 0.72;
        t.ingest_frame(std::slice::from_ref(&f1), 50_000);
        t.ingest_frame(std::slice::from_ref(&f1), 50_250);
        assert_eq!(t.events.len(), 1);

        let mut f2 = row(Some(18), Some("[6666] Djpsmipwjy_"), 2, "Sjhocbrrds", StatusKind::Knock, Some("Beryl"));
        f2.victim_width_px = 76;
        f2.weapon_score = 0.78;
        t.ingest_frame(std::slice::from_ref(&f2), 51_000);
        t.ingest_frame(std::slice::from_ref(&f2), 51_250);
        assert_eq!(t.events.len(), 1);
        assert_eq!(t.events[0].victim_name, "Sjhocbrrds");
        assert_eq!(t.events[0].weapon_name.as_deref(), Some("Beryl"));
    }

    #[test]
    fn victim_team_badge_voting_overrides_fade_in_glitch_and_fixes_finish() {
        let mut t = MatchTracker::new(4);
        // 2 early/degraded fade-in frames read badge #19 instead of #13
        let mut f1 = row(None, None, 19, "IN90", StatusKind::Knock, Some("Bluezone"));
        f1.is_cause_only = true;
        f1.weapon_score = 0.61;
        f1.victim_width_px = 78;
        let mut f2 = row(None, None, 19, "e;joHFhiC96", StatusKind::Knock, Some("Bluezone"));
        f2.is_cause_only = true;
        f2.weapon_score = 0.63;
        f2.victim_width_px = 78;
        // Clean frames read true badge #13 and full nickname
        let mut f3 = row(None, None, 13, "NjoHFhIC96", StatusKind::Knock, Some("Bluezone"));
        f3.is_cause_only = true;
        f3.weapon_score = 0.89;
        f3.victim_width_px = 78;

        t.ingest_frame(std::slice::from_ref(&f1), 100_000);
        t.ingest_frame(std::slice::from_ref(&f2), 100_250);
        t.ingest_frame(std::slice::from_ref(&f3), 100_500);
        t.ingest_frame(std::slice::from_ref(&f3), 100_750);
        assert_eq!(t.events.len(), 1);
        assert_eq!(t.events[0].victim_team, 13, "clean #13 frames must outvote fade-in #19 glitch");
        assert_eq!(t.events[0].victim_name, "NjoHFhIC96");

        // Subsequent Bluezone death on #13 now correctly classifies as finish
        let mut fin = row(None, None, 13, "NjoHFhiC96", StatusKind::Kill, Some("Bluezone"));
        fin.is_cause_only = true;
        fin.weapon_score = 0.90;
        t.ingest_frame(std::slice::from_ref(&fin), 114_000);
        t.ingest_frame(std::slice::from_ref(&fin), 114_250);
        assert_eq!(t.events.len(), 2);
        assert_eq!(t.events[1].action, "finish");
    }

    #[test]
    fn degraded_fadeout_frame_cannot_overwrite_confirmed_weapon() {
        let mut t = MatchTracker::new(4);
        let mut clean = row(Some(7), Some("Mytnx25"), 11, "[66] Eofcpgeofd", StatusKind::Knock, Some("MP5K"));
        clean.weapon_score = 0.68;
        clean.victim_width_px = 96;
        for (i, ts) in [2_000u64, 2_250, 2_500, 2_750, 3_000].iter().enumerate() {
            clean.weapon_score = if i == 4 { 0.71 } else { 0.68 };
            t.ingest_frame(std::slice::from_ref(&clean), *ts);
        }
        assert_eq!(t.events.len(), 1);
        assert_eq!(t.events[0].weapon_name.as_deref(), Some("MP5K"));

        // Single fading-out degraded frame (atk=None, vic="36") with slightly higher bogus Skorpion score
        let mut fade = row(Some(7), None, 11, "36", StatusKind::Knock, Some("Skorpion"));
        fade.weapon_score = 0.74;
        fade.victim_width_px = 96;
        t.ingest_frame(std::slice::from_ref(&fade), 3_500);
        assert_eq!(
            t.events[0].weapon_name.as_deref(),
            Some("MP5K"),
            "degraded fade-out frame must never overwrite a multi-frame confirmed weapon"
        );
    }

    #[test]
    fn confirmed_bluezone_clears_phantom_attacker_and_blocks_later_re_injection() {
        let mut t = MatchTracker::new(2);
        // Bright-sky frames misread "Play Zone" as a phantom left badge #20 + "ne.5"
        let f1 = row(Some(20), Some("ne.5"), 34, "Ejpinjl_9", StatusKind::Kill, None);
        t.ingest_frame(std::slice::from_ref(&f1), 10_000);
        t.ingest_frame(std::slice::from_ref(&f1), 10_250);
        assert_eq!(t.events.len(), 1);
        assert_eq!(t.events[0].attacker_team, Some(20));

        // Clean Bluezone frame clears phantom attacker team & name
        let older = crate::match_store::build_match_record(&t, 10_250, None);
        let mut bz = row(None, None, 34, "Ejpinjl_9", StatusKind::Kill, Some("Bluezone"));
        bz.is_cause_only = true;
        bz.weapon_score = 0.90;
        t.ingest_frame(std::slice::from_ref(&bz), 10_500);
        assert_eq!(t.events[0].weapon_name.as_deref(), Some("Bluezone"));
        assert_eq!(t.events[0].attacker_team, None);
        assert_eq!(t.events[0].attacker_name, None);

        // Subsequent sky-glitch frame with weap=none must NEVER re-inject phantom #86 / "ryZone.5"
        let mut glitch = row(Some(86), Some("ryZone.5"), 34, "Ejpinjl_9", StatusKind::Kill, None);
        glitch.headshot = true;
        t.ingest_frame(std::slice::from_ref(&glitch), 10_750);
        assert_eq!(t.events[0].weapon_name.as_deref(), Some("Bluezone"));
        assert_eq!(t.events[0].attacker_team, None);
        assert_eq!(t.events[0].attacker_name, None);
        assert!(!t.events[0].headshot);

        let newer = crate::match_store::build_match_record(&t, 10_750, None);
        let merged = crate::match_store::merge_archive_records(&older, &newer);
        assert_eq!(merged.events.len(), 1);
        assert_eq!(merged.events[0].attacker_team, None);
        assert_eq!(merged.events[0].attacker_name, None);
        t.restore_from_record(&older);
        assert_eq!(t.events.len(), 1);
        assert_eq!(t.events[0].weapon_name.as_deref(), Some("Bluezone"));
        assert_eq!(t.events[0].attacker_team, None);
        // Two independent player reads survive a stray zone icon.
        let pvp = row(Some(21), Some("Fox"), 16, "CedarWolf", StatusKind::Kill, Some("M416"));
        bz.victim_team = 16;
        bz.victim_name = "CedarWolf".into();
        bz.weapon_score = 0.99;
        t.ingest_frame(std::slice::from_ref(&pvp), 12_000);
        t.ingest_frame(std::slice::from_ref(&pvp), 12_125);
        t.ingest_frame(std::slice::from_ref(&bz), 12_250);
        t.ingest_frame(&[bz], 12_500);
        assert_eq!(t.events[1].attacker_name.as_deref(), Some("Fox"));
        assert_eq!(t.events[1].weapon_name.as_deref(), Some("M416"));

        // The inverse sequence needs two compatible armed reads.
        let mut reversed = MatchTracker::new(2);
        let mut zone = row(None, None, 16, "CedarWolf", StatusKind::Kill, Some("Bluezone"));
        zone.is_cause_only = true;
        reversed.ingest_frame(&[zone], 1000);
        reversed.ingest_frame(std::slice::from_ref(&pvp), 1250);
        assert_eq!(reversed.events[0].attacker_team, None);
        let saved = crate::match_store::build_match_record(&reversed, 1250, None);
        let mut single = MatchTracker::new(2);
        let no_weapon = row(Some(21), Some("Fox"), 16, "CedarWolf", StatusKind::Kill, None);
        single.ingest_frame(&[no_weapon], 1000);
        single.ingest_frame(std::slice::from_ref(&pvp), 1250);
        let weak = crate::match_store::build_match_record(&single, 1250, None);
        assert_eq!(weak.events[0].weapon_name.as_deref(), Some("M416"));
        let merged = crate::match_store::merge_archive_records(&saved, &weak);
        assert_eq!(merged.events[0].weapon_name.as_deref(), Some("Bluezone"));
        let reverse = crate::match_store::merge_archive_records(&weak, &saved);
        assert_eq!(reverse.events[0].weapon_name.as_deref(), Some("Bluezone"));
        let mut resume_zone = MatchTracker::new(2);
        resume_zone.restore_from_record(&saved);
        resume_zone.restore_from_record(&weak);
        assert_eq!(resume_zone.events[0].weapon_name.as_deref(), Some("Bluezone"));
        assert_eq!(resume_zone.events[0].attacker_team, None);
        single.restore_from_record(&saved);
        assert_eq!(single.events[0].attacker_team, None);
        reversed.ingest_frame(&[pvp], 1500);
        assert_eq!(reversed.events.len(), 1);
        assert_eq!(reversed.events[0].attacker_team, Some(21));
        assert_eq!(reversed.events[0].weapon_name.as_deref(), Some("M416"));
        let json = serde_json::to_string(&SessionState::from_tracker(&reversed)).unwrap();
        let mut reversed = MatchTracker::new(2);
        reversed.restore_from_session(&serde_json::from_str(&json).unwrap());
        reversed.restore_from_record(&saved);
        assert_eq!(reversed.events[0].attacker_name.as_deref(), Some("Fox"));
    }

    #[test]
    fn badge_flicker_on_five_char_victim_and_knock_occlusion_gap_deduplicate() {
        let mut t = MatchTracker::new(2);
        // 5-char victim "[61] QXZ-61" flickers #42 -> #47 within 1s -> must merge into 1 kill
        let mut k1 = row(Some(48), Some("TiTjCINjNj"), 42, "[61] QXZ-61", StatusKind::Kill, Some("MP5K"));
        k1.victim_width_px = 68;
        let mut k2 = row(Some(48), Some("TiTjCINjNj"), 47, "[61] QXZ-61", StatusKind::Kill, Some("MP5K"));
        k2.victim_width_px = 68;
        t.ingest_frame(std::slice::from_ref(&k1), 10_000);
        t.ingest_frame(std::slice::from_ref(&k1), 10_250);
        t.ingest_frame(std::slice::from_ref(&k2), 10_500);
        t.ingest_frame(std::slice::from_ref(&k2), 10_750);
        assert_eq!(t.events.len(), 1);

        // Both attacker (#42 -> #47) and victim (#29 -> #28) badges flicker on the same knock
        let mut n1 = row(Some(42), Some("[61] QXZ-61"), 29, "[CNRY] Soermsrc", StatusKind::Knock, Some("G36C"));
        n1.victim_width_px = 92;
        let mut n2 = row(Some(47), Some("[61] QXZ-61"), 28, "[CNRY] Soermsrc", StatusKind::Knock, Some("G36C"));
        n2.victim_width_px = 92;
        t.ingest_frame(std::slice::from_ref(&n1), 20_000);
        t.ingest_frame(std::slice::from_ref(&n1), 20_250);
        t.ingest_frame(std::slice::from_ref(&n2), 21_000);
        t.ingest_frame(std::slice::from_ref(&n2), 21_250);
        assert_eq!(t.events.len(), 2);

        // Same visible knock reappearing after a 3.5s bright-sky gap must not duplicate
        t.ingest_frame(std::slice::from_ref(&n1), 24_750);
        t.ingest_frame(std::slice::from_ref(&n1), 25_000);
        assert_eq!(t.events.len(), 2);
    }

    #[test]
    fn match_id_survives_brief_ocr_miss_between_reads() {
        let mut t = MatchTracker::new(2);
        assert_eq!(t.observe_match_id("abc123"), MatchIdTransition::None);
        assert_eq!(t.observe_match_id("abc123"), MatchIdTransition::Bound("abc123".into()));
        t.current_match_id = Some("abc123".into());

        // First sighting of Match 2 followed by 2 transient empty OCR frames still confirms on next valid read
        assert_eq!(t.observe_match_id("mz7vkp"), MatchIdTransition::None);
        assert_eq!(t.observe_match_id(""), MatchIdTransition::None);
        assert_eq!(t.observe_match_id(""), MatchIdTransition::None);
        assert_eq!(
            t.observe_match_id("mz7vkp"),
            MatchIdTransition::NewMatch {
                prev: "abc123".into(),
                next: "mz7vkp".into(),
            }
        );
    }

    #[test]
    fn control_v0238_same_victim_knock_clan_typos_and_solo_team_guard() {
        // Clan OCR typos with +-1 len or near-core match must NOT block dedup
        assert!(!conflicting_clans("[465] ueGFEOVY", "[1465] URGIAEOTY"));
        assert!(!conflicting_clans("[EUZ] Nxobv01", "[ELJZ] Nxoby01"));
        assert!(!conflicting_clans("[VIT] Yjqjclto", "[LVIT] Yjgjc-1-iQ"));
        assert!(!conflicting_clans("[VIT] Yjqjclto", "[VJI] Yjjjcq-tp"));
        assert!(!conflicting_clans("[KAIF] oftefctilfcpre", "[KAIL] ofteftllxtllipre"));
        assert!(!conflicting_clans("[MFM] MajfyoervreMijf", "[MEM] MtjWoervreMtjf"));
        assert!(conflicting_clans("[ABC] PlayerOne", "[XYZ] PlayerOne"));
        assert!(is_weak_name("iiiiil"));
        assert!(is_glued_clan_fragment("BKGJ"));
        assert!(is_glued_clan_fragment("FKGI"));

        // 1) Same-victim knock with noisy attacker + weapon flicker deduplicates (ctrl_en_theytl / ctrl_ru_bycunka)
        let mut t = MatchTracker::new(4);
        let mut n1 = row(Some(18), Some("Wjwce,rs-"), 25, "jrhnlfPr_", StatusKind::Knock, Some("Mini 14"));
        n1.victim_width_px = 68;
        let mut n2 = row(Some(18), Some("njvityocers_"), 25, "jrhnlfPr_", StatusKind::Knock, Some("Mk14 EBR"));
        n2.victim_width_px = 68;
        t.ingest_frame(std::slice::from_ref(&n1), 7_000);
        t.ingest_frame(std::slice::from_ref(&n1), 7_250);
        t.ingest_frame(std::slice::from_ref(&n2), 9_000);
        t.ingest_frame(std::slice::from_ref(&n2), 9_250);
        assert_eq!(t.events.len(), 1);

        // 2) Lingering knock with flickered victim badge (#20 -> #99) after death is dropped
        let d1 = row(Some(5), Some("[TURK] CQHJBC"), 20, "[MFM] MijfUoervreMijf", StatusKind::Kill, Some("ACE32"));
        t.ingest_frame(std::slice::from_ref(&d1), 20_000);
        t.ingest_frame(std::slice::from_ref(&d1), 20_250);
        let stale_k = row(Some(5), Some("[TURK] CQHJBC"), 99, "[MFM] MijfUoervreMijf", StatusKind::Knock, Some("G36C"));
        t.ingest_frame(std::slice::from_ref(&stale_k), 20_750);
        t.ingest_frame(std::slice::from_ref(&stale_k), 21_000);
        assert_eq!(t.events.len(), 2);

        // 3) 4-char core with matching clan tag deduplicates across badge flicker (#48 <-> #49 [zooz] NL7X)
        let mut bz1 = row(None, None, 49, "[zooz] NL7X", StatusKind::Kill, Some("Bluezone"));
        bz1.is_cause_only = true;
        let mut bz2 = row(None, None, 48, "[zooz] NL7X", StatusKind::Kill, Some("Bluezone"));
        bz2.is_cause_only = true;
        t.ingest_frame(std::slice::from_ref(&bz1), 30_000);
        t.ingest_frame(std::slice::from_ref(&bz1), 30_250);
        t.ingest_frame(std::slice::from_ref(&bz2), 30_500);
        t.ingest_frame(std::slice::from_ref(&bz2), 30_750);
        assert_eq!(t.events.len(), 3);

        // 4) Solo mode: initial badge misread #57 -> #52 must not steal opponent #52's kills as *MY_TEAM*
        let mut solo = MatchTracker::new(1);
        solo.set_detected_my_nick("MoeinosXwj");
        let me_bad = row(Some(52), Some("MoeinosXwj"), 1, "Feogjcisxr", StatusKind::Kill, Some("AUG A3"));
        solo.ingest_frame(std::slice::from_ref(&me_bad), 10_000);
        solo.ingest_frame(std::slice::from_ref(&me_bad), 10_250);
        let opp1 = row(Some(52), Some("OcrQfrstioc_"), 50, "Hsic3", StatusKind::Kill, Some("M416"));
        solo.ingest_frame(std::slice::from_ref(&opp1), 20_000);
        solo.ingest_frame(std::slice::from_ref(&opp1), 20_250);
        let opp2 = row(Some(52), Some("OcrQfrstioc_"), 86, "RC3S_JESF", StatusKind::Kill, Some("Mk12"));
        solo.ingest_frame(std::slice::from_ref(&opp2), 30_000);
        solo.ingest_frame(std::slice::from_ref(&opp2), 30_250);
        assert_eq!(solo.my_team_id, None);
        assert!(!solo.events[1].is_own_team);
        assert!(!solo.events[2].is_own_team);
    }

    #[test]
    fn v0239_clan_clones_weaponless_knock_and_revive_window_dedup() {
        // 1) Clan OCR recovery: KPLI/KPLJ/KPU, VJI/LVIT, 00/DD, split-bracket [KA] Iuoftefclxfcpde, [TO] MO]
        assert!(!conflicting_clans("[KPLI] DFKGbjtjo", "[KPLJ] DFKGbjtjo"));
        assert!(!conflicting_clans("[KPLI] FoxiAS", "[KPU] FoxtA5"));
        assert!(!conflicting_clans("[VJI] Yjjjcq-tp", "[LVIT] Yjgjc-1-iQ"));
        assert!(!conflicting_clans("[00] ZVDAC15", "[DD] ZFIjA05"));
        assert!(!conflicting_clans("[KA] Iuoftefclxfcpde", "[KALE] oftefctxfcpre"));
        assert_eq!(strip_clan_prefix("[TO] MO]BJCXJYJOBF"), "BJCXJYJOBF");
        assert!(!conflicting_clans("[TlMO] BJCXJYJOBF", "[TO] MO]BJCXJYJOBF"));
        assert!(conflicting_clans("[ABC] PlayerOne", "[XYZ] PlayerOne"));

        // 2) Same victim cannot be knocked twice within 7.5s by same team even with garbled attacker
        let mut t = MatchTracker::new(4);
        let mut k1 = row(Some(6), Some("[VJI] Yjjjcq-tp"), 10, "[XAOC] JIIIOTBJMIINT", StatusKind::Knock, Some("Sawed-off"));
        k1.victim_width_px = 110;
        let mut k2 = row(Some(6), Some("[LVIT] Yjgjc-1-iQ"), 10, "[XAOC] JIIIOTBJMIINT", StatusKind::Knock, Some("Sawed-off"));
        k2.victim_width_px = 110;
        t.ingest_frame(std::slice::from_ref(&k1), 50_000);
        t.ingest_frame(std::slice::from_ref(&k1), 50_250);
        t.ingest_frame(std::slice::from_ref(&k2), 53_000);
        t.ingest_frame(std::slice::from_ref(&k2), 53_250);
        assert_eq!(t.events.len(), 1);

        // Distinct numbered teammates on the same team with distinct attackers stay separate
        let mut s1 = row(Some(6), Some("BravoKing"), 12, "Alpha1", StatusKind::Knock, Some("M416"));
        s1.attacker_width_px = 70;
        let mut s2 = row(Some(6), Some("DeltaQueen"), 12, "Alpha2", StatusKind::Knock, Some("M416"));
        s2.attacker_width_px = 72;
        t.ingest_frame(std::slice::from_ref(&s1), 60_000);
        t.ingest_frame(std::slice::from_ref(&s1), 60_250);
        t.ingest_frame(std::slice::from_ref(&s2), 61_000);
        t.ingest_frame(std::slice::from_ref(&s2), 61_250);
        assert_eq!(t.events.len(), 3);

        // 3) Phantom weaponless knock whose 1st noisy frame arrived slightly BEFORE a clean Kill is dropped
        let mut t2 = MatchTracker::new(4);
        let phantom = row(Some(18), Some("[GIS] 3828_-jkprlbjxje"), 17, "xNQP_Mfsj", StatusKind::Knock, None);
        let real_kill = row(Some(18), Some("[GIS] 3828_-jkprlbjxje"), 17, "NQP_Mfsj", StatusKind::Kill, Some("Mk12"));
        t2.ingest_frame(std::slice::from_ref(&phantom), 230_000);
        t2.ingest_frame(std::slice::from_ref(&real_kill), 230_250);
        t2.ingest_frame(std::slice::from_ref(&real_kill), 230_500);
        // Even if 3 more phantom weaponless-knock frames arrive right after, no knock may emit
        for ts in [230_750u64, 231_000, 231_250, 231_500] {
            t2.ingest_frame(std::slice::from_ref(&phantom), ts);
        }
        assert_eq!(t2.events.len(), 1);
        assert_eq!(t2.events[0].action, "kill");

        // 4) Same-second trade knock with 1-char OCR glitch does not clone a just-died player on Team Card
        let mut t3 = MatchTracker::new(4);
        let die = row(Some(11), Some("JOJIZJ"), 25, "ICGFSX_ICG", StatusKind::Kill, Some("FAMAS"));
        let trade = row(Some(25), Some("tCGFSX_1CG"), 11, "lowolV", StatusKind::Knock, Some("P1911"));
        t3.ingest_frame(std::slice::from_ref(&die), 100_000);
        t3.ingest_frame(std::slice::from_ref(&die), 100_250);
        t3.ingest_frame(std::slice::from_ref(&trade), 100_500);
        t3.ingest_frame(std::slice::from_ref(&trade), 100_750);
        let teams = t3.build_teams(101_000);
        let t25 = teams.iter().find(|c| c.id == 25).unwrap();
        assert_eq!(t25.players.len(), 1, "ICGFSX_ICG and tCGFSX_1CG must stay 1 slot");
    }

    #[test]
    fn vote_attacker_team_guards_plausible_restored_and_short_names() {
        // 1) Live plausible #37 (1 hit) must NOT be replaced by 2 implausible #87 reads in Duo
        let mut votes = vec![(37u8, 1u32)];
        let bad_row = row(Some(87), Some("AlphaLong"), 10, "VictimOne", StatusKind::Kill, Some("M416"));
        let r1 = vote_attacker_team(&mut votes, Some(37), Some("AlphaLong"), &bad_row, 2);
        let r2 = vote_attacker_team(&mut votes, r1, Some("AlphaLong"), &bad_row, 2);
        assert_eq!(r2, Some(37));

        // 2) Restored plausible #37 (empty votes) survives 2 noisy #87 or #38 frames
        let mut restored_votes = Vec::new();
        let noisy_plausible = row(Some(38), Some("AlphaLong"), 10, "VictimOne", StatusKind::Kill, Some("M416"));
        let s1 = vote_attacker_team(&mut restored_votes, Some(37), Some("AlphaLong"), &noisy_plausible, 2);
        let s2 = vote_attacker_team(&mut restored_votes, s1, Some("AlphaLong"), &noisy_plausible, 2);
        assert_eq!(s2, Some(37));

        // 3) Restored implausible #87 stays on 1 plausible read, upgrades on 2nd plausible read
        let mut restored_bad = Vec::new();
        let good_row = row(Some(37), Some("AlphaLong"), 10, "VictimOne", StatusKind::Kill, Some("M416"));
        let u1 = vote_attacker_team(&mut restored_bad, Some(87), Some("AlphaLong"), &good_row, 2);
        assert_eq!(u1, Some(87));
        let u2 = vote_attacker_team(&mut restored_bad, u1, Some("AlphaLong"), &good_row, 2);
        assert_eq!(u2, Some(37));

        // 4) Short clean 3-4 char attacker ("Fox") can fix an implausible initial badge,
        // while conflicting clan tags or different short names cannot
        let mut short_votes = vec![(87u8, 1u32)];
        let fox_row = row(Some(14), Some("Fox"), 10, "VictimOne", StatusKind::Kill, Some("M416"));
        let f1 = vote_attacker_team(&mut short_votes, Some(87), Some("Fox"), &fox_row, 4);
        let f2 = vote_attacker_team(&mut short_votes, f1, Some("Fox"), &fox_row, 4);
        assert_eq!(f2, Some(14));

        let mut conflict_votes = vec![(87u8, 1u32)];
        let clash_row = row(Some(14), Some("[BBB] Fox"), 10, "VictimOne", StatusKind::Kill, Some("M416"));
        assert_eq!(
            vote_attacker_team(&mut conflict_votes, Some(87), Some("[AAA] Fox"), &clash_row, 4),
            Some(87)
        );
    }

    #[test]
    fn outlier_badge_requires_evidence_outside_the_kill_row() {
        let mut t = MatchTracker::new(2);
        let kill = row(Some(87), Some("PilotSixPro"), 37, "PilotSix", StatusKind::Kill, Some("M416"));
        for at in [10_000, 10_250, 10_500, 10_750] {
            t.ingest_frame(std::slice::from_ref(&kill), at);
        }
        let (cards, events) = t.build_teams_and_canonical_events(true);
        assert_ne!(events[0].attacker_team, Some(37));
        assert_eq!(cards.iter().map(|t| t.total_kills).sum::<u32>(), 1);

        let next = row(Some(17), Some("PilotSixPro"), 8, "GreenOwl", StatusKind::Kill, Some("AKM"));
        for at in [20_000, 20_250] {
            t.ingest_frame(std::slice::from_ref(&next), at);
        }
        let (cards, events) = t.build_teams_and_canonical_events(true);
        assert_eq!(events[0].attacker_team, Some(17));
        assert_eq!(cards.iter().find(|t| t.id == 17).unwrap().total_kills, 2);
    }

    #[test]
    fn knock_timeout_expires_card_status_and_tracks_live_timer() {
        let mut t = MatchTracker::new(2);
        t.set_knock_timeout_secs(90);
        let k = row(Some(10), Some("SniperOne"), 18, "BuddyOne", StatusKind::Knock, Some("M416"));
        t.ingest_frame(std::slice::from_ref(&k), 10_000);
        t.ingest_frame(std::slice::from_ref(&k), 10_250);

        // At +25s: still knocked with live timer 25s and has_active_knocks = true
        assert!(t.has_active_knocks(35_000));
        let mid = t.build_teams(35_000);
        let t18_mid = mid.iter().find(|c| c.id == 18).unwrap();
        assert_eq!(t18_mid.knocked_count, 1);
        assert_eq!(t18_mid.players[0].status, "knocked");
        assert_eq!(t18_mid.players[0].knocked_secs, Some(25));

        // At +90s: auto-clears back to alive, timer cleared, has_active_knocks = false
        assert!(!t.has_active_knocks(100_000));
        let after = t.build_teams(100_000);
        let t18_after = after.iter().find(|c| c.id == 18).unwrap();
        assert_eq!(t18_after.knocked_count, 0);
        assert_eq!(t18_after.players[0].status, "alive");
        assert_eq!(t18_after.players[0].knocked_secs, None);

        // Timeout 0 disables auto-clear (stays knocked indefinitely without timer)
        t.set_knock_timeout_secs(0);
        assert!(!t.has_active_knocks(500_000));
        let other = row(Some(14), Some("GreenOwl"), 21, "FalconRed", StatusKind::Kill, Some("M416"));
        for at in [139_000, 139_250] {
            t.ingest_frame(std::slice::from_ref(&other), at);
        }
        let inf = t.build_teams(500_000);
        let t18_inf = inf.iter().find(|c| c.id == 18).unwrap();
        assert_eq!(t18_inf.knocked_count, 1);
        assert_eq!(t18_inf.players[0].status, "knocked");
        assert_eq!(t18_inf.players[0].knocked_secs, None);

        let death = row(Some(14), Some("GreenOwl"), 18, "BuddyOne", StatusKind::Kill, Some("AKM"));
        for at in [501_000, 501_250] {
            t.ingest_frame(std::slice::from_ref(&death), at);
        }
        assert_eq!(t.events.last().unwrap().action, "kill");
        assert_eq!(t.build_teams(502_000).iter().find(|c| c.id == 18).unwrap().knocked_count, 0);
    }

    #[test]
    fn enemy_evidence_cap_one_and_cross_boundary_hud_drop() {
        // 1) H1: 2v1 -> 1v1 when enemy #35 kills our teammate before next HUD poll: #35 stays visible
        let mut t = MatchTracker::new(2);
        t.set_detected_my_nick("CedarWolf");
        t.merge_detected_squad_slots(&[(0, "BlueHeron".into()), (1, "CedarWolf".into())]);
        t.my_team_id = Some(37);
        t.observe_hud(Some(3), None, 0);
        t.observe_hud(Some(3), None, 1200);
        let kill_us = row(Some(35), Some("LastBoss"), 37, "BlueHeron", StatusKind::Kill, Some("M416"));
        t.ingest_frame(std::slice::from_ref(&kill_us), 1500);
        t.ingest_frame(&[kill_us], 1750);
        assert_eq!(attackers(&t), vec![35]);

        // 2) H1: 2v2 -> 2v1 when enemy #20 kills enemy #30 before next HUD poll: #20 stays visible
        let mut t2 = MatchTracker::new(2);
        t2.set_detected_my_nick("CedarWolf");
        t2.merge_detected_squad_slots(&[(0, "BlueHeron".into()), (1, "CedarWolf".into())]);
        t2.my_team_id = Some(37);
        t2.observe_hud(Some(3), None, 0);
        t2.observe_hud(Some(3), None, 1200);
        let enemy_kill = row(Some(20), Some("FinalTwo"), 30, "ThirdGuy", StatusKind::Kill, Some("AUG"));
        t2.ingest_frame(std::slice::from_ref(&enemy_kill), 1500);
        t2.ingest_frame(&[enemy_kill], 1750);
        assert_eq!(attackers(&t2), vec![20]);
        for at in [2000, 2250, 2500] {
            t2.ingest_capture(&[], &[(0, 35, 37)], at);
        }
        let (cards, events, slots) = t2.canonical_cards_with_slots(t2.events_for_cards(), true, None);
        assert_eq!(attackers(&t2), [20, 35]);
        assert_eq!(t2.enemy_evidence(&cards, &events, &slots).unwrap().confirmed_count, None);
        let saved = crate::match_store::build_match_record(&t2, 2500, None);
        assert_eq!(saved.events.len(), 1);
        assert_eq!(saved.events[0].attacker_team, Some(20));

        // 3) H2: death whose 1st frame preceded previous HUD poll by 200ms confirms drop immediately
        // without resetting alive_since_ms, and cannot be double-counted on a subsequent bogus drop
        let mut t3 = MatchTracker::new(2);
        t3.observe_hud(Some(10), None, 0);
        t3.observe_hud(Some(10), None, 1200);
        assert_eq!(t3.alive_since_ms, Some(0));
        let cross = row(Some(8), Some("Birch"), 9, "Pine", StatusKind::Kill, Some("M416"));
        t3.ingest_frame(std::slice::from_ref(&cross), 1000);
        t3.ingest_frame(&[cross], 1250);
        t3.observe_hud(Some(9), None, 2400);
        assert_eq!(t3.hud_alive, Some(9));
        assert_eq!(t3.alive_since_ms, Some(0));
        // Bogus 9->8 glitch on next poll must NOT reuse the already-explained death
        t3.observe_hud(Some(8), None, 3600);
        assert_eq!(t3.hud_alive, Some(9));
    }

    #[test]
    fn restored_overlap_votes_and_plausible_badge_protection() {
        // 1) H4: best_voted_team protects plausible #12 against 5 implausible #88 votes in Duo
        let votes = vec![(12u8, 1u32, 0u32), (88u8, 5u32, 0u32)];
        assert_eq!(best_voted_team(&votes, 12, 2), 12);
        assert_eq!(best_voted_team(&[(88u8, 5u32, 0u32)], 12, 2), 12);
        assert_eq!(best_voted_team(&[(12u8, 1u32, 0u32), (88u8, 5u32, 0u32)], 88, 2), 12);

        // 2) H3: restored event with empty votes overlapping a live event (!separate) seeds its
        // original badge vote so a single misread cannot flip it
        let mut orig = MatchTracker::new(2);
        orig.current_match_id = Some("h3test".into());
        orig.started_at_unix = Some(1_700_000_000);
        let clean = row(Some(10), Some("SniperOne"), 18, "BuddyOne", StatusKind::Kill, Some("M416"));
        orig.ingest_frame(std::slice::from_ref(&clean), 5_000);
        orig.ingest_frame(&[clean], 5_250);
        let mut rec = crate::match_store::build_match_record(&orig, 6_000, None);
        rec.events[0].victim_team_votes.clear();
        rec.events[0].attacker_team_votes.clear();

        let mut live = MatchTracker::new(2);
        let glitch = row(Some(10), Some("SniperOne"), 19, "BuddyOne", StatusKind::Kill, Some("M416"));
        live.ingest_frame(std::slice::from_ref(&glitch), 5_100);
        live.ingest_frame(&[glitch], 5_350);
        live.restore_from_record(&rec);
        assert_eq!(live.events.len(), 1);
        assert!(
            live.events[0].victim_team_votes.iter().any(|&(t, _, _)| t == 18),
            "restored victim badge vote must be seeded even on !separate overlap"
        );
    }

    #[test]
    fn keep_current_match_clear_feed_and_provisional_squad_knocks() {
        // 1) H5: clear_feed forwards to proposed_match & keep_current_match keeps alive_since_ms when ALIVE unchanged
        let mut t = MatchTracker::new(2);
        t.current_match_id = Some("cur111".into());
        t.observe_hud(Some(20), None, 1_000);
        t.observe_hud(Some(20), None, 2_200);
        assert_eq!(t.alive_since_ms, Some(1_000));
        let mut cand = MatchTracker::new(2);
        cand.current_match_id = Some("nxt222".into());
        let r = row(Some(4), Some("Alpha"), 9, "Bravo", StatusKind::Kill, Some("M416"));
        cand.ingest_frame(std::slice::from_ref(&r), 3_000);
        cand.ingest_frame(&[r], 3_250);
        t.proposed_match = Some(Box::new(cand));
        t.clear_feed();
        assert!(t.proposed_match.as_ref().unwrap().feed_from_id.is_some());
        t.keep_current_match();
        assert_eq!(t.alive_since_ms, Some(1_000));
        assert_eq!(t.feed_from_id, Some(t.next_id));

        // A later anonymous knock with the same badges must not inherit the
        // earlier Reset Log cut or the expired observation window.
        t.my_team_id = Some(37);
        t.set_manual_nicknames(&["NorthWolf".into(), "BlueHeron".into()]);
        for at in [3500, 3750, 4000] {
            t.ingest_capture(&[], &[(0, 35, 37)], at);
        }
        t.clear_feed();
        let mut later = t.new_match("nxt333".into(), None);
        later.observe_hud(Some(20), None, 23000);
        later.observe_hud(Some(20), None, 24200);
        for at in [24500, 24750, 25000] {
            later.ingest_capture(&[], &[(0, 35, 37)], at);
        }
        t.proposed_match = Some(Box::new(later));
        t.keep_current_match();
        assert_eq!(t.alive_since_ms, Some(23000));
        assert_eq!(attackers(&t), [35]);

        // 2) H6: provisional victim=0 in squad_knocks is bound to my_team_id on update_own_team
        let mut t2 = MatchTracker::new(2);
        t2.set_detected_my_nick("CedarWolf");
        t2.merge_detected_squad_slots(&[(0, "BlueHeron".into()), (1, "CedarWolf".into())]);
        t2.squad_knocks.push(KnockRead {
            slot: 0,
            first_ms: 1000,
            last_ms: 1500,
            hits: 3,
            badges: Some((22, 0)),
            confirmed_badges: Some((22, 0)),
            vote_start_ms: 1000,
            pending_id: None,
            event_id: None,
            hidden: false,
            rejected: false,
        });
        let own = row(Some(14), Some("CedarWolf"), 5, "EnemyOne", StatusKind::Kill, Some("M416"));
        t2.ingest_frame(std::slice::from_ref(&own), 2000);
        t2.ingest_frame(&[own], 2250);
        assert_eq!(t2.my_team_id, Some(14));
        assert_eq!(t2.squad_knocks[0].confirmed_badges, Some((22, 14)));

        // 3) H7: Solo update_own_team caps roster to 1 and treats exact 3-char own nick as strong
        let mut solo = MatchTracker::new(1);
        solo.set_manual_nicknames(&["Fox".into(), "OldMate".into()]);
        let other = row(Some(21), Some("OldMate"), 30, "VictimOne", StatusKind::Kill, Some("M416"));
        solo.ingest_frame(std::slice::from_ref(&other), 1000);
        solo.ingest_frame(&[other], 1250);
        assert_eq!(solo.my_team_id, None, "2nd manual nick must not bind Solo my_team_id");
        let me = row(Some(7), Some("Fox"), 31, "VictimTwo", StatusKind::Kill, Some("M416"));
        solo.ingest_frame(std::slice::from_ref(&me), 2000);
        solo.ingest_frame(&[me], 2250);
        assert_eq!(solo.my_team_id, Some(7));
        let record = crate::match_store::build_match_record(&solo, 2250, None);
        assert_eq!(record.own_roster, ["Fox"]);
        assert_eq!((record.my_kills, record.squad_kills), (1, 1));
        assert!(!record.events[0].is_own_team);
    }

    #[test]
    fn teamkill_single_badge_glitch_spectate_slots_and_cause_only_cached_attack() {
        // 1) M11: single-badge glitch on own-squad teamkill still resolves victim to my_team_id
        let mut t = MatchTracker::new(2);
        t.set_detected_my_nick("CedarWolf");
        t.merge_detected_squad_slots(&[(0, "CedarWolf".into()), (1, "BlueHeron".into())]);
        t.my_team_id = Some(12);
        let tk = row(None, Some("CedarWolf"), 88, "BlueHeron", StatusKind::Kill, Some("Frag Grenade"));
        for ts in [1000, 1250, 1500, 1750] {
            t.ingest_frame(std::slice::from_ref(&tk), ts);
        }
        let (_, events) = t.build_teams_and_canonical_events(false);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].attacker_team, Some(12));
        assert_eq!(events[0].victim_team, 12);

        // 2) M12: dissimilar 1-frame read (e.g. spectate) must not overwrite a good squad slot
        let mut t2 = MatchTracker::new(2);
        t2.merge_detected_squad_slots(&[(0, "CedarWolf".into()), (1, "BlueHeron".into())]);
        assert!(!t2.merge_detected_squad_slots(&[(0, "[LONG] SpectatedEnemy".into())]));
        assert_eq!(t2.detected_squad_slots()[0].as_deref(), Some("CedarWolf"));

        assert!(!t2.merge_detected_squad_slots(&[(0, "CedarWolf".into())]));
        for expected in [false, true] {
            assert_eq!(t2.merge_detected_squad_slots(&[(1, "AmberFinch".into())]), expected);
        }
        assert_eq!(t2.detected_squad_slots()[1].as_deref(), Some("AmberFinch"));

        // 3) H9: cause_only + cached_attack frame must not promote a pending PvP hit into a confirmed event
        let mut t3 = MatchTracker::new(2);
        let pvp = row(Some(10), Some("SniperOne"), 20, "TargetOne", StatusKind::Kill, Some("M416"));
        let mut zone_cached = row(None, None, 20, "TargetOne", StatusKind::Kill, Some("Bluezone"));
        zone_cached.is_cause_only = true;
        zone_cached.cached_attack = true;
        t3.ingest_frame(std::slice::from_ref(&pvp), 1000);
        t3.ingest_frame(&[zone_cached], 1250);
        assert!(t3.events.is_empty());
    }

    #[test]
    fn regression_v0981_tracker_fixes() {
        // 1) is_weak_name catches pure <=4-digit OCR fragments even with 0/1
        assert!(is_weak_name("2114"));
        assert!(is_weak_name("007"));
        assert!(!is_weak_name("[CLN] 2114"));

        // 2) Player#N placeholders never match each other via names_similar or collapse across teams/45s
        assert!(!names_similar("Player#12", "Player#13"));
        assert!(!names_similar("Player#1", "Player1"));
        let mut ph = MatchTracker::new(4);
        let d1 = row(Some(8), Some("SprayerOne"), 12, "Player#12", StatusKind::Kill, Some("M416"));
        let d2 = row(Some(8), Some("SprayerOne"), 13, "Player#13", StatusKind::Kill, Some("M416"));
        for ts in [10_000, 10_250, 10_500, 10_750] {
            ph.ingest_frame(std::slice::from_ref(&d1), ts);
        }
        for ts in [15_000, 15_250, 15_500, 15_750] {
            ph.ingest_frame(std::slice::from_ref(&d2), ts);
        }
        assert_eq!(ph.events.len(), 2, "Player#12 and Player#13 must stay separate events");
        let d3 = row(Some(9), Some("OtherKiller"), 12, "Player#12", StatusKind::Kill, Some("AWM"));
        for ts in [25_000, 25_250, 25_500, 25_750] {
            ph.ingest_frame(std::slice::from_ref(&d3), ts);
        }
        assert_eq!(ph.events.len(), 3, "second Player#12 death 15s later must not collapse");

        // 3) own_roster must not let manual_nicknames[0] evict a live HUD teammate when detected_my_nick is None
        let mut rost = MatchTracker::new(2);
        rost.set_manual_nicknames(&["SavedMainNick".to_string()]);
        rost.merge_detected_squad_slots(&[(0, "LiveAlice".into()), (1, "LiveBob".into())]);
        assert_eq!(rost.own_roster(), vec!["LiveAlice".to_string(), "LiveBob".to_string()]);

        // 4) merge_cause must not revert a confirmed player kill back to stale Bluezone when victim badge corrected
        let mut zone_old = MatchEvent {
            id: 1,
            at_ms: 10_000,
            last_seen_ms: Some(10_250),
            ts_label: "00:10".into(),
            attacker_width_px: 0,
            victim_width_px: 60,
            consensus_locked: false,
            weapon_score: 0.85,
            weapon_hits: 2,
            confirmed_player_attack: false,
            seen_with_death: false,
            victim_team_votes: Vec::new(),
            attacker_team_votes: Vec::new(),
            attacker_team: None,
            attacker_name: None,
            victim_team: 17,
            victim_name: "CedarWolf".into(),
            action: "kill".into(),
            headshot: false,
            weapon_name: Some("Bluezone".into()),
            weapon_icon: None,
            is_own_team: false,
            is_wipe_credit: false,
            restored: false,
        };
        let mut pvp_new = zone_old.clone();
        pvp_new.last_seen_ms = Some(11_000);
        pvp_new.victim_team = 12;
        pvp_new.attacker_team = Some(21);
        pvp_new.attacker_name = Some("SilverFox".into());
        pvp_new.weapon_name = Some("M416".into());
        pvp_new.confirmed_player_attack = true;
        let mut merged_ev = pvp_new.clone();
        merged_ev.merge_cause(&zone_old, 2);
        assert_eq!(merged_ev.weapon_name.as_deref(), Some("M416"));
        assert_eq!(merged_ev.attacker_team, Some(21));
        zone_old.merge_cause(&pvp_new, 2);
        assert_eq!(zone_old.weapon_name.as_deref(), Some("M416"));

        // 5) distinct_clean_trailing_digits is symmetric on bad chars
        assert_eq!(
            distinct_clean_trailing_digits("BaSkan66", "BaSkan.06"),
            distinct_clean_trailing_digits("BaSkan.06", "BaSkan66")
        );
        assert!(!distinct_clean_trailing_digits("BaSkan66", "BaSkan.06"));

        // 6) Duo mode snaps implausible (>60) victim badge back to plausible observed team
        let mut duo = MatchTracker::new(2);
        let k1 = row(Some(17), Some("SilverFox"), 5, "EarlyVictim", StatusKind::Kill, Some("M416"));
        let k2 = row(Some(8), Some("FinisherOne"), 87, "SilverFox", StatusKind::Kill, Some("AKM"));
        for ts in [1000, 1250] {
            duo.ingest_frame(std::slice::from_ref(&k1), ts);
        }
        for ts in [4000, 4250] {
            duo.ingest_frame(std::slice::from_ref(&k2), ts);
        }
        let (cards, _) = duo.build_teams_and_canonical_events(true);
        assert!(!cards.iter().any(|c| c.id == 87));
        assert_eq!(cards.iter().find(|c| c.id == 17).unwrap().dead_count, 1);

        // 7) merge_detected_squad_slots upgrades weak OCR fragment ("ILIVEI") to shorter clean teammate ("Fox")
        let mut sq = MatchTracker::new(2);
        sq.merge_detected_squad_slots(&[(0, "ILIVEI".into())]);
        assert!(sq.merge_detected_squad_slots(&[(0, "Fox".into())]));
        assert_eq!(sq.detected_squad_slots()[0].as_deref(), Some("Fox"));

        // 8) Self-kill while knocked classifies as finish and preserves teammate's unnamed knock
        let mut self_t = MatchTracker::new(2);
        let kn = row(Some(5), Some("AttackerOne"), 12, "AlphaOne", StatusKind::Knock, Some("M416"));
        let self_mol = row(Some(12), Some("AlphaOne"), 12, "AlphaOne", StatusKind::Kill, Some("Molotov"));
        for ts in [1000, 1250] {
            self_t.ingest_frame(std::slice::from_ref(&kn), ts);
        }
        for ts in [3000, 3250] {
            self_t.ingest_frame(std::slice::from_ref(&self_mol), ts);
        }
        let (_, evs) = self_t.build_teams_and_canonical_events(true);
        assert_eq!(evs[1].action, "finish");

        // 9) can_replace_weapon does not let weak 0.50 cause overwrite confirmed 0.95 cause
        let mut weak_fall = row(None, None, 12, "CedarWolf", StatusKind::Kill, Some("Fall"));
        weak_fall.is_cause_only = true;
        weak_fall.weapon_score = 0.50;
        assert!(!can_replace_weapon(Some("Bluezone"), None, 0.95, 3, true, &weak_fall));

        // 10) keep_current_match must NOT overwrite captured live watermark with manual_nicknames[0]
        // and must preserve last_capture_ms across back-to-back dismissals
        let mut km = MatchTracker::new(2);
        km.set_manual_nicknames(&["SavedMainNick".into()]);
        km.merge_detected_squad_slots(&[(0, "LiveAlice".into()), (1, "LiveBob".into())]);
        km.observe_hud(Some(40), None, 10_000);
        km.observe_hud(Some(40), None, 10_500);
        km.current_match_id = Some("aaa111".into());
        km.last_capture_ms = 10_500;
        let mut cand = km.new_match("bbb222".into(), Some("LiveAlice".into()));
        cand.last_capture_ms = 0;
        km.proposed_match = Some(Box::new(cand));
        km.keep_current_match();
        assert_eq!(km.detected_my_nick.as_deref(), Some("LiveAlice"));
        assert_eq!(km.own_roster(), vec!["LiveAlice".to_string(), "LiveBob".to_string()]);
        assert_eq!(km.last_capture_ms, 10_500);
        assert_eq!(km.alive_since_ms, Some(10_000));

        // 11) merge_detected_squad_slots must NOT let weak "ILIVEI"/"ICLANI"/"2114" overwrite clean teammates
        let mut sq2 = MatchTracker::new(2);
        sq2.merge_detected_squad_slots(&[(0, "Live".into())]);
        assert!(!sq2.merge_detected_squad_slots(&[(0, "ILIVEI".into())]));
        assert_eq!(sq2.detected_squad_slots()[0].as_deref(), Some("Live"));
        let mut sq3 = MatchTracker::new(2);
        sq3.merge_detected_squad_slots(&[(0, "ALPHA".into()), (1, "Bravo".into())]);
        assert!(!sq3.merge_detected_squad_slots(&[(0, "ICLANI".into())]));
        assert!(!sq3.merge_detected_squad_slots(&[(0, "2114".into())]));
        assert_eq!(sq3.detected_squad_slots()[0].as_deref(), Some("ALPHA"));

        // 12) has_active_knocks must stay true when a weak knock attacker ("FOX") matches victim ("Fox")
        let mut hk = MatchTracker::new(2);
        hk.set_knock_timeout_secs(45);
        let kn_fox = row(Some(5), Some("EnemyOne"), 12, "Fox", StatusKind::Knock, Some("M416"));
        let weak_atk = row(Some(12), Some("FOX"), 5, "EnemyTwo", StatusKind::Knock, Some("AKM"));
        let kill_e2 = row(Some(9), Some("ThirdGuy"), 5, "EnemyTwo", StatusKind::Kill, Some("AUG"));
        for ts in [10_000, 10_250] { hk.ingest_frame(std::slice::from_ref(&kn_fox), ts); }
        for ts in [12_000, 12_250, 12_500, 12_750] { hk.ingest_frame(std::slice::from_ref(&weak_atk), ts); }
        for ts in [13_000, 13_250] { hk.ingest_frame(std::slice::from_ref(&kill_e2), ts); }
        assert!(hk.has_active_knocks(15_000));

        // 13) enemy_evidence at cap <= 1 invalidates stale attacked_us after a wipe-credit death
        let mut ee = MatchTracker::new(2);
        ee.merge_detected_squad_slots(&[(0, "CedarWolf".into()), (1, "BlueHeron".into())]);
        ee.my_team_id = Some(37);
        ee.observe_hud(Some(4), None, 10_000);
        ee.observe_hud(Some(4), None, 11_000);
        let hit_us = row(Some(20), Some("OldAttacker"), 37, "BlueHeron", StatusKind::Knock, Some("M416"));
        for ts in [12_000, 12_250] { ee.ingest_frame(std::slice::from_ref(&hit_us), ts); }
        ee.observe_hud(Some(4), None, 14_000);
        let wipe_fin = row(Some(25), Some("OtherKiller"), 30, "WipedGuy", StatusKind::Kill, None);
        for ts in [15_000, 15_250, 15_500, 15_750] { ee.ingest_frame(std::slice::from_ref(&wipe_fin), ts); }
        ee.events.last_mut().unwrap().is_wipe_credit = true;
        ee.observe_hud(Some(3), None, 16_000);
        let (cards, evs, slots) = ee.canonical_cards_with_slots(ee.events_for_cards(), true, None);
        let evd = ee.enemy_evidence(&cards, &evs, &slots).unwrap();
        assert_eq!(evd.cap, 1);
        assert!(evd.sightings.unwrap_or_default().iter().all(|s| s.team != 20));

        // 14) enemy_evidence at cap <= 1 must NOT resurrect an old credited killer after a much later wipe-credit death
        let mut ee2 = MatchTracker::new(2);
        ee2.merge_detected_squad_slots(&[(0, "CedarWolf".into()), (1, "BlueHeron".into())]);
        ee2.my_team_id = Some(37);
        ee2.observe_hud(Some(5), None, 10_000);
        ee2.observe_hud(Some(5), None, 11_000);
        let old_kill = row(Some(20), Some("OldKiller"), 21, "EarlyVictim", StatusKind::Kill, Some("M416"));
        for ts in [12_000, 12_250] { ee2.ingest_frame(std::slice::from_ref(&old_kill), ts); }
        ee2.observe_hud(Some(4), None, 13_000);
        for ts in (16_000..=58_000).step_by(3_000) {
            ee2.observe_hud(Some(4), None, ts);
        }
        let late_wipe = row(Some(25), Some("OtherKiller"), 30, "WipedGuy", StatusKind::Kill, None);
        for ts in [60_000, 60_250, 60_500, 60_750] { ee2.ingest_frame(std::slice::from_ref(&late_wipe), ts); }
        ee2.events.last_mut().unwrap().is_wipe_credit = true;
        ee2.observe_hud(Some(3), None, 61_000);
        let (c2, e2, s2) = ee2.canonical_cards_with_slots(ee2.events_for_cards(), true, None);
        let evd2 = ee2.enemy_evidence(&c2, &e2, &s2).unwrap();
        assert_eq!(evd2.cap, 1);
        assert!(evd2.sightings.unwrap_or_default().iter().all(|s| s.team != 20));

        // 15) Stray 1-frame Zone glitch between two matching PvP reads (`PvP -> Zone -> PvP`)
        // must confirm the real PvP kill (not Bluezone), while `PvP -> Zone` alone never confirms,
        // and `PvP -> Zone -> Zone` confirms Bluezone cleanly.
        let mut cz = MatchTracker::new(2);
        let pvp = row(Some(10), Some("SniperOne"), 20, "TargetOne", StatusKind::Kill, Some("M416"));
        let mut zone = row(None, None, 20, "TargetOne", StatusKind::Kill, Some("Bluezone"));
        zone.is_cause_only = true;
        zone.weapon_score = 0.55;
        cz.ingest_frame(std::slice::from_ref(&pvp), 1_000);
        cz.ingest_frame(std::slice::from_ref(&zone), 1_250);
        assert!(cz.events.is_empty(), "single Zone after single PvP must not confirm");
        cz.ingest_frame(std::slice::from_ref(&pvp), 1_500);
        assert_eq!(cz.events.len(), 1);
        assert_eq!(cz.events[0].weapon_name.as_deref(), Some("M416"));
        assert_eq!(cz.events[0].attacker_team, Some(10));
        assert!(cz.events[0].confirmed_player_attack);
        assert_eq!(cz.events[0].weapon_hits, 2);

        let mut pzz = MatchTracker::new(2);
        pzz.ingest_frame(std::slice::from_ref(&pvp), 1_000);
        pzz.ingest_frame(std::slice::from_ref(&zone), 1_250);
        pzz.ingest_frame(std::slice::from_ref(&zone), 1_500);
        assert_eq!(pzz.events.len(), 1);
        assert_eq!(pzz.events[0].weapon_name.as_deref(), Some("Bluezone"));
        assert_eq!(pzz.events[0].attacker_team, None);

        // 16) Cached frame between two independent clean PvP reads must not clear player_rechecks
        let mut rc = MatchTracker::new(2);
        rc.ingest_frame(std::slice::from_ref(&zone), 1_000);
        rc.ingest_frame(std::slice::from_ref(&zone), 1_250);
        assert_eq!(rc.events.len(), 1);
        assert_eq!(rc.events[0].weapon_name.as_deref(), Some("Bluezone"));
        let mut pvp_cached = pvp.clone();
        pvp_cached.cached_attack = true;
        rc.ingest_frame(std::slice::from_ref(&pvp), 1_500);
        rc.ingest_frame(std::slice::from_ref(&pvp_cached), 1_750);
        rc.ingest_frame(std::slice::from_ref(&pvp), 2_000);
        assert_eq!(rc.events[0].weapon_name.as_deref(), Some("M416"));
        assert_eq!(rc.events[0].attacker_team, Some(10));

        // 17) vote_attacker_team must drop non-current anonymous glitch votes on first named frame
        let mut votes = vec![(15u8, 1u32), (20u8, 5u32)];
        let named_glitch = row(Some(15), Some("EnemyOne"), 30, "VictimOne", StatusKind::Knock, Some("M416"));
        let next = vote_attacker_team(&mut votes, Some(20), None, &named_glitch, 2);
        assert_eq!(next, Some(20), "single named glitch must not overturn team #20");

        // 18) enemy_evidence at cap <= 1 keeps final enemy whose kill triggered a third-party wipe-credit on the same victim team
        let mut ee3 = MatchTracker::new(2);
        ee3.merge_detected_squad_slots(&[(0, "CedarWolf".into()), (1, "BlueHeron".into())]);
        ee3.my_team_id = Some(37);
        ee3.observe_hud(Some(5), None, 10_000);
        ee3.observe_hud(Some(5), None, 11_000);
        let our_kn = row(Some(37), Some("CedarWolf"), 30, "AlphaMate", StatusKind::Knock, Some("M416"));
        for ts in [12_000, 12_250] { ee3.ingest_frame(std::slice::from_ref(&our_kn), ts); }
        ee3.observe_hud(Some(5), None, 13_000);
        let enemy_wipe = row(Some(20), Some("LastEnemy"), 30, "BravoMate", StatusKind::Kill, Some("AKM"));
        for ts in [15_000, 15_250] { ee3.ingest_frame(std::slice::from_ref(&enemy_wipe), ts); }
        let our_credit = row(Some(37), Some("CedarWolf"), 30, "AlphaMate", StatusKind::Kill, None);
        for ts in [15_250, 15_500, 15_750, 16_000] { ee3.ingest_frame(std::slice::from_ref(&our_credit), ts); }
        ee3.events.last_mut().unwrap().is_wipe_credit = true;
        ee3.observe_hud(Some(3), None, 16_000);
        let (c3, e3, s3) = ee3.canonical_cards_with_slots(ee3.events_for_cards(), true, None);
        let evd3 = ee3.enemy_evidence(&c3, &e3, &s3).unwrap();
        assert_eq!(evd3.cap, 1);
        assert!(evd3.sightings.unwrap_or_default().iter().any(|s| s.team == 20));

        // 19) merge_detected_squad_slots protects 4-5 char ALL-CAPS watermark/dead player from 1-frame spectator overwrite
        let mut prot = MatchTracker::new(2);
        prot.set_detected_my_nick("ALEX");
        prot.merge_detected_squad_slots(&[(0, "ALEX".into()), (1, "Bravo".into())]);
        let death_alex = row(Some(9), Some("Killer"), 4, "ALEX", StatusKind::Kill, Some("M416"));
        for ts in [10_000, 10_250] { prot.ingest_frame(std::slice::from_ref(&death_alex), ts); }
        assert!(!prot.merge_detected_squad_slots(&[(0, "SpectatedEnemy".into())]));
        assert_eq!(prot.detected_squad_slots()[0].as_deref(), Some("ALEX"));

        // 20) build_teams never emits two is_mine: true cards when sentinel team 0 coexists with confirmed my_team_id
        let mut dm = MatchTracker::new(1);
        dm.set_detected_my_nick("HeroOne");
        dm.my_team_id = Some(12);
        dm.events.push(MatchEvent {
            id: 1,
            ts_label: "00:01".into(),
            at_ms: 1_000,
            last_seen_ms: Some(1_000),
            attacker_width_px: 0,
            victim_width_px: 0,
            consensus_locked: false,
            restored: true,
            weapon_score: 0.9,
            weapon_hits: 2,
            confirmed_player_attack: true,
            seen_with_death: false,
            victim_team_votes: Vec::new(),
            attacker_team_votes: vec![(20, 2)],
            attacker_team: Some(20),
            attacker_name: Some("EnemyOne".into()),
            victim_team: 0,
            victim_name: "OldPartner".into(),
            action: "knock".into(),
            headshot: false,
            weapon_name: Some("M416".into()),
            weapon_icon: None,
            is_own_team: false,
            is_wipe_credit: false,
        });
        let hero_kill = row(Some(12), Some("HeroOne"), 20, "EnemyOne", StatusKind::Kill, Some("AKM"));
        for ts in [2_000, 2_250] { dm.ingest_frame(std::slice::from_ref(&hero_kill), ts); }
        let mine_cards: Vec<u8> = dm.build_teams(3_000).into_iter().filter(|t| t.is_mine).map(|t| t.id).collect();
        assert_eq!(mine_cards, vec![12]);

        // 21) weak OCR fragment "ILIVEI" must not beat clean short name "Live" in primary_my_nick/own_roster/set_detected_my_nick
        let mut wn = MatchTracker::new(2);
        wn.merge_detected_squad_slots(&[(0, "ILIVEI".into())]);
        wn.set_detected_my_nick("Live");
        assert_eq!(wn.primary_my_nick().as_deref(), Some("Live"));
        assert_eq!(wn.own_roster(), vec!["Live".to_string()]);
        assert!(!wn.set_detected_my_nick("ILIVEI"));
        assert_eq!(wn.detected_my_nick.as_deref(), Some("Live"));

        // 22) restore_from_session captures live unbound prev_started before falling back to s.pre_bind_started_unix
        let mut sess_src = MatchTracker::new(2);
        sess_src.current_match_id = Some("abc123".into());
        sess_src.started_at_unix = Some(1_700_000_100);
        sess_src.pre_bind_started_unix = Some(1_700_000_200);
        let sess = SessionState::from_tracker(&sess_src);
        let mut live_unbound = MatchTracker::new(2);
        live_unbound.started_at_unix = Some(1_700_000_300);
        live_unbound.restore_from_session(&sess);
        assert_eq!(live_unbound.pre_bind_started_unix, Some(1_700_000_300));
        let mut fresh_unbound = MatchTracker::new(2);
        fresh_unbound.restore_from_session(&sess);
        assert_eq!(fresh_unbound.pre_bind_started_unix, Some(1_700_000_200));

        // 23) Similarly named rival (`#17 SilverFalconY`) with implausible badge `#87` killing
        // our `#37 SilverFalconX` must NOT collapse into a `#37 -> #37` self-kill; all 3 kills stay counted
        let mut rv = MatchTracker::new(2);
        rv.set_detected_my_nick("SilverFalconX");
        rv.merge_detected_squad_slots(&[(0, "SilverFalconX".into()), (1, "PartnerTwo".into())]);
        let own_k = row(Some(37), Some("SilverFalconX"), 11, "FirstTarget", StatusKind::Kill, Some("M416"));
        let rival_k = row(Some(17), Some("SilverFalconY"), 12, "SecondTarget", StatusKind::Kill, Some("AKM"));
        let bad_badge_k = row(Some(87), Some("SilverFalconY"), 37, "SilverFalconX", StatusKind::Kill, Some("AUG"));
        for ts in [1_000, 1_250] { rv.ingest_frame(std::slice::from_ref(&own_k), ts); }
        for ts in [2_000, 2_250] { rv.ingest_frame(std::slice::from_ref(&rival_k), ts); }
        for ts in [3_000, 3_250] { rv.ingest_frame(std::slice::from_ref(&bad_badge_k), ts); }
        let (rv_cards, rv_evs) = rv.build_teams_and_canonical_events(false);
        assert_eq!(rv_evs.len(), 3);
        assert_eq!(rv_evs[2].attacker_team, Some(17));
        assert_eq!(rv_evs[2].attacker_name.as_deref(), Some("SilverFalconY"));
        assert_eq!(rv_evs[2].victim_team, 37);
        assert_eq!(rv_evs[2].victim_name, "SilverFalconX");
        let total_card_kills: u32 = rv_cards.iter().map(|c| c.total_kills).sum();
        assert_eq!(total_card_kills, 3);
        let rival_card = rv_cards.iter().find(|c| c.id == 17).unwrap();
        assert_eq!(rival_card.total_kills, 2);
    }

    #[test]
    fn regression_v0991_alive_expiry_reset_log_and_video_boundary() {
        // Item 6: alternating unconfirmed ALIVE readings must expire stale evidence after HUD_GAP_MS
        let mut t6 = MatchTracker::new(2);
        t6.merge_detected_squad_slots(&[(0, "BlueHeron".into()), (1, "CedarWolf".into())]);
        t6.my_team_id = Some(37);
        t6.observe_hud(Some(3), None, 0);
        t6.observe_hud(Some(3), None, 1_200);
        for at in [1_500, 1_750, 2_000] {
            t6.ingest_capture(&[], &[(0, 35, 37)], at);
        }
        assert_eq!(attackers(&t6), [35]);
        for at in [2_400, 3_600, 4_800] {
            t6.observe_hud(None, None, at);
        }
        assert_eq!(attackers(&t6), [35]);
        for (i, val) in [2u8, 8, 2, 8, 2, 8, 2, 8].into_iter().enumerate() {
            t6.observe_hud(Some(val), None, 6_000 + i as u64 * 1_200);
            assert_eq!(t6.hud_alive, Some(3));
            assert!(t6.alive_since_ms.is_none(), "stale Alive window must expire on unconfirmed OCR");
            let (cards, events, slots) = t6.canonical_cards_with_slots(t6.events_for_cards(), true, None);
            let ev = t6.enemy_evidence(&cards, &events, &slots).unwrap();
            assert_eq!(ev.confirmed_count, None);
            assert!(ev.sightings.is_none());
        }

        // Item 8: Reset Log clears visible feed/cards while preserving match-wide enemy_evidence
        let mut t8 = MatchTracker::new(2);
        t8.merge_detected_squad_slots(&[(0, "BlueHeron".into()), (1, "CedarWolf".into())]);
        t8.my_team_id = Some(37);
        t8.observe_hud(Some(3), None, 0);
        t8.observe_hud(Some(3), None, 1_200);
        for at in [1_500, 1_750, 2_000] {
            t8.ingest_capture(&[], &[(0, 35, 37)], at);
        }
        let snap_fn = |t: &MatchTracker| {
            t.snapshot(
                "monitor", "live", "", false, None, 0, 0, "", "", HotkeyStatus::default(),
                false, 0, 0, false, &[], 0, 0, &AppSettings::default(), 2_100,
            )
        };
        let before = snap_fn(&t8);
        let ev_before = before.enemy_evidence.as_ref().unwrap();
        assert_eq!((ev_before.cap, ev_before.confirmed_count), (1, Some(1)));
        assert!(ev_before.sightings.as_ref().unwrap()[0].in_feed);
        t8.clear_feed();
        let after = snap_fn(&t8);
        assert!(after.feed_teams.as_ref().unwrap().is_empty());
        let ev_after = after.enemy_evidence.as_ref().unwrap();
        assert_eq!((ev_after.cap, ev_after.confirmed_count), (1, Some(1)));
        let s_after = ev_after.sightings.as_ref().unwrap();
        assert_eq!(s_after.len(), 1);
        assert_eq!(s_after[0].team, 35);
        assert!(!s_after[0].in_feed);

        // Item 9: Video mode applies confirmed ALIVE +5 boundary rule using recording time and resets on seek
        let mut tv = MatchTracker::new(2);
        tv.use_absolute_ts = true;
        tv.current_match_id = Some("123abc".into());
        tv.observe_hud(Some(3), None, 0);
        tv.observe_hud(Some(3), None, 1_200);
        assert_eq!(tv.hud_alive, Some(3));
        tv.observe_hud(Some(95), None, 2_400);
        tv.observe_hud(Some(95), None, 3_600);
        assert_eq!(tv.hud_alive, Some(3), "previous video round ALIVE must stay intact on jump");
        assert_eq!(tv.observed_alive(), Some(95));
        assert_eq!(tv.observe_match_id("123abd"), MatchIdTransition::None);
        assert_eq!(
            tv.observe_match_id("123abd"),
            MatchIdTransition::NewMatch {
                prev: "123abc".into(),
                next: "123abd".into(),
            }
        );
        // Recording-clock expiry after 180s without relying on wall clock
        tv.set_capture_clock(3_600 + 180_000);
        assert!(!tv.has_boundary_hint());
        // Seek resets ALIVE and boundary state cleanly
        tv.reset_for_seek();
        assert_eq!(tv.hud_alive, None);
        assert!(!tv.has_boundary_hint());
    }
}
