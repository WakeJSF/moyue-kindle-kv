// SPDX-License-Identifier: AGPL-3.0-or-later
//! Page-turn wipe animation for e-ink, built on the device-verified
//! mechanism in `aristotle-observe/src/bench/anim.rs` (ANIM-001 / T0).
//!
//! The panel normally sends a book page as ONE full mode-9 update
//! (`panel.rs`, `Device::show_page`), because upstream measured that
//! two-step A2 previews and partial GL16 updates leave visible ghosting.
//! An animation necessarily breaks that rule, so the design is:
//!
//! 1. This module submits N A2 wipe slices, revealing the new page from
//!    right to left through the non-blocking display thread.
//! 2. The caller (`Device::show_page`) still performs the final full-screen
//!    update with the page-turn waveform and tracks its marker. That update
//!    is the ghosting cure: it drives every gray pixel again, so the settled
//!    page is identical to a non-animated turn. With animation off, the
//!    caller's path is byte-for-byte the upstream path.
//!
//! Speed mapping follows `Prefs.page_anim`: 1 slow (8 frames), 2 normal (6),
//! 3 fast (4). Frame delay is 25 ms, the value the T0 benchmark used.

use std::thread;
use std::time::Duration;

use aristotle_hal::framebuffer::{Framebuffer, Rect, Waveform};

/// Page-turn animation setting, from `Prefs.page_anim`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageAnim {
    Off,
    Slow,
    Normal,
    Fast,
}

impl PageAnim {
    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => PageAnim::Slow,
            2 => PageAnim::Normal,
            3 => PageAnim::Fast,
            _ => PageAnim::Off,
        }
    }

    /// Number of wipe slices.
    ///
    /// [KV fork] The T0 bench measured 4/6/8 slices on PW4/Oasis 2, but on
    /// the single-core KV each A2 submit blocks behind the panel (~120 ms),
    /// so 6 slices made the screen shimmer for over a second. Real device
    /// feedback: "闪烁太长". Two slices is the largest count that still
    /// reads as a wipe without an uncomfortable delay.
    pub fn frames(self) -> usize {
        match self {
            PageAnim::Off => 0,
            PageAnim::Slow => 3,
            PageAnim::Normal => 2,
            PageAnim::Fast => 2,
        }
    }

    pub fn enabled(self) -> bool {
        self != PageAnim::Off
    }
}

/// Delay between consecutive slice submissions.
///
/// [KV fork] The T0 benchmark used 25 ms, but each A2 submit already blocks
/// behind the panel for ~120 ms on the KV, so any extra sleep only makes the
/// shimmer longer. Removed (zero) after real-device feedback.
pub const FRAME_DELAY: Duration = Duration::from_millis(0);

/// Rectangle for slice `k` (1-indexed) of `n`, wiping right to left.
///
/// Mirrors `aristotle-observe/src/bench/anim.rs::wipe_slice_rect`, which was
/// measured on PW4 (Rex) and Oasis 2 (Zelda); the geometry is platform
/// independent.
pub fn wipe_slice_rect(k: usize, n: usize, w: u32, h: u32) -> Rect {
    assert!(n > 0 && k >= 1 && k <= n);
    let (k, n, w) = (k as u64, n as u64, w as u64);
    let x_end = w - (k - 1) * w / n;
    let x_start = if k == n { 0 } else { w - k * w / n };
    Rect {
        top: 0,
        left: x_start as u32,
        width: (x_end - x_start) as u32,
        height: h,
    }
}

/// Submit the A2 wipe frames of a page turn. The caller blits the complete
/// new page first, then calls this, then performs the final full-screen
/// page-turn update itself (so its marker is tracked as usual).
///
/// Each slice is blitted from `page` immediately before its A2 submission:
/// the EPDC reads the framebuffer when it processes the update, so pixels
/// must already be there. Returns after all slices are queued; this never
/// waits for the panel.
pub fn wipe(
    fb: &mut Framebuffer,
    page: &[u8],
    stride: usize,
    anim: PageAnim,
) {
    let frames = anim.frames();
    if frames == 0 {
        return;
    }
    let g = fb.geometry();
    let w = g.width;
    let h = g.height;

    for k in 1..=frames {
        let rect = wipe_slice_rect(k, frames, w, h);
        let left = rect.left as usize;
        let width = rect.width as usize;
        if width == 0 || stride == 0 {
            continue;
        }
        let mut src = Vec::with_capacity(width * h as usize);
        for row in 0..h as usize {
            let start = row * stride + left;
            let end = start + width;
            if end > page.len() {
                break;
            }
            src.extend_from_slice(&page[start..end]);
        }
        fb.blit(&src, width, rect);
        let _ = fb.update(rect, Waveform::A2, false);
        if k < frames && !FRAME_DELAY.is_zero() {
            thread::sleep(FRAME_DELAY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slices_cover_the_screen_once() {
        let (w, h) = (1072, 1448);
        for n in [4, 6, 8] {
            let mut total = 0u32;
            let mut prev_end = w;
            for k in 1..=n {
                let r = wipe_slice_rect(k, n, w, h);
                assert_eq!(r.top, 0);
                assert_eq!(r.height, h);
                assert_eq!(r.left + r.width, prev_end);
                prev_end = r.left;
                total += r.width;
            }
            assert_eq!(total, w);
            assert_eq!(prev_end, 0);
        }
    }

    #[test]
    fn prefs_mapping() {
        assert_eq!(PageAnim::from_u8(0), PageAnim::Off);
        assert_eq!(PageAnim::from_u8(1).frames(), 3);
        assert_eq!(PageAnim::from_u8(2).frames(), 2);
        assert_eq!(PageAnim::from_u8(3).frames(), 2);
        assert_eq!(PageAnim::from_u8(255), PageAnim::Off);
    }
}
