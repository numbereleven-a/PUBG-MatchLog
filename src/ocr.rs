use crate::icons::resize_bilinear;
use crate::ppocr::NameReader;
use std::cell::RefCell;
use std::rc::Rc;
use windows::core::HSTRING;
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextStyle {
    WhiteKill,
    CyanTeammate,
    RedTeammate,
    GrayKnock,
}

pub struct WinOcr {
    engine: OcrEngine,
    ru_engine: Option<OcrEngine>,
    feed_reader: Rc<RefCell<Option<NameReader>>>,
    ppocr_error: Rc<RefCell<Option<String>>>,
    trace: Option<RefCell<Vec<String>>>,
}

impl WinOcr {
    pub fn new() -> Result<Self, String> {
        let engine = Language::CreateLanguage(&HSTRING::from("en-US"))
            .ok()
            .and_then(|lang| OcrEngine::TryCreateFromLanguage(&lang).ok())
            .or_else(|| OcrEngine::TryCreateFromUserProfileLanguages().ok())
            .ok_or_else(|| {
                "Windows WinRT OcrEngine unavailable (install English OCR language pack)"
                    .to_string()
            })?;
        // Optional Russian OCR engine strictly for localized HUD elements like "59 В ЖИВЫХ"
        // Note: Windows registers Russian OCR under tag "ru" (sometimes "ru-RU"), so try both!
        let ru_engine = ["ru", "ru-RU"].iter().find_map(|tag| {
            Language::CreateLanguage(&HSTRING::from(*tag))
                .ok()
                .and_then(|lang| OcrEngine::TryCreateFromLanguage(&lang).ok())
        });
        Ok(Self {
            engine,
            ru_engine,
            feed_reader: Rc::default(),
            ppocr_error: Rc::default(),
            trace: None,
        })
    }

    pub fn set_ppocr(&self, enabled: bool) -> Result<(), Box<dyn std::error::Error>> {
        *self.ppocr_error.borrow_mut() = None;
        let mut reader = self.feed_reader.borrow_mut();
        if !enabled {
            *reader = None;
        } else if reader.is_none() {
            *reader = Some(NameReader::new()?);
        }
        Ok(())
    }

    pub fn ppocr_active(&self) -> bool {
        self.feed_reader.borrow().is_some()
    }

    pub fn take_ppocr_error(&self) -> Option<String> {
        self.ppocr_error.borrow_mut().take()
    }

    pub fn for_preview(&self) -> Self {
        Self {
            engine: self.engine.clone(),
            ru_engine: self.ru_engine.clone(),
            feed_reader: Rc::clone(&self.feed_reader),
            ppocr_error: Rc::clone(&self.ppocr_error),
            trace: Some(Default::default()),
        }
    }

    pub fn take_trace(&self) -> Vec<String> {
        self.trace.as_ref().map(|trace| trace.take()).unwrap_or_default()
    }

    /// Only the killfeed uses PP-OCR. The squad HUD uses Windows OCR directly.
    pub fn recognize_name_strip(
        &self, rgb: &[u8], img_w: usize, x0: usize, x1: usize, y0: usize, style: TextStyle,
    ) -> String {
        let mut reader = self.feed_reader.borrow_mut();
        if let Some(model) = reader.as_mut() {
            if x1.saturating_sub(x0) <= 4 || x1 > img_w
                || y0.saturating_add(16).saturating_mul(img_w).saturating_mul(3) > rgb.len()
            {
                return String::new();
            }
            // Badge alignment can clip the bottom of letters such as p and g.
            // Keep the 16 px strip, allowing one extra row below the badge.
            let top = (y0 + 1).min(rgb.len() / (img_w * 3) - 16);
            match model.read(&rgb[(top * img_w + x0) * 3..], img_w, x1 - x0) {
                Ok(text) => {
                    if let Some(trace) = &self.trace {
                        trace.borrow_mut().push(text.clone());
                    }
                    return clean_ppocr_name(&text);
                }
                Err(e) => {
                    *self.ppocr_error.borrow_mut() = Some(e.to_string());
                    *reader = None;
                }
            }
        }
        self.winrt_name_strip(rgb, img_w, x0, x1, y0, style)
    }

