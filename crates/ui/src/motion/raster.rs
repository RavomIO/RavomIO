//! Integer motion primitives for strip renderers. All storage belongs to the caller.
use crate::{DamageList, Easing, FixedEasing, IRect, Rgb565, StripBuffer};

/// Blend encoded RGB565 channels, 0 = source, 256 or more = destination.
#[inline]
pub fn mix_rgb565(a: Rgb565, b: Rgb565, phase: u32) -> Rgb565 {
    let phase = phase.min(256);
    let channel =
        |mask| (((a.0 as u32 & mask) * (256 - phase) + (b.0 as u32 & mask) * phase) >> 8) & mask;
    Rgb565((channel(0xf800) | channel(0x07e0) | channel(0x1f)) as u16)
}

/// Reversible fixed-point eased pixel-diff animator. Observe the initial image before calling
/// [`Self::begin`]. Time and period use the same caller-defined ticks. No internal allocation.
pub struct RasterFade<B> {
    bounds: IRect,
    cache: B,
    area: usize,
    damage: DamageList<1>,
    capturing: bool,
    primed: bool,
    easing: FixedEasing,
    zero_initial_lag: bool,
    default_duration: u32,
    duration: u32,
    period: u32,
    start: u64,
    last: u64,
    phase: u32,
}

impl<B: AsMut<[Rgb565]> + AsRef<[Rgb565]>> RasterFade<B> {
    /// Needs two packed frames. Returns None for an empty region or insufficient budget.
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
            easing: FixedEasing::EaseOut,
            zero_initial_lag: false,
            default_duration: duration,
            duration,
            period,
            start: 0,
            last: 0,
            phase: 256,
        })
    }

    /// Configures the pure-integer Q16 easing curve (default: [`FixedEasing::EaseOut`]).
    #[inline]
    #[must_use]
    pub fn with_easing(mut self, easing: FixedEasing) -> Self {
        self.easing = easing;
        self
    }

    /// Updates the pure-integer Q16 easing curve used for subsequent frames.
    #[inline]
    pub fn set_easing(&mut self, easing: FixedEasing) {
        self.easing = easing;
    }

    /// Enables or disables zero-initial-lag mode (default: `false`).
    ///
    /// When enabled, the first `next(now, false)` after capture advances immediately by one
    /// `period` instead of stalling at `phase = 0` for the first frame interval.
    #[inline]
    #[must_use]
    pub fn with_zero_initial_lag(mut self, enabled: bool) -> Self {
        self.zero_initial_lag = enabled;
        self
    }

    /// Updates zero-initial-lag mode.
    #[inline]
    pub fn set_zero_initial_lag(&mut self, enabled: bool) {
        self.zero_initial_lag = enabled;
    }

    #[inline]
    pub fn active(&self) -> bool {
        !self.damage.is_empty()
    }

    /// Current blend phase in `0..=256` (`0` = start frame, `256` = settled target frame).
    #[inline]
    pub fn phase(&self) -> u32 {
        self.phase
    }

    /// Active transition duration in caller-defined ticks.
    #[inline]
    pub fn duration(&self) -> u32 {
        self.duration
    }

    /// Returns `true` when `rect` lies completely inside a primed region during target capture,
    /// allowing callers to defer flushing unchanged pixels until the immediately following `next()`.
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

    /// Freeze the visible pixels, including an unfinished previous transition, using the default
    /// duration passed to [`Self::new`].
    pub fn begin(&mut self) {
        self.begin_with_duration(self.default_duration);
    }

    /// Freeze the visible pixels and start a transition with an explicit `duration` override
    /// (for asymmetric press/release timings). Subsequent [`Self::begin`] calls revert to the
    /// default duration passed to [`Self::new`].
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

    #[inline]
    fn eval_phase(&self, elapsed: u64, duration: u64) -> u32 {
        if duration == 0 || elapsed >= duration {
            return 256;
        }
        if elapsed == 0 {
            return 0;
        }
        let t_q16 = ((elapsed << 16) / duration) as u32;
        let eased_q16 = self.easing.at(t_q16);
        ((eased_q16 + 128) >> 8).min(255)
    }

    /// End capture and advance once. Repaint the returned rectangle using `line()`.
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
            self.eval_phase(elapsed, duration)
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
pub struct CircularTransition {
    reveal: CircularReveal,
    duration: u32,
    curve: TransitionCurve,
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
            self.reveal.ring(0, self.drawn_permille, &mut emit);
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
            self.reveal.ring(self.drawn_permille, 1000, &mut emit);
        }
        self.drawn_permille = 1000;
        self.active = false;
        self.paused_at = None;
        true
    }

    /// Advances the transition to `now` and emits clipped row spans for the newly covered ring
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
                .ring(self.drawn_permille, target_permille, &mut emit);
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

