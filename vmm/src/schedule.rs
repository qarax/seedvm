//! The stops: one ordered set of branch counts at which the VMM stops the
//! guest exactly. Timer deadlines come from the machine (they move whenever
//! the guest re-arms its timer); probes, faults and snapshots are kept here.
//! Probes and each kind of fault are drawn from their own seeded generators
//! one at a time and belong to the run: a snapshot carries them. Snapshot
//! points belong to the invocation: each run or resume brings its own, and a
//! snapshot carries none.

use std::collections::BTreeSet;

use anyhow::{Context, Result, bail};

use crate::codec::{Dec, Enc};
use crate::rng::Rng;

/// What the VMM can do to a guest that a real machine could, too.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Fault {
    /// The whole guest stops: virtual time jumps while it does not run.
    Stall,
    /// One thread stops where it is, and the others run on (pause.rs).
    Pause,
    /// The network between the nodes splits in two (net.rs).
    Partition,
}

impl Fault {
    pub const ALL: [Fault; 3] = [Fault::Stall, Fault::Pause, Fault::Partition];

    pub fn name(self) -> &'static str {
        match self {
            Fault::Stall => "stall",
            Fault::Pause => "pause",
            Fault::Partition => "partition",
        }
    }

    /// The longest one may last, in nanoseconds: a pause's length reaches the
    /// guest in 32 bits.
    pub fn longest(self) -> u64 {
        match self {
            Fault::Stall | Fault::Partition => u64::MAX,
            Fault::Pause => u32::MAX.into(),
        }
    }

    /// The generator of this fault's plan with `seed`: another for each fault,
    /// or two faults with one seed would always come together.
    fn rng(self, seed: u64) -> Rng {
        match self {
            Fault::Stall => Rng::new(seed),
            Fault::Pause => Rng::new(seed ^ u64::from_le_bytes(*b"seedpaus")),
            Fault::Partition => Rng::new(seed ^ u64::from_le_bytes(*b"seedpart")),
        }
    }
}

/// The scheduled (non-timer) kinds of stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    /// Record the registers; change nothing.
    Probe,
    Fault(Fault),
    /// Save everything; change nothing.
    Snapshot,
}

/// What is due at a stop, in the order the VMM carries it out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Due {
    Probe,
    /// How long it lasts, in nanoseconds of virtual time.
    Stall(u64),
    /// And how many instructions after the stop it lands (pause.rs).
    Pause {
        ns: u64,
        steps: u64,
    },
    /// And what chooses its two sides (net.rs).
    Partition {
        ns: u64,
        pick: u64,
    },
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

/// How far from its stop a pause lands, drawn from `random`: up to 63
/// instructions, and mostly few, since most stretches without a conditional
/// branch are short.
fn steps(random: u64) -> u64 {
    (random >> 8) % (1 << (random % 7))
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

/// When one kind of fault comes: a seed, the mean gap between two of them in
/// branches, and the longest in nanoseconds (each uniform in [1, max]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultPlan {
    pub seed: u64,
    pub mean_gap: u64,
    pub max_ns: u64,
}

/// The faults of one kind still to come. The next one is in the schedule's
/// events.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Faults {
    fault: Fault,
    generator: Generator,
    max_ns: u64,
    /// None comes after this branch count.
    until: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schedule {
    events: BTreeSet<(u64, Kind)>,
    probes: Option<Generator>,
    /// At most one of each kind.
    faults: Vec<Faults>,
}

