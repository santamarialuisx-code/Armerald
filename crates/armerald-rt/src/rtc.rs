//! SII S-3511A real-time clock, bit-banged through the cartridge GPIO port.
//!
//! The game's `SIIRTC_V001` library talks to the chip through `0x080000C4` (data),
//! `0x080000C6` (direction) and `0x080000C8` (control). The protocol is three-wire serial:
//! `CS` (bit 2), `SCK` (bit 0) and `SIO` (bit 1), command bytes MSB-first and data bytes
//! LSB-first. Date/time registers are BCD, in the order year, month, day, day of week, hour,
//! minute, second. See `docs/HARDWARE.md`.
//!
//! The clock is deterministic: it advances with emulated CPU cycles, never with the host
//! clock, and starts from [`RuntimeConfig::rtc_seed_unix`](crate::RuntimeConfig).

/// CPU cycles per emulated second (16.777216 MHz).
const CYCLES_PER_SECOND: u64 = 16_777_216;
/// Seconds in one day.
const SECONDS_PER_DAY: i64 = 86_400;

/// One transaction phase on the serial bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Waiting for `CS` to rise.
    Idle,
    /// Shifting the command byte.
    Command,
    /// Shifting write data bytes.
    Write,
    /// Driving read data bytes.
    Read,
}

/// The emulated SII real-time clock.
#[derive(Debug, Clone)]
pub(crate) struct SiiRtc {
    /// Timestamp at `base_cycles`.
    base_unix: i64,
    /// Emulated cycle count at `base_unix`.
    base_cycles: u64,
    /// Status register (bit 6 = 24-hour mode, bit 7 = power loss).
    status: u8,
    /// Alarm hour/minute, BCD.
    alarm_hour: u8,
    alarm_minute: u8,
    /// Previous `CS` and `SCK` levels.
    chip_select: bool,
    clock: bool,
    phase: Phase,
    /// Command shift register and bit count.
    command: u8,
    command_bits: u8,
    /// Write byte shift register, bit count and position.
    write_byte: u8,
    write_bits: u8,
    write_index: usize,
    write_len: usize,
    write_buffer: [u8; 7],
    /// Bytes the current read transaction will return.
    read_buffer: [u8; 7],
    read_len: usize,
    read_index: usize,
    /// Bits consumed in the current read byte (0..8).
    read_bits: u8,
    /// Whether all read bytes were clocked out; the last bit stays stable until `CS` falls.
    read_finished: bool,
    /// Current `SIO` level driven by the RTC.
    output: bool,
}

impl SiiRtc {
    /// Creates a clock seeded at `unix` seconds, with emulated time starting at zero.
    pub(crate) const fn new(unix: i64) -> Self {
        Self {
            base_unix: unix,
            base_cycles: 0,
            status: 0x40,
            alarm_hour: 0,
            alarm_minute: 0,
            chip_select: false,
            clock: false,
            phase: Phase::Idle,
            command: 0,
            command_bits: 0,
            write_byte: 0,
            write_bits: 0,
            write_index: 0,
            write_len: 0,
            write_buffer: [0; 7],
            read_buffer: [0; 7],
            read_len: 0,
            read_index: 0,
            read_bits: 0,
            read_finished: false,
            output: false,
        }
    }

    /// Resets the clock to a Unix timestamp at the current emulated time.
    pub(crate) const fn set_unix(&mut self, unix: i64, cycles: u64) {
        self.base_unix = unix;
        self.base_cycles = cycles;
    }

    /// The current emulated Unix timestamp.
    pub(crate) fn unix(&self, cycles: u64) -> i64 {
        let elapsed = cycles.saturating_sub(self.base_cycles) / CYCLES_PER_SECOND;
        self.base_unix + elapsed as i64
    }

    /// Handles a GPIO data write: detects `CS`/`SCK` edges and shifts bits.
    pub(crate) fn write_gpio(&mut self, data: u16, cycles: u64) {
        let chip_select = data & 0x04 != 0;
        let clock = data & 0x01 != 0;
        let sio = data & 0x02 != 0;
        if chip_select && !self.chip_select {
            self.begin();
        } else if !chip_select && self.chip_select {
            self.phase = Phase::Idle;
        }
        if chip_select {
            if clock && !self.clock {
                self.rising(sio, cycles);
            } else if !clock && self.clock {
                self.falling();
            }
        }
        self.chip_select = chip_select;
        self.clock = clock;
    }

