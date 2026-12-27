//! Integer motion primitives for strip renderers. All storage belongs to the caller.
use core::ops::Range;

use crate::{DamageList, Easing, FixedEasing, IRect, Rgb565, StripBuffer};

/// Blend encoded RGB565 channels, `0` = source, `256` or more = destination.
///
/// # Examples
///
/// ```
/// use ravomio_ui::{Rgb565, mix_rgb565};
///
/// assert_eq!(mix_rgb565(Rgb565::BLACK, Rgb565::WHITE, 0), Rgb565::BLACK);
/// assert_eq!(mix_rgb565(Rgb565::BLACK, Rgb565::WHITE, 256), Rgb565::WHITE);
/// assert_eq!(mix_rgb565(Rgb565::BLACK, Rgb565::WHITE, 999), Rgb565::WHITE);
/// ```
#[inline]
pub fn mix_rgb565(a: Rgb565, b: Rgb565, phase: u32) -> Rgb565 {
    let phase = phase.min(256);
    let channel =
        |mask| (((a.0 as u32 & mask) * (256 - phase) + (b.0 as u32 & mask) * phase) >> 8) & mask;
    Rgb565((channel(0xf800) | channel(0x07e0) | channel(0x1f)) as u16)
}

/// Evaluate pure-integer Q16 easing into blend phase `0..=256`.
///
/// Exact `0` at `elapsed == 0`, exact `256` at `duration == 0 || elapsed >= duration`,
/// non-decreasing, and strictly `< 256` while `elapsed < duration`.
#[inline]
fn eval_q16_phase(easing: FixedEasing, elapsed: u64, duration: u64) -> u32 {
    if duration == 0 || elapsed >= duration {
        return 256;
    }
    if elapsed == 0 {
        return 0;
    }
    let t_q16 = ((elapsed << 16) / duration) as u32;
    let eased_q16 = easing.at(t_q16);
    ((eased_q16 + 128) >> 8).min(255)
}

/// Reversible integer-eased pixel-diff fader. Observe the initial image before calling `begin`.
///
/// Supports configurable [`FixedEasing`] curves, asymmetric per-transition durations via
/// [`Self::begin_with_duration`], optional zero-initial-lag stepping, and capture-phase
/// flush deferral via [`Self::can_defer_flush`]. Time and period use the same caller-defined
/// ticks. No internal allocation.
pub struct RasterFade<B> {
    bounds: IRect,
    cache: B,
    area: usize,
    damage: DamageList<1>,
    capturing: bool,
    primed: bool,
    default_duration: u32,
    duration: u32,
    period: u32,
    easing: FixedEasing,
    zero_initial_lag: bool,
    start: u64,
    last: u64,
    phase: u32,
}

impl<B: AsMut<[Rgb565]> + AsRef<[Rgb565]>> RasterFade<B> {
    /// Needs two packed frames. Returns `None` for an empty region or insufficient budget.
    pub fn new(bounds: IRect, mut cache: B, duration: u32, period: u32) -> Option<Self> {
        if bounds.is_empty() {
            return None;
        }
        let area = (bounds.width() as usize).checked_mul(bounds.height() as usize)?;
        cache
            .as_mut()
            .get_mut(..area.checked_mul(2)?)?
            .fill(Rgb565(0));
        Some(Self {
            bounds,
            cache,
            area,
            damage: DamageList::new(),
            capturing: false,
            primed: false,
            default_duration: duration,
            duration,
            period,
            easing: FixedEasing::EaseOut,
            zero_initial_lag: false,
            start: 0,
            last: 0,
            phase: 256,
        })
    }

    /// Configures the pure-integer Q16 easing curve (defaults to [`FixedEasing::EaseOut`]).
    #[inline]
    #[must_use]
    pub fn with_easing(mut self, easing: FixedEasing) -> Self {
        self.easing = easing;
        self
    }

    /// Updates the pure-integer Q16 easing curve.
    #[inline]
    pub fn set_easing(&mut self, easing: FixedEasing) {
        self.easing = easing;
    }

    /// Enables or disables zero-initial-lag stepping (defaults to `false`).
    ///
    /// When enabled, the first `next(now, false)` call immediately after capture advances
    /// by `lead = period` instead of stalling for one period at `phase = 0`.
    #[inline]
    #[must_use]
    pub fn with_zero_initial_lag(mut self, enabled: bool) -> Self {
        self.zero_initial_lag = enabled;
        self
    }

    /// Updates the zero-initial-lag stepping mode.
    #[inline]
    pub fn set_zero_initial_lag(&mut self, enabled: bool) {
        self.zero_initial_lag = enabled;
    }

    #[inline]
    pub fn active(&self) -> bool {
        !self.damage.is_empty()
    }

    /// Current blend phase in `0..=256`.
    #[inline]
    pub fn phase(&self) -> u32 {
        self.phase
    }

    /// Active transition duration in caller-defined ticks.
    #[inline]
    pub fn duration(&self) -> u32 {
        self.duration
    }

    /// Returns `true` when `rect` lies completely inside the primed fade bounds during
    /// target capture, allowing the display driver to skip flushing unchanged pixels before
    /// the immediately following `next(now, false)` emits frame 1.
    #[inline]
    pub fn can_defer_flush(&self, rect: IRect) -> bool {
        self.capturing && self.primed && !rect.is_empty() && self.bounds.intersect(rect) == rect
    }

    #[inline]
    fn offset_in(bounds: IRect, x: i32, y: i32) -> usize {
        (y - bounds.y0) as usize * bounds.width() as usize + (x - bounds.x0) as usize
    }

    #[inline]
    fn offset(&self, x: i32, y: i32) -> usize {
        Self::offset_in(self.bounds, x, y)
    }

    /// Freeze the visible pixels, including an unfinished previous transition, using the
    /// default duration passed to [`Self::new`].
    pub fn begin(&mut self) {
        self.begin_with_duration(self.default_duration);
    }

    /// Freeze the visible pixels and override the active transition duration (e.g. for
    /// asymmetric press vs release feedback).
    pub fn begin_with_duration(&mut self, duration: u32) {
        self.duration = duration;
        if self.capturing {
            return;
        }
        if let Some(r) = self.damage.union_bounds() {
            let bounds = self.bounds;
            let phase = self.phase;
            let (a, b) = self.cache.as_mut().split_at_mut(self.area);
            for y in r.y0..r.y1 {
                let start = Self::offset_in(bounds, r.x0, y);
                for i in start..start + r.width() as usize {
                    a[i] = mix_rgb565(a[i], b[i], phase);
                }
            }
        }
        self.capturing = true;
        self.phase = 0;
    }

    /// Capture rendered targets and replace them with the currently visible blend.
    pub fn observe_strip(&mut self, strip: &mut StripBuffer<'_, Rgb565>) {
        let r = strip.rect();
        if self.bounds.intersect(r).is_empty() {
            return;
        }
        for (i, row) in strip
            .pixels_mut()
            .chunks_exact_mut(r.width() as usize)
            .enumerate()
        {
            self.observe(r.x0, r.y0 + i as i32, row);
        }
    }

    pub fn observe(&mut self, x: i32, y: i32, pixels: &mut [Rgb565]) {
        let row = self
            .bounds
            .intersect(IRect::new(x, y, pixels.len() as i32, 1));
        if row.is_empty() {
            return;
        }
        let pos = self.offset(row.x0, y);
        let skip = (row.x0 - x) as usize;
        let n = row.width() as usize;
        let src = &mut pixels[skip..skip + n];
        let (a, b) = self.cache.as_mut().split_at_mut(self.area);
        let (a, b) = (&mut a[pos..pos + n], &mut b[pos..pos + n]);
        if !self.capturing && self.damage.is_empty() {
            a.copy_from_slice(src);
            b.copy_from_slice(src);
            self.primed = true;
            return;
        }
        for (i, p) in src.iter_mut().enumerate() {
            let px = row.x0 + i as i32;
            if self.capturing && *p != b[i] {
                self.damage.push(IRect::new(px, y, 1, 1));
            }
            b[i] = *p;
            if self
                .damage
                .union_bounds()
                .is_some_and(|r| r.contains(px, y))
            {
                *p = mix_rgb565(a[i], b[i], self.phase);
            } else {
                a[i] = b[i];
            }
        }
    }

    /// End capture and advance once. Repaint the returned rectangle using [`Self::line`].
    pub fn next(&mut self, now: u64, finish: bool) -> Option<IRect> {
        let first_tick = self.capturing;
        if self.capturing {
            self.capturing = false;
            self.start = now;
            self.last = now;
        }
        let r = self.damage.union_bounds()?;
        let duration = self.duration as u64;
        let lead = if self.zero_initial_lag {
            self.period as u64
        } else {
            0
        };
        let elapsed = if first_tick {
            lead
        } else {
            now.saturating_sub(self.start).saturating_add(lead)
        };
        let phase = if finish || duration == 0 || elapsed >= duration {
            256
        } else {
            if !(first_tick && self.zero_initial_lag)
                && now.saturating_sub(self.last) < self.period as u64
            {
                return None;
            }
            eval_q16_phase(self.easing, elapsed, duration)
        };
        self.last = now;
        if phase == self.phase {
            return None;
        }
        self.phase = phase;
        if phase == 256 {
            self.damage.clear();
            let bounds = self.bounds;
            let (a, b) = self.cache.as_mut().split_at_mut(self.area);
            for y in r.y0..r.y1 {
                let start = Self::offset_in(bounds, r.x0, y);
                let row = start..start + r.width() as usize;
                a[row.clone()].copy_from_slice(&b[row]);
            }
        }
        Some(r)
    }

    /// Write one in-bounds span of the current frame.
    pub fn line(&self, x: i32, y: i32, dst: &mut [Rgb565]) {
        assert!(self.bounds.contains(x, y) && dst.len() <= (self.bounds.x1 - x) as usize);
        let start = self.offset(x, y);
        let (a, b) = self.cache.as_ref().split_at(self.area);
        for (i, p) in dst.iter_mut().enumerate() {
            *p = mix_rgb565(a[start + i], b[start + i], self.phase);
        }
    }
}