    fn winrt_name_strip(
        &self,
        rgb: &[u8],
        img_w: usize,
        x0: usize,
        x1: usize,
        y0: usize,
        style: TextStyle,
    ) -> String {
        if x1 <= x0.saturating_add(4) || x1 > img_w {
            return String::new();
        }
        let sw = x1 - x0;
        let sh = 16usize;
        if y0.saturating_add(sh).saturating_mul(img_w).saturating_mul(3) > rgb.len() {
            return String::new();
        }

        let mut val = vec![0.0f32; sw * sh];
        let mut sorted = Vec::with_capacity(sw * sh);

        for y in 0..sh {
            let row = (y0 + y) * img_w + x0;
            for x in 0..sw {
                let p = (row + x) * 3;
                let r = rgb[p] as f32;
                let g = rgb[p + 1] as f32;
                let b = rgb[p + 2] as f32;
                let v = match style {
                    TextStyle::CyanTeammate => g.min(b),
                    TextStyle::RedTeammate => {
                        (r - g.max(b) - 0.5 * (g - b).abs()).max(0.0)
                    }
                    TextStyle::WhiteKill | TextStyle::GrayKnock => r.min(g).min(b),
                };
                val[y * sw + x] = v;
                sorted.push(v);
            }
        }
        sorted.sort_by(|a, b| a.total_cmp(b));
        let p40 = sorted[(sorted.len() * 40 / 100).min(sorted.len() - 1)];
        let p97 = sorted[(sorted.len() * 97 / 100).min(sorted.len() - 1)];

        let mut ink_gray = vec![0.0f32; sw * sh];
        match style {
            TextStyle::CyanTeammate => {
                let lo = p40 + 0.35 * (p97 - p40);
                let hi = p97.max(lo + 18.0);
                for i in 0..val.len() {
                    let ink = ((val[i] - lo) / (hi - lo)).clamp(0.0, 1.0);
                    ink_gray[i] = 1.0 - ink;
                }
            }
            TextStyle::RedTeammate => {
                let lo = p40 + 0.30 * (p97 - p40);
                let hi = p97.max(lo + 16.0);
                for i in 0..val.len() {
                    let ink = ((val[i] - lo) / (hi - lo)).clamp(0.0, 1.0);
                    ink_gray[i] = 1.0 - ink;
                }
            }
            TextStyle::GrayKnock => {
                let lo = p40 + 0.30 * (p97 - p40);
                let hi = p97.max(lo + 18.0);
                for i in 0..val.len() {
                    let ink = ((val[i] - lo) / (hi - lo)).clamp(0.0, 1.0);
                    ink_gray[i] = 1.0 - ink;
                }
            }
            TextStyle::WhiteKill => {
                let lo = (p40 + 0.35 * (p97 - p40)).max(88.0);
                let hi = p97.max(lo + 28.0);
                for i in 0..val.len() {
                    let ink = ((val[i] - lo) / (hi - lo)).clamp(0.0, 1.0);
                    ink_gray[i] = 1.0 - ink;
                }
            }
        }

        let primary = self.ocr_ink_strip(&ink_gray, sw, sh, 4.5, 2.8);
        if !primary.is_empty() {
            return primary;
        }

        // Fallback for compressed / downscaled streams (e.g. YouTube/Twitch) where thin white/cyan strokes
        // over bright sky wash out under linear 4.5x scaling: boost stroke contrast & use 3.4x3.0 scaling.
        let p35 = sorted[(sorted.len() * 35 / 100).min(sorted.len() - 1)];
        let lo2 = p35 + 0.20 * (p97 - p35);
        let hi2 = (p35 + 0.65 * (p97 - p35)).max(lo2 + 14.0);
        let mut boost = vec![0.0f32; sw * sh];
        for i in 0..val.len() {
            let t = ((val[i] - lo2) / (hi2 - lo2)).clamp(0.0, 1.0);
            boost[i] = 1.0 - t.powf(0.70);
        }
        let secondary = self.ocr_ink_strip(&boost, sw, sh, 3.4, 3.0);
        if !secondary.is_empty()
            || !matches!(
                style,
                TextStyle::GrayKnock | TextStyle::RedTeammate | TextStyle::CyanTeammate
            )
        {
            return secondary;
        }

        // Last-resort fallback:
        // - CyanTeammate over bright cyan Miramar sky (where sky min(G,B) > teal text min(G,B)):
        //   teal opponent channel separates teal letters cleanly from bright blue sky!
        // - RedTeammate over dark backgrounds: plain red channel.
        // - GrayKnock: inverted luminance stretched.
        let mut lum = vec![0.0f32; sw * sh];
        let mut ls = Vec::with_capacity(sw * sh);
        for y in 0..sh {
            let row = (y0 + y) * img_w + x0;
            for x in 0..sw {
                let p = (row + x) * 3;
                let (r, g, b) = (rgb[p] as f32, rgb[p + 1] as f32, rgb[p + 2] as f32);
                let l = match style {
                    TextStyle::CyanTeammate => (g.min(b) - r - 0.8 * (g - b).abs()).max(0.0),
                    TextStyle::RedTeammate => r,
                    _ => 0.299 * r + 0.587 * g + 0.114 * b,
                };
                lum[y * sw + x] = l;
                ls.push(l);
            }
        }
        ls.sort_by(|a, b| a.total_cmp(b));
        let lo3 = ls[(ls.len() * 35 / 100).min(ls.len() - 1)];
        let hi3 = ls[(ls.len() * 96 / 100).min(ls.len() - 1)].max(lo3 + 16.0);
        for l in &mut lum {
            *l = 1.0 - ((*l - lo3) / (hi3 - lo3)).clamp(0.0, 1.0);
        }
        self.ocr_ink_strip(&lum, sw, sh, 4.5, 2.8)
    }