impl Schedule {
    /// `probe_rng` is the run's PRNG after boot; probes own it from then on.
    pub fn new(probe_rng: Rng, probe_gap: Option<u64>) -> Self {
        let mut s = Schedule { events: BTreeSet::new(), probes: None, faults: Vec::new() };
        if let Some(mean_gap) = probe_gap {
            let mut probes = Generator { rng: probe_rng, mean_gap };
            s.events.insert((probes.after(0), Kind::Probe));
            s.probes = Some(probes);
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

    /// From branch count `from` on, faults of this kind follow `plan` instead.
    pub fn replace_faults(&mut self, fault: Fault, plan: FaultPlan, from: u64) {
        self.events.retain(|(_, kind)| *kind != Kind::Fault(fault));
        self.faults.retain(|f| f.fault != fault);
        let mut generator = Generator { rng: fault.rng(plan.seed), mean_gap: plan.mean_gap };
        self.events.insert((generator.after(from), Kind::Fault(fault)));
        self.faults.push(Faults { fault, generator, max_ns: plan.max_ns, until: u64::MAX });
    }

    /// Whether the run has a plan for this kind of fault.
    pub fn plans(&self, fault: Fault) -> bool {
        self.faults.iter().any(|f| f.fault == fault)
    }

    /// No fault comes after branch count `until`. Up to there the run is the
    /// one it would have been: a stop that does nothing is invisible.
    pub fn end_faults(&mut self, until: u64) {
        self.events.retain(|(at, kind)| *at <= until || !matches!(kind, Kind::Fault(_)));
        for faults in &mut self.faults {
            faults.until = faults.until.min(until);
        }
    }

    /// The next stop: the earliest scheduled event or timer deadline.
    pub fn next(&self, timer: Option<u64>) -> Option<u64> {
        let scheduled = self.events.first().map(|(at, _)| *at);
        [scheduled, timer].into_iter().flatten().min()
    }

    /// Takes what is due at `at` (probes and faults draw their successors).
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
                Kind::Fault(fault) => {
                    let faults =
                        self.faults.iter_mut().find(|f| f.fault == fault).expect("a fault is scheduled only by a plan");
                    let ns = 1 + faults.generator.rng.next_u64() % faults.max_ns;
                    let due = match fault {
                        Fault::Stall => Due::Stall(ns),
                        Fault::Pause => Due::Pause { ns, steps: steps(faults.generator.rng.next_u64()) },
                        Fault::Partition => Due::Partition { ns, pick: faults.generator.rng.next_u64() },
                    };
                    let next = faults.generator.after(at);
                    if next <= faults.until {
                        self.events.insert((next, kind));
                    }
                    due
                }
                Kind::Snapshot => Due::Snapshot,
            });
        }
        due
    }

    /// Probes and faults; never the snapshot points.
    pub fn encode(&self, e: &mut Enc) {
        let carried: Vec<(u64, u8)> = self
            .events
            .iter()
            .filter_map(|&(at, kind)| match kind {
                Kind::Probe => Some((at, PROBE)),
                Kind::Fault(fault) => Some((at, fault as u8)),
                Kind::Snapshot => None,
            })
            .collect();
        e.u64(carried.len() as u64);
        for (at, code) in carried {
            e.u64(at);
            e.u8(code);
        }
        e.bool(self.probes.is_some());
        if let Some(p) = &self.probes {
            p.encode(e);
        }
        e.u64(self.faults.len() as u64);
        for f in &self.faults {
            e.u8(f.fault as u8);
            f.generator.encode(e);
            e.u64(f.max_ns);
            e.u64(f.until);
        }
    }

    pub fn decode(d: &mut Dec) -> Result<Self> {
        let mut events = BTreeSet::new();
        for _ in 0..d.u64()? {
            let at = d.u64()?;
            let kind = match d.u8()? {
                PROBE => Kind::Probe,
                code => Kind::Fault(decode_fault(code)?),
            };
            events.insert((at, kind));
        }
        let probes = if d.bool()? { Some(Generator::decode(d)?) } else { None };
        let faults = (0..d.u64()?)
            .map(|_| {
                let (fault, generator) = (decode_fault(d.u8()?)?, Generator::decode(d)?);
                Ok(Faults { fault, generator, max_ns: d.u64()?, until: d.u64()? })
            })
            .collect::<Result<_>>()?;
        Ok(Schedule { events, probes, faults })
    }
}

/// A probe's code in a snapshot; a fault's is its place in the enum.
const PROBE: u8 = 0xff;

