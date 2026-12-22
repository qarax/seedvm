//! The seedvm event timer: a one-shot timer in nanoseconds of virtual time
//! whose expiry is an edge on IRQ0 (the guest side is kernel patch 0003). It
//! replaces the 8254 PIT, whose 838 ns ticks made Linux's tick fire early and
//! re-arm for the remainder after nearly every tick.
//!
//! The timer may fire late, by at most its slack: once virtual time reaches
//! the deadline, it expires at the first guest-caused exit, and the VMM stops
//! the guest exactly at deadline + slack only if no exit came by then. Guest
//! exits happen at fixed points of the guest's own execution, so where a
//! timer fires is the same in every run.
//!
//! Were every timer like that, code between two exits closer together than
//! the slack could never be preempted: the interrupt would always wait for
//! the second exit, and a race in between would never show. So one timer in
//! `EXACT_ONE_IN`, drawn from the boot seed, expires at one exact point
//! instead, drawn from the same range, whatever exits come before it.
//!
//! An idle guest has nothing to preempt: it wakes exactly at the deadline.
//!
//! With a slack of 0 every deadline is an exact stop. The slack and the
//! generator are part of the machine: a snapshot carries them.

use anyhow::{Result, bail};

use crate::codec::{Dec, Enc};
use crate::rng::Rng;

/// 32-bit write: expire this many nanoseconds from now.
pub const ARM: u16 = 0xde8;
/// 8-bit write: cancel.
pub const STOP: u16 = 0xdec;

/// The slack a run has unless it asks for another: 1 ms, a tenth of the
/// guest's 10 ms tick.
pub const DEFAULT_SLACK: u64 = 1_000_000;

/// The largest slack a run may have: one second of virtual time.
const MAX_SLACK: u64 = 1_000_000_000;

/// Whether a run may have this slack: from its options, or in a snapshot.
pub fn check_slack(slack: u64) -> Result<()> {
    if slack > MAX_SLACK {
        bail!("the timer slack is at most {MAX_SLACK} ns");
    }
    Ok(())
}

/// One timer in this many expires at an exact point. Each costs an exact stop
/// where most others cost none.
const EXACT_ONE_IN: u64 = 8;

/// An armed timer, in virtual time.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Armed {
    /// What the guest asked for.
    deadline: u64,
    /// From here on, any guest exit expires it.
    earliest: u64,
    /// Where the VMM stops the guest to expire it.
    latest: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventTimer {
    armed: Option<Armed>,
    /// How late the timer may fire, in nanoseconds of virtual time.
    slack: u64,
    /// Draws which timers expire at an exact point, and where.
    rng: Rng,
}

impl EventTimer {
    pub fn new(slack: u64, rng: Rng) -> Self {
        EventTimer { armed: None, slack, rng }
    }

    pub fn slack(&self) -> u64 {
        self.slack
    }

    pub fn arm(&mut self, delta: u32, now: u64) {
        let deadline = now + u64::from(delta);
        let (earliest, latest) = if self.rng.next_u64().is_multiple_of(EXACT_ONE_IN) {
            let at = deadline + self.rng.next_u64() % (self.slack + 1);
            (at, at)
        } else {
            (deadline, deadline + self.slack)
        };
        self.armed = Some(Armed { deadline, earliest, latest });
    }

    pub fn stop(&mut self) {
        self.armed = None;
    }

    /// The deadline: where an idle guest skips ahead to.
    pub fn next_deadline(&self) -> Option<u64> {
        self.armed.as_ref().map(|a| a.deadline)
    }

    /// The latest the timer may expire: where the VMM stops the guest for it.
    pub fn latest_expiry(&self) -> Option<u64> {
        self.armed.as_ref().map(|a| a.latest)
    }

    /// Expires the timer if at virtual time `now` a guest exit may (it then
    /// disarms); returns the deadline it had.
    pub fn advance(&mut self, now: u64) -> Option<u64> {
        self.armed.take_if(|a| a.earliest <= now).map(|a| a.deadline)
    }

