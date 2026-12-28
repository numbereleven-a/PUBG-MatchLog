use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::capture::RoiFrame;

const MAX_SESSION_LOGS: usize = 20;
const MAX_SESSION_LOG_BYTES: u64 = 10 * 1024 * 1024;
const MAX_SAVED_FRAMES_PER_SESSION: u32 = 150;
const MAX_TOTAL_SAVED_FRAMES: usize = 300;

pub struct DebugLogger {
    pub enabled: bool,
    pub save_miss_frames: bool,
    pub logs_dir: PathBuf,
    session_tag: String,
    log_path: Option<PathBuf>,
    file: Option<File>,
    bytes_written: u64,
    capped: bool,
    last_dedup: Option<(String, Instant)>,
    open_retry_after: Option<Instant>,
    saved_frames: u32,
    known_frames_count: Option<usize>,
}

// OS and archive errors can contain absolute paths, including spaces.
// Keep the operation and the OS error after ": " in the session log.
fn log_message(msg: &str) -> String {
    let mut line = msg.replace(['\r', '\n'], " ");
    let mut offset = 0;
    while let Some(start) = line.as_bytes()[offset..].windows(3).position(|w| {
        (w[0].is_ascii_alphabetic() && w[1] == b':' && matches!(w[2], b'\\' | b'/'))
            || w.starts_with(b"\\\\")
    }) {
        let start = offset + start;
        let end = line[start..].find(": ").map_or(line.len(), |i| start + i);
        line.replace_range(start..end, "<path>");
        offset = start + "<path>".len();
    }
    line
}

impl DebugLogger {
    pub fn new(base_dir: &Path, enabled: bool, save_miss_frames: bool) -> Self {
        let logs_dir = base_dir.join("logs");
        let st = unsafe { GetLocalTime() };
        let pid = std::process::id();
        let session_tag = format!(
            "{:04}{:02}{:02}_{:02}{:02}{:02}_p{}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, pid
        );
        let mut logger = Self {
            enabled,
            save_miss_frames,
            logs_dir,
            session_tag,
            log_path: None,
            file: None,
            bytes_written: 0,
            capped: false,
            last_dedup: None,
            open_retry_after: None,
            saved_frames: 0,
            known_frames_count: None,
        };
        if enabled {
            logger.ensure_open();
        }
        logger
    }

    pub fn is_active(&self) -> bool {
        self.enabled && !self.capped
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if enabled {
            self.last_dedup = None;
            self.open_retry_after = None;
            self.ensure_open();
            self.line("DEBUG_LOG enabled");
        } else {
            self.file = None;
        }
    }

    pub fn set_save_frames(&mut self, save: bool) {
        self.save_miss_frames = save;
        if self.enabled {
            self.line(&format!("SAVE_MISS_FRAMES={save}"));
        }
    }

    pub fn logs_dir(&self) -> &Path {
        &self.logs_dir
    }