fn decode_fault(code: u8) -> Result<Fault> {
    Fault::ALL
        .into_iter()
        .find(|f| *f as u8 == code)
        .with_context(|| format!("unknown stop kind {code} in the snapshot"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(seed: u64) -> FaultPlan {
        FaultPlan { seed, mean_gap: 500, max_ns: 1_000_000 }
    }

    /// Probes and every fault, the faults with one seed.
    fn busy() -> Schedule {
        let mut s = Schedule::new(Rng::new(7), Some(100));
        for fault in Fault::ALL {
            s.replace_faults(fault, plan(3), 0);
        }
        s
    }

    /// The faults among `stops`.
    fn faults(stops: &[(u64, bool, Vec<Due>)]) -> Vec<(u64, Fault, u64)> {
        let due = stops.iter().flat_map(|(at, _, due)| due.iter().map(move |d| (*at, *d)));
        due.filter_map(|(at, d)| match d {
            Due::Stall(ns) => Some((at, Fault::Stall, ns)),
            Due::Pause { ns, .. } => Some((at, Fault::Pause, ns)),
            Due::Partition { ns, .. } => Some((at, Fault::Partition, ns)),
            Due::Probe | Due::Snapshot => None,
        })
        .collect()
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
    fn a_pause_can_land_on_any_of_its_steps() {
        let mut rng = Rng::new(1);
        let mut landed = [0; 64];
        for _ in 0..10_000 {
            landed[steps(rng.next_u64()) as usize] += 1;
        }
        assert!(landed.iter().all(|n| *n > 0));
        assert!(landed[..8].iter().sum::<i32>() > 5_000);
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
        let mut s = busy();
        s.add_snapshots(&[150, 300, 4_000], 0).unwrap();
        let stops = walk(s, 5_000);
        assert!(stops.windows(2).all(|w| w[0].0 < w[1].0));
        let at_300 = stops.iter().find(|(at, _, _)| *at == 300).unwrap();
        assert!(at_300.1 && at_300.2.contains(&Due::Snapshot));
        assert_eq!(stops.iter().filter(|(_, _, d)| d.contains(&Due::Snapshot)).count(), 3);
        assert!(stops.iter().filter(|(_, _, d)| d.contains(&Due::Probe)).count() > 20);
        let faults = faults(&stops);
        assert!(faults.iter().all(|(_, _, ns)| (1..=1_000_000).contains(ns)));
        let of = |fault| faults.iter().filter(|f| f.1 == fault).map(|f| f.0).collect::<Vec<_>>();
        let [stalls, pauses, partitions] = Fault::ALL.map(of);
        assert!(!stalls.is_empty() && !pauses.is_empty() && !partitions.is_empty());
        let shared = |a: &[u64], b: &[u64]| a.iter().any(|at| b.contains(at));
        assert!(
            !shared(&stalls, &pauses) && !shared(&stalls, &partitions) && !shared(&pauses, &partitions),
            "one seed gives each fault its own points"
        );
    }

    #[test]
    fn a_decoded_schedule_continues_identically_without_snapshot_points() {
        let mut s = busy();
        s.end_faults(6_000);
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
        let mut s = Schedule::new(Rng::new(7), None);
        assert!(s.add_snapshots(&[5_000, 4_000], 4_000).is_err());
        assert!(s.add_snapshots(&[4_001], 4_000).is_ok());
    }

    #[test]
    fn replacing_one_faults_plan_changes_nothing_else() {
        assert!(!Schedule::new(Rng::new(7), Some(100)).plans(Fault::Stall));
        let mut other = busy();
        assert!(other.plans(Fault::Stall));
        other.replace_faults(Fault::Stall, plan(4), 0);
        let (a, b) = (walk(busy(), 20_000), walk(other, 20_000));
        let probes = |w: &[(u64, bool, Vec<Due>)]| {
            w.iter().filter(|(_, _, d)| d.contains(&Due::Probe)).map(|(at, _, _)| *at).collect::<Vec<_>>()
        };
        let of =
            |w: &[(u64, bool, Vec<Due>)], fault| faults(w).into_iter().filter(|f| f.1 == fault).collect::<Vec<_>>();
        assert_eq!(probes(&a), probes(&b));
        assert_eq!(of(&a, Fault::Pause), of(&b, Fault::Pause));
        assert_ne!(of(&a, Fault::Stall), of(&b, Fault::Stall));
    }

    #[test]
    fn ending_the_faults_keeps_the_ones_before() {
        let all = faults(&walk(busy(), 20_000));
        for n in [0, 1, all.len() / 2, all.len()] {
            let last = if n == 0 { 0 } else { all[n - 1].0 };
            let mut s = busy();
            s.end_faults(last);
            assert_eq!(faults(&walk(s, 20_000)), all[..n]);
        }
    }
}