    fn ocr_ink_strip(
        &self,
        ink_gray: &[f32],
        sw: usize,
        sh: usize,
        scale_x: f32,
        scale_y: f32,
    ) -> String {
        let dw = ((sw as f32 * scale_x).round() as usize).max(16);
        let dh = ((sh as f32 * scale_y).round() as usize).max(32);
        let up = resize_bilinear(ink_gray, sw, sh, dw, dh);
        let pad_x = 48usize;
        let pad_y = 36usize;
        let pw = dw + pad_x * 2;
        let ph = dh + pad_y * 2;
        let mut buf = vec![255u8; pw * ph];
        for y in 0..dh {
            for x in 0..dw {
                buf[(y + pad_y) * pw + (x + pad_x)] =
                    (up[y * dw + x] * 255.0).clamp(0.0, 255.0) as u8;
            }
        }
        clean_player_name(&self.recognize_gray8(&buf, pw as i32, ph as i32))
    }

    /// Specialized bottom-left squad HUD OCR: tries crisp white extraction first, then falls back
    /// to a gentler luminance stretch if the first read was short/truncated (helps on downscaled captures).
    pub fn recognize_hud_name_strip(
        &self,
        rgb: &[u8],
        img_w: usize,
        x0: usize,
        x1: usize,
        y0: usize,
    ) -> String {
        let primary = self.winrt_name_strip(rgb, img_w, x0, x1, y0, TextStyle::WhiteKill);
        if primary.len() >= 8 && (!primary.starts_with('[') || primary.contains("] ")) {
            return primary;
        }
        let soft = self.winrt_name_strip(rgb, img_w, x0, x1, y0, TextStyle::GrayKnock);
        if soft.len() > primary.len() + 1 {
            soft
        } else {
            primary
        }
    }

    fn prepare_alive_bitmap(
        rgb: &[u8],
        img_w: usize,
        x0: usize,
        x1: usize,
        y0: usize,
        y1: usize,
        lo_thresh: f32,
    ) -> Option<(Vec<u8>, i32, i32)> {
        if x1 <= x0.saturating_add(10)
            || y1 <= y0.saturating_add(10)
            || x1 > img_w
            || y1.saturating_mul(img_w).saturating_mul(3) > rgb.len()
        {
            return None;
        }
        let sw = x1 - x0;
        let sh = y1 - y0;
        let mut val = vec![0.0f32; sw * sh];
        let span = (235.0 - lo_thresh).max(55.0);
        for y in 0..sh {
            let row = (y0 + y) * img_w + x0;
            for x in 0..sw {
                let p = (row + x) * 3;
                let mn = rgb[p].min(rgb[p + 1]).min(rgb[p + 2]) as f32;
                let ink = ((mn - lo_thresh) / span).clamp(0.0, 1.0);
                val[y * sw + x] = 1.0 - ink;
            }
        }
        // Horizontal de-condensing (2.6x) + 2.0x vertical upscale for WinRT OCR
        let dw = (sw as f32 * 2.6).round() as usize;
        let dh = sh * 2;
        let up = resize_bilinear(&val, sw, sh, dw, dh);
        let pad_x = 18usize;
        let pad_y = 14usize;
        let pw = dw + pad_x * 2;
        let ph = dh + pad_y * 2;
        let mut buf = vec![255u8; pw * ph];
        for y in 0..dh {
            for x in 0..dw {
                buf[(y + pad_y) * pw + (x + pad_x)] =
                    (up[y * dw + x] * 255.0).clamp(0.0, 255.0) as u8;
            }
        }
        Some((buf, pw as i32, ph as i32))
    }

    /// Recognizes the larger top-right PUBG `XX ALIVE` HUD box on pure white ink.
    pub fn recognize_alive_box(
        &self,
        rgb: &[u8],
        img_w: usize,
        x0: usize,
        x1: usize,
        y0: usize,
        y1: usize,
    ) -> String {
        let Some((buf, pw, ph)) = Self::prepare_alive_bitmap(rgb, img_w, x0, x1, y0, y1, 155.0)
        else {
            return String::new();
        };
        self.recognize_gray8(&buf, pw, ph)
    }

