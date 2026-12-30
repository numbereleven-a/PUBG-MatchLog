use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};
use serde::Serialize;
use windows::core::Interface;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BOX,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIDevice, IDXGIFactory1, IDXGIOutput1,
    IDXGIOutputDuplication, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject,
    EnumDisplayMonitors, GetDC, GetDIBits, GetMonitorInfoW, ReleaseDC, SelectObject, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HDC, HMONITOR, MONITORINFO, SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

pub const ROI_W: usize = 600;
pub const ROI_H: usize = 220;
pub const ALIVE_TOP_H: usize = 44;
pub const FULL_ROI_H: usize = ROI_H + ALIVE_TOP_H; // 264px: y=16..280 at 1080p (top 44px = XX ALIVE, bottom 220px = killfeed)
pub const HUD_W: usize = 360;
pub const HUD_H: usize = 220;
pub const MATCH_ID_W: usize = 430;
pub const MATCH_ID_H: usize = 24;
pub const MAX_VIDEO_SEEK_SECS: u64 = 86_400 * 7;

#[derive(Debug, Clone, Serialize)]
pub struct MonitorInfo {
    pub index: usize,
    pub label: String,
    pub primary: bool,
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    const MONITORINFOF_PRIMARY: u32 = 1;
    let mut raw: Vec<(bool, i32, i32, u32, u32)> = Vec::new();
    unsafe {
        extern "system" fn mon_cb(
            hmon: HMONITOR,
            _hdc: HDC,
            _rect: *mut RECT,
            lparam: LPARAM,
        ) -> BOOL {
            unsafe {
                let mut info = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(hmon, &mut info).as_bool() {
                    let rc = info.rcMonitor;
                    let w = (rc.right - rc.left).max(1) as u32;
                    let h = (rc.bottom - rc.top).max(1) as u32;
                    let primary = (info.dwFlags & MONITORINFOF_PRIMARY) != 0;
                    let list = &mut *(lparam.0 as *mut Vec<(bool, i32, i32, u32, u32)>);
                    list.push((primary, rc.left, rc.top, w, h));
                }
                BOOL(1)
            }
        }
        let _ = EnumDisplayMonitors(
            HDC::default(),
            None,
            Some(mon_cb),
            LPARAM(&mut raw as *mut _ as isize),
        );
    }

    if raw.is_empty() {
        unsafe {
            let sw = GetSystemMetrics(SM_CXSCREEN).max(1) as u32;
            let sh = GetSystemMetrics(SM_CYSCREEN).max(1) as u32;
            raw.push((true, 0, 0, sw, sh));
        }
    }

