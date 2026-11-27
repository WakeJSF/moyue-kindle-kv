// SPDX-License-Identifier: AGPL-3.0-or-later
//! Page-turn wipe animation for e-ink, built on the device-verified
//! mechanism in `aristotle-observe/src/bench/anim.rs` (ANIM-001 / T0).
//!
//! The panel normally sends a book page as ONE full-screen update
//! (`panel.rs`, `Device::show_page`), because upstream measured that
//! two-step A2 previews and partial GL16 updates leave visible ghosting.
//! An animation necessarily breaks that rule, so the design is:
//!
//! 1. This module submits a few fast transition slices, revealing the new
//!    page from right to left through the non-blocking display thread.
//! 2. The caller (`Device::show_page`) still performs the final full-screen
//!    update with the page-turn waveform and tracks its marker. That update
//!    is what makes the page crisp: it drives every gray pixel again with
//!    16-level grayscale, so the settled page is identical to a
//!    non-animated turn. With animation off, the caller's path is
//!    byte-for-byte the upstream path.
//!
//! ## What the KV measured, and why this is shaped the way it is
//!
//! An e-ink panel has a single serial pipeline: every `update` costs the
//! panel the time to process its area, and they queue back to back. The
//! first version of this module sent two `A2` slices covering the *whole*
//! width and then let the caller send a full-screen `GLD16` — that is
//! **three full screens of panel work per turn**, roughly 700-800 ms on the
//! single-core KV. Real-device feedback: "太慢/卡顿，影响翻页节奏" (too slow,
//! it breaks the reading rhythm).
//!
//! Two changes cut that down without giving up the wipe:
//!
//! * Transition slices use [`Waveform::DU`] (mode 1) instead of `A2`
//!   (mode 4). `DU` is the cheapest waveform the panel has; it is 1-bit, so
//!   it would be unacceptable for the settled page, but these slices are
//!   only ever an in-between frame that the final `GLD16` overwrites.
//! * The slices cover only the right-hand part of the screen
//!   ([`PageAnim::covered_width`]) instead of all of it. The final
//!   full-screen update paints the rest anyway, so covering the full width
//!   here was pure duplicated work.
//!
//! Total panel work per turn is now 1.5 screens (`Normal`) instead of 3,
//! while the settled page still gets the same full-screen 16-level update.
//!
//! Speed mapping follows `Prefs.page_anim`: 1 slow (A2, full width — kept
//! for A/B comparison), 2 normal (one DU slice, right half), 3 fast (one DU
//! slice, right third).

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

    /// Number of transition slices.
    ///
    /// [KV fork] The T0 bench measured 4/6/8 slices on PW4/Oasis 2, but on
    /// the single-core KV every submit queues behind the panel, so 6 slices
    /// made the screen shimmer for over a second. Kept at 1-2 slices.
    pub fn frames(self) -> usize {
        match self {
            PageAnim::Off => 0,
            PageAnim::Slow => 2,
            PageAnim::Normal => 1,
            PageAnim::Fast => 1,
        }
    }

    /// Waveform for the transition slices.
    ///
    /// `Slow` keeps `A2` so the old behaviour can still be compared on the
    /// device; the other levels use the cheapest waveform there is, because
    /// these slices never survive to the settled page.
    pub fn waveform(self) -> Waveform {
        match self {
            PageAnim::Slow => Waveform::A2,
            _ => Waveform::DU,
        }
    }

    /// Width of the strip the transition slices cover, measured from the
    /// right edge.
    ///
    /// [KV fork] The final full-screen update repaints everything, so
    /// covering the full width here only doubles the panel's work. `Slow`
    /// still covers everything (it is the A/B reference for the old
    /// behaviour); the faster levels cover only the right part, which is
    /// enough to read as a wipe.
    pub fn covered_width(self, width: u32) -> u32 {
        let raw = match self {
            PageAnim::Off => 0,
            PageAnim::Slow => width,
            PageAnim::Normal => width / 2,
            PageAnim::Fast => width / 3,
        };
        // The EPDC wants slice edges on an 8-pixel boundary; a misaligned
        // left edge makes it repaint a wider tile than asked.
        (raw / 8) * 8
    }

    pub fn enabled(self) -> bool {
        self != PageAnim::Off
    }
}

