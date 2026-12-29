use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusKind {
    Kill,
    Knock,
}

#[derive(Debug, Clone)]
pub struct StatusMatch {
    pub kind: StatusKind,
    pub status_x: usize,
    pub status_w: usize,
    pub headshot: bool,
    pub left_edge: usize,
    pub score: f32,
}

#[derive(Debug, Clone)]
pub struct WeaponMatch {
    pub name: String,
    pub icon_rel_path: String,
    pub score: f32,
    pub is_cause_only: bool,
}

struct GrayTemplate {
    w: usize,
    h: usize,
    zero_mean: Vec<f32>,
    norm: f32,
}

impl GrayTemplate {
    fn from_values(w: usize, h: usize, vals: Vec<f32>) -> Self {
        let n = vals.len().max(1) as f32;
        let mean = vals.iter().sum::<f32>() / n;
        let zero_mean: Vec<f32> = vals.iter().map(|&v| v - mean).collect();
        let norm = zero_mean.iter().map(|v| v * v).sum::<f32>().sqrt();
        Self {
            w,
            h,
            zero_mean,
            norm,
        }
    }

    fn from_luma_png(path: &Path) -> Result<Self, String> {
        let img = image::open(path)
            .map_err(|e| format!("Failed to open template {}: {}", path.display(), e))?
            .to_luma8();
        let (w, h) = (img.width() as usize, img.height() as usize);
        let vals: Vec<f32> = img.as_raw().iter().map(|&p| p as f32 / 255.0).collect();
        Ok(Self::from_values(w, h, vals))
    }

    fn ncc_at(&self, img: &[f32], img_w: usize, x0: usize, y0: usize) -> f32 {
        if self.norm < 1e-5 {
            return 0.0;
        }
        let n = (self.w * self.h) as f32;
        let mut sum = 0.0f32;
        for y in 0..self.h {
            let row = (y0 + y) * img_w + x0;
            for x in 0..self.w {
                sum += img[row + x];
            }
        }
        let mean = sum / n;
        let mut dot = 0.0f32;
        let mut energy = 0.0f32;
        let mut idx = 0usize;
        for y in 0..self.h {
            let row = (y0 + y) * img_w + x0;
            for x in 0..self.w {
                let d = img[row + x] - mean;
                dot += d * self.zero_mean[idx];
                energy += d * d;
                idx += 1;
            }
        }
        let denom = energy.sqrt() * self.norm;
        if denom < 1e-5 {
            0.0
        } else {
            dot / denom
        }
    }

    fn ncc_at_with_stats(&self, img: &[f32], img_w: usize, x0: usize, y0: usize, mean: f32, energy: f32) -> f32 {
        if self.norm < 1e-5 || energy < 1e-5 {
            return 0.0;
        }
        let mut dot = 0.0f32;
        let mut idx = 0usize;
        for y in 0..self.h {
            let row = (y0 + y) * img_w + x0;
            for x in 0..self.w {
                dot += (img[row + x] - mean) * self.zero_mean[idx];
                idx += 1;
            }
        }
        let denom = energy.sqrt() * self.norm;
        if denom < 1e-5 {
            0.0
        } else {
            dot / denom
        }
    }

    fn ncc_slice_precomputed(&self, patch: &[f32], mean: f32, patch_norm: f32) -> f32 {
        if self.norm < 1e-5 || patch_norm < 1e-5 || patch.len() != self.zero_mean.len() {
            return 0.0;
        }
        let mut dot = 0.0f32;
        for (&p, &t) in patch.iter().zip(self.zero_mean.iter()) {
            dot += (p - mean) * t;
        }
        dot / (patch_norm * self.norm)
    }
}

struct WeaponTemplate {
    name: String,
    icon_rel_path: String,
    is_cause_only: bool,
    matchable: bool,
    tmpl: GrayTemplate,
}

pub struct IconBank {
    digits: Vec<GrayTemplate>, // 0..9 (7x12)
    kill_x: GrayTemplate,      // 14x16
    headshot: GrayTemplate,    // 14x16
    dbno: GrayTemplate,        // 22x16
    weapons: Vec<WeaponTemplate>,
}

pub fn resolve_assets_dir() -> Result<PathBuf, String> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let cand = dir.join("assets");
            if cand.join("icons").is_dir() && cand.join("templates").is_dir() {
                return Ok(cand);
            }
            // During cargo run (target/debug or target/release), walk up 2 levels
            if let Some(root) = dir.parent().and_then(|p| p.parent()) {
                let cand2 = root.join("assets");
                if cand2.join("icons").is_dir() && cand2.join("templates").is_dir() {
                    return Ok(cand2);
                }
            }
        }
    }
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?.join("assets");
    if cwd.join("icons").is_dir() && cwd.join("templates").is_dir() {
        return Ok(cwd);
    }
    Err("Could not locate 'assets' directory containing icons and templates".to_string())
}