    // Sort primary monitor first, then left-to-right
    raw.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));

    raw.into_iter()
        .enumerate()
        .map(|(idx, (primary, left, top, width, height))| MonitorInfo {
            index: idx,
            label: format!("#{} ({}×{})", idx + 1, width, height),
            primary,
            left,
            top,
            width,
            height,
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct RoiFrame {
    pub width: usize,
    pub height: usize,
    pub rgb: Vec<u8>,
}

impl RoiFrame {
    /// Splits a combined 600x264 top-right capture into (optional top 600x44 ALIVE bar, bottom 600x220 killfeed ROI).
    pub fn split_alive_and_killfeed_opt(&self, need_alive: bool) -> (Option<RoiFrame>, RoiFrame) {
        if self.width == ROI_W && self.height == FULL_ROI_H {
            let split_bytes = ROI_W * ALIVE_TOP_H * 3;
            let kf_bytes = ROI_W * ROI_H * 3;
            if self.rgb.len() >= split_bytes + kf_bytes {
                let alive = if need_alive {
                    Some(RoiFrame {
                        width: ROI_W,
                        height: ALIVE_TOP_H,
                        rgb: self.rgb[..split_bytes].to_vec(),
                    })
                } else {
                    None
                };
                let kf = RoiFrame {
                    width: ROI_W,
                    height: ROI_H,
                    rgb: self.rgb[split_bytes..split_bytes + kf_bytes].to_vec(),
                };
                return (alive, kf);
            }
        }
        (None, self.clone())
    }
}

pub struct CaptureBatch {
    pub killfeed: Option<RoiFrame>,
    pub squad_hud: Option<RoiFrame>,
    pub match_id: Option<RoiFrame>,
    pub note: Option<String>,
}

/// Captures the killfeed ROI from the selected monitor using DXGI Desktop Duplication,
/// falling back to GDI BitBlt if DXGI duplication is unavailable.
pub struct ScreenCapturer {
    dxgi: Option<DxgiState>,
    monitors: Vec<MonitorInfo>,
    monitor_index: usize,
    letterbox_16_9: bool,
    last_init_error: Option<String>,
    last_logged_init_error: Option<String>,
    dxgi_retry_delay_secs: u64,
    last_init_attempt: Option<Instant>,
    last_frame: Option<RoiFrame>,
    last_frame_at: Option<Instant>,
}

struct DxgiState {
    _device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    hud_staging: ID3D11Texture2D,
    match_id_staging: ID3D11Texture2D,
    screen_w: u32,
    screen_h: u32,
    roi_x: u32,
    roi_y: u32,
    roi_w: u32,
    roi_h: u32,
    hud_x: u32,
    hud_y: u32,
    hud_w: u32,
    hud_h: u32,
    mid_x: u32,
    mid_y: u32,
    mid_w: u32,
    mid_h: u32,
}

impl ScreenCapturer {
    pub fn new(monitor_index: usize, letterbox_16_9: bool) -> Self {
        let monitors = enumerate_monitors();
        let clamped_idx = monitor_index.min(monitors.len().saturating_sub(1));
        let mon = &monitors[clamped_idx];
        let (dxgi, last_init_error) = match DxgiState::init(mon, letterbox_16_9) {
            Ok(d) => (Some(d), None),
            Err(e) => (None, Some(e)),
        };
        let last_logged_init_error = last_init_error.clone();
        Self {
            dxgi,
            monitors,
            monitor_index: clamped_idx,
            letterbox_16_9,
            last_init_error,
            last_logged_init_error,
            dxgi_retry_delay_secs: 5,
            last_init_attempt: Some(Instant::now()),
            last_frame: None,
            last_frame_at: None,
        }
    }

    pub fn monitors(&self) -> &[MonitorInfo] {
        &self.monitors
    }

    pub fn active_monitor_index(&self) -> usize {
        self.monitor_index.min(self.monitors.len().saturating_sub(1))
    }

    fn active_monitor(&self) -> &MonitorInfo {
        &self.monitors[self.active_monitor_index()]
    }

    /// Updates target monitor and 16:9 letterbox compensation. Re-initializes DXGI if changed.
    pub fn configure(&mut self, monitor_index: usize, letterbox_16_9: bool) -> Option<String> {
        let prev_mon = self.active_monitor();
        let prev_geom = (prev_mon.left, prev_mon.top, prev_mon.width, prev_mon.height);
        let fresh = enumerate_monitors();
        if !fresh.is_empty() {
            self.monitors = fresh;
        }
        let clamped = monitor_index.min(self.monitors.len().saturating_sub(1));
        let next_mon = &self.monitors[clamped];
        let next_geom = (next_mon.left, next_mon.top, next_mon.width, next_mon.height);
        if self.monitor_index == clamped
            && self.letterbox_16_9 == letterbox_16_9
            && prev_geom == next_geom
        {
            return None;
        }
        // Release the existing IDXGIOutputDuplication BEFORE calling DuplicateOutput again
        // (Windows rejects a second duplication on the same output with E_INVALIDARG).
        self.dxgi = None;
        self.monitor_index = clamped;
        self.letterbox_16_9 = letterbox_16_9;
        self.last_frame = None;
        self.last_frame_at = None;
        self.dxgi_retry_delay_secs = 2;
        self.last_init_attempt = Some(Instant::now());
        let mon = self.active_monitor().clone();
        match DxgiState::init(&mon, letterbox_16_9) {
            Ok(d) => {
                self.dxgi = Some(d);
                self.last_init_error = None;
                self.last_logged_init_error = None;
            }
            Err(e) => {
                self.dxgi = None;
                self.last_init_error = Some(e.clone());
                self.last_logged_init_error = Some(e);
                self.dxgi_retry_delay_secs = 5;
            }
        }
        Some(self.backend_summary(false))
    }

    pub fn backend_summary(&self, is_en: bool) -> String {
        let lb = if self.letterbox_16_9 {
            ", 16:9-letterbox"
        } else {
            ""
        };
        let mon_word = if is_en { "Monitor" } else { "Монитор" };
        let mon_num = self.active_monitor_index() + 1;
        if let Some(d) = &self.dxgi {
            format!(
                "DXGI · {mon_word} {mon_num} ({}×{}, ROI {},{} {}×{}{lb})",
                d.screen_w, d.screen_h, d.roi_x, d.roi_y, d.roi_w, d.roi_h
            )
        } else {
            let mon = self.active_monitor();
            let (rx, ry, rw, rh) = compute_roi_rect(mon.width, mon.height, self.letterbox_16_9);
            let reason = self.last_init_error.as_deref().unwrap_or("unknown");
            format!(
                "GDI fallback · {mon_word} {mon_num} ({}×{}, ROI {rx},{ry} {rw}×{rh}{lb}; dxgi={reason})",
                mon.width, mon.height
            )
        }
    }

    fn refresh_monitors(&mut self) {
        let fresh = enumerate_monitors();
        if !fresh.is_empty() {
            self.monitors = fresh;
            self.monitor_index = self.monitor_index.min(self.monitors.len().saturating_sub(1));
        }
    }

    pub fn capture_roi(
        &mut self,
        capture_hud: bool,
        capture_match_id: bool,
    ) -> Result<CaptureBatch, String> {
        let mut note = None;
        let retry_due = self.last_init_attempt.is_none_or(|t| {
            t.elapsed() >= Duration::from_secs(self.dxgi_retry_delay_secs)
        });
        if self.dxgi.is_none() && retry_due {
            self.last_init_attempt = Some(Instant::now());
            self.refresh_monitors();
            let mon = self.active_monitor().clone();
            match DxgiState::init(&mon, self.letterbox_16_9) {
                Ok(state) => {
                    note = Some(format!(
                        "DXGI reinit OK ({}x{}, ROI {},{} {}x{})",
                        state.screen_w,
                        state.screen_h,
                        state.roi_x,
                        state.roi_y,
                        state.roi_w,
                        state.roi_h
                    ));
                    self.dxgi = Some(state);
                    self.last_init_error = None;
                    self.last_logged_init_error = None;
                    self.dxgi_retry_delay_secs = 2;
                }
                Err(e) => {
                    self.last_init_error = Some(e.clone());
                    // Exponential backoff (2s -> 5s -> 15s -> 30s -> 60s) + log only on error change
                    self.dxgi_retry_delay_secs = match self.dxgi_retry_delay_secs {
                        0..=2 => 5,
                        3..=5 => 15,
                        6..=15 => 30,
                        _ => 60,
                    };
                    if self.last_logged_init_error.as_deref() != Some(e.as_str()) {
                        self.last_logged_init_error = Some(e.clone());
                        note = Some(format!("DXGI init failed (using GDI fallback): {e}"));
                    }
                }
            }
        }

        if let Some(state) = self.dxgi.as_mut() {
            match state.grab_frame(capture_hud, capture_match_id) {
                Ok(Some((frame, hud_frame, mid_frame))) => {
                    if self.last_frame_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
                        self.last_frame = Some(frame.clone());
                        self.last_frame_at = Some(Instant::now());
                    }
                    return Ok(CaptureBatch {
                        killfeed: Some(frame),
                        squad_hud: hud_frame,
                        match_id: mid_frame,
                        note,
                    });
                }
                Ok(None) => {
                    return Ok(CaptureBatch {
                        killfeed: None,
                        squad_hud: None,
                        match_id: None,
                        note,
                    });
                }
                Err(DxgiErr::AccessLost) => {
                    self.dxgi = None;
                    self.dxgi_retry_delay_secs = 2;
                    self.last_logged_init_error = None;
                    self.last_init_attempt = None;
                    self.refresh_monitors();
                    note = Some(
                        "DXGI_ERROR_ACCESS_LOST (display mode switch) -> will reinit".into(),
                    );
                }
                Err(DxgiErr::Other(e)) => {
                    self.dxgi = None;
                    self.dxgi_retry_delay_secs = 5;
                    self.last_init_attempt = Some(Instant::now());
                    self.last_init_error = Some(e.clone());
                    self.last_logged_init_error = Some(e.clone());
                    note = Some(format!("DXGI error -> fallback to GDI: {e}"));
                }
            }
        }

        let mon = self.active_monitor().clone();
        let kf = capture_rect_gdi(
            &mon,
            compute_roi_rect(mon.width, mon.height, self.letterbox_16_9),
            ROI_W,
            FULL_ROI_H,
        )?;
        if self.last_frame_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
            self.last_frame = Some(kf.clone());
            self.last_frame_at = Some(Instant::now());
        }
        let hud = if capture_hud {
            capture_rect_gdi(
                &mon,
                compute_hud_rect(mon.width, mon.height, self.letterbox_16_9),
                HUD_W,
                HUD_H,
            )
            .ok()
        } else {
            None
        };
        let match_id = if capture_match_id {
            capture_rect_gdi(
                &mon,
                compute_match_id_rect(mon.width, mon.height, self.letterbox_16_9),
                MATCH_ID_W,
                MATCH_ID_H,
            )
            .ok()
        } else {
            None
        };
        Ok(CaptureBatch {
            killfeed: Some(kf),
            squad_hud: hud,
            match_id,
            note,
        })
    }

    /// Captures a single 600x264 PNG preview (ALIVE + killfeed) of the currently configured ROI for Settings verification.
    pub fn capture_preview_png(&mut self) -> Result<(Vec<u8>, RoiFrame), String> {
        let frame = match self.capture_roi(false, false) {
            Ok(CaptureBatch {
                killfeed: Some(f), ..
            }) => f,
            _ => {
                let mon = self.active_monitor().clone();
                if let Ok(f) = capture_rect_gdi(
                    &mon,
                    compute_roi_rect(mon.width, mon.height, self.letterbox_16_9),
                    ROI_W,
                    FULL_ROI_H,
                ) {
                    f
                } else if let Some(last) = &self.last_frame {
                    last.clone()
                } else {
                    return Err("Failed to capture ROI frame".into());
                }
            }
        };
        let mut out = Cursor::new(Vec::new());
        PngEncoder::new(&mut out)
            .write_image(
                &frame.rgb,
                frame.width as u32,
                frame.height as u32,
                ExtendedColorType::Rgb8,
            )
            .map_err(|e| format!("PNG encode failed: {e}"))?;
        Ok((out.into_inner(), frame))
    }
}