/// Zero-heap pixel-diff crossfade between two `width × height` RGB565 frames.
///
/// The caller provides backing storage `B` with at least `2 * width * height` pixels
/// (first half = `from`, second half = `to`). Only the tight bounding box of pixels
/// where `from != to` is reported as dirty, unchanged pixels bypass [`mix_rgb565`], and
/// mid-flight retargeting bakes the current blend in place without visual jumps.
pub struct DiffCrossfade<B> {
    width: usize,
    height: usize,
    area: usize,
    cache: B,
    duration: u32,
    period: u32,
    easing: FixedEasing,
    zero_initial_lag: bool,
    dirty_bounds: Option<IRect>,
    started: bool,
    start: u64,
    last: u64,
    phase: u32,
}

impl<B: AsMut<[Rgb565]> + AsRef<[Rgb565]>> DiffCrossfade<B> {
    /// Creates a crossfader for a `width × height` logical canvas backed by `cache`.
    ///
    /// Returns `None` if either dimension is `0`, exceeds `i32::MAX`, or `cache` has fewer
    /// than `2 * width * height` pixels.
    pub fn new(
        width: usize,
        height: usize,
        mut cache: B,
        duration: u32,
        period: u32,
    ) -> Option<Self> {
        if width == 0 || height == 0 || width > i32::MAX as usize || height > i32::MAX as usize {
            return None;
        }
        let area = width.checked_mul(height)?;
        cache
            .as_mut()
            .get_mut(..area.checked_mul(2)?)?
            .fill(Rgb565(0));
        Some(Self {
            width,
            height,
            area,
            cache,
            duration,
            period,
            easing: FixedEasing::CubicOut,
            zero_initial_lag: false,
            dirty_bounds: None,
            started: false,
            start: 0,
            last: 0,
            phase: 256,
        })
    }

    /// Configures the pure-integer Q16 easing curve (defaults to [`FixedEasing::CubicOut`]).
    #[inline]
    #[must_use]
    pub fn with_easing(mut self, easing: FixedEasing) -> Self {
        self.easing = easing;
        self
    }

    /// Updates the pure-integer Q16 easing curve.
    #[inline]
    pub fn set_easing(&mut self, easing: FixedEasing) {
        self.easing = easing;
    }

    /// Enables or disables zero-initial-lag stepping (defaults to `false`).
    #[inline]
    #[must_use]
    pub fn with_zero_initial_lag(mut self, enabled: bool) -> Self {
        self.zero_initial_lag = enabled;
        self
    }

    /// Updates the zero-initial-lag stepping mode.
    #[inline]
    pub fn set_zero_initial_lag(&mut self, enabled: bool) {
        self.zero_initial_lag = enabled;
    }

    /// Updates the transition duration in caller-defined ticks.
    #[inline]
    pub fn set_duration(&mut self, duration: u32) {
        self.duration = duration;
    }

    /// Logical canvas width in pixels.
    #[inline]
    pub fn width(&self) -> usize {
        self.width
    }

    /// Logical canvas height in pixels.
    #[inline]
    pub fn height(&self) -> usize {
        self.height
    }

    /// Returns `true` while a diff crossfade is active.
    #[inline]
    pub fn active(&self) -> bool {
        self.dirty_bounds.is_some()
    }

    /// Tight bounding box of differing pixels (`None` when settled or identical).
    #[inline]
    pub fn dirty_bounds(&self) -> Option<IRect> {
        self.dirty_bounds
    }

    /// Current blend phase in `0..=256`.
    #[inline]
    pub fn phase(&self) -> u32 {
        self.phase
    }

    /// Current transition duration in caller-defined ticks.
    #[inline]
    pub fn duration(&self) -> u32 {
        self.duration
    }

    /// Target frame slice (`width * height` pixels).
    #[inline]
    pub fn target(&self) -> &[Rgb565] {
        &self.cache.as_ref()[self.area..self.area * 2]
    }

    /// Resets both `from` and `to` frames to `frame` in a settled state (`active() == false`).
    ///
    /// Returns `false` if `frame.len() != width * height`.
    pub fn reset(&mut self, frame: &[Rgb565]) -> bool {
        if frame.len() != self.area {
            return false;
        }
        let (a, b) = self.cache.as_mut().split_at_mut(self.area);
        a[..self.area].copy_from_slice(frame);
        b[..self.area].copy_from_slice(frame);
        self.dirty_bounds = None;
        self.started = false;
        self.phase = 256;
        true
    }

    fn compute_diff_bounds(width: usize, height: usize, a: &[Rgb565], b: &[Rgb565]) -> Option<IRect> {
        let mut x0 = width;
        let mut y0 = height;
        let mut x1 = 0usize;
        let mut y1 = 0usize;
        for y in 0..height {
            let row = y * width;
            for x in 0..width {
                if a[row + x] != b[row + x] {
                    x0 = x0.min(x);
                    y0 = y0.min(y);
                    x1 = x1.max(x + 1);
                    y1 = y1.max(y + 1);
                }
            }
        }
        (x0 < x1).then(|| {
            IRect::new(
                x0 as i32,
                y0 as i32,
                (x1 - x0) as i32,
                (y1 - y0) as i32,
            )
        })
    }

    /// Starts a fresh crossfade explicitly from `from` to `to`.
    ///
    /// Returns the tight `dirty_bounds` over pixels where `from != to`, or `None` if slice
    /// lengths do not match `width * height` or both frames are identical.
    pub fn begin(&mut self, from: &[Rgb565], to: &[Rgb565]) -> Option<IRect> {
        if from.len() != self.area || to.len() != self.area {
            return None;
        }
        let (a, b) = self.cache.as_mut().split_at_mut(self.area);
        a[..self.area].copy_from_slice(from);
        b[..self.area].copy_from_slice(to);
        self.dirty_bounds = Self::compute_diff_bounds(self.width, self.height, from, to);
        self.started = false;
        self.phase = if self.dirty_bounds.is_some() { 0 } else { 256 };
        self.dirty_bounds
    }

    /// Retargets to a new `to` frame, baking the currently visible blend in place into `from`
    /// if a transition is already in flight (zero visual jump).
    ///
    /// Returns the tight `dirty_bounds` over pixels differing from the currently visible frame,
    /// or `None` if `to.len() != width * height` or the new target matches what is already shown.
    pub fn retarget(&mut self, to: &[Rgb565]) -> Option<IRect> {
        if to.len() != self.area {
            return None;
        }
        let width = self.width;
        let height = self.height;
        let area = self.area;
        let phase = self.phase;
        let prev_dirty = self.dirty_bounds;
        let (a, b) = self.cache.as_mut().split_at_mut(area);
        let (a, b) = (&mut a[..area], &mut b[..area]);

        if let Some(r) = prev_dirty {
            if phase >= 256 {
                for y in r.y0..r.y1 {
                    let start = y as usize * width + r.x0 as usize;
                    let row = start..start + r.width() as usize;
                    a[row.clone()].copy_from_slice(&b[row]);
                }
            } else if phase > 0 {
                for y in r.y0..r.y1 {
                    let start = y as usize * width + r.x0 as usize;
                    for i in start..start + r.width() as usize {
                        if a[i] != b[i] {
                            a[i] = mix_rgb565(a[i], b[i], phase);
                        }
                    }
                }
            }
        }

        b.copy_from_slice(to);
        self.dirty_bounds = Self::compute_diff_bounds(width, height, a, b);
        self.started = false;
        self.phase = if self.dirty_bounds.is_some() { 0 } else { 256 };
        self.dirty_bounds
    }

    /// Advances the crossfade to `now` (or snaps to completion when `finish == true`).
    ///
    /// Returns `Some(dirty_bounds)` when the visual phase changed and needs repainting.
    pub fn step(&mut self, now: u64, finish: bool) -> Option<IRect> {
        let r = self.dirty_bounds?;
        let first_tick = !self.started;
        if first_tick {
            self.started = true;
            self.start = now;
            self.last = now;
        }
        let duration = self.duration as u64;
        let lead = if self.zero_initial_lag {
            self.period as u64
        } else {
            0
        };
        let elapsed = if first_tick {
            lead
        } else {
            now.saturating_sub(self.start).saturating_add(lead)
        };
        let phase = if finish || duration == 0 || elapsed >= duration {
            256
        } else {
            if !(first_tick && self.zero_initial_lag)
                && now.saturating_sub(self.last) < self.period as u64
            {
                return None;
            }
            eval_q16_phase(self.easing, elapsed, duration)
        };
        self.last = now;
        if phase == self.phase {
            return None;
        }
        self.phase = phase;
        if phase == 256 {
            self.dirty_bounds = None;
            let width = self.width;
            let (a, b) = self.cache.as_mut().split_at_mut(self.area);
            for y in r.y0..r.y1 {
                let start = y as usize * width + r.x0 as usize;
                let row = start..start + r.width() as usize;
                a[row.clone()].copy_from_slice(&b[row]);
            }
        }
        Some(r)
    }

    /// Samples one blended logical pixel at `(x, y)`, bypassing [`mix_rgb565`] when unchanged.
    #[inline]
    pub fn sample_pixel(&self, x: usize, y: usize) -> Rgb565 {
        assert!(x < self.width && y < self.height);
        let idx = y * self.width + x;
        let (a, b) = self.cache.as_ref().split_at(self.area);
        let from = a[idx];
        let to = b[idx];
        if from == to || self.phase >= 256 {
            to
        } else if self.phase == 0 {
            from
        } else {
            mix_rgb565(from, to, self.phase)
        }
    }

    /// Blends logical row `y` across `x_range` into `dst`, only mixing pixels where `from != to`.
    pub fn blend_row(&self, y: usize, x_range: Range<usize>, dst: &mut [Rgb565]) {
        assert!(y < self.height && x_range.start <= x_range.end && x_range.end <= self.width);
        let len = x_range.end - x_range.start;
        assert!(dst.len() >= len);
        let start = y * self.width + x_range.start;
        let (a, b) = self.cache.as_ref().split_at(self.area);
        let from_row = &a[start..start + len];
        let to_row = &b[start..start + len];
        let out = &mut dst[..len];
        if self.phase >= 256 || self.dirty_bounds.is_none() {
            out.copy_from_slice(to_row);
            return;
        }
        if self.phase == 0 {
            out.copy_from_slice(from_row);
            return;
        }
        let phase = self.phase;
        for ((dst_px, &from), &to) in out.iter_mut().zip(from_row).zip(to_row) {
            *dst_px = if from == to {
                to
            } else {
                mix_rgb565(from, to, phase)
            };
        }
    }
}