    fn prune_old_logs(&self) {
        let Ok(entries) = fs::read_dir(&self.logs_dir) else {
            return;
        };
        let mut logs: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                let name = p.file_name()?.to_str()?.to_string();
                if name.starts_with("session_") && name.ends_with(".log") {
                    Some((name, p))
                } else {
                    None
                }
            })
            .collect();
        if logs.len() < MAX_SESSION_LOGS {
            return;
        }
        logs.sort_by(|a, b| a.0.cmp(&b.0));
        let keep = MAX_SESSION_LOGS.saturating_sub(1);
        let remove_count = logs.len().saturating_sub(keep);
        for (_, path) in logs.into_iter().take(remove_count) {
            let _ = fs::remove_file(path);
        }
    }

    fn prune_old_frames(&mut self, frames_dir: &Path) {
        if let Some(cnt) = self.known_frames_count {
            if cnt < MAX_TOTAL_SAVED_FRAMES {
                return;
            }
        }
        let Ok(entries) = fs::read_dir(frames_dir) else {
            return;
        };
        let mut frames: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                let name = p.file_name()?.to_str()?.to_string();
                if name.ends_with(".png") {
                    Some((name, p))
                } else {
                    None
                }
            })
            .collect();
        if frames.len() < MAX_TOTAL_SAVED_FRAMES {
            self.known_frames_count = Some(frames.len());
            return;
        }
        frames.sort_by(|a, b| a.0.cmp(&b.0));
        let keep = MAX_TOTAL_SAVED_FRAMES.saturating_sub(1);
        let remove_count = frames.len().saturating_sub(keep);
        let mut removed = 0usize;
        for (_, path) in &frames {
            if removed >= remove_count {
                break;
            }
            if fs::remove_file(path).is_ok() {
                removed += 1;
            }
        }
        self.known_frames_count = Some(frames.len().saturating_sub(removed));
    }

    fn ensure_open(&mut self) {
        if self.file.is_some() {
            return;
        }
        if self
            .open_retry_after
            .is_some_and(|until| Instant::now() < until)
        {
            return;
        }
        if fs::create_dir_all(&self.logs_dir).is_err() {
            self.open_retry_after = Some(Instant::now() + Duration::from_secs(30));
            return;
        }
        let path = self.logs_dir.join(format!("session_{}.log", self.session_tag));
        let existed = path.exists();
        if !existed {
            self.prune_old_logs();
        }
        match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(mut f) => {
                let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                if len == 0 {
                    if f.write_all(b"\xEF\xBB\xBF").is_ok() {
                        self.bytes_written = 3;
                    }
                } else {
                    self.bytes_written = len;
                }
                self.capped = self.bytes_written >= MAX_SESSION_LOG_BYTES;
                self.open_retry_after = None;
                self.log_path = Some(path);
                self.file = Some(f);
            }
            Err(_) => {
                self.open_retry_after = Some(Instant::now() + Duration::from_secs(30));
            }
        }
    }

    pub fn line(&mut self, msg: &str) {
        if !self.enabled || self.capped {
            return;
        }
        self.ensure_open();
        if self.capped {
            return;
        }
        if let Some(f) = self.file.as_mut() {
            if self.bytes_written >= MAX_SESSION_LOG_BYTES {
                let _ = f.write_all(b"[--:--:--.---] DEBUG_LOG capped at 10 MiB for this session\n");
                self.capped = true;
                return;
            }
            let st = unsafe { GetLocalTime() };
            let clean = log_message(msg);
            let formatted = format!(
                "[{:02}:{:02}:{:02}.{:03}] {}\n",
                st.wHour, st.wMinute, st.wSecond, st.wMilliseconds, clean
            );
            let bytes = formatted.as_bytes();
            if f.write_all(bytes).is_ok() {
                self.bytes_written = self.bytes_written.saturating_add(bytes.len() as u64);
            }
        }
    }

    pub fn line_dedup(&mut self, msg: &str, min_interval: Duration) {
        if !self.enabled || self.capped {
            return;
        }
        if let Some((ref prev, at)) = self.last_dedup {
            if prev == msg && at.elapsed() < min_interval {
                return;
            }
        }
        self.last_dedup = Some((msg.to_string(), Instant::now()));
        self.line(msg);
    }

    /// Saves a compact 600x220 killfeed ROI PNG when a row fails or has low confidence (capped per session).
    pub fn save_roi_snapshot(&mut self, tag: &str, frame: &RoiFrame) -> Option<String> {
        if !self.enabled
            || self.capped
            || !self.save_miss_frames
            || self.saved_frames >= MAX_SAVED_FRAMES_PER_SESSION
            || frame.width == 0
            || frame.height == 0
            || frame.rgb.len() < frame.width.saturating_mul(frame.height).saturating_mul(3)
        {
            return None;
        }
        let frames_dir = self.logs_dir.join("frames");
        if fs::create_dir_all(&frames_dir).is_err() {
            return None;
        }
        self.prune_old_frames(&frames_dir);
        let next_idx = self.saved_frames + 1;
        let fname = format!("s{}_{:03}_{}.png", self.session_tag, next_idx, tag);
        let full = frames_dir.join(&fname);
        let expected = frame.width * frame.height * 3;
        if image::save_buffer(
            &full,
            &frame.rgb[..expected],
            frame.width as u32,
            frame.height as u32,
            image::ColorType::Rgb8,
        )
        .is_ok()
        {
            self.saved_frames = next_idx;
            if let Some(cnt) = self.known_frames_count.as_mut() {
                *cnt += 1;
            }
            return Some(format!("frames/{fname}"));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_omit_local_and_network_paths() {
        for path in [r"D:\folder with spaces\data.json", "D:/folder/file", r"\\server\share\file"] {
            assert_eq!(log_message(&format!("read {path}: access denied")), "read <path>: access denied");
        }
        assert_eq!(log_message("frame=frames/miss.png\r\nok"), "frame=frames/miss.png  ok");
    }

    #[test]
    fn save_roi_snapshot_enforces_total_frame_cap() {
        let root = std::env::temp_dir().join(format!(
            "pubg_matchlog_dbg_cap_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let frames_dir = root.join("logs").join("frames");
        fs::create_dir_all(&frames_dir).unwrap();
        for i in 0..MAX_TOTAL_SAVED_FRAMES {
            let p = frames_dir.join(format!("s20250101_000000_{i:03}_old.png"));
            fs::write(&p, b"old").unwrap();
        }
        let mut logger = DebugLogger::new(&root, true, true);
        let tiny_frame = RoiFrame {
            width: 2,
            height: 2,
            rgb: vec![0u8; 12],
        };
        for i in 0..5 {
            assert!(logger
                .save_roi_snapshot(&format!("new_{i}"), &tiny_frame)
                .is_some());
        }
        let count = fs::read_dir(&frames_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("png"))
            .count();
        assert!(
            count <= MAX_TOTAL_SAVED_FRAMES,
            "Expected <= {MAX_TOTAL_SAVED_FRAMES} PNGs, got {count}"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
