//! A pair of 8259A programmable interrupt controllers, cascaded on master
//! IRQ2 as in the PC/AT.
//!
//! Modelled: the ICW1-ICW4 initialization sequence in 8086 mode, edge-triggered
//! inputs, fully nested priority (IRQ0 highest), normal and automatic EOI,
//! specific and non-specific EOI, IRR/ISR reads selected by OCW3, and the
//! spurious IRQ7 an INTA cycle returns when the request went away. Anything
//! else the guest asks for (level-triggered mode, rotation, poll mode, special
//! mask and special fully nested modes) is an error naming the command, so a
//! guest never silently runs on a mode we do not implement.

use anyhow::{Result, bail};

use crate::codec::{Dec, Enc};

/// The I/O ports of the pair.
pub const MASTER_CMD: u16 = 0x20;
pub const MASTER_DATA: u16 = 0x21;
pub const SLAVE_CMD: u16 = 0xa0;
pub const SLAVE_DATA: u16 = 0xa1;

const CASCADE_IRQ: u8 = 2;

/// Where a chip is in the ICW1-ICW4 initialization sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Init {
    /// Initialized (or never initialized): data port writes are OCW1.
    Ready,
    /// ICW1 was written; the next data port write is ICW2.
    Icw2 { icw4: bool },
    /// The next data port write is ICW3.
    Icw3 { icw4: bool },
    /// The next data port write is ICW4.
    Icw4,
}

/// Which register a command port read returns (OCW3 RR/RIS).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadSelect {
    Irr,
    Isr,
}

#[derive(Clone, Debug)]
struct Chip {
    name: &'static str,
    irr: u8,
    isr: u8,
    imr: u8,
    /// Input levels last seen, for edge detection.
    levels: u8,
    vector_base: u8,
    auto_eoi: bool,
    read: ReadSelect,
    init: Init,
}

/// Lowest set bit, which is the highest priority in fully nested mode.
fn highest_priority(bits: u8) -> Option<u8> {
    (bits != 0).then(|| bits.trailing_zeros() as u8)
}

impl Chip {
    fn new(name: &'static str, vector_base: u8) -> Self {
        Chip {
            name,
            irr: 0,
            isr: 0,
            imr: 0xff,
            levels: 0,
            vector_base,
            auto_eoi: false,
            read: ReadSelect::Irr,
            init: Init::Ready,
        }
    }

    fn set_level(&mut self, irq: u8, high: bool) {
        let bit = 1 << irq;
        if high && self.levels & bit == 0 {
            self.irr |= bit;
        }
        if high {
            self.levels |= bit;
        } else {
            self.levels &= !bit;
        }
    }

    /// The request the chip presents to the CPU (or to the master), if any: the
    /// highest-priority unmasked request that outranks everything in service.
    fn pending(&self) -> Option<u8> {
        let irq = highest_priority(self.irr & !self.imr)?;
        match highest_priority(self.isr) {
            Some(in_service) if in_service <= irq => None,
            _ => Some(irq),
        }
    }

    /// An INTA cycle: the vector for the highest-priority request, or the
    /// spurious IRQ7 vector (with nothing put in service) when there is none.
    fn acknowledge(&mut self) -> (u8, u8) {
        match self.pending() {
            Some(irq) => {
                let bit = 1 << irq;
                self.irr &= !bit;
                if !self.auto_eoi {
                    self.isr |= bit;
                }
                (irq, self.vector_base + irq)
            }
            None => (7, self.vector_base + 7),
        }
    }

    fn write_command(&mut self, value: u8) -> Result<()> {
        if value & 0x10 != 0 {
            // ICW1.
            if value & 0x08 != 0 {
                bail!("{} PIC: level-triggered mode (ICW1 {value:#04x}) is not modelled", self.name);
            }
            if value & 0x02 != 0 {
                bail!("{} PIC: single mode (ICW1 {value:#04x}) is not modelled", self.name);
            }
            // The datasheet's initialization reset: edge detection restarts,
            // the mask clears, nothing is in service, and reads return IRR.
            self.levels = 0;
            self.irr = 0;
            self.isr = 0;
            self.imr = 0;
            self.auto_eoi = false;
            self.read = ReadSelect::Irr;
            self.init = Init::Icw2 { icw4: value & 0x01 != 0 };
            return Ok(());
        }
        if value & 0x08 != 0 {
            // OCW3.
            if value & 0x04 != 0 {
                bail!("{} PIC: poll command (OCW3 {value:#04x}) is not modelled", self.name);
            }
            if value & 0x60 == 0x60 {
                bail!("{} PIC: special mask mode (OCW3 {value:#04x}) is not modelled", self.name);
            }
            match value & 0x03 {
                0x02 => self.read = ReadSelect::Irr,
                0x03 => self.read = ReadSelect::Isr,
                _ => {}
            }
            return Ok(());
        }
        // OCW2.
        match value >> 5 {
            // Non-specific EOI: retire the highest-priority interrupt in service.
            0b001 => {
                if let Some(irq) = highest_priority(self.isr) {
                    self.isr &= !(1 << irq);
                }
            }
            // Specific EOI for the level in the low three bits.
            0b011 => self.isr &= !(1 << (value & 0x07)),
            // No operation.
            0b010 => {}
            _ => bail!("{} PIC: priority rotation (OCW2 {value:#04x}) is not modelled", self.name),
        }
        Ok(())
    }

