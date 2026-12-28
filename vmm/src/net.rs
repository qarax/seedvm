//! The network between nodes (the guest side is kernel patch 0012 and the
//! init's nodes.rs), and the partition fault.
//!
//! A run with nodes gives each a network stack of its own (its addresses, its
//! ports, its loopback) and joins them in one network inside the guest. No
//! frame leaves the guest, so the network is as deterministic as the rest of
//! it. A frame that goes from one node to another first asks the VMM whether
//! it passes: the guest reads the port of that pair of nodes. (But for ARP,
//! which always passes: the nodes go on knowing where the others are.)
//!
//! A partition splits the nodes into two sides for a while and loses every
//! frame that asks to go from one side to the other, as a switch or a cable
//! that fails does. All of it is here: the guest keeps nothing for it, a
//! frame learns of it as it asks, and the network is whole again once virtual
//! time has passed the partition's end, with no stop for that. So a partition
//! that no frame runs into leaves the run as it is without it. What started
//! the nodes is not one of them, and reaches them all throughout.

use anyhow::{Result, bail};

use crate::codec::{Dec, Enc};

/// 8-bit reads of LINKS + (from << 4 | to): 1 if a frame from node `from` to
/// node `to` is lost, 0 if it passes.
pub const LINKS: u16 = 0xf00;
/// Nodes are numbered from 1, and a port has four bits for each.
pub const MAX_NODES: u8 = 15;

/// The nodes a links port is of, from and to; none for any other port.
pub fn link(port: u16) -> Option<(u8, u8)> {
    (port & !0xff == LINKS).then_some(((port >> 4 & 0xf) as u8, (port & 0xf) as u8))
}

/// The last partition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Partition {
    /// Bit n: node n is on the side that node 1 is not on.
    side: u16,
    /// Virtual time from which the network is whole again.
    until: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Net {
    nodes: u8,
    partition: Option<Partition>,
}

impl Net {
    pub fn new(nodes: u8) -> Self {
        Net { nodes, partition: None }
    }

    pub fn nodes(&self) -> u8 {
        self.nodes
    }

    /// The nodes with the bits of `side`, and the others.
    fn sides(&self, side: u16) -> [Vec<u8>; 2] {
        let of = |cut: bool| (1..=self.nodes).filter(|n| (side >> n & 1 != 0) == cut).collect();
        [of(false), of(true)]
    }

    /// Partitions the network until virtual time `until`, in place of the
    /// last partition; `pick` chooses among all the ways to split the nodes
    /// in two. Returns the two sides, node 1's first. There must be two
    /// nodes or more: a run with fewer is given no plan for partitions.
    pub fn split(&mut self, pick: u64, until: u64) -> [Vec<u8>; 2] {
        // Any nodes but node 1, and not none of them: each split once.
        let others = 1 + pick % ((1u64 << (self.nodes - 1)) - 1);
        let side = (others << 2) as u16;
        self.partition = Some(Partition { side, until });
        self.sides(side)
    }

    /// Whether a frame from node `from` to node `to` is lost at virtual time
    /// `now`. (The guest may ask about nodes the run does not have, if a
    /// program groups devices of its own: those frames pass.)
    pub fn loses(&self, from: u8, to: u8, now: u64) -> bool {
        let node = |n: u8| (1..=self.nodes).contains(&n);
        self.partition
            .is_some_and(|p| now < p.until && node(from) && node(to) && (p.side >> from ^ p.side >> to) & 1 != 0)
    }

    /// The partition; the nodes belong to the command (run.rs).
    pub fn encode(&self, e: &mut Enc) {
        e.bool(self.partition.is_some());
        if let Some(p) = &self.partition {
            e.u32(p.side.into());
            e.u64(p.until);
        }
    }

    pub fn decode(d: &mut Dec, nodes: u8) -> Result<Self> {
        if nodes > MAX_NODES {
            bail!("{nodes} nodes in the snapshot: there are at most {MAX_NODES}");
        }
        let partition = if d.bool()? {
            let (side, until) = (d.u32()?, d.u64()?);
            // The nodes 2 to `nodes`, some of them.
            let others = ((1u32 << (nodes + 1)) - 1) & !0b11;
            if side == 0 || side & !others != 0 {
                bail!("the snapshot's partition has nodes {side:#b} on one side, of {nodes} nodes");
            }
            Some(Partition { side: side as u16, until })
        } else {
            None
        };
        Ok(Net { nodes, partition })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rng::Rng;

    #[test]
    fn a_port_names_two_nodes() {
        assert_eq!(link(0xf00 | 3 << 4 | 14), Some((3, 14)));
        assert_eq!(link(0xfff), Some((15, 15)));
        assert_eq!(link(0xe0c), None);
        assert_eq!(link(0x1000), None);
    }

    #[test]
    fn a_partition_has_two_sides_and_every_split_comes() {
        for nodes in 2..=MAX_NODES {
            let mut net = Net::new(nodes);
            let mut rng = Rng::new(nodes.into());
            let mut seen = std::collections::BTreeSet::new();
            for _ in 0..200 {
                let [with_one, without] = net.split(rng.next_u64(), 10);
                assert!(with_one.contains(&1) && !without.is_empty());
                let mut all = [with_one.clone(), without.clone()].concat();
                all.sort_unstable();
                assert_eq!(all, (1..=nodes).collect::<Vec<_>>());
                seen.insert(without);
            }
            if nodes <= 5 {
                assert_eq!(seen.len(), (1 << (nodes - 1)) - 1, "{nodes} nodes");
            }
        }
    }

    #[test]
    fn frames_are_lost_between_the_sides_until_it_ends() {
        let mut net = Net::new(4);
        assert!(!net.loses(1, 2, 0));
        let [a, b] = net.split(5, 1_000);
        for from in 1..=4u8 {
            for to in 1..=4u8 {
                let across = a.contains(&from) != a.contains(&to);
                assert_eq!(net.loses(from, to, 999), across, "{from} to {to}, sides {a:?} {b:?}");
                assert!(!net.loses(from, to, 1_000));
            }
        }
        // Not the run's nodes: whatever they are, they are on no side.
        assert!(!net.loses(b[0], 5, 0) && !net.loses(0, b[0], 0) && !net.loses(9, a[0], 0));
        // The next one takes its place.
        net.split(6, 3_000);
        assert!((1..=4).any(|to| net.loses(1, to, 2_000)));
    }

    #[test]
    fn the_state_round_trips_and_a_bad_one_is_refused() {
        let mut net = Net::new(5);
        for split in [false, true] {
            if split {
                net.split(11, 77);
            }
            let mut e = Enc::default();
            net.encode(&mut e);
            assert_eq!(Net::decode(&mut Dec::new(&e.0), 5).unwrap(), net);
        }
        let decode = |side: u32, nodes: u8| {
            let mut e = Enc::default();
            e.bool(true);
            e.u32(side);
            e.u64(1);
            Net::decode(&mut Dec::new(&e.0), nodes)
        };
        assert!(decode(0b100, 2).is_ok());
        assert!(decode(0, 2).is_err(), "nobody on the other side");
        assert!(decode(0b110, 2).is_err(), "node 1 on the other side");
        assert!(decode(0b1100, 2).is_err(), "a node the run does not have");
        assert!(decode(0b100, 1).is_err());
        assert!(decode(0b100, 16).is_err());
    }
}
