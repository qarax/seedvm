//! The guest-visible devices, the port I/O map and the MMIO map.
//!
//! Every device is a state machine driven by guest port accesses and by
//! virtual time; nothing here reads the host clock or any other host state.

use std::cell::Cell;
use std::convert::Infallible;
use std::io::{Stdout, Write, stdout};

use anyhow::{Result, bail};
use vm_memory::GuestMemoryMmap;
use vm_superio::serial::{NoEvents, SerialState};
use vm_superio::{Serial, Trigger};

use crate::block::{self, Disk, VirtioBlk};
use crate::cmos::{self, Cmos};
use crate::codec::{Dec, Enc};
use crate::pic::{self, Pic};
use crate::timer::{self, EventTimer};
use crate::walltime::ExitClass;

const SERIAL_BASE: u16 = 0x3f8;
const SERIAL_IRQ: u8 = 4;
const TIMER_IRQ: u8 = 0;
/// The seedvm paravirtual device (the guest side is kernel patch 0003); its
/// timer ports are in timer.rs.
const SEEDVM_CLOCK: u16 = 0xde0;
const SEEDVM_POWER_OFF: u16 = 0xde4;

/// The serial port's interrupt output, latched until the machine forwards it
/// to the PIC as an edge on IRQ4.
#[derive(Default)]
struct IrqEdge(Cell<bool>);

impl Trigger for IrqEdge {
    type E = Infallible;

    fn trigger(&self) -> Result<(), Infallible> {
        self.0.set(true);
        Ok(())
    }
}

/// The serial console: stdout, counting what the guest has written.
pub struct Console {
    out: Stdout,
    written: u64,
}

impl Write for Console {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.out.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

/// What the guest's port write asks of the VMM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    None,
    PowerOff,
}

pub struct Machine {
    pub pic: Pic,
    timer: EventTimer,
    cmos: Cmos,
    serial: Serial<IrqEdge, NoEvents, Console>,
    /// The disk, when the run has one.
    pub block: Option<VirtioBlk>,
}

fn byte(port: u16, data: &[u8]) -> Result<u8> {
    match data {
        [value] => Ok(*value),
        _ => bail!("{}-byte access to byte port {port:#x}", data.len()),
    }
}

/// Which device a port belongs to, for the host-time accounting; only ports
/// `io_in` and `io_out` have handled get here.
pub fn port_class(port: u16) -> ExitClass {
    match port {
        pic::MASTER_CMD | pic::MASTER_DATA | pic::SLAVE_CMD | pic::SLAVE_DATA => ExitClass::Pic,
        cmos::INDEX | cmos::DATA => ExitClass::Cmos,
        SERIAL_BASE..=0x3ff => ExitClass::Serial,
        SEEDVM_CLOCK => ExitClass::Clock,
        timer::ARM | timer::STOP => ExitClass::Timer,
        SEEDVM_POWER_OFF => ExitClass::PowerOff,
        _ => unreachable!("port {port:#x} has no device"),
    }
}

impl Machine {
    /// `timer_slack`: how late the event timer may fire (timer.rs).
    pub fn new(block: Option<VirtioBlk>, timer_slack: u64) -> Self {
        Machine {
            pic: Pic::new(),
            timer: EventTimer::new(timer_slack),
            cmos: Cmos::default(),
            serial: Serial::new(IrqEdge::default(), Console { out: stdout(), written: 0 }),
            block,
        }
    }

    /// Bytes the guest has written to its console so far.
    pub fn console_bytes(&self) -> u64 {
        self.serial.writer().written
    }

    /// Every device's state but the disk overlay, which travels apart. (The
    /// serial port's interrupt latch is always clear between accesses, so it
    /// is not part of it.)
    pub fn encode(&self, e: &mut Enc) {
        self.pic.encode(e);
        self.timer.encode(e);
        self.cmos.encode(e);
        let s = self.serial.state();
        for v in [
            s.baud_divisor_low,
            s.baud_divisor_high,
            s.interrupt_enable,
            s.interrupt_identification,
            s.line_control,
            s.line_status,
            s.modem_control,
            s.modem_status,
            s.scratch,
        ] {
            e.u8(v);
        }
        e.bytes(&s.in_buffer);
        e.u64(self.console_bytes());
        e.bool(self.block.is_some());
        if let Some(b) = &self.block {
            b.encode(e);
        }
    }

