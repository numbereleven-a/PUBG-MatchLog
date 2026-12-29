use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::ffi::c_void;
use std::path::Path;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::Networking::WinHttp::*;
use windows::Win32::System::Time::SystemTimeToFileTime;

use crate::match_store::{atomic_write_json, load_all_matches, now_unix_secs, MatchRecord};
use crate::nicknames::{bare, valid, AutoNames, Index, Lists, AUTO_FILE, FILES};

type ApiResult<T> = Result<T, &'static str>;

struct Handle(*mut c_void);
impl Handle {
    fn new(raw: *mut c_void) -> ApiResult<Self> {
        if raw.is_null() {
            Err("apiNetwork")
        } else {
            Ok(Self(raw))
        }
    }
}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

const MAX_MATCHES_PER_RUN: usize = 200;

// One synchronous WinHTTP connection on a dedicated thread, no redirects,
// cookies, credential persistence, response bodies or headers in logs.
fn request(conn: &Handle, path: &str, key: Option<&str>, cancelled: &AtomicBool) -> ApiResult<Value> {
    if cancelled.load(Ordering::Relaxed) {
        return Err("apiCancelled");
    }
    let path = HSTRING::from(path);
    let mut headers = "Accept: application/vnd.api+json\r\n".to_string();
    if let Some(key) = key {
        headers.push_str("Authorization: Bearer ");
        headers.push_str(key);
        headers.push_str("\r\n");
    }
    let headers: Vec<u16> = headers.encode_utf16().collect();
    let mut data = Vec::new();
    let network = |_| "apiNetwork";
    unsafe {
        let req = Handle::new(WinHttpOpenRequest(
            conn.0,
            w!("GET"),
            &path,
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ))?;
        let flags = (WINHTTP_DISABLE_REDIRECTS | WINHTTP_DISABLE_COOKIES).to_ne_bytes();
        WinHttpSetOption(Some(req.0), WINHTTP_OPTION_DISABLE_FEATURE, Some(&flags)).map_err(network)?;
        WinHttpSetOption(
            Some(req.0),
            WINHTTP_OPTION_DECOMPRESSION,
            Some(&WINHTTP_DECOMPRESSION_FLAG_GZIP.to_ne_bytes()),
        )
        .map_err(network)?;
        WinHttpSendRequest(req.0, Some(&headers), None, 0, 0, 0).map_err(network)?;
        WinHttpReceiveResponse(req.0, null_mut()).map_err(network)?;
        let mut status = 0u32;
        let mut size = 4;
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status as *mut u32).cast()),
            &mut size,
            null_mut(),
        )
        .map_err(network)?;
        match status {
            200 => (),
            401 | 403 => return Err("apiAuth"),
            404 => return Err("apiMissing"),
            429 => return Err("apiLimit"),
            _ => return Err("apiNetwork"),
        }
        let mut buf = [0u8; 16384];
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return Err("apiCancelled");
            }
            if Instant::now() >= deadline {
                return Err("apiNetwork");
            }
            let mut n = 0;
            WinHttpReadData(req.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut n).map_err(network)?;
            if n == 0 {
                break;
            }
            if data.len() + n as usize > 4 * 1024 * 1024 {
                return Err("apiInvalid");
            }
            data.extend_from_slice(&buf[..n as usize]);
        }
    }
    serde_json::from_slice(&data).map_err(|_| "apiInvalid")
}

fn timestamp(s: &str) -> Option<u64> {
    let (date, time) = s.split_once('T')?;
    let time = time.strip_suffix('Z').or_else(|| time.strip_suffix("+00:00"))?;
    let mut d = date.split('-');
    let mut t = time.split('.').next()?.split(':');
    let utc = SYSTEMTIME {
        wYear: d.next()?.parse().ok()?,
        wMonth: d.next()?.parse().ok()?,
        wDay: d.next()?.parse().ok()?,
        wHour: t.next()?.parse().ok()?,
        wMinute: t.next()?.parse().ok()?,
        wSecond: t.next()?.parse().ok()?,
        ..Default::default()
    };
    let mut ft = FILETIME::default();
    unsafe {
        SystemTimeToFileTime(&utc, &mut ft).ok()?;
    }
    let ticks = ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
    (ticks / 10_000_000).checked_sub(11_644_473_600)
}