enum DxgiErr {
    AccessLost,
    Other(String),
}

type GrabbedFrames = (RoiFrame, Option<RoiFrame>, Option<RoiFrame>);

struct CopyRegion {
    rx: u32,
    ry: u32,
    rw: u32,
    rh: u32,
    dst_w: usize,
    dst_h: usize,
}

struct MappedTextureGuard<'a> {
    context: &'a ID3D11DeviceContext,
    staging: &'a ID3D11Texture2D,
}

impl Drop for MappedTextureGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            self.context.Unmap(self.staging, 0);
        }
    }
}

impl DxgiState {
    fn init(mon: &MonitorInfo, letterbox_16_9: bool) -> Result<Self, String> {
        unsafe {
            // Enumerate ALL DXGI adapters (supports multi-GPU / hybrid laptops) to find the exact output
            // whose DesktopCoordinates match `mon`. Never silently fall back to output 0 (wrong monitor)!
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1: {e}"))?;

            let mut found_pair: Option<(IDXGIAdapter, windows::Win32::Graphics::Dxgi::IDXGIOutput)> =
                None;
            for a_idx in 0..8u32 {
                let Ok(adapter1) = factory.EnumAdapters1(a_idx) else {
                    break;
                };
                for o_idx in 0..8u32 {
                    let Ok(out) = adapter1.EnumOutputs(o_idx) else {
                        break;
                    };
                    if let Ok(d) = out.GetDesc() {
                        let rc = d.DesktopCoordinates;
                        if rc.left == mon.left
                            && rc.top == mon.top
                            && (rc.right - rc.left) as u32 == mon.width
                            && (rc.bottom - rc.top) as u32 == mon.height
                        {
                            let base_adapter: IDXGIAdapter =
                                adapter1.cast().map_err(|e| e.to_string())?;
                            found_pair = Some((base_adapter, out));
                            break;
                        }
                    }
                }
                if found_pair.is_some() {
                    break;
                }
            }

            let (adapter_opt, output) = match found_pair {
                Some((a, o)) => (Some(a), o),
                None => {
                    return Err(format!(
                        "DXGI output matching monitor {} ({}x{} at {},{}) not found",
                        mon.index + 1,
                        mon.width,
                        mon.height,
                        mon.left,
                        mon.top
                    ));
                }
            };

            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let driver_type = if adapter_opt.is_some() {
                D3D_DRIVER_TYPE_UNKNOWN
            } else {
                D3D_DRIVER_TYPE_HARDWARE
            };
            D3D11CreateDevice(
                adapter_opt.as_ref(),
                driver_type,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| format!("D3D11CreateDevice: {e}"))?;
            let device = device.ok_or("No D3D11 device")?;
            let context = context.ok_or("No D3D11 context")?;

            // Re-query the matching output directly from `device`'s own IDXGIAdapter so device & output
            // belong to the exact same adapter instance (avoids adapter mismatch issues on hybrid GPUs).
            let dxgi_device: IDXGIDevice = device.cast().map_err(|e| e.to_string())?;
            let dev_adapter = dxgi_device.GetAdapter().map_err(|e| e.to_string())?;
            let mut dev_output = None;
            for o_idx in 0..8u32 {
                let Ok(out) = dev_adapter.EnumOutputs(o_idx) else {
                    break;
                };
                if let Ok(d) = out.GetDesc() {
                    let rc = d.DesktopCoordinates;
                    if rc.left == mon.left
                        && rc.top == mon.top
                        && (rc.right - rc.left) as u32 == mon.width
                        && (rc.bottom - rc.top) as u32 == mon.height
                    {
                        dev_output = Some(out);
                        break;
                    }
                }
            }
            let output = dev_output.unwrap_or(output);

            let desc = output.GetDesc().map_err(|e| e.to_string())?;
            let screen_w = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left) as u32;
            let screen_h = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top) as u32;
            let output1: IDXGIOutput1 = output.cast().map_err(|e| e.to_string())?;
            let duplication = output1
                .DuplicateOutput(&device)
                .map_err(|e| format!("DuplicateOutput: {e}"))?;
            let dupl_desc = duplication.GetDesc();
            if dupl_desc.Rotation != DXGI_MODE_ROTATION_IDENTITY
                || dupl_desc.ModeDesc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
                || dupl_desc.ModeDesc.Width != screen_w
                || dupl_desc.ModeDesc.Height != screen_h
            {
                return Err(format!(
                    "Unsupported DXGI output mode: {}x{} fmt={:?} rot={:?}",
                    dupl_desc.ModeDesc.Width,
                    dupl_desc.ModeDesc.Height,
                    dupl_desc.ModeDesc.Format,
                    dupl_desc.Rotation
                ));
            }