    /// `disk` is the base image the run resumes with; the caller has checked
    /// that it is the snapshot's.
    pub fn decode(d: &mut Dec, disk: Option<Disk>) -> Result<Self> {
        let (pic, timer, cmos) = (Pic::decode(d)?, EventTimer::decode(d)?, Cmos::decode(d)?);
        let state = SerialState {
            baud_divisor_low: d.u8()?,
            baud_divisor_high: d.u8()?,
            interrupt_enable: d.u8()?,
            interrupt_identification: d.u8()?,
            line_control: d.u8()?,
            line_status: d.u8()?,
            modem_control: d.u8()?,
            modem_status: d.u8()?,
            scratch: d.u8()?,
            in_buffer: d.bytes()?.to_vec(),
        };
        let console = Console { out: stdout(), written: d.u64()? };
        let serial = Serial::from_state(&state, IrqEdge::default(), NoEvents, console)
            .map_err(|e| anyhow::anyhow!("restoring the serial port: {e:?}"))?;
        let block = match (d.bool()?, disk) {
            (true, Some(disk)) => Some(VirtioBlk::decode(d, disk)?),
            (false, None) => None,
            (true, None) => bail!("the snapshot has a disk: resume it with --disk"),
            (false, Some(_)) => bail!("the snapshot has no disk: resume it without --disk"),
        };
        Ok(Machine { pic, timer, cmos, serial, block })
    }

    /// Fires the timer if virtual time `now` has reached its deadline;
    /// returns the deadline when it fired.
    pub fn advance(&mut self, now: u64) -> Option<u64> {
        let fired = self.timer.advance(now);
        if fired.is_some() {
            self.pic.pulse(TIMER_IRQ);
        }
        fired
    }

    /// Virtual time of the next timer deadline, if the timer is armed.
    pub fn next_deadline(&self) -> Option<u64> {
        self.timer.next_deadline()
    }

    /// The latest the armed timer may fire: where the guest must be stopped
    /// for it if it causes no exit before.
    pub fn latest_timer_expiry(&self) -> Option<u64> {
        self.timer.latest_expiry()
    }

    pub fn timer_slack(&self) -> u64 {
        self.timer.slack()
    }

    fn forward_serial_irq(&mut self) {
        if self.serial.interrupt_evt().0.replace(false) {
            self.pic.pulse(SERIAL_IRQ);
        }
    }

    fn block_at(&mut self, addr: u64) -> Option<&mut VirtioBlk> {
        self.block.as_mut().filter(|_| (block::MMIO_BASE..block::MMIO_BASE + block::MMIO_SIZE).contains(&addr))
    }

    pub fn mmio_read(&mut self, addr: u64, data: &mut [u8]) -> Result<()> {
        match self.block_at(addr) {
            Some(b) => b.read(addr - block::MMIO_BASE, data),
            None => bail!("unhandled MMIO read: {}-byte read at {addr:#x}", data.len()),
        }
    }

    pub fn mmio_write(&mut self, addr: u64, data: &[u8], memory: &GuestMemoryMmap) -> Result<()> {
        match self.block_at(addr) {
            Some(b) => {
                if b.write(addr - block::MMIO_BASE, data, memory)? {
                    self.pic.pulse(block::IRQ);
                }
                Ok(())
            }
            None => bail!("unhandled MMIO write: {}-byte write of {data:x?} at {addr:#x}", data.len()),
        }
    }

    pub fn io_in(&mut self, port: u16, data: &mut [u8], now: u64) -> Result<()> {
        match port {
            pic::MASTER_CMD | pic::MASTER_DATA | pic::SLAVE_CMD | pic::SLAVE_DATA => {
                byte(port, data)?;
                data[0] = self.pic.read(port);
            }
            cmos::INDEX | cmos::DATA => {
                byte(port, data)?;
                data[0] = self.cmos.read(port, now)?;
            }
            SERIAL_BASE..=0x3ff => {
                byte(port, data)?;
                data[0] = self.serial.read((port - SERIAL_BASE) as u8);
                self.forward_serial_irq();
            }
            SEEDVM_CLOCK => match data.len() {
                // The low 32 bits; the guest clocksource has a 32-bit mask.
                4 => data.copy_from_slice(&(now as u32).to_le_bytes()),
                n => bail!("{n}-byte read of the seedvm clock port"),
            },
            _ => bail!("unhandled port read: {}-byte in from {port:#x}", data.len()),
        }
        Ok(())
    }

    pub fn io_out(&mut self, port: u16, data: &[u8], now: u64) -> Result<Effect> {
        match port {
            pic::MASTER_CMD | pic::MASTER_DATA | pic::SLAVE_CMD | pic::SLAVE_DATA => {
                self.pic.write(port, byte(port, data)?)?
            }
            timer::ARM => match data {
                [a, b, c, d] => self.timer.arm(u32::from_le_bytes([*a, *b, *c, *d]), now),
                _ => bail!("{}-byte write to the seedvm timer port", data.len()),
            },
            timer::STOP => {
                byte(port, data)?;
                self.timer.stop();
            }
            cmos::INDEX | cmos::DATA => self.cmos.write(port, byte(port, data)?)?,
            SERIAL_BASE..=0x3ff => {
                let value = byte(port, data)?;
                self.serial
                    .write((port - SERIAL_BASE) as u8, value)
                    .map_err(|e| anyhow::anyhow!("serial port write: {e:?}"))?;
                self.forward_serial_irq();
            }
            SEEDVM_POWER_OFF => {
                byte(port, data)?;
                return Ok(Effect::PowerOff);
            }
            _ => bail!("unhandled port write: {}-byte out of {:x?} to {port:#x}", data.len(), data),
        }
        Ok(Effect::None)
    }
}
