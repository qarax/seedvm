//! The seedvm event timer: a one-shot timer in nanoseconds of virtual time
//! whose expiry is an edge on IRQ0 (the guest side is kernel patch 0003). It
//! replaces the 8254 PIT, whose 838 ns ticks made Linux's tick fire early and
//! re-arm for the remainder after nearly every tick.
//!
//! The timer may fire late, by at most its slack: once virtual time reaches
//! the deadline, it expires at the first guest-caused exit, and the VMM stops
//! the guest exactly at deadline + slack only if no exit came by then. Guest
//! exits happen at fixed points of the guest's own execution, so where a
//! timer fires is the same in every run. With a slack of 0 every deadline is
//! an exact stop. The slack is part of the machine: a snapshot carries it.

use anyhow::Result;

use crate::codec::{Dec, Enc};

/// 32-bit write: expire this many nanoseconds from now.
pub const ARM: u16 = 0xde8;
/// 8-bit write: cancel.
pub const STOP: u16 = 0xdec;

/// The slack a run has unless it asks for another: 1 ms, a tenth of the
/// guest's 10 ms tick.
pub const DEFAULT_SLACK: u64 = 1_000_000;

/// The largest slack a run may have: one second of virtual time.
pub const MAX_SLACK: u64 = 1_000_000_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventTimer {
    deadline: Option<u64>,
    /// How late the timer may fire, in nanoseconds of virtual time.
    slack: u64,
}

impl EventTimer {
    pub fn new(slack: u64) -> Self {
        EventTimer { deadline: None, slack }
    }

    pub fn slack(&self) -> u64 {
        self.slack
    }

    pub fn arm(&mut self, delta: u32, now: u64) {
        self.deadline = Some(now + u64::from(delta));
    }

    pub fn stop(&mut self) {
        self.deadline = None;
    }

    /// The deadline: from then on the timer expires at any guest exit, and an
    /// idle guest skips ahead exactly to it.
    pub fn next_deadline(&self) -> Option<u64> {
        self.deadline
    }

    /// The latest the timer may expire: where the VMM stops the guest for it.
    pub fn latest_expiry(&self) -> Option<u64> {
        self.deadline.map(|d| d + self.slack)
    }

    /// Expires the timer if virtual time `now` has reached its deadline (it
    /// then disarms); returns the deadline it had.
    pub fn advance(&mut self, now: u64) -> Option<u64> {
        let expired = self.deadline.filter(|d| *d <= now);
        if expired.is_some() {
            self.deadline = None;
        }
        expired
    }

    pub fn encode(&self, e: &mut Enc) {
        e.opt_u64(self.deadline);
        e.u64(self.slack);
    }

    pub fn decode(d: &mut Dec) -> Result<Self> {
        Ok(EventTimer { deadline: d.opt_u64()?, slack: d.u64()? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expires_once_at_its_deadline() {
        let mut t = EventTimer::new(0);
        t.arm(10_000, 5_000);
        assert_eq!(t.next_deadline(), Some(15_000));
        assert_eq!(t.latest_expiry(), Some(15_000));
        assert_eq!(t.advance(14_999), None);
        assert_eq!(t.advance(15_000), Some(15_000));
        assert_eq!(t.next_deadline(), None);
        assert_eq!(t.advance(100_000), None);
    }

    #[test]
    fn with_slack_it_may_expire_late_but_no_later_than_the_slack() {
        let mut t = EventTimer::new(1_000);
        t.arm(10_000, 5_000);
        assert_eq!(t.next_deadline(), Some(15_000));
        assert_eq!(t.latest_expiry(), Some(16_000));
        assert_eq!(t.advance(14_999), None);
        assert_eq!(t.advance(15_400), Some(15_000));
    }

    #[test]
    fn arming_again_replaces_and_stop_cancels() {
        let mut t = EventTimer::new(0);
        t.arm(10_000, 0);
        t.arm(500, 1_000);
        assert_eq!(t.next_deadline(), Some(1_500));
        t.stop();
        assert_eq!(t.advance(u64::MAX), None);
    }

    #[test]
    fn the_slack_round_trips() {
        let mut t = EventTimer::new(250_000);
        t.arm(7, 3);
        let mut e = Enc::default();
        t.encode(&mut e);
        assert_eq!(EventTimer::decode(&mut Dec::new(&e.0)).unwrap(), t);
    }
}
