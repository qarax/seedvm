//! The guest-visible devices, the port I/O map and the MMIO map.
//!
//! Every device is a state machine driven by guest port accesses and by
//! virtual time; nothing here reads the host clock or any other host state.

use std::io::Write;

use anyhow::{Context, Result, bail};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

use crate::block::{self, Disk, VirtioBlk};
use crate::cmos::{self, Cmos};
use crate::codec::{Dec, Enc};
use crate::disklog::DiskLog;
use crate::net::{self, Net};
use crate::pause::{self, Pause};
use crate::pic::{self, Pic};
use crate::run::Command;
use crate::timer::{self, EventTimer};
use crate::walltime::ExitClass;

const TIMER_IRQ: u8 = 0;
/// The seedvm paravirtual device (the guest side is kernel patches 0003 and
/// 0006); its timer ports are in timer.rs.
/// 32-bit read: virtual time in nanoseconds, the low half; the high half
/// reaches the guest's EDX in the same exit (vmm.rs).
pub const SEEDVM_CLOCK: u16 = 0xde0;
const SEEDVM_POWER_OFF: u16 = 0xde4;
/// 32-bit write: console output. The high 20 bits are the guest-physical
/// address of a page-aligned buffer, the low 12 the number of bytes in it.
pub const SEEDVM_CONSOLE: u16 = 0xdf0;
/// 32-bit read: the size of the run description (kernel patch 0009).
const SEEDVM_RUN_SIZE: u16 = 0xdf4;
/// 32-bit write: the high 20 bits are the guest-physical address of a
/// page-aligned buffer, the low 12 a page number: the VMM copies that page of
/// the run description there.
const SEEDVM_RUN_PAGE: u16 = 0xdf8;
/// 32-bit write: the command's wait status.
const SEEDVM_STATUS: u16 = 0xdfc;

/// Ports 0xe00 and 0xe04, 32-bit writes: the command's standard output and
/// standard error (kernel patch 0010), a buffer at a time as for the console.
pub const SEEDVM_STDOUT: u16 = 0xe00;
pub const SEEDVM_STDERR: u16 = 0xe04;

/// Where the guest's output goes: the console (kernel, init and command
/// together, in order) and the command's own standard output and error.
pub struct Outputs {
    pub console: Box<dyn Write>,
    pub stdout: Box<dyn Write>,
    pub stderr: Box<dyn Write>,
}

/// An output that has had the first `left` bytes of what comes, and leaves
/// them out.
pub struct Skip {
    pub out: Box<dyn Write>,
    pub left: u64,
}

impl Write for Skip {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.left == 0 {
            return self.out.write(buf);
        }
        let skipped = buf.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        self.left -= skipped as u64;
        Ok(skipped)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.out.flush()
    }
}

/// One output, counting what the guest has written to it.
struct Sink {
    out: Box<dyn Write>,
    written: u64,
}

impl Sink {
    fn new(out: Box<dyn Write>, written: u64) -> Self {
        Sink { out, written }
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.out.write_all(bytes).context("writing the guest's output")?;
        self.written += bytes.len() as u64;
        Ok(())
    }
}

/// The buffer a console or output port write describes: the high 20 bits
/// are the guest-physical address of a page-aligned buffer, the low 12 the
/// number of bytes in it.
fn read_buffer(value: u32, memory: &GuestMemoryMmap, buf: &mut [u8; 4096]) -> Result<usize> {
    let (addr, len) = (u64::from(value & !0xfff), (value & 0xfff) as usize);
    memory
        .read_slice(&mut buf[..len], GuestAddress(addr))
        .with_context(|| format!("reading the {len}-byte output buffer at {addr:#x}"))?;
    Ok(len)
}

/// What a guest exit asks of the VMM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    None,
    PowerOff,
    /// The guest shut down: a triple fault (with panic=-1 reboot=t, a
    /// kernel panic ends this way too).
    Shutdown,
}

