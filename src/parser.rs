use std::collections::HashMap;

use crate::capture::{RoiFrame, ALIVE_TOP_H, HUD_H, HUD_W, MATCH_ID_H, MATCH_ID_W, ROI_H, ROI_W};
use crate::debug_log::DebugLogger;
use crate::icons::{IconBank, StatusKind};
use crate::ocr::{TextStyle, WinOcr};

/// One isolated pass over the very pixels returned by the preview endpoint.
/// No live row cache, log, pending events, or tracker counters are touched.
pub fn preview(frame: &RoiFrame, icons: &IconBank, ocr: &WinOcr,
               lists: &crate::nicknames::Lists, own: Option<u8>) -> serde_json::Value {
    use serde_json::json;
    let empty = || json!({"alive": null, "alive_raw": [], "killed": null, "killed_raw": [], "rows": []});
    if frame.width < 60
        || frame.height < 20
        || frame
            .width
            .checked_mul(frame.height)
            .and_then(|px| px.checked_mul(3))
            .is_none_or(|need| frame.rgb.len() < need)
    {
        return empty();
    }
    let ocr = ocr.for_preview();
    let (bar, feed) = frame.split_alive_and_killfeed_opt(true);
    let alive = bar.as_ref().and_then(|b| parse_alive_counter(b, &ocr));
    let alive_raw = ocr.take_trace();
    let killed = bar.as_ref().and_then(|b| parse_killed_counter(b, &ocr));
    let killed_raw = ocr.take_trace();
    if feed.width < 60
        || feed.height < 20
        || feed
            .width
            .checked_mul(feed.height)
            .and_then(|px| px.checked_mul(3))
            .is_none_or(|need| feed.rgb.len() < need)
    {
        return json!({"alive":alive, "alive_raw":alive_raw, "killed":killed, "killed_raw":killed_raw, "rows":[]});
    }
    let mut parser = FrameParser::new();
    let mut rows = Vec::new();
    for (slot, (x, w, h, y, _)) in find_right_badges(&feed.rgb, feed.width, feed.height, None)
        .into_iter().take(MAX_KILLFEED_ROWS).enumerate() {
        parser.knock_badges.clear();
        let parsed = parser.parse_slot(&feed, slot, BadgeBox { x, w, h, y }, icons, &ocr, None, false, 0);
        let result = parsed.map(|p| {
            let display = |name: &str, team| lists.corrected(name, own.is_some() && own == team, false)
                .unwrap_or_else(|| name.to_owned());
            json!({"attacker":p.attacker_name.as_deref().map(|n|display(n,p.attacker_team)),
                "attacker_team":p.attacker_team, "victim":display(&p.victim_name,Some(p.victim_team)),
                "victim_team":p.victim_team, "knock":p.action == StatusKind::Knock,
                "weapon":p.weapon_name, "headshot":p.headshot})
        }).or_else(|| parser.knock_badges.first().map(|(_, attacker, victim)| {
            json!({"attacker_team":attacker, "victim_team":victim, "knock":true})
        }));
        rows.push(json!({"row":slot + 1, "raw":ocr.take_trace(), "result":result}));
    }
    json!({"alive":alive, "alive_raw":alive_raw, "killed":killed, "killed_raw":killed_raw, "rows":rows})
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchWatermark {
    pub player_nick: Option<String>,
    pub game_version: String,
    pub match_id: String,
}

#[derive(Debug, Clone)]
pub struct ParsedRow {
    pub row_slot: usize,
    pub attacker_color: Option<[u8; 3]>,
    pub victim_color: [u8; 3],
    pub attacker_team: Option<u8>,
    pub attacker_name: Option<String>,
    pub victim_team: u8,
    pub victim_name: String,
    pub action: StatusKind,
    pub headshot: bool,
    pub weapon_name: Option<String>,
    pub weapon_icon: Option<String>,
    pub weapon_score: f32,
    pub is_cause_only: bool,
    pub attacker_width_px: u16,
    pub victim_width_px: u16,
    pub consensus_verified: bool,
    // A cached or reconstructed attack can locate a row but cannot verify a kill.
    pub cached_attack: bool,
}

const MAX_KILLFEED_ROWS: usize = 8;
const STRONG_KNOCK: f32 = 0.60;
const SIG_CACHE_MAX_AGE_FRAMES: u64 = 60;

#[derive(Debug, Clone)]
struct SigCacheEntry {
    last_seen_seq: u64,
    last_seen_ms: u64,
    samples: u8,
    independent_samples: u8,
    frozen: bool,
    prev_mismatch: bool,
    weapon_hits: u8,
    attacker_team_votes: Vec<(u8, u32, Option<[u8; 3]>)>,
    attacker_votes: Vec<(String, u32)>,
    victim_votes: Vec<(String, u32)>,
    row: ParsedRow,
}

impl SigCacheEntry {
    fn from_sample(frame_seq: u64, now_ms: u64, parsed: &ParsedRow) -> Self {
        let mut entry = Self {
            last_seen_seq: frame_seq,
            last_seen_ms: now_ms,
            samples: 1,
            independent_samples: 1,
            frozen: false,
            prev_mismatch: false,
            weapon_hits: u8::from(parsed.weapon_name.is_some()),
            attacker_team_votes: Vec::with_capacity(3),
            attacker_votes: Vec::with_capacity(3),
            victim_votes: Vec::with_capacity(3),
            row: parsed.clone(),
        };
        if let Some(team) = parsed.attacker_team {
            entry.attacker_team_votes.push((team, 1, parsed.attacker_color));
        }
        if !parsed.victim_name.is_empty() && !parsed.victim_name.starts_with("Player#") {
            entry.victim_votes.push((parsed.victim_name.clone(), 1));
        }
        if let Some(ref atk) = parsed.attacker_name {
            if !atk.is_empty() && !atk.starts_with("Player#") {
                entry.attacker_votes.push((atk.clone(), 1));
            }
        }
        entry
    }

    fn is_fresh(&self, frame_seq: u64, now_ms: u64) -> bool {
        frame_seq.saturating_sub(self.last_seen_seq) == 1
            && now_ms >= self.last_seen_ms
            && now_ms.saturating_sub(self.last_seen_ms) <= crate::tracker::ROW_GAP_MS
    }

    fn record_sample(
        &mut self,
        frame_seq: u64,
        now_ms: u64,
        parsed: &ParsedRow,
        is_clean: bool,
    ) -> ParsedRow {
        // Never reconstruct one kind of death from the other; reset the entry on
        // cause/PvP disagreement so stale votes cannot lock out caching or resurrect later.
        if self.row.is_cause_only != parsed.is_cause_only {
            *self = Self::from_sample(frame_seq, now_ms, parsed);
            self.prev_mismatch = true;
            return parsed.clone();
        }
        self.last_seen_seq = frame_seq;
        self.last_seen_ms = now_ms;
        let weapon_changed = self.row.weapon_name != parsed.weapon_name;
        let exact_match = is_clean
            && self.row.attacker_team == parsed.attacker_team
            && self.row.victim_name == parsed.victim_name
            && self.row.attacker_name == parsed.attacker_name
            && !weapon_changed;

        if let Some(team) = parsed.attacker_team.filter(|_| !self.row.is_cause_only) {
            if let Some((_, count, color)) = self
                .attacker_team_votes
                .iter_mut()
                .find(|(t, _, _)| *t == team)
            {
                *count = count.saturating_add(1);
                if parsed.attacker_color.is_some() {
                    *color = parsed.attacker_color;
                }
            } else {
                self.attacker_team_votes
                    .push((team, 1, parsed.attacker_color));
            }
            // Pick highest-voted attacker_team; on ties prefer the later (more opaque) sample.
            if let Some(&(best_t, _, best_c)) = self
                .attacker_team_votes
                .iter()
                .max_by_key(|&&(t, c, _)| (c, u8::from(Some(t) == parsed.attacker_team)))
            {
                self.row.attacker_team = Some(best_t);
                self.row.attacker_color = best_c;
            }
        }
        if !parsed.victim_name.is_empty() && !parsed.victim_name.starts_with("Player#") {
            add_vote(&mut self.victim_votes, &parsed.victim_name);
        }
        if let Some(atk) = parsed.attacker_name.as_ref().filter(|_| !self.row.is_cause_only) {
            if !atk.is_empty() && !atk.starts_with("Player#") {
                add_vote(&mut self.attacker_votes, atk);
            }
        }

        self.row.victim_color = parsed.victim_color;
        if parsed.weapon_name.is_some() {
            if self.row.weapon_name == parsed.weapon_name
                && self.row.is_cause_only == parsed.is_cause_only
            {
                if parsed.weapon_score > self.row.weapon_score {
                    self.row.weapon_score = parsed.weapon_score;
                }
                self.weapon_hits = self.weapon_hits.saturating_add(1);
            } else {
                let margin = if self.weapon_hits >= 2 { 0.10 } else { 0.05 };
                if self.row.weapon_name.is_none() || parsed.weapon_score >= self.row.weapon_score + margin {
                    self.row.weapon_name = parsed.weapon_name.clone();
                    self.row.weapon_icon = parsed.weapon_icon.clone();
                    self.row.weapon_score = parsed.weapon_score;
                    self.weapon_hits = 1;
                }
            }
        }
        if !self.row.is_cause_only {
            self.row.headshot |= parsed.headshot;
            if self.row.attacker_width_px == 0 && parsed.attacker_width_px > 0 {
                self.row.attacker_width_px = parsed.attacker_width_px;
            }
        }
        if self.row.victim_width_px == 0 && parsed.victim_width_px > 0 {
            self.row.victim_width_px = parsed.victim_width_px;
        }

        self.samples = self.samples.saturating_add(1);
        if !exact_match {
            if let Some(best_vic) = crate::tracker::resolve_name_consensus(&self.victim_votes) {
                self.row.victim_name = best_vic;
            }
            if let Some(best_atk) = crate::tracker::resolve_name_consensus(&self.attacker_votes) {
                self.row.attacker_name = Some(best_atk);
            }
        }
        let attack_matches = self.row.attacker_team == parsed.attacker_team
            && self.row.attacker_name == parsed.attacker_name
            && self.row.weapon_name == parsed.weapon_name;
        let field_mismatch = !attack_matches || self.row.victim_name != parsed.victim_name;
        let agreed = exact_match || (self.samples >= 3 && self.has_vote_agreement());

        // Never inject cached attack fields into a fresh non-frozen return row (that would
        // either forge a player attack or force cached_attack=true and starve PendingEvent).
        let mut out = if !field_mismatch {
            if is_clean && !weapon_changed {
                self.independent_samples = self.independent_samples.saturating_add(1);
            }
            self.row.clone()
        } else {
            let mut fresh = parsed.clone();
            if attack_matches && is_clean && self.samples >= 3 && self.has_vote_agreement() {
                fresh.victim_name.clone_from(&self.row.victim_name);
                fresh.consensus_verified = true;
            }
            fresh
        };
        out.cached_attack = false;
        self.frozen = agreed
            && is_clean
            && !weapon_changed
            && !field_mismatch
            && u32::from(self.independent_samples) >= out.required_hits()
            && !self.prev_mismatch;
        self.prev_mismatch = field_mismatch || weapon_changed;
        self.row.consensus_verified = self.frozen;
        if self.frozen {
            out.consensus_verified = true;
        }
        out.row_slot = parsed.row_slot;
        out
    }

    fn has_vote_agreement(&self) -> bool {
        let team_ok = match self.row.attacker_team {
            Some(best) => self
                .attacker_team_votes
                .iter()
                .find(|(t, _, _)| *t == best)
                .is_some_and(|(_, c, _)| *c >= 2),
            None => true,
        };
        let name_agreed = |votes: &[(String, u32)]| -> bool {
            if votes.iter().any(|(_, c)| *c >= 2) {
                return true;
            }
            let mut by_len: std::collections::BTreeMap<usize, Vec<(Vec<char>, u32)>> =
                std::collections::BTreeMap::new();
            for (s, c) in votes {
                if name_is_clean(s) {
                    let chars: Vec<char> = s.chars().collect();
                    by_len.entry(chars.len()).or_default().push((chars, *c));
                }
            }
            by_len.into_iter().any(|(len, group)| {
                let total: u32 = group.iter().map(|(_, c)| *c).sum();
                if len == 0 || total < 3 {
                    return false;
                }
                let mut agreed_pos = 0usize;
                for pos in 0..len {
                    let mut counts: std::collections::BTreeMap<char, u32> =
                        std::collections::BTreeMap::new();
                    for (chars, c) in &group {
                        let ch = chars[pos].to_ascii_lowercase();
                        *counts.entry(ch).or_insert(0) += *c;
                    }
                    if counts.values().any(|&cnt| cnt >= 2) {
                        agreed_pos += 1;
                    }
                }
                agreed_pos * 4 >= len * 3
            })
        };
        let vic_ok = name_agreed(&self.victim_votes);
        let atk_ok = self.row.attacker_name.is_none() || name_agreed(&self.attacker_votes);
        team_ok && vic_ok && atk_ok
    }
}

fn add_vote(votes: &mut Vec<(String, u32)>, name: &str) {
    if let Some((_, count)) = votes.iter_mut().find(|(s, _)| s == name) {
        *count = count.saturating_add(1);
    } else {
        votes.push((name.to_string(), 1));
    }
}

fn is_clean_parsed_row(parsed: &ParsedRow) -> bool {
    let is_clean_pvp = parsed.attacker_team.is_some()
        && parsed
            .attacker_name
            .as_deref()
            .map(name_is_clean)
            .unwrap_or(false);
    let is_clean_env = parsed.attacker_team.is_none() && parsed.is_cause_only;
    name_is_clean(&parsed.victim_name) && (is_clean_pvp || is_clean_env)
}

#[derive(Debug, Clone, Copy)]
struct BadgeBox {
    x: usize,
    w: usize,
    h: usize,
    y: usize,
}

pub struct FrameParser {
    // Cache of recently OCR'd row signatures -> multi-frame consensus entry with TTL
    sig_cache: HashMap<u64, SigCacheEntry>,
    recent_miss_sigs: HashMap<u64, u32>,
    frame_seq: u64,
    /// Auto-calibrated horizontal RIGHT edge (`rb_x + rb_w`) of the right-hand team badge column.
    locked_right_edge: Option<usize>,
    miss_at_lock: u32,
    kill_map_buf: Vec<f32>,
    knock_map_buf: Vec<f32>,
    neutral_map_buf: Vec<f32>,
    /// (Frame slot, attacker team, victim team), including rows with illegible names.
    pub knock_badges: Vec<(usize, u8, u8)>,
    pub ocr_calls_total: u64,
    pub ocr_skipped_cached: u64,
}

impl FrameParser {
    pub fn new() -> Self {
        Self {
            sig_cache: HashMap::new(),
            recent_miss_sigs: HashMap::new(),
            frame_seq: 0,
            locked_right_edge: None,
            miss_at_lock: 0,
            kill_map_buf: Vec::with_capacity(ROI_W * 16),
            knock_map_buf: Vec::with_capacity(ROI_W * 16),
            neutral_map_buf: Vec::with_capacity(ROI_W * 16),
            knock_badges: Vec::new(),
            ocr_calls_total: 0,
            ocr_skipped_cached: 0,
        }
    }

    pub fn clear_cache(&mut self) {
        self.knock_badges.clear();
        self.sig_cache.clear();
        self.recent_miss_sigs.clear();
        self.frame_seq = 0;
        self.locked_right_edge = None;
        self.miss_at_lock = 0;
    }

    /// Parses all active killfeed rows (up to 5, top-to-bottom) in a normalized 600x220 ROI frame.
    /// Auto-locates the right team badge column anywhere in x=515..582 and y=2..202 so different PUBG
    /// patches, safe-zone margins, localized HUDs, and YouTube streams all lock on automatically!
    pub fn parse_frame(
        &mut self,
        frame: &RoiFrame,
        icons: &IconBank,
        ocr: &WinOcr,
        mut log: Option<&mut DebugLogger>,
        now_ms: u64,
    ) -> Vec<ParsedRow> {
        self.knock_badges.clear();
        if frame.width != ROI_W || frame.height != ROI_H || frame.rgb.len() < ROI_W * ROI_H * 3 {
            return Vec::new();
        }
        self.frame_seq = self.frame_seq.wrapping_add(1);
        let cur_seq = self.frame_seq;
        if cur_seq.is_multiple_of(20) {
            self.sig_cache
                .retain(|_, entry| cur_seq.saturating_sub(entry.last_seen_seq) <= SIG_CACHE_MAX_AGE_FRAMES);
        }

        let candidates =
            find_right_badges(&frame.rgb, frame.width, frame.height, self.locked_right_edge);
        let mut results = Vec::new();
        for (slot, (rb_x, rb_w, rb_h, y0, _)) in candidates.into_iter().enumerate() {
            if results.len() >= MAX_KILLFEED_ROWS {
                break;
            }
            let badge = BadgeBox {
                x: rb_x,
                w: rb_w,
                h: rb_h,
                y: y0,
            };
            if let Some(parsed) =
                self.parse_slot(frame, slot, badge, icons, ocr, log.as_deref_mut(), true, now_ms)
            {
                self.locked_right_edge = Some(rb_x + rb_w);
                self.miss_at_lock = 0;
                results.push(parsed);
            }
        }
        // Victory-screen dimming recovery: PUBG's Chicken Dinner overlay uniformly dims the killfeed
        // to ~25% brightness while keeping the far-left "#1/XX" banner bright. Measure p99 strictly in
        // x=240..585, y=0..140; if dimmed (24..=135), apply scalar gain to recover the final kill!
        if results.is_empty() {
            if let Some(boosted) = try_boost_dimmed_victory_frame(frame) {
                let mut dim_cands = find_right_badges(
                    &boosted.rgb,
                    boosted.width,
                    boosted.height,
                    self.locked_right_edge,
                );
                if dim_cands.is_empty() && self.locked_right_edge.is_some() {
                    dim_cands = find_right_badges(&boosted.rgb, boosted.width, boosted.height, None);
                }
                for (slot, (rb_x, rb_w, rb_h, y0, _)) in dim_cands.into_iter().enumerate() {
                    if results.len() >= MAX_KILLFEED_ROWS {
                        break;
                    }
                    let badge = BadgeBox {
                        x: rb_x,
                        w: rb_w,
                        h: rb_h,
                        y: y0,
                    };
                    if let Some(parsed) =
                        self.parse_slot(&boosted, slot, badge, icons, ocr, log.as_deref_mut(), true, now_ms)
                    {
                        self.locked_right_edge = Some(rb_x + rb_w);
                        self.miss_at_lock = 0;
                        results.push(parsed);
                    }
                }
            }
        }
        if results.is_empty() && self.locked_right_edge.is_some() {
            self.miss_at_lock += 1;
            if self.miss_at_lock >= 4 {
                self.locked_right_edge = None;
                self.miss_at_lock = 0;
            }
        }
        if self.sig_cache.len() > 160 {
            self.sig_cache.clear();
        }
        if self.recent_miss_sigs.len() > 200 {
            self.recent_miss_sigs.clear();
        }
        results
    }

    fn log_miss(
        &mut self,
        log: &mut Option<&mut DebugLogger>,
        frame: &RoiFrame,
        slot: usize,
        miss_key: u64,
        reason: &str,
    ) {
        let Some(logger) = log.as_deref_mut() else {
            return;
        };
        if !logger.is_active() {
            return;
        }
        let count = self.recent_miss_sigs.entry(miss_key).or_insert(0);
        *count += 1;
        if *count == 1 {
            let snap = logger.save_roi_snapshot(&format!("miss_s{slot}"), frame);
            let snap_note = snap
                .map(|p| format!(" saved={p}"))
                .unwrap_or_default();
            logger.line(&format!("MISS slot={slot} reason={reason}{snap_note}"));
        }
    }

    fn parse_slot(
        &mut self,
        frame: &RoiFrame,
        slot: usize,
        badge: BadgeBox,
        icons: &IconBank,
        ocr: &WinOcr,
        mut log: Option<&mut DebugLogger>,
        allow_sig_cache: bool,
        now_ms: u64,
    ) -> Option<ParsedRow> {
        let rgb = &frame.rgb;
        let w = frame.width;
        let (rb_x, rb_w, rb_h, y0) = (badge.x, badge.w, badge.h, badge.y);

        // 1. Read right-hand victim team badge at auto-localized (rb_x, y0) of size (rb_w x rb_h)
        // (frame score already verified by find_right_badges)
        let Some((victim_team, v_conf, victim_color)) =
            icons.read_badge_number_sized(rgb, w, rb_x, y0, rb_w, rb_h)
        else {
            self.log_miss(&mut log, frame, slot, 0x1000 + slot as u64, "right_badge_digit_unreadable");
            return None;
        };
        // Center the 16px text/icon scan band vertically on the badge (handles both 14px and 16px tall badges!)
        let row_y0 = y0.saturating_sub((16usize.saturating_sub(rb_h)) / 2);
        if row_y0 + 16 > frame.height {
            return None;
        }

        // 2. Build 16px-tall foreground intensity maps across x=0..scan_w (reusing parser scratch buffers)
        let scan_w = rb_x.saturating_sub(1);
        if scan_w < 220 {
            return None;
        }
        let cyan_ink_hint =
            strip_has_cyan_ink(rgb, w, scan_w.saturating_sub(280), scan_w, row_y0, 24);
        let red_ink_hint =
            strip_has_red_ink(rgb, w, scan_w.saturating_sub(280), scan_w, row_y0, 24);
        self.kill_map_buf.resize(scan_w * 16, 0.0);
        self.knock_map_buf.resize(scan_w * 16, 0.0);
        let kill_map = &mut self.kill_map_buf[..scan_w * 16];
        let knock_map = &mut self.knock_map_buf[..scan_w * 16];

        for y in 0..16 {
            let row = (row_y0 + y) * w;
            for x in 0..scan_w {
                let p = (row + x) * 3;
                let r = rgb[p] as f32;
                let g = rgb[p + 1] as f32;
                let b = rgb[p + 2] as f32;
                let mn = r.min(g).min(b);
                let mx = r.max(g).max(b);
                let sat = mx - mn;

                // Bright kill/cyan ink map
                let v_kill = if cyan_ink_hint {
                    g.min(b).max(mn)
                } else {
                    mn
                };
                kill_map[y * scan_w + x] = ((v_kill - 118.0) / 110.0).clamp(0.0, 1.0);

                // Knock gray silhouette map (neutral gray + medium brightness, suppresses colored bg)
                let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                let neutral = ((55.0 - sat) / 30.0).clamp(0.0, 1.0);
                let gray_lvl = ((lum - 75.0) / 70.0).clamp(0.0, 1.0);
                knock_map[y * scan_w + x] = neutral * gray_lvl;
            }
        }

        // 3. Locate status icon (Kill 'X' vs Knock 'DBNO') and optional Headshot crosshair
        let status_max_x = scan_w.saturating_sub(36);
        let mut status = icons.find_status_icon(kill_map, knock_map, scan_w, 16, 160, status_max_x);
        // On a bright tinted background (e.g. blue Miramar sky or saturated yellow wall) the gray knock
        // icon can be darker than its surroundings and inherit slight backdrop tint. Separate neutral ink
        // relative to the backdrop's 75th-percentile saturation!
        if status.as_ref().is_none_or(|s| s.kind == StatusKind::Knock && s.score < STRONG_KNOCK) {
            self.neutral_map_buf.resize(scan_w * 16, 0.0);
            let neutral_map = &mut self.neutral_map_buf[..scan_w * 16];
            let mut sat_hist = [0u32; 256];
            let mut sat_total = 0u32;
            for y in 0..16 {
                for x in 160..scan_w {
                    let i = ((row_y0 + y) * w + x) * 3;
                    let (r, g, b) = (rgb[i], rgb[i + 1], rgb[i + 2]);
                    let sat = r.max(g).max(b) - r.min(g).min(b);
                    sat_hist[sat as usize] += 1;
                    sat_total += 1;
                }
            }
            let target = (sat_total as u64 * 75 / 100) as u32;
            let mut acc = 0u32;
            let mut sat_p75 = 0u8;
            for (v, &c) in sat_hist.iter().enumerate() {
                acc += c;
                if acc >= target {
                    sat_p75 = v as u8;
                    break;
                }
            }
            let (sat_thresh, sat_span) = if sat_p75 > 45 {
                (((sat_p75 as f32) - 15.0).clamp(24.0, 75.0), 22.0f32)
            } else {
                (20.0f32, 15.0f32)
            };
            for y in 0..16 {
                for x in 0..scan_w {
                    let i = ((row_y0 + y) * w + x) * 3;
                    let (r, g, b) = (rgb[i], rgb[i + 1], rgb[i + 2]);
                    let sat = r.max(g).max(b) - r.min(g).min(b);
                    neutral_map[y * scan_w + x] = ((sat_thresh - sat as f32) / sat_span)
                        .clamp(0.0, 1.0)
                        * ((g as f32 - 40.0) / 30.0).clamp(0.0, 1.0);
                }
            }
            if let Some(hit) = icons.find_dbno_icon(neutral_map, scan_w, 16, 160, status_max_x) {
                if hit.score >= STRONG_KNOCK {
                    knock_map.copy_from_slice(neutral_map);
                    status = Some(hit);
                }
            }
        }
        // On bright neutral/overcast rainy sky (e.g. overcast Erangel sky, fog, smoke), both the sky
        // and the DBNO icon have low saturation, so the dark-gray knock silhouette is inverted (darker
        // than the surrounding sky). Isolate dark neutral ink relative to the strip's 75th-percentile luma!
        if status.as_ref().is_none_or(|s| s.kind == StatusKind::Knock && s.score < STRONG_KNOCK) {
            let mut lum_hist = [0u32; 256];
            let mut lum_total = 0u32;
            for y in 0..16 {
                for x in 160..scan_w {
                    let i = ((row_y0 + y) * w + x) * 3;
                    let lum = ((77u16 * rgb[i] as u16 + 150u16 * rgb[i + 1] as u16 + 29u16 * rgb[i + 2] as u16) >> 8) as usize;
                    lum_hist[lum] += 1;
                    lum_total += 1;
                }
            }
            let target = (lum_total as u64 * 75 / 100) as u32;
            let mut acc = 0u32;
            let mut lum_p75 = 0u8;
            for (v, &c) in lum_hist.iter().enumerate() {
                acc += c;
                if acc >= target {
                    lum_p75 = v as u8;
                    break;
                }
            }
            if lum_p75 >= 95 {
                self.neutral_map_buf.resize(scan_w * 16, 0.0);
                let dark_map = &mut self.neutral_map_buf[..scan_w * 16];
                let bg = lum_p75 as f32;
                for y in 0..16 {
                    for x in 0..scan_w {
                        let i = ((row_y0 + y) * w + x) * 3;
                        let (r, g, b) = (rgb[i] as f32, rgb[i + 1] as f32, rgb[i + 2] as f32);
                        let sat = r.max(g).max(b) - r.min(g).min(b);
                        let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                        let dark_inv = ((bg - lum - 16.0) / 48.0).clamp(0.0, 1.0);
                        let neutral = ((68.0 - sat) / 28.0).clamp(0.0, 1.0);
                        dark_map[y * scan_w + x] = dark_inv * neutral;
                    }
                }
                if let Some(hit) = icons.find_dbno_icon(dark_map, scan_w, 16, 160, status_max_x) {
                    let better = status.as_ref().is_none_or(|cur| hit.score > cur.score);
                    if hit.score >= STRONG_KNOCK && better {
                        knock_map.copy_from_slice(dark_map);
                        status = Some(hit);
                    }
                }
            }
        }
        // Enemy-hits-own-team rows render Kill 'X' (and [HS]/weapon/names) in salmon-red ink,
        // whose min(R,G,B) stays dark and misses white kill_map. Scan crimson opponent map as fallback.
        let mut used_red_status = false;
        if red_ink_hint
            && status
                .as_ref()
                .is_none_or(|s| s.kind == StatusKind::Knock && s.score < STRONG_KNOCK)
        {
            let mut red_kill_map = vec![0.0f32; scan_w * 16];
            for y in 0..16 {
                let row = (row_y0 + y) * w;
                for x in 0..scan_w {
                    let p = (row + x) * 3;
                    let (r, g, b) = (rgb[p] as f32, rgb[p + 1] as f32, rgb[p + 2] as f32);
                    if r >= 135.0 {
                        let opp = crimson_opp(r, g, b);
                        red_kill_map[y * scan_w + x] = ((opp - 18.0) / 55.0).clamp(0.0, 1.0);
                    }
                }
            }
            if let Some(hit) =
                icons.find_status_icon(&red_kill_map, knock_map, scan_w, 16, 160, status_max_x)
            {
                let prefer = match &status {
                    None => true,
                    Some(cur) => hit.kind == StatusKind::Kill || hit.score > cur.score,
                };
                if prefer {
                    if hit.kind == StatusKind::Kill {
                        kill_map.copy_from_slice(&red_kill_map);
                        used_red_status = true;
                    }
                    status = Some(hit);
                }
            }
        }
        let Some(mut status) = status else {
            self.log_miss(
                &mut log,
                frame,
                slot,
                0x2000 + ((victim_team as u64) << 4) + slot as u64,
                &format!("status_icon_not_found rbadge=#{victim_team}(conf={v_conf:.2}) at ({rb_x},{y0})"),
            );
            return None;
        };

        // Detect dimmed red ink on enemy-knocks-own-team rows FIRST (DBNO is gray, weapon/[HS]/names are red).
        // Checking red before dim-cyan prevents bright cyan-blue Miramar sky from masking red own-team knocks!
        let red_knock_hint = status.kind == StatusKind::Knock
            && (strip_has_dim_red_ink(
                rgb,
                w,
                status.status_x.saturating_sub(110),
                status.status_x,
                row_y0,
                24,
            ) || strip_has_dim_red_ink(
                rgb,
                w,
                (status.status_x + status.status_w + 4).min(scan_w),
                scan_w,
                row_y0,
                12,
            ));
        // Build a combined colored+neutral ink map for red/cyan knock rows so row signatures
        // and attacker-text fallback bounds don't collapse to zero on saturated team knock text.
        let mut colored_knock_map: Option<Vec<f32>> = None;
        if red_knock_hint {
            let mut red_map = vec![0.0f32; scan_w * 16];
            for y in 0..16 {
                let row = (row_y0 + y) * w;
                for x in 0..scan_w {
                    let p = (row + x) * 3;
                    let (r, g, b) = (rgb[p] as f32, rgb[p + 1] as f32, rgb[p + 2] as f32);
                    if r >= 90.0 {
                        let opp = (r - g.max(b) - 0.8 * (g - b).abs()).max(0.0);
                        red_map[y * scan_w + x] = ((opp - 10.0) / 40.0).clamp(0.0, 1.0);
                    }
                }
            }
            if !status.headshot {
                let (has_hs, left_edge) = icons.find_headshot_left_of(&red_map, scan_w, status.status_x);
                if has_hs {
                    status.headshot = true;
                    status.left_edge = left_edge;
                }
            }
            for (dst, &k) in red_map.iter_mut().zip(knock_map.iter()) {
                *dst = dst.max(k);
            }
            colored_knock_map = Some(red_map);
        }

        // Detect dimmed cyan ink on own-team knocks (PUBG dims cyan knock rows to teal G≈B >> R).
        // Use distinct x-column thresholds (> max 22px badge width on the attacker/weapon side,
        // and strictly badge-free victim strip on the right) so a single teal enemy badge never triggers it.
        let cyan_knock_hint = status.kind == StatusKind::Knock
            && !red_knock_hint
            && (strip_has_dim_cyan_ink(
                rgb,
                w,
                status.status_x.saturating_sub(110),
                status.status_x,
                row_y0,
                24,
            ) || strip_has_dim_cyan_ink(
                rgb,
                w,
                (status.status_x + status.status_w + 4).min(scan_w),
                scan_w,
                row_y0,
                12,
            ));
        if cyan_knock_hint {
            // Compute dimmed cyan opponent channel with per-strip p40 floor subtraction
            // so bright cyan Miramar sky stays 0.0 while teammate knock text/icons remain crisp.
            let hx_end = status.status_x.min(scan_w);
            let hx_start = hx_end.saturating_sub(80);
            let mut raw_teal = Vec::with_capacity((hx_end.saturating_sub(hx_start)) * 16);
            for y in 0..16 {
                let row = (row_y0 + y) * w;
                for x in hx_start..hx_end {
                    let p = (row + x) * 3;
                    let (r, g, b) = (rgb[p] as f32, rgb[p + 1] as f32, rgb[p + 2] as f32);
                    raw_teal.push((g.min(b) - r - 0.8 * (g - b).abs()).max(0.0));
                }
            }
            raw_teal.sort_by(|a, b| a.total_cmp(b));
            let bg_teal = if raw_teal.is_empty() {
                0.0
            } else {
                raw_teal[(raw_teal.len() * 40 / 100).min(raw_teal.len() - 1)]
            };
            let mut cyan_map = vec![0.0f32; scan_w * 16];
            for y in 0..16 {
                let row = (row_y0 + y) * w;
                for x in 0..scan_w {
                    let p = (row + x) * 3;
                    let (r, g, b) = (rgb[p] as f32, rgb[p + 1] as f32, rgb[p + 2] as f32);
                    let teal = g.min(b) - r - 0.8 * (g - b).abs();
                    cyan_map[y * scan_w + x] =
                        ((teal - bg_teal - 6.0) / 34.0).clamp(0.0, 1.0);
                }
            }
            if !status.headshot {
                let (has_hs, left_edge) = icons.find_headshot_left_of(&cyan_map, scan_w, status.status_x);
                if has_hs {
                    status.headshot = true;
                    status.left_edge = left_edge;
                }
            }
            for (dst, &k) in cyan_map.iter_mut().zip(knock_map.iter()) {
                *dst = dst.max(k);
            }
            colored_knock_map = Some(cyan_map);
        }

        let strong_knock = status.kind == StatusKind::Knock && status.score >= STRONG_KNOCK;
        // Check row signature (including left attacker/weapon fingerprint + TTL) to skip redundant OCR
        // once a row has passed multi-frame consensus (2 identical reads or 3-sample vote).
        // After a gap even the same signature must earn independent votes again.
        // Skip caching when previewing or when the strip is flat/saturated (e.g. bright sky/snow).
        let sig_knock_map = colored_knock_map.as_deref().unwrap_or(knock_map);
        let (sig, sig_cacheable) =
            compute_row_signature(victim_team, &status, kill_map, sig_knock_map, scan_w, rb_x);
        let use_cache = allow_sig_cache && sig_cacheable;
        if use_cache {
            if let Some(entry) = self.sig_cache.get_mut(&sig) {
                if entry.is_fresh(self.frame_seq, now_ms)
                    && entry.row.victim_team == victim_team
                    && entry.row.action == status.kind
                    && entry.frozen
                    && !entry.row.is_cause_only
                {
                    entry.last_seen_seq = self.frame_seq;
                    entry.last_seen_ms = now_ms;
                    self.ocr_skipped_cached += 1;
                    let mut copy = entry.row.clone();
                    copy.row_slot = slot;
                    copy.cached_attack = true;
                    // A cached attacker badge is not another independent knock vote.
                    return Some(copy);
                }
            }
        }

        // 4. Segment & match optional weapon/cause silhouette immediately left of status.left_edge.
        // Run both the exact 16px badge-aligned band and the expanded 20px band (`row_y0-2..+18`)
        // with saturated progressive-skin border suppression on white kill rows, adopting `tall`
        // whenever it scores higher (captures tall curved magazines like ACE32/Beryl and M16A4
        // carry handles while preserving tight 16px matches on progressive skin banners like AUG A3).
        let wy0 = row_y0.saturating_sub(2);
        let wh = (frame.height.saturating_sub(wy0)).min(20);
        let (weapon_match, atk_right_bound) = match status.kind {
            StatusKind::Kill => {
                let tight = find_weapon_left_of(
                    &self.kill_map_buf[..scan_w * 16],
                    scan_w,
                    16,
                    status.left_edge,
                    icons,
                );
                let mut wmap = vec![0.0f32; scan_w * wh];
                for y in 0..wh {
                    let row = (wy0 + y) * w;
                    for x in 0..status.left_edge.min(scan_w) {
                        let p = (row + x) * 3;
                        let (r, g, b) = (rgb[p] as f32, rgb[p + 1] as f32, rgb[p + 2] as f32);
                        let mn = r.min(g).min(b);
                        let mx = r.max(g).max(b);
                        let v_kill = if cyan_ink_hint {
                            g.min(b).max(mn)
                        } else if mx - mn > 75.0 {
                            0.0
                        } else {
                            mn
                        };
                        wmap[y * scan_w + x] = ((v_kill - 118.0) / 110.0).clamp(0.0, 1.0);
                    }
                }
                let tall = find_weapon_left_of(&wmap, scan_w, wh, status.left_edge, icons);
                let mut primary = match (&tight.0, &tall.0) {
                    (Some(a), Some(b)) if b.score > a.score + 0.005 => tall,
                    (Some(_), _) => tight,
                    (None, Some(_)) => tall,
                    (None, None) => tight,
                };
                if used_red_status || (primary.0.is_none() && red_ink_hint) {
                    let mut rmap = vec![0.0f32; scan_w * wh];
                    for y in 0..wh {
                        let row = (wy0 + y) * w;
                        for x in 0..status.left_edge.min(scan_w) {
                            let p = (row + x) * 3;
                            let (r, g, b) =
                                (rgb[p] as f32, rgb[p + 1] as f32, rgb[p + 2] as f32);
                            if r >= 115.0 {
                                let opp = (r - g.max(b) - 0.8 * (g - b).abs()).max(0.0);
                                rmap[y * scan_w + x] = ((opp - 14.0) / 48.0).clamp(0.0, 1.0);
                            }
                        }
                    }
                    let red_weap = find_weapon_left_of(&rmap, scan_w, wh, status.left_edge, icons);
                    let take_red = match (&primary.0, &red_weap.0) {
                        (None, Some(_)) => true,
                        (Some(a), Some(b)) => used_red_status && b.score > a.score,
                        _ => false,
                    };
                    if take_red {
                        primary = red_weap;
                    }
                }
                if primary.0.is_some() {
                    primary
                } else {
                    // Softer-threshold pass strictly for thin environmental cause icons (e.g. Bluezone ring)
                    for y in 0..wh {
                        let row = (wy0 + y) * w;
                        for x in 0..status.left_edge.min(scan_w) {
                            let p = (row + x) * 3;
                            let (r, g, b) = (rgb[p] as f32, rgb[p + 1] as f32, rgb[p + 2] as f32);
                            let mn = r.min(g).min(b);
                            wmap[y * scan_w + x] = ((mn - 88.0) / 138.0).clamp(0.0, 1.0);
                        }
                    }
                    let soft = find_weapon_left_of(&wmap, scan_w, wh, status.left_edge, icons);
                    if soft.0.as_ref().is_some_and(|m| m.is_cause_only) {
                        soft
                    } else {
                        primary
                    }
                }
            }
            StatusKind::Knock => {
                let mut res = (None, status.left_edge.saturating_sub(3));
                if cyan_knock_hint {
                    // Teal opponent channel `min(G,B) - R - 0.8*|G-B|` with local p40 sky-floor subtraction:
                    // stays 0 on bright cyan Miramar sky (where raw teal ≈ 36), foliage, sand, and snow
                    // while isolating dimmed teal weapons!
                    let wx_end = status.left_edge.min(scan_w);
                    let wx_start = wx_end.saturating_sub(96);
                    let mut raw_teal = Vec::with_capacity((wx_end.saturating_sub(wx_start)) * wh);
                    for y in 0..wh {
                        let row = (wy0 + y) * w;
                        for x in wx_start..wx_end {
                            let p = (row + x) * 3;
                            let (r, g, b) = (rgb[p] as f32, rgb[p + 1] as f32, rgb[p + 2] as f32);
                            raw_teal.push((g.min(b) - r - 0.8 * (g - b).abs()).max(0.0));
                        }
                    }
                    raw_teal.sort_by(|a, b| a.total_cmp(b));
                    let bg_teal = if raw_teal.is_empty() {
                        0.0
                    } else {
                        raw_teal[(raw_teal.len() * 40 / 100).min(raw_teal.len() - 1)]
                    };
                    let mut cmap = vec![0.0f32; scan_w * wh];
                    for y in 0..wh {
                        let row = (wy0 + y) * w;
                        for x in 0..wx_end {
                            let p = (row + x) * 3;
                            let (r, g, b) = (rgb[p] as f32, rgb[p + 1] as f32, rgb[p + 2] as f32);
                            let teal = g.min(b) - r - 0.8 * (g - b).abs();
                            cmap[y * scan_w + x] = ((teal - bg_teal - 7.0) / 33.0).clamp(0.0, 1.0);
                        }
                    }
                    res = find_weapon_left_of(&cmap, scan_w, wh, status.left_edge, icons);
                }
                if res.0.is_none() && red_knock_hint {
                    // Smooth red opponent channel isolates dimmed red weapons on enemy-knocks-own-team rows
                    // (over bright sky, Miramar sand, Sanhok foliage, and Vikendi snow!) without eroding thin barrels.
                    let mut rmap = vec![0.0f32; scan_w * wh];
                    for y in 0..wh {
                        let row = (wy0 + y) * w;
                        for x in 0..status.left_edge.min(scan_w) {
                            let p = (row + x) * 3;
                            let (r, g, b) = (rgb[p] as f32, rgb[p + 1] as f32, rgb[p + 2] as f32);
                            if r >= 90.0 {
                                let opp = (r - g.max(b) - 0.8 * (g - b).abs()).max(0.0);
                                rmap[y * scan_w + x] = ((opp - 10.0) / 38.0).clamp(0.0, 1.0);
                            }
                        }
                    }
                    res = find_weapon_left_of(&rmap, scan_w, wh, status.left_edge, icons);
                }
                if res.0.is_none() {
                    let tight = find_weapon_left_of(
                        &self.knock_map_buf[..scan_w * 16],
                        scan_w,
                        16,
                        status.left_edge,
                        icons,
                    );
                    let mut kmap = vec![0.0f32; scan_w * wh];
                    for y in 0..wh {
                        let row = (wy0 + y) * w;
                        for x in 0..status.left_edge.min(scan_w) {
                            let p = (row + x) * 3;
                            let (r, g, b) = (rgb[p] as f32, rgb[p + 1] as f32, rgb[p + 2] as f32);
                            let sat = r.max(g).max(b) - r.min(g).min(b);
                            let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                            let neutral = ((55.0 - sat) / 30.0).clamp(0.0, 1.0);
                            let gray_lvl = ((lum - 75.0) / 70.0).clamp(0.0, 1.0);
                            kmap[y * scan_w + x] = neutral * gray_lvl;
                        }
                    }
                    let tall = find_weapon_left_of(&kmap, scan_w, wh, status.left_edge, icons);
                    res = match (&tight.0, &tall.0) {
                        (Some(a), Some(b)) if b.score > a.score + 0.005 => tall,
                        (Some(_), _) => tight,
                        (None, Some(_)) => tall,
                        (None, None) => tight,
                    };
                }
                if res.0.is_none() {
                    // Fallback for gray knock weapons/causes over strongly tinted backgrounds (e.g. blue map)
                    let mut nmap = vec![0.0f32; scan_w * wh];
                    for y in 0..wh {
                        let row = (wy0 + y) * w;
                        for x in 0..status.left_edge.min(scan_w) {
                            let p = (row + x) * 3;
                            let (r, g, b) = (rgb[p] as f32, rgb[p + 1] as f32, rgb[p + 2] as f32);
                            let sat = r.max(g).max(b) - r.min(g).min(b);
                            let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                            let neutral = ((42.0 - sat) / 24.0).clamp(0.0, 1.0);
                            let gray_lvl = ((lum - 52.0) / 55.0).clamp(0.0, 1.0);
                            nmap[y * scan_w + x] = neutral * gray_lvl;
                        }
                    }
                    let alt = find_weapon_left_of(&nmap, scan_w, wh, status.left_edge, icons);
                    if alt.0.is_some() {
                        res = alt;
                    }
                }
                if res.0.is_none() {
                    // Fallback for dark-gray knock weapons on bright overcast/rainy neutral sky
                    let wx_end = status.left_edge.min(scan_w);
                    let wx_start = wx_end.saturating_sub(110);
                    let mut lum_hist = [0u32; 256];
                    let mut lum_total = 0u32;
                    for y in 0..wh {
                        let row = (wy0 + y) * w;
                        for x in wx_start..wx_end {
                            let p = (row + x) * 3;
                            let lum = ((77u16 * rgb[p] as u16 + 150u16 * rgb[p + 1] as u16 + 29u16 * rgb[p + 2] as u16) >> 8) as usize;
                            lum_hist[lum] += 1;
                            lum_total += 1;
                        }
                    }
                    let target = (lum_total as u64 * 75 / 100) as u32;
                    let mut acc = 0u32;
                    let mut lum_p75 = 0u8;
                    for (v, &c) in lum_hist.iter().enumerate() {
                        acc += c;
                        if acc >= target {
                            lum_p75 = v as u8;
                            break;
                        }
                    }
                    if lum_p75 >= 95 {
                        let bg = lum_p75 as f32;
                        let mut dmap = vec![0.0f32; scan_w * wh];
                        for y in 0..wh {
                            let row = (wy0 + y) * w;
                            for x in 0..wx_end {
                                let p = (row + x) * 3;
                                let (r, g, b) = (rgb[p] as f32, rgb[p + 1] as f32, rgb[p + 2] as f32);
                                let sat = r.max(g).max(b) - r.min(g).min(b);
                                let lum = 0.299 * r + 0.587 * g + 0.114 * b;
                                let dark_inv = ((bg - lum - 16.0) / 48.0).clamp(0.0, 1.0);
                                let neutral = ((68.0 - sat) / 28.0).clamp(0.0, 1.0);
                                dmap[y * scan_w + x] = dark_inv * neutral;
                            }
                        }
                        let dark_weap = find_weapon_left_of(&dmap, scan_w, wh, status.left_edge, icons);
                        if dark_weap.0.is_some() {
                            res = dark_weap;
                        }
                    }
                }
                res
            }
        };

        // 5. Find left team badge (attacker team) scanning left from atk_right_bound
        let left_badge = if weapon_match
            .as_ref()
            .map(|w| w.is_cause_only)
            .unwrap_or(false)
        {
            None
        } else {
            find_left_team_badge(rgb, w, frame.height, y0, atk_right_bound, rb_w, rb_h, icons)
        };

        // 6. OCR Victim Name: strictly between status icon right edge and right team badge
        let vic_x1 = rb_x.saturating_sub(2);
        let vic_x0 = (status.status_x + status.status_w + 4).min(vic_x1.saturating_sub(6));
        let vic_red = used_red_status
            || red_knock_hint
            || match status.kind {
                StatusKind::Kill => strip_has_red_ink(rgb, w, vic_x0, vic_x1, row_y0, 10),
                StatusKind::Knock => strip_has_dim_red_ink(rgb, w, vic_x0, vic_x1, row_y0, 8),
            };
        let vic_cyan = !vic_red
            && match status.kind {
                StatusKind::Kill => strip_has_cyan_ink(rgb, w, vic_x0, vic_x1, row_y0, 10),
                StatusKind::Knock => strip_has_dim_cyan_ink(rgb, w, vic_x0, vic_x1, row_y0, 8),
            };
        let vic_style = if vic_red {
            TextStyle::RedTeammate
        } else if vic_cyan {
            TextStyle::CyanTeammate
        } else {
            match status.kind {
                StatusKind::Kill => TextStyle::WhiteKill,
                StatusKind::Knock => TextStyle::GrayKnock,
            }
        };
        let victim_name = ocr.recognize_name_strip(rgb, w, vic_x0, vic_x1, row_y0, vic_style);
        self.ocr_calls_total += 1;

        // 7. OCR Attacker Name (if left team badge found, OR fallback scan when a PvP weapon matched
        // so an unusually dark/occluded left badge never wipes the attacker name to "???")
        let (attacker_team, attacker_name, attacker_width_px) =
            if let Some((atk_team, badge_x, badge_w, _)) = left_badge {
                let atk_x0 = (badge_x + badge_w + 2).min(atk_right_bound);
                let atk_x1 = atk_right_bound;
                let atk_red = used_red_status
                    || red_knock_hint
                    || match status.kind {
                        StatusKind::Kill => strip_has_red_ink(rgb, w, atk_x0, atk_x1, row_y0, 10),
                        StatusKind::Knock => {
                            strip_has_dim_red_ink(rgb, w, atk_x0, atk_x1, row_y0, 8)
                        }
                    };
                let atk_cyan = !atk_red
                    && match status.kind {
                        StatusKind::Kill => strip_has_cyan_ink(rgb, w, atk_x0, atk_x1, row_y0, 10),
                        StatusKind::Knock => {
                            strip_has_dim_cyan_ink(rgb, w, atk_x0, atk_x1, row_y0, 8)
                        }
                    };
                let atk_style = if atk_red {
                    TextStyle::RedTeammate
                } else if atk_cyan {
                    TextStyle::CyanTeammate
                } else {
                    match status.kind {
                        StatusKind::Kill => TextStyle::WhiteKill,
                        StatusKind::Knock => TextStyle::GrayKnock,
                    }
                };
                let (name, width_px) = if atk_x1 > atk_x0 + 8 {
                    self.ocr_calls_total += 1;
                    (
                        ocr.recognize_name_strip(rgb, w, atk_x0, atk_x1, row_y0, atk_style),
                        (atk_x1 - atk_x0) as u16,
                    )
                } else {
                    (String::new(), 0u16)
                };
                (
                    Some(atk_team),
                    if name.is_empty() { None } else { Some(name) },
                    width_px,
                )
            } else if weapon_match
                .as_ref()
                .is_some_and(|m| !m.is_cause_only)
                && atk_right_bound > 54
            {
                let active_map = match status.kind {
                    StatusKind::Kill => &self.kill_map_buf[..scan_w * 16],
                    StatusKind::Knock => colored_knock_map
                        .as_deref()
                        .unwrap_or(&self.knock_map_buf[..scan_w * 16]),
                };
                let atk_x0 = find_attacker_text_left_fallback(active_map, scan_w, atk_right_bound);
                let atk_x1 = atk_right_bound;
                let atk_red = used_red_status
                    || red_knock_hint
                    || match status.kind {
                        StatusKind::Kill => strip_has_red_ink(rgb, w, atk_x0, atk_x1, row_y0, 10),
                        StatusKind::Knock => {
                            strip_has_dim_red_ink(rgb, w, atk_x0, atk_x1, row_y0, 8)
                        }
                    };
                let atk_cyan = !atk_red
                    && match status.kind {
                        StatusKind::Kill => strip_has_cyan_ink(rgb, w, atk_x0, atk_x1, row_y0, 10),
                        StatusKind::Knock => {
                            strip_has_dim_cyan_ink(rgb, w, atk_x0, atk_x1, row_y0, 8)
                        }
                    };
                let atk_style = if atk_red {
                    TextStyle::RedTeammate
                } else if atk_cyan {
                    TextStyle::CyanTeammate
                } else {
                    match status.kind {
                        StatusKind::Kill => TextStyle::WhiteKill,
                        StatusKind::Knock => TextStyle::GrayKnock,
                    }
                };
                let (name, width_px) = if atk_x1 > atk_x0 + 16 {
                    self.ocr_calls_total += 1;
                    (
                        ocr.recognize_name_strip(rgb, w, atk_x0, atk_x1, row_y0, atk_style),
                        (atk_x1 - atk_x0) as u16,
                    )
                } else {
                    (String::new(), 0u16)
                };
                (
                    None,
                    if name.len() >= 3 { Some(name) } else { None },
                    width_px,
                )
            } else {
                (None, None, 0u16)
            };

        if let Some(logger) = log {
            if logger.is_active() {
                let w_desc = weapon_match
                    .as_ref()
                    .map(|m| format!("{}({:.2})", m.name, m.score))
                    .unwrap_or_else(|| "none".to_string());
                let low_conf = v_conf < 0.65 || victim_name.len() < 2 || (attacker_team.is_some() && attacker_name.is_none());
                let snap_note = if low_conf {
                    let low_key = 0x3000u64 ^ sig;
                    let cnt = self.recent_miss_sigs.entry(low_key).or_insert(0);
                    *cnt += 1;
                    if *cnt == 1 {
                        logger
                            .save_roi_snapshot(&format!("low_s{slot}_t{victim_team}"), frame)
                            .map(|p| format!(" saved={p}"))
                            .unwrap_or_default()
                    } else {
                        String::new()
                    }
                } else {
                    String::new()
                };
                logger.line(&format!(
                    "ROW slot={slot} rbadge=#{victim_team}({v_conf:.2}) status={:?}({:.2}) hs={} weap={w_desc} lbadge={:?} atk={:?} vic={:?}{snap_note}",
                    status.kind, status.score, status.headshot, attacker_team, attacker_name, victim_name
                ));
            }
        }

        if strong_knock {
            if let Some(team) = attacker_team {
                self.knock_badges.push((slot, team, victim_team));
            }
        }
        // Require at least a minimally plausible victim name or attacker team to avoid mid-fade garbage
        if victim_name.len() < 2 && attacker_team.is_none() {
            return None;
        }
        // A faint icon with no left badge can turn the entire row into a single
        // bogus victim name. Keep team-only evidence out of player matching.
        if status.kind == StatusKind::Knock && weapon_match.is_none() {
            if victim_name.is_empty() || (attacker_name.is_none() && !name_is_clean(&victim_name))
                || (attacker_team.is_none() && !strong_knock)
            {
                return None;
            }
        }

        let is_cause_only = weapon_match.as_ref().is_some_and(|m| m.is_cause_only);
        let victim_width_px = vic_x1.saturating_sub(vic_x0) as u16;

        let parsed = ParsedRow {
            row_slot: slot,
            attacker_color: left_badge.map(|(_, _, _, color)| color),
            victim_color,
            attacker_team,
            attacker_name,
            victim_team,
            victim_name: if victim_name.is_empty() {
                format!("Player#{}", victim_team)
            } else {
                victim_name
            },
            action: status.kind,
            headshot: status.headshot && !is_cause_only,
            weapon_name: weapon_match.as_ref().map(|m| m.name.clone()),
            weapon_icon: weapon_match.as_ref().map(|m| m.icon_rel_path.clone()),
            weapon_score: weapon_match.as_ref().map(|m| m.score).unwrap_or(0.0),
            is_cause_only,
            attacker_width_px,
            victim_width_px,
            consensus_verified: false,
            cached_attack: false,
        };

        // Multi-frame row consensus: take 2 samples (early-stop & freeze if identical) or 3-sample vote
        // before freezing in sig_cache, while never starting a cache entry from an incomplete fade-in row
        // or reusing a cache entry already touched in the current frame.
        if use_cache {
            let is_clean_row = is_clean_parsed_row(&parsed);
            let has_fresh_entry = self.sig_cache.get(&sig).is_some_and(|e| {
                e.is_fresh(self.frame_seq, now_ms)
                    && e.row.victim_team == parsed.victim_team
                    && e.row.action == parsed.action
            });
            if has_fresh_entry {
                let entry = self.sig_cache.get_mut(&sig).unwrap();
                return Some(entry.record_sample(self.frame_seq, now_ms, &parsed, is_clean_row));
            }
            if is_clean_row
                && self
                    .sig_cache
                    .get(&sig)
                    .is_none_or(|e| e.last_seen_seq != self.frame_seq)
            {
                self.sig_cache
                    .insert(sig, SigCacheEntry::from_sample(self.frame_seq, now_ms, &parsed));
            }
        }
        Some(parsed)
    }
}

fn name_is_clean(s: &str) -> bool {
    if s.len() < 3 || s.starts_with("Player#") {
        return false;
    }
    let bad = s
        .chars()
        .filter(|c| !c.is_ascii_alphanumeric() && !matches!(c, '[' | ']' | ' ' | '_' | '-'))
        .count();
    bad == 0
}

/// Scans PUBG's bottom-left squad HUD (360x220 normalized from 0,860 at 1920x1080) for active teammate rows.
/// Returns `(slot_index 0..4, nickname)` so each fixed HUD slot can be retried and upgraded cleanly over time.
/// Safely returns empty when inventory, map, or lobby hides the bottom-left team list.
pub fn parse_bottom_left_squad_hud(frame: &RoiFrame, ocr: &WinOcr) -> Vec<(usize, String)> {
    if frame.width != HUD_W || frame.height != HUD_H || frame.rgb.len() < HUD_W * HUD_H * 3 {
        return Vec::new();
    }
    let rgb = &frame.rgb;
    let mut found = Vec::new();

    // Calibrated 1080p bottom-left HUD slots (Squad slots 0..3; Duo occupies slots 2 and 3)
    for (slot_idx, &sy) in [53usize, 91, 129, 167].iter().enumerate() {
        if sy + 23 >= HUD_H {
            continue;
        }
        // 1. Check colored 18x18 player marker square (x=34..52, y=sy..sy+18) for uniform solid fill
        let mut sat_cnt = 0usize;
        let mut sum_r = 0.0f32;
        let mut sum_g = 0.0f32;
        let mut sum_b = 0.0f32;
        let mut sat_pixels: Vec<(f32, f32, f32)> = Vec::with_capacity(324);

        for y in sy..(sy + 18) {
            let row = y * HUD_W;
            for x in 34..52 {
                let p = (row + x) * 3;
                let (r, g, b) = (rgb[p], rgb[p + 1], rgb[p + 2]);
                let mx = r.max(g).max(b);
                let mn = r.min(g).min(b);
                if (mx - mn) > 65 && mx > 110 {
                    sat_cnt += 1;
                    sum_r += r as f32;
                    sum_g += g as f32;
                    sum_b += b as f32;
                    sat_pixels.push((r as f32, g as f32, b as f32));
                }
            }
        }
        if sat_cnt < 180 {
            continue;
        }
        let n = sat_cnt as f32;
        let (mr, mg, mb) = (sum_r / n, sum_g / n, sum_b / n);
        let var: f32 = sat_pixels
            .iter()
            .map(|(r, g, b)| ((r - mr).powi(2) + (g - mg).powi(2) + (b - mb).powi(2)) / 3.0)
            .sum::<f32>()
            / n;
        if var.sqrt() > 42.0 {
            continue;
        }

        // 2. Check semi-transparent dark name bar (x=54..252) with crisp white letters
        let mut name_white = 0usize;
        let mut name_dark = 0usize;
        for y in sy..(sy + 18) {
            let row = y * HUD_W;
            for x in 54..252 {
                let p = (row + x) * 3;
                let (r, g, b) = (rgb[p], rgb[p + 1], rgb[p + 2]);
                if r.min(g).min(b) > 165 {
                    name_white += 1;
                }
                if r.max(g).max(b) < 125 {
                    name_dark += 1;
                }
            }
        }
        if !(40..=1350).contains(&name_white) || name_dark < 1050 {
            continue;
        }

        // 3. OCR the white nickname strip (with soft-contrast fallback for downscaled screens)
        let raw = ocr.recognize_hud_name_strip(rgb, HUD_W, 54, 252, sy + 1);
        let cleaned = raw.trim().to_string();
        let alnum = cleaned.chars().filter(|c| c.is_ascii_alphanumeric()).count();
        if alnum >= 3 && name_is_clean(&cleaned) {
            found.push((slot_idx, cleaned));
        }
    }

    found
}

/// Reads the bottom-right PUBG watermark under the minimap (`<Nick> - <Version> - <six-character alphanumeric MatchID>`).
/// Returns `None` in lobby (no six-character alphanumeric match ID suffix) or when occluded.
pub fn parse_bottom_right_match_id(frame: &RoiFrame, ocr: &WinOcr) -> Option<MatchWatermark> {
    if frame.width != MATCH_ID_W
        || frame.height != MATCH_ID_H
        || frame.rgb.len() < MATCH_ID_W * MATCH_ID_H * 3
    {
        return None;
    }
    let rgb = &frame.rgb;
    // Vertical-contrast pre-gate (works on BOTH dark inventory AND bright Miramar desert sand / snow!)
    let mut contrast_px = 0usize;
    for x in 60..(MATCH_ID_W - 8) {
        let mut bg = 0.0f32;
        for &by in &[1usize, 2, 21, 22] {
            let p = (by * MATCH_ID_W + x) * 3;
            bg += (rgb[p] as f32 + rgb[p + 1] as f32 + rgb[p + 2] as f32) / 3.0;
        }
        bg /= 4.0;
        for y in 5..18 {
            let p = (y * MATCH_ID_W + x) * 3;
            let lum = (rgb[p] as f32 + rgb[p + 1] as f32 + rgb[p + 2] as f32) / 3.0;
            if lum > bg + 18.0 {
                contrast_px += 1;
            }
        }
    }
    if contrast_px < 25 {
        return None;
    }
    let raw = ocr.recognize_match_id_strip(rgb, MATCH_ID_W, MATCH_ID_H);
    parse_match_watermark_text(&raw)
}

/// Pure text parser for PUBG's bottom-right watermark `<Nick> - <Version> - <six-character alphanumeric MatchID>`.
/// Anchors on the version token (tolerating OCR dot->hyphen swaps like `2610.1-1.71` and partial reads like `2610 c5f84c`)
/// while strictly rejecting lobby watermarks (`<Nick> - <Version>` without six-character alphanumeric suffix).
pub fn parse_match_watermark_text(raw: &str) -> Option<MatchWatermark> {
    let cleaned = raw
        .replace(['\n', '\r'], " ")
        .replace(['—', '–'], "-")
        .replace(['•', '·'], " - ");
    let flat = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let compact_dots = flat.replace(". ", ".").replace(" .", ".");
    if compact_dots.is_empty() {
        return None;
    }

    // Strategy 1: try every 3-or-4-part version span (e.g. "2610.1.1.71" or OCR "2610.1-1.71")
    // so dotted nicknames (e.g. "1.2.3 - 2612.1.1.47 - a1b2c3") don't abort before the real version.
    let mut scan_from = 0usize;
    while let Some((ver_start, ver_end, version)) = find_version_span_from(&compact_dots, scan_from) {
        let before = compact_dots[..ver_start].trim().trim_end_matches('-').trim();
        let after = compact_dots[ver_end..].trim().trim_start_matches('-').trim();
        let suffix: String = after.split_whitespace().collect();
        if let Some(id) = normalize_match_id(&suffix) {
            return Some(MatchWatermark {
                player_nick: clean_watermark_nick(before),
                game_version: version,
                match_id: id,
            });
        }
        scan_from = ver_end.max(ver_start + 1);
    }

    // Strategy 2: fallback when OCR dropped part of the middle version (e.g. "Nick -2610 c5f84c" or "Nick 71 c5f84c"),
    // requiring at least 3 parts: <nick> + <numeric version fragment> + <six-character alphanumeric match id at the very end>.
    let parts: Vec<&str> = compact_dots
        .split_whitespace()
        .map(|t| t.trim_matches('-'))
        .filter(|t| !t.is_empty())
        .collect();
    if parts.len() >= 3 {
        let last = *parts.last().unwrap();
        if let Some(id) = normalize_match_id(last) {
            let prev = parts[parts.len() - 2];
            let prev_digits = prev.bytes().filter(|b| b.is_ascii_digit()).count();
            let prev_is_ver_frag = (prev_digits >= 2
                && prev
                    .bytes()
                    .all(|b| is_ver_char(b) || matches!(b, b'.' | b',' | b'-')))
                || (prev_digits >= 4 && prev.contains('.'));
            if prev_is_ver_frag {
                let nick_raw = parts[0];
                return Some(MatchWatermark {
                    player_nick: clean_watermark_nick(nick_raw),
                    game_version: prev.to_string(),
                    match_id: id,
                });
            }
        }
    }

    None
}

fn clean_watermark_nick(raw: &str) -> Option<String> {
    let mut trimmed = raw
        .trim_matches(|c: char| matches!(c, '.' | ',' | ':' | ';' | '|' | '\'' | '`' | '-'))
        .trim();
    // Strip glued PUBG version prefix accidentally attached to the player nick when OCR drops
    // the dash separator on bright ground (e.g. "EjnxitDjcfjn.26121" -> "EjnxitDjcfjn").
    if let Some((head, tail)) = trimmed.rsplit_once(['.', '-']) {
        if head.len() >= 3
            && (4..=5).contains(&tail.len())
            && tail.bytes().all(|b| b.is_ascii_digit())
            && (tail.starts_with("25") || tail.starts_with("26") || tail.starts_with("27") || tail.starts_with("28"))
        {
            trimmed = head
                .trim_matches(|c: char| matches!(c, '.' | ',' | ':' | ';' | '|' | '\'' | '`' | '-'))
                .trim();
        }
    }
    let nick = trimmed.to_string();
    if nick.len() < 2
        || nick
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b',' | b'-'))
    {
        None
    } else {
        Some(nick)
    }
}