    /// The value the RTC drives on `SIO` for a data read.
    pub(crate) const fn sio(&self) -> bool {
        self.output
    }

    fn begin(&mut self) {
        self.phase = Phase::Command;
        self.command = 0;
        self.command_bits = 0;
        self.output = false;
    }

    fn rising(&mut self, sio: bool, cycles: u64) {
        match self.phase {
            Phase::Command => {
                self.command = (self.command << 1) | u8::from(sio);
                self.command_bits += 1;
                if self.command_bits == 8 {
                    self.decode(cycles);
                }
            }
            Phase::Write => {
                self.write_byte |= u8::from(sio) << self.write_bits;
                self.write_bits += 1;
                if self.write_bits == 8 {
                    self.write_buffer[self.write_index] = self.write_byte;
                    self.write_index += 1;
                    self.write_byte = 0;
                    self.write_bits = 0;
                    if self.write_index == self.write_len {
                        self.apply_write(cycles);
                        self.phase = Phase::Idle;
                    }
                }
            }
            Phase::Read => {
                self.read_bits += 1;
                if self.read_bits == 8 {
                    self.read_bits = 0;
                    self.read_index += 1;
                    if self.read_index == self.read_len {
                        self.read_finished = true;
                    }
                }
            }
            Phase::Idle => {}
        }
    }

    fn falling(&mut self) {
        if self.phase == Phase::Read {
            if self.read_finished {
                self.phase = Phase::Idle;
                self.output = false;
            } else {
                self.output = bit(self.read_buffer[self.read_index], self.read_bits);
            }
        }
    }

    fn decode(&mut self, cycles: u64) {
        let command = self.command;
        self.command = 0;
        self.command_bits = 0;
        match command {
            0x60 => {
                // Reset: return to 24-hour mode with no power-loss flag.
                self.status = 0x40;
                self.phase = Phase::Idle;
            }
            0x62 => self.begin_write(1),
            0x63 => self.begin_read([self.status, 0, 0, 0, 0, 0, 0], 1),
            0x64 => self.begin_write(7),
            0x65 => {
                let (year, month, day, weekday, hour, minute, second) = self.date_time(cycles);
                self.begin_read([year, month, day, weekday, hour, minute, second], 7);
            }
            0x66 => self.begin_write(3),
            0x67 => {
                let (_, _, _, _, hour, minute, second) = self.date_time(cycles);
                self.begin_read([hour, minute, second, 0, 0, 0, 0], 3);
            }
            0x68 => self.begin_write(2),
            0x69 => self.begin_read([self.alarm_hour, self.alarm_minute, 0, 0, 0, 0, 0], 2),
            _ => self.phase = Phase::Idle,
        }
    }

    fn begin_write(&mut self, len: usize) {
        self.phase = Phase::Write;
        self.write_len = len;
        self.write_index = 0;
        self.write_byte = 0;
        self.write_bits = 0;
    }

    fn begin_read(&mut self, bytes: [u8; 7], len: usize) {
        self.phase = Phase::Read;
        self.read_buffer = bytes;
        self.read_len = len;
        self.read_index = 0;
        self.read_bits = 0;
        self.read_finished = false;
        self.output = bit(self.read_buffer[0], 0);
    }

    fn apply_write(&mut self, cycles: u64) {
        match self.write_len {
            1 => {
                self.status = self.write_buffer[0] | 0x40;
            }
            7 => {
                if let Some(unix) = date_time_unix(&self.write_buffer) {
                    self.set_unix(unix, cycles);
                }
            }
            3 => {
                if let Some(seconds) = time_unix(&self.write_buffer[..3]) {
                    let day = self.unix(cycles).div_euclid(SECONDS_PER_DAY) * SECONDS_PER_DAY;
                    self.set_unix(day + seconds, cycles);
                }
            }
            2 => {
                self.alarm_hour = self.write_buffer[0];
                self.alarm_minute = self.write_buffer[1];
            }
            _ => {}
        }
    }

