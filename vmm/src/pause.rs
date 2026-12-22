//! The pause fault's device (the guest side is kernel patch 0011): it holds
//! one thread where it is for a while, and every other thread runs on.
//!
//! Where: an exact stop comes right after a conditional branch, always, and
//! two steps of a program that race may have no branch between them (the load
//! and the store of `total++`). So from its stop a pause goes on for a seeded
//! number of the program's instructions, and lands there; at once if the stop
//! or a step finds the kernel running, since a thread is held only on its way
//! back to user space.
//!
//! How: the VMM asks for the pause and raises IRQ6. The guest's handler reads
//! how long the pause is and puts the thread it interrupted to sleep on its
//! way back to user space; which thread that is, the VMM finds in the guest's
//! memory (introspect.rs). Nothing is held when the interrupt finds the idle
//! task, one of the kernel's own threads, or a thread that is exiting.
//!
//! A stall stops the whole guest, so nobody can do anything in the meantime;
//! a pause is what a race needs: one thread stops between two of its steps,
//! and another gets in between.

use anyhow::{Result, bail};

use crate::codec::{Dec, Enc};

pub const IRQ: u8 = 6;
/// 32-bit read: the pause's length in nanoseconds; 0 when the guest has
/// already taken the last one.
pub const LENGTH: u16 = 0xe08;
/// 8-bit write: the running thread was held, and goes on.
pub const OVER: u16 = 0xe0c;

/// A pause on its way to where it lands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Coming {
    /// The branch count of its stop.
    pub branch: u64,
    /// The instructions stepped from there, and those left to step.
    pub steps: u64,
    left: u64,
    pub ns: u32,
}

/// The last pause. A new one takes the place of one that has not landed, or
/// whose interrupt the guest has not handled: both would hold the same thread
/// at much the same place.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pause {
    /// The guest has taken it, or there was none.
    #[default]
    Taken,
    Coming(Coming),
    /// It has landed: the guest is asked for this many nanoseconds.
    Asked(u32),
}

impl Pause {
    /// One whose stop is here, at `branch`, and that lands `steps` of the
    /// program's instructions further on. `in_user`: a program is running.
    pub fn new(branch: u64, steps: u64, ns: u32, in_user: bool) -> Self {
        Pause::Coming(Coming { branch, steps: 0, left: if in_user { steps } else { 0 }, ns })
    }

    /// Whether it is still to land.
    pub fn coming(&self) -> bool {
        matches!(self, Pause::Coming(_))
    }

    /// The guest was stepped, to where `in_user` says a program is running;
    /// whether the pause lands here.
    pub fn step(&mut self, in_user: bool) -> bool {
        let Pause::Coming(coming) = self else { return false };
        coming.steps += 1;
        coming.left = if in_user { coming.left - 1 } else { 0 };
        coming.left == 0
    }

    /// Asks the guest for the pause, if it lands here.
    pub fn land(&mut self) -> Option<Coming> {
        match *self {
            Pause::Coming(coming) if coming.left == 0 => {
                *self = Pause::Asked(coming.ns);
                Some(coming)
            }
            _ => None,
        }
    }

    /// The guest reads LENGTH.
    pub fn take(&mut self) -> u32 {
        match *self {
            Pause::Asked(ns) => {
                *self = Pause::Taken;
                ns
            }
            Pause::Taken | Pause::Coming(_) => 0,
        }
    }

    pub fn encode(&self, e: &mut Enc) {
        match self {
            Pause::Taken => e.u8(0),
            Pause::Coming(Coming { branch, steps, left, ns }) => {
                e.u8(1);
                for v in [*branch, *steps, *left] {
                    e.u64(v);
                }
                e.u32(*ns);
            }
            Pause::Asked(ns) => {
                e.u8(2);
                e.u32(*ns);
            }
        }
    }

    pub fn decode(d: &mut Dec) -> Result<Self> {
        Ok(match d.u8()? {
            0 => Pause::Taken,
            1 => Pause::Coming(Coming { branch: d.u64()?, steps: d.u64()?, left: d.u64()?, ns: d.u32()? }),
            2 => Pause::Asked(d.u32()?),
            code => bail!("unknown pause state {code} in the snapshot"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_lands_after_its_steps_and_the_guest_takes_it_once() {
        let mut p = Pause::new(9, 2, 500, true);
        assert_eq!((p.coming(), p.land(), p.take()), (true, None, 0));
        assert!(!p.step(true));
        assert!(p.step(true));
        assert_eq!(p.land().map(|c| (c.branch, c.steps, c.ns)), Some((9, 2, 500)));
        assert_eq!((p.coming(), p.land()), (false, None));
        assert_eq!((p.take(), p.take()), (500, 0));
        assert!(!p.step(true));
    }

    #[test]
    fn it_lands_at_once_where_the_kernel_runs() {
        assert_eq!(Pause::new(9, 20, 500, false).land().map(|c| c.steps), Some(0));
        assert_eq!(Pause::new(9, 0, 500, true).land().map(|c| c.steps), Some(0));
        let mut p = Pause::new(9, 20, 500, true);
        assert!(!p.step(true));
        assert!(p.step(false));
        assert_eq!(p.land().map(|c| c.steps), Some(2));
    }

    #[test]
    fn the_state_round_trips() {
        let mut stepped = Pause::new(9, 20, 500, true);
        stepped.step(true);
        for p in [Pause::Taken, stepped, Pause::Asked(600)] {
            let mut e = Enc::default();
            p.encode(&mut e);
            assert_eq!(Pause::decode(&mut Dec::new(&e.0)).unwrap(), p);
        }
    }
}