    /// Background-subtracted alive bitmap: subtracts each column's HUD pill background (top/bottom margin rows)
    /// so bright digits ("59") on the dark square AND lighter localized text ("В ЖИВЫХ" / "ALIVE") on the gray
    /// pill BOTH come out crisp black on pure white!
    fn prepare_alive_bitmap_bgsub(
        rgb: &[u8],
        img_w: usize,
        x0: usize,
        x1: usize,
        y0: usize,
        y1: usize,
    ) -> Option<(Vec<u8>, i32, i32)> {
        if x1 <= x0.saturating_add(10)
            || y1 <= y0.saturating_add(16)
            || x1 > img_w
            || y1.saturating_mul(img_w).saturating_mul(3) > rgb.len()
        {
            return None;
        }
        let sw = x1 - x0;
        let sh = y1 - y0;
        // Estimate per-column pill background using the lower 22% of pixel brightness in each column
        let mut col_bg = vec![0.0f32; sw];
        let mut col_vals = Vec::with_capacity(sh);
        for (x, bg_slot) in col_bg.iter_mut().enumerate() {
            col_vals.clear();
            for y in 0..sh {
                let p = ((y0 + y) * img_w + (x0 + x)) * 3;
                let mn = rgb[p].min(rgb[p + 1]).min(rgb[p + 2]) as f32;
                col_vals.push(mn);
            }
            col_vals.sort_by(|a, b| a.total_cmp(b));
            *bg_slot = col_vals[(sh * 22 / 100).min(sh - 1)];
        }

        let mut val = vec![0.0f32; sw * sh];
        for y in 0..sh {
            let row = (y0 + y) * img_w + x0;
            for x in 0..sw {
                let p = (row + x) * 3;
                let mn = rgb[p].min(rgb[p + 1]).min(rgb[p + 2]) as f32;
                // Require both positive lift above local box background AND reasonable whiteness
                let lift = (mn - col_bg[x]).max(0.0);
                let ink = if mn < 95.0 {
                    0.0
                } else {
                    ((lift - 18.0) / 44.0).clamp(0.0, 1.0)
                };
                val[y * sw + x] = 1.0 - ink;
            }
        }
        let dw = (sw as f32 * 2.6).round() as usize;
        let dh = sh * 2;
        let up = resize_bilinear(&val, sw, sh, dw, dh);
        let pad_x = 18usize;
        let pad_y = 14usize;
        let pw = dw + pad_x * 2;
        let ph = dh + pad_y * 2;
        let mut buf = vec![255u8; pw * ph];
        for y in 0..dh {
            for x in 0..dw {
                buf[(y + pad_y) * pw + (x + pad_x)] =
                    (up[y * dw + x] * 255.0).clamp(0.0, 255.0) as u8;
            }
        }
        Some((buf, pw as i32, ph as i32))
    }

    /// Background-subtracted OCR pass for localized `XX ALIVE` / `XX В ЖИВЫХ` HUD counter.
    /// Returns `(ru_text, en_text)` evaluated on the SAME prepared bitmap so Russian OCR
    /// verifies the localized `"В ЖИВЫХ"` keyword while English OCR provides pure ASCII digits.
    pub fn recognize_alive_box_bgsub(
        &self,
        rgb: &[u8],
        img_w: usize,
        x0: usize,
        x1: usize,
        y0: usize,
        y1: usize,
    ) -> Option<(String, String)> {
        let (buf, pw, ph) = Self::prepare_alive_bitmap_bgsub(rgb, img_w, x0, x1, y0, y1)?;
        let en_txt = self.recognize_gray8(&buf, pw, ph);
        let ru_txt = self
            .ru_engine
            .as_ref()
            .map(|ru| self.recognize_gray8_with(ru, &buf, pw, ph))
            .unwrap_or_default();
        if !en_txt.trim().is_empty() || !ru_txt.trim().is_empty() {
            Some((ru_txt, en_txt))
        } else {
            None
        }
    }

    /// Secondary high-contrast threshold pass for Russian `XX В ЖИВЫХ` (invoked lazily only if bgsub fails).
    pub fn recognize_alive_box_ru_thresh(
        &self,
        rgb: &[u8],
        img_w: usize,
        x0: usize,
        x1: usize,
        y0: usize,
        y1: usize,
    ) -> Option<(String, String)> {
        let ru = self.ru_engine.as_ref()?;
        let (buf, pw, ph) = Self::prepare_alive_bitmap(rgb, img_w, x0, x1, y0, y1, 150.0)?;
        let ru_txt = self.recognize_gray8_with(ru, &buf, pw, ph);
        if ru_txt.trim().is_empty() {
            return None;
        }
        let en_txt = self.recognize_gray8(&buf, pw, ph);
        Some((ru_txt, en_txt))
    }

