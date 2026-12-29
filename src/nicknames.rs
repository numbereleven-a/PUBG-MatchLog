use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;
use std::thread;
use std::time::{Duration, SystemTime};

use crate::tracker::{
    distinct_clean_trailing_digits, normalize_nick_core, ocr_weighted_distance, strip_clan_prefix,
    MatchEvent, TeamCard,
};

pub const AUTO_FILE: &str = "nicknames.auto.json";
const AUTO_LIMIT: usize = 10_000;

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub struct AutoNames {
    pub player: String,
    pub last_sync: u64,
    pub processed: HashSet<String>,
    // Sorted by the most recent actual match, never by download order.
    pub names: Vec<(String, u64)>,
}

fn read_bytes_with_retry(path: &Path) -> io::Result<Vec<u8>> {
    let mut last_err = None;
    for attempt in 0..4 {
        match fs::read(path) {
            Ok(data) => return Ok(data),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(e),
            Err(e) => {
                last_err = Some(e);
                if attempt < 3 {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("read failed")))
}

fn read_text_with_retry(path: &Path) -> io::Result<String> {
    let mut last_err = None;
    for attempt in 0..4 {
        match fs::read_to_string(path) {
            Ok(text) => return Ok(text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(e),
            Err(e) => {
                last_err = Some(e);
                if attempt < 3 {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::other("read failed")))
}

impl AutoNames {
    pub fn load(dir: &Path) -> io::Result<Self> {
        match read_bytes_with_retry(&dir.join(AUTO_FILE)) {
            Ok(data) => {
                let clean = data.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&data);
                serde_json::from_slice(clean).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    pub fn load_or_quarantine(dir: &Path) -> io::Result<Self> {
        match Self::load(dir) {
            Ok(v) => Ok(v),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                crate::match_store::quarantine_corrupt_file(&dir.join(AUTO_FILE))
                    .map_err(io::Error::other)?;
                Ok(Self::default())
            }
            Err(e) => Err(e),
        }
    }

    pub fn merge(&mut self, manual: &Index, incoming: impl Iterator<Item = (String, u64)>) -> usize {
        let mut latest = HashMap::new();
        let previous: HashSet<_> = self.names.iter().map(|(name, _)| name.to_ascii_lowercase()).collect();
        for (name, at) in self.names.drain(..).chain(incoming) {
            let key = name.to_ascii_lowercase();
            if !valid(&name) || manual.names.contains_key(&key) || manual.aliases.contains_key(&key) {
                continue;
            }
            if latest.get(&key).is_none_or(|&(_, time)| at > time) {
                latest.insert(key, (name, at));
            }
        }
        self.names = latest.into_values().collect();
        self.names.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        self.names.truncate(AUTO_LIMIT);
        self.names.iter().filter(|(n, _)| !previous.contains(&n.to_ascii_lowercase())).count()
    }
}

pub const FILES: [(&str, &str); 3] = [
    ("nicknames.txt", include_str!("../defaults/nicknames.txt")),
    ("teammates.txt", include_str!("../defaults/teammates.txt")),
    ("watchlist.txt", include_str!("../defaults/watchlist.txt")),
];

pub type Stamp = [Option<(SystemTime, u64)>; 4];

pub fn stamp(dir: &Path) -> Stamp {
    let meta = |file: &str| {
        let m = dir.join(file).metadata().ok()?;
        Some((m.modified().ok()?, m.len()))
    };
    [
        meta(FILES[0].0),
        meta(FILES[1].0),
        meta(FILES[2].0),
        meta(AUTO_FILE),
    ]
}

pub fn ensure_files(dir: &Path) -> io::Result<()> {
    for (name, example) in FILES {
        match OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(dir.join(name))
        {
            Ok(mut file) => file.write_all(example.as_bytes())?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn bare(s: &str) -> &str {
    let name = s.trim();
    name.strip_prefix('[')
        .and_then(|v| v.split_once(']'))
        .map_or(name, |(_, n)| n.trim())
}

fn bare_stripped(s: &str) -> &str {
    strip_clan_prefix(s)
}

pub fn valid(s: &str) -> bool {
    (3..=32).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with('#'))
}

// Keep punctuation and digits distinct except for the common OCR glyph substitutions.
// None marks an ambiguous key. Never choose by insertion order.
fn optical(key: &str) -> String {
    key.replace(['1', 'l'], "i")
        .replace('0', "o")
        .replace("rn", "m")
        .replace("vv", "w")
}

static NEXT_INDEX_NONCE: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
pub struct Index {
    names: HashMap<String, String>,
    aliases: HashMap<String, Option<String>>,
    shapes: HashMap<String, Option<String>>,
    /// Canonical names bucketed by `normalize_nick_core(name).len()` for fast OCR-weighted lookup.
    buckets: HashMap<usize, Vec<(String, String)>>,
    skipped: usize,
    nonce: u64,
}

fn push_bucket(buckets: &mut HashMap<usize, Vec<(String, String)>>, canonical: &str) {
    let core = normalize_nick_core(canonical);
    if core.len() >= 4 {
        buckets
            .entry(core.len())
            .or_default()
            .push((canonical.to_owned(), core));
    }
}

fn index(map: &mut HashMap<String, Option<String>>, key: String, name: &str) {
    map.entry(key)
        .and_modify(|v| {
            if v.as_deref() != Some(name) {
                *v = None;
            }
        })
        .or_insert_with(|| Some(name.to_owned()));
}

// Only a missing entry permits a less precise lookup.
enum Lookup<'a> {
    Missing,
    Unique(&'a str),
    Ambiguous,
}

impl<'a> Lookup<'a> {
    fn from_entry(entry: &'a Option<String>) -> Self {
        match entry {
            Some(name) => Self::Unique(name),
            None => Self::Ambiguous,
        }
    }

    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Missing, result) | (result, Self::Missing) => result,
            (Self::Unique(a), Self::Unique(b)) if a.eq_ignore_ascii_case(b) => Self::Unique(a),
            _ => Self::Ambiguous,
        }
    }
}

impl Index {
    pub(crate) fn parse(text: &str) -> Self {
        let mut out = Self {
            nonce: NEXT_INDEX_NONCE.fetch_add(1, Ordering::Relaxed),
            ..Self::default()
        };
        for row in lines(text) {
            let (raw, variants) = row.split_once('=').unwrap_or((row, ""));
            let name = bare(raw);
            if !valid(name) {
                out.skipped += 1;
                continue;
            }
            let key = name.to_ascii_lowercase();
            let inserted = !out.names.contains_key(&key);
            let canonical = out.names.entry(key.clone()).or_insert_with(|| name.to_owned());
            if inserted {
                push_bucket(&mut out.buckets, canonical);
            }
            index(&mut out.shapes, optical(&key), canonical);
            for alias in variants.split(',').map(bare).filter(|s| !s.is_empty()) {
                if valid(alias) {
                    index(&mut out.aliases, alias.to_ascii_lowercase(), canonical);
                } else {
                    out.skipped += 1;
                }
            }
        }
        out
    }

    #[cfg(test)]
    pub fn contains(&self, name: &str) -> bool {
        self.names.contains_key(&bare(name).to_ascii_lowercase())
    }

    pub fn contains_or_alias(&self, name: &str) -> bool {
        let key = bare(name).to_ascii_lowercase();
        self.names.contains_key(&key) || self.aliases.contains_key(&key)
    }

    fn lookup(&self, key: &str, repeated: bool) -> Lookup<'_> {
        if let Some(exact) = self.names.get(key) {
            return Lookup::Unique(exact);
        }
        if let Some(alias) = self.aliases.get(key) {
            return Lookup::from_entry(alias);
        }
        if !(repeated || key.len() >= 9) || key.len() < 6 {
            return Lookup::Missing;
        }
        self.shapes
            .get(&optical(key))
            .map_or(Lookup::Missing, Lookup::from_entry)
    }

    fn lookup_fuzzy(&self, raw_bare: &str, own_mate: bool, repeated: bool) -> Lookup<'_> {
        let core = normalize_nick_core(raw_bare);
        let len = core.len();
        let (min_len, max_d) = if own_mate {
            (5usize, if len >= 7 { 4usize } else { 3usize })
        } else {
            if !(repeated || len >= 9) {
                return Lookup::Missing;
            }
            (6usize, if len >= 7 { 3usize } else { 2usize })
        };
        if len < min_len {
            return Lookup::Missing;
        }
        self.lookup_fuzzy_core(raw_bare, &core, max_d)
    }

    fn lookup_exact_or_alias(&self, key: &str) -> Lookup<'_> {
        if let Some(canon) = self.names.get(key) {
            return Lookup::Unique(canon);
        }
        self.aliases
            .get(key)
            .map_or(Lookup::Missing, Lookup::from_entry)
    }

    fn lookup_fuzzy_core(&self, raw: &str, core: &str, max_d: usize) -> Lookup<'_> {
        // Canonical names take precedence over aliases even when a damaged clan tag
        // exposes the nickname only after the initial lookup.
        let lower = raw.to_ascii_lowercase();
        if let Some(canon) = self.names.get(&lower) {
            return Lookup::Unique(canon);
        }
        if !self.aliases.is_empty() {
            if let Some(entry) = self.aliases.get(&lower) {
                return Lookup::from_entry(entry);
            }
        }
        let len = core.len();
        let mut best: Option<(usize, &str)> = None;
        let mut second_d = usize::MAX;
        // Min edit cost per extra/missing stuttered char is 1, so inspect up to max_d + 1
        // length delta to include valid stuttered matches and competing runner-ups.
        let delta = max_d + 1;
        let lo = len.saturating_sub(delta).max(4);
        let hi = len + delta;
        for bl in lo..=hi {
            let Some(entries) = self.buckets.get(&bl) else {
                continue;
            };
            for (canon, ccore) in entries {
                let d = ocr_weighted_distance(core, ccore);
                // Each canonical name occurs once. A runner-up just above the
                // acceptance limit still counts when measuring the margin.
                if best.is_none_or(|(best_d, _)| d < best_d) {
                    if let Some((previous, _)) = best {
                        second_d = previous;
                    }
                    best = Some((d, canon.as_str()));
                } else {
                    second_d = second_d.min(d);
                }
            }
        }
        match best {
            Some((d, _)) if d > max_d => Lookup::Missing,
            Some((0, _)) if second_d == 0 => Lookup::Ambiguous,
            Some((d, _)) if d > 0 && second_d <= d + 1 => Lookup::Ambiguous,
            Some((_, name)) if distinct_clean_trailing_digits(raw, name) => Lookup::Missing,
            Some((_, name)) => Lookup::Unique(name),
            None => Lookup::Missing,
        }
    }
}

#[derive(Default)]
pub struct Lists {
    pub dictionary: Index,
    mates: Index,
    pub watch: Vec<String>,
    skipped: usize,
    auto_count: usize,
    auto_names: Vec<String>,
    last_sync: u64,
    sync_player: String,
    auto_error: bool,
    auto_transient_error: bool,
    cache: RwLock<(u64, HashMap<(String, bool, bool), Option<String>>)>,
}

impl Lists {
    pub fn empty(&self) -> bool {
        self.dictionary.names.is_empty() && self.mates.names.is_empty()
    }

    pub fn has_transient_auto_error(&self) -> bool {
        self.auto_transient_error
    }

    pub fn load(dir: &Path) -> io::Result<Self> {
        Self::load_with_prev(dir, None)
    }

    pub fn load_with_prev(dir: &Path, prev: Option<&Self>) -> io::Result<Self> {
        ensure_files(dir)?;
        let read = |i: usize| read_text_with_retry(&dir.join(FILES[i].0));
        let mut dictionary = Index::parse(&read(0)?);
        let auto_res = AutoNames::load(dir);
        let (auto_error, auto_transient_error, auto_list, last_sync, sync_player) = match auto_res {
            Ok(auto) => (
                false,
                false,
                auto.names
                    .into_iter()
                    .take(AUTO_LIMIT)
                    .map(|(n, _)| n)
                    .collect::<Vec<_>>(),
                auto.last_sync,
                auto.player,
            ),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                (true, false, Vec::new(), 0, String::new())
            }
            Err(_) => {
                if let Some(p) = prev {
                    (
                        true,
                        true,
                        p.auto_names.clone(),
                        p.last_sync,
                        p.sync_player.clone(),
                    )
                } else {
                    (true, true, Vec::new(), 0, String::new())
                }
            }
        };
        let manual_count = dictionary.names.len();
        let mut kept_auto = Vec::with_capacity(auto_list.len());
        for name in auto_list.into_iter().take(AUTO_LIMIT) {
            let key = name.to_ascii_lowercase();
            if valid(&name) && !dictionary.names.contains_key(&key) && !dictionary.aliases.contains_key(&key) {
                index(&mut dictionary.shapes, optical(&key), &name);
                push_bucket(&mut dictionary.buckets, &name);
                kept_auto.push(name.clone());
                dictionary.names.insert(key, name);
            }
        }
        let auto_count = dictionary.names.len() - manual_count;
        let mates = Index::parse(&read(1)?);
        let mut watch = BTreeMap::new();
        let mut skipped = dictionary.skipped + mates.skipped;
        for row in lines(&read(2)?) {
            if valid(bare(row)) {
                watch.insert(bare(row).to_ascii_lowercase(), row.to_owned());
            } else {
                skipped += 1;
            }
        }
        Ok(Self {
            dictionary,
            mates,
            watch: watch.into_values().collect(),
            skipped,
            auto_count,
            auto_names: kept_auto,
            last_sync,
            sync_player,
            auto_error,
            auto_transient_error,
            cache: RwLock::new((0, HashMap::new())),
        })
    }

    pub fn info(&self) -> serde_json::Value {
        serde_json::json!({"kind":"lists","counts":[self.dictionary.names.len() - self.auto_count, self.mates.names.len(), self.watch.len()],
            "auto_count":self.auto_count, "last_sync":self.last_sync, "sync_player":self.sync_player, "auto_error":self.auto_error,
            "watch":self.watch, "skipped":self.skipped})
    }

    fn cache_nonce(&self) -> u64 {
        self.dictionary.nonce ^ self.mates.nonce.rotate_left(32)
    }

    pub fn corrected(&self, raw: &str, own: bool, repeated: bool) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with("Player#") {
            return None;
        }
        let nonce = self.cache_nonce();
        let cache_key = (trimmed.to_owned(), own, repeated);
        if let Ok(guard) = self.cache.read() {
            if guard.0 == nonce {
                if let Some(hit) = guard.1.get(&cache_key) {
                    return hit.clone();
                }
            }
        }
        let computed = self.corrected_uncached(trimmed, own, repeated);
        if let Ok(mut guard) = self.cache.write() {
            if guard.0 != nonce || guard.1.len() >= 8192 {
                guard.0 = nonce;
                guard.1.clear();
            }
            guard.1.insert(cache_key, computed.clone());
        }
        computed
    }

    fn corrected_uncached(&self, trimmed: &str, own: bool, repeated: bool) -> Option<String> {
        let name = bare(trimmed);
        if name.is_empty() {
            return None;
        }
        let prefix = trimmed.strip_suffix(name)?;

        // Tier 1: exact / manual alias / optical shape on valid bare nicknames.
        let mut best = Lookup::Missing;
        if valid(name) {
            let key = name.to_ascii_lowercase();
            best = self.dictionary.lookup(&key, repeated);
            if own {
                best = self.mates.lookup(&key, true).merge(best);
            }
        }

        // Tier 2: approximate OCR match, including damaged clan brackets.
        let mut tier2_prefix: Option<String> = None;
        if matches!(best, Lookup::Missing) {
            let stripped = strip_clan_prefix(trimmed);
            if stripped != name {
                if let Some(raw_prefix) = trimmed.strip_suffix(stripped) {
                    let tag_raw = raw_prefix
                        .trim()
                        .trim_start_matches(['[', '('])
                        .trim_end_matches([']', ')', '/', '!', '|'])
                        .trim();
                    if (2..=5).contains(&tag_raw.len())
                        && tag_raw.bytes().all(|b| b.is_ascii_alphanumeric())
                    {
                        tier2_prefix = Some(format!("[{tag_raw}] "));
                    }
                }
            }
            if stripped != name && valid(stripped) {
                let key = stripped.to_ascii_lowercase();
                best = self.dictionary.lookup_exact_or_alias(&key);
                if own {
                    best = self.mates.lookup_exact_or_alias(&key).merge(best);
                }
            }
            if matches!(best, Lookup::Missing) {
                best = self.dictionary.lookup_fuzzy(stripped, false, repeated);
                if own {
                    best = self.mates.lookup_fuzzy(stripped, true, true).merge(best);
                }
            }
        }

        match best {
            Lookup::Unique(found) => {
                let out_prefix = tier2_prefix.as_deref().unwrap_or(prefix);
                let out = format!("{out_prefix}{found}");
                (out != trimmed).then_some(out)
            }
            Lookup::Missing if !trimmed.contains(']') => {
                self.recover_glued_tag(trimmed.strip_prefix('[')?, own)
            }
            _ => None,
        }
    }

    // A closing bracket can look like '1', 'I' or 'l'. Only accept a unique
    // distance-zero match following a 2..=5 character tag.
    fn recover_glued_tag(&self, inner: &str, own: bool) -> Option<String> {
        for (idx, ch) in inner.char_indices().take(6) {
            if !(2..=5).contains(&idx) || !matches!(ch, '1' | 'I' | 'l' | '|' | '!' | '/') {
                continue;
            }
            let tag = &inner[..idx];
            let tail = inner[idx + ch.len_utf8()..].trim();
            let core = normalize_nick_core(tail);
            if !tag.bytes().all(|b| b.is_ascii_alphanumeric()) || core.len() < 6 {
                continue;
            }
            let mut found = self.dictionary.lookup_fuzzy_core(tail, &core, 0);
            if own {
                found = self.mates.lookup_fuzzy_core(tail, &core, 0).merge(found);
            }
            match found {
                Lookup::Missing => continue,
                Lookup::Ambiguous => return None,
                Lookup::Unique(name) => return Some(format!("[{tag}] {name}")),
            }
        }
        None
    }

    // Work on a display copy after slot resolution. Never feed an inferred name
    // back into team voting, event deduplication, checkpoints or the archive.
    pub fn apply(
        &self,
        teams: &mut [TeamCard],
        events: &mut [MatchEvent],
        roster: &mut [String],
        recent: Option<&mut [TeamCard]>,
    ) {
        self.apply_with_my_nick(teams, events, roster, recent, None);
    }

    pub fn apply_with_my_nick(
        &self,
        teams: &mut [TeamCard],
        events: &mut [MatchEvent],
        roster: &mut [String],
        recent: Option<&mut [TeamCard]>,
        my_nick: Option<&mut String>,
    ) {
        if self.empty() {
            return;
        }
        let mut counts = HashMap::new();
        for event in events.iter() {
            if let Some(pair) = event.attacker_team.zip(event.attacker_name.as_deref()) {
                *counts.entry(pair).or_insert(0usize) += 1;
            }
            *counts
                .entry((event.victim_team, event.victim_name.as_str()))
                .or_insert(0) += 1;
        }
        let mut occupied: HashSet<(u8, String)> = HashSet::new();
        let mut conflicts: HashSet<(u8, String)> = HashSet::new();
        let mut edits = Vec::new();
        let mut mine_teams: HashSet<u8> = HashSet::new();
        for (i, team) in teams.iter().enumerate() {
            if team.is_mine {
                mine_teams.insert(team.id);
            }
            for (j, player) in team.players.iter().enumerate() {
                let name = &player.name;
                let repeats = counts.get(&(team.id, name.as_str())).copied().unwrap_or(0) >= 2;
                let replacement = self.corrected(name, team.is_mine, repeats);
                for value in [Some(name), replacement.as_ref()].into_iter().flatten() {
                    let k = (team.id, bare_stripped(value).to_ascii_lowercase());
                    if value != name
                        && bare_stripped(name).eq_ignore_ascii_case(bare_stripped(value))
                    {
                        continue;
                    }
                    if !occupied.insert(k.clone()) {
                        conflicts.insert(k);
                    }
                }
                if let Some(new) = replacement {
                    edits.push((i, j, new));
                }
            }
        }
        let mut changes = HashMap::new();
        let mut mine_bare_changes: HashMap<String, Option<String>> = HashMap::new();
        for (i, j, new) in edits {
            let team = &mut teams[i];
            let old = &mut team.players[j].name;
            if conflicts.contains(&(team.id, bare_stripped(&new).to_ascii_lowercase()))
                || conflicts.contains(&(team.id, bare_stripped(old).to_ascii_lowercase()))
            {
                continue;
            }
            if team.is_mine {
                let old_bare_key = bare_stripped(old).to_ascii_lowercase();
                let new_bare = bare_stripped(&new).to_owned();
                mine_bare_changes
                    .entry(old_bare_key.clone())
                    .and_modify(|v| {
                        if v.as_deref() != Some(new_bare.as_str()) {
                            *v = None;
                        }
                    })
                    .or_insert_with(|| Some(new_bare.clone()));
                for nick in roster.iter_mut() {
                    let nick_bare = bare_stripped(nick);
                    if *nick == *old {
                        nick.clone_from(&new);
                    } else if nick_bare.eq_ignore_ascii_case(&old_bare_key) {
                        let trimmed = nick.trim();
                        let prefix = trimmed.strip_suffix(nick_bare).unwrap_or("");
                        *nick = format!("{prefix}{new_bare}");
                    }
                }
            }
            changes.insert((team.id, std::mem::replace(old, new.clone())), new);
        }
        if let Some(nick) = my_nick {
            let my_bare = bare_stripped(nick);
            if let Some(new) = mine_teams
                .iter()
                .find_map(|&tid| changes.get(&(tid, nick.clone())))
            {
                nick.clone_from(new);
            } else if let Some(Some(new_bare)) =
                mine_bare_changes.get(&my_bare.to_ascii_lowercase())
            {
                let trimmed = nick.trim();
                let prefix = trimmed.strip_suffix(my_bare).unwrap_or("");
                *nick = format!("{prefix}{new_bare}");
            } else {
                let present_on_mine = teams.iter().filter(|t| t.is_mine).any(|t| {
                    t.players
                        .iter()
                        .any(|p| bare_stripped(&p.name).eq_ignore_ascii_case(my_bare))
                });
                if !present_on_mine {
                    if let Some(new) = self.corrected(nick, true, true) {
                        let new_bare = bare_stripped(&new).to_ascii_lowercase();
                        let old_bare = my_bare.to_ascii_lowercase();
                        let blocked = mine_teams.iter().any(|&tid| {
                            let new_k = (tid, new_bare.clone());
                            let old_k = (tid, old_bare.clone());
                            conflicts.contains(&new_k) || conflicts.contains(&old_k)
                        });
                        if !blocked {
                            *nick = new;
                        }
                    }
                }
            }
        }
        // Snapshot event occurrence counts (owned keys so we can mutate `events` in place).
        let mut ev_counts: HashMap<(u8, String), usize> = HashMap::new();
        for event in events.iter() {
            if let Some((id, name)) = event.attacker_team.zip(event.attacker_name.as_deref()) {
                *ev_counts.entry((id, name.to_owned())).or_insert(0) += 1;
            }
            *ev_counts
                .entry((event.victim_team, event.victim_name.clone()))
                .or_insert(0) += 1;
        }
        for event in events {
            if let Some((id, name)) = event.attacker_team.zip(event.attacker_name.as_mut()) {
                if let Some(new) = changes.get(&(id, name.clone())) {
                    name.clone_from(new);
                } else {
                    let reps = ev_counts.get(&(id, name.clone())).copied().unwrap_or(0) >= 2;
                    if let Some(new) = self.corrected(name, mine_teams.contains(&id), reps) {
                        let new_k = (id, bare_stripped(&new).to_ascii_lowercase());
                        let old_k = (id, bare_stripped(name).to_ascii_lowercase());
                        let collides = new_k != old_k && occupied.contains(&new_k);
                        if !collides && !conflicts.contains(&new_k) && !conflicts.contains(&old_k) {
                            *name = new;
                        }
                    }
                }
            }
            if let Some(new) = changes.get(&(event.victim_team, event.victim_name.clone())) {
                event.victim_name.clone_from(new);
            } else {
                let id = event.victim_team;
                let reps = ev_counts
                    .get(&(id, event.victim_name.clone()))
                    .copied()
                    .unwrap_or(0)
                    >= 2;
                if let Some(new) =
                    self.corrected(&event.victim_name, mine_teams.contains(&id), reps)
                {
                    let new_k = (id, bare_stripped(&new).to_ascii_lowercase());
                    let old_k = (id, bare_stripped(&event.victim_name).to_ascii_lowercase());
                    let collides = new_k != old_k && occupied.contains(&new_k);
                    if !collides && !conflicts.contains(&new_k) && !conflicts.contains(&old_k) {
                        event.victim_name = new;
                    }
                }
            }
        }
        if let Some(cards) = recent {
            for team in cards {
                for p in &mut team.players {
                    if let Some(new) = changes.get(&(team.id, p.name.clone())) {
                        p.name.clone_from(new);
                    }
                }
            }
        }
    }
}

