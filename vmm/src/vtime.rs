//! Virtual time: the only clock the guest can observe.
//!
//! It advances with the guest's retired conditional branches and jumps
//! forward when the guest idles, so it is a function of the guest's execution
//! alone. Every device deadline is in virtual nanoseconds.

/// Virtual nanoseconds per retired conditional branch. Measured on the
/// i7-8750H this was built on: a guest xorshift loop retires one conditional
/// branch per 2.03 ns of host time, the soak mix one per 2.18 ns.
pub const NS_PER_BRANCH: u64 = 2;

#[derive(Clone, Debug, Default)]
pub struct VirtualClock {
    /// Total time skipped over while the guest was halted.
    skipped: u64,
}

impl VirtualClock {
    /// Virtual time once the guest has retired `branches` conditional branches.
    pub fn now(&self, branches: u64) -> u64 {
        branches * NS_PER_BRANCH + self.skipped
    }

    pub fn skipped(&self) -> u64 {
        self.skipped
    }

    /// A clock that has skipped `skipped` nanoseconds (from a snapshot).
    pub fn with_skipped(skipped: u64) -> Self {
        VirtualClock { skipped }
    }

    /// Virtual time passes without the guest running (a stall fault).
    pub fn stall(&mut self, ns: u64) {
        self.skipped += ns;
    }

    /// The branch count at which virtual time first reaches `deadline`, if
    /// the guest does not idle before.
    pub fn branch_target(&self, deadline: u64) -> u64 {
        (deadline - self.skipped).div_ceil(NS_PER_BRANCH)
    }

    /// The guest idles with nothing to do until `deadline`: jump there.
    /// Returns the time skipped (zero when the deadline already passed).
    pub fn skip_to(&mut self, branches: u64, deadline: u64) -> u64 {
        let skip = deadline.saturating_sub(self.now(branches));
        self.skipped += skip;
        skip
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advances_with_branches() {
        let clock = VirtualClock::default();
        assert_eq!(clock.now(0), 0);
        assert_eq!(clock.now(1234), 1234 * NS_PER_BRANCH);
    }

    #[test]
    fn skipping_lands_exactly_on_the_deadline() {
        let mut clock = VirtualClock::default();
        assert_eq!(clock.skip_to(100, 5_000_000), 5_000_000 - 100 * NS_PER_BRANCH);
        assert_eq!(clock.now(100), 5_000_000);
        // Work after the skip keeps counting from there.
        assert_eq!(clock.now(150), 5_000_000 + 50 * NS_PER_BRANCH);
    }

    #[test]
    fn branch_targets_are_the_first_count_at_the_deadline() {
        let mut clock = VirtualClock::default();
        clock.skip_to(0, 1_001);
        for deadline in [1_002, 1_003, 1_004, 10_000_001, 10_000_002] {
            let target = clock.branch_target(deadline);
            assert!(clock.now(target) >= deadline);
            assert!(clock.now(target - 1) < deadline);
        }
    }

    #[test]
    fn a_passed_deadline_skips_nothing() {
        let mut clock = VirtualClock::default();
        clock.skip_to(10, 1_000);
        let before = clock.now(2_000);
        assert_eq!(clock.skip_to(2_000, 500), 0);
        assert_eq!(clock.now(2_000), before);
    }
}
