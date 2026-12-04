use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use stm32_emulator::{
    memory::{CycleEvents, InstructionClock, InterruptLines},
    peripherals::Device,
    snapshot::{self, SnapshotError},
};

use crate::BOARD_CLOCK_HZ;

const CR1: usize = 0;
const SR: usize = 0x10 / 4;
const EGR: usize = 0x14 / 4;
const CNT: usize = 0x24 / 4;
const PSC: usize = 0x28 / 4;
const ARR: usize = 0x2c / 4;
const CCR1: usize = 0x34 / 4;
const CCR4: usize = CCR1 + 3;
const CR2: usize = 1;
const SMCR: usize = 2;
const DIER: usize = 3;
const UPDATE_FLAG: u32 = 1;
const COMPARE_FLAGS: u32 = 0x1e;
const CLOCKED_STATE: &[u8] = b"TIM2";

#[derive(Clone)]
pub struct Timer {
    clock: InstructionClock,
    registers: Arc<Mutex<Registers>>,
    wide: bool,
    apb2: bool,
    gate_master: Option<Arc<Mutex<Registers>>>,
    interrupt: TimerInterrupt,
}

#[derive(Clone)]
pub struct TimerInterrupt {
    events: CycleEvents,
    lines: InterruptLines,
    irq: u8,
    compare_irq: u8,
}