    /// Recognizes the bottom-right PUBG watermark strictly below the minimap (`<Nick> - <Version> - <six-character alphanumeric MatchID>`).
    /// Uses per-column vertical background subtraction (rows above/below text) so semi-transparent white letters
    /// stay razor-sharp over grass, sand, sky, smoke, or dark inventory!
    pub fn recognize_match_id_strip(&self, rgb: &[u8], img_w: usize, img_h: usize) -> String {
        if img_w < 80
            || img_h < 22
            || img_w.saturating_mul(img_h).saturating_mul(3) > rgb.len()
        {
            return String::new();
        }
        // Inside the 430x24 strip (y=1050..1074): text sits at y=5..18; rows 1..4 & 20..23 are pure background!
        let y0 = 3usize;
        let y1 = (img_h - 3).min(21);
        let sw = img_w;
        let sh = y1 - y0;

        let mut bg_r = vec![0.0f32; sw];
        let mut bg_g = vec![0.0f32; sw];
        let mut bg_b = vec![0.0f32; sw];
        for x in 0..sw {
            let mut sr = 0.0f32;
            let mut sg = 0.0f32;
            let mut sb = 0.0f32;
            let mut cnt = 0.0f32;
            for &by in &[1usize, 2, 20, 21, 22] {
                if by < img_h {
                    let p = (by * img_w + x) * 3;
                    sr += rgb[p] as f32;
                    sg += rgb[p + 1] as f32;
                    sb += rgb[p + 2] as f32;
                    cnt += 1.0;
                }
            }
            if cnt > 0.0 {
                bg_r[x] = sr / cnt;
                bg_g[x] = sg / cnt;
                bg_b[x] = sb / cnt;
            }
        }

        let mut val = vec![0.0f32; sw * sh];
        let mut sorted = Vec::with_capacity(sw * sh);
        for y in 0..sh {
            let row = (y0 + y) * img_w;
            for x in 0..sw {
                let p = (row + x) * 3;
                let dr = (rgb[p] as f32 - bg_r[x]).max(0.0);
                let dg = (rgb[p + 1] as f32 - bg_g[x]).max(0.0);
                let db = (rgb[p + 2] as f32 - bg_b[x]).max(0.0);
                // Semi-transparent white lifts all 3 channels; weighting mean higher preserves contrast
                // over bright sunlit yellow/tan ground where R/G are already high while B jumps sharply.
                let delta = dr.min(dg).min(db) * 0.35 + ((dr + dg + db) / 3.0) * 0.65;
                val[y * sw + x] = delta;
                sorted.push(delta);
            }
        }
        sorted.sort_by(|a, b| a.total_cmp(b));
        let p98 = sorted[(sorted.len() * 98 / 100).min(sorted.len() - 1)];
        if p98 < 22.0 {
            return String::new();
        }
        let lo = (p98 * 0.28).max(12.0);
        let hi = p98.max(lo + 18.0);

        let mut ink_gray = vec![0.0f32; sw * sh];
        for i in 0..val.len() {
            let ink = ((val[i] - lo) / (hi - lo)).clamp(0.0, 1.0);
            ink_gray[i] = 1.0 - ink;
        }

        // De-condense PUBG's narrow watermark font (4.5x horizontal, 3.6x vertical)
        let dw = (sw as f32 * 4.5).round() as usize;
        let dh = (sh as f32 * 3.6).round() as usize;
        let up = resize_bilinear(&ink_gray, sw, sh, dw, dh);
        let pad_x = 40usize;
        let pad_y = 28usize;
        let pw = dw + pad_x * 2;
        let ph = dh + pad_y * 2;
        let mut buf = vec![255u8; pw * ph];
        for y in 0..dh {
            for x in 0..dw {
                buf[(y + pad_y) * pw + (x + pad_x)] =
                    (up[y * dw + x] * 255.0).clamp(0.0, 255.0) as u8;
            }
        }
        self.recognize_gray8(&buf, pw as i32, ph as i32)
    }

    fn recognize_gray8(&self, pixels: &[u8], w: i32, h: i32) -> String {
        self.recognize_gray8_with(&self.engine, pixels, w, h)
    }

    fn recognize_gray8_with(&self, engine: &OcrEngine, pixels: &[u8], w: i32, h: i32) -> String {
        let Ok(writer) = DataWriter::new() else {
            return String::new();
        };
        if writer.WriteBytes(pixels).is_err() {
            return String::new();
        }
        let Ok(ibuf) = writer.DetachBuffer() else {
            return String::new();
        };
        let Ok(sbmp) =
            SoftwareBitmap::CreateCopyFromBuffer(&ibuf, BitmapPixelFormat::Gray8, w, h)
        else {
            return String::new();
        };
        let Ok(op) = engine.RecognizeAsync(&sbmp) else {
            return String::new();
        };
        let Ok(res) = op.get() else {
            return String::new();
        };
        let text = res.Text().map(|s| s.to_string()).unwrap_or_default();
        if let Some(trace) = &self.trace {
            trace.borrow_mut().push(text.clone());
        }
        text
    }
}

fn is_common_nick_prefix_word(tag: &str) -> bool {
    matches!(
        tag,
        "THE" | "MR" | "DR" | "MS" | "PRO" | "BIG" | "TOP" | "NEW" | "OLD"
            | "RED" | "GOD" | "BAD" | "MAD" | "ONE" | "TWO" | "ALL" | "NOT"
            | "REAL" | "KING" | "BOSS" | "DARK" | "FAST" | "GOOD" | "FREE"
            | "JUST" | "ONLY" | "LAST" | "BEST" | "DEAD" | "KILL" | "NOOB"
            | "PLAY" | "GAME" | "TEAM" | "SOLO" | "DUO" | "LIVE"
    )
}