// Re-read under an exclusive writer lock so a manual edit made during import
// is preserved, including comments and aliases. Only append validated names.
pub fn append(dir: &Path, names: &[String]) -> io::Result<usize> {
    ensure_files(dir)?;
    let mut file = OpenOptions::new()
        .read(true)
        .append(true)
        .share_mode(1)
        .open(dir.join(FILES[0].0))?;
    let mut existing = String::new();
    file.read_to_string(&mut existing)?;
    let manual = Index::parse(&existing);
    let mut seen: HashSet<_> = manual
        .names
        .keys()
        .chain(manual.aliases.keys())
        .cloned()
        .collect();
    seen.extend(
        lines(&existing)
            .map(|row| bare(row.split('=').next().unwrap_or_default()).to_ascii_lowercase()),
    );
    // A scheduled import may have completed while a manual preview was open.
    if let Ok(auto) = AutoNames::load(dir) {
        seen.extend(auto.names.into_iter().map(|(name, _)| name.to_ascii_lowercase()));
    }
    let mut added = 0;
    let mut buf = String::new();
    for name in names {
        if valid(name) && seen.insert(name.to_ascii_lowercase()) {
            if added == 0 && !existing.is_empty() && !existing.ends_with('\n') {
                buf.push_str("\r\n");
            }
            buf.push_str(name);
            buf.push_str("\r\n");
            added += 1;
        }
    }
    file.write_all(buf.as_bytes())?;
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_keeps_recent_unique_players_and_respects_manual_rules() {
        let manual = Index::parse("[AB] CedarFox = CedarF0x");
        let mut state = AutoNames::default();
        state.merge(&manual, (0..10_000).map(|i| (format!("Pilot{i}"), i)));
        let incoming = [("PILOT0", 10_010), ("Pilot0", 2), ("CedarF0x", 10_003),
            ("cedarfox", 10_004), ("BlueFinch", 10_005), ("bluefinch", 10_001)];
        assert_eq!(state.merge(&manual, incoming.into_iter().map(|(n, t)| (n.to_owned(), t))), 1);
        assert_eq!(state.names.len(), 10_000);
        assert_eq!(state.names[0], ("PILOT0".into(), 10_010));
        assert_eq!(state.names[1], ("BlueFinch".into(), 10_005));
        assert_eq!(state.names.last().unwrap().0, "Pilot2");
    }

    #[test]
    fn existing_lists_survive_create_and_independent_imports() {
        let dir = std::env::temp_dir().join(format!(
            "matchlog-lists-{}-{}",
            std::process::id(),
            crate::match_store::now_unix_secs()
        ));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("nicknames.txt");
        let manual = "\u{feff}# notes\n[XY] CedarFox = CedarF0x";
        fs::write(&path, manual).unwrap();
        let initial = Lists::load(&dir).unwrap();
        assert_eq!(initial.info()["counts"], serde_json::json!([1, 0, 0]));
        fs::write(dir.join("watchlist.txt"), "[XYZ] RedFox\nredfox\n# note").unwrap();
        let imported = vec![
            "CedarFox".into(),
            "BirchTree".into(),
            "birchtree".into(),
            "bad\nline".into(),
        ];
        assert_eq!(append(&dir, &imported).unwrap(), 1);
        assert_eq!(append(&dir, &imported).unwrap(), 0);
        assert!(fs::read_to_string(path).unwrap().starts_with(manual));
        let lists = Lists::load(&dir).unwrap();
        assert_eq!(lists.info()["counts"], serde_json::json!([2, 0, 1]));
        assert_eq!(
            lists.corrected("[AB] CedarF0x", false, false).as_deref(),
            Some("[AB] CedarFox")
        );
        for (file, _) in FILES {
            fs::remove_file(dir.join(file)).unwrap();
        }
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn aliases_and_shapes_do_not_recruit_players_or_force_ties() {
        let lists = Lists {
            dictionary: Index::parse("MossTree\nLightFox = Unknown\nL1ghtFox = Unknown"),
            mates: Index::parse("BluePine = BluePinc"),
            ..Default::default()
        };
        assert_eq!(lists.corrected("BluePinc", false, true), None);
        assert_eq!(
            lists.corrected("BluePinc", true, false).as_deref(),
            Some("BluePine")
        );
        assert_eq!(lists.corrected("M0ssTree", false, false), None);
        assert_eq!(
            lists.corrected("M0ssTree", false, true).as_deref(),
            Some("MossTree")
        );
        for name in ["Unknown", "LlghtFox", "L1ghtFox", "Player#1"] {
            assert_eq!(lists.corrected(name, false, true), None);
        }
    }

    #[test]
    fn ambiguous_alias_blocks_fuzzy_fallback() {
        let lists = Lists {
            dictionary: Index::parse(
                "Forest123 = Forest124, ForestI23\nWillow456 = Forest124, ForestI23",
            ),
            ..Default::default()
        };
        assert_eq!(lists.corrected("[AB] Forest124", false, true), None);
        assert_eq!(lists.corrected("[AB|Forest124", false, true), None);
        assert_eq!(lists.corrected("[ABlForestI23", false, true), None);
    }

    #[test]
    fn fuzzy_margin_includes_runner_up_beyond_cutoff() {
        let mut lists = Lists {
            dictionary: Index::parse("PineAB\nPincAX"),
            ..Default::default()
        };
        // Distances 2 and 3. Only the first is eligible, but the gap is too small.
        assert_eq!(lists.corrected("PineAZ", false, true), None);
        lists.dictionary = Index::parse("PincAX");
        assert_eq!(lists.corrected("PineAZ", false, true), None);
        lists.dictionary = Index::parse("PineAB");
        assert_eq!(lists.corrected("PineAZ", false, true).as_deref(), Some("PineAB"));
    }

    #[test]
    fn damaged_clan_bracket_respects_conflicting_dictionaries() {
        let lists = Lists {
            dictionary: Index::parse("CedarFly"),
            mates: Index::parse("CedarF1y"),
            ..Default::default()
        };
        assert_eq!(lists.corrected("[ZZlCedarFly", true, true), None);
        assert_eq!(
            lists.corrected("[ZZlCedarFly", false, true).as_deref(),
            Some("[ZZ] CedarFly")
        );
    }

    #[test]
    fn ocr_fuzzy_dictionary_fixes_real_glitches_and_rejects_ambiguous_or_strangers() {
        let lists = Lists {
            dictionary: Index::parse(
                "Koezyocob_00795\ncgmkvce\nURGFEOTY\nFgxkyxjvon_\nPjcyyy234\nAlphaOne\nAlphaEne\nSflrvo12",
            ),
            mates: Index::parse("DFKGbjtjo\nBjZiJ5"),
            ..Default::default()
        };
        // Non-optical OCR pairs (C<->0, S<->5, q<->g, v<->y) fixed safely
        assert_eq!(
            lists.corrected("[CHR] Koezyocob_C079S", false, false).as_deref(),
            Some("[CHR] Koezyocob_00795")
        );
        assert_eq!(
            lists.corrected("[ORDA] cqmkvce", false, true).as_deref(),
            Some("[ORDA] cgmkvce")
        );
        assert_eq!(
            lists.corrected("Fqxkyxjvon", false, false).as_deref(),
            Some("Fgxkyxjvon_")
        );
        assert_eq!(
            lists.corrected("Pjcvvy234", false, true).as_deref(),
            Some("Pjcyyy234")
        );
        // Damaged glued closing bracket '[14651URGFEOTY' recovers '[1465] URGFEOTY'
        assert_eq!(
            lists.corrected("[14651URGFEOTY", false, true).as_deref(),
            Some("[1465] URGFEOTY")
        );
        // Own-squad mates work even at len 6 without repeats
        assert_eq!(
            lists.corrected("[KPLI] BjZiJS", true, false).as_deref(),
            Some("[KPLI] BjZiJ5")
        );
        // Out-of-vocabulary stranger must NOT be rewritten
        assert_eq!(lists.corrected("RandomStranger99", false, true), None);
        assert_eq!(lists.corrected("Sflrvo13", false, true), None);
        // Ambiguous close pair (AlphaOne vs AlphaEne: 'c' is OCR-compat with both 'o' and 'e')
        assert_eq!(lists.corrected("AlphaCne", false, true), None);
    }

    #[test]
    fn damaged_clan_alias_resolves_and_apply_guards_old_name_conflicts() {
        let lists = Lists {
            dictionary: Index::parse("CedarFox = CedarF0x\nPineOne = ShortA\nTwinOne = DupAlias\nTwinTwo = DupAlias"),
            ..Default::default()
        };
        assert_eq!(lists.corrected("[AB|ShortA", false, false).as_deref(), Some("[AB] PineOne"));
        assert_eq!(lists.corrected("[ABlCedarF0x", false, true).as_deref(), Some("[AB] CedarFox"));
        assert_eq!(lists.corrected("[AB|DupAlias", false, true), None);

        // Player A ("AlphaAlias" -> "AlphaReal") collides via its old name with Player B ("AlphaWrong" -> "AlphaAlias"):
        // conflicts contains old ("alphaalias") but NOT new ("alphareal"). Neither teams nor events may rewrite A.
        let conflict_lists = Lists {
            dictionary: Index::parse("AlphaReal = AlphaAlias\nAlphaAlias = AlphaWrong"),
            ..Default::default()
        };
        let mut teams = vec![TeamCard {
            id: 5,
            is_mine: false,
            dead_count: 0,
            knocked_count: 0,
            estimated_alive: 2,
            unknown_slots: 0,
            confirmed_unknown_alive: false,
            total_kills: 1,
            category: "alive".into(),
            last_activity_ms: 1000,
            players: vec![
                crate::tracker::PlayerCard {
                    name: "AlphaAlias".into(),
                    status: "alive".into(),
                    kills: 1,
                    knocks: 0,
                    weapon: None,
                    knocked_secs: None,
                },
                crate::tracker::PlayerCard {
                    name: "AlphaWrong".into(),
                    status: "alive".into(),
                    kills: 0,
                    knocks: 0,
                    weapon: None,
                    knocked_secs: None,
                },
            ],
        }];
        let mut events = vec![MatchEvent {
            id: 1,
            ts_label: "00:01".into(),
            at_ms: 1000,
            last_seen_ms: Some(1000),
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
            attacker_team: Some(5),
            attacker_name: Some("AlphaAlias".into()),
            victim_team: 9,
            victim_name: "EnemyOne".into(),
            action: "kill".into(),
            headshot: false,
            weapon_name: Some("M416".into()),
            weapon_icon: None,
            is_own_team: false,
            is_wipe_credit: false,
        }];
        conflict_lists.apply(&mut teams, &mut events, &mut [], None);
        assert_eq!(teams[0].players[0].name, "AlphaAlias");
        assert_eq!(events[0].attacker_name.as_deref(), Some("AlphaAlias"));
    }

    #[test]
    fn auto_names_bom_names_before_aliases_and_stuttered_margin() {
        // 1) AutoNames::load tolerates UTF-8 BOM
        let dir = std::env::temp_dir().join(format!("pubg_matchlog_bom_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(AUTO_FILE),
            "\u{FEFF}{\"player\":\"Hero\",\"last_sync\":100,\"processed\":[],\"names\":[[\"Alpha\",100]]}",
        )
        .unwrap();
        let loaded = AutoNames::load(&dir).unwrap();
        assert_eq!(loaded.player, "Hero");
        assert_eq!(loaded.names.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);

        // 2) Exact canonical name beats alias on damaged clan bracket
        let lists = Lists {
            dictionary: Index::parse("CedarFox\nOtherNick = CedarFox"),
            ..Default::default()
        };
        assert_eq!(
            lists.corrected("[AB|CedarFox", false, true).as_deref(),
            Some("[AB] CedarFox")
        );

        // 3) Stuttered runner-up at len + (max_d + 1) blocks ambiguous fuzzy match
        let wide = Lists {
            dictionary: Index::parse("Koezyocob\nKoezyoccoobb"),
            ..Default::default()
        };
        assert_eq!(wide.corrected("Koezyocoob", false, true), None);

        // 4) apply_with_my_nick matches own-team conflicts/repeats and corrects when no own card exists yet
        let my_lists = Lists {
            mates: Index::parse("Koezyocob_00795"),
            ..Default::default()
        };
        let mut my_nick = Some("Koezyocob_C079S".to_string());
        my_lists.apply_with_my_nick(&mut [], &mut [], &mut [], None, my_nick.as_mut());
        assert_eq!(my_nick.as_deref(), Some("Koezyocob_00795"));

        // Single-occurrence 7-char dictionary entry (not mates) keeps my_nick aligned with team card
        let single_lists = Lists {
            dictionary: Index::parse("cgmkvce"),
            ..Default::default()
        };
        let mut own_teams = vec![TeamCard {
            id: 4,
            is_mine: true,
            players: vec![crate::tracker::PlayerCard {
                name: "cqmkvce".into(),
                status: "alive".into(),
                kills: 1,
                knocks: 0,
                weapon: None,
                knocked_secs: None,
            }],
            total_kills: 1,
            last_activity_ms: 1000,
            knocked_count: 0,
            dead_count: 0,
            estimated_alive: 1,
            unknown_slots: 0,
            confirmed_unknown_alive: false,
            category: "alive".into(),
        }];
        let mut single_my = Some("cqmkvce".to_string());
        single_lists.apply_with_my_nick(
            &mut own_teams,
            &mut [],
            &mut [],
            None,
            single_my.as_mut(),
        );
        assert_eq!(own_teams[0].players[0].name, "cqmkvce");
        assert_eq!(single_my.as_deref(), Some("cqmkvce"));

        // Bare my_nick matches clan-tagged own team card in both directions (corrects & preserves)
        let mut clan_team = vec![TeamCard {
            id: 4,
            is_mine: true,
            players: vec![crate::tracker::PlayerCard {
                name: "[CLN] Koezyocob_C079S".into(),
                status: "alive".into(),
                kills: 1,
                knocks: 0,
                weapon: None,
                knocked_secs: None,
            }],
            total_kills: 1,
            last_activity_ms: 1000,
            knocked_count: 0,
            dead_count: 0,
            estimated_alive: 1,
            unknown_slots: 0,
            confirmed_unknown_alive: false,
            category: "alive".into(),
        }];
        let mut bare_my = Some("Koezyocob_C079S".to_string());
        my_lists.apply_with_my_nick(&mut clan_team, &mut [], &mut [], None, bare_my.as_mut());
        assert_eq!(clan_team[0].players[0].name, "[CLN] Koezyocob_00795");
        assert_eq!(bare_my.as_deref(), Some("Koezyocob_00795"));

        let mut clan_single = vec![TeamCard {
            id: 4,
            is_mine: true,
            players: vec![crate::tracker::PlayerCard {
                name: "[CLN] cqmkvce".into(),
                status: "alive".into(),
                kills: 1,
                knocks: 0,
                weapon: None,
                knocked_secs: None,
            }],
            total_kills: 1,
            last_activity_ms: 1000,
            knocked_count: 0,
            dead_count: 0,
            estimated_alive: 1,
            unknown_slots: 0,
            confirmed_unknown_alive: false,
            category: "alive".into(),
        }];
        let mut bare_single = Some("cqmkvce".to_string());
        single_lists.apply_with_my_nick(
            &mut clan_single,
            &mut [],
            &mut [],
            None,
            bare_single.as_mut(),
        );
        assert_eq!(clan_single[0].players[0].name, "[CLN] cqmkvce");
        assert_eq!(bare_single.as_deref(), Some("cqmkvce"));

        // 4c) my_nick converges when own team card already holds the canonical spelling, and damaged clan brackets stay synced
        let mut already_canon = vec![TeamCard {
            id: 4,
            is_mine: true,
            players: vec![crate::tracker::PlayerCard {
                name: "[CLN] Koezyocob_00795".into(),
                status: "alive".into(),
                kills: 1,
                knocks: 0,
                weapon: None,
                knocked_secs: None,
            }],
            total_kills: 1,
            last_activity_ms: 1000,
            knocked_count: 0,
            dead_count: 0,
            estimated_alive: 1,
            unknown_slots: 0,
            confirmed_unknown_alive: false,
            category: "alive".into(),
        }];
        let mut noisy_my = Some("Koezyocob_C079S".to_string());
        my_lists.apply_with_my_nick(&mut already_canon, &mut [], &mut [], None, noisy_my.as_mut());
        assert_eq!(noisy_my.as_deref(), Some("Koezyocob_00795"));

        let mut damaged_clan = vec![TeamCard {
            id: 4,
            is_mine: true,
            players: vec![crate::tracker::PlayerCard {
                name: "[CLN|Koezyocob_C079S".into(),
                status: "alive".into(),
                kills: 1,
                knocks: 0,
                weapon: None,
                knocked_secs: None,
            }],
            total_kills: 1,
            last_activity_ms: 1000,
            knocked_count: 0,
            dead_count: 0,
            estimated_alive: 1,
            unknown_slots: 0,
            confirmed_unknown_alive: false,
            category: "alive".into(),
        }];
        let mut damaged_roster = vec!["Koezyocob_C079S".to_string()];
        let mut damaged_my = Some("Koezyocob_C079S".to_string());
        my_lists.apply_with_my_nick(
            &mut damaged_clan,
            &mut [],
            &mut damaged_roster,
            None,
            damaged_my.as_mut(),
        );
        assert_eq!(damaged_clan[0].players[0].name, "[CLN] Koezyocob_00795");
        assert_eq!(damaged_roster, vec!["Koezyocob_00795".to_string()]);
        assert_eq!(damaged_my.as_deref(), Some("Koezyocob_00795"));

        let mut damaged_single = vec![TeamCard {
            id: 4,
            is_mine: true,
            players: vec![crate::tracker::PlayerCard {
                name: "(CLN) cqmkvce".into(),
                status: "alive".into(),
                kills: 1,
                knocks: 0,
                weapon: None,
                knocked_secs: None,
            }],
            total_kills: 1,
            last_activity_ms: 1000,
            knocked_count: 0,
            dead_count: 0,
            estimated_alive: 1,
            unknown_slots: 0,
            confirmed_unknown_alive: false,
            category: "alive".into(),
        }];
        let mut damaged_single_my = Some("cqmkvce".to_string());
        single_lists.apply_with_my_nick(
            &mut damaged_single,
            &mut [],
            &mut [],
            None,
            damaged_single_my.as_mut(),
        );
        assert_eq!(damaged_single[0].players[0].name, "(CLN) cqmkvce");
        assert_eq!(damaged_single_my.as_deref(), Some("cqmkvce"));

        // 4d) events fallback loop uses bare_stripped consistently for occupied & conflicts
        let ev_lists = Lists {
            dictionary: Index::parse("CedarFox\nMossTre"),
            ..Default::default()
        };
        let make_ev = |vic_team: u8, vic_name: &str| MatchEvent {
            id: 1,
            ts_label: "00:01".into(),
            at_ms: 1000,
            last_seen_ms: Some(1000),
            attacker_width_px: 0,
            victim_width_px: 0,
            consensus_locked: false,
            restored: false,
            weapon_score: 0.9,
            weapon_hits: 2,
            confirmed_player_attack: true,
            seen_with_death: false,
            victim_team_votes: Vec::new(),
            attacker_team_votes: vec![(1, 2)],
            attacker_team: Some(1),
            attacker_name: Some("OtherOne".into()),
            victim_team: vic_team,
            victim_name: vic_name.into(),
            action: "kill".into(),
            headshot: false,
            weapon_name: Some("M416".into()),
            weapon_icon: None,
            is_own_team: false,
            is_wipe_credit: false,
        };
        let mut t_cedar = vec![TeamCard {
            id: 5,
            is_mine: false,
            players: vec![crate::tracker::PlayerCard {
                name: "[CLN] CedarFox".into(),
                status: "dead".into(),
                kills: 0,
                knocks: 0,
                weapon: None,
                knocked_secs: None,
            }],
            total_kills: 0,
            last_activity_ms: 1000,
            knocked_count: 0,
            dead_count: 1,
            estimated_alive: 0,
            unknown_slots: 0,
            confirmed_unknown_alive: false,
            category: "wiped".into(),
        }];
        let mut ev_cedar = vec![make_ev(5, "[CLN|CedarFox"), make_ev(5, "[CLN] | CedarFox")];
        ev_lists.apply(&mut t_cedar, &mut ev_cedar, &mut [], None);
        assert_eq!(ev_cedar[0].victim_name, "[CLN] CedarFox");
        assert_eq!(ev_cedar[1].victim_name, "[CLN] CedarFox");

        let mut t_conflict = vec![TeamCard {
            id: 5,
            is_mine: false,
            players: vec![
                crate::tracker::PlayerCard {
                    name: "[CLN] M0ssTre".into(),
                    status: "alive".into(),
                    kills: 0,
                    knocks: 0,
                    weapon: None,
                    knocked_secs: None,
                },
                crate::tracker::PlayerCard {
                    name: "M0ssTre".into(),
                    status: "alive".into(),
                    kills: 0,
                    knocks: 0,
                    weapon: None,
                    knocked_secs: None,
                },
            ],
            total_kills: 0,
            last_activity_ms: 1000,
            knocked_count: 0,
            dead_count: 0,
            estimated_alive: 2,
            unknown_slots: 0,
            confirmed_unknown_alive: false,
            category: "alive".into(),
        }];
        let mut ev_conflict = vec![make_ev(5, "[CLN|M0ssTre"), make_ev(5, "[CLN|M0ssTre")];
        ev_lists.apply(&mut t_conflict, &mut ev_conflict, &mut [], None);
        assert_eq!(ev_conflict[0].victim_name, "[CLN|M0ssTre");

        // 5) Corrupt nicknames.auto.json still lets Lists::load_with_prev apply fresh manual edits without transient loop
        let qdir = std::env::temp_dir().join(format!("pubg_matchlog_autoq_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&qdir);
        std::fs::create_dir_all(&qdir).unwrap();
        std::fs::write(qdir.join(AUTO_FILE), "{broken").unwrap();
        std::fs::write(qdir.join(FILES[0].0), "ManualHero\n").unwrap();
        let loaded = Lists::load_with_prev(&qdir, None).unwrap();
        assert!(!loaded.has_transient_auto_error());
        assert!(loaded.info()["auto_error"].as_bool().unwrap());
        assert_eq!(loaded.corrected("Manua1Hero", false, true).as_deref(), Some("ManualHero"));
        let recovered = AutoNames::load_or_quarantine(&qdir).unwrap();
        assert!(recovered.names.is_empty());
        assert!(qdir.join(format!("{AUTO_FILE}.corrupt")).is_file());
        let _ = std::fs::remove_dir_all(&qdir);
    }
}
