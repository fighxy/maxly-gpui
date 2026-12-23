//! One frame of a Lottie file, drawn by ThorVG (the official client's `lottie_player` uses it).
//!
//! The only `unsafe` is handing ThorVG a pixel buffer it writes during `draw`/`sync`. The buffer
//! stays in this function until the canvas is finished and dropped, then the pixels are copied out.

use std::cell::RefCell;

use thorvg::{ColorSpace, EngineOption, MimeType, Paint as _, Thorvg};

thread_local! {
    static ENGINE: RefCell<Option<Thorvg>> = const { RefCell::new(None) };
}

/// A small filled circle, used by the demo and the tests. 30 frames, 64×64.
pub const PULSE: &str = r#"{"v":"5.7.4","fr":30,"ip":0,"op":30,"w":64,"h":64,"nm":"pulse","ddd":0,"assets":[],"layers":[{"ddd":0,"ind":1,"ty":4,"nm":"dot","sr":1,"ks":{"o":{"a":0,"k":100},"r":{"a":0,"k":0},"p":{"a":0,"k":[32,32,0]},"a":{"a":0,"k":[0,0,0]},"s":{"a":1,"k":[{"t":0,"s":[70,70,100]},{"t":15,"s":[110,110,100]},{"t":29,"s":[70,70,100]}]}},"ao":0,"shapes":[{"ty":"el","d":1,"s":{"a":0,"k":[28,28]},"p":{"a":0,"k":[0,0]},"nm":"e"},{"ty":"fl","c":{"a":0,"k":[0.12,0.45,0.95,1]},"o":{"a":0,"k":100},"nm":"f"}],"ip":0,"op":30,"st":0,"bm":0}]}"#;

/// How many frames `json` has. `None` when ThorVG cannot read it.
pub fn frame_count(json: &[u8]) -> Option<u32> {
    with_engine(|engine| {
        let mut anim = engine.animation().ok()?;
        anim.picture_mut()
            .load_data(json, MimeType::Lottie, None)
            .ok()?;
        let total = anim.total_frame().ok()?;
        Some(total.max(1.0).floor() as u32)
    })
}

/// Frame `index` of `json` as tightly packed BGRA, `size` pixels square. `None` when it cannot
/// be drawn. The bytes are straight (not premultiplied) BGRA, which is what the window atlas
/// stores.
pub fn render_frame(json: &[u8], index: u32, size: u32) -> Option<Vec<u8>> {
    let mut frames = render_frames(json, size, Some(index))?;
    frames.pop()
}

/// A rasterized animation and the wall-clock length of one loop.
pub struct LottieRender {
    /// Tightly packed straight BGRA pixels for each frame.
    pub frames: Vec<Vec<u8>>,
    /// Wall-clock length of one full loop, from the file's own timing.
    pub duration_ms: u32,
}

/// Every frame of `json` plus its real loop duration reported by ThorVG.
pub fn render_clip(json: &[u8], size: u32) -> Option<LottieRender> {
    let (frames, duration_ms) = render_inner(json, size, None)?;
    Some(LottieRender {
        frames,
        duration_ms,
    })
}

/// Frame index shown after `elapsed_ms` milliseconds of playback. The position
/// comes from time rather than counting timer ticks, so a delayed timer never
/// slows the clip down or makes it drift out of sync.
pub fn frame_at(duration_ms: u32, count: u32, elapsed_ms: u64) -> u32 {
    if duration_ms == 0 || count == 0 {
        return 0;
    }
    let phase = elapsed_ms % u64::from(duration_ms);
    let index = phase * u64::from(count) / u64::from(duration_ms);
    u32::try_from(index).unwrap_or(u32::MAX).min(count - 1)
}

/// Every frame of `json`, loaded once. `only` draws that single frame instead.
pub fn render_frames(json: &[u8], size: u32, only: Option<u32>) -> Option<Vec<Vec<u8>>> {
    render_inner(json, size, only).map(|(frames, _)| frames)
}