fn find_version_span_from(s: &str, start_from: usize) -> Option<(usize, usize, String)> {
    let bytes = s.as_bytes();
    let mut i = start_from.min(bytes.len());
    while i < bytes.len() {
        let dot_glued_version = i > 0
            && bytes[i - 1] == b'.'
            && i + 5 < bytes.len()
            && bytes[i] == b'2'
            && (b'4'..=b'9').contains(&bytes[i + 1])
            && is_ver_char(bytes[i + 2])
            && is_ver_char(bytes[i + 3])
            && matches!(bytes[i + 4], b'.' | b',' | b'-');
        let at_boundary = i == 0 || matches!(bytes[i - 1], b' ' | b'-' | b':') || dot_glued_version;
        if at_boundary && is_ver_char(bytes[i]) {
            let start = i;
            let mut parts_seen = 1usize;
            while i < bytes.len() {
                if is_ver_char(bytes[i]) {
                    i += 1;
                } else if matches!(bytes[i], b'.' | b',') && parts_seen < 4 {
                    parts_seen += 1;
                    i += 1;
                } else if bytes[i] == b'-'
                    && parts_seen < 4
                    && i + 1 < bytes.len()
                    && is_ver_char(bytes[i + 1])
                    && s[start..i].contains('.')
                {
                    // Allow OCR dot->hyphen swap ONLY inside an already dotted version (e.g. "2610.1-1.71")
                    parts_seen += 1;
                    i += 1;
                } else {
                    break;
                }
            }
            let raw_slice = s[start..i].trim_matches('-');
            let trim_end = start + raw_slice.len();
            if !raw_slice.contains('.') && !raw_slice.contains(',') {
                continue;
            }
            let norm: String = raw_slice
                .chars()
                .map(|c| match c {
                    ',' | '-' => '.',
                    'O' | 'o' => '0',
                    'I' | 'l' | '|' => '1',
                    other => other,
                })
                .collect();
            let parts: Vec<&str> = norm.split('.').collect();
            if (3..=4).contains(&parts.len())
                && parts
                    .iter()
                    .all(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()))
            {
                return Some((start, trim_end, norm));
            }
        } else {
            i += 1;
        }
    }
    None
}