/// Outward circular difference in half-pixel units. No tile cache required.
pub struct CircularReveal {
    x: i32,
    y: i32,
    bounds: IRect,
    max: i32,
}
impl CircularReveal {
    /// Reject empty or oversized viewports to keep squared distances in i32.
    pub fn new((x, y): (i32, i32), bounds: IRect) -> Option<Self> {
        if !bounds.contains(x, y) {
            return None;
        }
        let dx = x.abs_diff(bounds.x0).max(x.abs_diff(bounds.x1));
        let dy = y.abs_diff(bounds.y0).max(y.abs_diff(bounds.y1));
        if dx > 16384 || dy > 16384 {
            return None;
        }
        let (dx, dy) = (dx * 2 - 1, dy * 2 - 1);
        let max = (dx * dx + dy * dy - 1).isqrt() as i32 + 1;
        Some(Self { x, y, bounds, max })
    }
    pub fn radius(&self, permille: u16) -> i32 {
        (self.max * permille.min(1000) as i32 + 500) / 1000
    }
    fn half(&self, r: i32, y: i32) -> i32 {
        let d = r * r - (2 * (y - self.y) + 1).pow(2);
        if d <= 0 {
            0
        } else {
            ((d as u32).isqrt() as i32 + 1) / 2
        }
    }
    /// Emit clipped single-row spans for (from, to], in thousandths. Stale steps do nothing.
    pub fn ring(&self, from: u16, to: u16, mut emit: impl FnMut(IRect)) {
        let (inner, outer) = (self.radius(from), self.radius(to));
        if outer <= inner {
            return;
        }
        for y in self.bounds.y0..self.bounds.y1 {
            let (a, b) = (self.half(inner, y), self.half(outer, y));
            if b <= a {
                continue;
            }
            let mut span = |l: i32, r: i32| {
                let l = self.x.saturating_add(l).max(self.bounds.x0);
                let r = self.x.saturating_add(r).min(self.bounds.x1);
                if r > l {
                    emit(IRect::new(l, y, r - l, 1));
                }
            };
            if a == 0 {
                span(-b, b);
            } else {
                span(-b, -a);
                span(a, b);
            }
        }
    }

    /// Emit clipped band-merged spans for `(from, to]`, in thousandths.
    ///
    /// Adjacent rows are grouped into horizontal bands of height `band_h.max(1)` so each band
    /// emits at most two bounding rectangles (left/right arcs, or one when bridged across the
    /// center), cutting display window (`CASET`/`RASET`) command overhead on SPI/MCU buses.
    /// `band_h <= 1` delegates directly to [`Self::ring`] with exact 1-pixel row spans.
    pub fn ring_banded(&self, from: u16, to: u16, band_h: i32, mut emit: impl FnMut(IRect)) {
        let band_h = band_h.max(1);
        if band_h == 1 {
            self.ring(from, to, emit);
            return;
        }
        let (inner, outer) = (self.radius(from), self.radius(to));
        if outer <= inner {
            return;
        }
        let mut by0 = self.bounds.y0;
        while by0 < self.bounds.y1 {
            let by1 = by0.saturating_add(band_h).min(self.bounds.y1);
            let mut bridged = false;
            let mut left = IRect::EMPTY;
            let mut right = IRect::EMPTY;
            let mut merged = IRect::EMPTY;

            for y in by0..by1 {
                let (a, b) = (self.half(inner, y), self.half(outer, y));
                if b <= a {
                    continue;
                }
                let clip_span = |l: i32, r: i32| {
                    let l = self.x.saturating_add(l).max(self.bounds.x0);
                    let r = self.x.saturating_add(r).min(self.bounds.x1);
                    if r > l {
                        IRect::new(l, y, r - l, 1)
                    } else {
                        IRect::EMPTY
                    }
                };
                if a == 0 {
                    let s = clip_span(-b, b);
                    if !s.is_empty() {
                        bridged = true;
                        merged = merged.union(s);
                    }
                } else {
                    let ls = clip_span(-b, -a);
                    let rs = clip_span(a, b);
                    if !ls.is_empty() {
                        left = left.union(ls);
                        merged = merged.union(ls);
                    }
                    if !rs.is_empty() {
                        right = right.union(rs);
                        merged = merged.union(rs);
                    }
                }
            }

            if bridged {
                if !merged.is_empty() {
                    emit(merged);
                }
            } else if !left.is_empty() && !right.is_empty() && left.x1 >= right.x0 {
                emit(left.union(right));
            } else {
                if !left.is_empty() {
                    emit(left);
                }
                if !right.is_empty() {
                    emit(right);
                }
            }
            by0 = by1;
        }
    }
}

#[derive(Clone, Copy)]
enum TransitionCurve {
    Fixed(FixedEasing),
    CubicBezier(f32, f32, f32, f32),
}

/// Time-driven, interruptible circular reveal controller.
///
/// Advances monotonically in radius based on caller-provided timestamps, directly emitting
/// any skipped rings on slow frames without blocking input or communication polling.
/// Supports pure-integer Q16 easing curves and optional band-merged emission via
/// [`Self::with_band_height`] to minimize display command overhead.
pub struct CircularTransition {
    reveal: CircularReveal,
    duration: u32,
    curve: TransitionCurve,
    band_h: i32,
    start: u64,
    paused_at: Option<u64>,
    drawn_permille: u16,
    active: bool,
}

impl CircularTransition {
    /// Starts a new time-driven circular reveal from `origin` inside `bounds`.
    ///
    /// Returns `None` if `origin` is outside `bounds` or `bounds` exceeds `CircularReveal` limits.
    pub fn new(origin: (i32, i32), bounds: IRect, duration: u32, now: u64) -> Option<Self> {
        let reveal = CircularReveal::new(origin, bounds)?;
        Some(Self {
            reveal,
            duration,
            curve: TransitionCurve::Fixed(FixedEasing::EaseOut),
            band_h: 1,
            start: now,
            paused_at: None,
            drawn_permille: 0,
            active: true,
        })
    }

    /// Sets the easing curve used to map elapsed time to radius progress.
    ///
    /// Built-in curves (`Linear`, `EaseIn`, `EaseOut`, `EaseInOut`) evaluate in pure integer Q16
    /// arithmetic without soft-float overhead; `CubicBezier` retains full floating-point evaluation.
    /// Radius growth is always clamped to remain monotonically non-decreasing.
    #[inline]
    #[must_use]
    pub const fn with_easing(mut self, easing: Easing) -> Self {
        self.curve = match easing {
            Easing::Linear => TransitionCurve::Fixed(FixedEasing::Linear),
            Easing::EaseIn => TransitionCurve::Fixed(FixedEasing::EaseIn),
            Easing::EaseOut => TransitionCurve::Fixed(FixedEasing::EaseOut),
            Easing::EaseInOut => TransitionCurve::Fixed(FixedEasing::EaseInOut),
            Easing::CubicBezier(x1, y1, x2, y2) => TransitionCurve::CubicBezier(x1, y1, x2, y2),
        };
        self
    }

    /// Sets a pure-integer Q16 [`FixedEasing`] curve (zero floating-point operations).
    #[inline]
    #[must_use]
    pub const fn with_fixed_easing(mut self, easing: FixedEasing) -> Self {
        self.curve = TransitionCurve::Fixed(easing);
        self
    }

    /// Uses the pure-integer Q16 cubic ease-out curve (`1 - (1 - t)^3`).
    #[inline]
    #[must_use]
    pub const fn with_cubic_out(mut self) -> Self {
        self.curve = TransitionCurve::Fixed(FixedEasing::CubicOut);
        self
    }

    /// Configures vertical band height for merged ring emission (clamped `>= 1`, default `1`).
    ///
    /// Setting `band_h = 2` or `4` merges adjacent scanline spans into bounding rectangles,
    /// reducing display window command count by ~2×–4× while preserving 100% coverage and
    /// zero-ghosting cancellation.
    #[inline]
    #[must_use]
    pub const fn with_band_height(mut self, band_h: i32) -> Self {
        self.band_h = if band_h < 1 { 1 } else { band_h };
        self
    }

    /// Updates vertical band height for merged ring emission (clamped `>= 1`).
    #[inline]
    pub fn set_band_height(&mut self, band_h: i32) {
        self.band_h = band_h.max(1);
    }

    /// Current vertical band height (`>= 1`).
    #[inline]
    pub const fn band_height(&self) -> i32 {
        self.band_h
    }

    /// Returns `true` while the transition has not yet settled, finished, or been canceled.
    #[inline]
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// Returns `true` if the transition is currently paused.
    #[inline]
    pub const fn is_paused(&self) -> bool {
        self.active && self.paused_at.is_some()
    }

    /// Current revealed progress in thousandths (`0..=1000`).
    #[inline]
    pub const fn progress_permille(&self) -> u16 {
        self.drawn_permille
    }

    /// Current reveal radius in half-pixel units.
    #[inline]
    pub fn current_radius(&self) -> i32 {
        self.reveal.radius(self.drawn_permille)
    }

    /// Viewport bounds of this transition.
    #[inline]
    pub const fn bounds(&self) -> IRect {
        self.reveal.bounds
    }

    /// Pauses time progression at `now`. Calling `step` while paused emits nothing.
    pub fn pause(&mut self, now: u64) {
        if self.active && self.paused_at.is_none() {
            self.paused_at = Some(now);
        }
    }

    /// Resumes a paused transition at `now` without jumping the radius.
    pub fn resume(&mut self, now: u64) {
        if let Some(paused_at) = self.paused_at.take() {
            let paused_dur = now.saturating_sub(paused_at);
            self.start = self.start.saturating_add(paused_dur);
        }
    }

    /// Interrupts the current transition and restarts an outward reveal from `0` at `now`.
    pub fn reverse(&mut self, now: u64) {
        self.start = now;
        self.paused_at = None;
        self.drawn_permille = 0;
        self.active = true;
    }