fn match_ids(player: &Value, nick: &str) -> ApiResult<Vec<String>> {
    let players = player["data"].as_array().ok_or("apiInvalid")?;
    let player = players
        .iter()
        .find(|p| {
            p["attributes"]["name"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(nick))
        })
        .ok_or("apiMissing")?;
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for m in player["relationships"]["matches"]["data"]
        .as_array()
        .ok_or("apiInvalid")?
    {
        let id = m["id"].as_str().ok_or("apiInvalid")?;
        if id.is_empty() || id.len() > 100 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err("apiInvalid");
        }
        if seen.insert(id) {
            ids.push(id.to_owned());
            if ids.len() >= MAX_MATCHES_PER_RUN {
                break;
            }
        }
    }
    Ok(ids)
}

struct Game {
    start: u64,
    names: BTreeMap<String, String>,
    bots: HashSet<String>,
}

fn game(value: &Value, cutoff: u64) -> ApiResult<Option<Game>> {
    let start = value["data"]["attributes"]["createdAt"]
        .as_str()
        .and_then(timestamp)
        .ok_or("apiInvalid")?;
    if start < cutoff {
        return Ok(None);
    }
    let mut names = BTreeMap::new();
    let mut bots = HashSet::new();
    for p in value["included"].as_array().ok_or("apiInvalid")? {
        if p["type"] != "participant" {
            continue;
        }
        let stats = &p["attributes"]["stats"];
        if let Some(name) = stats["name"].as_str().filter(|s| valid(s)) {
            if stats["playerId"].as_str().is_some_and(|id| id.starts_with("ai.")) {
                bots.insert(name.to_ascii_lowercase());
            }
            names.insert(name.to_ascii_lowercase(), name.to_owned());
        }
    }
    if names.is_empty() {
        return Err("apiInvalid");
    }
    Ok(Some(Game { start, names, bots }))
}

#[derive(Default, serde::Serialize)]
struct Comparison {
    games: usize,
    skipped: usize,
    checked: usize,
    before: usize,
    after: usize,
    helped: usize,
    harmed: usize,
    unknown: usize,
    examples: Vec<(String, String, String, String)>,
}

// The short screen watermark is not the API match UUID. Use independent evidence,
// never the imported dictionary, to identify one completed game unambiguously.
fn compare(records: &[MatchRecord], games: &[Game], lists: &Lists, cutoff: u64) -> Comparison {
    let mut result = Comparison::default();
    let mut pairs = BTreeMap::<usize, Vec<&MatchRecord>>::new();
    for rec in records
        .iter()
        .filter(|r| r.started_at_unix >= cutoff && !r.events.is_empty())
    {
        result.skipped += 1;
        let observed: HashSet<_> = rec
            .teams
            .iter()
            .flat_map(|t| &t.players)
            .map(|p| bare(&p.name).to_ascii_lowercase())
            .filter(|n| valid(n))
            .collect();
        if observed.len() < 3 {
            continue;
        }
        let candidates: Vec<_> = games
            .iter()
            .enumerate()
            .filter(|(_, g)| {
                if g.start.abs_diff(rec.started_at_unix) > 900 {
                    return false;
                }
                let common = observed.iter().filter(|n| g.names.contains_key(*n)).count();
                common >= 3 && common * 2 >= observed.len()
            })
            .collect();
        if let [(i, _)] = candidates.as_slice() {
            pairs.entry(*i).or_default().push(rec);
        }
    }
    for (i, matches) in pairs {
        let [rec] = matches.as_slice() else { continue };
        result.games += 1;
        result.skipped -= 1;
        let names = &games[i].names;
        let mut teams = rec.teams.clone();
        lists.apply(&mut teams, &mut rec.events.clone(), &mut [], None);
        for (original, corrected) in rec.teams.iter().zip(&teams) {
            for (p, q) in original.players.iter().zip(&corrected.players) {
                if p.name.starts_with("Player#") {
                    result.unknown += 1;
                    continue;
                }
                let name = bare(&p.name);
                let before = names.contains_key(&name.to_ascii_lowercase());
                let after = names.contains_key(&bare(&q.name).to_ascii_lowercase());
                result.checked += 1;
                result.before += before as usize;
                result.after += after as usize;
                result.helped += (!before && after) as usize;
                result.harmed += (before && !after) as usize;
                if before && after || result.examples.len() >= 30 {
                    continue;
                }
                let mut options = names.values().filter(|s| {
                    name.len() >= 5
                        && name.len().abs_diff(s.len()) <= 2
                        && crate::tracker::ocr_weighted_distance(
                            &crate::tracker::normalize_nick_core(name),
                            &crate::tracker::normalize_nick_core(s),
                        ) <= 2
                });
                let suggestion = match (options.next(), options.next()) {
                    (Some(s), None) => s.clone(),
                    _ => String::new(),
                };
                result
                    .examples
                    .push((rec.match_id.clone(), p.name.clone(), q.name.clone(), suggestion));
            }
        }
    }
    result
}