pub struct Machine {
    pub pic: Pic,
    timer: EventTimer,
    pub pause: Pause,
    /// The network between the command's nodes.
    pub net: Net,
    cmos: Cmos,
    console: Sink,
    stdout: Sink,
    stderr: Sink,
    /// What the guest init is to run (none: its built-in experiment), and
    /// its description as the guest reads it.
    command: Option<Command>,
    description: Vec<u8>,
    /// The wait status the guest reported, if it has.
    status: Option<u32>,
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
        SEEDVM_CONSOLE => ExitClass::Console,
        SEEDVM_STDOUT | SEEDVM_STDERR => ExitClass::Output,
        SEEDVM_CLOCK => ExitClass::Clock,
        timer::ARM | timer::STOP => ExitClass::Timer,
        SEEDVM_POWER_OFF => ExitClass::PowerOff,
        SEEDVM_RUN_SIZE | SEEDVM_RUN_PAGE | SEEDVM_STATUS => ExitClass::Run,
        pause::LENGTH | pause::OVER => ExitClass::Pause,
        _ if net::link(port).is_some() => ExitClass::Net,
        _ => unreachable!("port {port:#x} has no device"),
    }
}

impl Machine {
    /// `timer`: the event timer, not armed.
    pub fn new(
        block: Option<VirtioBlk>,
        cmos: Cmos,
        timer: EventTimer,
        command: Option<Command>,
        outputs: Outputs,
    ) -> Self {
        let description = command.as_ref().map_or(Vec::new(), Command::description);
        Machine {
            pic: Pic::new(),
            timer,
            pause: Pause::default(),
            net: Net::new(command.as_ref().map_or(0, |c| c.nodes)),
            cmos,
            console: Sink::new(outputs.console, 0),
            stdout: Sink::new(outputs.stdout, 0),
            stderr: Sink::new(outputs.stderr, 0),
            command,
            description,
            status: None,
            block,
        }
    }

    pub fn command(&self) -> Option<&Command> {
        self.command.as_ref()
    }

    /// The wait status the guest reported, if it has.
    pub fn status(&self) -> Option<u32> {
        self.status
    }

    pub fn flush_outputs(&mut self) -> Result<()> {
        for sink in [&mut self.console, &mut self.stdout, &mut self.stderr] {
            sink.out.flush().context("writing the guest's output")?;
        }
        self.disk_log().map_or(Ok(()), DiskLog::finish)
    }

    /// Where its output goes, for another run to write there.
    pub fn into_outputs(self) -> Outputs {
        Outputs { console: self.console.out, stdout: self.stdout.out, stderr: self.stderr.out }
    }

    /// The disk's log, if the run keeps one.
    pub fn disk_log(&mut self) -> Option<&mut DiskLog> {
        self.block.as_mut()?.disk.log.as_mut()
    }

    /// Bytes the guest has written so far: to its console, and the
    /// command to its standard output and error.
    pub fn output_bytes(&self) -> [u64; 3] {
        [self.console.written, self.stdout.written, self.stderr.written]
    }

    /// Copies the page of the run description a run page port write asks
    /// for to the guest buffer it names.
    fn copy_description_page(&mut self, value: u32, memory: &GuestMemoryMmap) -> Result<()> {
        let (addr, page) = (u64::from(value & !0xfff), (value & 0xfff) as usize);
        let start = page * 4096;
        if start >= self.description.len() {
            bail!("the guest asked for page {page} of a {}-byte run description", self.description.len());
        }
        let bytes = &self.description[start..(start + 4096).min(self.description.len())];
        memory
            .write_slice(bytes, GuestAddress(addr))
            .with_context(|| format!("writing the run description at {addr:#x}"))
    }

    /// Every device's state but the disk overlay, which travels apart.
    pub fn encode(&self, e: &mut Enc) {
        self.pic.encode(e);
        self.timer.encode(e);
        self.pause.encode(e);
        self.cmos.encode(e);
        for n in self.output_bytes() {
            e.u64(n);
        }
        e.bool(self.command.is_some());
        if let Some(c) = &self.command {
            c.encode(e);
        }
        self.net.encode(e);
        e.opt_u64(self.status.map(u64::from));
        e.bool(self.block.is_some());
        if let Some(b) = &self.block {
            b.encode(e);
        }
    }