            let (roi_x, roi_y, roi_w, roi_h) = compute_roi_rect(screen_w, screen_h, letterbox_16_9);
            let (hud_x, hud_y, hud_w, hud_h) = compute_hud_rect(screen_w, screen_h, letterbox_16_9);
            let (mid_x, mid_y, mid_w, mid_h) =
                compute_match_id_rect(screen_w, screen_h, letterbox_16_9);

            let make_staging = |w: u32, h: u32| -> Result<ID3D11Texture2D, String> {
                let tex_desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut tex: Option<ID3D11Texture2D> = None;
                device
                    .CreateTexture2D(&tex_desc, None, Some(&mut tex))
                    .map_err(|e| format!("CreateTexture2D: {e}"))?;
                tex.ok_or_else(|| "No staging texture".to_string())
            };

            let staging = make_staging(roi_w, roi_h)?;
            let hud_staging = make_staging(hud_w, hud_h)?;
            let match_id_staging = make_staging(mid_w, mid_h)?;

            Ok(Self {
                _device: device,
                context,
                duplication,
                staging,
                hud_staging,
                match_id_staging,
                screen_w,
                screen_h,
                roi_x,
                roi_y,
                roi_w,
                roi_h,
                hud_x,
                hud_y,
                hud_w,
                hud_h,
                mid_x,
                mid_y,
                mid_w,
                mid_h,
            })
        }
    }

    unsafe fn copy_region_to_frame(
        &self,
        tex: &ID3D11Texture2D,
        staging: &ID3D11Texture2D,
        region: CopyRegion,
    ) -> Result<RoiFrame, DxgiErr> {
        let src_right = (region.rx + region.rw).min(self.screen_w);
        let src_bottom = (region.ry + region.rh).min(self.screen_h);
        if src_right <= region.rx || src_bottom <= region.ry {
            return Err(DxgiErr::Other("Empty DXGI copy region".into()));
        }
        let src_box = D3D11_BOX {
            left: region.rx,
            top: region.ry,
            front: 0,
            right: src_right,
            bottom: src_bottom,
            back: 1,
        };
        self.context
            .CopySubresourceRegion(staging, 0, 0, 0, 0, tex, 0, Some(&src_box));

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        self.context
            .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| DxgiErr::Other(e.to_string()))?;
        let _unmap_guard = MappedTextureGuard {
            context: &self.context,
            staging,
        };

        let pitch = mapped.RowPitch as usize;
        let rw_u = (src_right - region.rx) as usize;
        let rh_u = (src_bottom - region.ry) as usize;
        let row_bytes = rw_u
            .checked_mul(4)
            .ok_or_else(|| DxgiErr::Other("DXGI row byte overflow".into()))?;
        let slice_len = rh_u
            .checked_sub(1)
            .and_then(|rows| rows.checked_mul(pitch))
            .and_then(|v| v.checked_add(row_bytes))
            .ok_or_else(|| DxgiErr::Other("Invalid DXGI mapped subresource".into()))?;
        let rgb_len = rw_u
            .checked_mul(rh_u)
            .and_then(|n| n.checked_mul(3))
            .ok_or_else(|| DxgiErr::Other("DXGI RGB size overflow".into()))?;
        if mapped.pData.is_null() || pitch < row_bytes || rw_u == 0 || rh_u == 0 {
            return Err(DxgiErr::Other("Invalid DXGI mapped subresource".into()));
        }
        let data = std::slice::from_raw_parts(mapped.pData as *const u8, slice_len);
        let mut raw_rgb = vec![0u8; rgb_len];
        for y in 0..rh_u {
            let srow = y * pitch;
            let drow = y * rw_u * 3;
            for x in 0..rw_u {
                let sp = srow + x * 4;
                let dp = drow + x * 3;
                raw_rgb[dp] = data[sp + 2];
                raw_rgb[dp + 1] = data[sp + 1];
                raw_rgb[dp + 2] = data[sp];
            }
        }
        drop(_unmap_guard);
        Ok(resize_rgb_bilinear(
            raw_rgb,
            rw_u,
            rh_u,
            region.dst_w,
            region.dst_h,
        ))
    }

    fn grab_frame(
        &mut self,
        capture_hud: bool,
        capture_match_id: bool,
    ) -> Result<Option<GrabbedFrames>, DxgiErr> {
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            let res = self.duplication.AcquireNextFrame(80, &mut info, &mut resource);
            if let Err(e) = res {
                let code = e.code();
                if code == DXGI_ERROR_WAIT_TIMEOUT {
                    return Ok(None);
                }
                if code == DXGI_ERROR_ACCESS_LOST {
                    return Err(DxgiErr::AccessLost);
                }
                return Err(DxgiErr::Other(e.to_string()));
            }

            if info.LastPresentTime == 0 {
                drop(resource);
                let _ = self.duplication.ReleaseFrame();
                return Ok(None);
            }

            let copy_result = (|| -> Result<GrabbedFrames, DxgiErr> {
                let res_obj = resource.ok_or_else(|| DxgiErr::Other("Empty resource".into()))?;
                let tex: ID3D11Texture2D = res_obj
                    .cast()
                    .map_err(|e| DxgiErr::Other(e.to_string()))?;

                let kf = self.copy_region_to_frame(
                    &tex,
                    &self.staging,
                    CopyRegion {
                        rx: self.roi_x,
                        ry: self.roi_y,
                        rw: self.roi_w,
                        rh: self.roi_h,
                        dst_w: ROI_W,
                        dst_h: FULL_ROI_H,
                    },
                )?;
                let hud = if capture_hud {
                    self.copy_region_to_frame(
                        &tex,
                        &self.hud_staging,
                        CopyRegion {
                            rx: self.hud_x,
                            ry: self.hud_y,
                            rw: self.hud_w,
                            rh: self.hud_h,
                            dst_w: HUD_W,
                            dst_h: HUD_H,
                        },
                    )
                    .ok()
                } else {
                    None
                };
                let mid = if capture_match_id {
                    self.copy_region_to_frame(
                        &tex,
                        &self.match_id_staging,
                        CopyRegion {
                            rx: self.mid_x,
                            ry: self.mid_y,
                            rw: self.mid_w,
                            rh: self.mid_h,
                            dst_w: MATCH_ID_W,
                            dst_h: MATCH_ID_H,
                        },
                    )
                    .ok()
                } else {
                    None
                };
                Ok((kf, hud, mid))
            })();

            let _ = self.duplication.ReleaseFrame();
            copy_result.map(Some)
        }
    }
}

