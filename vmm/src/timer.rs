//! The seedvm event timer: a one-shot timer in nanoseconds of virtual time
//! whose expiry is an edge on IRQ0 (the guest side is kernel patch 0003). It
//! replaces the 8254 PIT, whose 838 ns ticks made Linux's tick fire early and
//! re-arm for the remainder after nearly every tick.

use anyhow::Result;

use crate::codec::{Dec, Enc};

/// 32-bit write: expire this many nanoseconds from now.
pub const ARM: u16 = 0xde8;
/// 8-bit write: cancel.
pub const STOP: u16 = 0xdec;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EventTimer {
    deadline: Option<u64>,
}

impl EventTimer {
    pub fn arm(&mut self, delta: u32, now: u64) {
        self.deadline = Some(now + u64::from(delta));
    }

    pub fn stop(&mut self) {
        self.deadline = None;
    }

    pub fn next_deadline(&self) -> Option<u64> {
        self.deadline
    }

    /// Whether the timer expired by virtual time `now` (it then disarms).
    pub fn advance(&mut self, now: u64) -> bool {
        let expired = self.deadline.is_some_and(|d| d <= now);
        if expired {
            self.deadline = None;
        }
        expired
    }

    pub fn encode(&self, e: &mut Enc) {
        e.opt_u64(self.deadline);
    }

    pub fn decode(d: &mut Dec) -> Result<Self> {
        Ok(EventTimer { deadline: d.opt_u64()? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expires_once_at_its_deadline() {
        let mut t = EventTimer::default();
        t.arm(10_000, 5_000);
        assert_eq!(t.next_deadline(), Some(15_000));
        assert!(!t.advance(14_999));
        assert!(t.advance(15_000));
        assert_eq!(t.next_deadline(), None);
        assert!(!t.advance(100_000));
    }

    #[test]
    fn arming_again_replaces_and_stop_cancels() {
        let mut t = EventTimer::default();
        t.arm(10_000, 0);
        t.arm(500, 1_000);
        assert_eq!(t.next_deadline(), Some(1_500));
        t.stop();
        assert!(!t.advance(u64::MAX));
    }
}