    /// `disk` is the base image the run resumes with; the caller has checked
    /// that it is the snapshot's.
    pub fn decode(d: &mut Dec, disk: Option<Disk>, outputs: Outputs) -> Result<Self> {
        let (pic, timer) = (Pic::decode(d)?, EventTimer::decode(d)?);
        let (pause, cmos) = (Pause::decode(d)?, Cmos::decode(d)?);
        let console = Sink::new(outputs.console, d.u64()?);
        let stdout = Sink::new(outputs.stdout, d.u64()?);
        let stderr = Sink::new(outputs.stderr, d.u64()?);
        let command = if d.bool()? { Some(Command::decode(d)?) } else { None };
        let net = Net::decode(d, command.as_ref().map_or(0, |c| c.nodes))?;
        let description = command.as_ref().map_or(Vec::new(), Command::description);
        let status = d.opt_u64()?.map(u32::try_from).transpose()?;
        let block = match (d.bool()?, disk) {
            (true, Some(disk)) => Some(VirtioBlk::decode(d, disk)?),
            (false, None) => None,
            (true, None) => bail!("the snapshot has a disk: resume it with --disk"),
            (false, Some(_)) => bail!("the snapshot has no disk: resume it without --disk"),
        };
        Ok(Machine { pic, timer, pause, net, cmos, console, stdout, stderr, command, description, status, block })
    }

    /// Asks the guest to hold the thread it is running, if a pause lands here.
    pub fn land_pause(&mut self) -> Option<pause::Coming> {
        let landed = self.pause.land()?;
        self.pic.pulse(pause::IRQ);
        Some(landed)
    }

    /// Fires the timer if at virtual time `now` a guest exit may (timer.rs);
    /// returns the deadline when it fired.
    pub fn advance(&mut self, now: u64) -> Option<u64> {
        self.timer.advance(now).inspect(|_| self.pic.pulse(TIMER_IRQ))
    }

    /// Fires the timer of an idle guest, which has skipped to its deadline;
    /// returns the deadline.
    pub fn wake(&mut self) -> Option<u64> {
        self.timer.wake().inspect(|_| self.pic.pulse(TIMER_IRQ))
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
            SEEDVM_CLOCK => match data.len() {
                4 => data.copy_from_slice(&(now as u32).to_le_bytes()),
                n => bail!("{n}-byte read of the seedvm clock port"),
            },
            SEEDVM_RUN_SIZE => match data.len() {
                4 => data.copy_from_slice(&(self.description.len() as u32).to_le_bytes()),
                n => bail!("{n}-byte read of the seedvm run size port"),
            },
            pause::LENGTH => match data.len() {
                4 => data.copy_from_slice(&self.pause.take().to_le_bytes()),
                n => bail!("{n}-byte read of the seedvm pause port"),
            },
            _ => match net::link(port) {
                Some((from, to)) => {
                    byte(port, data)?;
                    data[0] = self.net.loses(from, to, now).into();
                }
                None => bail!("unhandled port read: {}-byte in from {port:#x}", data.len()),
            },
        }
        Ok(())
    }

    pub fn io_out(&mut self, port: u16, data: &[u8], now: u64, memory: &GuestMemoryMmap) -> Result<Effect> {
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
            SEEDVM_CONSOLE | SEEDVM_STDOUT | SEEDVM_STDERR => {
                let [a, b, c, d] = data else { bail!("{}-byte write to the seedvm output port {port:#x}", data.len()) };
                let mut buf = [0u8; 4096];
                let len = read_buffer(u32::from_le_bytes([*a, *b, *c, *d]), memory, &mut buf)?;
                match port {
                    SEEDVM_STDOUT => {
                        self.stdout.write(&buf[..len])?;
                        if let Some(log) = self.disk_log() {
                            log.output(&buf[..len]);
                        }
                    }
                    SEEDVM_STDERR => self.stderr.write(&buf[..len])?,
                    _ => {}
                }
                self.console.write(&buf[..len])?;
            }
            SEEDVM_RUN_PAGE => match data {
                [a, b, c, d] => self.copy_description_page(u32::from_le_bytes([*a, *b, *c, *d]), memory)?,
                _ => bail!("{}-byte write to the seedvm run page port", data.len()),
            },
            SEEDVM_STATUS => match data {
                [a, b, c, d] => self.status = Some(u32::from_le_bytes([*a, *b, *c, *d])),
                _ => bail!("{}-byte write to the seedvm status port", data.len()),
            },
            // It asks for nothing: it tells the VMM when (vmm.rs).
            pause::OVER => {
                byte(port, data)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    struct Shared(Rc<RefCell<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_run_that_starts_over_prints_nothing_twice() {
        let printed = Rc::new(RefCell::new(b"one tw".to_vec()));
        let mut again = Sink::new(Box::new(Skip { out: Box::new(Shared(printed.clone())), left: 6 }), 0);
        for bytes in ["on", "e two", "", " three"] {
            again.write(bytes.as_bytes()).unwrap();
        }
        assert_eq!(*printed.borrow(), b"one two three");
        assert_eq!(again.written, 13);
    }
}