#[derive(Debug)]
pub struct Import {
    pub names: Vec<String>,
    pub report: Value,
}

fn validate_api_key(raw: &str, err: &'static str) -> ApiResult<String> {
    let key = raw.trim_start_matches('\u{feff}').trim();
    if key.is_empty() || key.len() > 4096 || !key.bytes().all(|c| c.is_ascii_graphic()) {
        return Err(err);
    }
    Ok(key.to_owned())
}

pub fn read_key_in_dir(base_dir: &Path, file: &str) -> ApiResult<String> {
    let file = file.trim();
    if file.is_empty() {
        let env_val = std::env::var("PUBG_API_KEY").map_err(|_| "apiKeySource")?;
        return validate_api_key(&env_val, "apiKeySource");
    }
    let path = {
        let p = Path::new(file);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            base_dir.join(p)
        }
    };
    use std::io::Read;
    let f = std::fs::File::open(path).map_err(|_| "apiKeySource")?;
    if !f.metadata().map(|m| m.is_file()).unwrap_or(false) {
        return Err("apiKeySource");
    }
    let mut text = String::new();
    f.take(4105)
        .read_to_string(&mut text)
        .map_err(|_| "apiKeySource")?;
    if text.len() >= 4105 {
        return Err("apiKeySource");
    }
    validate_api_key(&text, "apiKeySource")
}

struct History {
    games: Vec<Game>,
    processed: HashSet<String>,
    skipped: usize,
    cutoff: u64,
}

fn history(
    nick: &str,
    key: &str,
    days: u32,
    known: &HashSet<String>,
    cancelled: &AtomicBool,
    progress: impl Fn(usize, usize),
) -> ApiResult<History> {
    let nick = bare(nick);
    if !valid(nick) || !(1..=14).contains(&days) {
        return Err("apiInput");
    }
    let key = validate_api_key(key, "apiAuth")?;
    if cancelled.load(Ordering::Relaxed) {
        return Err("apiCancelled");
    }
    let session = Handle::new(unsafe {
        WinHttpOpen(
            w!("PUBG-MatchLog"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    })?;
    unsafe {
        WinHttpSetTimeouts(session.0, 5000, 5000, 8000, 12000).map_err(|_| "apiNetwork")?;
        // Enforce TLS 1.2+ explicitly instead of relying on OS registry defaults.
        let tls12_13 =
            (WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2 | WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_3).to_ne_bytes();
        if WinHttpSetOption(Some(session.0), WINHTTP_OPTION_SECURE_PROTOCOLS, Some(&tls12_13))
            .is_err()
        {
            let tls12 = WINHTTP_FLAG_SECURE_PROTOCOL_TLS1_2.to_ne_bytes();
            let _ = WinHttpSetOption(Some(session.0), WINHTTP_OPTION_SECURE_PROTOCOLS, Some(&tls12));
        }
    }
    let conn = Handle::new(unsafe { WinHttpConnect(session.0, w!("api.pubg.com"), 443, 0) })?;
    let player = request(
        &conn,
        &format!("/shards/steam/players?filter%5BplayerNames%5D={nick}"),
        Some(&key),
        cancelled,
    )?;
    let ids = match_ids(&player, nick)?;
    let cutoff = now_unix_secs().saturating_sub(u64::from(days) * 86400);
    load_matches(ids, known, cutoff, cancelled, progress, |id| {
        request(&conn, &format!("/shards/steam/matches/{id}"), None, cancelled)
    })
}

fn load_matches(
    mut ids: Vec<String>,
    known: &HashSet<String>,
    cutoff: u64,
    cancelled: &AtomicBool,
    progress: impl Fn(usize, usize),
    mut load: impl FnMut(&str) -> ApiResult<Value>,
) -> ApiResult<History> {
    // Keep only successful IDs still present in this player's API history.
    let mut processed = HashSet::new();
    ids.retain(|id| {
        if known.contains(id) {
            processed.insert(id.clone());
            false
        } else {
            true
        }
    });
    let mut games = Vec::new();
    let mut succeeded = 0usize;
    let mut skipped = 0usize;
    let mut consecutive_network_errs = 0usize;
    let mut failure = "apiMissing";
    for (i, id) in ids.iter().enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            return Err("apiCancelled");
        }
        progress(i, ids.len());
        let res = load(id).and_then(|v| game(&v, cutoff));
        match res {
            Ok(result) => {
                succeeded += 1;
                consecutive_network_errs = 0;
                processed.insert(id.clone());
                games.extend(result);
            }
            Err(e @ ("apiAuth" | "apiLimit" | "apiCancelled")) => return Err(e),
            Err(e) => {
                skipped += 1;
                // A stale match cannot mask a failed download earlier in the batch.
                if e != "apiMissing" {
                    failure = e;
                }
                if e == "apiNetwork" {
                    consecutive_network_errs += 1;
                    if consecutive_network_errs >= 3 {
                        skipped += ids.len().saturating_sub(i + 1);
                        break;
                    }
                } else {
                    consecutive_network_errs = 0;
                }
            }
        }
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err("apiCancelled");
    }
    if succeeded == 0 && skipped > 0 && (processed.is_empty() || failure != "apiMissing") {
        return Err(failure);
    }
    progress(ids.len(), ids.len());
    Ok(History { games, processed, skipped, cutoff })
}