fn is_ver_char(b: u8) -> bool {
    b.is_ascii_digit() || matches!(b, b'O' | b'o' | b'I' | b'l')
}

fn normalize_match_id(tok: &str) -> Option<String> {
    let trimmed = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    if !trimmed.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.len() == 6 {
        return Some(lower);
    }
    // WinRT OCR frequently splits narrow 'm' into "rn" inside 6-char match IDs (e.g. "rnz7vkp" -> "mz7vkp")
    if lower.len() == 7 && lower.match_indices("rn").count() == 1 {
        let collapsed = lower.replacen("rn", "m", 1);
        if collapsed.len() == 6 {
            return Some(collapsed);
        }
    }
    None
}

const LOBBY_SYMBOLS: [[(i32,i32,i32,i32); 10]; 4] = [
    [(-1,-5,5,-3), (-1,-1,3,-5), (1,3,-3,5), (-1,3,1,-1), (1,5,5,1), (-1,1,5,3), (-1,5,3,5), (1,-3,5,-1), (1,1,-3,-5), (-1,-3,3,-3)],
    [(1,-1,3,-1), (3,1,5,3), (-3,3,-5,1), (3,-3,-1,-5), (-1,3,-5,3), (5,-1,-5,-3), (-1,1,1,-5), (-3,1,-5,-1), (-3,-3,3,5), (-1,-3,3,3)],
    [(-2,-2,-8,0), (-2,6,0,0), (-6,-4,4,0), (-4,-4,2,2), (-2,-6,2,-2), (-6,0,-2,4), (0,-8,2,0), (-6,2,2,6), (0,8,4,2), (-6,-2,4,6)],
    [(-3,-1,-3,5), (-3,1,-1,5), (1,1,1,5), (-1,-1,3,5), (-5,-1,5,-3), (-3,3,5,3), (5,1,3,3), (-5,3,1,3), (3,-3,5,-1), (-5,-3,-1,3)]
];