    /// Interrupts the current transition and restarts from a new `origin` and `duration` at `now`.
    ///
    /// Returns `false` (leaving state unchanged) if `origin` is outside `bounds`.
    pub fn restart(&mut self, origin: (i32, i32), duration: u32, now: u64) -> bool {
        let Some(reveal) = CircularReveal::new(origin, self.reveal.bounds) else {
            return false;
        };
        self.reveal = reveal;
        self.duration = duration;
        self.start = now;
        self.paused_at = None;
        self.drawn_permille = 0;
        self.active = true;
        true
    }

    /// Cancels an active transition and emits the already-revealed region `(0, drawn_permille]`
    /// so the caller can restore the previous frame cleanly without leaving half-circle ghosting.
    pub fn cancel(&mut self, mut emit: impl FnMut(IRect)) -> bool {
        if !self.active {
            return false;
        }
        if self.drawn_permille > 0 {
            self.reveal
                .ring_banded(0, self.drawn_permille, self.band_h, &mut emit);
        }
        self.active = false;
        self.paused_at = None;
        self.drawn_permille = 0;
        true
    }

    /// Immediately completes an active transition by emitting the remaining `(drawn_permille, 1000]`
    /// ring so the final frame is clean and settled.
    pub fn finish(&mut self, mut emit: impl FnMut(IRect)) -> bool {
        if !self.active {
            return false;
        }
        if self.drawn_permille < 1000 {
            self.reveal
                .ring_banded(self.drawn_permille, 1000, self.band_h, &mut emit);
        }
        self.drawn_permille = 1000;
        self.active = false;
        self.paused_at = None;
        true
    }

    /// Advances the transition to `now` and emits clipped spans for the newly covered ring
    /// `(drawn_permille, target_permille]`.
    ///
    /// Slow frames or dropped frames automatically catch up in a single call.
    /// Returns `true` if any ring spans were emitted.
    pub fn step(&mut self, now: u64, mut emit: impl FnMut(IRect)) -> bool {
        if !self.active || self.paused_at.is_some() {
            return false;
        }
        let target_permille = if self.duration == 0 {
            1000
        } else {
            let elapsed = now.saturating_sub(self.start);
            if elapsed >= self.duration as u64 {
                1000
            } else {
                match self.curve {
                    TransitionCurve::Fixed(fixed) => {
                        let t_q16 = ((elapsed << 16) / self.duration as u64) as u32;
                        let eased_q16 = fixed.at(t_q16);
                        (((eased_q16 * 1000 + 32768) >> 16) as u16).clamp(self.drawn_permille, 1000)
                    }
                    TransitionCurve::CubicBezier(x1, y1, x2, y2) => {
                        let t = (elapsed as f32 / self.duration as f32).clamp(0.0, 1.0);
                        let eased = Easing::CubicBezier(x1, y1, x2, y2).at(t).clamp(0.0, 1.0);
                        ((eased * 1000.0 + 0.5) as u16).clamp(self.drawn_permille, 1000)
                    }
                }
            }
        };

        if target_permille > self.drawn_permille {
            self.reveal
                .ring_banded(self.drawn_permille, target_permille, self.band_h, &mut emit);
            self.drawn_permille = target_permille;
            if self.drawn_permille >= 1000 {
                self.active = false;
            }
            true
        } else {
            if self.duration == 0 || now.saturating_sub(self.start) >= self.duration as u64 {
                self.drawn_permille = 1000;
                self.active = false;
            }
            false
        }
    }

    /// Advances the transition to `now` and pushes emitted dirty spans into `damage`.
    pub fn step_damage<const N: usize>(&mut self, now: u64, damage: &mut DamageList<N>) -> bool {
        self.step(now, |r| damage.push(r))
    }
}

/// Sweep direction for [`DirectionalWipe`] / [`CurtainTransition`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WipeDirection {
    LeftToRight,
    RightToLeft,
    TopToBottom,
    BottomToTop,
}

impl WipeDirection {
    /// Returns the opposite wipe direction.
    #[inline]
    #[must_use]
    pub const fn opposite(self) -> Self {
        match self {
            Self::LeftToRight => Self::RightToLeft,
            Self::RightToLeft => Self::LeftToRight,
            Self::TopToBottom => Self::BottomToTop,
            Self::BottomToTop => Self::TopToBottom,
        }
    }
}

/// Single-rectangle frame result returned by [`DirectionalWipe::step_with_edge`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WipeStep {
    /// Contiguous dirty rectangle to render and flush for this frame (at most 1 per frame).
    pub dirty: IRect,
    /// Optional 2–3 px soft leading-edge strip inside `dirty` (`None` on completion or width 0).
    pub leading_edge: Option<IRect>,
    /// `true` once the wipe has reached 100% with exact target pixels and zero residual edge.
    pub done: bool,
}

/// Alias for [`DirectionalWipe`] emphasizing curtain-style SPI/GDMA page transitions.
pub type CurtainTransition = DirectionalWipe;

/// Time-driven, interruptible directional wipe / curtain transition emitting at most 1 [`IRect`]
/// per step.
///
/// Uses pure-integer Q16 [`FixedEasing`] curves (default [`FixedEasing::CubicOut`]) with zero
/// heap allocation, zero floating-point operations, and an optional 2–3 px soft leading edge
/// via [`Self::with_leading_edge`].
#[derive(Clone, Copy, Debug)]
pub struct DirectionalWipe {
    bounds: IRect,
    direction: WipeDirection,
    duration: u32,
    easing: FixedEasing,
    leading_edge_width: i32,
    start: u64,
    paused_at: Option<u64>,
    start_px: i32,
    drawn_px: i32,
    prev_edge: Option<(i32, i32)>,
    active: bool,
}

impl DirectionalWipe {
    /// Starts a new directional wipe inside `bounds`. Returns `None` if `bounds` is empty.
    pub fn new(bounds: IRect, direction: WipeDirection, duration: u32, now: u64) -> Option<Self> {
        if bounds.is_empty() {
            return None;
        }
        Some(Self {
            bounds,
            direction,
            duration,
            easing: FixedEasing::CubicOut,
            leading_edge_width: 0,
            start: now,
            paused_at: None,
            start_px: 0,
            drawn_px: 0,
            prev_edge: None,
            active: true,
        })
    }

    /// Configures the pure-integer Q16 easing curve (defaults to [`FixedEasing::CubicOut`]).
    #[inline]
    #[must_use]
    pub const fn with_easing(mut self, easing: FixedEasing) -> Self {
        self.easing = easing;
        self
    }

    /// Updates the pure-integer Q16 easing curve.
    #[inline]
    pub fn set_easing(&mut self, easing: FixedEasing) {
        self.easing = easing;
    }

    /// Configures optional soft leading-edge width in pixels (default `0`; typical `2..=3`).
    #[inline]
    #[must_use]
    pub const fn with_leading_edge(mut self, width_px: i32) -> Self {
        self.leading_edge_width = if width_px < 0 { 0 } else { width_px };
        self
    }

    /// Updates soft leading-edge width in pixels (clamped `>= 0`).
    #[inline]
    pub fn set_leading_edge(&mut self, width_px: i32) {
        self.leading_edge_width = width_px.max(0);
    }

    /// Current soft leading-edge width in pixels.
    #[inline]
    pub const fn leading_edge_width(&self) -> i32 {
        self.leading_edge_width
    }

    /// Viewport bounds of this wipe.
    #[inline]
    pub const fn bounds(&self) -> IRect {
        self.bounds
    }

    /// Active sweep direction.
    #[inline]
    pub const fn direction(&self) -> WipeDirection {
        self.direction
    }

    /// Returns `true` while the wipe has not settled, finished, or been canceled.
    #[inline]
    pub const fn is_active(&self) -> bool {
        self.active
    }

    /// Returns `true` if the wipe is currently paused.
    #[inline]
    pub const fn is_paused(&self) -> bool {
        self.active && self.paused_at.is_some()
    }

    /// Total sweep distance in pixels along the active axis.
    #[inline]
    pub const fn total_pixels(&self) -> i32 {
        match self.direction {
            WipeDirection::LeftToRight | WipeDirection::RightToLeft => self.bounds.width(),
            WipeDirection::TopToBottom | WipeDirection::BottomToTop => self.bounds.height(),
        }
    }

    /// Pixels revealed along the active axis (`0..=total_pixels()`).
    #[inline]
    pub const fn drawn_pixels(&self) -> i32 {
        self.drawn_px
    }

    /// Current progress in thousandths (`0..=1000`).
    #[inline]
    pub fn progress_permille(&self) -> u16 {
        let total = self.total_pixels() as u64;
        if total == 0 {
            return 1000;
        }
        ((self.drawn_px as u64 * 1000 + total / 2) / total).min(1000) as u16
    }

    fn slice_rect(&self, from_px: i32, to_px: i32) -> Option<IRect> {
        let total = self.total_pixels();
        let a = from_px.clamp(0, total);
        let b = to_px.clamp(0, total);
        if b <= a {
            return None;
        }
        let len = b - a;
        let r = match self.direction {
            WipeDirection::LeftToRight => {
                IRect::new(self.bounds.x0 + a, self.bounds.y0, len, self.bounds.height())
            }
            WipeDirection::RightToLeft => {
                IRect::new(self.bounds.x1 - b, self.bounds.y0, len, self.bounds.height())
            }
            WipeDirection::TopToBottom => {
                IRect::new(self.bounds.x0, self.bounds.y0 + a, self.bounds.width(), len)
            }
            WipeDirection::BottomToTop => {
                IRect::new(self.bounds.x0, self.bounds.y1 - b, self.bounds.width(), len)
            }
        };
        (!r.is_empty()).then_some(r)
    }

    /// Pauses time progression at `now`. Calling `step` while paused emits nothing.
    pub fn pause(&mut self, now: u64) {
        if self.active && self.paused_at.is_none() {
            self.paused_at = Some(now);
        }
    }

    /// Resumes a paused wipe at `now` without jumping.
    pub fn resume(&mut self, now: u64) {
        if let Some(paused_at) = self.paused_at.take() {
            let paused_dur = now.saturating_sub(paused_at);
            self.start = self.start.saturating_add(paused_dur);
        }
    }