fn capture_rect_gdi(
    mon: &MonitorInfo,
    rect: (u32, u32, u32, u32),
    dst_w: usize,
    dst_h: usize,
) -> Result<RoiFrame, String> {
    unsafe {
        let (rx, ry, rw, rh) = rect;
        if rw == 0 || rh == 0 {
            return Err("Empty GDI capture rect".into());
        }
        let rw_u = rw as usize;
        let rh_u = rh as usize;
        let px_count = rw_u
            .checked_mul(rh_u)
            .ok_or_else(|| "GDI capture size overflow".to_string())?;
        let bgra_len = px_count
            .checked_mul(4)
            .ok_or_else(|| "GDI BGRA buffer overflow".to_string())?;
        let rgb_len = px_count
            .checked_mul(3)
            .ok_or_else(|| "GDI RGB buffer overflow".to_string())?;

        let hdc_screen = GetDC(HWND(std::ptr::null_mut()));
        if hdc_screen.is_invalid() {
            return Err("GetDC failed".into());
        }
        let hdc_mem = CreateCompatibleDC(hdc_screen);
        if hdc_mem.is_invalid() {
            ReleaseDC(HWND(std::ptr::null_mut()), hdc_screen);
            return Err("CreateCompatibleDC failed".into());
        }
        let hbm = CreateCompatibleBitmap(hdc_screen, rw as i32, rh as i32);
        if hbm.is_invalid() {
            let _ = DeleteDC(hdc_mem);
            ReleaseDC(HWND(std::ptr::null_mut()), hdc_screen);
            return Err("CreateCompatibleBitmap failed".into());
        }
        let old = SelectObject(hdc_mem, hbm);

        let ok = !old.is_invalid()
            && BitBlt(
                hdc_mem,
                0,
                0,
                rw as i32,
                rh as i32,
                hdc_screen,
                mon.left + rx as i32,
                mon.top + ry as i32,
                SRCCOPY,
            )
            .is_ok();

        // Win32 contract: hbm must be deselected from hdc_mem BEFORE calling GetDIBits.
        if !old.is_invalid() {
            SelectObject(hdc_mem, old);
        }

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: rw as i32,
                biHeight: -(rh as i32), // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bgra = vec![0u8; bgra_len];
        let dib_lines = if ok {
            GetDIBits(
                hdc_mem,
                hbm,
                0,
                rh,
                Some(bgra.as_mut_ptr() as *mut _),
                &mut bmi,
                DIB_RGB_COLORS,
            )
        } else {
            0
        };

        let _ = DeleteObject(hbm);
        let _ = DeleteDC(hdc_mem);
        ReleaseDC(HWND(std::ptr::null_mut()), hdc_screen);

        if !ok {
            return Err("BitBlt failed".into());
        }
        if dib_lines != rh as i32 {
            return Err("GetDIBits failed".into());
        }

        let mut raw_rgb = vec![0u8; rgb_len];
        for i in 0..px_count {
            raw_rgb[i * 3] = bgra[i * 4 + 2];
            raw_rgb[i * 3 + 1] = bgra[i * 4 + 1];
            raw_rgb[i * 3 + 2] = bgra[i * 4];
        }
        Ok(resize_rgb_bilinear(raw_rgb, rw_u, rh_u, dst_w, dst_h))
    }
}

fn viewport_16_9(screen_w: u32, screen_h: u32, letterbox_16_9: bool) -> (f64, f64, f64, f64) {
    if letterbox_16_9 {
        let aspect = screen_w as f64 / screen_h.max(1) as f64;
        let target = 16.0 / 9.0;
        if aspect < target - 0.02 {
            let vh = (screen_w as f64 / target).round();
            let vy = ((screen_h as f64 - vh) / 2.0).max(0.0);
            return (0.0, vy, screen_w as f64, vh);
        } else if aspect > target + 0.02 {
            let vw = (screen_h as f64 * target).round();
            let vx = ((screen_w as f64 - vw) / 2.0).max(0.0);
            return (vx, 0.0, vw, screen_h as f64);
        }
    }
    (0.0, 0.0, screen_w as f64, screen_h as f64)
}

