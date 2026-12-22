//! The MC146818 real-time clock in CMOS, as far as Linux reads it at boot
//! (`mach_get_cmos_time`): the date and time registers, in BCD, 24-hour mode.
//!
//! The clock shows its epoch (`EPOCH`, or after a power cut the time of the
//! cut) plus virtual time, so the guest's wall clock is a function of its
//! execution too. Index writes may carry the NMI-disable
//! bit; data writes and unmodelled registers are errors.

use anyhow::{Result, bail};

use crate::codec::{Dec, Enc};

pub const INDEX: u16 = 0x70;
pub const DATA: u16 = 0x71;

/// What the RTC shows at virtual time zero of a first boot: 2026-01-01
/// 00:00:00 UTC.
pub const EPOCH: u64 = 1_767_225_600;

const STATUS_A: u8 = 0x0a;
const STATUS_B: u8 = 0x0b;
const STATUS_C: u8 = 0x0c;
const STATUS_D: u8 = 0x0d;
const CENTURY: u8 = 0x32;

fn bcd(value: u64) -> u8 {
    (((value / 10) << 4) | (value % 10)) as u8
}

/// (year, month, day) of a day count since 1970-01-01 (Howard Hinnant's
/// civil_from_days, restricted to dates after 1970).
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

#[derive(Clone, Debug)]
pub struct Cmos {
    index: u8,
    /// What it shows at virtual time zero, in seconds since 1970.
    epoch: u64,
}

impl Cmos {
    pub fn new(epoch: u64) -> Self {
        Cmos { index: 0, epoch }
    }

    pub fn encode(&self, e: &mut Enc) {
        e.u8(self.index);
        e.u64(self.epoch);
    }

    pub fn decode(d: &mut Dec) -> Result<Self> {
        Ok(Cmos { index: d.u8()?, epoch: d.u64()? })
    }

    pub fn write(&mut self, port: u16, value: u8) -> Result<()> {
        match port {
            // Bit 7 disables NMIs on a PC; there are none here.
            INDEX => self.index = value & 0x7f,
            _ => bail!("CMOS write of {value:#04x} to register {:#04x} is not modelled", self.index),
        }
        Ok(())
    }

    pub fn read(&self, port: u16, now: u64) -> Result<u8> {
        if port != DATA {
            bail!("CMOS read of port {port:#x} is not modelled");
        }
        let secs = self.epoch + now / 1_000_000_000;
        let (year, month, day) = civil_from_days(secs / 86_400);
        let time = secs % 86_400;
        Ok(match self.index {
            0x00 => bcd(time % 60),
            0x02 => bcd(time / 60 % 60),
            0x04 => bcd(time / 3600),
            // Day of the week, 1 = Sunday; 1970-01-01 was a Thursday.
            0x06 => bcd((secs / 86_400 + 4) % 7 + 1),
            0x07 => bcd(day),
            0x08 => bcd(month),
            0x09 => bcd(year % 100),
            CENTURY => bcd(year / 100),
            // Divider on, 1024 Hz rate, and never an update in progress.
            STATUS_A => 0x26,
            // 24-hour mode, BCD, no interrupts enabled.
            STATUS_B => 0x02,
            // No interrupt flags.
            STATUS_C => 0x00,
            // Valid RAM and time.
            STATUS_D => 0x80,
            index => bail!("CMOS read of register {index:#04x} is not modelled"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_reg(cmos: &mut Cmos, index: u8, now: u64) -> u8 {
        cmos.write(INDEX, index | 0x80).unwrap();
        cmos.read(DATA, now).unwrap()
    }

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(EPOCH / 86_400), (2026, 1, 1));
        // 2024-02-29 is day 19782.
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
        assert_eq!(civil_from_days(19_783), (2024, 3, 1));
    }

    #[test]
    fn shows_epoch_plus_virtual_time_in_bcd() {
        let mut cmos = Cmos::new(EPOCH);
        let now = (86_400 + 3_600 * 13 + 60 * 59 + 58) * 1_000_000_000 + 999;
        assert_eq!(read_reg(&mut cmos, 0x09, now), 0x26);
        assert_eq!(read_reg(&mut cmos, CENTURY, now), 0x20);
        assert_eq!(read_reg(&mut cmos, 0x08, now), 0x01);
        assert_eq!(read_reg(&mut cmos, 0x07, now), 0x02);
        assert_eq!(read_reg(&mut cmos, 0x04, now), 0x13);
        assert_eq!(read_reg(&mut cmos, 0x02, now), 0x59);
        assert_eq!(read_reg(&mut cmos, 0x00, now), 0x58);
        // 2026-01-02 is a Friday.
        assert_eq!(read_reg(&mut cmos, 0x06, now), 6);
    }

    #[test]
    fn unmodelled_accesses_are_errors() {
        let mut cmos = Cmos::new(EPOCH);
        cmos.write(INDEX, 0x10).unwrap();
        assert!(cmos.read(DATA, 0).is_err());
        assert!(cmos.write(DATA, 0).is_err());
    }
}