    /// Reverses the wipe from the current seam (including any active soft leading edge) back
    /// across the opposite direction starting at `now`.
    pub fn reverse(&mut self, now: u64) {
        let total = self.total_pixels();
        let touched = self
            .prev_edge
            .map_or(self.drawn_px, |(_, end)| self.drawn_px.max(end));
        let remaining_start = (total - touched).clamp(0, total);
        self.direction = self.direction.opposite();
        self.start = now;
        self.paused_at = None;
        self.start_px = remaining_start;
        self.drawn_px = remaining_start;
        self.prev_edge = None;
        self.active = remaining_start < total;
    }

    /// Interrupts the current wipe and restarts a full sweep with `direction` and `duration` at `now`.
    pub fn restart(&mut self, direction: WipeDirection, duration: u32, now: u64) {
        self.direction = direction;
        self.duration = duration;
        self.start = now;
        self.paused_at = None;
        self.start_px = 0;
        self.drawn_px = 0;
        self.prev_edge = None;
        self.active = true;
    }

    /// Cancels an active wipe and returns the single contiguous rectangle covering all pixels
    /// touched so far (including any soft leading edge) so the caller can restore the previous
    /// frame with zero ghosting.
    pub fn cancel(&mut self) -> Option<IRect> {
        if !self.active {
            return None;
        }
        let end = self
            .prev_edge
            .map_or(self.drawn_px, |(_, e)| self.drawn_px.max(e));
        let rect = self.slice_rect(self.start_px, end);
        self.active = false;
        self.paused_at = None;
        self.start_px = 0;
        self.drawn_px = 0;
        self.prev_edge = None;
        rect
    }

    /// Immediately completes an active wipe, returning the single contiguous rectangle from any
    /// previous soft leading edge through the exact far edge of `bounds`.
    pub fn finish(&mut self) -> Option<IRect> {
        if !self.active {
            return None;
        }
        let total = self.total_pixels();
        let from = self
            .prev_edge
            .map_or(self.drawn_px, |(s, _)| self.drawn_px.min(s));
        let rect = self.slice_rect(from, total);
        self.drawn_px = total;
        self.prev_edge = None;
        self.active = false;
        self.paused_at = None;
        rect
    }

    /// Advances the wipe to `now`, emitting at most 1 contiguous dirty [`IRect`] plus optional
    /// soft leading-edge metadata.
    pub fn step_with_edge(&mut self, now: u64) -> Option<WipeStep> {
        if !self.active || self.paused_at.is_some() {
            return None;
        }
        let total = self.total_pixels();
        let target_px = if self.duration == 0 {
            total
        } else {
            let elapsed = now.saturating_sub(self.start);
            if elapsed >= self.duration as u64 {
                total
            } else {
                let t_q16 = ((elapsed << 16) / self.duration as u64) as u32;
                let eased_q16 = self.easing.at(t_q16);
                let span = (total - self.start_px) as u64;
                let delta = ((span * eased_q16 as u64 + 32_768) >> 16) as i32;
                (self.start_px + delta).clamp(self.drawn_px, total)
            }
        };

        if target_px > self.drawn_px {
            let dirty_from = self
                .prev_edge
                .map_or(self.drawn_px, |(s, _)| self.drawn_px.min(s));
            let done = target_px >= total;
            let (dirty_to, leading_edge) = if done || self.leading_edge_width == 0 {
                self.prev_edge = None;
                (target_px, None)
            } else {
                let edge_from = target_px;
                let edge_to = target_px.saturating_add(self.leading_edge_width).min(total);
                let edge_rect = self.slice_rect(edge_from, edge_to);
                self.prev_edge = edge_rect.map(|_| (edge_from, edge_to));
                (edge_to, edge_rect)
            };
            self.drawn_px = target_px;
            if done {
                self.active = false;
            }
            let dirty = self.slice_rect(dirty_from, dirty_to)?;
            Some(WipeStep {
                dirty,
                leading_edge,
                done,
            })
        } else {
            if self.duration == 0 || now.saturating_sub(self.start) >= self.duration as u64 {
                self.drawn_px = total;
                self.prev_edge = None;
                self.active = false;
            }
            None
        }
    }

    /// Advances the wipe to `now`, emitting at most 1 contiguous dirty [`IRect`].
    #[inline]
    pub fn step(&mut self, now: u64) -> Option<IRect> {
        self.step_with_edge(now).map(|s| s.dirty)
    }

    /// Advances the wipe to `now` and pushes the emitted dirty rectangle (if any) into `damage`.
    pub fn step_damage<const N: usize>(&mut self, now: u64, damage: &mut DamageList<N>) -> bool {
        if let Some(r) = self.step(now) {
            damage.push(r);
            true
        } else {
            false
        }
    }
}