fn clamp_rect(screen_w: u32, screen_h: u32, rx: u32, ry: u32, rw: u32, rh: u32) -> (u32, u32, u32, u32) {
    if screen_w == 0 || screen_h == 0 {
        return (0, 0, 0, 0);
    }
    let rx = rx.min(screen_w - 1);
    let ry = ry.min(screen_h - 1);
    let rw = rw.max(1).min(screen_w - rx);
    let rh = rh.max(1).min(screen_h - ry);
    (rx, ry, rw, rh)
}

/// Computes the combined ALIVE + killfeed ROI rect using uniform HUD scale anchored top-right
/// (matches 1320, 16, 600, 264 at 1920x1080 and preserves aspect on native 21:9/32:9/16:10).
pub fn compute_roi_rect(screen_w: u32, screen_h: u32, letterbox_16_9: bool) -> (u32, u32, u32, u32) {
    let (vx, vy, vw, vh) = viewport_16_9(screen_w, screen_h, letterbox_16_9);
    let s = (vw / 1920.0).min(vh / 1080.0);
    let rw = (600.0 * s).round() as u32;
    let rh = (264.0 * s).round() as u32;
    let rx = (vx + vw - 600.0 * s).round() as u32;
    let ry = (vy + 16.0 * s).round() as u32;
    clamp_rect(screen_w, screen_h, rx, ry, rw, rh)
}

/// Computes the bottom-left squad roster HUD rect using uniform HUD scale anchored bottom-left
/// (matches 0, 860, 360, 220 at 1920x1080).
pub fn compute_hud_rect(screen_w: u32, screen_h: u32, letterbox_16_9: bool) -> (u32, u32, u32, u32) {
    let (vx, vy, vw, vh) = viewport_16_9(screen_w, screen_h, letterbox_16_9);
    let s = (vw / 1920.0).min(vh / 1080.0);
    let rw = (360.0 * s).round() as u32;
    let rh = (220.0 * s).round() as u32;
    let rx = vx.round() as u32;
    let ry = (vy + vh - 220.0 * s).round() as u32;
    clamp_rect(screen_w, screen_h, rx, ry, rw, rh)
}

/// Computes the bottom-right watermark rect strictly BELOW the minimap (`<Nick> - <Version> - <six-character alphanumeric MatchID>`),
/// calibrated to x=1480, y=1050, 430x24 at 1920x1080 and anchored bottom-right with uniform HUD scale.
pub fn compute_match_id_rect(
    screen_w: u32,
    screen_h: u32,
    letterbox_16_9: bool,
) -> (u32, u32, u32, u32) {
    let (vx, vy, vw, vh) = viewport_16_9(screen_w, screen_h, letterbox_16_9);
    let s = (vw / 1920.0).min(vh / 1080.0);
    let rw = (430.0 * s).round() as u32;
    let rh = (24.0 * s).round() as u32;
    let rx = (vx + vw - 440.0 * s).round() as u32;
    let ry = (vy + vh - 30.0 * s).round() as u32;
    clamp_rect(screen_w, screen_h, rx, ry, rw, rh)
}