/// Match fixed lobby symbols in the already captured top-right HUD. Ignore amounts and notification badges.
pub fn lobby_toolbar_visible(frame: &RoiFrame) -> bool {
    if frame.width != ROI_W || frame.height != ALIVE_TOP_H + ROI_H
        || frame.rgb.len() < frame.width * frame.height * 3
    {
        return false;
    }
    let w = frame.width as i32;
    let light = |x: i32, y: i32| {
        let i = ((y*w+x)*3) as usize;
        (frame.rgb[i] as i32 + 2*frame.rgb[i+1] as i32 + frame.rgb[i+2] as i32)/4
    };
    for scale in [1.0_f32, 0.9, 0.75, 0.8, 1.125, 1.25, 1.5, 0.675, 0.6, 1.2, 1.35, 0.72, 0.45] {
        let px = |n: i32| (n as f32 * scale).round() as i32;
        let symbols = LOBBY_SYMBOLS.map(|pairs| pairs.map(|(a,b,c,d)| (px(a),px(b),px(c),px(d))));
        let matches = |n: usize,x:i32,y:i32, tolerance: u8| {
            let mut misses = 0;
            for &(a,b,c,d) in &symbols[n] {
                if light(x+a,y+b) < light(x+c,y+d)+22 {
                    misses += 1;
                    if misses > tolerance { return false; }
                }
            }
            true
        };
        // The lobby toolbar can sit lower than the in-game ALIVE strip. On
        // letterboxed captures the gear can be around y=73, the currency row y=125.
        // Only the colour-verified path below may use the extended range.
        for top in px(10)..=ALIVE_TOP_H as i32 + px(51) {
            let y = top + px(51);
            for gear in (px(244) + 10).max(w - px(180))..w - px(13) {
                if !matches(2, gear, top, 2) { continue; }
                // Allow extra resampling loss only with the orange PLUS panel
                // and the turquoise profile badge in their expected positions.
                let color = |x: i32, y: i32| {
                    let i = ((y*w+x)*3) as usize;
                    (frame.rgb[i] as i32, frame.rgb[i+1] as i32, frame.rgb[i+2] as i32)
                };
                let badge = [-7, 7].into_iter().any(|dx| (-3..=3).any(|dy| {
                    let (r,g,b) = color(gear + px(dx), y + dy);
                    g > 105 && g > r + 40 && b > r + 35
                }));
                let plus = badge && [-6, -4, 0, 4, 6].into_iter().filter(|&dy| {
                    (34..=72).step_by(2).filter(|&dx| {
                        let (r,g,b) = color(gear - px(dx), y + px(dy));
                        r > 160 && (65..=155).contains(&g) && r > g + 75 && (12..=65).contains(&(g-b))
                    }).count() >= 12
                }).count() >= 2;
                if !plus {
                    // Preserve the strict original path for a different account badge.
                    if [0.75, 1.0, 1.25, 1.5].contains(&scale)
                        && top <= ALIVE_TOP_H as i32 - px(8)
                        && matches(2, gear, top, 1)
                        && matches(3, gear - px(47), top, 1)
                        && matches(0, gear - px(233), y, 1)
                        && (-12..=12).any(|dx| matches(1, gear - px(233) + px(76) + dx, y, 1))
                    {
                        return true;
                    }
                    continue;
                }
                let nearby = |n, cx, cy, radius: i32| (-2..=2).any(|dy| {
                    (-radius..=radius).any(|dx| matches(n, cx + dx, cy + dy, 2))
                });
                if nearby(3, gear - px(47), top, 2)
                    && nearby(1, gear - px(157), y, 6)
                    && nearby(0, gear - px(233), y, 10)
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Reads the official PUBG top-right `XX ALIVE` / `XX В ЖИВЫХ` counter from the 600x44 top strip (origin 1320,16 at 1080p).
/// Strict gate requires the localized ALIVE / В ЖИВЫХ keyword next to a 1..=100 count so menus never produce false numbers.
pub fn parse_alive_counter(alive_bar: &RoiFrame, ocr: &WinOcr) -> Option<u8> {
    if alive_bar.width != ROI_W
        || alive_bar.height != ALIVE_TOP_H
        || alive_bar.rgb.len() < ROI_W * ALIVE_TOP_H * 3
    {
        return None;
    }
    let rgb = &alive_bar.rgb;
    // Fast pre-gate inside x=420..592, y=2..40 (covers 3-digit "100 В ЖИВЫХ" while staying right of "XX УБИТО").
    // Requiring both crisp white text pixels and dark number-box pixels avoids rejecting bright sky/clouds
    // while still skipping pure-black or solid-white transition screens!
    let mut white_px = 0usize;
    let mut dark_px = 0usize;
    for y in 2..40 {
        let row = y * ROI_W;
        for x in 420..592 {
            let p = (row + x) * 3;
            let (r, g, b) = (rgb[p], rgb[p + 1], rgb[p + 2]);
            if r.min(g).min(b) > 175 {
                white_px += 1;
            }
            if r.max(g).max(b) < 115 {
                dark_px += 1;
            }
        }
    }
    if !(50..=6100).contains(&white_px) || dark_px < 30 {
        return None;
    }

    let raw_en = ocr.recognize_alive_box(rgb, ROI_W, 422, 596, 0, 43);
    if let Some(v) = parse_alive_text(&raw_en) {
        return Some(v);
    }
    if let Some((raw_ru, raw_en_bg)) = ocr.recognize_alive_box_bgsub(rgb, ROI_W, 422, 596, 0, 43) {
        if let Some(v) = parse_alive_text(&raw_en_bg) {
            return Some(v);
        }
        if let Some(v) = parse_alive_ru_with_en_digits(&raw_ru, &raw_en_bg) {
            return Some(v);
        }
    }
    if let Some((raw_ru, raw_en_th)) =
        ocr.recognize_alive_box_ru_thresh(rgb, ROI_W, 422, 596, 0, 43)
    {
        if let Some(v) = parse_alive_text(&raw_en_th) {
            return Some(v);
        }
        if let Some(v) = parse_alive_ru_with_en_digits(&raw_ru, &raw_en_th) {
            return Some(v);
        }
    }
    None
}

// Called only for a validated ALIVE strip. Avoid running extra OCR on an empty inventory slot.
pub fn parse_killed_counter(bar: &RoiFrame, ocr: &WinOcr) -> Option<u8> {
    if bar.width != ROI_W || bar.height != ALIVE_TOP_H || bar.rgb.len() < ROI_W * ALIVE_TOP_H * 3 {
        return None;
    }
    let rgb = &bar.rgb;
    let bright = rgb.chunks_exact(ROI_W * 3).flat_map(|row| row[260*3..410*3].chunks_exact(3))
        .filter(|px| px.iter().all(|&v| v > 175)).take(60).count();
    if bright < 60 {
        return None;
    }
    let raw = ocr.recognize_alive_box(rgb, ROI_W, 225, 422, 0, 43);
    parse_killed_text(&raw).or_else(|| {
        let (ru, en) = ocr.recognize_alive_box_bgsub(rgb, ROI_W, 225, 422, 0, 43)?;
        parse_killed_text(&en).or_else(|| parse_killed_ru_with_en_digits(&ru, &en))
    })
}

fn parse_killed_ru_with_en_digits(raw_ru: &str, raw_en: &str) -> Option<u8> {
    let ru_upper = raw_ru.trim().to_uppercase();
    if let Some(prefix) = ru_upper.strip_suffix("УБИТО").map(str::trim) {
        if prefix.is_empty() {
            return None;
        }
        if prefix.bytes().all(|b| b.is_ascii_digit()) {
            if let Some(v) = parse_killed_text(raw_ru) {
                return Some(v);
            }
        }
        if prefix.chars().any(|ch| map_alive_digit_char(ch).is_some()) {
            if let Some(v) = extract_leading_ascii_killed(raw_en) {
                return Some(v);
            }
        }
    }
    parse_killed_text(raw_ru)
}

fn extract_leading_ascii_killed(raw_en: &str) -> Option<u8> {
    let mut digits = String::with_capacity(2);
    let mut tokens = raw_en.split_whitespace();
    while let Some(tok) = tokens.next() {
        let clean = tok.trim_matches(|c: char| matches!(c, '.' | ',' | ':' | ';' | '-' | '_'));
        if clean.is_empty() {
            continue;
        }
        let mut tok_digits = String::with_capacity(2);
        let mut all_ok = true;
        for ch in clean.chars() {
            match ch {
                '0'..='9' => tok_digits.push(ch),
                'O' | 'o' => tok_digits.push('0'),
                'I' | 'l' | '|' => tok_digits.push('1'),
                'S' => tok_digits.push('5'),
                'G' => tok_digits.push('6'),
                _ => {
                    all_ok = false;
                    break;
                }
            }
        }
        if all_ok && !tok_digits.is_empty() && digits.len() + tok_digits.len() <= 2 {
            digits.push_str(&tok_digits);
        } else {
            if all_ok
                || clean.bytes().all(|b| b.is_ascii_digit())
                || tokens.any(|part| {
                    let p = part
                        .trim_matches(|c: char| matches!(c, '.' | ',' | ':' | ';' | '-' | '_'));
                    !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())
                })
            {
                return None;
            }
            break;
        }
    }
    if digits.is_empty() || digits.len() > 2 {
        return None;
    }
    digits.parse().ok()
}

fn parse_killed_text(raw: &str) -> Option<u8> {
    let text = raw.trim().to_uppercase();
    let raw_digits = text
        .strip_suffix("KILLED")
        .or_else(|| text.strip_suffix("УБИТО"))?
        .trim();
    if raw_digits.is_empty() || raw_digits.chars().count() > 2 {
        return None;
    }
    let mut digits = String::with_capacity(2);
    for ch in raw_digits.chars() {
        digits.push(map_alive_digit_char(ch)?);
    }
    digits.parse().ok()
}

fn find_ru_alive_keyword(upper: &str) -> Option<(usize, bool)> {
    // Returns (byte_index_of_keyword, keyword_includes_v_prefix)
    if let Some(idx) = ["В ЖИВ", "B ЖИВ", "В ЖМВ", "B ЖМВ", "В ХИВЫ", "B ХИВЫ"]
        .iter()
        .filter_map(|kw| upper.find(kw))
        .min()
    {
        return Some((idx, true));
    }
    ["ЖИВЫХ", "ЖИВЫ", "ЖИВ", "ЖМВ", "ХИВЫ"]
        .iter()
        .filter_map(|kw| upper.find(kw))
        .min()
        .map(|idx| (idx, false))
}

fn map_alive_digit_char(ch: char) -> Option<char> {
    match ch {
        '0'..='9' => Some(ch),
        'I' | 'L' | '|' => Some('1'),
        'O' | 'О' => Some('0'),
        'З' => Some('3'),
        'Ч' => Some('4'),
        'S' => Some('5'),
        'Б' | 'G' => Some('6'),
        'B' | 'В' => Some('8'),
        _ => None,
    }
}

/// When Russian WinRT OCR confirms the `"В ЖИВЫХ"` keyword on a bitmap, prefer pure-ASCII digits
/// from `en-US` OCR on that exact same bitmap (avoids Cyrillic `6 -> Б`, `3 -> З`, `4 -> Ч` drops),
/// falling back to Cyrillic-normalized Russian OCR digits.
pub fn parse_alive_ru_with_en_digits(raw_ru: &str, raw_en: &str) -> Option<u8> {
    let upper_ru = raw_ru.to_uppercase();
    let (keyword, has_v_prefix) = find_ru_alive_keyword(&upper_ru)?;
    let prefix = upper_ru[..keyword].trim();
    let mut tokens = prefix.split_whitespace();
    let first = tokens
        .next()
        .map(|t| t.trim_matches(|c: char| matches!(c, '.' | ',' | ':' | ';' | '-' | '_')));
    // A readable leading count followed by a non-"В" label word is the adjacent kill counter (e.g. "4 УБИТО В ЖИВЫХ").
    if first.is_some_and(|token| {
        !token.is_empty() && token.chars().all(|ch| map_alive_digit_char(ch).is_some())
    }) && tokens.next().is_some_and(|token| {
        let clean = token.trim_matches(|c: char| matches!(c, '.' | ',' | ':' | ';' | '-' | '_'));
        !clean.is_empty()
            && clean != "В"
            && clean != "B"
            && !clean.chars().all(|ch| map_alive_digit_char(ch).is_some())
    }) {
        return parse_alive_text(raw_ru);
    }

    // If Russian OCR already parsed pure ASCII digits right before "В ЖИВЫХ" (e.g. "59 В ЖИВЫХ"),
    // prefer that directly so an adjacent EN kill counter ("4 YBITO B XVIBblX") cannot override it.
    let mut prefix_tokens = prefix
        .split_whitespace()
        .map(|t| t.trim_matches(|ch: char| matches!(ch, '.' | ',' | ':' | ';' | '-' | '_')))
        .filter(|c| !c.is_empty());
    let mut last_tok = prefix_tokens.next_back();
    let mut had_v = has_v_prefix;
    if !had_v && matches!(last_tok, Some("В" | "B")) {
        had_v = true;
        last_tok = prefix_tokens.next_back();
    }
    let prev_tok = prefix_tokens.next_back();
    let ru_has_pure_ascii_digits = last_tok.is_some_and(|clean| {
        let digit_part = if !had_v {
            clean
                .strip_suffix('В')
                .or_else(|| clean.strip_suffix('B'))
                .unwrap_or(clean)
        } else {
            clean
        };
        if digit_part.is_empty() || !digit_part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        if (digit_part.len() == 1 || digit_part == "00")
            && prev_tok.is_some_and(|prev| {
                prev.chars().count() == 1 && !prev.bytes().all(|b| b.is_ascii_digit())
            })
        {
            return false;
        }
        true
    });
    if ru_has_pure_ascii_digits {
        if let Some(v) = parse_alive_text(raw_ru) {
            return Some(v);
        }
    }

    // Prefer leading pure-ASCII digits from `en-US` OCR on the identical x=422..596 crop (e.g. "64 B XVIBblX")
    if let Some(v) = extract_leading_ascii_alive(raw_en) {
        return Some(v);
    }
    parse_alive_text(raw_ru)
}

fn extract_leading_ascii_alive(raw_en: &str) -> Option<u8> {
    let mut digits = String::new();
    let mut tokens = raw_en
        .split_whitespace()
        .map(|t| t.trim_matches(|c: char| matches!(c, '.' | ',' | ':' | ';' | '-' | '_')))
        .filter(|c| !c.is_empty())
        .peekable();
    while let Some(clean) = tokens.next() {
        // When EN OCR reads Cyrillic preposition 'В' as '8' immediately before the garbled
        // "ЖИВЫХ" word (e.g. "6 8 XVIBblX" for "б В ЖИВЫХ"), treat "8" as the separator.
        if !digits.is_empty() && clean == "8" {
            if let Some(&next_tok) = tokens.peek() {
                let nu = next_tok.to_ascii_uppercase();
                let next_is_digit_or_sep = next_tok.bytes().all(|b| b.is_ascii_digit())
                    || nu == "B"
                    || matches!(nu.as_str(), "ALIVE" | "ALIV" | "LIVE" | "AUVE");
                if !next_is_digit_or_sep {
                    let rest: Vec<&str> = tokens.collect();
                    if rest.iter().any(|p| p.bytes().all(|b| b.is_ascii_digit()))
                        || rest.iter().skip(1).any(|p| p.eq_ignore_ascii_case("B"))
                    {
                        return None;
                    }
                    break;
                }
            }
        }
        // Only accept strictly ASCII digits / unambiguous ASCII digit lookalikes (never 'B', which is Cyrillic 'В'!)
        let mut tok_digits = String::new();
        let mut all_ok = true;
        for ch in clean.chars() {
            match ch {
                '0'..='9' => tok_digits.push(ch),
                'O' | 'o' => tok_digits.push('0'),
                'I' | 'l' | '|' => tok_digits.push('1'),
                'S' => tok_digits.push('5'),
                'G' => tok_digits.push('6'),
                _ => {
                    all_ok = false;
                    break;
                }
            }
        }
        if all_ok && !tok_digits.is_empty() && digits.len() + tok_digits.len() <= 3 {
            digits.push_str(&tok_digits);
        } else {
            let rest: Vec<&str> = tokens.collect();
            let clean_has_non_label_digits = clean.bytes().all(|b| b.is_ascii_digit())
                || (!digits.is_empty()
                    && clean.bytes().any(|b| b.is_ascii_digit())
                    && !rest.is_empty())
                || (digits.is_empty() && clean.bytes().any(|b| b.is_ascii_digit()));
            if all_ok
                || clean_has_non_label_digits
                || rest.iter().any(|part| part.bytes().all(|b| b.is_ascii_digit()))
            {
                return None;
            }
            // Reject adjacent kill-counter phrasing like "4 YBITO B XVIBblX" where a non-"B"
            // word sits between the leading digits and additional "B XVIBblX" tokens.
            let first_upper = clean.to_ascii_uppercase();
            if !digits.is_empty()
                && !rest.is_empty()
                && first_upper != "B"
                && !matches!(first_upper.as_str(), "ALIVE" | "ALIV" | "LIVE" | "AUVE")
                && rest.iter().any(|part| {
                    let u = part.to_ascii_uppercase();
                    u == "B" || u.contains("XV") || u.contains("IB") || u.contains("IV")
                })
            {
                return None;
            }
            break;
        }
    }
    let val: u16 = digits.parse().ok()?;
    if (1..=100).contains(&val) {
        Some(val as u8)
    } else {
        None
    }
}

pub fn parse_alive_text(raw: &str) -> Option<u8> {
    let upper = raw.to_uppercase();
    // Normalize common OCR letter swaps for English "ALIVE"
    let norm_en = upper.replace(['1', '|'], "I").replace('0', "O");

    let en_idx = ["ALIVE", "ALIV", "LIVE", "AUVE"]
        .iter()
        .filter_map(|kw| norm_en.find(kw))
        .min();
    let ru_hit = find_ru_alive_keyword(&upper);

    let (prefix, strip_standalone_v) = if let Some(idx) = en_idx {
        // Safe slice: norm_en only substituted 1-byte ASCII chars with 1-byte ASCII chars
        (&upper[..idx.min(upper.len())], false)
    } else if let Some((idx, has_v_prefix)) = ru_hit {
        (&upper[..idx], !has_v_prefix)
    } else {
        return None;
    };

    // Extract ONLY the numeric token(s) immediately preceding the keyword (never concatenate an earlier
    // "4 УБИТО" / "2 KILLED" count with the alive count!).
    let mut tokens: Vec<&str> = prefix
        .split_whitespace()
        .map(|t| t.trim_matches(|c: char| matches!(c, '.' | ',' | ':' | ';' | '-' | '_')))
        .filter(|t| !t.is_empty())
        .collect();

    // If keyword matched "ЖИВЫХ"/"ЖМВ"/"ХИВЫ" without "В ", strip a trailing standalone
    // or glued preposition "В"/"B" (e.g. "В ЖМВ", "5В ЖМВ", "59B ХИВЫ") so it never
    // fabricates or appends an extra '8' digit.
    if strip_standalone_v {
        if matches!(tokens.last().copied(), Some("В" | "B")) {
            tokens.pop();
        } else if let Some(last) = tokens.last_mut() {
            if let Some(stripped) = last.strip_suffix('В').or_else(|| last.strip_suffix('B')) {
                if !stripped.is_empty() && stripped.chars().all(|c| map_alive_digit_char(c).is_some())
                {
                    *last = stripped;
                }
            }
        }
    }

    let mut rev_chunks: Vec<String> = Vec::new();
    let mut total_len = 0usize;
    for tok in tokens.into_iter().rev() {
        let mut mapped = String::new();
        let mut all_digit_like = true;
        for ch in tok.chars() {
            if let Some(d) = map_alive_digit_char(ch) {
                mapped.push(d);
            } else {
                all_digit_like = false;
                break;
            }
        }
        if all_digit_like && !mapped.is_empty() && total_len + mapped.len() <= 3 {
            total_len += mapped.len();
            let stop_after = mapped.len() >= 2 && mapped != "00";
            rev_chunks.push(mapped);
            // A full 2-3 digit token (like "59" or "100") is complete; stop before any adjacent "4 УБИТО"
            if stop_after {
                break;
            }
        } else {
            break;
        }
    }
    rev_chunks.reverse();
    let digits: String = rev_chunks.concat();
    let val: u16 = digits.parse().ok()?;
    if (1..=100).contains(&val) {
        Some(val as u8)
    } else {
        None
    }
}

/// Fast 3-point vertical border-contrast pre-filter (~15ns) supporting 14/15/16px tall team badges,
/// including BOTH bright badges over dark borders AND dark badges (e.g. dark maroon #10 / navy #1) over light backgrounds!
#[inline]
fn fast_badge_border_hint(rgb: &[u8], w: usize, bx: usize, by: usize) -> bool {
    let top3_pos = (px_lum(rgb, w, bx + 2, by + 1) - px_lum(rgb, w, bx + 2, by - 1))
        + (px_lum(rgb, w, bx + 7, by + 1) - px_lum(rgb, w, bx + 7, by - 1))
        + (px_lum(rgb, w, bx + 13, by + 1) - px_lum(rgb, w, bx + 13, by - 1));
    let top3_rgb = px_rgb_diff(rgb, w, bx + 2, by + 1, bx + 2, by - 1)
        + px_rgb_diff(rgb, w, bx + 7, by + 1, bx + 7, by - 1)
        + px_rgb_diff(rgb, w, bx + 13, by + 1, bx + 13, by - 1);
    if top3_pos < 9.0 && top3_rgb < 60.0 {
        return false;
    }
    for bh in [14usize, 15, 16] {
        let bot_pos = (px_lum(rgb, w, bx + 2, by + bh - 2) - px_lum(rgb, w, bx + 2, by + bh))
            + (px_lum(rgb, w, bx + 7, by + bh - 2) - px_lum(rgb, w, bx + 7, by + bh))
            + (px_lum(rgb, w, bx + 13, by + bh - 2) - px_lum(rgb, w, bx + 13, by + bh));
        if bot_pos >= 9.0 {
            return true;
        }
        let bot_rgb = px_rgb_diff(rgb, w, bx + 2, by + bh - 2, bx + 2, by + bh)
            + px_rgb_diff(rgb, w, bx + 7, by + bh - 2, bx + 7, by + bh)
            + px_rgb_diff(rgb, w, bx + 13, by + bh - 2, bx + 13, by + bh);
        if bot_rgb >= 60.0 {
            return true;
        }
    }
    false
}

/// Auto-locates all active right-hand framed team badges (`16..=20 px` wide x `14..=16 px` tall) in the
/// normalized 600x220 killfeed ROI. Returns `(bx, bw, bh, by, score)` sorted top-to-bottom.
fn find_right_badges(
    rgb: &[u8],
    w: usize,
    h: usize,
    locked_x: Option<usize>,
) -> Vec<(usize, usize, usize, usize, f32)> {
    let max_x = w.saturating_sub(18);
    let max_y = h.saturating_sub(18);
    let mut raw: Vec<(usize, usize, usize, usize, f32)> = Vec::new();
    const SIZES: [(usize, usize); 12] = [
        (16, 14),
        (16, 15),
        (16, 16),
        (18, 14),
        (18, 15),
        (18, 16),
        (20, 14),
        (20, 15),
        (20, 16),
        (22, 14),
        (22, 15),
        (22, 16),
    ];

    let eval_at = |bx: usize, by: usize| -> Option<(usize, usize, usize, usize, f32)> {
        let mut best: Option<(usize, usize, f32)> = None;
        for &(bw, bh) in &SIZES {
            if let Some(sc) = badge_frame_score_sized(rgb, w, bx, by, bw, bh) {
                if best.map(|b| sc > b.2).unwrap_or(true) {
                    best = Some((bw, bh, sc));
                }
            }
        }
        best.map(|(bw, bh, sc)| (bx, bw, bh, by, sc))
    };

    if let Some(re) = locked_x {
        // Badges are right-aligned on `re = rb_x + rb_w` across 16..=22px widths (+-3px jitter).
        let x0 = re.saturating_sub(25).max(515);
        let x1 = re.saturating_sub(13).min(max_x);
        for by in 2..=max_y {
            let mut best_row: Option<(usize, usize, usize, usize, f32)> = None;
            for bx in x0..=x1 {
                if !fast_badge_border_hint(rgb, w, bx, by) {
                    continue;
                }
                for &(bw, bh) in &SIZES {
                    if (bx + bw).abs_diff(re) > 3 {
                        continue;
                    }
                    if let Some(sc) = badge_frame_score_sized(rgb, w, bx, by, bw, bh) {
                        if best_row.map(|b| sc > b.4).unwrap_or(true) {
                            best_row = Some((bx, bw, bh, by, sc));
                        }
                    }
                }
            }
            if let Some(hit) = best_row {
                raw.push(hit);
            }
        }
    }

    // Full right-edge auto-discovery ONLY when not locked (avoid scanning full grid on every empty frame while locked;
    // miss_at_lock >= 4 unlocks locked_right_x within ~1s if HUD margin genuinely shifted).
    if locked_x.is_none() && raw.is_empty() && max_x >= 515 && max_y >= 2 {
        let grid_w = max_x - 515 + 1;
        let grid_h = max_y - 2 + 1;
        let mut visited = vec![false; grid_w * grid_h];
        let mut coarse_hits: Vec<(usize, usize)> = Vec::new();
        let mut by = 2usize;
        while by <= max_y {
            let mut bx = 515usize;
            while bx <= max_x {
                if fast_badge_border_hint(rgb, w, bx, by) {
                    coarse_hits.push((bx, by));
                }
                bx += 2;
            }
            by += 1;
        }
        for (cx, cy) in coarse_hits {
            let mut best: Option<(usize, usize, usize, usize, f32)> = None;
            let ry0 = cy.saturating_sub(2).max(2);
            let ry1 = (cy + 2).min(max_y);
            let rx0 = cx.saturating_sub(2).max(515);
            let rx1 = (cx + 2).min(max_x);
            for y in ry0..=ry1 {
                let row_off = (y - 2) * grid_w;
                for x in rx0..=rx1 {
                    let vidx = row_off + (x - 515);
                    if visited[vidx] {
                        continue;
                    }
                    visited[vidx] = true;
                    if !fast_badge_border_hint(rgb, w, x, y) {
                        continue;
                    }
                    if let Some(cand) = eval_at(x, y) {
                        if best.map(|b| cand.4 > b.4).unwrap_or(true) {
                            best = Some(cand);
                        }
                    }
                }
            }
            if let Some(hit) = best {
                raw.push(hit);
            }
        }
    }

    // Vertical non-maximum suppression: PUBG killfeed rows are ~28-34px apart
    raw.sort_by(|a, b| b.4.total_cmp(&a.4));
    let mut picked: Vec<(usize, usize, usize, usize, f32)> = Vec::new();
    for cand in raw {
        if picked.iter().all(|p| p.3.abs_diff(cand.3) >= 22) {
            picked.push(cand);
            if picked.len() >= MAX_KILLFEED_ROWS {
                break;
            }
        }
    }
    // Sort top-to-bottom (slot 0 = newest at top)
    picked.sort_by_key(|p| p.3);
    picked
}

/// Evaluates how strongly a `bw x bh` region at (bx, by) matches PUBG's framed solid team badge.
/// Supports both bright badges inside dark 1px borders and dark badges (maroon/navy) over bright backgrounds.
fn badge_frame_score_sized(
    rgb: &[u8],
    w: usize,
    bx: usize,
    by: usize,
    bw: usize,
    bh: usize,
) -> Option<f32> {
    if bx < 2 || by < 2 || bx + bw + 1 >= w || ((by + bh) * w + bx + bw) * 3 + 2 >= rgb.len() {
        return None;
    }

    let mut top_b = 0.0f32;
    let mut bot_b = 0.0f32;
    let mut left_b = 0.0f32;
    let mut right_b = 0.0f32;
    let mut top_in = 0.0f32;
    let mut bot_in = 0.0f32;
    let mut left_in = 0.0f32;
    let mut right_in = 0.0f32;
    let mut rgb_t = 0.0f32;
    let mut rgb_b = 0.0f32;
    let mut rgb_l = 0.0f32;
    let mut rgb_r = 0.0f32;
    let mut border_white_px = 0usize;

    for x in bx..(bx + bw) {
        let p_t = ((by - 1) * w + x) * 3;
        let p_b = ((by + bh) * w + x) * 3;
        if rgb[p_t].min(rgb[p_t + 1]).min(rgb[p_t + 2]) > 160 {
            border_white_px += 1;
        }
        if rgb[p_b].min(rgb[p_b + 1]).min(rgb[p_b + 2]) > 160 {
            border_white_px += 1;
        }
        top_b += px_lum(rgb, w, x, by - 1);
        bot_b += px_lum(rgb, w, x, by + bh);
        top_in += px_lum(rgb, w, x, by + 1);
        bot_in += px_lum(rgb, w, x, by + bh - 2);
        rgb_t += px_rgb_diff(rgb, w, x, by + 1, x, by - 1);
        rgb_b += px_rgb_diff(rgb, w, x, by + bh - 2, x, by + bh);
    }
    for y in by..(by + bh) {
        let p_l = (y * w + (bx - 1)) * 3;
        let p_r = (y * w + (bx + bw)) * 3;
        if rgb[p_l].min(rgb[p_l + 1]).min(rgb[p_l + 2]) > 160 {
            border_white_px += 1;
        }
        if rgb[p_r].min(rgb[p_r + 1]).min(rgb[p_r + 2]) > 160 {
            border_white_px += 1;
        }
        left_b += px_lum(rgb, w, bx - 1, y);
        right_b += px_lum(rgb, w, bx + bw, y);
        left_in += px_lum(rgb, w, bx + 1, y);
        right_in += px_lum(rgb, w, bx + bw - 2, y);
        rgb_l += px_rgb_diff(rgb, w, bx + 1, y, bx - 1, y);
        rgb_r += px_rgb_diff(rgb, w, bx + bw - 2, y, bx + bw, y);
    }

    // A properly aligned outer border never slices through crisp white digits or brackets!
    if border_white_px > 5 {
        return None;
    }

    let step_l = (left_in - left_b) / bh as f32;
    let step_r = (right_in - right_b) / bh as f32;
    let step_t = (top_in - top_b) / bw as f32;
    let step_b = (bot_in - bot_b) / bw as f32;
    let avg_pos_step = (step_l + step_r + step_t + step_b) / 4.0;

    let rstep_l = rgb_l / bh as f32;
    let rstep_r = rgb_r / bh as f32;
    let rstep_t = rgb_t / bw as f32;
    let rstep_b = rgb_b / bw as f32;
    let avg_rgb_step = (rstep_l + rstep_r + rstep_t + rstep_b) / 4.0;

    // Classic bright/medium badge inside 1px black border
    let sides_pos_ok = (step_l >= 5.0 && step_r >= 5.0)
        || ((step_l + step_r) >= 12.0 && step_l >= -4.0 && step_r >= -4.0);
    let bright_badge_ok =
        step_t >= 5.0 && step_b >= 5.0 && sides_pos_ok && avg_pos_step >= 13.0;

    // Dark badge (e.g. dark maroon #10, dark navy #1) on a brighter or contrasting background:
    // requires crisp RGB color/luminance step on ALL 4 sides (rejects continuous horizontal row bars!).
    let dark_badge_ok =
        rstep_t >= 18.0 && rstep_b >= 18.0 && rstep_l >= 14.0 && rstep_r >= 14.0 && avg_rgb_step >= 22.0;

    if !bright_badge_ok && !dark_badge_ok {
        return None;
    }
    let eff_step = if bright_badge_ok {
        avg_pos_step.max(avg_rgb_step * 0.85)
    } else {
        avg_rgb_step * 0.85
    };

    // Check inner badge fill uniformity along the 4 inner border edges + presence of crisp white digits
    let mut edge_r = 0.0f32;
    let mut edge_g = 0.0f32;
    let mut edge_b = 0.0f32;
    let mut edge_cnt = 0.0f32;
    let mut white_px = 0usize;
    for y in by..(by + bh) {
        let row = y * w;
        let dy = y - by;
        for x in bx..(bx + bw) {
            let p = (row + x) * 3;
            let (r, g, b) = (rgb[p], rgb[p + 1], rgb[p + 2]);
            let mn = r.min(g).min(b);
            let lum = (77u16 * r as u16 + 150u16 * g as u16 + 29u16 * b as u16) >> 8;
            if mn > 165 || (mn > 125 && lum > 195) {
                white_px += 1;
            }
            let dx = x - bx;
            if dy == 1 || dy + 2 == bh || dx == 1 || dx + 2 == bw {
                edge_r += r as f32;
                edge_g += g as f32;
                edge_b += b as f32;
                edge_cnt += 1.0;
            }
        }
    }
    if !(10..=150).contains(&white_px) {
        return None;
    }

    let mr = edge_r / edge_cnt;
    let mg = edge_g / edge_cnt;
    let mb = edge_b / edge_cnt;
    let mut var_sum = 0.0f32;
    let mut add_var = |x: usize, y: usize| {
        let p = (y * w + x) * 3;
        let dr = rgb[p] as f32 - mr;
        let dg = rgb[p + 1] as f32 - mg;
        let db = rgb[p + 2] as f32 - mb;
        var_sum += (dr * dr + dg * dg + db * db) / 3.0;
    };
    // Iterate strictly the 4 inner border strips matching the exact pixels counted in edge_cnt
    for x in bx..(bx + bw) {
        add_var(x, by + 1);
        add_var(x, by + bh - 2);
    }
    for y in by..(by + bh) {
        let dy = y - by;
        if dy != 1 && dy + 2 != bh {
            add_var(bx + 1, y);
            add_var(bx + bw - 2, y);
        }
    }
    let edge_std = (var_sum / edge_cnt).sqrt();
    if edge_std > 42.0 {
        return None;
    }

    Some((eff_step / 60.0).min(1.8) - (edge_std / 85.0))
}

/// Uses max(R, G, B) so dark navy (#1, #26) and dark maroon (#35) badges still show crisp contrast over black 1px borders.
#[inline]
fn px_lum(rgb: &[u8], w: usize, x: usize, y: usize) -> f32 {
    let p = (y * w + x) * 3;
    rgb[p].max(rgb[p + 1]).max(rgb[p + 2]) as f32
}

/// Mean per-channel absolute RGB distance between two pixels (detects dark/saturated badges on bright backgrounds).
#[inline]
fn px_rgb_diff(rgb: &[u8], w: usize, x1: usize, y1: usize, x2: usize, y2: usize) -> f32 {
    let p1 = (y1 * w + x1) * 3;
    let p2 = (y2 * w + x2) * 3;
    ((rgb[p1] as f32 - rgb[p2] as f32).abs()
        + (rgb[p1 + 1] as f32 - rgb[p2 + 1] as f32).abs()
        + (rgb[p1 + 2] as f32 - rgb[p2 + 2] as f32).abs())
        / 3.0
}

/// Fallback horizontal extent scan for attacker nickname when a PvP weapon matched but the left team badge failed to detect.
fn find_attacker_text_left_fallback(active_map: &[f32], w: usize, atk_right_bound: usize) -> usize {
    let right = atk_right_bound.min(w);
    let min_x = right.saturating_sub(220).max(8);
    let mut seen_ink = false;
    let mut left_ink = right;
    let mut gap = 0usize;
    for x in (min_x..right).rev() {
        let col_sum: f32 = (0..16).map(|y| active_map[y * w + x]).sum();
        if col_sum > 0.55 {
            seen_ink = true;
            left_ink = x;
            gap = 0;
        } else if seen_ink {
            gap += 1;
            // Stop at a wide gap (>= 12px) so we don't bleed into unrelated HUD or distant white sky
            if gap >= 12 {
                break;
            }
        }
    }
    if seen_ink {
        left_ink.saturating_sub(3)
    } else {
        right
    }
}

/// Scans EVERY pixel x left of `atk_right_bound` to lock onto the attacker's exact +-0px team badge.
fn find_left_team_badge(
    rgb: &[u8],
    w: usize,
    h: usize,
    y0: usize,
    atk_right_bound: usize,
    preferred_bw: usize,
    preferred_bh: usize,
    icons: &IconBank,
) -> Option<(u8, usize, usize, [u8; 3])> {
    if atk_right_bound < 38 {
        return None;
    }
    let max_x = atk_right_bound.saturating_sub(24);
    let min_x = 10usize.min(max_x);
    let mut sizes: Vec<(usize, usize)> = Vec::with_capacity(7);
    sizes.push((preferred_bw, preferred_bh));
    for bw in [16usize, 18, 20, 22] {
        if bw != preferred_bw {
            sizes.push((bw, preferred_bh));
        }
    }
    for bh in [14usize, 15, 16] {
        if bh != preferred_bh {
            sizes.push((preferred_bw, bh));
        }
    }

    let y_candidates: Vec<usize> = [y0, y0.saturating_sub(1), y0 + 1]
        .into_iter()
        .filter(|&cy| cy >= 2 && cy + 17 < h)
        .collect();

    let mut best: Option<(u8, usize, usize, f32, [u8; 3])> = None;
    for &cy in &y_candidates {
        for bx in min_x..=max_x {
            if !fast_badge_border_hint(rgb, w, bx, cy) {
                continue;
            }
            for &(bw, bh) in &sizes {
                let Some(fscore) = badge_frame_score_sized(rgb, w, bx, cy, bw, bh) else {
                    continue;
                };
                let Some((num, conf, color)) = icons.read_badge_number_sized(rgb, w, bx, cy, bw, bh) else {
                    continue;
                };
                if conf < 0.56 {
                    continue;
                }
                let y_pen = if cy == y0 { 0.0 } else { 0.12 };
                let total = conf * 2.2 + fscore + badge_color_bonus(rgb, w, bx, cy, bw, bh) - y_pen;
                if best.map(|b| total > b.3).unwrap_or(true) {
                    best = Some((num, bx, bw, total, color));
                }
            }
        }
    }

    best.map(|(num, bx, bw, _, color)| (num, bx, bw, color))
}

/// Team badges have a uniform solid fill color (low variance among non-white pixels) and often saturated color.
fn badge_color_bonus(rgb: &[u8], w: usize, bx: usize, by: usize, bw: usize, bh: usize) -> f32 {
    let mut sat_sum = 0.0f32;
    let mut cnt = 0.0f32;
    for y in (by + 1)..(by + bh.saturating_sub(1)) {
        let row = y * w;
        for x in (bx + 1)..(bx + bw.saturating_sub(1)) {
            let p = (row + x) * 3;
            let (r, g, b) = (rgb[p], rgb[p + 1], rgb[p + 2]);
            if r.min(g).min(b) < 165 {
                let sat = (r.max(g).max(b) - r.min(g).min(b)) as f32 / 255.0;
                sat_sum += sat;
                cnt += 1.0;
            }
        }
    }
    if cnt > 20.0 {
        (sat_sum / cnt) * 0.25
    } else {
        0.0
    }
}

/// Detects bright cyan killfeed ink (own-team kills) by distinct x-column count so a single
/// 16-22px cyan/teal enemy badge can never falsely trigger full-row cyan detection.
fn strip_has_cyan_ink(
    rgb: &[u8],
    w: usize,
    x0: usize,
    x1: usize,
    row_y0: usize,
    min_cols: usize,
) -> bool {
    let x1 = x1.min(w);
    if x1 <= x0 {
        return false;
    }
    let mut cols = 0usize;
    for x in x0..x1 {
        let mut hit = false;
        for y in 0..16 {
            let p = ((row_y0 + y) * w + x) * 3;
            let (r, g, b) = (rgb[p], rgb[p + 1], rgb[p + 2]);
            if g > 195 && b > 205 && (b as i32 - r as i32) > 45 && (g as i32 - r as i32) > 35 {
                hit = true;
                break;
            }
        }
        if hit {
            cols += 1;
            if cols >= min_cols {
                return true;
            }
        }
    }
    false
}

/// Detects PUBG's dimmed teal/cyan ink on own-team knock rows by distinct x-column count using
/// the sky/grass/sand-immune teal opponent metric `min(G,B) - R - 0.8*|G-B|`.
fn strip_has_dim_cyan_ink(
    rgb: &[u8],
    w: usize,
    x0: usize,
    x1: usize,
    row_y0: usize,
    min_cols: usize,
) -> bool {
    let x1 = x1.min(w);
    if x1 <= x0 {
        return false;
    }
    let mut cols = 0usize;
    for x in x0..x1 {
        let mut hit = false;
        for y in 0..16 {
            let p = ((row_y0 + y) * w + x) * 3;
            let (r, g, b) = (rgb[p] as i32, rgb[p + 1] as i32, rgb[p + 2] as i32);
            let teal = g.min(b) - r - ((g - b).abs() * 4) / 5;
            if g >= 68 && b >= 70 && teal >= 16 {
                hit = true;
                break;
            }
        }
        if hit {
            cols += 1;
            if cols >= min_cols {
                return true;
            }
        }
    }
    false
}

/// Crimson opponent channel isolating PUBG's salmon-red enemy-hits-own-team ink (`R >> G ≈ B`)
/// while staying ~0 on orange/brown/terracotta (`G > B`), Miramar sand, sky, grass, and snow.
#[inline]
fn crimson_opp(r: f32, g: f32, b: f32) -> f32 {
    (r - g.max(b) - 2.0 * (g - b).max(0.0) - 0.8 * (b - g).max(0.0)).max(0.0)
}

/// Detects bright salmon-red killfeed rows (enemy kills/finishes own team) by distinct x-column count
/// so a single 16-20px red team badge can never falsely trigger full-row detection.
fn strip_has_red_ink(
    rgb: &[u8],
    w: usize,
    x0: usize,
    x1: usize,
    row_y0: usize,
    min_cols: usize,
) -> bool {
    let x1 = x1.min(w);
    if x1 <= x0 {
        return false;
    }
    let mut cols = 0usize;
    for x in x0..x1 {
        let mut hit = false;
        for y in 0..16 {
            let p = ((row_y0 + y) * w + x) * 3;
            let (r, g, b) = (rgb[p] as f32, rgb[p + 1] as f32, rgb[p + 2] as f32);
            if r >= 145.0 {
                let opp = crimson_opp(r, g, b);
                if opp >= 40.0 && opp >= 0.30 * r {
                    hit = true;
                    break;
                }
            }
        }
        if hit {
            cols += 1;
            if cols >= min_cols {
                return true;
            }
        }
    }
    false
}

/// Detects dimmed red ink on enemy-knocks-own-team rows (works on sky, desert, foliage, and snow
/// while rejecting dusty-pink clouds via the relative-chroma gate `opp >= 0.30 * r`).
fn strip_has_dim_red_ink(
    rgb: &[u8],
    w: usize,
    x0: usize,
    x1: usize,
    row_y0: usize,
    min_cols: usize,
) -> bool {
    let x1 = x1.min(w);
    if x1 <= x0 {
        return false;
    }
    let mut cols = 0usize;
    for x in x0..x1 {
        let mut hit = false;
        for y in 0..16 {
            let p = ((row_y0 + y) * w + x) * 3;
            let (r, g, b) = (rgb[p] as f32, rgb[p + 1] as f32, rgb[p + 2] as f32);
            if r >= 95.0 {
                let opp = crimson_opp(r, g, b);
                if opp >= 20.0 && opp >= 0.30 * r {
                    hit = true;
                    break;
                }
            }
        }
        if hit {
            cols += 1;
            if cols >= min_cols {
                return true;
            }
        }
    }
    false
}

/// Returns a scalar-gain boosted copy of a uniformly dimmed killfeed ROI (e.g. PUBG's Chicken Dinner
/// overlay dimming the final winning kill to ~25% brightness while leaving the left `#1/XX` banner bright).
/// Samples strictly inside `x=240..585, y=0..140` via a 256-bin histogram to compute p99 in O(N) with zero sorting.
fn try_boost_dimmed_victory_frame(frame: &RoiFrame) -> Option<RoiFrame> {
    let w = frame.width;
    let h = frame.height;
    let x0 = 240usize.min(w);
    let x1 = 585usize.min(w);
    let y1 = 140usize.min(h);
    if x1 <= x0 || y1 == 0 {
        return None;
    }
    let mut hist = [0u32; 256];
    let mut total = 0u32;
    let mut max_px = 0u8;
    for y in 0..y1 {
        let row = y * w;
        for x in x0..x1 {
            let p = (row + x) * 3;
            let mx = frame.rgb[p].max(frame.rgb[p + 1]).max(frame.rgb[p + 2]);
            hist[mx as usize] += 1;
            max_px = max_px.max(mx);
            total += 1;
        }
    }
    let target = (total as u64 * 99 / 100) as u32;
    let mut acc = 0u32;
    let mut p99 = 0u8;
    for (v, &c) in hist.iter().enumerate() {
        acc += c;
        if acc >= target {
            p99 = v as u8;
            break;
        }
    }
    // Chicken Dinner overlay dims the killfeed uniformly to ~25% (p99=31..55, max=52..80);
    // strict ceiling prevents boosting normal dark indoor/dusk gameplay frames!
    if !(24..=72).contains(&p99) || max_px > 98 {
        return None;
    }
    let gain = (210.0 / p99 as f32).clamp(2.5, 5.2);
    let rgb = frame
        .rgb
        .iter()
        .map(|&v| ((v as f32 * gain).round().min(255.0)) as u8)
        .collect();
    Some(RoiFrame {
        width: w,
        height: h,
        rgb,
    })
}

/// Returns (Option<WeaponMatch>, attacker_name_right_edge_x).
fn find_weapon_left_of(
    active_map: &[f32],
    w: usize,
    h: usize,
    mid_left: usize,
    icons: &IconBank,
) -> (Option<crate::icons::WeaponMatch>, usize) {
    if mid_left < 30 || h < 8 {
        return (None, mid_left);
    }

    // Try matching the foreground chunk ending within 3..26 px left of mid_left.
    // On a wipe finish without weapon, there is text (small gaps between letters) and low weapon template score.
    let search_right = mid_left.saturating_sub(3);
    let search_left = mid_left.saturating_sub(96);
    let weap_x1_min = mid_left.saturating_sub(26).max(search_left);

    let col_stats = |x: usize| -> (f32, f32, f32) {
        let mut s = 0.0f32;
        let mut mn = f32::MAX;
        let mut mx = 0.0f32;
        for y in 0..h {
            let v = active_map[y * w + x];
            s += v;
            mn = mn.min(v);
            mx = mx.max(v);
        }
        (s, mn, mx)
    };
    let is_uniform_sky = |col_sum: f32, col_min: f32| -> bool {
        col_min >= 0.45 && col_sum >= (h as f32 * 0.80)
    };

    // Find rightmost foreground column close to mid_left (allow 1px-thin horizontal muzzles/wire-stocks
    // while rejecting uniform bright sky columns that stay bright across the entire strip height).
    let mut scan_end = search_right;
    let mut weap_x1 = None;
    let mut candidate_starts = Vec::new();

    for _attempt in 0..2 {
        weap_x1 = None;
        if scan_end <= weap_x1_min {
            break;
        }
        for x in (weap_x1_min..scan_end).rev() {
            let (col_sum, col_min, col_max) = col_stats(x);
            if !is_uniform_sky(col_sum, col_min) && (col_sum > 0.48 || col_max >= 0.20) {
                weap_x1 = Some(x + 1);
                break;
            }
        }
        let Some(wx1) = weap_x1 else {
            break;
        };

        // Walk left allowing 1px-thin wire stocks (e.g. Mini 14 folding stock) and internal gaps,
        // recording candidate split boundaries at 2..=4px gaps so tight attacker-weapon spacing
        // and extended stocks are both evaluated against templates!
        candidate_starts.clear();
        let mut gap = 0usize;
        let mut cur_x0 = wx1;

        for x in (search_left..wx1).rev() {
            let (col_sum, col_min, col_max) = col_stats(x);
            if !is_uniform_sky(col_sum, col_min) && (col_sum > 0.45 || col_max >= 0.16) {
                cur_x0 = x;
                gap = 0;
            } else {
                gap += 1;
                if (2..=4).contains(&gap)
                    && wx1.saturating_sub(cur_x0) >= 7
                    && !candidate_starts.contains(&cur_x0)
                {
                    candidate_starts.push(cur_x0);
                }
                if gap >= 5 {
                    break;
                }
            }
        }
        if wx1.saturating_sub(cur_x0) >= 7 && !candidate_starts.contains(&cur_x0) {
            candidate_starts.push(cur_x0);
        }
        if !candidate_starts.is_empty() {
            break;
        }
        // Only a tiny <7px speck was found before a 5px gap -> skip past it and try once more
        if cur_x0 <= search_left + 7 {
            weap_x1 = None;
            break;
        }
        scan_end = cur_x0.saturating_sub(1);
    }

    let Some(wx1) = weap_x1 else {
        return (None, mid_left.saturating_sub(3));
    };
    let mut best_match: Option<(crate::icons::WeaponMatch, usize)> = None;

    for &wx0 in &candidate_starts {
        let sw = wx1 - wx0;
        if !(7..=86).contains(&sw) {
            continue;
        }
        // Tight-crop vertical bounds of the silhouette (0.22 preserves 1px-thin wire stocks/muzzles)
        let mut min_y = h;
        let mut max_y = 0usize;
        let mut min_x = sw;
        let mut max_x = 0usize;
        for y in 0..h {
            for x in 0..sw {
                let v = active_map[y * w + wx0 + x];
                if v > 0.22 {
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                }
            }
        }
        if min_y >= max_y || min_x >= max_x {
            continue;
        }
        let cw = max_x - min_x + 1;
        let ch = max_y - min_y + 1;
        let mut sub = vec![0.0f32; cw * ch];
        for y in 0..ch {
            for x in 0..cw {
                sub[y * cw + x] = active_map[(min_y + y) * w + wx0 + min_x + x];
            }
        }
        if let Some(m) = icons.match_weapon(&sub, cw, ch) {
            if best_match.as_ref().map(|b| m.score > b.0.score).unwrap_or(true) {
                best_match = Some((m, wx0));
            }
        }
    }

    if let Some((m, wx0)) = best_match {
        // Confirm weapon score is strong enough (prevents matching short word endings on wipe rows!)
        if m.score >= 0.60 {
            return (Some(m), wx0.saturating_sub(2));
        }
    }

    // No weapon matched -> wipe/bleedout finish without weapon icon
    (None, mid_left.saturating_sub(3))
}

fn compute_row_signature(
    victim_team: u8,
    status: &crate::icons::StatusMatch,
    kill_map: &[f32],
    knock_map: &[f32],
    w: usize,
    rb_x: usize,
) -> (u64, bool) {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, v: u64| {
        *h ^= v;
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    };
    mix(&mut h, victim_team as u64);
    mix(
        &mut h,
        match status.kind {
            StatusKind::Kill => 1,
            StatusKind::Knock => 2,
        },
    );
    mix(&mut h, status.headshot as u64);
    // Bucket victim-name width relative to right badge (works across any HUD margin!)
    let vic_w_bucket = rb_x.saturating_sub(status.status_x) / 3;
    mix(&mut h, vic_w_bucket as u64);

    // Coarse 8-column brightness fingerprint of the victim name strip (independent of vertical row shift!)
    let map = match status.kind {
        StatusKind::Kill => kill_map,
        StatusKind::Knock => knock_map,
    };
    let mut vic_min = u64::MAX;
    let mut vic_max = 0u64;
    let vx1 = rb_x.saturating_sub(3).min(w);
    let vx0 = (status.status_x + status.status_w + 4).min(vx1.saturating_sub(8));
    if vx1 > vx0 + 8 {
        for b in 0..8 {
            let x0 = vx0 + (vx1 - vx0) * b / 8;
            let x1 = vx0 + (vx1 - vx0) * (b + 1) / 8;
            let mut s = 0.0f32;
            for y in 2..14 {
                for x in x0..x1 {
                    s += map[y * w + x];
                }
            }
            let q = ((s / ((x1 - x0).max(1) * 12) as f32) * 5.0).round() as u64;
            vic_min = vic_min.min(q);
            vic_max = vic_max.max(q);
            mix(&mut h, q);
        }
    }

    // Coarse 10-column brightness fingerprint of the left weapon + attacker region so a repeat knock/kill
    // of the SAME victim by a different attacker/weapon NEVER collides with an earlier cached row!
    let mut left_min = u64::MAX;
    let mut left_max = 0u64;
    let lx1 = status.left_edge.min(w);
    let lx0 = lx1.saturating_sub(180);
    if lx1 > lx0 + 10 {
        for b in 0..10 {
            let x0 = lx0 + (lx1 - lx0) * b / 10;
            let x1 = lx0 + (lx1 - lx0) * (b + 1) / 10;
            let mut s = 0.0f32;
            for y in 2..14 {
                for x in x0..x1 {
                    s += map[y * w + x];
                }
            }
            let q = ((s / ((x1 - x0).max(1) * 12) as f32) * 4.0).round() as u64;
            left_min = left_min.min(q);
            left_max = left_max.max(q);
            mix(&mut h, q);
        }
    }
    // Avoid caching on saturated bright-sky or completely dark strips where all bins collapse to one value
    let cacheable = (vic_max > vic_min) || (left_max > left_min);
    (h, cacheable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lobby_symbols_in_the_feed_are_not_a_match_boundary() {
        let height = ALIVE_TOP_H + ROI_H;
        let mut frame = RoiFrame { width: ROI_W, height, rgb: vec![0; ROI_W * height * 3] };
        let centers = [(200, 71), (276, 71), (433, 20), (386, 20)];
        for ((x, y), symbol) in centers.into_iter().zip(LOBBY_SYMBOLS) {
            for (dx, dy, _, _) in symbol {
                let i = ((y + dy) as usize * ROI_W + (x + dx) as usize) * 3;
                frame.rgb[i..i + 3].fill(255);
            }
        }
        assert!(lobby_toolbar_visible(&frame));
        frame.rgb.rotate_right(53 * ROI_W * 3);
        assert!(!lobby_toolbar_visible(&frame));
        for x in (361..400).chain([426, 440]) {
            let color = if x < 400 { [230, 110, 75] } else { [30, 180, 170] };
            let i = (124 * ROI_W + x) * 3;
            for offset in [0, 4 * ROI_W * 3] {
                frame.rgb[i+offset..i+offset+3].copy_from_slice(&color);
            }
        }
        assert!(lobby_toolbar_visible(&frame));
        frame.rgb.rotate_right(120 * ROI_W * 3);
        assert!(!lobby_toolbar_visible(&frame));
    }

    #[test]
    fn inventory_count_requires_its_own_label() {
        assert_eq!(parse_killed_text("8 KILLED"), Some(8));
        assert_eq!(parse_killed_text("12 убито"), Some(12));
        assert_eq!(parse_killed_text("б УБИТО"), Some(6));
        assert_eq!(parse_killed_ru_with_en_digits("б УБИТО", "6 YBITO"), Some(6));
        assert_eq!(parse_killed_text("14 ALIVE"), None);
        assert_eq!(parse_killed_text("8 KILLED 14"), None);
        assert_eq!(parse_killed_text("1 8 KILLED"), None);
    }

    #[test]
    fn parses_bottom_right_match_watermark() {
        let w = parse_match_watermark_text("SampleHero-YT - 2610.1.1.71 - a1b2c3").unwrap();
        assert_eq!(w.player_nick.as_deref(), Some("SampleHero-YT"));
        assert_eq!(w.game_version, "2610.1.1.71");
        assert_eq!(w.match_id, "a1b2c3");

        let w2 = parse_match_watermark_text("Player_99-34.1.1.25-0A9F2E").unwrap();
        assert_eq!(w2.player_nick.as_deref(), Some("Player_99"));
        assert_eq!(w2.game_version, "34.1.1.25");
        assert_eq!(w2.match_id, "0a9f2e");

        // OCR letter swaps O->0, l->1 inside version + dot->hyphen variants
        let w3 = parse_match_watermark_text("Hero - 261O.l.1.71 - c5f84o").unwrap();
        assert_eq!(w3.game_version, "2610.1.1.71");
        assert_eq!(w3.match_id, "c5f84o");

        let w4 = parse_match_watermark_text("SampleHero.YT • 2610.1-1.71 • a1b2c3").unwrap();
        assert_eq!(w4.match_id, "a1b2c3");

        let w5 = parse_match_watermark_text("SampleHero-VT 2610.1-1.71 -a1b2S3").unwrap();
        assert_eq!(w5.match_id, "a1b2s3");

        let w6 = parse_match_watermark_text("SampleHeroMJ -2610 a1b2c3").unwrap();
        assert_eq!(w6.match_id, "a1b2c3");

        assert_eq!(parse_match_watermark_text("Pilot - 2612.1.1.47 - _quvz7x").unwrap().match_id, "quvz7x");
        let w7 = parse_match_watermark_text("SampleHero · 2611.1.1.37 · _1027ee").unwrap();
        assert_eq!(w7.player_nick.as_deref(), Some("SampleHero"));
        assert_eq!(w7.match_id, "1027ee");

        // Lobby watermark has no six-character alphanumeric match ID -> must return None
        assert!(parse_match_watermark_text("SampleHero-YT - 2610.1.1.71").is_none());
        assert!(parse_match_watermark_text("Random HUD text").is_none());

        // Truncated version fragment before Strategy 2 match ID must never become player_nick
        let w8 = parse_match_watermark_text("2612 1.1.51 123456").unwrap();
        assert_eq!(w8.player_nick, None);
        assert_eq!(w8.match_id, "123456");

        // WinRT OCR m -> rn split inside 6-char match ID + version dot glitch (u_sYXq0Pb9o Match 2)
        let w9 = parse_match_watermark_text("TestFox • 2612.1.1.47 - —rnz7vkp").unwrap();
        assert_eq!(w9.player_nick.as_deref(), Some("TestFox"));
        assert_eq!(w9.match_id, "mz7vkp");
        let w10 = parse_match_watermark_text("TestFox • 2612.1€1.47 - —rnz7vkp").unwrap();
        assert_eq!(w10.player_nick.as_deref(), Some("TestFox"));
        assert_eq!(w10.match_id, "mz7vkp");
        let w11 = parse_match_watermark_text("TestFox 2612-1.1 47 - —rnz7vkp").unwrap();
        assert_eq!(w11.player_nick.as_deref(), Some("TestFox"));
        assert_eq!(w11.match_id, "mz7vkp");

        // Dot-glued version after nick on bright ground (ctrl_en_rachit)
        let w12 = parse_match_watermark_text("EjnxitDjcwje.2612.1.1.51 - 12b3cd").unwrap();
        assert_eq!(w12.player_nick.as_deref(), Some("EjnxitDjcwje"));
        assert_eq!(w12.match_id, "12b3cd");
        let w13 = parse_match_watermark_text("EjnxitDjcfjn.26121 1.51 12b3cd").unwrap();
        assert_eq!(w13.player_nick.as_deref(), Some("EjnxitDjcfjn"));
        assert_eq!(w13.match_id, "12b3cd");
        // Dotted nickname before the real version span must continue scanning to the real version
        let w14 = parse_match_watermark_text("Pro.1.2.3 - 2612.1.1.47 - a1b2c3").unwrap();
        assert_eq!(w14.player_nick.as_deref(), Some("Pro.1.2.3"));
        assert_eq!(w14.match_id, "a1b2c3");
        // Strategy 2 fallback when OCR dropped a dot in the middle version
        let w15 = parse_match_watermark_text("LocalHero - 2612 51 a1b2c3").unwrap();
        assert_eq!(w15.player_nick.as_deref(), Some("LocalHero"));
        assert_eq!(w15.match_id, "a1b2c3");
    }

    #[test]
    fn parses_alive_text_variants() {
        assert_eq!(parse_alive_text("83 ALIVE"), Some(83));
        assert_eq!(parse_alive_text("19 AL1VE"), Some(19));
        assert_eq!(parse_alive_text("S AUVE"), Some(5));
        assert_eq!(parse_alive_text("100 LIVE"), Some(100));
        assert_eq!(parse_alive_text("59 В ЖИВЫХ"), Some(59));
        assert_eq!(parse_alive_ru_with_en_digits("59 В ЖИВЫХ", "4 YБИTO59B XVIBblX"), Some(59));
        assert_eq!(parse_alive_text("59В ЖИВЫХ"), Some(59));
        assert_eq!(parse_alive_text("23 ЖИВЫХ"), Some(23));
        // Cyrillic OCR digit lookalikes (e.g. '6' -> 'б'/'Б', '3' -> 'З', '4' -> 'Ч', '8' -> 'В')
        assert_eq!(parse_alive_text("б4 В ЖИВЫХ"), Some(64));
        assert_eq!(parse_alive_text("Б2 В ЖИВЫХ"), Some(62));
        assert_eq!(parse_alive_text("б0 В ЖИВЫХ"), Some(60));
        assert_eq!(parse_alive_text("З8 В ЖИВЫХ"), Some(38));
        assert_eq!(parse_alive_text("Ч5 В ЖИВЫХ"), Some(45));
        assert_eq!(parse_alive_text("В В ЖИВЫХ"), Some(8));
        assert_eq!(parse_alive_text("В ЖМВ"), None);
        assert_eq!(parse_alive_text("В ХИВЫ"), None);
        assert_eq!(parse_alive_text("B ЖИВЫХ"), None);
        assert_eq!(parse_alive_text("1 00 В ЖИВЫХ"), Some(100));
        // Adjacent "XX УБИТО" / "XX KILLED" on the left must never concatenate or leak
        assert_eq!(parse_alive_text("4 УБИТО 59 В ЖИВЫХ"), Some(59));
        assert_eq!(parse_alive_text("3 KILLED 64 ALIVE"), Some(64));
        assert_eq!(parse_alive_text("4 УБИТО В ЖИВЫХ"), None);
        assert_eq!(
            parse_alive_ru_with_en_digits("4 УБИТО В ЖИВЫХ", "4 YBITO B XVIBblX"),
            None
        );
        // Combined Russian keyword confirmation + English pure-ASCII digits
        assert_eq!(
            parse_alive_ru_with_en_digits("б4 В ЖИВЫХ", "64 B XVIBblX"),
            Some(64)
        );
        assert_eq!(
            parse_alive_ru_with_en_digits("Б0 В ЖИВЫХ", "60 B XVIBblX"),
            Some(60)
        );
        assert_eq!(
            parse_alive_ru_with_en_digits("SOME MENU", "64 B XVIBblX"),
            None
        );
        assert_eq!(
            parse_alive_ru_with_en_digits("4 УБИТО 59 В ЖИВЫХ", "4 YБИTO 59 B XVIBblX"),
            Some(59)
        );
        assert_eq!(
            parse_alive_ru_with_en_digits("59 В ЖИВЫХ", "4 YБИTO 59 B XVIBblX"),
            Some(59)
        );
        assert_eq!(
            parse_alive_ru_with_en_digits("59 В ЖИВЫХ", "4 YБИTO59 B XVIBblX"),
            Some(59)
        );
        assert_eq!(
            parse_alive_ru_with_en_digits("бА В ЖИВЫХ", "64 B XVIBblX"),
            Some(64)
        );
        // Punctuation on leading RU killed token and pure ASCII digit preference
        assert_eq!(
            parse_alive_ru_with_en_digits("4, УБИТО 8 В ЖИВЫХ", "4, YBITO 8 B XVIBblX"),
            Some(8)
        );
        assert_eq!(
            parse_alive_ru_with_en_digits("4 УБИТО 12 В ЖИВЫХ", "4 YBITO B XVIBblX"),
            Some(12)
        );
        assert_eq!(parse_alive_text("0 ALIVE"), None);
        assert_eq!(parse_alive_text("SETTINGS"), None);
    }

    #[test]
    fn sig_cache_entry_early_stops_on_two_identical_reads_and_votes_on_disagreement() {
        let make_sample = |atk: &str, vic: &str| ParsedRow {
            row_slot: 0,
            attacker_color: None,
            victim_color: [0; 3],
            attacker_team: Some(11),
            attacker_name: Some(atk.to_string()),
            victim_team: 22,
            victim_name: vic.to_string(),
            action: StatusKind::Kill,
            headshot: false,
            weapon_name: Some("M416".to_string()),
            weapon_icon: None,
            weapon_score: 0.85,
            is_cause_only: false,
            attacker_width_px: 64,
            victim_width_px: 58,
            consensus_verified: false,
            cached_attack: false,
        };

        // 1. Two identical clean samples freeze immediately with consensus_verified=true
        let s1 = make_sample("AlphaOne", "SagexTV");
        let mut fast = SigCacheEntry::from_sample(1, 1000, &s1);
        assert!(!fast.frozen);
        let r2 = fast.record_sample(2, 1250, &s1, true);
        assert!(fast.frozen);
        assert!(r2.consensus_verified);
        assert_eq!(r2.victim_name, "SagexTV");

        // 2. Disagreeing samples pass fresh reads to tracker (never dropping jitter) and resolve per-char consensus on frame 3
        let d1 = make_sample("AlphaOne", "SaqexTV");
        let d2 = make_sample("AlphaOne", "SagekTV");
        let d3 = make_sample("AlphaOne", "SagexTv");
        let mut vote = SigCacheEntry::from_sample(1, 1000, &d1);
        assert!(!vote.frozen);
        let after2 = vote.record_sample(2, 1250, &d2, true);
        assert!(!vote.frozen);
        assert!(!after2.cached_attack);
        assert!(!after2.consensus_verified);
        assert_eq!(after2.victim_name, "SagekTV");
        let after3 = vote.record_sample(3, 1500, &d3, true);
        assert!(!vote.frozen);
        assert!(!after3.cached_attack);
        assert!(after3.consensus_verified);
        assert_eq!(after3.victim_name, "SagexTV");

        // 3. Disagreeing attacker_team on frame 1 must not freeze frame 1's wrong badge
        let mut wrong_badge = make_sample("AlphaOne", "SagexTV");
        wrong_badge.attacker_team = Some(10);
        let mut right_badge = make_sample("AlphaOne", "SagexTV");
        right_badge.attacker_team = Some(18);
        let mut team_vote = SigCacheEntry::from_sample(1, 1000, &wrong_badge);
        let t2 = team_vote.record_sample(2, 1250, &right_badge, true);
        assert!(!team_vote.frozen);
        assert_eq!(t2.attacker_team, Some(18));
        let t3 = team_vote.record_sample(3, 1500, &right_badge, true);
        assert!(team_vote.frozen);
        assert_eq!(t3.attacker_team, Some(18));
    }

    #[test]
    fn dim_cyan_detector_matches_teammate_knock_and_rejects_blue_map() {
        let w = 64usize;
        let mut cyan_rgb = vec![0u8; w * 16 * 3];
        let mut blue_rgb = vec![0u8; w * 16 * 3];
        for px in cyan_rgb.chunks_exact_mut(3) {
            px.copy_from_slice(&[38, 118, 122]);
        }
        for px in blue_rgb.chunks_exact_mut(3) {
            px.copy_from_slice(&[26, 80, 218]);
        }
        assert!(strip_has_dim_cyan_ink(&cyan_rgb, w, 0, w, 0, 20));
        assert!(!strip_has_dim_cyan_ink(&blue_rgb, w, 0, w, 0, 20));
    }

    #[test]
    fn crimson_detector_matches_red_own_team_hit_and_rejects_miramar_dust_and_wood() {
        let w = 64usize;
        let mut bright_red = vec![0u8; w * 16 * 3];
        let mut dim_red = vec![0u8; w * 16 * 3];
        let mut miramar_pink = vec![0u8; w * 16 * 3];
        let mut warm_wood = vec![0u8; w * 16 * 3];
        for px in bright_red.chunks_exact_mut(3) {
            px.copy_from_slice(&[204, 101, 97]);
        }
        for px in dim_red.chunks_exact_mut(3) {
            px.copy_from_slice(&[135, 74, 74]);
        }
        for px in miramar_pink.chunks_exact_mut(3) {
            px.copy_from_slice(&[178, 135, 132]);
        }
        for px in warm_wood.chunks_exact_mut(3) {
            px.copy_from_slice(&[160, 105, 72]);
        }
        assert!(strip_has_red_ink(&bright_red, w, 0, w, 0, 24));
        assert!(strip_has_dim_red_ink(&dim_red, w, 0, w, 0, 12));
        assert!(!strip_has_dim_red_ink(&miramar_pink, w, 0, w, 0, 12));
        assert!(!strip_has_dim_red_ink(&warm_wood, w, 0, w, 0, 12));
    }

    #[test]
    fn sig_cache_cause_only_guard_and_weapon_sky_rejection() {
        let base_pvp = ParsedRow {
            row_slot: 0,
            attacker_color: Some([10, 20, 30]),
            victim_color: [40, 50, 60],
            attacker_team: Some(12),
            attacker_name: Some("AlphaOne".into()),
            victim_team: 25,
            victim_name: "BravoTwo".into(),
            action: StatusKind::Kill,
            headshot: false,
            weapon_name: Some("M416".into()),
            weapon_icon: None,
            weapon_score: 0.65,
            is_cause_only: false,
            attacker_width_px: 60,
            victim_width_px: 60,
            consensus_verified: false,
            cached_attack: false,
        };
        let mut bluezone = base_pvp.clone();
        bluezone.attacker_team = None;
        bluezone.attacker_name = None;
        bluezone.weapon_name = Some("Bluezone".into());
        bluezone.weapon_score = 0.85;
        bluezone.is_cause_only = true;

        // A zone reading cannot repeat a cached attacker.
        let mut entry = SigCacheEntry::from_sample(1, 1000, &base_pvp);
        let merged = entry.record_sample(2, 1250, &bluezone, false);
        assert!(merged.is_cause_only && merged.independent_read());
        assert_eq!(merged.attacker_team, None);
        let mut flow = crate::tracker::MatchTracker::new(1);
        flow.set_detected_my_nick("LocalHero");
        flow.my_team_id = Some(7);
        flow.observe_hud(Some(2), None, 0);
        flow.observe_hud(Some(2), None, 500);
        flow.ingest_frame(std::slice::from_ref(&base_pvp), 1000);
        flow.ingest_frame(&[merged], 1250);
        assert!(flow.events.is_empty());
        flow.ingest_frame(&[entry.record_sample(3, 1500, &bluezone, true)], 1500);
        let snapshot = |t: &crate::tracker::MatchTracker| t.snapshot(
            "monitor", "active", "", false, None, 0, 0, "", "", Default::default(),
            false, 0, 0, false, &[], 0, 0, &Default::default(), 2500,
        );
        let live = snapshot(&flow);
        let zone_record = crate::match_store::build_match_record(&flow, 1500, None);
        assert_eq!(live.events.len(), 1);
        assert_eq!(live.events[0].attacker_team, None);
        assert_eq!(zone_record.events[0].weapon_name.as_deref(), Some("Bluezone"));
        assert_eq!(serde_json::to_value(&live.enemy_evidence).unwrap()["sightings"], serde_json::json!([]));
        for (seq, at) in [(4, 1750), (5, 2000)] {
            flow.ingest_frame(&[entry.record_sample(seq, at, &base_pvp, true)], at);
        }
        let live = snapshot(&flow);
        // Cross the real serialization boundary, including the fields skipped by serde.
        let session = crate::match_store::SessionState::from_tracker(&flow);
        let raw = serde_json::to_vec(&session).unwrap();
        let mut resumed = crate::tracker::MatchTracker::new(1);
        resumed.restore_from_session(&serde_json::from_slice(&raw).unwrap());
        let saved = crate::match_store::build_match_record(&resumed, 2000, None);
        let saved = serde_json::from_slice(&serde_json::to_vec(&saved).unwrap()).unwrap();
        let merged = crate::match_store::merge_archive_records(&zone_record, &saved);
        assert_eq!(live.events.len(), 1);
        assert_eq!(live.events[0].attacker_team, Some(12));
        assert_eq!(serde_json::to_value(&live.enemy_evidence).unwrap()["sightings"][0]["team"], 12);
        assert_eq!(merged.events.len(), 1);
        assert!(merged.events[0].confirmed_player_attack);
        assert_eq!(merged.events[0].attacker_team, Some(12));
        assert_eq!(merged.events[0].weapon_name.as_deref(), Some("M416"));

        let mut initial_zone = SigCacheEntry::from_sample(1, 1000, &bluezone);
        let corrected = initial_zone.record_sample(2, 1250, &base_pvp, true);
        assert!(!corrected.is_cause_only);
        assert_eq!(corrected.attacker_team, Some(12));
        assert!(initial_zone.record_sample(3, 1500, &bluezone, true).is_cause_only);

        // The second sample has the same names but no weapon. It must not inject
        // cached M416 to overturn a saved zone, yet still passes its fresh read.
        let mut cache = SigCacheEntry::from_sample(1, 1500, &base_pvp);
        let mut missing = base_pvp.clone();
        missing.weapon_name = None;
        let fresh_missing = cache.record_sample(2, 1750, &missing, true);
        assert!(!cache.frozen);
        assert_eq!(fresh_missing.weapon_name, None);
        assert!(!fresh_missing.clean_player_attack());
        let mut t = crate::tracker::MatchTracker::new(2);
        for at in [1000, 1250] {
            t.ingest_frame(std::slice::from_ref(&bluezone), at);
        }
        t.ingest_frame(std::slice::from_ref(&base_pvp), 1500);
        t.ingest_frame(&[fresh_missing], 1750);
        assert_eq!(t.events[0].weapon_name.as_deref(), Some("Bluezone"));
        t.ingest_frame(&[cache.record_sample(3, 2000, &base_pvp, true)], 2000);
        assert!(!cache.frozen);
        t.ingest_frame(&[cache.record_sample(4, 2250, &base_pvp, true)], 2250);
        assert!(cache.frozen);
        assert_eq!(t.events[0].attacker_team, Some(12));

        // Uniform bright sky strip must not trigger a weapon match
        let assets = crate::icons::resolve_assets_dir().unwrap();
        let icons = IconBank::load(&assets).unwrap();
        let sky = vec![0.92f32; 200 * 16];
        let (matched, _) = find_weapon_left_of(&sky, 200, 16, 150, &icons);
        assert!(matched.is_none());

        // Saturated bright flat sky strip must be marked non-cacheable by compute_row_signature
        let st = crate::icons::StatusMatch {
            kind: StatusKind::Kill,
            status_x: 60,
            status_w: 14,
            left_edge: 56,
            headshot: false,
            score: 0.9,
        };
        let (_, cacheable) = compute_row_signature(25, &st, &sky, &sky, 200, 180);
        assert!(!cacheable);

        // Missing attacker_name on frame 2 must not leak cached attacker_name and must defer freeze
        let mut p_full = base_pvp.clone();
        p_full.weapon_name = None;
        let mut p_no_atk = p_full.clone();
        p_no_atk.attacker_name = None;
        let mut recheck = SigCacheEntry::from_sample(1, 1000, &p_full);
        let out2 = recheck.record_sample(2, 1250, &p_no_atk, false);
        assert!(!recheck.frozen);
        assert_eq!(out2.attacker_name, None);
        assert!(!out2.clean_player_attack());
        let out3 = recheck.record_sample(3, 1500, &p_full, true);
        assert!(!recheck.frozen);
        assert!(!out3.cached_attack);

        let mut late = SigCacheEntry::from_sample(1, 1000, &base_pvp);
        let mut typo = base_pvp.clone();
        typo.victim_name = "BravoTwa".into();
        late.record_sample(2, 1250, &typo, true);
        let mut incomplete = base_pvp.clone();
        incomplete.attacker_name = None;
        let out3_inc = late.record_sample(3, 1500, &incomplete, false);
        assert_eq!(out3_inc.attacker_name, None);
        assert!(!out3_inc.clean_player_attack());
        assert!(!late.frozen);
        late.record_sample(4, 1750, &base_pvp, true);
        assert!(!late.frozen);
        late.record_sample(5, 2000, &base_pvp, true);
        assert!(late.frozen);

        // 3 mutually disagreeing reads must NOT set consensus_verified or freeze on frame 3
        let mut v1 = base_pvp.clone();
        v1.victim_name = "AlphaOne".into();
        let mut v2 = base_pvp.clone();
        v2.victim_name = "BravoTwo".into();
        let mut v3 = base_pvp.clone();
        v3.victim_name = "Charlie3".into();
        let mut no_agree = SigCacheEntry::from_sample(1, 1000, &v1);
        let _ = no_agree.record_sample(2, 1250, &v2, true);
        let r3 = no_agree.record_sample(3, 1500, &v3, true);
        assert!(!no_agree.frozen);
        assert!(!r3.consensus_verified);
    }

    #[test]
    fn regression_v0981_ru_alive_killed_and_sig_cache_sync() {
        // 1) Glued Cyrillic 'В' / Latin 'B' before OCR-glitched RU alive keywords must not become '8'
        assert_eq!(parse_alive_ru_with_en_digits("5В ЖМВ", "5 B XMBLX"), Some(5));
        assert_eq!(parse_alive_ru_with_en_digits("5B ХИВЫ", "5 B XIBY"), Some(5));
        assert_eq!(parse_alive_ru_with_en_digits("59В ЖМВ", "59 B XMBLX"), Some(59));
        assert_eq!(parse_alive_text("5В ЖМВ"), Some(5));
        assert_eq!(parse_alive_text("В В ЖМВ"), Some(8));
        assert_eq!(parse_alive_text("В ЖМВ"), None);

        // 2) parse_killed_ru_with_en_digits preserves pure RU digits, combines split EN digits,
        // and tolerates Cyrillic-to-digit OCR swaps inside "УБИТО" ("Y6ITO", "YBIT0")
        assert_eq!(parse_killed_ru_with_en_digits("12 УБИТО", "1 2 YBITO"), Some(12));
        assert_eq!(parse_killed_ru_with_en_digits("УБИТО", "I YBITO"), None);
        assert_eq!(parse_killed_ru_with_en_digits("Б УБИТО", "6 YBITO"), Some(6));
        assert_eq!(parse_killed_ru_with_en_digits("1 Б УБИТО", "1 6 Y6ITO"), Some(16));
        assert_eq!(parse_alive_ru_with_en_digits("5B В ЖИВЫХ", "56 B XVIBblX"), Some(56));
        assert_eq!(parse_alive_ru_with_en_digits("5B В. ЖИВЫХ", "56 B XVIBblX"), Some(56));

        // 2b) v0.9.84: EN '8' for Cyrillic 'В', embedded digits inside garbled "ЖИВЫХ",
        // overflow lookalikes, and split corrupted tens digit in RU OCR
        assert_eq!(parse_alive_ru_with_en_digits("б В ЖИВЫХ", "6 8 XVIBblX"), Some(6));
        assert_eq!(parse_alive_ru_with_en_digits("З В ЖИВЫХ", "3 8 XVIBblX"), Some(3));
        assert_eq!(parse_alive_ru_with_en_digits("Ч В ЖИВЫХ", "4 8 XVIBblX"), Some(4));
        assert_eq!(parse_alive_ru_with_en_digits("В В ЖИВЫХ", "8 8 XVIBblX"), Some(8));
        assert_eq!(parse_alive_ru_with_en_digits("б8 В ЖИВЫХ", "6 8 B XVIBblX"), Some(68));
        assert_eq!(parse_alive_ru_with_en_digits("бА В ЖИВЫХ", "64 B XVIBb1X"), Some(64));
        assert_eq!(parse_alive_ru_with_en_digits("бА В ЖИВЫХ", "64 B X8IBblX"), Some(64));
        assert_eq!(parse_alive_ru_with_en_digits("бА В ЖИВЫХ", "I O O I"), None);
        assert_eq!(parse_alive_ru_with_en_digits("Г 4 В ЖИВЫХ", "74 B XVIBblX"), Some(74));
        assert_eq!(parse_alive_ru_with_en_digits("б 4 В ЖИВЫХ", "54 B XVIBblX"), Some(54));

        // 2c) Single 18px teal enemy badge must NOT trigger row-level cyan detectors (min_cols=24)
        let bw = 200usize;
        let mut badge_only = vec![120u8; bw * 16 * 3];
        for y in 1..15 {
            for x in 40..58 {
                let p = (y * bw + x) * 3;
                badge_only[p..p + 3].copy_from_slice(&[9, 154, 142]);
            }
        }
        assert!(!strip_has_dim_cyan_ink(&badge_only, bw, 0, bw, 0, 24));
        for y in 1..15 {
            for x in 40..58 {
                let p = (y * bw + x) * 3;
                badge_only[p..p + 3].copy_from_slice(&[20, 230, 235]);
            }
        }
        assert!(!strip_has_cyan_ink(&badge_only, bw, 0, bw, 0, 24));
        for y in 1..15 {
            for x in 40..58 {
                let p = (y * bw + x) * 3;
                badge_only[p..p + 3].copy_from_slice(&[215, 72, 48]);
            }
        }
        assert!(!strip_has_dim_red_ink(&badge_only, bw, 0, bw, 0, 24));

        // 3) SigCacheEntry + MatchTracker: 1-char OCR jitter and weapon drop must still confirm kills
        let make = |vic: &str, weap: Option<&str>| ParsedRow {
            row_slot: 0,
            attacker_color: Some([10, 20, 30]),
            victim_color: [40, 50, 60],
            attacker_team: Some(11),
            attacker_name: Some("AlphaOne".into()),
            victim_team: 22,
            victim_name: vic.into(),
            action: StatusKind::Kill,
            headshot: false,
            weapon_name: weap.map(str::to_string),
            weapon_icon: None,
            weapon_score: if weap.is_some() { 0.85 } else { 0.0 },
            is_cause_only: false,
            attacker_width_px: 64,
            victim_width_px: 58,
            consensus_verified: false,
            cached_attack: false,
        };
        let mut tracker = crate::tracker::MatchTracker::new(2);
        let d1 = make("SaqexTV", Some("M416"));
        let d2 = make("SagekTV", Some("M416"));
        let d3 = make("SagexTv", Some("M416"));
        let mut cache = SigCacheEntry::from_sample(1, 1000, &d1);
        tracker.ingest_frame(std::slice::from_ref(&d1), 1000);
        let r2 = cache.record_sample(2, 1250, &d2, true);
        tracker.ingest_frame(&[r2], 1250);
        assert_eq!(tracker.events.len(), 1, "OCR jitter on frame 2 must not drop kill");
        let r3 = cache.record_sample(3, 1500, &d3, true);
        tracker.ingest_frame(&[r3], 1500);
        assert_eq!(tracker.events[0].victim_name, "SagexTV");

        // 4) Wall-clock gap > ROW_GAP_MS invalidates sig_cache freshness even at age == 1
        assert!(cache.is_fresh(4, 2000));
        assert!(!cache.is_fresh(4, 1500 + crate::tracker::ROW_GAP_MS + 100));

        // 5) Headshot without weapon (required_hits == 4) with 1 typo frame must NOT freeze early
        let mut hs = make("BravoTwo", None);
        hs.headshot = true;
        let mut hs_typo = hs.clone();
        hs_typo.victim_name = "BravoTwa".into();
        let mut hs_cache = SigCacheEntry::from_sample(1, 1000, &hs);
        let mut t_hs = crate::tracker::MatchTracker::new(2);
        t_hs.ingest_frame(std::slice::from_ref(&hs), 1000);
        t_hs.ingest_frame(&[hs_cache.record_sample(2, 1250, &hs_typo, true)], 1250);
        t_hs.ingest_frame(&[hs_cache.record_sample(3, 1500, &hs, true)], 1500);
        t_hs.ingest_frame(&[hs_cache.record_sample(4, 1750, &hs, true)], 1750);
        assert_eq!(t_hs.events.len(), 1, "headshot without weapon must confirm on frame 4");
    }
}