/// Delay between consecutive slice submissions.
///
/// [KV fork] The T0 benchmark used 25 ms, but each submit already queues
/// behind the panel on the KV, so any extra sleep only makes the shimmer
/// longer. Removed (zero) after real-device feedback.
pub const FRAME_DELAY: Duration = Duration::from_millis(0);

/// Rectangle for slice `k` (1-indexed) of `n` covering `[left, left + width)`
/// from the right edge, wiping right to left.
///
/// The geometry descends from `aristotle-observe/src/bench/anim.rs::
/// wipe_slice_rect`, which was measured on PW4 (Rex) and Oasis 2 (Zelda).
pub fn wipe_slice_rect(k: usize, n: usize, left: u32, width: u32, h: u32) -> Rect {
    assert!(n > 0 && k >= 1 && k <= n);
    let (k, n, w) = (k as u64, n as u64, width as u64);
    let right = left as u64 + width as u64;
    let x_end = right - (k - 1) * w / n;
    let x_start = if k == n { left as u64 } else { right - k * w / n };
    Rect {
        top: 0,
        left: x_start as u32,
        width: (x_end - x_start) as u32,
        height: h,
    }
}

/// Submit the transition slices of a page turn. The caller blits the complete
/// new page first, then calls this, then performs the final full-screen
/// page-turn update itself (so its marker is tracked as usual).
///
/// Each slice is blitted from `page` immediately before its submission: the
/// EPDC reads the framebuffer when it processes the update, so pixels must
/// already be there. Returns after all slices are queued; this never waits
/// for the panel.
pub fn wipe(fb: &mut Framebuffer, page: &[u8], stride: usize, anim: PageAnim) {
    let frames = anim.frames();
    if frames == 0 || stride == 0 {
        return;
    }
    let g = fb.geometry();
    let w = g.width;
    let h = g.height;
    let covered = anim.covered_width(w);
    if covered == 0 {
        return;
    }
    let left = w - covered;
    let wf = anim.waveform();

    for k in 1..=frames {
        let rect = wipe_slice_rect(k, frames, left, covered, h);
        let x = rect.left as usize;
        let width = rect.width as usize;
        if width == 0 {
            continue;
        }
        let mut src = Vec::with_capacity(width * h as usize);
        for row in 0..h as usize {
            let start = row * stride + x;
            let end = start + width;
            if end > page.len() {
                break;
            }
            src.extend_from_slice(&page[start..end]);
        }
        if src.len() < width * h as usize {
            continue;
        }
        fb.blit(&src, width, rect);
        let _ = fb.update(rect, wf, false);
        if k < frames && !FRAME_DELAY.is_zero() {
            thread::sleep(FRAME_DELAY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slices_cover_the_strip_once() {
        let h = 1448;
        for (anim, n) in [
            (PageAnim::Slow, 2),
            (PageAnim::Normal, 1),
            (PageAnim::Fast, 1),
        ] {
            let w = 1072;
            let covered = anim.covered_width(w);
            let left = w - covered;
            let mut total = 0u32;
            let mut prev_end = w;
            for k in 1..=n {
                let r = wipe_slice_rect(k, n, left, covered, h);
                assert_eq!(r.top, 0);
                assert_eq!(r.height, h);
                assert_eq!(r.left + r.width, prev_end);
                prev_end = r.left;
                total += r.width;
            }
            assert_eq!(total, covered);
            assert_eq!(prev_end, left);
        }
    }

    #[test]
    fn covered_width_is_aligned_and_smaller_than_screen() {
        let w = 1072;
        assert_eq!(PageAnim::Off.covered_width(w), 0);
        assert_eq!(PageAnim::Slow.covered_width(w), 1072);
        assert_eq!(PageAnim::Normal.covered_width(w), 528);
        assert_eq!(PageAnim::Fast.covered_width(w), 352);
        for a in [PageAnim::Slow, PageAnim::Normal, PageAnim::Fast] {
            assert_eq!(a.covered_width(w) % 8, 0);
        }
    }

    #[test]
    fn prefs_mapping() {
        assert_eq!(PageAnim::from_u8(0), PageAnim::Off);
        assert_eq!(PageAnim::from_u8(1), PageAnim::Slow);
        assert_eq!(PageAnim::from_u8(2), PageAnim::Normal);
        assert_eq!(PageAnim::from_u8(3), PageAnim::Fast);
        assert_eq!(PageAnim::from_u8(255), PageAnim::Off);
        assert!(!PageAnim::Off.enabled());
        assert!(PageAnim::Normal.enabled());
    }
}
