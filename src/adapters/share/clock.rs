//! The clock every share deadline reads (Story 26.4): the suspend-inclusive monotonic clock
//! of the host that issues a link, never the wall clock and never a clock the holder sends.
//!
//! A [`Tick`] is one reading with the boot it belongs to. Readings of different boots are not
//! comparable, and a reading the kernel refused is the clockless tick: every deadline test
//! against it fails closed.

use std::time::Duration;

use crate::domain::services::pairing::{ClockReading, Hex};

/// One reading of the clock, with its boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tick {
    boot: [u8; 16],
    nanos: u64,
}

impl Tick {
    /// The reading of boot `boot` at `nanos`. A zero boot is the clockless tick.
    #[must_use]
    pub const fn at(boot: [u8; 16], nanos: u64) -> Self {
        Self { boot, nanos }
    }

    /// The reading that stands for "the clock cannot be read".
    #[must_use]
    pub const fn clockless() -> Self {
        Self::at([0; 16], 0)
    }

    #[must_use]
    pub fn from_reading(reading: ClockReading) -> Self {
        Self::at(reading.boot.0, reading.nanos)
    }

    /// Whether this is a real reading.
    #[must_use]
    pub fn is_readable(&self) -> bool {
        self.boot != [0; 16]
    }

    /// This reading moved forward by `by`; `None` for the clockless tick or an overflow.
    #[must_use]
    pub fn plus(self, by: Duration) -> Option<Self> {
        if !self.is_readable() {
            return None;
        }
        let nanos = u64::try_from(by.as_nanos()).ok()?;
        Some(Self::at(self.boot, self.nanos.checked_add(nanos)?))
    }

    /// Whether this reading is strictly before `deadline`, on the same boot. Anything
    /// else (the deadline itself, a later reading, another boot, no clock) is `false`.
    #[must_use]
    pub fn is_before(self, deadline: Self) -> bool {
        self.is_readable()
            && deadline.is_readable()
            && self.boot == deadline.boot
            && self.nanos < deadline.nanos
    }

    /// How long from this reading to `later`, on the same boot; zero when `later` is not
    /// after it, `None` across boots or without a clock.
    #[must_use]
    pub fn until(self, later: Self) -> Option<Duration> {
        (self.is_readable() && later.is_readable() && self.boot == later.boot)
            .then(|| Duration::from_nanos(later.nanos.saturating_sub(self.nanos)))
    }
}

/// Where the issuer reads time.
pub trait ShareClock: Send + Sync {
    fn now(&self) -> Tick;
}

/// The host's suspend-inclusive monotonic clock (`CLOCK_BOOTTIME` with the boot id); the
/// clockless tick where the host has none.
#[derive(Clone, Copy, Debug, Default)]
pub struct BoottimeClock;

impl ShareClock for BoottimeClock {
    fn now(&self) -> Tick {
        Tick::from_reading(crate::adapters::peer_authority::monotonic_reading())
    }
}

/// The boot of a reading, for tests that build their own ticks.
#[must_use]
pub fn boot_of(reading: &ClockReading) -> Hex<16> {
    reading.boot
}