    fn date_time(&self, cycles: u64) -> (u8, u8, u8, u8, u8, u8, u8) {
        let unix = self.unix(cycles);
        let days = unix.div_euclid(SECONDS_PER_DAY);
        let seconds = unix.rem_euclid(SECONDS_PER_DAY);
        let (year, month, day) = civil_from_days(days);
        let weekday = (days + 4).rem_euclid(7) as u8; // 1970-01-01 was a Thursday (4).
        let hour = (seconds / 3600) as u8;
        let minute = ((seconds % 3600) / 60) as u8;
        let second = (seconds % 60) as u8;
        (
            bcd(year.rem_euclid(100) as u8),
            bcd(month),
            bcd(day),
            bcd(weekday),
            bcd(hour),
            bcd(minute),
            bcd(second),
        )
    }
}

/// Decodes a BCD byte, rejecting nibbles above 9.
const fn from_bcd(value: u8) -> Option<u8> {
    let high = value >> 4;
    let low = value & 0x0F;
    if high > 9 || low > 9 {
        None
    } else {
        Some(high * 10 + low)
    }
}

/// Encodes 0..=99 as BCD.
const fn bcd(value: u8) -> u8 {
    (value / 10) << 4 | (value % 10)
}

const fn bit(byte: u8, index: u8) -> bool {
    byte & (1 << index) != 0
}

/// Converts a BCD date/time buffer (year, month, day, weekday, hour, minute, second) to Unix.
fn date_time_unix(bytes: &[u8; 7]) -> Option<i64> {
    let year = 2000 + i64::from(from_bcd(bytes[0])?);
    let month = u32::from(from_bcd(bytes[1])?);
    let day = u32::from(from_bcd(bytes[2])?);
    let hour = i64::from(from_bcd(bytes[4])?);
    let minute = i64::from(from_bcd(bytes[5])?);
    let second = i64::from(from_bcd(bytes[6])?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    Some(days_from_civil(year, month, day) * SECONDS_PER_DAY + hour * 3600 + minute * 60 + second)
}

/// Converts a BCD time buffer (hour, minute, second) to seconds since midnight.
fn time_unix(bytes: &[u8]) -> Option<i64> {
    let hour = i64::from(from_bcd(bytes[0])?);
    let minute = i64::from(from_bcd(bytes[1])?);
    let second = i64::from(from_bcd(bytes[2])?);
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    Some(hour * 3600 + minute * 60 + second)
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day_of_year =
        (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u8, u8) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u8, day as u8)
}

#[cfg(test)]
mod tests {
    use super::{SiiRtc, civil_from_days, date_time_unix, days_from_civil};

    #[test]
    fn date_conversion_round_trips() {
        for unix in [0, 946_684_800, 1_767_225_600, 1_800_000_000] {
            let days = unix / 86_400;
            let (year, month, day) = civil_from_days(days);
            assert_eq!(
                days_from_civil(year, u32::from(month), u32::from(day)),
                days
            );
        }
    }

    #[test]
    fn clock_advances_with_emulated_cycles() {
        let mut rtc = SiiRtc::new(946_684_800); // 2000-01-01T00:00:00Z
        assert_eq!(rtc.unix(0), 946_684_800);
        assert_eq!(rtc.unix(16_777_216), 946_684_801);
        assert_eq!(rtc.unix(16_777_216 * 366), 946_684_800 + 366);
        rtc.set_unix(0, 10);
        assert_eq!(rtc.unix(10), 0);
        assert_eq!(rtc.unix(10 + 16_777_216), 1);
    }

    #[test]
    fn bcd_datetime_is_decoded() {
        let bytes = [0x26, 0x12, 0x31, 0x04, 0x23, 0x59, 0x58];
        assert!(date_time_unix(&bytes).is_some());
        let bytes = [0x26, 0x13, 0x31, 0x04, 0x23, 0x59, 0x58];
        assert!(date_time_unix(&bytes).is_none());
    }
}
