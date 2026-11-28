//! The stops: one ordered set of branch counts at which the VMM stops the
//! guest exactly. Timer deadlines come from the machine (they move whenever
//! the guest re-arms its timer); probes, stalls and snapshots are kept here.
//! Probes and stalls are drawn from their own seeded generators one at a
//! time and belong to the run: a snapshot carries them. Snapshot points
//! belong to the invocation: each run or resume brings its own, and a
//! snapshot carries none.

use std::collections::BTreeSet;

use anyhow::{Result, bail};

use crate::codec::{Dec, Enc};
use crate::rng::Rng;

/// The scheduled (non-timer) kinds of stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// Record the registers; change nothing.
    Probe,
    /// The fault: virtual time jumps while the guest does not run.
    Stall,
    /// Save everything; change nothing.
    Snapshot,
}

/// What is due at a stop, in the order the VMM carries it out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Due {
    Probe,
    /// Nanoseconds of virtual time to skip.
    Stall(u64),
    Snapshot,
}

/// Whether `mean_gap` can drive a Generator: above zero, and small enough
/// that twice it fits.
pub fn check_gap(mean_gap: u64) -> Result<()> {
    if mean_gap == 0 || mean_gap > u64::MAX / 2 {
        bail!("the mean gap must be from 1 to {} branches", u64::MAX / 2);
    }
    Ok(())
}

/// A seeded stream of branch counts: each gap uniform in [1, 2 * mean].
#[derive(Clone, Debug, PartialEq, Eq)]
struct Generator {
    rng: Rng,
    mean_gap: u64,
}

impl Generator {
    fn after(&mut self, at: u64) -> u64 {
        // Saturating: with a gap near the largest (check_gap), the next one
        // may lie past any branch count, and then never comes.
        at.saturating_add(1 + self.rng.next_u64() % (2 * self.mean_gap))
    }

    fn encode(&self, e: &mut Enc) {
        e.u64(self.rng.state());
        e.u64(self.mean_gap);
    }

    fn decode(d: &mut Dec) -> Result<Self> {
        let (rng, mean_gap) = (Rng::new(d.u64()?), d.u64()?);
        check_gap(mean_gap)?;
        Ok(Generator { rng, mean_gap })
    }
}

/// The stall fault's parameters: a seed, the mean gap between stalls in
/// branches, and the largest stall in nanoseconds (each uniform in [1, max]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StallPlan {
    pub seed: u64,
    pub mean_gap: u64,
    pub max_ns: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schedule {
    events: BTreeSet<(u64, Kind)>,
    probes: Option<Generator>,
    stalls: Option<(Generator, u64)>,
}

impl Schedule {
    /// `probe_rng` is the run's PRNG after boot; probes own it from then on.
    pub fn new(probe_rng: Rng, probe_gap: Option<u64>, stalls: Option<StallPlan>) -> Self {
        let mut s = Schedule { events: BTreeSet::new(), probes: None, stalls: None };
        if let Some(mean_gap) = probe_gap {
            let mut probes = Generator { rng: probe_rng, mean_gap };
            s.events.insert((probes.after(0), Kind::Probe));
            s.probes = Some(probes);
        }
        if let Some(plan) = stalls {
            s.replace_stalls(plan, 0);
        }
        s
    }

    /// This invocation's snapshot points; each must lie after `from`.
    pub fn add_snapshots(&mut self, points: &[u64], from: u64) -> Result<()> {
        if let Some(early) = points.iter().find(|&&at| at <= from) {
            bail!("snapshot point {early} is not after branch {from}, where this run starts");
        }
        self.events.extend(points.iter().map(|&at| (at, Kind::Snapshot)));
        Ok(())
    }

    /// From branch count `from` on, stalls follow `plan` instead.
    pub fn replace_stalls(&mut self, plan: StallPlan, from: u64) {
        self.events.retain(|(_, kind)| *kind != Kind::Stall);
        let mut generator = Generator { rng: Rng::new(plan.seed), mean_gap: plan.mean_gap };
        self.events.insert((generator.after(from), Kind::Stall));
        self.stalls = Some((generator, plan.max_ns));
    }

    /// The next stop: the earliest scheduled event or timer deadline.
    pub fn next(&self, timer: Option<u64>) -> Option<u64> {
        let scheduled = self.events.first().map(|(at, _)| *at);
        [scheduled, timer].into_iter().flatten().min()
    }

    /// Takes what is due at `at` (probes and stalls draw their successors).
    pub fn take(&mut self, at: u64) -> Vec<Due> {
        let mut due = Vec::new();
        while let Some(&(when, kind)) = self.events.first()
            && when == at
        {
            self.events.pop_first();
            due.push(match kind {
                Kind::Probe => {
                    let probes = self.probes.as_mut().expect("a probe is scheduled only with a probe generator");
                    self.events.insert((probes.after(at), Kind::Probe));
                    Due::Probe
                }
                Kind::Stall => {
                    let (stalls, max_ns) = self.stalls.as_mut().expect("a stall is scheduled only with a plan");
                    let ns = 1 + stalls.rng.next_u64() % *max_ns;
                    self.events.insert((stalls.after(at), Kind::Stall));
                    Due::Stall(ns)
                }
                Kind::Snapshot => Due::Snapshot,
            });
        }
        due
    }