    /// Expires the timer for an idle guest, which has skipped to its
    /// deadline; returns the deadline.
    pub fn wake(&mut self) -> Option<u64> {
        self.armed.take().map(|a| a.deadline)
    }

    pub fn encode(&self, e: &mut Enc) {
        e.bool(self.armed.is_some());
        if let Some(a) = &self.armed {
            e.u64(a.deadline);
            e.u64(a.earliest);
            e.u64(a.latest);
        }
        e.u64(self.slack);
        e.u64(self.rng.state());
    }

    pub fn decode(d: &mut Dec) -> Result<Self> {
        let armed =
            if d.bool()? { Some(Armed { deadline: d.u64()?, earliest: d.u64()?, latest: d.u64()? }) } else { None };
        let slack = d.u64()?;
        check_slack(slack)?;
        Ok(EventTimer { armed, slack, rng: Rng::new(d.u64()?) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A timer armed at 5,000 for 15,000 with a slack of 1,000, of the wanted
    /// kind: seeds are tried until one draws it.
    fn armed(exact: bool) -> EventTimer {
        (0..)
            .map(|seed| {
                let mut t = EventTimer::new(1_000, Rng::new(seed));
                t.arm(10_000, 5_000);
                t
            })
            .find(|t| t.armed.as_ref().is_some_and(|a| (a.earliest == a.latest) == exact))
            .unwrap()
    }

    #[test]
    fn expires_once_at_its_deadline() {
        let mut t = EventTimer::new(0, Rng::new(1));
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
        let mut t = armed(false);
        assert_eq!(t.next_deadline(), Some(15_000));
        assert_eq!(t.latest_expiry(), Some(16_000));
        assert_eq!(t.advance(14_999), None);
        assert_eq!(t.advance(15_400), Some(15_000));
    }

    #[test]
    fn an_exact_timer_lets_exits_past_its_deadline_go_by() {
        let mut t = armed(true);
        let at = t.latest_expiry().unwrap();
        assert!((15_000..=16_000).contains(&at));
        assert_eq!(t.advance(at - 1), None);
        assert_eq!(t.advance(at), Some(15_000));
        assert_eq!(t.latest_expiry(), None);
    }

    #[test]
    fn an_idle_guest_wakes_at_the_deadline_of_either_kind() {
        for exact in [false, true] {
            let mut t = armed(exact);
            assert_eq!(t.next_deadline(), Some(15_000));
            assert_eq!(t.wake(), Some(15_000));
            assert_eq!(t.wake(), None);
        }
    }

    #[test]
    fn one_timer_in_eight_is_exact_anywhere_in_the_slack() {
        let mut t = EventTimer::new(1_000, Rng::new(1));
        let mut late = Vec::new();
        for _ in 0..8_000 {
            t.arm(10_000, 5_000);
            let a = t.armed.as_ref().unwrap();
            if a.earliest == a.latest {
                late.push(a.latest - a.deadline);
            }
        }
        assert!((900..1_100).contains(&late.len()), "{} of 8000", late.len());
        assert!(late.iter().all(|l| *l <= 1_000));
        assert!(late.iter().any(|l| *l < 50) && late.iter().any(|l| *l > 950));
    }

    #[test]
    fn arming_again_replaces_and_stop_cancels() {
        let mut t = EventTimer::new(0, Rng::new(1));
        t.arm(10_000, 0);
        t.arm(500, 1_000);
        assert_eq!(t.next_deadline(), Some(1_500));
        t.stop();
        assert_eq!(t.advance(u64::MAX), None);
    }

    #[test]
    fn the_state_round_trips() {
        for t in [EventTimer::new(250_000, Rng::new(1)), armed(false), armed(true)] {
            let mut e = Enc::default();
            t.encode(&mut e);
            assert_eq!(EventTimer::decode(&mut Dec::new(&e.0)).unwrap(), t);
        }
    }

    #[test]
    fn a_state_with_too_long_a_slack_is_refused() {
        let mut e = Enc::default();
        EventTimer::new(u64::MAX, Rng::new(1)).encode(&mut e);
        assert!(EventTimer::decode(&mut Dec::new(&e.0)).is_err());
    }
}