#[cfg(test)]
mod tests {
    use super::*;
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
    fn raster_fade_asymmetric_cubic_out_zero_initial_lag_and_exact_endpoints() {
        let bounds = IRect::new(10, 20, 4, 2);
        let default_dur = 55_000u32;
        let press_dur = 50_000u32;
        let release_dur = 155_000u32;
        let period = 8_000u32;
        let mut f = RasterFade::new(bounds, [Rgb565(0); 16], default_dur, period)
            .unwrap()
            .with_easing(FixedEasing::CubicOut)
            .with_zero_initial_lag(true);
        assert_eq!(f.duration(), default_dur);
        assert_eq!(f.phase(), 256);

        // Press: asymmetric short duration (50ms) with immediate first-frame progress.
        f.begin_with_duration(press_dur);
        assert_eq!(f.duration(), press_dur);
        assert_eq!(f.phase(), 0);
        let mut px = [Rgb565(0xffff)];
        f.observe(11, 21, &mut px);
        assert_eq!(px[0], Rgb565(0));

        // Zero initial lag: first next(0, false) immediately steps by lead = period (8ms).
        assert_eq!(f.next(0, false), Some(IRect::new(11, 21, 1, 1)));
        let press_first_phase = f.phase();
        assert!(
            (96..=112).contains(&press_first_phase),
            "expected ~41% initial cubic-out press snap, got {press_first_phase}/256"
        );
        assert!(f.active());

        // Throttled within period.
        assert_eq!(f.next(period as u64 - 1, false), None);

        // Completes cleanly at press_dur - period with exact target endpoint.
        assert_eq!(
            f.next((press_dur - period) as u64, false),
            Some(IRect::new(11, 21, 1, 1))
        );
        assert_eq!(f.phase(), 256);
        assert!(!f.active());
        f.line(11, 21, &mut px);
        assert_eq!(px[0], Rgb565(0xffff));

        // Release: asymmetric longer duration (155ms) has gentler initial step and is still active at 50ms.
        f.begin_with_duration(release_dur);
        assert_eq!(f.duration(), release_dur);
        px[0] = Rgb565(0);
        f.observe(11, 21, &mut px);
        assert_eq!(px[0], Rgb565(0xffff));

        assert_eq!(f.next(100_000, false), Some(IRect::new(11, 21, 1, 1)));
        let release_first_phase = f.phase();
        assert!(
            release_first_phase >= 32 && release_first_phase < press_first_phase,
            "expected gentler initial release step, got {release_first_phase}/256"
        );
        assert_eq!(
            f.next(100_000 + press_dur as u64, false),
            Some(IRect::new(11, 21, 1, 1))
        );
        assert!(f.active(), "release must still be animating at 50ms");
        assert!(f.phase() < 256);

        assert_eq!(
            f.next(100_000 + (release_dur - period) as u64, false),
            Some(IRect::new(11, 21, 1, 1))
        );
        assert_eq!(f.phase(), 256);
        assert!(!f.active());
        f.line(11, 21, &mut px);
        assert_eq!(px[0], Rgb565(0));

        // Calling begin() reverts duration back to default_duration.
        f.begin();
        assert_eq!(f.duration(), default_dur);
        assert_eq!(f.next(300_000, false), None);

        // Runtime setters toggle easing and zero_initial_lag.
        f.set_easing(FixedEasing::Linear);
        f.set_zero_initial_lag(false);
        f.begin();
        px[0] = Rgb565(0xffff);
        f.observe(11, 21, &mut px);
        assert_eq!(f.next(400_000, false), None);
        assert_eq!(f.phase(), 0);
        assert_eq!(
            f.next(400_000 + default_dur as u64 / 2, false),
            Some(IRect::new(11, 21, 1, 1))
        );
        assert!((127..=129).contains(&f.phase()));
        assert_eq!(f.next(400_000 + default_dur as u64, false), Some(IRect::new(11, 21, 1, 1)));
        assert_eq!(f.phase(), 256);
        assert!(!f.active());
    }