impl TimerInterrupt {
    pub fn new(events: CycleEvents, lines: InterruptLines, irq: u8, compare_irq: u8) -> Self {
        Self {
            events,
            lines,
            irq,
            compare_irq,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Registers {
    values: [u32; 32],
    at: u64,
    phase: u64,
    prescaler: u32,
    period: u32,
    high_ticks: [u64; 4],
    #[serde(skip)]
    input_clock: InputClock,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct InputClock {
    hz: u32,
    remainder: u32,
    denominator: u32,
}

impl Default for InputClock {
    fn default() -> Self {
        Self {
            hz: BOARD_CLOCK_HZ,
            remainder: 0,
            denominator: BOARD_CLOCK_HZ,
        }
    }
}

impl InputClock {
    fn fraction(self, source_hz: u32) -> u64 {
        if self.denominator == source_hz {
            // `remainder * source_hz / source_hz`.
            return u64::from(self.remainder);
        }
        u64::from(self.remainder) * u64::from(source_hz) / u64::from(self.denominator)
    }

    fn advance(&mut self, elapsed: u64, source_hz: u32) -> u64 {
        if self.hz == source_hz && self.remainder == 0 {
            return elapsed;
        }
        let fraction = self.fraction(source_hz);
        // The same arithmetic in 64 bits while it cannot overflow, which
        // covers any interval between two accesses in practice.
        if let Some(sum) = elapsed
            .checked_mul(u64::from(self.hz))
            .and_then(|product| product.checked_add(fraction))
        {
            let denominator = u64::from(source_hz);
            self.remainder = (sum % denominator) as u32;
            self.denominator = source_hz;
            return sum / denominator;
        }
        let sum = u128::from(elapsed) * u128::from(self.hz) + u128::from(fraction);
        let denominator = u128::from(source_hz);
        self.remainder = (sum % denominator) as u32;
        self.denominator = source_hz;
        u64::try_from(sum / denominator).unwrap_or(u64::MAX)
    }

    fn source_ticks_for(self, ticks: u64, source_hz: u32) -> u64 {
        let scaled = (u128::from(ticks) * u128::from(source_hz))
            .saturating_sub(u128::from(self.fraction(source_hz)));
        u64::try_from(scaled.div_ceil(u128::from(self.hz))).unwrap_or(u64::MAX)
    }
}

impl Timer {
    pub fn new(clock: InstructionClock, wide: bool, apb2: bool, interrupt: TimerInterrupt) -> Self {
        Self {
            clock,
            wide,
            apb2,
            registers: Arc::new(Mutex::new(Registers::new(wide))),
            gate_master: None,
            interrupt,
        }
    }

    pub fn with_gate_master(mut self, master: &Self) -> Self {
        self.gate_master = Some(master.registers.clone());
        self
    }

    fn source(&self, regs: &Registers) -> (u64, u32, Option<bool>) {
        let now = self.clock.ticks();
        if regs.values[SMCR] & 0x77 == 5
            && let Some(master) = &self.gate_master
        {
            let mut master = master.lock().unwrap();
            master.advance(now, BOARD_CLOCK_HZ);
            let output = ((master.values[CR2] >> 4) & 7) as usize;
            if output >= 4 {
                let output = output - 4;
                return (
                    master.high_ticks[output],
                    master.input_clock.hz,
                    Some(master.values[CR1] & 1 != 0 && master.output_high(output)),
                );
            }
        }
        (now, BOARD_CLOCK_HZ, None)
    }

    pub fn set_bus_clocks(timers: &[Self], frequencies: [u32; 2]) {
        if frequencies.contains(&0)
            || timers.iter().all(|timer| {
                timer.registers.lock().unwrap().input_clock.hz
                    == frequencies[usize::from(timer.apb2)]
            })
        {
            return;
        }
        // Bring the gate master and its consumers to the switch using the old rates.
        for timer in timers {
            let mut regs = timer.registers.lock().unwrap();
            let (now, source_hz, _) = timer.source(&regs);
            regs.advance(now, source_hz);
        }
        for timer in timers {
            timer.registers.lock().unwrap().input_clock.hz = frequencies[usize::from(timer.apb2)];
            timer.interrupt.events.schedule(timer.clock.ticks());
        }
    }

    pub fn duty(&self, channel: usize, advanced: bool) -> f32 {
        let mut regs = self.registers.lock().unwrap();
        let (now, source_hz, gate) = self.source(&regs);
        regs.advance(now, source_hz);
        let enable = regs.values[0x20 / 4] >> (channel * 4);
        if enable & 1 == 0 || (advanced && regs.values[0x44 / 4] & 0x8000 == 0) {
            return 0.0;
        }
        let duty = match regs.mode(channel) {
            4 => 0.0,
            5 => 1.0,
            mode @ (6 | 7) if regs.values[CR1] & 1 != 0 => {
                let period = u64::from(regs.period) + 1;
                let compare = regs.compare(channel).min(period);
                let fast =
                    (u64::from(regs.prescaler) + 1) * period < u64::from(regs.input_clock.hz) / 30;
                if fast && gate != Some(false) {
                    let ratio = compare as f32 / period as f32;
                    if mode == 6 { ratio } else { 1.0 - ratio }
                } else {
                    f32::from(u8::from(regs.output_high(channel)))
                }
            }
            _ => return 0.0,
        };
        if enable & 2 == 0 { duty } else { 1.0 - duty }
    }
}

impl Registers {
    fn new(wide: bool) -> Self {
        let max = if wide { u32::MAX } else { 0xffff };
        let mut values = [0; 32];
        values[ARR] = max;
        Self {
            values,
            at: 0,
            phase: 0,
            prescaler: 0,
            period: max,
            high_ticks: [0; 4],
            input_clock: InputClock::default(),
        }
    }

    fn mode(&self, channel: usize) -> u32 {
        self.values[0x18 / 4 + channel / 2] >> (4 + (channel % 2) * 8) & 7
    }

    fn compare(&self, channel: usize) -> u64 {
        u64::from(self.values[CCR1 + channel])
    }

    fn increments_to_compare(&self, channel: usize) -> u64 {
        let period = u64::from(self.period) + 1;
        let count = u64::from(self.values[CNT]).min(period - 1);
        let compare = self.compare(channel);
        let down = self.values[CR1] & 16 != 0;
        if compare >= period {
            return if down { count + 1 } else { period - count };
        }
        let distance = if down {
            count + period - compare
        } else {
            compare + period - count
        } % period;
        if distance == 0 { period } else { distance }
    }

    fn output_high(&self, channel: usize) -> bool {
        let below = u64::from(self.values[CNT]) < self.compare(channel);
        match self.mode(channel) {
            5 => true,
            6 => below,
            7 => !below,
            _ => false,
        }
    }

    fn ticks_to_update(&self) -> u64 {
        let count = self.values[CNT].min(self.period);
        let remaining = if self.values[CR1] & 16 == 0 {
            self.period - count
        } else {
            count
        };
        ((u64::from(remaining) + 1) * (u64::from(self.prescaler) + 1)).saturating_sub(self.phase)
    }

    fn ticks_to_gate_high(&self, high_ticks: u64) -> Option<u64> {
        if self.values[CR1] & 1 == 0 || self.values[CR1] & 16 != 0 {
            return None;
        }
        let channel = (((self.values[CR2] >> 4) & 7) as usize).checked_sub(4)?;
        let period = u64::from(self.period) + 1;
        let compare = self.compare(channel).min(period);
        let next_update = (self.values[PSC] != self.prescaler
            || self.values[ARR] != self.period
            || self.values[CR1] & (1 << 3) != 0)
            .then(|| self.ticks_to_update());
        let (start, end) = match self.mode(channel) {
            5 => (0, period),
            6 => (0, compare),
            7 => (compare, period),
            _ => return None,
        };
        let width = end - start;
        if width == 0 {
            return next_update;
        }
        let divider = u64::from(self.prescaler) + 1;
        let needed = high_ticks.div_ceil(divider);
        let count = u64::from(self.values[CNT]).min(period - 1);
        let first = start.max(count);
        let remaining = end.saturating_sub(first);
        let increments = if needed <= remaining {
            first - count + needed
        } else {
            let after_wrap = needed - remaining - 1;
            (period - count + start)
                .saturating_add((after_wrap / width).saturating_mul(period))
                .saturating_add(after_wrap % width + 1)
        };
        let ticks = increments
            .saturating_mul(divider)
            .saturating_sub(self.phase);
        Some(ticks.min(next_update.unwrap_or(u64::MAX)))
    }

    fn advance(&mut self, now: u64, source_hz: u32) {
        let elapsed = now.saturating_sub(self.at);
        self.at = now;
        if self.values[CR1] & 1 == 0 {
            return;
        }
        let divider = u64::from(self.prescaler) + 1;
        let total = self
            .input_clock
            .advance(elapsed, source_hz)
            .saturating_add(self.phase);
        let increments = total / divider;
        self.phase = total % divider;
        for channel in 0..4 {
            let capture = self.values[0x18 / 4 + channel / 2] >> ((channel % 2) * 8) & 3;
            if capture == 0 && increments >= self.increments_to_compare(channel) {
                self.values[SR] |= 2 << channel;
            }
        }
        let period = u64::from(self.period) + 1;
        let down = self.values[CR1] & (1 << 4) != 0;
        let count = u64::from(self.values[CNT]).min(period - 1);
        let count = if down { period - 1 - count } else { count };
        let next = count.saturating_add(increments);
        if !down && self.values[CR2] >> 4 & 7 >= 4 {
            let output = ((self.values[CR2] >> 4) & 7) as usize - 4;
            let compare = self.compare(output).min(period);
            let below =
                (next / period) * compare + (next % period).min(compare) - count.min(compare);
            let high = match self.mode(output) {
                5 => increments,
                6 => below,
                7 => increments - below,
                _ => 0,
            };
            self.high_ticks[output] =
                self.high_ticks[output].saturating_add(high.saturating_mul(divider));
        }
        if next >= period {
            if self.values[CR1] & 2 == 0 {
                self.values[SR] |= 1;
            }
            self.prescaler = self.values[PSC];
            self.period = self.values[ARR];
            if self.values[CR1] & (1 << 3) != 0 {
                self.values[CR1] &= !1;
            }
        }
        let next = next % period;
        self.values[CNT] = if down {
            (period - 1 - next) as u32
        } else {
            next as u32
        };
    }
}

impl Device for Timer {
    fn service_cycle_events(&self) {
        let mut regs = self.registers.lock().unwrap();
        let enabled = regs.values[DIER] & (UPDATE_FLAG | COMPARE_FLAGS);
        let timing = (enabled != 0 && regs.values[CR1] & 1 != 0).then(|| {
            let (now, source_hz, gated) = self.source(&regs);
            regs.advance(now, source_hz);
            (source_hz, gated)
        });
        let pending = enabled & regs.values[SR];
        let update = pending & UPDATE_FLAG != 0;
        let compare = pending & COMPARE_FLAGS != 0;
        self.interrupt.lines.set_level(
            self.interrupt.irq,
            update || (compare && self.interrupt.irq == self.interrupt.compare_irq),
        );
        if self.interrupt.irq != self.interrupt.compare_irq {
            self.interrupt
                .lines
                .set_level(self.interrupt.compare_irq, compare);
        }
        let Some((source_hz, gated)) = timing else {
            return;
        };
        if regs.values[CR1] & 1 == 0 {
            return;
        }
        let waiting = enabled & !regs.values[SR];
        let mut ticks = if waiting & UPDATE_FLAG != 0 && regs.values[CR1] & 2 == 0 {
            regs.ticks_to_update()
        } else {
            u64::MAX
        };
        for channel in 0..4 {
            let capture = regs.values[0x18 / 4 + channel / 2] >> ((channel % 2) * 8) & 3;
            if waiting & (2 << channel) != 0 && capture == 0 {
                let compare_ticks = regs
                    .increments_to_compare(channel)
                    .saturating_mul(u64::from(regs.prescaler) + 1)
                    .saturating_sub(regs.phase);
                ticks = ticks.min(compare_ticks).min(regs.ticks_to_update());
            }
        }
        if ticks == u64::MAX {
            return;
        }
        let source_ticks = regs.input_clock.source_ticks_for(ticks, source_hz);
        let deadline = if gated.is_some() {
            self.gate_master.as_ref().and_then(|master| {
                let master = master.lock().unwrap();
                master
                    .ticks_to_gate_high(source_ticks)
                    .map(|ticks| master.input_clock.source_ticks_for(ticks, BOARD_CLOCK_HZ))
            })
        } else {
            Some(source_ticks)
        };
        if let Some(ticks) = deadline {
            self.interrupt
                .events
                .schedule(self.clock.ticks().saturating_add(ticks.max(1)));
        }
    }

    fn save_state(&self) -> Result<Vec<u8>, SnapshotError> {
        let regs = self.registers.lock().unwrap();
        let mut bytes = CLOCKED_STATE.to_vec();
        bytes.extend(snapshot::encode(&(&*regs, regs.input_clock))?);
        Ok(bytes)
    }

    fn restore_state(&mut self, bytes: &[u8]) -> Result<(), SnapshotError> {
        let state: Registers = if let Some(payload) = bytes.strip_prefix(CLOCKED_STATE) {
            let (mut regs, clock): (Registers, InputClock) = snapshot::decode(payload)?;
            if clock.hz == 0 || clock.denominator == 0 || clock.remainder >= clock.denominator {
                return Err(SnapshotError("invalid timer clock".into()));
            }
            regs.input_clock = clock;
            regs
        } else {
            snapshot::decode(bytes)?
        };
        if state.prescaler > 0xffff {
            return Err(SnapshotError("invalid timer prescaler".into()));
        }
        *self.registers.lock().unwrap() = state;
        Ok(())
    }

    fn read(&self, offset: u32) -> u32 {
        let _sample = stm32_emulator::perf::scope(stm32_emulator::perf::Area::Timer);
        let mut regs = self.registers.lock().unwrap();
        let (now, source_hz, _) = self.source(&regs);
        regs.advance(now, source_hz);
        if offset == 0x14 {
            return 0;
        }
        regs.values.get(offset as usize / 4).copied().unwrap_or(0)
    }

    fn write(&mut self, offset: u32, value: u32, mask: u32) {
        let _sample = stm32_emulator::perf::scope(stm32_emulator::perf::Area::Timer);
        let mut regs = self.registers.lock().unwrap();
        let (now, source_hz, _) = self.source(&regs);
        regs.advance(now, source_hz);
        let index = offset as usize / 4;
        let Some(register) = regs.values.get_mut(index) else {
            return;
        };
        let merged = (*register & !mask) | (value & mask);
        match index {
            SR => *register &= !mask | value,
            EGR if value & mask & 1 != 0 => {
                regs.prescaler = regs.values[PSC];
                regs.period = regs.values[ARR];
                regs.values[CNT] = if regs.values[CR1] & 16 == 0 {
                    0
                } else {
                    regs.period
                };
                regs.phase = 0;
                if regs.values[CR1] & 6 == 0 {
                    regs.values[SR] |= 1;
                }
            }
            EGR => {}
            SMCR => {
                *register = merged;
                regs.at = self.source(&regs).0;
            }
            PSC => *register = merged & 0xffff,
            CNT | ARR | CCR1..=CCR4 => {
                *register = if self.wide { merged } else { merged & 0xffff };
                if index == ARR && regs.values[CR1] & 128 == 0 {
                    regs.period = regs.values[ARR];
                }
            }
            _ => *register = merged,
        }
        self.interrupt.events.schedule(self.clock.ticks());
    }

    fn reset(&mut self) {
        *self.registers.lock().unwrap() = Registers::new(self.wide);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `InputClock::advance` must equal the plain 128-bit formula, including
    /// intervals around the 64-bit fast path's overflow limit.
    #[test]
    fn input_clock_advance_matches_wide_arithmetic() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for round in 0..20_000 {
            let hz = 1 + (next() % 600_000_000) as u32;
            let source_hz = 1 + (next() % 600_000_000) as u32;
            let denominator = if round % 3 == 0 {
                source_hz
            } else {
                1 + (next() % 600_000_000) as u32
            };
            let remainder = (next() % u64::from(denominator)) as u32;
            let elapsed = match round % 4 {
                0 => next() % 1_000,
                1 => next() % 100_000_000,
                // Near where `elapsed * hz` stops fitting in 64 bits.
                2 => (u64::MAX / u64::from(hz))
                    .wrapping_add(next() % 5)
                    .wrapping_sub(2),
                _ => next(),
            };
            let mut clock = InputClock {
                hz,
                remainder,
                denominator,
            };
            let fraction = u128::from(remainder) * u128::from(source_hz) / u128::from(denominator);
            let sum = u128::from(elapsed) * u128::from(hz) + fraction;
            let expected = if hz == source_hz && remainder == 0 {
                (elapsed, remainder, denominator)
            } else {
                (
                    u64::try_from(sum / u128::from(source_hz)).unwrap_or(u64::MAX),
                    (sum % u128::from(source_hz)) as u32,
                    source_hz,
                )
            };
            let ticks = clock.advance(elapsed, source_hz);
            assert_eq!(
                (ticks, clock.remainder, clock.denominator),
                expected,
                "hz {hz} source {source_hz} remainder {remainder}/{denominator} elapsed {elapsed}"
            );
        }
    }

    #[test]
    fn compare_flags_follow_each_channel_across_wraps_in_both_directions() {
        for channel in 0..4 {
            for (count, compare, down, distance) in [
                (3, 5, false, 2),
                (5, 5, false, 10),
                (8, 2, false, 4),
                (8, 5, true, 3),
                (2, 8, true, 4),
                (8, 99, false, 2),
                (2, 99, true, 3),
            ] {
                let mut regs = Registers::new(false);
                regs.values[CR1] = 3 | if down { 16 } else { 0 }; // Compare still runs with UDIS.
                regs.values[ARR] = 9;
                regs.period = 9;
                regs.values[CNT] = count;
                regs.values[CCR1 + channel] = compare;
                regs.advance(distance - 1, BOARD_CLOCK_HZ);
                assert_eq!(regs.values[SR] & (2 << channel), 0);
                regs.advance(distance, BOARD_CLOCK_HZ);
                assert_ne!(regs.values[SR] & (2 << channel), 0);
                assert_eq!(regs.values[SR] & UPDATE_FLAG, 0);
            }
            let mut regs = Registers::new(false);
            regs.values[CR1] = 1;
            regs.values[CCR1 + channel] = 5;
            regs.values[0x18 / 4 + channel / 2] = 1 << ((channel % 2) * 8); // Input capture.
            regs.advance(10, BOARD_CLOCK_HZ);
            assert_eq!(regs.values[SR] & (2 << channel), 0);
        }
    }
}
