//! Shared zero-allocation primitives for `sotf-engine`'s Sans-I/O state-machine kernels.
//!
//! Every kernel in `sotf-engine` (`ManagerKernel`, `PlaybackKernel`, `ProcessingKernel`,
//! `DecoderKernel`) is a pure Mealy reducer over `(State, Input, EngineTime)` with no
//! direct OS I/O, sleeping, locking, or `Instant::now()` calls:
//! - [`EngineTime`] provides deterministic monotonic nanosecond timestamps injected by
//!   either a wall-clock [`EngineClock`] in production thread shells or a [`VirtualClock`]
//!   in unit tests and [`EngineSim`](super::sim).
//! - [`StackEffects`] provides a fixed-capacity, stack-allocated effect list so real-time
//!   worker kernels (`PlaybackKernel`, `ProcessingKernel`, `DecoderKernel`) emit actions
//!   with zero heap allocations.

use core::fmt;
use core::mem::MaybeUninit;
use core::ops::Deref;
use std::time::{Duration, Instant};

/// Monotonic nanosecond timestamp relative to engine creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct EngineTime(pub u64);

impl EngineTime {
    /// Origin timestamp (`0 ns`).
    pub const ZERO: Self = Self(0);

    /// Construct from raw nanoseconds.
    #[inline]
    #[must_use]
    pub const fn from_nanos(nanos: u64) -> Self {
        Self(nanos)
    }

    /// Construct from milliseconds, saturating on overflow.
    #[inline]
    #[must_use]
    pub const fn from_millis(ms: u64) -> Self {
        Self(ms.saturating_mul(1_000_000))
    }

    /// Construct from whole seconds, saturating on overflow.
    #[inline]
    #[must_use]
    pub const fn from_secs(secs: u64) -> Self {
        Self(secs.saturating_mul(1_000_000_000))
    }

    /// Convert a [`Duration`] relative to [`Self::ZERO`], saturating at `u64::MAX` ns (~584 years).
    #[inline]
    #[must_use]
    pub const fn from_duration(duration: Duration) -> Self {
        let nanos = duration.as_nanos();
        if nanos > u64::MAX as u128 {
            Self(u64::MAX)
        } else {
            Self(nanos as u64)
        }
    }

    /// Raw nanosecond value.
    #[inline]
    #[must_use]
    pub const fn as_nanos(self) -> u64 {
        self.0
    }

    /// Return `self + duration`, saturating at `u64::MAX`.
    #[inline]
    #[must_use]
    pub const fn saturating_add(self, duration: Duration) -> Self {
        let add = Self::from_duration(duration).0;
        Self(self.0.saturating_add(add))
    }

    /// Return `self - duration`, saturating at `0`.
    #[inline]
    #[must_use]
    pub const fn saturating_sub(self, duration: Duration) -> Self {
        let sub = Self::from_duration(duration).0;
        Self(self.0.saturating_sub(sub))
    }

    /// Elapsed duration from `earlier` to `self`, saturating to [`Duration::ZERO`] if `self < earlier`.
    #[inline]
    #[must_use]
    pub const fn saturating_duration_since(self, earlier: Self) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }

    /// Return the earlier of two optional deadlines.
    #[inline]
    #[must_use]
    pub fn earliest(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        match (a, b) {
            (Some(x), Some(y)) => Some(x.min(y)),
            (Some(x), None) => Some(x),
            (None, Some(y)) => Some(y),
            (None, None) => None,
        }
    }
}

/// Wall-clock adapter mapping OS [`Instant`]s to [`EngineTime`] in production thread shells.
#[derive(Debug, Clone, Copy)]
pub struct EngineClock {
    origin: Instant,
}

impl EngineClock {
    /// Capture the current [`Instant`] as [`EngineTime::ZERO`].
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }

    /// Construct from an explicit [`Instant`] origin.
    #[inline]
    #[must_use]
    pub const fn with_origin(origin: Instant) -> Self {
        Self { origin }
    }

    /// Sample the current monotonic [`EngineTime`].
    #[inline]
    #[must_use]
    pub fn now(&self) -> EngineTime {
        EngineTime::from_duration(self.origin.elapsed())
    }

    /// Remaining wall-clock duration until `deadline` (zero if already reached).
    #[inline]
    #[must_use]
    pub fn remaining_until(&self, deadline: EngineTime) -> Duration {
        deadline.saturating_duration_since(self.now())
    }
}

impl Default for EngineClock {
    fn default() -> Self {
        Self::new()
    }
}

/// Deterministic virtual clock for unit tests and [`EngineSim`](super::sim).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtualClock {
    now: EngineTime,
}

