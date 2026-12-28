use crate::icons::resize_bilinear;
use libloading::os::windows::{Library, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32};
use ort::{session::Session, value::Tensor};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

const MODEL: &[u8] = include_bytes!("../models/en_PP-OCRv5_rec_mobile.onnx");
const HEIGHT: usize = 48;

// Load the optional runtime before calling ort. Its normal error constructor
// already needs a working API, even when loading the DLL itself fails.
fn init_runtime() -> Result<(), Box<dyn std::error::Error>> {
    static RUNTIME: OnceLock<Library> = OnceLock::new();
    static READY: AtomicBool = AtomicBool::new(false);
    static INIT_LOCK: Mutex<()> = Mutex::new(());
    if READY.load(Ordering::Acquire) {
        return Ok(());
    }
    let _guard = INIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if READY.load(Ordering::Relaxed) {
        return Ok(());
    }
    let path = std::env::current_exe()?.with_file_name("onnxruntime.dll");
    // SAFETY: Use the ONNX Runtime C ABI and request exactly the API version
    // compiled into ort. Store the DLL handle in RUNTIME before registering
    // the global API so it stays loaded for the API's entire lifetime, and only
    // publish READY after ort::init().commit() completes.
    unsafe {
        let dll = Library::load_with_flags(path, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32)?;
        let get_base = dll.get::<unsafe extern "system" fn() -> *const ort::sys::OrtApiBase>("OrtGetApiBase")?;
        let base = get_base().as_ref().ok_or("Missing ONNX Runtime API")?;
        let api = (base.GetApi)(ort::sys::ORT_API_VERSION).as_ref().ok_or("Incompatible ONNX Runtime")?;
        let api_copy = api.clone();
        let _ = RUNTIME.set(dll);
        ort::set_api(api_copy);
        ort::init().with_telemetry(false).commit();
    }
    READY.store(true, Ordering::Release);
    Ok(())
}

pub struct NameReader {
    session: Session,
    alphabet: Vec<char>,
}

impl NameReader {
    pub fn new() -> Result<Self, Box<dyn std::error::Error>> {
        init_runtime()?;
        let session = Session::builder()?
            .with_intra_threads(1)?
            .with_inter_threads(1)?
            .with_intra_op_spinning(false)?
            .with_inter_op_spinning(false)?
            .commit_from_memory(MODEL)?;
        let keys = session.metadata()?.custom("character").ok_or("Missing OCR alphabet")?;
        // The embedded dictionary omits CTC blank (first) and space (last).
        let mut alphabet = vec!['\0'];
        for line in keys.lines() {
            alphabet.push(line.chars().next().ok_or("Empty OCR character")?);
        }
        alphabet.push(' ');
        Ok(Self { session, alphabet })
    }

    // The parser already located a 16 px high nickname. Use dynamic width to
    // avoid paying for a full-width recognition pass on short names.
    pub fn read(&mut self, rgb: &[u8], stride: usize, width: usize) -> ort::Result<String> {
        let Some((dst_w, input)) = prepare_input(rgb, stride, width) else {
            return Ok(String::new());
        };
        let tensor = Tensor::from_array(([1, 3, HEIGHT, dst_w], input))?;
        let output = self.session.run(ort::inputs![tensor])?;
        let first = output
            .values()
            .next()
            .ok_or_else(|| ort::Error::new("Missing OCR output tensor"))?;
        let (shape, scores) = first.try_extract_tensor::<f32>()?;
        if shape.len() != 3
            || shape[0] != 1
            || shape[2] != self.alphabet.len() as i64
        {
            return Err(ort::Error::new("Unexpected OCR output shape"));
        }
        Ok(decode(scores, &self.alphabet))
    }
}

fn prepare_input(rgb: &[u8], stride: usize, width: usize) -> Option<(usize, Vec<f32>)> {
    if stride == 0 || width < 2 || width > stride {
        return None;
    }
    let stride_bytes = stride.checked_mul(3)?;
    let row_bytes = width.checked_mul(3)?;
    let min_len = stride_bytes.checked_mul(15)?.checked_add(row_bytes)?;
    if rgb.len() < min_len {
        return None;
    }
    let rows = (0..16).map(|y| {
        let start = y * stride_bytes;
        &rgb[start..start + row_bytes]
    });
    let (mut lo, mut hi) = (255u8, 0u8);
    for row in rows.clone() {
        for &v in row {
            lo = lo.min(v);
            hi = hi.max(v);
        }
    }
    let range = hi.saturating_sub(lo);
    if range < 8 {
        return None;
    }
    let scale = 2.0 / range.max(32) as f32;
    let dst_w = width.checked_mul(HEIGHT)? / 16;
    if dst_w == 0 {
        return None;
    }
    let total_elems = dst_w.checked_mul(3 * HEIGHT)?;
    let mut input = Vec::with_capacity(total_elems);
    // RGB capture -> normalized BGR planes (NCHW).
    for channel in [2, 1, 0] {
        let plane: Vec<_> = rows
            .clone()
            .flat_map(|row| row.chunks_exact(3))
            .map(|px| (px[channel] - lo) as f32 * scale - 1.0)
            .collect();
        input.extend(resize_bilinear(&plane, width, 16, dst_w, HEIGHT));
    }
    Some((dst_w, input))
}

fn decode(scores: &[f32], alphabet: &[char]) -> String {
    let mut previous = 0;
    let mut text = String::new();
    let mut confidence = 0.0;
    let mut count = 0;
    for step in scores.chunks_exact(alphabet.len()) {
        let mut best = 0;
        for i in 1..step.len() {
            if step[i] > step[best] {
                best = i;
            }
        }
        if best != 0 && best != previous {
            text.push(alphabet[best]);
            confidence += step[best];
            count += 1;
        }
        previous = best;
    }
    if confidence < 0.5 * count as f32 {
        text.clear();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctc_keeps_double_letters_separated_by_blank() {
        let alphabet = ['\0', 'a', 'b', ' '];
        let mut scores = Vec::new();
        for index in [1, 1, 0, 1, 3, 2, 0] {
            let mut step = [0.0; 4];
            step[index] = 1.0;
            scores.extend(step);
        }
        assert_eq!(decode(&scores, &alphabet), "aa b");
        assert!(decode(&[0.2, 0.4, 0.2, 0.2], &alphabet).is_empty());
    }

    #[test]
    fn prepare_input_rejects_invalid_and_short_buffers() {
        let mut buf = vec![0u8; 4 * 16 * 3];
        buf[0] = 240;
        assert!(prepare_input(&buf, 0, 2).is_none());
        assert!(prepare_input(&buf, 4, 0).is_none());
        assert!(prepare_input(&buf, 4, 1).is_none());
        assert!(prepare_input(&buf, 4, 5).is_none());
        assert!(prepare_input(&buf[..10], 4, 2).is_none());
        let flat = vec![120u8; 4 * 16 * 3];
        assert!(prepare_input(&flat, 4, 2).is_none());
        let (dst_w, tensor) = prepare_input(&buf, 4, 2).unwrap();
        assert_eq!(dst_w, 6);
        assert_eq!(tensor.len(), 3 * HEIGHT * 6);
    }
}