fn resize_rgb_bilinear(src: Vec<u8>, sw: usize, sh: usize, dst_w: usize, dst_h: usize) -> RoiFrame {
    let expected_src = sw.saturating_mul(sh).saturating_mul(3);
    let expected_dst = dst_w.saturating_mul(dst_h).saturating_mul(3);
    if sw == 0 || sh == 0 || dst_w == 0 || dst_h == 0 || src.len() < expected_src {
        return RoiFrame {
            width: dst_w,
            height: dst_h,
            rgb: vec![0u8; expected_dst],
        };
    }
    if sw == dst_w && sh == dst_h && src.len() == expected_dst {
        return RoiFrame {
            width: dst_w,
            height: dst_h,
            rgb: src,
        };
    }
    let mut dst = vec![0u8; expected_dst];
    let sx_scale = sw as f32 / dst_w as f32;
    let sy_scale = sh as f32 / dst_h as f32;
    let x_lut: Vec<(usize, usize, f32)> = (0..dst_w)
        .map(|x| {
            let sx = ((x as f32 + 0.5) * sx_scale - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = sx.floor() as usize;
            let x1 = (x0 + 1).min(sw - 1);
            (x0 * 3, x1 * 3, sx - x0 as f32)
        })
        .collect();
    let src_stride = sw * 3;
    for y in 0..dst_h {
        let sy = ((y as f32 + 0.5) * sy_scale - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = sy.floor() as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let fy = sy - y0 as f32;
        let row0 = y0 * src_stride;
        let row1 = y1 * src_stride;
        let drow = y * dst_w * 3;
        for (x, &(ox0, ox1, fx)) in x_lut.iter().enumerate() {
            let dp = drow + x * 3;
            for c in 0..3 {
                let p00 = src[row0 + ox0 + c] as f32;
                let p10 = src[row0 + ox1 + c] as f32;
                let p01 = src[row1 + ox0 + c] as f32;
                let p11 = src[row1 + ox1 + c] as f32;
                let top = p00 + (p10 - p00) * fx;
                let bot = p01 + (p11 - p01) * fx;
                dst[dp + c] = (top + (bot - top) * fy).clamp(0.0, 255.0) as u8;
            }
        }
    }
    RoiFrame {
        width: dst_w,
        height: dst_h,
        rgb: dst,
    }
}

/// Outcome of reading the next decoded frame from `ffmpeg`.
#[derive(Debug)]
pub enum VideoFrameRead {
    Frame(u64, RoiFrame),
    Eof,
    Error(String),
}

/// Streams normalized 600x264 RGB24 ROI frames from an MP4/MKV video file via ffmpeg.
pub struct VideoCapturer {
    child: Child,
    fps: f64,
    start_ms: u64,
    frame_index: u64,
    first_frame: Option<(u64, RoiFrame)>,
}

impl VideoCapturer {
    pub fn open_with_first_frame(video_path: &Path, fps: f64, start_sec: u64) -> Result<Self, String> {
        let mut video = Self::open_at(video_path, fps, start_sec)?;
        let frame = match video.next_frame() {
            VideoFrameRead::Frame(ts, f) => (ts, f),
            VideoFrameRead::Eof => {
                return Err(format!("FFmpeg could not decode a video frame at {start_sec}s."));
            }
            VideoFrameRead::Error(e) => return Err(e),
        };
        video.first_frame = Some(frame);
        Ok(video)
    }

    #[cfg(test)]
    fn from_child(child: Child, fps: f64) -> Self {
        Self {
            child,
            fps,
            start_ms: 0,
            frame_index: 0,
            first_frame: None,
        }
    }

    pub fn open(video_path: &Path, fps: f64) -> Result<Self, String> {
        Self::open_with_first_frame(video_path, fps, 0)
    }

    fn open_at(video_path: &Path, fps: f64, start_sec: u64) -> Result<Self, String> {
        if !fps.is_finite() || fps <= 0.0 {
            return Err("Invalid video FPS".to_string());
        }
        let safe_input = safe_local_video_arg(video_path)
            .ok_or_else(|| "Video file not found".to_string())?;
        let start_sec = start_sec.min(MAX_VIDEO_SEEK_SECS);
        let ffmpeg = find_ffmpeg().ok_or_else(|| {
            "ffmpeg.exe not found (needed only for Video Test mode; put ffmpeg.exe in PATH or next to app)"
                .to_string()
        })?;

        let vf = format!(
            "fps={fps},crop=w=max(1\\,round({ROI_W}*min(iw/1920\\,ih/1080))):h=max(1\\,round({FULL_ROI_H}*min(iw/1920\\,ih/1080))):x=max(0\\,iw-out_w):y=round(16*min(iw/1920\\,ih/1080)):exact=1,scale={ROI_W}:{FULL_ROI_H}"
        );
        #[cfg(windows)]
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let mut cmd = Command::new(&ffmpeg);
        cmd.args([
            "-nostdin",
            "-hide_banner",
            // A damaged input can otherwise end on a whole RGB frame with exit code 0.
            "-xerror",
            "-loglevel",
            "error",
            "-protocol_whitelist",
            "file",
        ]);
        if start_sec > 0 {
            cmd.args(["-ss", &start_sec.to_string()]);
        }
        cmd.arg("-i")
            .arg(&safe_input)
            .args([
                "-vf",
                &vf,
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgb24",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let child = cmd
            .spawn()
            .map_err(|e| format!("Failed to start ffmpeg: {e}"))?;

        Ok(Self {
            child,
            fps,
            start_ms: start_sec.saturating_mul(1000),
            frame_index: 0,
            first_frame: None,
        })
    }

    pub fn fps(&self) -> f64 {
        self.fps
    }

    pub fn next_frame(&mut self) -> VideoFrameRead {
        if let Some((ts_ms, frame)) = self.first_frame.take() {
            return VideoFrameRead::Frame(ts_ms, frame);
        }
        let Some(mut stdout) = self.child.stdout.take() else {
            return VideoFrameRead::Eof;
        };
        let mut buf = vec![0u8; ROI_W * FULL_ROI_H * 3];
        let mut filled = 0usize;
        while filled < buf.len() {
            match stdout.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    drop(stdout);
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return VideoFrameRead::Error(format!("Video read error: {e}"));
                }
            }
        }
        if filled == buf.len() {
            self.child.stdout = Some(stdout);
            let ts_ms = self
                .start_ms
                .saturating_add(((self.frame_index as f64 / self.fps) * 1000.0) as u64);
            self.frame_index += 1;
            return VideoFrameRead::Frame(
                ts_ms,
                RoiFrame {
                    width: ROI_W,
                    height: FULL_ROI_H,
                    rgb: buf,
                },
            );
        }
        drop(stdout);
        let status = self.child.wait();
        if filled > 0 {
            let suffix = match status {
                Ok(s) if !s.success() => match s.code() {
                    Some(c) => format!(" (decoder exited with code {c})"),
                    None => " (decoder terminated abnormally)".to_string(),
                },
                Err(e) => format!(" ({e})"),
                _ => String::new(),
            };
            return VideoFrameRead::Error(format!(
                "Incomplete video frame ({filled}/{} bytes){suffix}",
                buf.len()
            ));
        }
        match status {
            Ok(s) if s.success() => VideoFrameRead::Eof,
            Ok(s) => VideoFrameRead::Error(match s.code() {
                Some(c) => format!("Video decoder exited with code {c}"),
                None => "Video decoder terminated abnormally".to_string(),
            }),
            Err(e) => VideoFrameRead::Error(format!("Video decoder wait failed: {e}")),
        }
    }
}

fn safe_local_video_arg(video_path: &Path) -> Option<PathBuf> {
    if !video_path.is_file() {
        return None;
    }
    if video_path.is_absolute() {
        Some(video_path.to_path_buf())
    } else {
        Some(Path::new(".").join(video_path))
    }
}

fn probe_video_crop(
    video_path: &Path,
    at_sec: u64,
    x_expr: &str,
    y_expr: &str,
    w: usize,
    h: usize,
) -> Option<RoiFrame> {
    let safe_input = safe_local_video_arg(video_path)?;
    let at_sec = at_sec.min(MAX_VIDEO_SEEK_SECS);
    let ffmpeg = find_ffmpeg()?;
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut cmd = Command::new(&ffmpeg);
    cmd.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-protocol_whitelist",
        "file",
    ]);
    if at_sec > 0 {
        cmd.args(["-ss", &at_sec.to_string()]);
    }
    cmd.arg("-i")
        .arg(&safe_input)
        .args([
            "-frames:v",
            "1",
            "-vf",
            &format!(
                "crop=w=max(1\\,round({w}*min(iw/1920\\,ih/1080))):h=max(1\\,round({h}*min(iw/1920\\,ih/1080))):x={x_expr}:y={y_expr}:exact=1,scale={w}:{h}"
            ),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let out = cmd.output().ok()?;
    let need = w * h * 3;
    if out.stdout.len() < need {
        return None;
    }
    Some(RoiFrame {
        width: w,
        height: h,
        rgb: out.stdout[..need].to_vec(),
    })
}

/// Fast one-shot ffmpeg extraction of the 360x220 bottom-left squad HUD at a given timestamp.
pub fn probe_video_squad_hud(video_path: &Path, at_sec: u64) -> Option<RoiFrame> {
    probe_video_crop(
        video_path,
        at_sec,
        "0",
        "max(0\\,ih-out_h)",
        HUD_W,
        HUD_H,
    )
}

/// Fast one-shot ffmpeg extraction of the 430x24 bottom-right Match ID watermark strictly below the minimap.
pub fn probe_video_match_id(video_path: &Path, at_sec: u64) -> Option<RoiFrame> {
    probe_video_crop(
        video_path,
        at_sec,
        "max(0\\,iw-round(440*min(iw/1920\\,ih/1080)))",
        "max(0\\,ih-round(30*min(iw/1920\\,ih/1080)))",
        MATCH_ID_W,
        MATCH_ID_H,
    )
}

impl Drop for VideoCapturer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn ffmpeg_available() -> bool {
    find_ffmpeg().is_some()
}

pub fn find_ffmpeg() -> Option<PathBuf> {
    if let Ok(env_path) = std::env::var("FFMPEG_PATH") {
        let p = PathBuf::from(env_path);
        if p.is_absolute() && p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let local = dir.join("ffmpeg.exe");
            if local.is_file() {
                return Some(local);
            }
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for p in std::env::split_paths(&path_var) {
            if !p.is_absolute() {
                continue;
            }
            let c = p.join("ffmpeg.exe");
            if c.is_file() {
                return Some(c);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roi_scales_proportionally_for_1080p_1440p_and_4k() {
        assert_eq!(compute_roi_rect(1920, 1080, false), (1320, 16, 600, 264));
        assert_eq!(compute_roi_rect(2560, 1440, false), (1760, 21, 800, 352));
        assert_eq!(compute_roi_rect(3840, 2160, false), (2640, 32, 1200, 528));

        assert_eq!(compute_match_id_rect(1920, 1080, false), (1480, 1050, 430, 24));
        assert_eq!(compute_match_id_rect(2560, 1440, false), (1973, 1400, 573, 32));
        assert_eq!(compute_match_id_rect(3840, 2160, false), (2960, 2100, 860, 48));
    }

    #[test]
    fn letterbox_inscribes_16_9_inside_ultrawide_and_16_10() {
        let (rx, ry, rw, rh) = compute_roi_rect(3440, 1440, true);
        // 16:9 width inside 1440p height is 2560, centered at vx = 440
        assert_eq!((rx, ry, rw, rh), (2200, 21, 800, 352));

        let (_, ry1610, _, _) = compute_roi_rect(1920, 1200, true);
        // 16:9 height inside 1920 width is 1080, centered at vy = 60 -> 60 + 16 = 76
        assert_eq!(ry1610, 76);

        // Native fullscreen ultrawide (21:9, 32:9) and 16:10 preserve uniform HUD aspect and anchor to corners
        assert_eq!(compute_roi_rect(3440, 1440, false), (2640, 21, 800, 352));
        assert_eq!(compute_hud_rect(3440, 1440, false), (0, 1147, 480, 293));
        assert_eq!(compute_match_id_rect(3440, 1440, false), (2853, 1400, 573, 32));
        assert_eq!(compute_roi_rect(5120, 1440, false), (4320, 21, 800, 352));
        assert_eq!(compute_hud_rect(1920, 1200, false), (0, 980, 360, 220));
    }

    #[test]
    fn degenerate_rect_and_resize_checks_are_safe() {
        assert_eq!(compute_roi_rect(0, 0, false), (0, 0, 0, 0));
        let (_, _, rw, rh) = compute_match_id_rect(16, 16, false);
        assert!(rw >= 1 && rh >= 1);
        let empty = resize_rgb_bilinear(Vec::new(), 0, 0, 4, 4);
        assert_eq!(empty.rgb.len(), 4 * 4 * 3);
    }

    #[test]
    fn video_capturer_distinguishes_eof_truncated_frame_and_nonzero_exit() {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let frame_bytes = ROI_W * FULL_ROI_H * 3;

            // 1) Clean EOF (0 bytes + exit 0)
            let child_eof = Command::new("cmd.exe")
                .args(["/c", "exit", "0"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .unwrap();
            let mut cap_eof = VideoCapturer::from_child(child_eof, 4.0);
            assert!(matches!(cap_eof.next_frame(), VideoFrameRead::Eof));

            // 2) Truncated frame (partial bytes before EOF)
            let child_trunc = Command::new("cmd.exe")
                .args(["/c", "echo", "partial"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .unwrap();
            let mut cap_trunc = VideoCapturer::from_child(child_trunc, 4.0);
            match cap_trunc.next_frame() {
                VideoFrameRead::Error(msg) => assert!(msg.contains("Incomplete video frame"), "{msg}"),
                other => panic!("expected truncated frame error, got {other:?}"),
            }

            // 3) One full frame followed by non-zero decoder exit code 7
            let ps_script = format!(
                "$s=[Console]::OpenStandardOutput();$b=New-Object byte[] {frame_bytes};$s.Write($b,0,$b.Length);$s.Flush();exit 7"
            );
            let child_err = Command::new("powershell.exe")
                .args(["-NoProfile", "-Command", &ps_script])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .unwrap();
            let mut cap_err = VideoCapturer::from_child(child_err, 4.0);
            assert!(matches!(cap_err.next_frame(), VideoFrameRead::Frame(0, _)));
            match cap_err.next_frame() {
                VideoFrameRead::Error(msg) => assert!(msg.contains("code 7"), "{msg}"),
                other => panic!("expected exit code 7 error, got {other:?}"),
            }
        }
    }
}