// PP-OCR can preserve the gap between a clan tag and a name but omit both
// brackets. Avoid joining the tag to the nickname in that case, while not
// turning common nickname prefixes like "MR Fox" or "THE King" into fake tags.
fn clean_ppocr_name(raw: &str) -> String {
    let mut parts = raw.split_whitespace();
    if let (Some(tag), Some(name), None) = (parts.next(), parts.next(), parts.next()) {
        if (2..=4).contains(&tag.len())
            && tag.bytes().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            && !is_common_nick_prefix_word(tag)
            && name.len() >= 4
            && name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
            && try_fix_clan_tag(tag).is_none()
        {
            return format!("[{tag}] {name}");
        }
    }
    clean_player_name(raw)
}

/// Normalizes common PUBG condensed-font OCR quirks (especially clan tag brackets `[TAG]`).
pub fn clean_player_name(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .replace(['\n', '\r'], " ")
        .replace(['—', '–'], "_")
        .replace(['•', '·'], "-");
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.is_empty() {
        return String::new();
    }

    // PUBG clan tag pattern: 2+ tokens where first token is a 2..4 char clan tag with bracket glitches
    // e.g. "[TAGI PlayerOne", "ITAG) PlayerTwo", "TAGI PlayerThree"
    if parts.len() >= 2 {
        let first = parts[0];
        let rest = parts[1..]
            .join("")
            .trim_matches(|c: char| matches!(c, '.' | ',' | ':' | ';' | '|' | '`' | '\''))
            .to_string();
        if let Some(tag) = try_fix_clan_tag(first) {
            if !rest.is_empty() {
                return format!("[{tag}] {rest}");
            }
            if first.starts_with(['[', '(', '{']) {
                return String::new();
            }
        }
    }

    // Single token (or multi-token OCR split like "I LIVE i" / "I KG j" / "LIVE I")
    let joined = parts
        .join("")
        .trim_matches(|c: char| matches!(c, '.' | ',' | ':' | ';' | '|' | '`' | '\''))
        .to_string();

    // Glued clan tag with missing space or bracket-to-letter OCR glitch:
    // "[BM37]Xjbnremjc_37" -> "[BM37] Xjbnremjc_37", "[oxlCOBREeeEe" -> "[ox] COBREeeEe",
    // "(oxlKrkrb058" -> "[ox] Krkrb058", "LIKKAIHrociskjnb" -> "[IKKA] Hrociskjnb".
    // Run BEFORE standalone bracket-tag discard so glued names with trailing bracket noise
    // (e.g. "[BM37]Xjbnremjc_37)") are split rather than erased.
    if let Some(split) = try_split_glued_clan_tag(&joined) {
        return split;
    }

    // A visible clan tag can survive OCR even when the nickname beside it disappears
    // (including bracket-garbled forms split by spaces such as "I LIVE i", "I KG j", "LIVE I").
    let char_len = joined.chars().count();
    let standalone_bracket_tag = joined.starts_with(['[', '(', '{'])
        && ((joined.ends_with([']', ')', '}'])
            && char_len <= 6
            && !joined[1..joined.len().saturating_sub(1)].contains([']', ')', '}']))
            || try_fix_clan_tag(&joined).is_some());
    if standalone_bracket_tag
        || is_garbled_standalone_clan_tag(&joined)
        || (parts.len() == 2
            && parts[1].len() == 1
            && matches!(parts[1].as_bytes()[0], b'I' | b'i' | b'l' | b']' | b')' | b'|')
            && (2..=4).contains(&parts[0].len())
            && parts[0]
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))
    {
        return String::new();
    }

    joined
}