impl VirtualClock {
    /// Create a virtual clock starting at [`EngineTime::ZERO`].
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            now: EngineTime::ZERO,
        }
    }

    /// Current virtual timestamp.
    #[inline]
    #[must_use]
    pub const fn now(&self) -> EngineTime {
        self.now
    }

    /// Advance virtual time by `delta`.
    #[inline]
    pub fn advance(&mut self, delta: Duration) -> EngineTime {
        self.now = self.now.saturating_add(delta);
        self.now
    }

    /// Advance virtual time directly to `target` if `target > self.now`.
    #[inline]
    pub fn advance_to(&mut self, target: EngineTime) -> EngineTime {
        if target > self.now {
            self.now = target;
        }
        self.now
    }
}

/// Fixed-capacity, stack-allocated effect list for zero-allocation real-time kernels.
///
/// Holds up to `N` effects inline without touching the heap allocator. All initialized
/// elements are properly dropped when the container or its consuming iterator is dropped.
pub struct StackEffects<E, const N: usize> {
    buf: [MaybeUninit<E>; N],
    len: usize,
}

impl<E, const N: usize> StackEffects<E, N> {
    /// Construct an empty effect list.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            // SAFETY: An array of `MaybeUninit<E>` requires no initialization.
            buf: [const { MaybeUninit::uninit() }; N],
            len: 0,
        }
    }

    /// Construct a single-element effect list.
    ///
    /// # Panics
    ///
    /// Panics if `N == 0`.
    #[inline]
    #[must_use]
    pub fn one(effect: E) -> Self {
        let mut effects = Self::new();
        effects.push(effect);
        effects
    }

    /// Maximum inline capacity (`N`).
    #[inline]
    #[must_use]
    pub const fn capacity(&self) -> usize {
        N
    }

    /// Number of effects currently stored.
    #[inline]
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether no effects are stored.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Try to append `effect`, returning `Err(effect)` if already at capacity `N`.
    #[inline]
    pub fn try_push(&mut self, effect: E) -> Result<(), E> {
        if self.len >= N {
            return Err(effect);
        }
        self.buf[self.len].write(effect);
        self.len += 1;
        Ok(())
    }

    /// Append `effect`.
    ///
    /// # Panics
    ///
    /// Panics if `self.len() == N`. Capacities on RT kernels are sized strictly above the
    /// maximum number of effects any single transition arm can emit.
    #[inline]
    pub fn push(&mut self, effect: E) {
        assert!(
            self.try_push(effect).is_ok(),
            "StackEffects capacity overflow (capacity {N})"
        );
    }

    /// View the initialized effects as a slice.
    #[inline]
    #[must_use]
    pub fn as_slice(&self) -> &[E] {
        // SAFETY: `self.buf[..self.len]` is initialized by invariant.
        unsafe { core::slice::from_raw_parts(self.buf.as_ptr().cast::<E>(), self.len) }
    }

    /// Drop all stored effects and reset length to zero.
    #[inline]
    pub fn clear(&mut self) {
        while self.len > 0 {
            self.len -= 1;
            // SAFETY: `self.buf[self.len]` was initialized and is not read again.
            unsafe {
                self.buf[self.len].assume_init_drop();
            }
        }
    }
}

impl<E, const N: usize> Default for StackEffects<E, N> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<E, const N: usize> Deref for StackEffects<E, N> {
    type Target = [E];

    #[inline]
    fn deref(&self) -> &[E] {
        self.as_slice()
    }
}

impl<E, const N: usize> Drop for StackEffects<E, N> {
    fn drop(&mut self) {
        self.clear();
    }
}

impl<E: Clone, const N: usize> Clone for StackEffects<E, N> {
    fn clone(&self) -> Self {
        let mut out = Self::new();
        for item in self.as_slice() {
            out.push(item.clone());
        }
        out
    }
}

impl<E: fmt::Debug, const N: usize> fmt::Debug for StackEffects<E, N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.as_slice().iter()).finish()
    }
}