    /// Probes and stalls; never the snapshot points.
    pub fn encode(&self, e: &mut Enc) {
        let carried: Vec<_> = self
            .events
            .iter()
            .filter(|(_, kind)| match kind {
                Kind::Probe | Kind::Stall => true,
                Kind::Snapshot => false,
            })
            .collect();
        e.u64(carried.len() as u64);
        for (at, kind) in carried {
            e.u64(*at);
            e.u8(*kind as u8);
        }
        e.bool(self.probes.is_some());
        if let Some(p) = &self.probes {
            p.encode(e);
        }
        e.bool(self.stalls.is_some());
        if let Some((g, max_ns)) = &self.stalls {
            g.encode(e);
            e.u64(*max_ns);
        }
    }

    pub fn decode(d: &mut Dec) -> Result<Self> {
        let mut events = BTreeSet::new();
        for _ in 0..d.u64()? {
            let at = d.u64()?;
            let kind = match d.u8()? {
                0 => Kind::Probe,
                1 => Kind::Stall,
                v => bail!("unknown stop kind {v} in the snapshot"),
            };
            events.insert((at, kind));
        }
        let probes = if d.bool()? { Some(Generator::decode(d)?) } else { None };
        let stalls = if d.bool()? { Some((Generator::decode(d)?, d.u64()?)) } else { None };
        Ok(Schedule { events, probes, stalls })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(seed: u64) -> StallPlan {
        StallPlan { seed, mean_gap: 500, max_ns: 1_000_000 }
    }

    /// Every stop up to `limit`, with a timer every 300 branches.
    fn walk(mut s: Schedule, limit: u64) -> Vec<(u64, bool, Vec<Due>)> {
        let mut at = 0;
        let mut stops = Vec::new();
        loop {
            let timer = Some((at / 300 + 1) * 300);
            let next = s.next(timer).unwrap();
            assert!(next > at);
            if next > limit {
                return stops;
            }
            at = next;
            stops.push((at, timer == Some(at), s.take(at)));
        }
    }

    #[test]
    fn a_gap_is_positive_and_fits_twice() {
        assert!(check_gap(0).is_err());
        assert!(check_gap(1).is_ok());
        assert!(check_gap(u64::MAX / 2).is_ok());
        assert!(check_gap(u64::MAX / 2 + 1).is_err());
    }

    #[test]
    fn stops_come_in_order_and_merge_at_equal_counts() {
        let mut s = Schedule::new(Rng::new(7), Some(100), Some(plan(3)));
        s.add_snapshots(&[150, 300, 4_000], 0).unwrap();
        let stops = walk(s, 5_000);
        assert!(stops.windows(2).all(|w| w[0].0 < w[1].0));
        let at_300 = stops.iter().find(|(at, _, _)| *at == 300).unwrap();
        assert!(at_300.1 && at_300.2.contains(&Due::Snapshot));
        assert_eq!(stops.iter().filter(|(_, _, d)| d.contains(&Due::Snapshot)).count(), 3);
        assert!(stops.iter().filter(|(_, _, d)| d.contains(&Due::Probe)).count() > 20);
        assert!(
            stops.iter().any(|(_, _, d)| d.iter().any(|x| matches!(x, Due::Stall(ns) if *ns >= 1 && *ns <= 1_000_000)))
        );
    }

    #[test]
    fn a_decoded_schedule_continues_identically_without_snapshot_points() {
        let mut s = Schedule::new(Rng::new(7), Some(100), Some(plan(3)));
        for _ in 0..10 {
            let at = s.next(None).unwrap();
            s.take(at);
        }
        let mut with_points = s.clone();
        with_points.add_snapshots(&[2_500, 7_000], 2_000).unwrap();
        let mut e = Enc::default();
        with_points.encode(&mut e);
        let copy = Schedule::decode(&mut Dec::new(&e.0)).unwrap();
        assert_eq!(copy, s);
        assert_eq!(walk(copy, 10_000), walk(s, 10_000));
    }

    #[test]
    fn snapshot_points_must_lie_ahead() {
        let mut s = Schedule::new(Rng::new(7), None, None);
        assert!(s.add_snapshots(&[5_000, 4_000], 4_000).is_err());
        assert!(s.add_snapshots(&[4_001], 4_000).is_ok());
    }

    #[test]
    fn replacing_the_stall_plan_changes_only_the_stalls() {
        let base = Schedule::new(Rng::new(7), Some(100), Some(plan(3)));
        let mut other = base.clone();
        other.replace_stalls(plan(4), 0);
        let (a, b) = (walk(base, 20_000), walk(other, 20_000));
        let probes = |w: &[(u64, bool, Vec<Due>)]| {
            w.iter().filter(|(_, _, d)| d.contains(&Due::Probe)).map(|(at, _, _)| *at).collect::<Vec<_>>()
        };
        assert_eq!(probes(&a), probes(&b));
        assert_ne!(a, b);
    }
}