impl IconBank {
    pub fn load(assets_dir: &Path) -> Result<Self, String> {
        let tmpl_dir = assets_dir.join("templates");
        let mut digits = Vec::with_capacity(10);
        for d in 0..10 {
            let p = tmpl_dir.join("digits").join(format!("{d}.png"));
            let tmpl = GrayTemplate::from_luma_png(&p)?;
            if tmpl.w != 7 || tmpl.h != 12 {
                return Err(format!(
                    "Invalid digit template {} dimensions: {}x{} (expected 7x12)",
                    p.display(),
                    tmpl.w,
                    tmpl.h
                ));
            }
            digits.push(tmpl);
        }
        let kill_x = GrayTemplate::from_luma_png(&tmpl_dir.join("kill_x.png"))?;
        let headshot = GrayTemplate::from_luma_png(&tmpl_dir.join("headshot.png"))?;
        let dbno = GrayTemplate::from_luma_png(&tmpl_dir.join("dbno.png"))?;
        for (label, t) in [("kill_x", &kill_x), ("headshot", &headshot), ("dbno", &dbno)] {
            if t.w == 0 || t.h == 0 || t.h > 16 {
                return Err(format!(
                    "Invalid status template {label} dimensions: {}x{} (expected w>0, 1<=h<=16)",
                    t.w, t.h
                ));
            }
        }

        // Load official weapon name dictionary (case-insensitive keys to handle e.g. FlashBang_c vs FlashBang_C)
        let mut item_names: HashMap<String, String> = HashMap::new();
        let dict_path = assets_dir.join("dictionaries").join("itemId.json");
        if let Ok(raw) = fs::read_to_string(&dict_path) {
            if let Ok(map) = serde_json::from_str::<HashMap<String, String>>(&raw) {
                item_names = map
                    .into_iter()
                    .map(|(k, v)| (k.to_ascii_lowercase(), v))
                    .collect();
            }
        }
        item_names
            .entry("item_weapon_famasg2_c".to_string())
            .or_insert_with(|| "FAMAS".to_string());

        let mut weapons = Vec::new();
        let icons_root = assets_dir.join("icons");

        // Load firearms (flipped horizontally to match right-pointing killfeed), melee, throwables
        let weapon_groups = [
            ("weapons/main", true, false),
            ("weapons/handgun", true, false),
            ("weapons/melee", false, false),
            ("weapons/throwable", false, false),
        ];

        for (rel_dir, flip_h, is_cause) in weapon_groups {
            let full_dir = icons_root.join(rel_dir);
            if let Ok(entries) = fs::read_dir(&full_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|s| s.to_str()) != Some("png") {
                        continue;
                    }
                    let stem = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string();
                    let name = item_names
                        .get(&stem.to_ascii_lowercase())
                        .cloned()
                        .unwrap_or_else(|| prettify_id(&stem));
                    let file_name = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string();
                    let icon_rel_path = format!("{rel_dir}/{file_name}");
                    if let Some(tmpl) = load_silhouette_template(&path, flip_h) {
                        let matchable = !matches!(
                            name.as_str(),
                            "Flashbang" | "Smoke Grenade" | "Decoy Grenade" | "Spike Trap"
                        );
                        weapons.push(WeaponTemplate {
                            name,
                            icon_rel_path,
                            is_cause_only: is_cause,
                            matchable,
                            tmpl,
                        });
                    }
                }
            }
        }

        // Load environmental / special killfeed cause icons (skip DBNO/Headshot/Death/Groggy).
        // PUBG's live killfeed renders Bluezone horizontally mirrored relative to the raw asset.
        let cause_icons = [
            ("Bluezone.png", "Bluezone", true, true),
            ("Redzone.png", "Redzone", true, false),
            ("Blackzone.png", "Blackzone", true, false),
            ("Fall.png", "Fall", true, false),
            ("Drown.png", "Drown", true, false),
            ("Vehicle.png", "Vehicle", false, false),
            ("Vehicle_Explosion.png", "Vehicle Explosion", false, false),
            ("Punch.png", "Punch", false, false),
            ("Melee_Throw.png", "Melee Throw", false, false),
            ("Train.png", "Train", true, false),
            ("Ferry.png", "Ferry", true, false),
        ];
        for (fname, label, cause_only, flip_h) in cause_icons {
            let path = icons_root.join("killfeed").join(fname);
            if let Some(tmpl) = load_silhouette_template(&path, flip_h) {
                weapons.push(WeaponTemplate {
                    name: label.to_string(),
                    icon_rel_path: format!("killfeed/{fname}"),
                    is_cause_only: cause_only,
                    matchable: true,
                    tmpl,
                });
            }
        }

        // Group weapons by template dimensions so match_weapon can reuse resized buffers
        weapons.sort_by_key(|wt| (wt.tmpl.w, wt.tmpl.h));

        Ok(Self {
            digits,
            kill_x,
            headshot,
            dbno,
            weapons,
        })
    }

    pub fn weapon_count(&self) -> usize {
        self.weapons.len()
    }

    /// Reads the 1-2 digit team number (1..=99) inside a `bw x bh` team badge (`bw` in 14..=24, `bh` in 12..=18).
    pub fn read_badge_number_sized(
        &self,
        rgb: &[u8],
        img_w: usize,
        x0: usize,
        y0: usize,
        bw: usize,
        bh: usize,
    ) -> Option<(u8, f32, [u8; 3])> {
        let bw = bw.clamp(14, 24);
        let bh = bh.clamp(12, 18);
        let Some(x_end) = x0.checked_add(bw) else {
            return None;
        };
        let Some(y_end) = y0.checked_add(bh) else {
            return None;
        };
        let Some(last_byte) = (y_end - 1)
            .checked_mul(img_w)
            .and_then(|r| r.checked_add(x_end - 1))
            .and_then(|p| p.checked_mul(3))
            .and_then(|b| b.checked_add(2))
        else {
            return None;
        };
        if x_end > img_w || last_byte >= rgb.len() {
            return None;
        }
        // 1. Estimate solid badge fill RGB from the inner border ring (digits never touch edges;
        // using ring inset 1px when bw>=16/bh>=14 avoids mixing outer 1px black frame pixels into bg).
        let mut rs = Vec::with_capacity(bw * 4 + bh * 4);
        let mut gs = Vec::with_capacity(bw * 4 + bh * 4);
        let mut bs = Vec::with_capacity(bw * 4 + bh * 4);
        let inset_x = usize::from(bw >= 16);
        let inset_y = usize::from(bh >= 14);
        for y in inset_y..(bh - inset_y) {
            for x in inset_x..(bw - inset_x) {
                let on_ring = y == inset_y
                    || y + 1 + inset_y == bh
                    || x == inset_x
                    || x + 1 + inset_x == bw;
                if on_ring {
                    let p = ((y0 + y) * img_w + (x0 + x)) * 3;
                    rs.push(rgb[p]);
                    gs.push(rgb[p + 1]);
                    bs.push(rgb[p + 2]);
                }
            }
        }
        if rs.is_empty() {
            return None;
        }
        rs.sort_unstable();
        gs.sort_unstable();
        bs.sort_unstable();
        let bg_r = rs[rs.len() / 2] as f32;
        let bg_g = gs[gs.len() / 2] as f32;
        let bg_b = bs[bs.len() / 2] as f32;

        // 2. White-alpha unblending across the `bw x bh` badge
        let dr = (255.0 - bg_r).max(30.0);
        let dg = (255.0 - bg_g).max(30.0);
        let db = (255.0 - bg_b).max(30.0);
        let mut mask = vec![0.0f32; bw * bh];
        let mut peak_white = 0u8;
        let mut peak_lum = 0u8;
        let dy_lo = if bh >= 15 { 2usize } else { 1usize };
        let dy_hi = bh.saturating_sub(dy_lo).max(dy_lo + 1);
        for y in 0..bh {
            let row = (y0 + y) * img_w + x0;
            for x in 0..bw {
                let p = (row + x) * 3;
                let (r, g, b) = (rgb[p], rgb[p + 1], rgb[p + 2]);
                let mn = r.min(g).min(b);
                let lum = ((77u16 * r as u16 + 150u16 * g as u16 + 29u16 * b as u16) >> 8) as u8;
                if (dy_lo..dy_hi).contains(&y) && (2..bw.saturating_sub(2)).contains(&x) {
                    peak_white = peak_white.max(mn);
                    peak_lum = peak_lum.max(lum);
                }
                let ar = (r as f32 - bg_r) / dr;
                let ag = (g as f32 - bg_g) / dg;
                let ab = (b as f32 - bg_b) / db;
                let alpha = ar.min(ag).min(ab);
                mask[y * bw + x] = ((alpha - 0.24) / 0.48).clamp(0.0, 1.0);
            }
        }
        // Reject dim/fading badges (prevents fade-out digit misreads), while allowing
        // crisp single-digit white strokes on saturated cyan/green/red badges where YUV 4:2:0
        // chroma subsampling pulls down the minimum channel while luminance stays very bright (>=200).
        if peak_white < 175 && !(peak_lum >= 200 && peak_white >= 130) {
            return None;
        }

        // Column projection inside digit area (skip outer 1px bevel/frame columns 0 and bw-1)
        let mut col_sum = vec![0.0f32; bw];
        let mut col_max = vec![0.0f32; bw];
        let x_margin = usize::from(bw >= 15);
        for x in x_margin..(bw - x_margin) {
            let mut s = 0.0f32;
            let mut m = 0.0f32;
            for y in dy_lo..dy_hi {
                let v = mask[y * bw + x];
                s += v;
                m = m.max(v);
            }
            col_sum[x] = s;
            col_max[x] = m;
        }

        // Contiguous active x-runs
        let mut runs: Vec<(usize, usize)> = Vec::new();
        let mut start: Option<usize> = None;
        for (x, &cs) in col_sum.iter().enumerate() {
            if cs > 0.55 {
                if start.is_none() {
                    start = Some(x);
                }
            } else if let Some(st) = start.take() {
                runs.push((st, x));
            }
        }
        if let Some(st) = start {
            runs.push((st, bw));
        }
        if runs.is_empty() {
            return None;
        }

        let run_is_digit = |r: (usize, usize)| -> bool {
            let rw = r.1 - r.0;
            if rw >= 2 {
                true
            } else {
                // Digit '1' can be 1px wide on pinkish/high-contrast badges, but is tall (>= 4.0px ink)
                col_sum[r.0] >= 4.0
            }
        };

        let is_narrow_one = |r: (usize, usize)| -> bool {
            let rw = r.1 - r.0;
            rw <= 2 && col_sum[r.0..r.1].iter().copied().fold(0.0f32, f32::max) >= 5.0
        };
        // Drop faint 1px edge/border artifacts when at least one genuine digit run exists
        // so edge noise cannot widen `span` and mis-split a centered single-digit badge.
        let digit_runs: Vec<(usize, usize)> =
            runs.iter().copied().filter(|&r| run_is_digit(r)).collect();
        if !digit_runs.is_empty() {
            runs = digit_runs;
        }
        let split_wide = |a: usize, b: usize| -> ((usize, usize), (usize, usize)) {
            let mid = (a + b) / 2;
            let s_lo = (a + 2).max(mid.saturating_sub(2));
            let s_hi = (b.saturating_sub(1)).min(mid + 3);
            let mut split = mid;
            let mut best_v = f32::MAX;
            let top_end = (dy_lo + 2).min(dy_hi);
            let bot_start = dy_hi.saturating_sub(2).max(dy_lo);
            for (x, &cs) in col_sum.iter().enumerate().take(s_hi).skip(s_lo) {
                // Penalize columns inside closed digit loops (both top and bottom horizontal strokes active,
                // e.g. hollow center of '0'/'8'/'9'/'6') so a merged "30" or "00" never slices through a loop.
                let top_ink = (dy_lo..top_end)
                    .map(|y| mask[y * bw + x])
                    .fold(0.0f32, f32::max);
                let bot_ink = (bot_start..dy_hi)
                    .map(|y| mask[y * bw + x])
                    .fold(0.0f32, f32::max);
                let loop_pen = if top_ink >= 0.45 && bot_ink >= 0.45 {
                    3.5
                } else {
                    0.0
                };
                let center_pen = 0.15 * x.abs_diff(mid) as f32;
                let score = cs + loop_pen + center_pen;
                if score < best_v {
                    best_v = score;
                    split = x;
                }
            }
            ((a, split), (split, b))
        };
        let span = runs.last().unwrap().1 - runs[0].0;
        let parts: Vec<(usize, usize)> = if runs.len() == 1 && span <= 7 {
            vec![runs[0]]
        } else if runs.len() == 3
            && run_is_digit(runs[0])
            && run_is_digit(runs[1])
            && run_is_digit(runs[2])
        {
            vec![runs[0], runs[1], runs[2]]
        } else if runs.len() == 2
            && run_is_digit(runs[0])
            && run_is_digit(runs[1])
            && (span >= 7
                || runs[1].0.saturating_sub(runs[0].1) >= 2
                || is_narrow_one(runs[0])
                || is_narrow_one(runs[1]))
        {
            // Solo #100 often renders '1' separately and '00' touching as one wide run (>= 9px):
            // split the wide second run instead of truncating it to 7px and misreading #10.
            if (runs[0].1 - runs[0].0) <= 3 && (runs[1].1 - runs[1].0) >= 9 {
                let (p1, p2) = split_wide(runs[1].0, runs[1].1);
                vec![runs[0], p1, p2]
            } else {
                vec![runs[0], runs[1]]
            }
        } else if span <= 7 {
            vec![(runs[0].0, runs.last().unwrap().1)]
        } else {
            let a = runs[0].0;
            let b = runs.last().unwrap().1;
            let (p0, p1) = split_wide(a, b);
            vec![p0, p1]
        };

        // A crop shifted onto the units digit can score higher than the whole
        // two-digit badge. A genuine single digit is centered in the frame.
        if parts.len() == 1 && (parts[0].0 + parts[0].1).abs_diff(bw) > 5 {
            return None;
        }
        let mut num: u32 = 0;
        let mut min_conf = 1.0f32;
        for (mut px0, mut px1) in parts {
            // Trim whisper-thin anti-aliased edge columns (either low total ink OR pure faint halo
            // with peak < 0.42) so digits align dead-center in cols 1..=5.
            while px1.saturating_sub(px0) > 3 && (col_sum[px0] < 0.70 || col_max[px0] < 0.42) {
                px0 += 1;
            }
            while px1.saturating_sub(px0) > 3
                && (col_sum[px1 - 1] < 0.70 || col_max[px1 - 1] < 0.42)
            {
                px1 -= 1;
            }
            let pw = (px1.saturating_sub(px0)).min(7);
            if pw == 0 {
                return None;
            }
            // Tight-crop the digit's vertical ink bounds and normalize to rows 1..=10 of the 7x12 cell
            // (require >= 0.55 row ink or a solid pixel >= 0.45 so faint top/bottom AA halo rows don't squash digits).
            let mut py0 = dy_hi;
            let mut py1 = dy_lo;
            for y in dy_lo..dy_hi {
                let mut row_ink = 0.0f32;
                let mut row_max = 0.0f32;
                for x in px0..(px0 + pw) {
                    let v = mask[y * bw + x];
                    row_ink += v;
                    row_max = row_max.max(v);
                }
                if row_ink > 0.55 || row_max >= 0.45 {
                    py0 = py0.min(y);
                    py1 = py1.max(y + 1);
                }
            }
            let (crop_y0, crop_h) = if py1 >= py0.saturating_add(5) {
                (py0, py1 - py0)
            } else {
                (dy_lo, dy_hi - dy_lo)
            };

            // Scale standard digits (pw >= 3) to 5x10 (cols 1..=5, rows 1..=10) to match assets/templates/digits/*.png
            // so 4px-wide digits like '8' align their right wall with column 5 instead of favoring open-top '6'/'9'!
            // Keep narrow '1' (pw <= 2) unstretched horizontally so it stays crisp and distinct.
            let target_w = if pw >= 3 { 5usize } else { pw };
            let ox = (7 - target_w) / 2;
            let mut cell = [0.0f32; 7 * 12];
            if crop_h == 10 && target_w == pw {
                for y in 0..10 {
                    for x in 0..pw {
                        cell[(y + 1) * 7 + (ox + x)] = mask[(crop_y0 + y) * bw + (px0 + x)];
                    }
                }
            } else {
                let mut sub = vec![0.0f32; pw * crop_h];
                for y in 0..crop_h {
                    for x in 0..pw {
                        sub[y * pw + x] = mask[(crop_y0 + y) * bw + (px0 + x)];
                    }
                }
                let scaled = resize_bilinear(&sub, pw, crop_h, target_w, 10);
                for y in 0..10 {
                    for x in 0..target_w {
                        cell[(y + 1) * 7 + (ox + x)] = scaled[y * target_w + x];
                    }
                }
            }

            // Precompute small (dx, dy) shifts (-1..=1 x -1..=1) and their mean/norm once per digit slot
            // so 1px font baseline / middle-bar differences (e.g. '8' vs '0'/'6'/'9') align cleanly!
            let mut shifted_patches = [([0.0f32; 7 * 12], 0.0f32, 0.0f32); 9];
            let mut si = 0usize;
            for dy in [-1i32, 0, 1] {
                for dx in [-1i32, 0, 1] {
                    let mut shifted = [0.0f32; 7 * 12];
                    for y in 0..12 {
                        let sy = y as i32 - dy;
                        if !(0..12).contains(&sy) {
                            continue;
                        }
                        for x in 0..7 {
                            let sx = x as i32 - dx;
                            if (0..7).contains(&sx) {
                                shifted[y * 7 + x] = cell[sy as usize * 7 + sx as usize];
                            }
                        }
                    }
                    let mean = shifted.iter().sum::<f32>() / (7.0 * 12.0);
                    let norm = shifted
                        .iter()
                        .map(|&v| {
                            let d = v - mean;
                            d * d
                        })
                        .sum::<f32>()
                        .sqrt();
                    shifted_patches[si] = (shifted, mean, norm);
                    si += 1;
                }
            }

            let mut scores = [-1.0f32; 10];
            let mut best_d = 0usize;
            let mut best_s = -1.0f32;
            for (d, tmpl) in self.digits.iter().enumerate() {
                let mut d_best = -1.0f32;
                for (shifted, mean, norm) in &shifted_patches {
                    let sc = tmpl.ncc_slice_precomputed(shifted, *mean, *norm);
                    if sc > d_best {
                        d_best = sc;
                    }
                }
                scores[d] = d_best;
                if d_best > best_s {
                    best_s = d_best;
                    best_d = d;
                }
            }
            // Structural 4-bit topology disambiguation for the {0, 3, 6, 8, 9} family in the
            // normalized 5x10 digit box (cols 1..=5, rows 1..=10):
            //   0 = (UL=1, LL=1, UR=1, CB=0)
            //   8 = (UL=1, LL=1, UR=1, CB=1)
            //   6 = (UL=1, LL=1, UR=0, CB=1)
            //   9 = (UL=1, LL=0, UR=1, CB=1)
            //   3 = (UL=0, LL=0, UR=1, CB=1)
            if matches!(best_d, 0 | 3 | 6 | 8 | 9) && pw >= 3 {
                let ul = cell[3 * 7 + 1].max(cell[4 * 7 + 1]);
                let ll = cell[6 * 7 + 1].max(cell[7 * 7 + 1]);
                let ur = cell[4 * 7 + 4].max(cell[4 * 7 + 5]);
                let cb = (4..=6)
                    .map(|y| cell[y * 7 + 3])
                    .fold(0.0f32, f32::max);
                let left_open_mid = (4..=6).all(|y| cell[y * 7 + 1] < 0.25);
                let top_left_hook = cell[7 + 1].max(cell[2 * 7 + 1]) >= 0.45;
                let bot_left_hook = cell[8 * 7 + 1]
                    .max(cell[9 * 7 + 1])
                    .max(cell[10 * 7 + 1])
                    >= 0.45;

                // 0 <-> 8 via center crossbar
                if best_d == 0 && scores[8] >= (best_s - 0.18).max(0.50) && cb >= 0.55 {
                    best_d = 8;
                    best_s = scores[8];
                } else if best_d == 8 && scores[0] >= (best_s - 0.18).max(0.50) && cb <= 0.22 {
                    best_d = 0;
                    best_s = scores[0];
                }

                // 6 <-> 8 via upper-right opening
                if best_d == 6 && scores[8] >= (best_s - 0.12).max(0.55) && ur >= 0.55 {
                    best_d = 8;
                    best_s = scores[8];
                } else if best_d == 8 && scores[6] >= (best_s - 0.12).max(0.55) && ur <= 0.15 {
                    best_d = 6;
                    best_s = scores[6];
                }

                // 0/8/9 -> 3 ONLY when center crossbar is actually present AND left outer edge is open
                if matches!(best_d, 0 | 8 | 9)
                    && cb >= 0.40
                    && left_open_mid
                    && top_left_hook
                    && bot_left_hook
                    && scores[3] >= (best_s - 0.12).max(0.55)
                {
                    best_d = 3;
                    best_s = scores[3];
                } else if best_d == 3
                    && cb <= 0.22
                    && scores[0] >= (best_s - 0.15).max(0.50)
                {
                    // Hollow interior (no middle crossbar) is '0', never '3'
                    best_d = 0;
                    best_s = scores[0];
                } else if matches!(best_d, 3 | 9)
                    && ul >= 0.55
                    && ll >= 0.55
                    && ur >= 0.45
                    && cb >= 0.45
                    && scores[8] >= (best_s - 0.12).max(0.55)
                {
                    // Solid left wall both upper and lower + right wall + crossbar is unambiguously '8'
                    best_d = 8;
                    best_s = scores[8];
                } else if best_d == 8
                    && ul >= 0.55
                    && cell[6 * 7 + 1] <= 0.20
                    && cell[7 * 7 + 1] <= 0.25
                    && ur >= 0.45
                    && cb >= 0.45
                    && scores[9] >= (best_s - 0.10).max(0.55)
                {
                    // Closed upper-left loop with open lower-left gap is '9'
                    best_d = 9;
                    best_s = scores[9];
                }
            }
            if matches!(best_d, 2 | 7) {
                // '2' has a wide horizontal bottom bar in rows 9..=10 (max row sum >= 2.6, reaching cols 4..=5),
                // whereas '7' ends as a thin diagonal stem near cols 2..=3 with empty bottom-right (rows 9..=10, cols 4..=5).
                let bot_right = cell[9 * 7 + 4]
                    .max(cell[9 * 7 + 5])
                    .max(cell[10 * 7 + 4])
                    .max(cell[10 * 7 + 5]);
                let bot_bar_max = (9..=10)
                    .map(|y| (1..=5).map(|x| cell[y * 7 + x]).sum::<f32>())
                    .fold(0.0f32, f32::max);
                if best_d == 2
                    && bot_right <= 0.18
                    && bot_bar_max <= 2.1
                    && scores[7] >= (best_s - 0.18).max(0.48)
                {
                    best_d = 7;
                    best_s = scores[7];
                } else if best_d == 7
                    && bot_right >= 0.50
                    && bot_bar_max >= 2.6
                    && scores[2] >= (best_s - 0.15).max(0.50)
                {
                    best_d = 2;
                    best_s = scores[2];
                }
            }
            if num == 0 && best_d == 0 {
                return None;
            }
            min_conf = min_conf.min(best_s);
            num = num * 10 + best_d as u32;
        }

        if (1..=100).contains(&num) && min_conf >= 0.50 {
            Some((num as u8, min_conf, [bg_r as u8, bg_g as u8, bg_b as u8]))
        } else {
            None
        }
    }

    /// Scans a single 16px-tall map exclusively for the DBNO crawling icon (used by the neutral_map fallback
    /// without re-scanning kill_map).
    pub fn find_dbno_icon(
        &self,
        map: &[f32],
        w: usize,
        h: usize,
        search_x_min: usize,
        search_x_max: usize,
    ) -> Option<StatusMatch> {
        let min_tmpl_h = self.dbno.h.max(self.headshot.h);
        if h < 16
            || h < min_tmpl_h
            || w < self.dbno.w
            || search_x_max <= search_x_min.saturating_add(24)
            || w.checked_mul(h).is_none_or(|n| map.len() < n)
        {
            return None;
        }
        let mut ps = vec![0.0f64; w + 1];
        let mut ps2 = vec![0.0f64; w + 1];
        for x in 0..w {
            let mut cs = 0.0f64;
            let mut cs2 = 0.0f64;
            for y in 0..self.dbno.h {
                let v = map[y * w + x] as f64;
                cs += v;
                cs2 += v * v;
            }
            ps[x + 1] = ps[x] + cs;
            ps2[x + 1] = ps2[x] + cs2;
        }
        let db_n = (self.dbno.w * self.dbno.h) as f64;
        let mut best_score = 0.0f32;
        let mut best_x = 0usize;
        let max_dx = search_x_max.min(w - self.dbno.w);
        for x in search_x_min..=max_dx {
            let s_sum = ps[x + self.dbno.w] - ps[x];
            if s_sum > 2.0 {
                let mean = s_sum / db_n;
                let energy = ((ps2[x + self.dbno.w] - ps2[x]) - db_n * mean * mean).max(0.0);
                if energy >= 1e-4 {
                    let s = self
                        .dbno
                        .ncc_at_with_stats(map, w, x, 0, mean as f32, energy as f32);
                    if s > best_score {
                        best_score = s;
                        best_x = x;
                    }
                }
            }
        }
        if best_score >= 0.48 {
            let (has_hs, left_edge) = self.find_headshot_left_of(map, w, best_x);
            return Some(StatusMatch {
                kind: StatusKind::Knock,
                status_x: best_x,
                status_w: self.dbno.w,
                headshot: has_hs,
                left_edge,
                score: best_score,
            });
        }
        None
    }

    /// Searches a 16px-tall foreground map (white/cyan kill map and gray knock map) for X / DBNO + Headshot.
    pub fn find_status_icon(
        &self,
        kill_map: &[f32],
        knock_map: &[f32],
        w: usize,
        h: usize,
        search_x_min: usize,
        search_x_max: usize,
    ) -> Option<StatusMatch> {
        let min_tmpl_w = self.kill_x.w.max(self.dbno.w);
        let min_tmpl_h = self.kill_x.h.max(self.dbno.h).max(self.headshot.h);
        if h < 16
            || h < min_tmpl_h
            || w < min_tmpl_w
            || search_x_max <= search_x_min.saturating_add(24)
            || w.checked_mul(h)
                .is_none_or(|n| kill_map.len() < n || knock_map.len() < n)
        {
            return None;
        }

        // Precompute 1D column prefix sums in f64 to avoid catastrophic cancellation on bright low-contrast strips
        let build_prefix = |map: &[f32], rows: usize| -> (Vec<f64>, Vec<f64>) {
            let mut ps = vec![0.0f64; w + 1];
            let mut ps2 = vec![0.0f64; w + 1];
            for x in 0..w {
                let mut cs = 0.0f64;
                let mut cs2 = 0.0f64;
                for y in 0..rows {
                    let v = map[y * w + x] as f64;
                    cs += v;
                    cs2 += v * v;
                }
                ps[x + 1] = ps[x] + cs;
                ps2[x + 1] = ps2[x] + cs2;
            }
            (ps, ps2)
        };

        let (k_ps, k_ps2) = build_prefix(kill_map, self.kill_x.h);
        let kx_n = (self.kill_x.w * self.kill_x.h) as f64;

        // 1. Scan for bold X kill icon (14x16) on bright kill_map
        let mut best_kill_score = 0.0f32;
        let mut best_kill_x = 0usize;
        let max_kx = search_x_max.min(w - self.kill_x.w);
        let ky_end = self.kill_x.h.min(14);
        let kx_end = self.kill_x.w.min(13);
        for x in search_x_min..=max_kx {
            let sum = k_ps[x + self.kill_x.w] - k_ps[x];
            if sum < 28.0 {
                continue;
            }
            let sum2 = k_ps2[x + self.kill_x.w] - k_ps2[x];
            let mean = sum / kx_n;
            let energy = (sum2 - kx_n * mean * mean).max(0.0);
            if energy < 1e-4 {
                continue;
            }
            let sc = self
                .kill_x
                .ncc_at_with_stats(kill_map, w, x, 0, mean as f32, energy as f32);
            if sc >= 0.60 && sc > best_kill_score {
                // Verify the candidate X has strong bright inner pixels before allowing it
                // to shadow other Kill X candidates in the same row.
                let mut bright_sum = 0.0f32;
                for y in 2..ky_end {
                    for dx in 1..kx_end {
                        bright_sum += kill_map[y * w + x + dx];
                    }
                }
                if bright_sum >= 28.0 {
                    best_kill_score = sc;
                    best_kill_x = x;
                }
            }
        }

        if best_kill_score >= 0.60 {
            // Check for Headshot crosshair 16..34 px to the left of X
            let (has_hs, left_edge) = self.find_headshot_left_of(kill_map, w, best_kill_x);
            return Some(StatusMatch {
                kind: StatusKind::Kill,
                status_x: best_kill_x,
                status_w: self.kill_x.w,
                headshot: has_hs,
                left_edge,
                score: best_kill_score,
            });
        }

        // 2. Scan for DBNO crawling icon (22x16) on both knock_map and kill_map
        let (n_ps, n_ps2) = build_prefix(knock_map, self.dbno.h);
        let (kd_ps, kd_ps2) = if self.dbno.h == self.kill_x.h {
            (k_ps, k_ps2)
        } else {
            build_prefix(kill_map, self.dbno.h)
        };
        let db_n = (self.dbno.w * self.dbno.h) as f64;
        let mut best_dbno_score = 0.0f32;
        let mut best_dbno_x = 0usize;
        let mut used_kill_map = false;
        let max_dx = search_x_max.min(w - self.dbno.w);
        for x in search_x_min..=max_dx {
            let s1_sum = n_ps[x + self.dbno.w] - n_ps[x];
            if s1_sum > 2.0 {
                let mean = s1_sum / db_n;
                let energy = ((n_ps2[x + self.dbno.w] - n_ps2[x]) - db_n * mean * mean).max(0.0);
                if energy >= 1e-4 {
                    let s1 = self.dbno.ncc_at_with_stats(
                        knock_map,
                        w,
                        x,
                        0,
                        mean as f32,
                        energy as f32,
                    );
                    if s1 > best_dbno_score {
                        best_dbno_score = s1;
                        best_dbno_x = x;
                        used_kill_map = false;
                    }
                }
            }
            let s2_sum = kd_ps[x + self.dbno.w] - kd_ps[x];
            if s2_sum > 2.0 {
                let mean = s2_sum / db_n;
                let energy = ((kd_ps2[x + self.dbno.w] - kd_ps2[x]) - db_n * mean * mean).max(0.0);
                if energy >= 1e-4 {
                    let s2 = self.dbno.ncc_at_with_stats(
                        kill_map,
                        w,
                        x,
                        0,
                        mean as f32,
                        energy as f32,
                    );
                    if s2 > best_dbno_score {
                        best_dbno_score = s2;
                        best_dbno_x = x;
                        used_kill_map = true;
                    }
                }
            }
        }

        if best_dbno_score >= 0.48 {
            let map_for_hs = if used_kill_map { kill_map } else { knock_map };
            let (has_hs, left_edge) = self.find_headshot_left_of(map_for_hs, w, best_dbno_x);
            return Some(StatusMatch {
                kind: StatusKind::Knock,
                status_x: best_dbno_x,
                status_w: self.dbno.w,
                headshot: has_hs,
                left_edge,
                score: best_dbno_score,
            });
        }

        None
    }

    pub fn find_headshot_left_of(&self, map: &[f32], w: usize, status_x: usize) -> (bool, usize) {
        let hs_w = self.headshot.w;
        if w == 0
            || status_x < hs_w + 6
            || w.checked_mul(self.headshot.h).is_none_or(|need| map.len() < need)
        {
            return (false, status_x);
        }
        let x_lo = status_x.saturating_sub(hs_w + 20);
        let x_hi = status_x.saturating_sub(hs_w + 3);
        let mut best_s = 0.0f32;
        let mut best_x = status_x;
        for x in x_lo..=x_hi {
            if x + hs_w <= w {
                let sc = self.headshot.ncc_at(map, w, x, 0);
                if sc > best_s {
                    best_s = sc;
                    best_x = x;
                }
            }
        }
        if best_s >= 0.54 {
            (true, best_x)
        } else {
            (false, status_x)
        }
    }

    /// Matches a tight-cropped weapon/cause binary/float silhouette (sw x sh) against loaded killfeed silhouettes.
    pub fn match_weapon(&self, mask: &[f32], sw: usize, sh: usize) -> Option<WeaponMatch> {
        if sw < 7 || sh < 6 || mask.len() < sw.saturating_mul(sh) {
            return None;
        }
        let cand_aspect = sw as f32 / sh as f32;
        let mut best_score = 0.0f32;
        let mut best_idx: Option<usize> = None;
        let mut cached_dims: (usize, usize) = (0, 0);
        let mut cached_resized: Vec<f32> = Vec::new();
        let mut cached_mean = 0.0f32;
        let mut cached_norm = 0.0f32;

        for (i, wt) in self.weapons.iter().enumerate() {
            if !wt.matchable {
                continue;
            }
            let tmpl_aspect = wt.tmpl.w as f32 / wt.tmpl.h as f32;
            let rel_diff = (cand_aspect - tmpl_aspect).abs() / cand_aspect.max(tmpl_aspect);
            if rel_diff > 0.36 {
                continue;
            }
            let dims = (wt.tmpl.w, wt.tmpl.h);
            if dims != cached_dims {
                cached_resized = resize_bilinear(mask, sw, sh, dims.0, dims.1);
                let n = cached_resized.len().max(1) as f32;
                cached_mean = cached_resized.iter().sum::<f32>() / n;
                cached_norm = cached_resized
                    .iter()
                    .map(|&v| {
                        let d = v - cached_mean;
                        d * d
                    })
                    .sum::<f32>()
                    .sqrt();
                cached_dims = dims;
            }
            let sc = wt
                .tmpl
                .ncc_slice_precomputed(&cached_resized, cached_mean, cached_norm);
            if sc > best_score {
                best_score = sc;
                best_idx = Some(i);
            }
        }

        if let Some(i) = best_idx {
            if best_score >= 0.57 {
                let wt = &self.weapons[i];
                return Some(WeaponMatch {
                    name: wt.name.clone(),
                    icon_rel_path: wt.icon_rel_path.clone(),
                    score: best_score,
                    is_cause_only: wt.is_cause_only,
                });
            }
        }
        None
    }
}