/// Applies a pure-integer [`mix_rgb565`] soft leading-edge tint gradient across `edge` inside
/// `strip` along `dir`.
///
/// Pixels closest to the revealed target blend lightly while pixels at the leading tip blend up
/// to `max_phase.min(256)` toward `tint`. Zero heap allocation, zero floating-point math.
pub fn apply_soft_leading_edge(
    strip: &mut StripBuffer<'_, Rgb565>,
    edge: IRect,
    dir: WipeDirection,
    tint: Rgb565,
    max_phase: u32,
) {
    let strip_rect = strip.rect();
    let clip = strip_rect.intersect(edge);
    let max_phase = max_phase.min(256);
    if clip.is_empty() || max_phase == 0 {
        return;
    }
    let stride = strip_rect.width() as usize;
    let pixels = strip.pixels_mut();
    match dir {
        WipeDirection::LeftToRight | WipeDirection::RightToLeft => {
            let span = edge.width() as u32;
            for y in clip.y0..clip.y1 {
                let row_off = (y - strip_rect.y0) as usize * stride;
                for x in clip.x0..clip.x1 {
                    let dist = match dir {
                        WipeDirection::LeftToRight => (x - edge.x0) as u32,
                        _ => (edge.x1 - 1 - x) as u32,
                    };
                    let phase = (max_phase * (dist + 1)) / span;
                    let idx = row_off + (x - strip_rect.x0) as usize;
                    pixels[idx] = mix_rgb565(pixels[idx], tint, phase);
                }
            }
        }
        WipeDirection::TopToBottom | WipeDirection::BottomToTop => {
            let span = edge.height() as u32;
            for y in clip.y0..clip.y1 {
                let dist = match dir {
                    WipeDirection::TopToBottom => (y - edge.y0) as u32,
                    _ => (edge.y1 - 1 - y) as u32,
                };
                let phase = (max_phase * (dist + 1)) / span;
                let row_off = (y - strip_rect.y0) as usize * stride;
                let x_start = (clip.x0 - strip_rect.x0) as usize;
                let x_end = (clip.x1 - strip_rect.x0) as usize;
                for px in &mut pixels[row_off + x_start..row_off + x_end] {
                    *px = mix_rgb565(*px, tint, phase);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mix_rgb565_endpoints_clamping_and_channel_isolation() {
        let red = Rgb565(0xf800);
        let green = Rgb565(0x07e0);
        let blue = Rgb565(0x001f);
        assert_eq!(mix_rgb565(red, blue, 0), red);
        assert_eq!(mix_rgb565(red, blue, 256), blue);
        assert_eq!(mix_rgb565(red, blue, 1024), blue);

        // Blending black -> pure green must never leak into red or blue channels.
        let mut prev_g = 0u16;
        for phase in 0..=256 {
            let mixed = mix_rgb565(Rgb565::BLACK, green, phase);
            assert_eq!(mixed.0 & !0x07e0, 0);
            let g = (mixed.0 >> 5) & 0x3f;
            assert!(g >= prev_g);
            prev_g = g;
        }
        assert_eq!(prev_g, 0x3f);
    }

    #[test]
    fn raster_fade_empty_unchanged_and_period_throttling() {
        assert!(RasterFade::new(IRect::EMPTY, [Rgb565::BLACK; 4], 100, 10).is_none());

        let r = IRect::new(0, 0, 2, 2);
        let mut fade = RasterFade::new(r, [Rgb565::BLACK; 8], 100, 20).unwrap();
        let mut row = [Rgb565(0x1234); 2];
        // Initial observation establishes baseline without starting transition.
        fade.observe(0, 0, &mut row);
        fade.observe(0, 1, &mut row);
        assert!(!fade.active());

        // Identical redraw after begin() produces no dirty pixels.
        fade.begin();
        fade.observe(0, 0, &mut row);
        fade.observe(0, 1, &mut row);
        assert!(!fade.active());
        assert_eq!(fade.next(0, false), None);

        // Changing one pixel triggers period-throttled progression.
        fade.begin();
        let mut changed = [Rgb565(0x1234), Rgb565::WHITE];
        fade.observe(0, 0, &mut changed);
        assert!(fade.active());
        // First next() starts timer at t=100; period=20 -> returns None until t>=120.
        assert_eq!(fade.next(100, false), None);
        assert_eq!(fade.next(115, false), None);
        assert_eq!(fade.next(120, false), Some(IRect::new(1, 0, 1, 1)));
        assert_eq!(fade.next(200, false), Some(IRect::new(1, 0, 1, 1)));
        assert!(!fade.active());
    }

    #[test]
    fn circular_reveal_rejects_invalid_origin_and_oversized_bounds() {
        let r = IRect::new(10, 10, 20, 20);
        assert!(CircularReveal::new((9, 10), r).is_none());
        assert!(CircularReveal::new((30, 10), r).is_none());
        assert!(CircularReveal::new((10, 30), r).is_none());
        assert!(CircularReveal::new((0, 0), IRect::EMPTY).is_none());
        assert!(CircularReveal::new((0, 0), IRect::new(0, 0, 16385, 10)).is_none());
        assert!(CircularReveal::new((10, 10), r).is_some());
    }
    #[test]
    fn budget_clipping_reversal_and_zero_duration() {
        let r = IRect::new(3, 2, 2, 1);
        let black = Rgb565(0);
        let white = Rgb565(0xffff);
        assert!(RasterFade::new(r, [black; 3], 100, 1).is_none());
        let mut f = RasterFade::new(r, [black; 4], 100, 1).unwrap();
        let mut row = [white; 3];
        f.begin();
        f.observe_strip(&mut StripBuffer::new(IRect::new(2, 2, 3, 1), &mut row).unwrap());
        assert_eq!(row, [white, black, black]);
        assert_eq!(f.next(10, false), None);
        assert_eq!(f.next(60, false), Some(r));
        f.line(3, 2, &mut row[1..]);
        assert_eq!(row[1], Rgb565(0xbdf7));
        f.begin();
        let mut back = [black; 2];
        f.observe(3, 2, &mut back);
        assert_eq!(back, row[1..]);
        assert_eq!(f.next(61, true), Some(r));
        f.line(3, 2, &mut back);
        assert_eq!(back, [black; 2]);
        let mut instant = RasterFade::new(r, [black; 4], 0, 10).unwrap();
        instant.begin();
        instant.observe(3, 2, &mut [white]);
        assert_eq!(instant.next(0, false), Some(IRect::new(3, 2, 1, 1)));
        assert!(!instant.active());
    }

    #[test]
    fn q16_phase_monotone_and_bounded_until_duration() {
        let d = 100_000u64;
        for easing in [
            FixedEasing::Linear,
            FixedEasing::EaseIn,
            FixedEasing::EaseOut,
            FixedEasing::EaseInOut,
            FixedEasing::CubicOut,
        ] {
            assert_eq!(eval_q16_phase(easing, 0, d), 0);
            assert_eq!(eval_q16_phase(easing, d, d), 256);
            assert_eq!(eval_q16_phase(easing, d + 50, d), 256);
            assert_eq!(eval_q16_phase(easing, 0, 0), 256);
            let mut prev = 0;
            for t in (1..d).step_by(997) {
                let p = eval_q16_phase(easing, t, d);
                assert!(p >= prev, "{easing:?} non-monotone at t={t}: {p} < {prev}");
                assert!(p < 256, "{easing:?} prematurely hit 256 at t={t}");
                prev = p;
            }
            assert!(eval_q16_phase(easing, d - 1, d) < 256);
        }
        // CubicOut at 25% elapsed: 1 - 0.75^3 = 0.578125 -> 148 / 256.
        assert_eq!(eval_q16_phase(FixedEasing::CubicOut, d / 4, d), 148);
    }

    #[test]
    fn raster_fade_asymmetric_cubic_out_and_zero_initial_lag() {
        const PRESS_US: u32 = 50_000;
        const RELEASE_US: u32 = 155_000;
        const DEFAULT_US: u32 = 55_000;
        const PERIOD_US: u32 = 8_000;

        let dock = IRect::new(10, 20, 4, 2);
        let black = Rgb565(0);
        let white = Rgb565(0xffff);
        let mut f = RasterFade::new(dock, [black; 16], DEFAULT_US, PERIOD_US)
            .unwrap()
            .with_easing(FixedEasing::CubicOut)
            .with_zero_initial_lag(true);

        // Press: 50 ms asymmetric duration with immediate first-frame blend.
        let mut px = [white];
        f.begin_with_duration(PRESS_US);
        assert_eq!(f.duration(), PRESS_US);
        f.observe(11, 20, &mut px);
        assert_eq!(px[0], black);
        assert_eq!(f.next(0, false), Some(IRect::new(11, 20, 1, 1)));
        let press_first = f.phase();
        assert!(
            (96..=112).contains(&press_first),
            "expected ~41% initial press phase, got {press_first}/256"
        );
        assert!(f.active());

        // Throttled within period, then completes cleanly at PRESS_US - PERIOD_US.
        assert_eq!(f.next(PERIOD_US as u64 - 1, false), None);
        assert_eq!(
            f.next((PRESS_US - PERIOD_US) as u64, false),
            Some(IRect::new(11, 20, 1, 1))
        );
        assert_eq!(f.phase(), 256);
        assert!(!f.active());
        f.line(11, 20, &mut px);
        assert_eq!(px[0], white);

        // Release: 155 ms duration starts gentler and is still active at 50 ms.
        f.begin_with_duration(RELEASE_US);
        assert_eq!(f.duration(), RELEASE_US);
        px[0] = black;
        f.observe(11, 20, &mut px);
        assert_eq!(px[0], white);
        assert_eq!(f.next(100_000, false), Some(IRect::new(11, 20, 1, 1)));
        let release_first = f.phase();
        assert!(release_first >= 32 && release_first < press_first);
        assert_eq!(
            f.next(100_000 + PRESS_US as u64, false),
            Some(IRect::new(11, 20, 1, 1))
        );
        assert!(f.active());
        assert_eq!(
            f.next(100_000 + (RELEASE_US - PERIOD_US) as u64, false),
            Some(IRect::new(11, 20, 1, 1))
        );
        assert!(!f.active());
        f.line(11, 20, &mut px);
        assert_eq!(px[0], black);

        // Default begin() restores the duration passed to new().
        f.begin();
        assert_eq!(f.duration(), DEFAULT_US);

        // set_easing & set_zero_initial_lag round-trip cleanly.
        f.set_easing(FixedEasing::Linear);
        f.set_zero_initial_lag(false);
        px[0] = white;
        f.observe(11, 20, &mut px);
        assert_eq!(f.next(200_000, false), None);
    }

    #[test]
    fn raster_fade_can_defer_flush_and_mid_flight_reversal() {
        let dock = IRect::new(10, 20, 8, 6);
        let sub = IRect::new(12, 21, 4, 3);
        let spanning = IRect::new(8, 20, 12, 6);
        let black = Rgb565(0);
        let white = Rgb565(0xffff);
        let mut f = RasterFade::new(dock, [black; 96], 100, 10)
            .unwrap()
            .with_easing(FixedEasing::CubicOut)
            .with_zero_initial_lag(true);

        // Unprimed: never defer even during capture.
        f.begin();
        assert!(!f.can_defer_flush(sub));
        assert_eq!(f.next(0, false), None);

        // Prime with an idle observation.
        let mut row = [Rgb565(0x1234); 4];
        f.observe(10, 20, &mut row);
        assert!(!f.can_defer_flush(sub));

        // Capturing + primed: contained non-empty rects defer; empty or spanning rects do not.
        f.begin_with_duration(50);
        assert!(f.can_defer_flush(sub));
        assert!(f.can_defer_flush(dock));
        assert!(!f.can_defer_flush(spanning));
        assert!(!f.can_defer_flush(IRect::EMPTY));

        let mut target = [white];
        f.observe(12, 21, &mut target);
        assert_eq!(f.next(100, false), Some(IRect::new(12, 21, 1, 1)));
        assert!(!f.can_defer_flush(sub));

        // Capture mid-flight visible pixel and reverse back to black without jump.
        let mut mid = [black];
        f.line(12, 21, &mut mid);
        assert_ne!(mid[0], black);
        assert_ne!(mid[0], white);

        f.begin_with_duration(150);
        let mut observed = [black];
        f.observe(12, 21, &mut observed);
        assert_eq!(observed[0], mid[0], "mid-flight reversal must not jump");
        assert_eq!(f.next(110, false), Some(IRect::new(12, 21, 1, 1)));
        let mut stepped = [white];
        f.line(12, 21, &mut stepped);
        assert!(stepped[0].0 < mid[0].0);

        // Forced finish aligns exactly with target endpoint.
        assert_eq!(f.next(115, true), Some(IRect::new(12, 21, 1, 1)));
        f.line(12, 21, &mut stepped);
        assert_eq!(stepped[0], black);
        assert!(!f.active());
    }

    #[test]
    fn diff_crossfade_tight_bounds_noop_retarget_and_zero_duration() {
        let bg = Rgb565(0x1082);
        let fg = Rgb565(0xf800);
        let alt = Rgb565(0x07e0);

        // Reject invalid dimensions or undersized cache.
        assert!(DiffCrossfade::new(0, 4, [bg; 32], 100, 10).is_none());
        assert!(DiffCrossfade::new(4, 4, [bg; 31], 100, 10).is_none());

        let mut cf = DiffCrossfade::new(6, 5, [bg; 60], 100, 10).unwrap();
        let frame_a = [bg; 30];
        assert!(cf.reset(&frame_a));
        assert!(!cf.active());

        // Unchanged image -> no-op (dirty_bounds == None).
        assert_eq!(cf.retarget(&frame_a), None);
        assert!(!cf.active());
        assert_eq!(cf.step(0, false), None);

        // Change only pixels in (2, 1)..(5, 4) -> tight dirty_bounds.
        let idx = |x: usize, y: usize| y * 6 + x;
        let mut frame_b = frame_a;
        frame_b[idx(2, 1)] = fg;
        frame_b[idx(4, 3)] = fg;
        let expected_dirty = IRect::new(2, 1, 3, 3);
        assert_eq!(cf.begin(&frame_a, &frame_b), Some(expected_dirty));
        assert!(cf.active());
        assert_eq!(cf.dirty_bounds(), Some(expected_dirty));
        assert_eq!(cf.phase(), 0);
        assert_eq!(cf.sample_pixel(2, 1), bg);

        // Advance halfway: verify row blending skips unchanged pixels and mixes changed pixels.
        assert_eq!(cf.step(10, false), None);
        assert_eq!(cf.step(40, false), Some(expected_dirty));
        let mid_phase = cf.phase();
        assert!(mid_phase > 0 && mid_phase < 256);
        let expected_mid = mix_rgb565(bg, fg, mid_phase);
        assert_eq!(cf.sample_pixel(2, 1), expected_mid);
        assert_eq!(cf.sample_pixel(0, 0), bg);

        let mut row_out = [Rgb565(0); 6];
        cf.blend_row(1, 0..6, &mut row_out);
        assert_eq!(row_out, [bg, bg, expected_mid, bg, bg, bg]);

        // Mid-flight interruption: bake current blended pixel into `from` before retargeting.
        let mut frame_c = frame_a;
        frame_c[idx(2, 1)] = alt;
        frame_c[idx(1, 0)] = alt;
        // (3, 4) was partially blended toward `fg`, now returns to `bg`, so it stays dirty too!
        let retarget_dirty = cf.retarget(&frame_c).unwrap();
        assert_eq!(retarget_dirty, IRect::new(1, 0, 4, 4));
        assert_eq!(cf.phase(), 0);
        // Zero visual jump at phase 0: pixels match exact pre-interrupt blended state.
        assert_eq!(cf.sample_pixel(2, 1), expected_mid);
        assert_eq!(cf.sample_pixel(4, 3), expected_mid);
        assert_eq!(cf.sample_pixel(1, 0), bg);

        // Complete transition and verify exact endpoint alignment across every pixel.
        assert_eq!(cf.step(50, false), None);
        assert_eq!(cf.step(150, false), Some(retarget_dirty));
        assert_eq!(cf.phase(), 256);
        assert!(!cf.active());
        assert_eq!(cf.dirty_bounds(), None);
        for y in 0..5 {
            cf.blend_row(y, 0..6, &mut row_out);
            assert_eq!(row_out, frame_c[y * 6..(y + 1) * 6]);
        }

        // Zero-duration instant snap.
        let mut instant = DiffCrossfade::new(2, 2, [bg; 8], 0, 10)
            .unwrap()
            .with_easing(FixedEasing::Linear);
        let src = [bg; 4];
        let mut dst = [bg; 4];
        dst[3] = fg;
        assert_eq!(instant.begin(&src, &dst), Some(IRect::new(1, 1, 1, 1)));
        assert_eq!(instant.step(0, false), Some(IRect::new(1, 1, 1, 1)));
        assert!(!instant.active());
        assert_eq!(instant.phase(), 256);
        assert_eq!(instant.sample_pixel(1, 1), fg);
    }

    #[test]
    fn skipped_rings_cover_offset_view_once() {
        let r = IRect::new(-3, 4, 7, 5);
        let c = CircularReveal::new((-3, 4), r).unwrap();
        let mut hits = [0; 35];
        for (a, b) in [(0, 350), (350, 350), (350, 100), (350, 1000)] {
            c.ring(a, b, |s| {
                assert_eq!(s.intersect(r), s);
                for x in s.x0..s.x1 {
                    hits[((s.y0 - 4) * 7 + x + 3) as usize] += 1;
                }
            });
        }
        assert_eq!(hits, [1; 35]);
    }

    #[test]
    fn circular_transition_pause_drop_monotonic_and_zero_duration() {
        let bounds = IRect::new(0, 0, 12, 10);
        // Zero duration: first step covers all pixels once and settles immediately.
        let mut instant = CircularTransition::new((6, 5), bounds, 0, 100).unwrap();
        let mut hits = [0u8; 120];
        assert!(instant.step(100, |s| {
            for y in s.y0..s.y1 {
                for x in s.x0..s.x1 {
                    hits[(y * 12 + x) as usize] += 1;
                }
            }
        }));
        assert!(!instant.is_active());
        assert_eq!(instant.progress_permille(), 1000);
        assert_eq!(hits, [1; 120]);
        assert!(!instant.step(101, |_| panic!("settled transition must not emit")));

        // Pause, resume, frame drop, and monotonic radius.
        let mut tr = CircularTransition::new((3, 4), bounds, 100, 1000).unwrap();
        let mut hits = [0u8; 120];
        let mut prev_r = tr.current_radius();
        let mut prev_p = tr.progress_permille();

        // Step at t=1020
        assert!(tr.step(1020, |s| {
            for y in s.y0..s.y1 {
                for x in s.x0..s.x1 {
                    hits[(y * 12 + x) as usize] += 1;
                }
            }
        }));
        assert!(tr.current_radius() >= prev_r);
        assert!(tr.progress_permille() >= prev_p);
        prev_r = tr.current_radius();
        prev_p = tr.progress_permille();

        // Pause at t=1030, advance time while paused -> nothing emitted, progress frozen
        tr.pause(1030);
        assert!(tr.is_paused());
        assert!(!tr.step(1080, |_| panic!("paused transition must not emit")));
        assert_eq!(tr.progress_permille(), prev_p);
        assert_eq!(tr.current_radius(), prev_r);

        // Resume at t=1200 (170ms paused). Slow frame jumps to t=1250 -> catches up skipped rings.
        tr.resume(1200);
        assert!(!tr.is_paused());
        assert!(tr.step(1250, |s| {
            for y in s.y0..s.y1 {
                for x in s.x0..s.x1 {
                    hits[(y * 12 + x) as usize] += 1;
                }
            }
        }));
        assert!(tr.current_radius() >= prev_r);
        assert!(tr.progress_permille() > prev_p);
        assert!(tr.is_active());

        // Final frame at t=1300 (elapsed = 130ms > 100ms) -> covers remaining pixels cleanly.
        assert!(tr.step(1300, |s| {
            for y in s.y0..s.y1 {
                for x in s.x0..s.x1 {
                    hits[(y * 12 + x) as usize] += 1;
                }
            }
        }));
        assert!(!tr.is_active());
        assert_eq!(tr.progress_permille(), 1000);
        assert_eq!(hits, [1; 120]);

        // Overshoot spring curve remains monotonically non-decreasing in radius/permille.
        let mut spring = CircularTransition::new((6, 5), bounds, 100, 0)
            .unwrap()
            .with_easing(Easing::CubicBezier(0.34, 1.56, 0.64, 1.0));
        let mut last_r = 0;
        let mut last_p = 0;
        for t in (5..=100).step_by(5) {
            spring.step(t, |_| {});
            assert!(spring.current_radius() >= last_r);
            assert!(spring.progress_permille() >= last_p);
            last_r = spring.current_radius();
            last_p = spring.progress_permille();
        }
        assert!(!spring.is_active());
        assert_eq!(spring.progress_permille(), 1000);
    }

    #[test]
    fn circular_transition_rapid_reverse_and_cancel_leave_no_ghosting() {
        let bounds = IRect::new(0, 0, 10, 8);
        let old_px = Rgb565(0x1111);
        let new_px = Rgb565(0xaaaa);
        let third_px = Rgb565(0x5555);
        let mut fb = [old_px; 80];

        let paint_span = |fb: &mut [Rgb565], s: IRect, color: Rgb565| {
            for y in s.y0..s.y1 {
                for x in s.x0..s.x1 {
                    fb[(y * 10 + x) as usize] = color;
                }
            }
        };

        for band_h in [1, 2, 4] {
            fb.fill(old_px);
            let mut tr = CircularTransition::new((5, 4), bounds, 100, 0)
                .unwrap()
                .with_cubic_out()
                .with_band_height(band_h);
            assert!(tr.step(40, |s| paint_span(&mut fb, s, new_px)));
            assert!(fb.contains(&new_px) && fb.contains(&old_px));

            assert!(tr.cancel(|s| paint_span(&mut fb, s, old_px)));
            assert!(!tr.is_active());
            assert!(!tr.cancel(|_| panic!("second cancel must be no-op")));
            assert_eq!(fb, [old_px; 80], "band_h={band_h}: cancel must leave zero ghosting");

            let mut tr = CircularTransition::new((2, 2), bounds, 100, 100)
                .unwrap()
                .with_cubic_out()
                .with_band_height(band_h);
            assert!(tr.step(130, |s| paint_span(&mut fb, s, new_px)));
            tr.reverse(135);
            assert!(tr.step(160, |s| paint_span(&mut fb, s, old_px)));
            assert!(!tr.restart((99, 99), 80, 162), "out-of-bounds origin must be rejected");
            assert!(tr.is_active());
            assert!(tr.restart((8, 6), 80, 165));
            assert!(tr.step(200, |s| paint_span(&mut fb, s, third_px)));
            assert!(tr.finish(|s| paint_span(&mut fb, s, third_px)));
            assert!(!tr.is_active());
            assert!(!tr.finish(|_| panic!("second finish must be no-op")));
            assert_eq!(
                fb, [third_px; 80],
                "band_h={band_h}: final frame after rapid reverse must have zero ghosting"
            );
        }
    }

    #[test]
    fn circular_transition_fixed_curves_and_cubic_out_cover_all_pixels_once() {
        let bounds = IRect::new(0, 0, 12, 10);
        let curves = [
            CircularTransition::new((6, 5), bounds, 200, 0)
                .unwrap()
                .with_easing(Easing::Linear),
            CircularTransition::new((6, 5), bounds, 200, 0)
                .unwrap()
                .with_easing(Easing::EaseIn),
            CircularTransition::new((6, 5), bounds, 200, 0)
                .unwrap()
                .with_easing(Easing::EaseOut),
            CircularTransition::new((6, 5), bounds, 200, 0)
                .unwrap()
                .with_easing(Easing::EaseInOut),
            CircularTransition::new((6, 5), bounds, 200, 0)
                .unwrap()
                .with_cubic_out(),
            CircularTransition::new((6, 5), bounds, 200, 0)
                .unwrap()
                .with_fixed_easing(FixedEasing::CubicOut),
        ];
        for mut tr in curves {
            let mut hits = [0u8; 120];
            let mut prev_p = 0;
            for t in (0..=200).step_by(17) {
                tr.step(t, |s| {
                    for y in s.y0..s.y1 {
                        for x in s.x0..s.x1 {
                            hits[(y * 12 + x) as usize] += 1;
                        }
                    }
                });
                assert!(tr.progress_permille() >= prev_p);
                prev_p = tr.progress_permille();
            }
            tr.step(200, |s| {
                for y in s.y0..s.y1 {
                    for x in s.x0..s.x1 {
                        hits[(y * 12 + x) as usize] += 1;
                    }
                }
            });
            assert!(!tr.is_active());
            assert_eq!(tr.progress_permille(), 1000);
            assert_eq!(hits, [1; 120]);
        }
    }

    #[test]
    fn circular_transition_banded_coverage_and_284x240_command_reduction() {
        const W: i32 = 284;
        const H: i32 = 240;
        let bounds = IRect::new(0, 0, W, H);
        let origin = (142, 120);
        let mut counts = [0usize; 3];
        let mut covered = [0u8; (W * H) as usize];

        for (idx, band_h) in [1i32, 2, 4].into_iter().enumerate() {
            covered.fill(0);
            let mut cmds = 0usize;
            let mut tr = CircularTransition::new(origin, bounds, 175, 0)
                .unwrap()
                .with_cubic_out()
                .with_band_height(band_h);
            assert_eq!(tr.band_height(), band_h);

            for t in (14..=182).step_by(14) {
                tr.step(t, |s| {
                    assert_eq!(s.intersect(bounds), s, "band_h={band_h}: emitted rect out of bounds");
                    assert!(!s.is_empty());
                    assert!(s.height() <= band_h);
                    cmds += 1;
                    for y in s.y0..s.y1 {
                        let row = (y * W) as usize;
                        for x in s.x0..s.x1 {
                            covered[row + x as usize] = covered[row + x as usize].saturating_add(1);
                        }
                    }
                });
            }
            assert!(!tr.is_active());
            assert_eq!(tr.progress_permille(), 1000);
            if band_h == 1 {
                assert!(covered.iter().all(|&c| c == 1), "band_h=1 must cover every pixel once");
            } else {
                assert!(
                    covered.iter().all(|&c| c >= 1),
                    "band_h={band_h} must cover 100% of pixels with zero gaps"
                );
            }
            counts[idx] = cmds;
        }

        // Exact command-count reduction on 284x240 175ms/14ms CubicOut reveal:
        // band_h=2 cuts commands by ~2x and band_h=4 cuts commands by ~4x.
        assert!(
            counts[1] * 18 <= counts[0] * 10,
            "expected band_h=2 ({}) <= 56% of band_h=1 ({})",
            counts[1],
            counts[0]
        );
        assert!(
            counts[2] * 35 <= counts[0] * 10,
            "expected band_h=4 ({}) <= 29% of band_h=1 ({})",
            counts[2],
            counts[0]
        );
        std::eprintln!(
            "CircularTransition 284x240 (175ms/14ms CubicOut) IRect commands: band_h=1 => {}, band_h=2 => {}, band_h=4 => {}",
            counts[0],
            counts[1],
            counts[2]
        );
    }

    #[test]
    fn directional_wipe_all_four_directions_and_dropped_frames() {
        let bounds = IRect::new(4, 6, 20, 12);
        let mut hits = [0u8; 240];

        for dir in [
            WipeDirection::LeftToRight,
            WipeDirection::RightToLeft,
            WipeDirection::TopToBottom,
            WipeDirection::BottomToTop,
        ] {
            hits.fill(0);
            let mut wipe: CurtainTransition =
                CurtainTransition::new(bounds, dir, 100, 1000).unwrap();
            assert_eq!(wipe.direction(), dir);
            assert_eq!(wipe.bounds(), bounds);

            // Simulate dropped frames: 1000 -> 1015 -> 1070 -> 1120.
            let mut steps = 0usize;
            for t in [1000u64, 1015, 1070, 1120] {
                if let Some(r) = wipe.step(t) {
                    steps += 1;
                    assert_eq!(r.intersect(bounds), r);
                    for y in r.y0..r.y1 {
                        for x in r.x0..r.x1 {
                            hits[((y - bounds.y0) * 20 + (x - bounds.x0)) as usize] += 1;
                        }
                    }
                }
            }
            assert!(!wipe.is_active());
            assert_eq!(wipe.progress_permille(), 1000);
            assert!((2..=3).contains(&steps));
            assert_eq!(
                hits, [1u8; 240],
                "{dir:?} must cover 100% of bounds exactly once with zero overlap/gaps"
            );
            assert_eq!(wipe.step(1200), None);
        }

        // Zero-duration instant completion.
        let mut instant = DirectionalWipe::new(bounds, WipeDirection::LeftToRight, 0, 50).unwrap();
        assert_eq!(instant.step(50), Some(bounds));
        assert!(!instant.is_active());
        assert_eq!(instant.step(51), None);
        assert!(DirectionalWipe::new(IRect::EMPTY, WipeDirection::LeftToRight, 100, 0).is_none());
    }

    #[test]
    fn directional_wipe_pause_resume_reverse_cancel_restart_and_soft_leading_edge() {
        let bounds = IRect::new(0, 0, 24, 8);
        let old_px = Rgb565(0x1082);
        let new_px = Rgb565(0x07e0);
        let third_px = Rgb565(0xf800);
        let tint = Rgb565(0xffff);
        let mut fb = [old_px; 192];

        let render_step = |fb: &mut [Rgb565], step: WipeStep, dir: WipeDirection, color: Rgb565| {
            let mut strip_buf = [Rgb565(0); 192];
            let area = (step.dirty.width() * step.dirty.height()) as usize;
            let slice = &mut strip_buf[..area];
            slice.fill(color);
            let mut strip = StripBuffer::new(step.dirty, slice).unwrap();
            if let Some(edge) = step.leading_edge {
                assert_eq!(step.dirty.intersect(edge), edge);
                assert!(!step.done);
                apply_soft_leading_edge(&mut strip, edge, dir, tint, 192);
            }
            let w = step.dirty.width() as usize;
            for (row_i, row) in strip.pixels().chunks_exact(w).enumerate() {
                let y = (step.dirty.y0 + row_i as i32) as usize;
                let x0 = step.dirty.x0 as usize;
                fb[y * 24 + x0..y * 24 + x0 + w].copy_from_slice(row);
            }
        };

        let paint_solid = |fb: &mut [Rgb565], rect: IRect, color: Rgb565| {
            for y in rect.y0..rect.y1 {
                for x in rect.x0..rect.x1 {
                    fb[(y * 24 + x) as usize] = color;
                }
            }
        };

        // 1) All 4 directions with soft leading_edge_width = 3:
        //    - <= 1 IRect per frame
        //    - previous leading edge is always overwritten on next step
        //    - 100% exact target pixels after completion (zero residual tint)
        for dir in [
            WipeDirection::LeftToRight,
            WipeDirection::RightToLeft,
            WipeDirection::TopToBottom,
            WipeDirection::BottomToTop,
        ] {
            fb.fill(old_px);
            let mut wipe = DirectionalWipe::new(bounds, dir, 100, 0)
                .unwrap()
                .with_leading_edge(3);
            assert_eq!(wipe.leading_edge_width(), 3);

            let mut prev_edge: Option<IRect> = None;
            for t in [10u64, 25, 60, 90, 100] {
                if let Some(step) = wipe.step_with_edge(t) {
                    if let Some(pe) = prev_edge {
                        assert_eq!(
                            step.dirty.intersect(pe),
                            pe,
                            "{dir:?} at t={t}: next dirty rect must repaint previous leading edge"
                        );
                    }
                    render_step(&mut fb, step, dir, new_px);
                    if step.done {
                        assert!(step.leading_edge.is_none());
                        prev_edge = None;
                    } else {
                        prev_edge = step.leading_edge;
                    }
                }
            }
            assert!(!wipe.is_active());
            assert_eq!(
                fb, [new_px; 192],
                "{dir:?} soft leading edge must leave 0 residual tint on completion"
            );
        }

        // 2) Pause/resume + cancel mid-flight with soft leading edge -> zero ghosting.
        fb.fill(old_px);
        let mut wipe = DirectionalWipe::new(bounds, WipeDirection::LeftToRight, 100, 1000)
            .unwrap()
            .with_leading_edge(3);
        let s1 = wipe.step_with_edge(1020).unwrap();
        assert!(s1.leading_edge.is_some());
        render_step(&mut fb, s1, wipe.direction(), new_px);
        assert!(fb.contains(&new_px));

        wipe.pause(1025);
        assert!(wipe.is_paused());
        assert_eq!(wipe.step_with_edge(1090), None);
        wipe.resume(1125);
        assert!(!wipe.is_paused());
        // After 100ms pause, t=1140 means elapsed=40ms -> advances cleanly.
        let s2 = wipe.step_with_edge(1140).unwrap();
        render_step(&mut fb, s2, wipe.direction(), new_px);

        let cancel_rect = wipe.cancel().unwrap();
        assert!(!wipe.is_active());
        paint_solid(&mut fb, cancel_rect, old_px);
        assert_eq!(
            fb, [old_px; 192],
            "cancel with soft leading edge must restore 100% old_px with zero ghosting"
        );

        // 3) Rapid mid-flight reverse -> reverse -> finish -> zero ghosting or residual tint.
        fb.fill(old_px);
        let mut wipe = DirectionalWipe::new(bounds, WipeDirection::LeftToRight, 100, 0)
            .unwrap()
            .with_leading_edge(3);
        let s1 = wipe.step_with_edge(25).unwrap();
        render_step(&mut fb, s1, wipe.direction(), new_px);

        // Reverse back to old_px from current seam (including tinted edge).
        wipe.reverse(30);
        assert_eq!(wipe.direction(), WipeDirection::RightToLeft);
        let s2 = wipe.step_with_edge(50).unwrap();
        render_step(&mut fb, s2, wipe.direction(), old_px);

        // Reverse again back to new_px, then finish cleanly.
        wipe.reverse(55);
        assert_eq!(wipe.direction(), WipeDirection::LeftToRight);
        let s3 = wipe.step_with_edge(75).unwrap();
        render_step(&mut fb, s3, wipe.direction(), new_px);
        let fin = wipe.finish().unwrap();
        paint_solid(&mut fb, fin, new_px);
        assert!(!wipe.is_active());
        assert_eq!(
            fb, [new_px; 192],
            "double reverse + finish with soft leading edge must leave zero ghosting"
        );

        // 4) Restart mid-flight to a third page -> 100% third_px.
        let mut wipe = DirectionalWipe::new(bounds, WipeDirection::TopToBottom, 100, 0)
            .unwrap()
            .with_leading_edge(2);
        let s1 = wipe.step_with_edge(30).unwrap();
        render_step(&mut fb, s1, wipe.direction(), old_px);
        wipe.restart(WipeDirection::BottomToTop, 80, 40);
        for t in [60u64, 90, 120] {
            if let Some(step) = wipe.step_with_edge(t) {
                render_step(&mut fb, step, wipe.direction(), third_px);
            }
        }
        assert!(!wipe.is_active());
        assert_eq!(
            fb, [third_px; 192],
            "restart to third page must leave 100% third_px with zero ghosting"
        );
    }
}