impl<E: PartialEq, const N: usize, const M: usize> PartialEq<StackEffects<E, M>>
    for StackEffects<E, N>
{
    fn eq(&self, other: &StackEffects<E, M>) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<E: Eq, const N: usize> Eq for StackEffects<E, N> {}

impl<E: PartialEq, const N: usize> PartialEq<[E]> for StackEffects<E, N> {
    fn eq(&self, other: &[E]) -> bool {
        self.as_slice() == other
    }
}

impl<E: PartialEq, const N: usize, const M: usize> PartialEq<[E; M]> for StackEffects<E, N> {
    fn eq(&self, other: &[E; M]) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<E, const N: usize> Extend<E> for StackEffects<E, N> {
    fn extend<I: IntoIterator<Item = E>>(&mut self, iter: I) {
        for item in iter {
            self.push(item);
        }
    }
}

/// Consuming iterator over [`StackEffects`].
pub struct StackEffectsIntoIter<E, const N: usize> {
    buf: [MaybeUninit<E>; N],
    index: usize,
    len: usize,
}

impl<E, const N: usize> Iterator for StackEffectsIntoIter<E, N> {
    type Item = E;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.len {
            return None;
        }
        let idx = self.index;
        self.index += 1;
        // SAFETY: Each index in `0..self.len` is read at most once.
        Some(unsafe { self.buf[idx].assume_init_read() })
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = self.len.saturating_sub(self.index);
        (rem, Some(rem))
    }
}

impl<E, const N: usize> ExactSizeIterator for StackEffectsIntoIter<E, N> {}

impl<E, const N: usize> Drop for StackEffectsIntoIter<E, N> {
    fn drop(&mut self) {
        while self.index < self.len {
            let idx = self.index;
            self.index += 1;
            // SAFETY: Remaining elements in `self.index..self.len` were initialized and unconsumed.
            unsafe {
                self.buf[idx].assume_init_drop();
            }
        }
    }
}

impl<E, const N: usize> IntoIterator for StackEffects<E, N> {
    type Item = E;
    type IntoIter = StackEffectsIntoIter<E, N>;

    #[inline]
    fn into_iter(mut self) -> Self::IntoIter {
        let len = self.len;
        // Prevent `self`'s Drop from dropping elements moved into the iterator.
        self.len = 0;
        // SAFETY: Bitwise copy of `[MaybeUninit<E>; N]` transfers ownership of `0..len`
        // because `self.len` was zeroed above before `self` drops.
        let buf = unsafe { core::ptr::read(&raw const self.buf) };
        StackEffectsIntoIter {
            buf,
            index: 0,
            len,
        }
    }
}

impl<'a, E, const N: usize> IntoIterator for &'a StackEffects<E, N> {
    type Item = &'a E;
    type IntoIter = core::slice::Iter<'a, E>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn engine_time_and_virtual_clock_arithmetic_saturates_cleanly() {
        let mut clock = VirtualClock::new();
        assert_eq!(clock.now(), EngineTime::ZERO);

        let t1 = clock.advance(Duration::from_millis(250));
        assert_eq!(t1, EngineTime::from_millis(250));

        let t2 = clock.advance(Duration::from_secs(2));
        assert_eq!(
            t2.saturating_duration_since(t1),
            Duration::from_secs(2)
        );
        assert_eq!(t1.saturating_duration_since(t2), Duration::ZERO);

        // Advancing backwards via `advance_to` is a monotonic no-op.
        assert_eq!(clock.advance_to(t1), t2);
        assert_eq!(
            EngineTime::earliest(Some(t2), Some(t1)),
            Some(t1)
        );
        assert_eq!(EngineTime::earliest(None, Some(t2)), Some(t2));
        assert_eq!(EngineTime::earliest(None, None), None);

        let max = EngineTime(u64::MAX);
        assert_eq!(max.saturating_add(Duration::from_secs(10)), max);
        assert_eq!(EngineTime::ZERO.saturating_sub(Duration::from_secs(1)), EngineTime::ZERO);
    }

    #[test]
    fn stack_effects_preserves_order_and_drops_every_element_exactly_once() {
        struct DropTracker(usize, Arc<AtomicUsize>);
        impl Drop for DropTracker {
            fn drop(&mut self) {
                self.1.fetch_add(1, Ordering::SeqCst);
            }
        }

        let drops = Arc::new(AtomicUsize::new(0));

        // Full drop without iteration.
        {
            let mut effects: StackEffects<DropTracker, 4> = StackEffects::new();
            effects.push(DropTracker(10, Arc::clone(&drops)));
            effects.push(DropTracker(20, Arc::clone(&drops)));
            effects.push(DropTracker(30, Arc::clone(&drops)));
            assert_eq!(effects.len(), 3);
            assert_eq!(effects[1].0, 20);
        }
        assert_eq!(drops.load(Ordering::SeqCst), 3);

        // Partial iteration drops both consumed and unconsumed elements exactly once.
        drops.store(0, Ordering::SeqCst);
        {
            let mut effects: StackEffects<DropTracker, 4> = StackEffects::new();
            for i in 0..4 {
                assert!(effects.try_push(DropTracker(i, Arc::clone(&drops))).is_ok());
            }
            assert!(effects.try_push(DropTracker(99, Arc::clone(&drops))).is_err());
            // The rejected element dropped immediately (`drops == 1`).
            assert_eq!(drops.load(Ordering::SeqCst), 1);

            let mut iter = effects.into_iter();
            assert_eq!(iter.next().unwrap().0, 0);
            assert_eq!(iter.next().unwrap().0, 1);
            assert_eq!(iter.len(), 2);
            // Leave 2 elements unconsumed and drop `iter`.
        }
        assert_eq!(drops.load(Ordering::SeqCst), 5);
    }

    #[test]
    fn wall_clock_adapter_tracks_elapsed_deadlines() {
        let clock = EngineClock::new();
        let now = clock.now();
        let past = now;
        assert_eq!(clock.remaining_until(past), Duration::ZERO);
        let future = now.saturating_add(Duration::from_secs(60));
        assert!(clock.remaining_until(future) > Duration::from_secs(50));
    }
}