    fn write_data(&mut self, value: u8) -> Result<()> {
        self.init = match self.init {
            Init::Ready => {
                self.imr = value;
                Init::Ready
            }
            Init::Icw2 { icw4 } => {
                self.vector_base = value & 0xf8;
                Init::Icw3 { icw4 }
            }
            // ICW3 wires the cascade, which is fixed in this model.
            Init::Icw3 { icw4: true } => Init::Icw4,
            Init::Icw3 { icw4: false } => Init::Ready,
            Init::Icw4 => {
                if value & 0x01 == 0 {
                    bail!("{} PIC: MCS-80/85 mode (ICW4 {value:#04x}) is not modelled", self.name);
                }
                if value & 0x10 != 0 {
                    bail!("{} PIC: special fully nested mode (ICW4 {value:#04x}) is not modelled", self.name);
                }
                self.auto_eoi = value & 0x02 != 0;
                Init::Ready
            }
        };
        Ok(())
    }

    fn read_command(&self) -> u8 {
        match self.read {
            ReadSelect::Irr => self.irr,
            ReadSelect::Isr => self.isr,
        }
    }

    fn encode(&self, e: &mut Enc) {
        for v in [self.irr, self.isr, self.imr, self.levels, self.vector_base] {
            e.u8(v);
        }
        e.bool(self.auto_eoi);
        e.bool(self.read == ReadSelect::Isr);
        let (step, icw4) = match self.init {
            Init::Ready => (0, false),
            Init::Icw2 { icw4 } => (1, icw4),
            Init::Icw3 { icw4 } => (2, icw4),
            Init::Icw4 => (3, false),
        };
        e.u8(step);
        e.bool(icw4);
    }

    fn decode(name: &'static str, d: &mut Dec) -> Result<Self> {
        let (irr, isr, imr, levels, vector_base) = (d.u8()?, d.u8()?, d.u8()?, d.u8()?, d.u8()?);
        let auto_eoi = d.bool()?;
        let read = if d.bool()? { ReadSelect::Isr } else { ReadSelect::Irr };
        let (step, icw4) = (d.u8()?, d.bool()?);
        let init = match step {
            0 => Init::Ready,
            1 => Init::Icw2 { icw4 },
            2 => Init::Icw3 { icw4 },
            3 => Init::Icw4,
            v => bail!("{name} PIC: unknown initialization step {v} in the snapshot"),
        };
        Ok(Chip { name, irr, isr, imr, levels, vector_base, auto_eoi, read, init })
    }
}

/// The master/slave pair.
#[derive(Clone, Debug)]
pub struct Pic {
    master: Chip,
    slave: Chip,
}

impl Default for Pic {
    fn default() -> Self {
        Self::new()
    }
}

impl Pic {
    /// Power-on state: everything masked, the BIOS's usual vector bases.
    pub fn new() -> Self {
        Pic { master: Chip::new("master", 0x08), slave: Chip::new("slave", 0x70) }
    }

    /// The slave's INT output drives the master's IRQ2 input.
    fn update_cascade(&mut self) {
        let slave_int = self.slave.pending().is_some();
        self.master.set_level(CASCADE_IRQ, slave_int);
    }

    /// A rising and falling edge on ISA IRQ `irq` (0-15): the way an
    /// edge-triggered device signals one interrupt.
    pub fn pulse(&mut self, irq: u8) {
        let (chip, line) = match irq {
            0..=7 => (&mut self.master, irq),
            8..=15 => (&mut self.slave, irq - 8),
            _ => unreachable!("ISA IRQ {irq} does not exist"),
        };
        chip.set_level(line, true);
        chip.set_level(line, false);
        self.update_cascade();
    }

    /// Whether the master asserts INT, i.e. an interrupt waits for the CPU.
    pub fn has_request(&self) -> bool {
        self.master.pending().is_some()
    }