    #[test]
    fn raster_fade_can_defer_flush_boundaries() {
        let bounds = IRect::new(186, 144, 82, 80);
        let inner = IRect::new(186, 144, 47, 42);
        let partial_outside = IRect::new(180, 144, 47, 42);
        let full_screen = IRect::new(0, 0, 284, 240);
        let mut f = RasterFade::new(bounds, [Rgb565(0); 82 * 80 * 2], 50_000, 8_000)
            .unwrap()
            .with_easing(FixedEasing::CubicOut)
            .with_zero_initial_lag(true);

        // Unprimed -> never defer even while capturing inside bounds.
        f.begin_with_duration(50_000);
        assert!(!f.can_defer_flush(inner));
        assert!(!f.can_defer_flush(IRect::EMPTY));
        assert_eq!(f.next(0, false), None);

        // Prime via idle non-capturing observe -> still false because not capturing.
        let mut seed = [Rgb565(0x1234); 4];
        f.observe(186, 144, &mut seed);
        assert!(!f.can_defer_flush(inner));

        // Primed + capturing: inside bounds -> true; empty / spanning outside -> false.
        f.begin_with_duration(50_000);
        assert!(f.can_defer_flush(inner));
        assert!(f.can_defer_flush(bounds));
        assert!(!f.can_defer_flush(IRect::EMPTY));
        assert!(!f.can_defer_flush(partial_outside));
        assert!(!f.can_defer_flush(full_screen));

        // Post-capture (after next() clears capturing) -> false.
        f.observe(186, 144, &mut [Rgb565(0xffff)]);
        assert!(f.next(10, false).is_some());
        assert!(!f.can_defer_flush(inner));
    }

    #[test]
    fn raster_fade_rapid_mid_flight_reversal_has_no_jump() {
        let bounds = IRect::new(0, 0, 4, 2);
        let mut f = RasterFade::new(bounds, [Rgb565(0); 16], 100, 10)
            .unwrap()
            .with_easing(FixedEasing::CubicOut)
            .with_zero_initial_lag(true);

        // Prime baseline to black.
        let mut row = [Rgb565(0); 4];
        f.observe(0, 0, &mut row);

        // Start fast press toward white.
        f.begin_with_duration(50);
        row[1] = Rgb565(0xffff);
        f.observe(0, 0, &mut row);
        assert_eq!(row[1], Rgb565(0));

        assert!(f.next(0, false).is_some());
        assert!(f.next(10, false).is_some());
        let mut mid = [Rgb565(0)];
        f.line(1, 0, &mut mid);
        assert_ne!(mid[0], Rgb565(0));
        assert_ne!(mid[0], Rgb565(0xffff));

        // Rapid mid-flight reversal to black: observed pixel must equal exact visible mid-blend.
        f.begin_with_duration(155);
        let mut rev = [Rgb565(0)];
        f.observe(1, 0, &mut rev);
        assert_eq!(rev[0], mid[0], "reversal must freeze visible pixel without jump");

        // Immediate rebound step moves smoothly toward black.
        assert!(f.next(10, false).is_some());
        let mut stepped = [Rgb565(0)];
        f.line(1, 0, &mut stepped);
        assert!(stepped[0].0 < mid[0].0);
        assert!(f.active());

        // Forced finish aligns exactly with target endpoint.
        assert!(f.next(15, true).is_some());
        f.line(1, 0, &mut stepped);
        assert_eq!(stepped[0], Rgb565(0));
        assert_eq!(f.phase(), 256);
        assert!(!f.active());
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

        // Even with an overshoot spring curve, radius and permille stay monotonic.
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

        // 1) Start transition to new_px, advance halfway, then cancel -> clean restoration to old_px.
        let mut tr = CircularTransition::new((5, 4), bounds, 100, 0).unwrap();
        assert!(tr.step(40, |s| paint_span(&mut fb, s, new_px)));
        assert!(fb.contains(&new_px) && fb.contains(&old_px));

        assert!(tr.cancel(|s| paint_span(&mut fb, s, old_px)));
        assert!(!tr.is_active());
        assert_eq!(fb, [old_px; 80], "cancel must leave zero ghosting");

        // 2) Rapid reverse: old -> new -> old -> third, completing cleanly to third_px.
        let mut tr = CircularTransition::new((2, 2), bounds, 100, 100).unwrap();
        assert!(tr.step(130, |s| paint_span(&mut fb, s, new_px)));
        tr.reverse(135);
        assert!(tr.step(160, |s| paint_span(&mut fb, s, old_px)));
        assert!(tr.restart((8, 6), 80, 165));
        assert!(tr.step(200, |s| paint_span(&mut fb, s, third_px)));
        assert!(tr.step(250, |s| paint_span(&mut fb, s, third_px)));
        assert!(!tr.is_active());
        assert_eq!(
            fb, [third_px; 80],
            "final frame after rapid reverse must have zero ghosting"
        );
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
}