pub fn fetch(
    nick: &str,
    key: &str,
    days: u32,
    lists: &Lists,
    archive: Option<&Path>,
    cancelled: &AtomicBool,
    progress: impl Fn(usize, usize),
) -> ApiResult<Import> {
    let History { games, skipped, cutoff, .. } = history(nick, key, days, &HashSet::new(), cancelled, progress)?;
    let all: BTreeMap<_, _> = games
        .iter()
        .flat_map(|g| g.names.iter().filter(|(k, _)| !g.bots.contains(*k)))
        .collect();
    let names: Vec<_> = all
        .values()
        .filter(|s| !lists.dictionary.contains_or_alias(s))
        .map(|s| s.to_string())
        .collect();
    let comparison = archive
        .filter(|_| !games.is_empty())
        .map(|dir| compare(&load_all_matches(dir), &games, lists, cutoff));
    let report = json!({"kind":"result", "games":games.len(), "skipped":skipped, "found":all.len(),
        "new":names.len(), "comparison":comparison});
    Ok(Import { names, report })
}

pub const SYNC_INTERVAL: u64 = 3600;

impl AutoNames {
    pub fn next_sync(&self, player: &str, now: u64) -> u64 {
        if self.player.eq_ignore_ascii_case(player) && self.last_sync <= now {
            self.last_sync + SYNC_INTERVAL
        } else {
            0
        }
    }
}

pub fn sync(dir: &Path, player: &str, file: &str, cancelled: &AtomicBool) -> ApiResult<Value> {
    crate::nicknames::ensure_files(dir).map_err(|_| "listError")?;
    let mut state = AutoNames::load_or_quarantine(dir).map_err(|_| "autoFileError")?;
    if !state.player.eq_ignore_ascii_case(player) {
        state.processed.clear();
    }
    let key = read_key_in_dir(dir, file)?;
    let recent = history(player, &key, 14, &state.processed, cancelled, |_, _| {})?;
    save_sync(dir, player, state, recent, cancelled)
}