    /// The CPU's INTA cycle: the vector to deliver.
    pub fn acknowledge(&mut self) -> u8 {
        let (irq, vector) = self.master.acknowledge();
        let vector = if irq == CASCADE_IRQ { self.slave.acknowledge().1 } else { vector };
        self.update_cascade();
        vector
    }

    pub fn write(&mut self, port: u16, value: u8) -> Result<()> {
        match port {
            MASTER_CMD => self.master.write_command(value)?,
            MASTER_DATA => self.master.write_data(value)?,
            SLAVE_CMD => self.slave.write_command(value)?,
            SLAVE_DATA => self.slave.write_data(value)?,
            _ => unreachable!("port {port:#x} is not a PIC port"),
        }
        self.update_cascade();
        Ok(())
    }

    pub fn read(&self, port: u16) -> u8 {
        match port {
            MASTER_CMD => self.master.read_command(),
            MASTER_DATA => self.master.imr,
            SLAVE_CMD => self.slave.read_command(),
            SLAVE_DATA => self.slave.imr,
            _ => unreachable!("port {port:#x} is not a PIC port"),
        }
    }

    pub fn encode(&self, e: &mut Enc) {
        self.master.encode(e);
        self.slave.encode(e);
    }

    pub fn decode(d: &mut Dec) -> Result<Self> {
        Ok(Pic { master: Chip::decode("master", d)?, slave: Chip::decode("slave", d)? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Linux's init_8259A(0): vectors 0x30 and 0x38, slave on IRQ2, normal EOI.
    fn linux_init(pic: &mut Pic) {
        for (port, value) in [
            (MASTER_DATA, 0xff),
            (MASTER_CMD, 0x11),
            (MASTER_DATA, 0x30),
            (MASTER_DATA, 0x04),
            (MASTER_DATA, 0x01),
            (SLAVE_CMD, 0x11),
            (SLAVE_DATA, 0x38),
            (SLAVE_DATA, 0x02),
            (SLAVE_DATA, 0x01),
            (MASTER_DATA, 0xfb),
            (SLAVE_DATA, 0xff),
        ] {
            pic.write(port, value).unwrap();
        }
    }

    #[test]
    fn imr_reads_back_before_initialization() {
        // Linux's probe_8259A writes the mask and expects to read it back.
        let mut pic = Pic::new();
        pic.write(SLAVE_DATA, 0xff).unwrap();
        pic.write(MASTER_DATA, 0xfb).unwrap();
        assert_eq!(pic.read(MASTER_DATA), 0xfb);
        assert_eq!(pic.read(SLAVE_DATA), 0xff);
    }

    #[test]
    fn masked_request_waits_for_unmask() {
        let mut pic = Pic::new();
        linux_init(&mut pic);
        pic.pulse(0);
        assert!(!pic.has_request());
        pic.write(MASTER_DATA, 0xfa).unwrap();
        assert!(pic.has_request());
        assert_eq!(pic.acknowledge(), 0x30);
        assert!(!pic.has_request());
    }

    #[test]
    fn in_service_blocks_equal_and_lower_priority_until_eoi() {
        let mut pic = Pic::new();
        linux_init(&mut pic);
        pic.write(MASTER_DATA, 0xea).unwrap(); // unmask IRQ0, IRQ2, IRQ4
        pic.pulse(4);
        assert_eq!(pic.acknowledge(), 0x34);
        // IRQ4 again, and lower-priority IRQ4 itself, must wait for the EOI...
        pic.pulse(4);
        assert!(!pic.has_request());
        // ...but higher-priority IRQ0 nests.
        pic.pulse(0);
        assert!(pic.has_request());
        assert_eq!(pic.acknowledge(), 0x30);
        pic.write(MASTER_CMD, 0x60).unwrap(); // specific EOI, IRQ0
        assert!(!pic.has_request());
        pic.write(MASTER_CMD, 0x20).unwrap(); // non-specific EOI retires IRQ4
        assert!(pic.has_request());
        assert_eq!(pic.acknowledge(), 0x34);
    }

    #[test]
    fn edges_while_pending_coalesce() {
        let mut pic = Pic::new();
        linux_init(&mut pic);
        pic.write(MASTER_DATA, 0xfa).unwrap();
        pic.pulse(0);
        pic.pulse(0);
        assert_eq!(pic.acknowledge(), 0x30);
        pic.write(MASTER_CMD, 0x60).unwrap();
        assert!(!pic.has_request());
    }

    #[test]
    fn slave_interrupts_cascade_through_irq2() {
        let mut pic = Pic::new();
        linux_init(&mut pic);
        pic.write(SLAVE_DATA, 0xef).unwrap(); // unmask IRQ12
        pic.pulse(12);
        assert!(pic.has_request());
        assert_eq!(pic.acknowledge(), 0x3c);
        // Both chips hold it in service until Linux's two specific EOIs.
        pic.write(SLAVE_CMD, 0x0b).unwrap();
        assert_eq!(pic.read(SLAVE_CMD), 0x10);
        pic.write(MASTER_CMD, 0x0b).unwrap();
        assert_eq!(pic.read(MASTER_CMD), 0x04);
        pic.pulse(12);
        assert!(!pic.has_request());
        pic.write(SLAVE_CMD, 0x64).unwrap();
        pic.write(MASTER_CMD, 0x62).unwrap();
        assert!(pic.has_request());
        assert_eq!(pic.acknowledge(), 0x3c);
    }

    #[test]
    fn request_masked_after_cascade_edge_is_spurious_irq15() {
        let mut pic = Pic::new();
        linux_init(&mut pic);
        pic.write(SLAVE_DATA, 0xef).unwrap();
        pic.pulse(12);
        pic.write(SLAVE_DATA, 0xff).unwrap();
        // The master latched the cascade edge, but the slave has nothing left.
        assert!(pic.has_request());
        assert_eq!(pic.acknowledge(), 0x3f);
        pic.write(MASTER_CMD, 0x0b).unwrap();
        assert_eq!(pic.read(MASTER_CMD), 0x04);
        pic.write(SLAVE_CMD, 0x0b).unwrap();
        assert_eq!(pic.read(SLAVE_CMD), 0x00);
    }

    #[test]
    fn auto_eoi_puts_nothing_in_service() {
        let mut pic = Pic::new();
        for (port, value) in [(MASTER_CMD, 0x11), (MASTER_DATA, 0x30), (MASTER_DATA, 0x04), (MASTER_DATA, 0x03)] {
            pic.write(port, value).unwrap();
        }
        pic.write(MASTER_DATA, 0xfe).unwrap();
        pic.pulse(0);
        assert_eq!(pic.acknowledge(), 0x30);
        pic.pulse(0);
        assert!(pic.has_request());
    }

    #[test]
    fn icw1_resets_the_chip() {
        let mut pic = Pic::new();
        linux_init(&mut pic);
        pic.write(MASTER_DATA, 0xfa).unwrap();
        pic.pulse(0);
        pic.acknowledge();
        pic.write(MASTER_CMD, 0x11).unwrap();
        assert_eq!(pic.read(MASTER_DATA), 0x00);
        assert_eq!(pic.read(MASTER_CMD), 0x00);
        pic.write(MASTER_CMD, 0x0b).unwrap();
        assert_eq!(pic.read(MASTER_CMD), 0x00);
    }

    #[test]
    fn a_decoded_pair_behaves_like_the_original() {
        let mut pic = Pic::new();
        linux_init(&mut pic);
        pic.write(MASTER_DATA, 0xea).unwrap();
        pic.pulse(4);
        pic.acknowledge();
        pic.pulse(0);
        pic.write(SLAVE_CMD, 0x0b).unwrap();
        let mut e = Enc::default();
        pic.encode(&mut e);
        let mut copy = Pic::decode(&mut Dec::new(&e.0)).unwrap();
        for p in [&mut pic, &mut copy] {
            assert_eq!(p.acknowledge(), 0x30);
            p.write(MASTER_CMD, 0x20).unwrap();
            p.write(MASTER_CMD, 0x20).unwrap();
            p.pulse(12);
        }
        assert_eq!(format!("{pic:?}"), format!("{copy:?}"));
    }

    #[test]
    fn unmodelled_modes_are_errors() {
        let mut pic = Pic::new();
        assert!(pic.write(MASTER_CMD, 0x19).is_err()); // level triggered
        assert!(pic.write(MASTER_CMD, 0x13).is_err()); // single
        assert!(pic.write(MASTER_CMD, 0x0c).is_err()); // poll
        assert!(pic.write(MASTER_CMD, 0x68).is_err()); // special mask
        assert!(pic.write(MASTER_CMD, 0xa0).is_err()); // rotate on EOI
        pic.write(MASTER_CMD, 0x11).unwrap();
        pic.write(MASTER_DATA, 0x30).unwrap();
        pic.write(MASTER_DATA, 0x04).unwrap();
        assert!(pic.write(MASTER_DATA, 0x11).is_err()); // special fully nested
    }
}