fn load_silhouette_template(path: &Path, flip_h: bool) -> Option<GrayTemplate> {
    let rgba = image::open(path).ok()?.to_rgba8();
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    let raw = rgba.as_raw();

    let mut min_x = w;
    let mut max_x = 0usize;
    let mut min_y = h;
    let mut max_y = 0usize;
    let mut core = vec![0.0f32; w * h];

    for y in 0..h {
        for x in 0..w {
            let p = (y * w + x) * 4;
            let r = raw[p];
            let a = raw[p + 3];
            if r > 180 && a > 170 {
                core[y * w + x] = 1.0;
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    if min_x > max_x || min_y > max_y {
        return None;
    }

    let cw = max_x - min_x + 1;
    let ch = max_y - min_y + 1;
    let mut cropped = vec![0.0f32; cw * ch];
    for y in 0..ch {
        for x in 0..cw {
            let sx = if flip_h { max_x - x } else { min_x + x };
            cropped[y * cw + x] = core[(min_y + y) * w + sx];
        }
    }

    let mut th = 15usize;
    let mut tw = ((cw as f32 * th as f32 / ch as f32).round() as usize).max(8);
    if tw > 58 {
        tw = 58;
        th = ((ch as f32 * tw as f32 / cw as f32).round() as usize).max(8);
    }

    let resized = if cw > tw || ch > th {
        resize_area(&cropped, cw, ch, tw, th)
    } else {
        resize_bilinear(&cropped, cw, ch, tw, th)
    };
    Some(GrayTemplate::from_values(tw, th, resized))
}

/// Area-averaging (box filter) downsampler for high-resolution weapon/cause templates so thin barrels,
/// carry handles, and circular rings are preserved instead of aliased out by point-sampled bilinear scaling.
pub fn resize_area(src: &[f32], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<f32> {
    let Some(dst_len) = dw.checked_mul(dh) else {
        return Vec::new();
    };
    let mut dst = vec![0.0f32; dst_len];
    if sw == 0
        || sh == 0
        || dw == 0
        || dh == 0
        || sw.checked_mul(sh).is_none_or(|need| src.len() < need)
    {
        return dst;
    }
    let scale_x = sw as f32 / dw as f32;
    let scale_y = sh as f32 / dh as f32;
    for y in 0..dh {
        let sy0 = y as f32 * scale_y;
        let sy1 = ((y + 1) as f32 * scale_y).min(sh as f32);
        let iy0 = (sy0.floor() as usize).min(sh - 1);
        let iy1 = ((sy1.ceil() as usize).max(iy0 + 1)).min(sh);
        for x in 0..dw {
            let sx0 = x as f32 * scale_x;
            let sx1 = ((x + 1) as f32 * scale_x).min(sw as f32);
            let ix0 = (sx0.floor() as usize).min(sw - 1);
            let ix1 = ((sx1.ceil() as usize).max(ix0 + 1)).min(sw);
            let mut sum = 0.0f32;
            let mut wsum = 0.0f32;
            for sy in iy0..iy1 {
                let wy = (sy1.min((sy + 1) as f32) - sy0.max(sy as f32)).max(0.0);
                let row = sy * sw;
                for sx in ix0..ix1 {
                    let wx = (sx1.min((sx + 1) as f32) - sx0.max(sx as f32)).max(0.0);
                    let weight = wx * wy;
                    sum += src[row + sx] * weight;
                    wsum += weight;
                }
            }
            if wsum > 0.0 {
                dst[y * dw + x] = sum / wsum;
            }
        }
    }
    dst
}

pub fn resize_bilinear(src: &[f32], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<f32> {
    let Some(dst_len) = dw.checked_mul(dh) else {
        return Vec::new();
    };
    let mut dst = vec![0.0f32; dst_len];
    if sw == 0
        || sh == 0
        || dw == 0
        || dh == 0
        || sw.checked_mul(sh).is_none_or(|need| src.len() < need)
    {
        return dst;
    }
    let scale_x = sw as f32 / dw as f32;
    let scale_y = sh as f32 / dh as f32;
    for y in 0..dh {
        let sy = ((y as f32 + 0.5) * scale_y - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = sy - y0 as f32;
        for x in 0..dw {
            let sx = ((x as f32 + 0.5) * scale_x - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            let fx = sx - x0 as f32;
            let v00 = src[y0 * sw + x0];
            let v10 = src[y0 * sw + x1];
            let v01 = src[y1 * sw + x0];
            let v11 = src[y1 * sw + x1];
            let top = v00 + (v10 - v00) * fx;
            let bot = v01 + (v11 - v01) * fx;
            dst[y * dw + x] = top + (bot - top) * fy;
        }
    }
    dst
}

fn prettify_id(stem: &str) -> String {
    let trimmed = stem.strip_prefix("Item_Weapon_").unwrap_or(stem);
    let trimmed = trimmed
        .strip_suffix("_C")
        .or_else(|| trimmed.strip_suffix("_c"))
        .unwrap_or(trimmed);
    trimmed.replace('_', " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badge_reader_returns_fill_without_digit_or_border() {
        let assets = resolve_assets_dir().unwrap();
        let bank = IconBank::load(&assets).unwrap();
        let digit = image::open(assets.join("templates/digits/8.png")).unwrap().to_luma8();
        let fill = [32, 90, 165];
        let mut rgb = vec![0; 18 * 16 * 3];
        for y in 1..15 {
            for x in 1..17 {
                let i = (18 * y + x) * 3;
                rgb[i..i+3].copy_from_slice(&fill);
            }
        }
        for (x, y, px) in digit.enumerate_pixels() {
            let i = (18 * (y as usize + 2) + x as usize + 5) * 3;
            for c in 0..3 {
                rgb[i+c] += ((255 - fill[c]) as u16 * px[0] as u16 / 255) as u8;
            }
        }
        let (id, _, color) = bank.read_badge_number_sized(&rgb, 18, 0, 0, 18, 16).unwrap();
        assert_eq!((id, color), (8, fill));
    }

    #[test]
    fn badge_reader_decodes_team_11_and_solo_100() {
        let assets = resolve_assets_dir().unwrap();
        let bank = IconBank::load(&assets).unwrap();
        let d1 = image::open(assets.join("templates/digits/1.png")).unwrap().to_luma8();
        let d0 = image::open(assets.join("templates/digits/0.png")).unwrap().to_luma8();
        let fill = [48, 110, 82];

        // Team #11 (two narrow 1px strokes with a 2px gap -> span = 4 < 7)
        let mut rgb11 = vec![0u8; 18 * 16 * 3];
        for y in 1..15 {
            for x in 1..17 {
                rgb11[(18 * y + x) * 3..(18 * y + x) * 3 + 3].copy_from_slice(&fill);
            }
        }
        for offset_x in [4usize, 7usize] {
            for (x, y, px) in d1.enumerate_pixels() {
                let bx = offset_x + x as usize;
                let by = 2 + y as usize;
                if bx < 17 && by < 15 {
                    let i = (18 * by + bx) * 3;
                    for c in 0..3 {
                        rgb11[i + c] = rgb11[i + c].saturating_add(((255 - fill[c]) as u16 * px[0] as u16 / 255) as u8);
                    }
                }
            }
        }
        let (id11, _, _) = bank.read_badge_number_sized(&rgb11, 18, 0, 0, 18, 16).unwrap();
        assert_eq!(id11, 11);

        // Solo Team #100 (3 digits inside a 22x16 badge)
        let mut rgb100 = vec![0u8; 22 * 16 * 3];
        for y in 1..15 {
            for x in 1..21 {
                rgb100[(22 * y + x) * 3..(22 * y + x) * 3 + 3].copy_from_slice(&fill);
            }
        }
        for (tmpl, ox) in [(&d1, 2usize), (&d0, 6usize), (&d0, 13usize)] {
            for (x, y, px) in tmpl.enumerate_pixels() {
                let bx = ox + x as usize;
                let by = 2 + y as usize;
                if bx < 21 && by < 15 {
                    let i = (22 * by + bx) * 3;
                    for c in 0..3 {
                        rgb100[i + c] = rgb100[i + c].saturating_add(((255 - fill[c]) as u16 * px[0] as u16 / 255) as u8);
                    }
                }
            }
        }
        let (id100, _, _) = bank.read_badge_number_sized(&rgb100, 22, 0, 0, 22, 16).unwrap();
        assert_eq!(id100, 100);
    }

    #[test]
    fn prettify_handles_lowercase_c_suffix() {
        assert_eq!(prettify_id("Item_Weapon_FlashBang_c"), "FlashBang");
        assert_eq!(prettify_id("Item_Weapon_AK47_C"), "AK47");
    }

    #[test]
    fn flashbang_icon_resolves_from_dictionary_case_insensitively() {
        if let Ok(assets) = resolve_assets_dir() {
            let bank = IconBank::load(&assets).unwrap();
            assert!(
                bank.weapons.iter().any(|w| w.name == "Flashbang"),
                "Expected Flashbang in loaded weapon bank"
            );
            assert!(
                !bank.weapons.iter().any(|w| w.name == "FlashBang c"),
                "FlashBang c should be resolved via itemId.json"
            );
        }
    }

    #[test]
    fn merged_two_digit_30_does_not_slice_through_zero_into_33() {
        let assets = resolve_assets_dir().unwrap();
        let bank = IconBank::load(&assets).unwrap();
        let d3 = image::open(assets.join("templates/digits/3.png")).unwrap().to_luma8();
        let d0 = image::open(assets.join("templates/digits/0.png")).unwrap().to_luma8();
        let fill = [45u8, 18, 82];
        let mut rgb = vec![0u8; 18 * 16 * 3];
        for y in 1..15 {
            for x in 1..17 {
                rgb[(18 * y + x) * 3..(18 * y + x) * 3 + 3].copy_from_slice(&fill);
            }
        }
        // Place '3' and '0' tightly touching with a faint anti-aliased bridge at the gap column
        for (tmpl, ox) in [(&d3, 2usize), (&d0, 9usize)] {
            for (x, y, px) in tmpl.enumerate_pixels() {
                let bx = ox + x as usize;
                let by = 2 + y as usize;
                if bx < 17 && by < 15 {
                    let i = (18 * by + bx) * 3;
                    for c in 0..3 {
                        rgb[i + c] = rgb[i + c].saturating_add(((255 - fill[c]) as u16 * px[0] as u16 / 255) as u8);
                    }
                }
            }
        }
        // Add mild middle-row bridge at x=8..=9 simulating YouTube chroma bleed between '3' and '0'
        for y in 6..=9 {
            let i = (18 * y + 9) * 3;
            for c in 0..3 {
                rgb[i + c] = rgb[i + c].saturating_add(((255 - fill[c]) as u16 * 120 / 255) as u8);
            }
        }
        let (id, _, _) = bank.read_badge_number_sized(&rgb, 18, 0, 0, 18, 16).unwrap();
        assert_eq!(id, 30);
    }

    #[test]
    fn resize_area_preserves_thin_stroke_on_heavy_downscale() {
        let mut src = vec![0.0f32; 100 * 100];
        for x in 0..100 {
            src[50 * 100 + x] = 1.0;
        }
        let dst = resize_area(&src, 100, 100, 10, 10);
        assert!(
            dst[5 * 10 + 5] >= 0.09,
            "thin horizontal stroke should survive 10x area downscale, got {}",
            dst[5 * 10 + 5]
        );
    }

    #[test]
    fn badge_reader_distinguishes_13_18_and_19_via_4bit_topology() {
        let assets = resolve_assets_dir().unwrap();
        let bank = IconBank::load(&assets).unwrap();
        let d1 = image::open(assets.join("templates/digits/1.png")).unwrap().to_luma8();
        for expected in [13u8, 18u8, 19u8] {
            let unit = expected % 10;
            let du = image::open(assets.join(format!("templates/digits/{unit}.png")))
                .unwrap()
                .to_luma8();
            let fill = [92u8, 99, 105];
            let mut rgb = vec![0u8; 18 * 16 * 3];
            for y in 1..15 {
                for x in 1..17 {
                    rgb[(18 * y + x) * 3..(18 * y + x) * 3 + 3].copy_from_slice(&fill);
                }
            }
            for (tmpl, ox) in [(&d1, 2usize), (&du, 8usize)] {
                for (x, y, px) in tmpl.enumerate_pixels() {
                    let bx = ox + x as usize;
                    let by = 2 + y as usize;
                    if bx < 17 && by < 15 {
                        let i = (18 * by + bx) * 3;
                        for c in 0..3 {
                            rgb[i + c] = rgb[i + c]
                                .saturating_add(((255 - fill[c]) as u16 * px[0] as u16 / 255) as u8);
                        }
                    }
                }
            }
            let (id, _, _) = bank.read_badge_number_sized(&rgb, 18, 0, 0, 18, 16).unwrap();
            assert_eq!(id, expected, "expected badge #{expected}, got #{id}");
        }
    }

    #[test]
    fn badge_reader_handles_yuv_saturated_cyan_2_and_20_vs_23_and_27_vs_22() {
        let assets = resolve_assets_dir().unwrap();
        let bank = IconBank::load(&assets).unwrap();

        // 1. Saturated teal/cyan single-digit #2 with YUV 4:2:0 R-damping (peak_white ~ 162, peak_lum ~ 218)
        let d2 = image::open(assets.join("templates/digits/2.png")).unwrap().to_luma8();
        let cyan_fill = [9u8, 154, 142];
        let mut rgb2 = vec![0u8; 16 * 15 * 3];
        for y in 1..14 {
            for x in 1..15 {
                rgb2[(16 * y + x) * 3..(16 * y + x) * 3 + 3].copy_from_slice(&cyan_fill);
            }
        }
        for (x, y, px) in d2.enumerate_pixels() {
            let bx = 5 + x as usize;
            let by = 2 + y as usize;
            if bx < 15 && by < 14 && px[0] > 0 {
                let i = (16 * by + bx) * 3;
                let a = px[0] as f32 / 255.0;
                // Simulate YUV 4:2:0 chroma subsampling pulling R down on thin 1px white stroke
                rgb2[i] = (cyan_fill[0] as f32 + (165.0 - cyan_fill[0] as f32) * a) as u8;
                rgb2[i + 1] = (cyan_fill[1] as f32 + (248.0 - cyan_fill[1] as f32) * a) as u8;
                rgb2[i + 2] = (cyan_fill[2] as f32 + (246.0 - cyan_fill[2] as f32) * a) as u8;
            }
        }
        let (id2, _, _) = bank.read_badge_number_sized(&rgb2, 16, 0, 0, 16, 15).unwrap();
        assert_eq!(id2, 2);

        // 2. Hollow '0' with faint left edge in #20 must never flip to #23
        let d0 = image::open(assets.join("templates/digits/0.png")).unwrap().to_luma8();
        let pink_fill = [165u8, 62, 148];
        let mut rgb20 = vec![0u8; 18 * 16 * 3];
        for y in 1..15 {
            for x in 1..17 {
                rgb20[(18 * y + x) * 3..(18 * y + x) * 3 + 3].copy_from_slice(&pink_fill);
            }
        }
        for (tmpl, ox, faint_left) in [(&d2, 2usize, false), (&d0, 9usize, true)] {
            for (x, y, px) in tmpl.enumerate_pixels() {
                let bx = ox + x as usize;
                let by = 2 + y as usize;
                if bx < 17 && by < 15 {
                    let mut val = px[0];
                    if faint_left && x <= 1 && (4..=6).contains(&y) {
                        val /= 4; // simulate faded left wall on '0'
                    }
                    let i = (18 * by + bx) * 3;
                    for c in 0..3 {
                        rgb20[i + c] = rgb20[i + c]
                            .saturating_add(((255 - pink_fill[c]) as u16 * val as u16 / 255) as u8);
                    }
                }
            }
        }
        let (id20, _, _) = bank.read_badge_number_sized(&rgb20, 18, 0, 0, 18, 16).unwrap();
        assert_eq!(id20, 20);

        // 3. #27 vs #22 and #76 vs #26 disambiguation via bottom-right horizontal bar check
        for expected in [27u8, 22u8, 76u8, 26u8, 47u8, 42u8] {
            let dt = image::open(assets.join(format!("templates/digits/{}.png", expected / 10)))
                .unwrap()
                .to_luma8();
            let du = image::open(assets.join(format!("templates/digits/{}.png", expected % 10)))
                .unwrap()
                .to_luma8();
            let fill = [28u8, 108, 134];
            let mut rgb = vec![0u8; 18 * 16 * 3];
            for y in 1..15 {
                for x in 1..17 {
                    rgb[(18 * y + x) * 3..(18 * y + x) * 3 + 3].copy_from_slice(&fill);
                }
            }
            for (tmpl, ox) in [(&dt, 2usize), (&du, 9usize)] {
                for (x, y, px) in tmpl.enumerate_pixels() {
                    let bx = ox + x as usize;
                    let by = 2 + y as usize;
                    if bx < 17 && by < 15 {
                        let i = (18 * by + bx) * 3;
                        for c in 0..3 {
                            rgb[i + c] = rgb[i + c]
                                .saturating_add(((255 - fill[c]) as u16 * px[0] as u16 / 255) as u8);
                        }
                    }
                }
            }
            let (id, _, _) = bank.read_badge_number_sized(&rgb, 18, 0, 0, 18, 16).unwrap();
            assert_eq!(id, expected, "expected badge #{expected}, got #{id}");
        }
    }

    #[test]
    fn badge_reader_handles_merged_100_edge_noise_and_resize_bounds() {
        let assets = resolve_assets_dir().unwrap();
        let bank = IconBank::load(&assets).unwrap();

        // 1) Synthetic 22x16 badge #100 with touching '00' must read 100 (not 10)
        let d1 = image::open(assets.join("templates/digits/1.png")).unwrap().to_luma8();
        let d0 = image::open(assets.join("templates/digits/0.png")).unwrap().to_luma8();
        let fill = [28u8, 108, 134];
        let bw = 22usize;
        let mut rgb100 = vec![0u8; bw * 16 * 3];
        for y in 1..15 {
            for x in 1..(bw - 1) {
                rgb100[(bw * y + x) * 3..(bw * y + x) * 3 + 3].copy_from_slice(&fill);
            }
        }
        for (tmpl, ox) in [(&d1, 1usize), (&d0, 7usize), (&d0, 13usize)] {
            for (x, y, px) in tmpl.enumerate_pixels() {
                let bx = ox + x as usize;
                let by = 2 + y as usize;
                if bx < bw - 1 && by < 15 {
                    let i = (bw * by + bx) * 3;
                    for c in 0..3 {
                        rgb100[i + c] = rgb100[i + c]
                            .saturating_add(((255 - fill[c]) as u16 * px[0] as u16 / 255) as u8);
                    }
                }
            }
        }
        // Bridge the two zeros with a 1px touching pixel so they form a single wide run
        let bridge_i = (bw * 8 + 13) * 3;
        rgb100[bridge_i..bridge_i + 3].copy_from_slice(&[240, 240, 240]);
        let (id100, _, _) = bank.read_badge_number_sized(&rgb100, bw, 0, 0, bw, 16).unwrap();
        assert_eq!(id100, 100);

        // 2) Single-digit badge #5 with a faint 1px edge artifact at x=1 still reads #5
        let d5 = image::open(assets.join("templates/digits/5.png")).unwrap().to_luma8();
        let mut rgb5 = vec![0u8; 16 * 16 * 3];
        for y in 1..15 {
            for x in 1..15 {
                rgb5[(16 * y + x) * 3..(16 * y + x) * 3 + 3].copy_from_slice(&fill);
            }
        }
        for (x, y, px) in d5.enumerate_pixels() {
            let bx = 5 + x as usize;
            let by = 2 + y as usize;
            if bx < 15 && by < 15 {
                let i = (16 * by + bx) * 3;
                for c in 0..3 {
                    rgb5[i + c] = rgb5[i + c]
                        .saturating_add(((255 - fill[c]) as u16 * px[0] as u16 / 255) as u8);
                }
            }
        }
        // 1px faint border noise at x=1 (col_sum < 4.0)
        for y in 5..7 {
            let i = (16 * y + 1) * 3;
            rgb5[i..i + 3].copy_from_slice(&[200, 210, 220]);
        }
        let (id5, _, _) = bank.read_badge_number_sized(&rgb5, 16, 0, 0, 16, 16).unwrap();
        assert_eq!(id5, 5);

        // 3) Undersized slices must never panic
        assert_eq!(resize_area(&[1.0; 2], 4, 4, 2, 2), vec![0.0; 4]);
        assert_eq!(resize_bilinear(&[1.0; 2], 4, 4, 2, 2), vec![0.0; 4]);
        assert_eq!(bank.find_headshot_left_of(&[0.0; 8], 64, 40), (false, 40));
    }

    #[test]
    fn status_and_dbno_ncc_resist_bright_gradient_cancellation() {
        let assets = resolve_assets_dir().unwrap();
        let bank = IconBank::load(&assets).unwrap();
        let w = 200usize;
        let h = 16usize;
        // Bright, gentle gradient that triggered f32 sum(x^2) - n*mean^2 cancellation -> NCC > 1.0
        let mut strip = vec![0.0f32; w * h];
        for y in 0..h {
            for x in 0..w {
                strip[y * w + x] = 0.90 + 0.04 * (x as f32 / w as f32) + 0.005 * (y as f32 / h as f32);
            }
        }
        assert!(bank.find_status_icon(&strip, &strip, w, h, 20, 180).is_none());
        assert!(bank.find_dbno_icon(&strip, w, h, 20, 180).is_none());
    }

    #[test]
    fn dim_x_candidate_cannot_shadow_real_bright_kill_x() {
        let assets = resolve_assets_dir().unwrap();
        let bank = IconBank::load(&assets).unwrap();
        let w = 200usize;
        let h = 16usize;
        let mut kill_map = vec![0.0f32; w * h];
        let knock_map = vec![0.0f32; w * h];
        let kx = &bank.kill_x;
        let min_v = kx.zero_mean.iter().copied().fold(f32::INFINITY, f32::min);
        let max_v = kx.zero_mean.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let span = (max_v - min_v).max(1e-4);
        let base_vals: Vec<f32> = kx.zero_mean.iter().map(|&z| (z - min_v) / span).collect();
        let tmpl_sum: f32 = base_vals.iter().sum();
        let dim_scale = (23.0f32 / tmpl_sum.max(1.0)).min(0.45);
        for y in 0..kx.h {
            for x in 0..kx.w {
                let v = base_vals[y * kx.w + x];
                kill_map[y * w + 40 + x] = v * dim_scale;
                let soft = if v > 0.1 { (v * 0.95).min(1.0) } else { 0.05 };
                kill_map[y * w + 120 + x] = soft;
            }
        }
        let found = bank
            .find_status_icon(&kill_map, &knock_map, w, h, 20, 180)
            .expect("bright kill X at x=120 must not be shadowed by dim X at x=40");
        assert_eq!(found.kind, StatusKind::Kill);
        assert_eq!(found.status_x, 120);
    }
}