fn save_sync(dir: &Path, player: &str, mut state: AutoNames, recent: History, cancelled: &AtomicBool) -> ApiResult<Value> {
    let manual = match std::fs::read_to_string(dir.join(FILES[0].0)) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(_) => return Err("listError"),
    };
    let incoming = recent.games.into_iter().flat_map(|g| {
        let Game { start, names, bots } = g;
        names.into_iter().filter(move |(key, _)| !bots.contains(key)).map(move |(_, name)| (name, start))
    });
    let added = state.merge(&Index::parse(&manual), incoming);
    state.processed = recent.processed;
    state.player = player.to_owned();
    state.last_sync = now_unix_secs();
    if cancelled.load(Ordering::Relaxed) {
        return Err("apiCancelled");
    }
    atomic_write_json(&dir.join(AUTO_FILE), &state).map_err(|_| "autoFileError")?;
    Ok(json!({"kind":"sync","added":added,"skipped":recent.skipped,"last_sync":state.last_sync}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracker::MatchTracker;

    #[test]
    fn history_uses_only_recent_participants_and_safe_match_ids() {
        let mut player = json!({"data":[{"attributes":{"name":"TestFox"},"relationships":{"matches":{
            "data":[{"id":"sample-1"},{"id":"sample-1"}]}}}]});
        assert_eq!(match_ids(&player, "testfox").unwrap(), ["sample-1"]);
        player["data"][0]["relationships"]["matches"]["data"][0]["id"] = json!("../bad");
        assert!(match_ids(&player, "TestFox").is_err());
        let data = json!({"data":{"attributes":{"createdAt":"2026-01-01T00:00:00.123Z"}},"included":[
            {"type":"participant","attributes":{"stats":{"name":"TestFox","playerId":"account.synthetic"}}},
            {"type":"participant","attributes":{"stats":{"name":"OtherFox","playerId":"ai.synthetic"}}},
            {"type":"roster","attributes":{"stats":{"name":"Ignored"}}}
        ]});
        let game_time = 1_767_225_600;
        assert!(game(&data, game_time + 1).unwrap().is_none());
        let g = game(&data, game_time).unwrap().unwrap();
        assert_eq!(g.names.len(), 2);
        assert!(g.bots.contains("otherfox"));
        assert_eq!(g.names["testfox"], "TestFox");

        let cancel = AtomicBool::new(false);
        let dir = std::env::temp_dir().join(format!("matchlog-sync-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let initial = Lists::load(&dir).unwrap();
        assert!(initial.empty());
        let known = HashSet::from(["old".into(), "expired".into()]);
        let recent = load_matches(
            vec!["old".into(), "new".into(), "retry".into()], &known, game_time, &cancel, |_, _| {},
            |id| match id {
                "new" => Ok(data.clone()),
                "retry" => Err("apiNetwork"),
                _ => panic!("a previously imported match was requested again"),
            },
        ).unwrap();
        let report = save_sync(&dir, "TestFox", AutoNames::default(), recent, &cancel).unwrap();
        assert_eq!(report["skipped"], 1);
        assert_eq!(report["added"], 1);
        let saved = AutoNames::load(&dir).unwrap();
        assert_eq!(saved.names, [("TestFox".to_string(), game_time)]);
        assert_eq!(saved.processed, HashSet::from(["old".into(), "new".into()]));
        assert_eq!(saved.next_sync("testfox", saved.last_sync + 60), saved.last_sync + 3600);
        assert_eq!(saved.next_sync("OtherName", saved.last_sync), 0);
        let lists = Lists::load(&dir).unwrap();
        assert!(lists.dictionary.contains("TESTFOX"));
        assert_eq!(lists.info()["counts"][0], 0);
        assert_eq!(lists.info()["auto_count"], 1);
        assert_eq!(std::fs::read_to_string(dir.join(FILES[0].0)).unwrap(), FILES[0].1);
        let before = std::fs::read(dir.join(AUTO_FILE)).unwrap();
        let missing = dir.join("missing.txt");
        assert_eq!(sync(&dir, "TestFox", missing.to_str().unwrap(), &cancel).unwrap_err(), "apiKeySource");
        let pending = load_matches(vec![], &saved.processed, game_time, &cancel, |_, _| {}, |_| unreachable!()).unwrap();
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(save_sync(&dir, "TestFox", saved, pending, &cancel).unwrap_err(), "apiCancelled");
        assert_eq!(std::fs::read(dir.join(AUTO_FILE)).unwrap(), before);
        for (file, _) in FILES {
            std::fs::remove_file(dir.join(file)).unwrap();
        }
        std::fs::remove_file(dir.join(AUTO_FILE)).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn comparison_skips_ambiguous_pairs_and_never_uses_the_import_as_a_hint() {
        let mut tracker = MatchTracker::new(1);
        tracker.started_at_unix = Some(10000);
        for (i, (a, v)) in [("AmberFox", "BlueHeron"), ("RiverRock", "GrccnFern")]
            .into_iter()
            .enumerate()
        {
            tracker.events.push(
                serde_json::from_value(json!({
                    "id":i+1, "ts_label":"00:01","at_ms":i*4000, "attacker_team":i+1,
                    "attacker_name":a,"victim_team":i+3,"victim_name":v,"action":"kill",
                    "headshot":false,"is_own_team":false,"is_wipe_credit":false
                }))
                .unwrap(),
            );
        }
        let rec = crate::match_store::build_match_record(&tracker, 15000, None);
        let records = [rec];
        let reference = || Game {
            start: 10010,
            bots: HashSet::new(),
            names: ["AmberFox", "BlueHeron", "RiverRock", "GreenFern"]
                .into_iter()
                .map(|n| (n.to_ascii_lowercase(), n.to_owned()))
                .collect(),
        };
        let mut lists = Lists::default();
        let baseline = compare(&records, &[reference()], &lists, 9000);
        assert_eq!((baseline.before, baseline.after, baseline.checked), (3, 3, 4));
        lists.dictionary = crate::nicknames::Index::parse("GreenFern = GrccnFern");
        let report = compare(&records, &[reference()], &lists, 9000);
        assert_eq!((report.helped, report.after, report.harmed), (1, 4, 0));
        assert_eq!(
            compare(&records, &[reference(), reference()], &lists, 9000).games,
            0
        );
        assert_eq!(records[0].events[1].victim_name, "GrccnFern");
    }

    #[test]
    fn load_matches_tolerates_stale_404_when_known_matches_exist() {
        let known: HashSet<String> = ["valid-known".to_string()].into_iter().collect();
        let ids = vec!["valid-known".to_string(), "expired-404".to_string()];
        let cancelled = AtomicBool::new(false);
        let res = load_matches(ids, &known, 1_000, &cancelled, |_, _| {}, |_| Err("apiMissing"))
            .expect("known matches should prevent permanent hourly sync error");
        assert_eq!(res.games.len(), 0);
        assert_eq!(res.skipped, 1);
        assert!(res.processed.contains("valid-known"));

        for order in [["offline", "expired"], ["expired", "offline"]] {
            let ids = ["valid-known"].into_iter().chain(order).map(String::from).collect();
            let res = load_matches(ids, &known, 1_000, &cancelled, |_, _| {}, |id| {
                Err(if id == "offline" { "apiNetwork" } else { "apiMissing" })
            });
            assert_eq!(res.err(), Some("apiNetwork"));
        }
    }

    #[test]
    fn load_matches_trips_circuit_breaker_and_reports_incremental_network_failure() {
        let data = json!({
            "data":{"attributes":{"createdAt":"2026-01-01T00:00:00.000Z"}},
            "included":[{"type":"participant","attributes":{"stats":{"name":"TestFox","playerId":"account.synthetic"}}}]
        });
        let game_time = 1_767_225_600;
        let cancelled = AtomicBool::new(false);

        // 1) After 1 success followed by 3 consecutive network errors, circuit breaker stops before 5th fetch
        let mut calls = 0usize;
        let ids: Vec<String> = ["ok1", "e1", "e2", "e3", "never"].into_iter().map(String::from).collect();
        let res = load_matches(ids, &HashSet::new(), game_time, &cancelled, |_, _| {}, |id| {
            calls += 1;
            if id == "ok1" { Ok(data.clone()) } else { Err("apiNetwork") }
        })
        .unwrap();
        assert_eq!(calls, 4);
        assert_eq!(res.games.len(), 1);
        assert_eq!(res.skipped, 4);

        // 2) Incremental sync with known matches must still surface non-404 network error
        let known: HashSet<String> = ["old-ok".to_string()].into_iter().collect();
        let err = match load_matches(
            vec!["old-ok".into(), "new-1".into()],
            &known,
            game_time,
            &cancelled,
            |_, _| {},
            |_| Err("apiNetwork"),
        ) {
            Err(e) => e,
            Ok(_) => panic!("expected incremental network error to be returned"),
        };
        assert_eq!(err, "apiNetwork");
    }
}