fn render_inner(json: &[u8], size: u32, only: Option<u32>) -> Option<(Vec<Vec<u8>>, u32)> {
    if size == 0 || json.is_empty() {
        return None;
    }
    with_engine(|engine| {
        let pixels = (size as usize).checked_mul(size as usize)?;
        let mut buffer = vec![0u32; pixels];
        let mut canvas = engine.sw_canvas(EngineOption::Default).ok()?;
        // The canvas writes `buffer` during draw and sync. It is dropped before the pixels are read.
        let drawn = unsafe {
            canvas
                .set_target(&mut buffer, size, size, size, ColorSpace::ABGR8888S)
                .is_ok()
        };
        if !drawn {
            return None;
        }
        let mut anim = engine.animation().ok()?;
        anim.picture_mut()
            .load_data(json, MimeType::Lottie, None)
            .ok()?;
        anim.picture_mut().set_size(size as f32, size as f32).ok()?;
        let total = anim.total_frame().unwrap_or(1.0).max(1.0);
        let count = total.floor().max(1.0) as u32;
        let duration_ms = anim
            .duration()
            .ok()
            .filter(|sec| sec.is_finite() && *sec > 0.0)
            .map(|sec| (sec * 1000.0).round() as u32)
            .unwrap_or_else(|| count.saturating_mul(1000) / 30)
            .max(1);
        let start = only.unwrap_or(0).min(count - 1);
        let end = only.map_or(count, |_| start + 1);
        let mut frames = Vec::with_capacity((end - start) as usize);
        for index in start..end {
            canvas.clear().ok()?;
            let _ = anim.set_frame((index as f32).min(total - 1.0));
            let copy = anim.picture().duplicate()?;
            canvas.add(copy).ok()?;
            // `true` clears the pixel buffer before this frame is drawn.
            canvas.draw(true).ok()?;
            canvas.sync().ok()?;
            frames.push(straight_bgra(&buffer));
        }
        drop(canvas);
        Some((frames, duration_ms))
    })
}

/// ABGR8888S keeps R in the low byte. The window atlas is BGRA, so red and blue trade places.
fn straight_bgra(buffer: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(buffer.len() * 4);
    for &pixel in buffer {
        let r = (pixel & 0xFF) as u8;
        let g = ((pixel >> 8) & 0xFF) as u8;
        let b = ((pixel >> 16) & 0xFF) as u8;
        let a = ((pixel >> 24) & 0xFF) as u8;
        out.extend_from_slice(&[b, g, r, a]);
    }
    out
}

fn with_engine<T>(body: impl FnOnce(&Thorvg) -> Option<T>) -> Option<T> {
    ENGINE.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Thorvg::init(0).ok();
        }
        slot.as_ref().and_then(body)
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn a_pulse_draws_a_frame() {
        let json = PULSE.as_bytes();
        let count = frame_count(json).expect("frames");
        assert!(count >= 2, "the pulse has more than one frame");
        let frame = render_frame(json, 0, 32).expect("pixels");
        assert_eq!(frame.len(), 32 * 32 * 4);
        assert!(
            frame.chunks(4).any(|px| px[3] > 0),
            "a frame has a visible pixel"
        );
    }

    #[test]
    fn a_blue_dot_is_stored_with_blue_first() {
        // The pulse fill is blue. The atlas reads the first byte as blue.
        let frame = render_frame(PULSE.as_bytes(), 0, 32).expect("pixels");
        let pixel = frame
            .chunks(4)
            .filter(|px| px[3] > 200)
            .max_by_key(|px| u16::from(px[0]) + u16::from(px[1]) + u16::from(px[2]))
            .expect("an opaque pixel");
        assert!(
            pixel[0] > pixel[2],
            "blue is the first byte, red the third, got {pixel:?}"
        );
    }

    #[test]
    fn clip_reports_its_real_duration_and_maps_time_to_frames() {
        let clip = render_clip(PULSE.as_bytes(), 32).expect("clip");
        assert_eq!(clip.frames.len(), 30);
        assert!(
            (990..=1010).contains(&clip.duration_ms),
            "30 frames at 30 fps last about a second, got {} ms",
            clip.duration_ms
        );
        assert_eq!(frame_at(1000, 30, 0), 0);
        assert_eq!(frame_at(1000, 30, 33), 0);
        assert_eq!(frame_at(1000, 30, 34), 1);
        assert_eq!(frame_at(1000, 30, 500), 15);
        assert_eq!(frame_at(1000, 30, 999), 29);
        assert_eq!(frame_at(1000, 30, 1000), 0, "loops back to the start");
        assert_eq!(frame_at(1000, 30, 1534), 16);
        assert_eq!(frame_at(0, 30, 10), 0);
        assert_eq!(frame_at(1000, 0, 10), 0);
    }
}
