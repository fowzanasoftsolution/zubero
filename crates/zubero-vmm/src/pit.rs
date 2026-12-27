//! Clock-accurate i8254 Programmable Interval Timer (PIT) emulation (`0x40..=0x43`, `0x61`).

use std::time::Instant;

/// PIT input oscillator frequency (1.193182 MHz).
pub const PIT_FREQ_HZ: u64 = 1_193_182;

/// Single i8254 counter channel.
#[derive(Debug, Clone)]
struct Channel {
    reload: u16,
    latch: u16,
    latched: bool,
    write_low_next: bool,
    read_low_next: bool,
    start: Instant,
    gate: bool,
    mode: u8,
}

impl Default for Channel {
    fn default() -> Self {
        Self {
            reload: 0,
            latch: 0,
            latched: false,
            write_low_next: true,
            read_low_next: true,
            start: Instant::now(),
            gate: true,
            mode: 0,
        }
    }
}

impl Channel {
    fn elapsed_ticks(&self) -> u64 {
        let nanos = self.start.elapsed().as_nanos();
        ((nanos * PIT_FREQ_HZ as u128) / 1_000_000_000u128) as u64
    }

    fn effective_reload(&self) -> u64 {
        if self.reload == 0 {
            65536
        } else {
            self.reload as u64
        }
    }

    fn current_count(&self) -> u16 {
        let reload = self.effective_reload();
        let elapsed = self.elapsed_ticks();
        if elapsed >= reload {
            0
        } else {
            (reload - elapsed) as u16
        }
    }

    fn expired(&self) -> bool {
        self.gate && self.elapsed_ticks() >= self.effective_reload()
    }
}

/// i8254 PIT covering channels 0..2 (`0x40..=0x42`), mode/command (`0x43`), and gate/OUT2 (`0x61`).
#[derive(Debug, Clone)]
pub struct Pit8254 {
    channels: [Channel; 3],
    port61: u8,
}

impl Default for Pit8254 {
    fn default() -> Self {
        Self::new()
    }
}

impl Pit8254 {
    pub fn new() -> Self {
        let mut channels = [Channel::default(), Channel::default(), Channel::default()];
        channels[2].gate = false;
        Self {
            channels,
            port61: 0,
        }
    }

    /// Write a byte to port `0x40..=0x43` or `0x61`.
    pub fn write(&mut self, port: u16, value: u8) {
        match port {
            0x40..=0x42 => {
                let ch = &mut self.channels[(port - 0x40) as usize];
                if ch.write_low_next {
                    ch.reload = (ch.reload & 0xFF00) | (value as u16);
                    ch.write_low_next = false;
                } else {
                    ch.reload = (ch.reload & 0x00FF) | ((value as u16) << 8);
                    ch.write_low_next = true;
                    ch.start = Instant::now();
                }
            }
            0x43 => {
                let ch_idx = ((value >> 6) & 0x03) as usize;
                let access = (value >> 4) & 0x03;
                if ch_idx < 3 {
                    let ch = &mut self.channels[ch_idx];
                    if access == 0 {
                        // Latch counter value.
                        ch.latch = ch.current_count();
                        ch.latched = true;
                        ch.read_low_next = true;
                    } else {
                        ch.write_low_next = access != 2;
                        ch.read_low_next = access != 2;
                        ch.mode = (value >> 1) & 0x07;
                    }
                }
            }
            0x61 => {
                let old_gate = (self.port61 & 0x01) != 0;
                let new_gate = (value & 0x01) != 0;
                self.port61 = (self.port61 & !0x03) | (value & 0x03);
                self.channels[2].gate = new_gate;
                if !old_gate && new_gate {
                    self.channels[2].start = Instant::now();
                }
            }
            _ => {}
        }
    }

    /// Return the channel-0 reload count when programmed in a periodic mode (2 or 3).
    pub fn channel0_period_ticks(&self) -> Option<u32> {
        let ch = &self.channels[0];
        if ch.gate && matches!(ch.mode, 2 | 3) && ch.reload != 0 {
            Some(ch.reload as u32)
        } else {
            None
        }
    }

    /// Read a byte from port `0x40..=0x42` or `0x61`.
    pub fn read(&mut self, port: u16) -> u8 {
        match port {
            0x40..=0x42 => {
                let ch = &mut self.channels[(port - 0x40) as usize];
                let count = if ch.latched {
                    ch.latch
                } else {
                    ch.current_count()
                };
                if ch.read_low_next {
                    ch.read_low_next = false;
                    (count & 0xFF) as u8
                } else {
                    ch.read_low_next = true;
                    ch.latched = false;
                    ((count >> 8) & 0xFF) as u8
                }
            }
            0x61 => {
                // Bit 4 toggles (~15 us DRAM refresh bit used by older Linux calibration loops).
                self.port61 ^= 0x10;
                if self.channels[2].expired() {
                    self.port61 | 0x20
                } else {
                    self.port61 & !0x20
                }
            }
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pit_channel2_gate_and_out2() {
        let mut pit = Pit8254::new();
        // Set channel 2 mode/access lobyte/hibyte, small reload = 1 tick (~1 us)
        pit.write(0x43, 0xB0);
        pit.write(0x42, 0x01);
        pit.write(0x42, 0x00);
        // Enable gate bit 0 on port 0x61
        pit.write(0x61, 0x01);
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert_ne!(pit.read(0x61) & 0x20, 0);
    }
}