fn try_split_glued_clan_tag(joined: &str) -> Option<String> {
    let chars: Vec<char> = joined.chars().collect();
    if chars.len() < 7 {
        return None;
    }
    fn clean_trim(s: &str) -> &str {
        s.trim_matches(|c: char| matches!(c, '.' | ',' | ':' | ';' | '|' | '`' | '\''))
            .trim_end_matches(|c: char| matches!(c, ']' | ')' | '}'))
    }

    // Case A: Explicit opening bracket '[' or '('
    if matches!(chars[0], '[' | '(') {
        // A1: Exact closing bracket ']' or ')'
        let close_ch = if chars[0] == '[' { ']' } else { ')' };
        if let Some(after_open) = joined.strip_prefix(chars[0]) {
            if let Some((tag, rest)) = after_open.split_once(close_ch) {
                let clean_rest = clean_trim(rest);
                if (2..=4).contains(&tag.len())
                    && tag
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                    && clean_rest.len() >= 3
                {
                    return Some(format!("[{tag}] {clean_rest}"));
                }
            }
        }
        // A2: OCR-glitched closing bracket 'l' / 'I' / '|' (e.g. "[oxlCOBREeeEe", "(oxlKrkrb058", "[TAGIPlayerOne")
        for tag_len in (2..=4).rev() {
            let close_idx = 1 + tag_len;
            if close_idx + 4 > chars.len() {
                continue;
            }
            let close_c = chars[close_idx];
            if !matches!(close_c, 'l' | 'I' | '|' | ']' | ')') {
                continue;
            }
            let tag: String = chars[1..close_idx].iter().collect();
            if !tag
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                || !tag.chars().any(|c| c.is_ascii_alphanumeric())
            {
                continue;
            }
            // Avoid splitting 2-char uppercase fragments at an internal 'I' (e.g. "[NIIYsl...")
            if close_c == 'I' && tag_len == 2 && tag.chars().any(|c| c.is_ascii_uppercase()) {
                continue;
            }
            let rest_raw: String = chars[(close_idx + 1)..].iter().collect();
            let clean_rest = clean_trim(&rest_raw);
            let Some(first_rest) = clean_rest.chars().next() else {
                continue;
            };
            let rest_boundary_ok = first_rest.is_ascii_uppercase()
                || first_rest.is_ascii_digit()
                || first_rest == '_'
                || matches!(close_c, ']' | ')' | '|');
            if clean_rest.len() >= 4 && rest_boundary_ok {
                return Some(format!("[{tag}] {clean_rest}"));
            }
        }
    }

    // Case B: OCR-bracket-substituted opening 'I'/'l'/'L'/'|' + 2..=4 ALL-CAPS/DIGIT tag
    // + closing ']'/')'/'|'/'I'/'l' + mixed-case/digit/underscore nick (e.g. "LIKKAIHrociskjnb", "ILIVEIEjnxitDjcwje").
    if matches!(chars[0], 'I' | 'l' | 'L' | '|') {
        for tag_len in (2..=4).rev() {
            let close_idx = 1 + tag_len;
            if close_idx + 4 > chars.len() {
                continue;
            }
            let close_c = chars[close_idx];
            if !matches!(close_c, ']' | ')' | '|' | 'I' | 'l') {
                continue;
            }
            // 'L' is a frequent real initial letter; require >=3-char tag or explicit bracket close to avoid false splits.
            if chars[0] == 'L' && tag_len < 3 && !matches!(close_c, ']' | ')' | '|') {
                continue;
            }
            let tag: String = chars[1..close_idx].iter().collect();
            if !tag
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            {
                continue;
            }
            let rest_raw: String = chars[(close_idx + 1)..].iter().collect();
            let clean_rest = clean_trim(&rest_raw);
            let Some(first_rest) = clean_rest.chars().next() else {
                continue;
            };
            let has_lower_or_sym = clean_rest
                .chars()
                .any(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
            let starts_ok = first_rest.is_ascii_uppercase()
                || (matches!(close_c, ']' | ')' | '|') && first_rest.is_ascii_alphanumeric());
            if clean_rest.len() >= 4 && starts_ok && has_lower_or_sym {
                return Some(format!("[{tag}] {clean_rest}"));
            }
        }
    }

    None
}

fn is_garbled_standalone_clan_tag(token: &str) -> bool {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() < 3 || chars.len() > 6 {
        return false;
    }
    let first = chars[0];
    let last = *chars.last().unwrap();
    // Missing opening bracket with clear closing bracket glitch after 2..=4 uppercase/digit tag
    // (e.g. "LIVEi", "LivE)", "ZOOZl"), while preserving normal uppercase nicks like "KILO".
    if (3..=5).contains(&chars.len()) && matches!(last, ']' | ')' | '}' | 'i' | 'l') {
        let inner = &chars[..chars.len() - 1];
        if (2..=4).contains(&inner.len()) && inner.iter().all(|c| c.is_ascii_alphanumeric()) {
            let upper_or_digit = inner
                .iter()
                .filter(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                .count();
            if upper_or_digit == inner.len() || (inner.len() >= 3 && upper_or_digit >= 2 && matches!(last, ']' | ')' | '}')) {
                return true;
            }
        }
    }
    if !(4..=6).contains(&chars.len()) {
        return false;
    }
    let opens = matches!(first, '[' | '(' | '{' | 'I' | 'i' | 'l' | '|' | '1');
    let closes = matches!(last, ']' | ')' | '}' | 'I' | 'i' | 'l' | '|' | '1' | 'J' | 'j');
    if !opens || !closes {
        return false;
    }
    let inner = &chars[1..chars.len() - 1];
    if !(2..=4).contains(&inner.len()) || !inner.iter().all(|c| c.is_ascii_alphanumeric()) {
        return false;
    }
    let upper_or_digit = inner
        .iter()
        .filter(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        .count();
    // Pure uppercase/digit inner tag (e.g. "ILIVEi", "IBB1") OR mixed-case OCR bleed
    // with >=2 uppercase/digit chars inside bracket-like delimiters (e.g. "iLivEi").
    upper_or_digit == inner.len() || (inner.len() >= 3 && upper_or_digit >= 2)
}

fn try_fix_clan_tag(token: &str) -> Option<String> {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() < 3 || chars.len() > 7 {
        return None;
    }
    let first = chars[0];
    let last = *chars.last().unwrap();
    let opens = matches!(first, '[' | '(' | '{' | 'I' | 'l' | '|' | '1');
    let closes = matches!(last, ']' | ')' | '}' | 'I' | 'l' | '|' | '1' | 'J');

    if opens && closes && chars.len() >= 4 {
        let inner: String = chars[1..chars.len() - 1].iter().collect();
        let explicit_open = matches!(first, '[' | '(' | '{');
        let valid_inner = if explicit_open {
            inner
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                && inner.chars().any(|c| c.is_ascii_alphanumeric())
        } else {
            inner
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' || c == '-')
        };
        if (2..=4).contains(&inner.len()) && valid_inner {
            return Some(inner);
        }
    }
    // Missing opening bracket (e.g. "BOPI" or "TNTI") when closing is 'I'/']'/')' and rest is uppercase
    if !opens && closes && chars.len() >= 3 && chars.len() <= 5 {
        let inner: String = chars[..chars.len() - 1].iter().collect();
        if (2..=4).contains(&inner.len())
            && inner
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        {
            return Some(inner);
        }
    }
    // Opening bracket present, closing missing (e.g. "[BOP")
    if opens && !closes && matches!(first, '[' | '(') && chars.len() >= 3 && chars.len() <= 5 {
        let inner: String = chars[1..].iter().collect();
        if (2..=4).contains(&inner.len())
            && inner
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        {
            return Some(inner);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_clan_tag_brackets() {
        assert!(clean_player_name("[AXYZ]").is_empty());
        assert!(clean_player_name("[AXYZI").is_empty());
        assert_eq!(clean_player_name("KILO"), "KILO");
        assert_eq!(clean_ppocr_name("XY Maple_76"), "[XY] Maple_76");
        assert_eq!(clean_ppocr_name("Green Fox2"), "GreenFox2");
        assert_eq!(clean_player_name("[TAGI PlayerOne"), "[TAG] PlayerOne");
        assert_eq!(clean_player_name("ICLN) Alpha_Two"), "[CLN] Alpha_Two");
        assert_eq!(clean_player_name("SQDI Bravo-"), "[SQD] Bravo-");
        assert_eq!(clean_player_name("[SQD Bravo-"), "[SQD] Bravo-");
        assert_eq!(clean_player_name("  Gamma42. "), "Gamma42");
        assert_eq!(clean_player_name("[TAGI Alpha _One."), "[TAG] Alpha_One");
        assert!(clean_player_name("[TAGI .").is_empty());
        assert!(clean_player_name("[AXYZ] .").is_empty());
        assert!(clean_player_name("ILIVEI").is_empty());
        assert!(clean_player_name("ILIVEi").is_empty());
        assert!(clean_player_name("iLivEi").is_empty());
        assert!(clean_player_name("LIVEi").is_empty());
        assert!(clean_player_name("LivE)").is_empty());
        assert!(clean_player_name("I LIVE i").is_empty());
        assert!(clean_player_name("I KG j").is_empty());
        assert!(clean_player_name("LIVE I").is_empty());
        assert_eq!(clean_player_name("iPhone"), "iPhone");
        assert_eq!(clean_player_name("Zpjy—gjejct"), "Zpjy_gjejct");
        assert_eq!(clean_player_name("[BM37]Xjbnremjc_37"), "[BM37] Xjbnremjc_37");
        assert_eq!(clean_player_name("[oxlCOBREeeEe"), "[ox] COBREeeEe");
        assert_eq!(clean_player_name("(oxlKrkrb058"), "[ox] Krkrb058");
        assert_eq!(clean_player_name("(oxl Krkrb058"), "[ox] Krkrb058");
        assert_eq!(clean_player_name("[ox] Krkrb058"), "[ox] Krkrb058");
        assert_eq!(clean_player_name("LIKKAIHrociskjnb"), "[IKKA] Hrociskjnb");
        assert_eq!(clean_player_name("ILIVEIEjnxitDjcwje"), "[LIVE] EjnxitDjcwje");
        assert_eq!(clean_player_name("Ijerfm_"), "Ijerfm_");
        assert_eq!(clean_player_name("JIRELJCIDJP"), "JIRELJCIDJP");
        assert_eq!(clean_player_name("TITLRKYLRVI"), "TITLRKYLRVI");
        assert_eq!(clean_player_name("LILIJCjj"), "LILIJCjj");
        assert_eq!(clean_ppocr_name("MR Fox"), "MRFox");
        assert_eq!(clean_ppocr_name("THE King"), "THEKing");
        assert_eq!(clean_ppocr_name("PRO Sniper"), "PROSniper");
        assert_eq!(clean_ppocr_name("AB Ace"), "ABAce");
        assert_eq!(clean_ppocr_name("XY Maple_76"), "[XY] Maple_76");
        // Glued clan tag with trailing ')' must split rather than being discarded as a standalone tag
        assert_eq!(clean_player_name("[BM37]Xjbnremjc_37)"), "[BM37] Xjbnremjc_37");
        assert_eq!(clean_player_name("(PlayerOne)"), "(PlayerOne)");
        assert!(clean_player_name("[TAG]").is_empty());
    }
}
