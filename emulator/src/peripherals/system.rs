use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
};

use crate::snapshot::{self, SnapshotError};
use crate::{
    memory::{CycleEvents, Width},
    profiles::CpuType,
};
use serde::{Deserialize, Serialize};

use super::Device;

pub(crate) const BASE: u32 = 0xe000_e000;
pub(crate) const SIZE: u32 = 0x1000;
const PENDSV_SET: u32 = 1 << 28;
const PENDSV_CLEAR: u32 = 1 << 27;
const ACTIVE_EXCEPTION: u32 = 0x1ff;
const NMI_SET: u32 = 1 << 31;
const CLOCKED_STATE: &[u8] = b"SYST2";
const LEVEL_STATE: &[u8] = b"SYST3";
const DWT_STATE: &[u8] = b"DWT2";
const TRACE_ENABLE: u32 = 1 << 24;

/// Cortex-M system control, NVIC and SysTick. MPU state is readable configuration.
#[derive(Clone)]
pub(crate) struct System {
    cpu: CpuType,
    vector_base: u32,
    cycles: Arc<AtomicU64>,
    state: Arc<Mutex<Registers>>,
    cycle_events: CycleEvents,
    reset_requested: Arc<AtomicBool>,
    /// `FPU_ENABLED` and `AUTOMATIC_FP_CONTEXT` from CPACR and FPCCR, so
    /// floating-point instructions need not lock the registers.
    fp: Arc<AtomicU8>,
    retire_scale: Arc<AtomicU64>,
}

const FPU_ENABLED: u8 = 1;
const AUTOMATIC_FP_CONTEXT: u8 = 2;

/// Board ticks per core cycle at equal clocks, in 32.32 fixed point.
pub(crate) const UNIT_SCALE: u64 = 1 << 32;

#[derive(Serialize, Deserialize)]
struct Registers {
    #[serde(with = "snapshot::array")]
    scb: [u32; 39],
    mpu_ctrl: u32,
    mpu_region: usize,
    mpu: [[u32; 2]; 16],
    systick: SysTick,
    #[serde(skip)]
    systick_clock: SysTickClock,
    enabled: [u32; 8],
    pending: [u32; 8],
    #[serde(skip)]
    asserted: [u32; 8],
    #[serde(with = "snapshot::array")]
    priority: [u32; 60],
    demcr: u32,
    #[serde(skip)]
    dwt: DwtCounter,
    fpccr: u32,
    fpdscr: u32,
    event: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct DwtCounter {
    control: u32,
    value: u32,
    origin: u64,
    legacy_board_origin: bool,
}

#[derive(Serialize, Deserialize)]
struct SysTick {
    control: u32,
    reload: u32,
    current: u32,
    origin: u64,
    overflow: bool,
    pending: bool,
}

/// Convert the board's monotonic ticks to the clock feeding SysTick.
#[derive(Clone, Copy, Serialize, Deserialize)]
struct SysTickClock {
    board_origin: u64,
    core_origin: u64,
    fraction: u64,
    board_hz: u32,
    core_hz: u32,
}

impl Default for SysTickClock {
    fn default() -> Self {
        Self {
            board_origin: 0,
            core_origin: 0,
            fraction: 0,
            board_hz: 1,
            core_hz: 1,
        }
    }
}

impl SysTickClock {
    fn elapsed_scaled(self, now: u64) -> u128 {
        u128::from(now.saturating_sub(self.board_origin)) * u128::from(self.core_hz)
            + u128::from(self.fraction)
    }

    fn now(self, now: u64) -> u64 {
        let elapsed = self.elapsed_scaled(now) / u128::from(self.board_hz);
        self.core_origin
            .saturating_add(u64::try_from(elapsed).unwrap_or(u64::MAX))
    }

    fn board_deadline(self, core_deadline: u64) -> u64 {
        if core_deadline == u64::MAX {
            return u64::MAX;
        }
        let scaled =
            u128::from(core_deadline.saturating_sub(self.core_origin)) * u128::from(self.board_hz);
        let elapsed = scaled
            .saturating_sub(u128::from(self.fraction))
            .div_ceil(u128::from(self.core_hz));
        self.board_origin
            .saturating_add(u64::try_from(elapsed).unwrap_or(u64::MAX))
    }
}

impl Registers {
    fn new(vector_base: u32) -> Self {
        let mut scb = [0; 39];
        scb[2] = vector_base;
        scb[5] = 1 << 9;
        Self {
            scb,
            mpu_ctrl: 0,
            mpu_region: 0,
            mpu: [[0; 2]; 16],
            systick: SysTick {
                control: 0,
                reload: 0,
                current: 0,
                origin: 0,
                overflow: false,
                pending: false,
            },
            systick_clock: SysTickClock::default(),
            enabled: [0; 8],
            pending: [0; 8],
            asserted: [0; 8],
            priority: [0; 60],
            demcr: 0,
            dwt: DwtCounter::default(),
            fpccr: 0xc000_0000,
            fpdscr: 0,
            event: false,
        }
    }

    fn update_systick(&mut self, now: u64) {
        self.systick.update(self.systick_clock.now(now));
    }

    fn systick_deadline(&self) -> u64 {
        self.systick_clock
            .board_deadline(self.systick.interrupt_deadline())
    }

    fn dwt_counter(&self, now: u64) -> u32 {
        if self.demcr & TRACE_ENABLE == 0 || self.dwt.control & 1 == 0 {
            return self.dwt.value;
        }
        let time = if self.dwt.legacy_board_origin {
            now
        } else {
            self.systick_clock.now(now)
        };
        self.dwt
            .value
            .wrapping_add(time.saturating_sub(self.dwt.origin) as u32)
    }

    fn latch_dwt_counter(&mut self, now: u64) {
        self.dwt.value = self.dwt_counter(now);
        self.dwt.origin = self.systick_clock.now(now);
        self.dwt.legacy_board_origin = false;
    }
}

impl SysTick {
    fn interrupt_deadline(&self) -> u64 {
        if self.control & 3 != 3 || (self.current == 0 && self.reload == 0) {
            return u64::MAX;
        }
        let divider = if self.control & 4 != 0 { 1 } else { 8 };
        let ticks = if self.current == 0 {
            u64::from(self.reload) + 1
        } else {
            u64::from(self.current)
        };
        self.origin.saturating_add(ticks * divider)
    }

    fn update(&mut self, total: u64) {
        let divider = if self.control & 4 != 0 { 1 } else { 8 };
        let mut ticks = total.saturating_sub(self.origin) / divider;
        self.origin = if self.control & 1 == 0 {
            total
        } else {
            self.origin + ticks * divider
        };
        if self.control & 1 == 0 || ticks == 0 {
            return;
        }
        if self.current != 0 {
            if ticks < u64::from(self.current) {
                self.current -= ticks as u32;
                return;
            }
            ticks -= u64::from(self.current);
            self.current = 0;
            self.overflow = true;
            self.pending |= self.control & 2 != 0;
        }
        let period = u64::from(self.reload) + 1;
        if ticks >= period && self.reload != 0 {
            self.overflow = true;
            self.pending |= self.control & 2 != 0;
        }
        let remainder = ticks % period;
        if remainder != 0 {
            self.current = (period - remainder) as u32;
        }
    }
}

impl System {
    pub(crate) fn new(
        cpu: CpuType,
        vector_base: u32,
        cycles: Arc<AtomicU64>,
        cycle_events: CycleEvents,
    ) -> Self {
        let system = Self {
            cpu,
            vector_base,
            cycles,
            state: Arc::new(Mutex::new(Registers::new(vector_base))),
            cycle_events,
            reset_requested: Arc::new(AtomicBool::new(false)),
            fp: Arc::new(AtomicU8::new(0)),
            retire_scale: Arc::new(AtomicU64::new(UNIT_SCALE)),
        };
        system.publish_fp(&system.state.lock().unwrap());
        system
    }

    /// Mirror the floating-point control bits after `state` changed them.
    fn publish_fp(&self, state: &Registers) {
        let mut bits = 0;
        if state.scb[0x88 / 4] & 0x00f0_0000 == 0x00f0_0000 {
            bits |= FPU_ENABLED;
        }
        if state.fpccr & (1 << 31) != 0 {
            bits |= AUTOMATIC_FP_CONTEXT;
        }
        self.fp.store(bits, Ordering::Relaxed);
    }

    /// Board ticks per core cycle (32.32 fixed point), following the core
    /// clock the board reports through `set_systick_clock`.
    pub(crate) fn retire_scale(&self) -> Arc<AtomicU64> {
        self.retire_scale.clone()
    }

    pub(crate) fn reset_pending(&self) -> bool {
        self.reset_requested.load(Ordering::Relaxed)
    }

    pub(crate) fn take_reset_request(&self) -> bool {
        if !self.reset_requested.load(Ordering::Relaxed) {
            return false;
        }
        self.state.lock().unwrap().scb[3] &= !(1 << 2);
        self.reset_requested.store(false, Ordering::Relaxed);
        true
    }

    pub(crate) fn set_systick_clock(&self, board_hz: u32, core_hz: u32) {
        if board_hz == 0 || core_hz == 0 {
            return;
        }
        self.retire_scale.store(
            (u64::from(board_hz) << 32).div_ceil(u64::from(core_hz)),
            Ordering::Relaxed,
        );
        let mut state = self.state.lock().unwrap();
        let old = state.systick_clock;
        if (old.board_hz == board_hz && old.core_hz == core_hz)
            || (old.board_hz == old.core_hz && board_hz == core_hz)
        {
            return;
        }
        let now = self.cycles.load(Ordering::Relaxed);
        if state.dwt.legacy_board_origin {
            state.latch_dwt_counter(now);
        }
        let core_now = old.now(now);
        state.systick.update(core_now);
        let fraction = old.elapsed_scaled(now) % u128::from(old.board_hz);
        state.systick_clock = SysTickClock {
            board_origin: now,
            core_origin: core_now,
            fraction: (fraction * u128::from(board_hz) / u128::from(old.board_hz)) as u64,
            board_hz,
            core_hz,
        };
        self.update_interrupt_check(&state);
    }

    fn update_interrupt_check(&self, state: &Registers) {
        let pending = state.systick.pending
            || state.scb[1] & (NMI_SET | PENDSV_SET) != 0
            || state
                .enabled
                .iter()
                .zip(state.pending)
                .any(|(enabled, pending)| enabled & pending != 0);
        let deadline = if pending { 0 } else { state.systick_deadline() };
        self.cycle_events.interrupt_check.store(
            deadline.min(self.cycle_events.deadline()),
            Ordering::Release,
        );
    }

    pub(crate) fn ticks(&self) -> u64 {
        self.cycles.load(Ordering::Relaxed)
    }

    pub(crate) fn pending_exception_at(
        &self,
        basepri: u8,
        current: u16,
        now: u64,
    ) -> Option<(u32, u16)> {
        // SysTick count and COUNTFLAG also catch up on MMIO access. Until its
        // next interrupt deadline, only a newly pending interrupt needs a scan.
        let deadline = self.cycle_events.interrupt_check.load(Ordering::Acquire);
        if now < deadline {
            return None;
        }
        let mut state = self.state.lock().unwrap();
        if now >= state.systick_deadline() {
            state.update_systick(now);
        }
        if state.scb[1] & NMI_SET != 0 {
            return (current != 2).then_some((state.scb[2], 2));
        }
        let mut best = state
            .systick
            .pending
            .then_some(((state.scb[8] >> 24) as u8, 15u16));
        if state.scb[1] & PENDSV_SET != 0 {
            let pendsv = ((state.scb[8] >> 16) as u8, 14);
            best = Some(best.map_or(pendsv, |other| pendsv.min(other)));
        }
        for (word, (&enabled, &pending)) in
            state.enabled.iter().zip(state.pending.iter()).enumerate()
        {
            let mut active = enabled & pending;
            while active != 0 {
                let bit = active.trailing_zeros() as usize;
                let irq = word * 32 + bit;
                active &= active - 1;
                if irq >= 240 {
                    continue;
                }
                let priority = (state.priority[irq / 4] >> ((irq % 4) * 8)) as u8;
                let candidate = (priority, 16 + irq as u16);
                if best.is_none_or(|best| candidate < best) {
                    best = Some(candidate);
                }
            }
        }
        if best.is_none() {
            self.cycle_events.interrupt_check.store(
                state.systick_deadline().min(self.cycle_events.deadline()),
                Ordering::Release,
            );
        }
        let current_priority = match current {
            0 => None,
            11 => Some((state.scb[7] >> 24) as u8),
            14 => Some((state.scb[8] >> 16) as u8),
            15 => Some((state.scb[8] >> 24) as u8),
            16..=255 => {
                let irq = usize::from(current - 16);
                Some((state.priority[irq / 4] >> ((irq % 4) * 8)) as u8)
            }
            _ => Some(0),
        };
        best.filter(|(priority, _)| {
            (basepri == 0 || *priority < basepri)
                && current_priority.is_none_or(|active| *priority < active)
        })
        .map(|(_, number)| (state.scb[2], number))
    }

    pub(crate) fn ack_exception(&self, number: u16) {
        let mut state = self.state.lock().unwrap();
        state.scb[1] = (state.scb[1] & !ACTIVE_EXCEPTION) | u32::from(number);
        if number == 2 {
            state.scb[1] &= !NMI_SET;
        } else if number == 15 {
            state.systick.pending = false;
        } else if number == 14 {
            state.scb[1] &= !PENDSV_SET;
        } else if number >= 16 {
            let irq = usize::from(number - 16);
            state.pending[irq / 32] &= !(1 << (irq % 32));
        }
        self.update_interrupt_check(&state);
    }

    pub(crate) fn set_active_exception(&self, number: u16) {
        let mut state = self.state.lock().unwrap();
        let previous = state.scb[1] & ACTIVE_EXCEPTION;
        state.scb[1] = (state.scb[1] & !ACTIVE_EXCEPTION) | u32::from(number);
        if (16..256).contains(&previous) && previous != u32::from(number) {
            let irq = (previous - 16) as usize;
            let bit = 1 << (irq % 32);
            if state.asserted[irq / 32] & bit != 0 {
                state.pending[irq / 32] |= bit;
                self.update_interrupt_check(&state);
            }
        }
    }

    pub(crate) fn vector_base(&self) -> u32 {
        self.state.lock().unwrap().scb[2]
    }

    pub(crate) fn set_reset_vector_base(&self, address: u32) {
        self.state.lock().unwrap().scb[2] = address;
    }

    /// The MPU registers.
    pub(crate) fn mpu(&self) -> crate::memory::Mpu {
        let state = self.state.lock().unwrap();
        crate::memory::Mpu {
            ctrl: state.mpu_ctrl,
            regions: state.mpu,
        }
    }

    pub(crate) fn undefined_instruction_exception(
        &self,
        active: u16,
        exception_masks: u32,
        basepri: u8,
    ) -> u16 {
        if self.cpu == CpuType::CortexM0 {
            return 3;
        }
        let mut state = self.state.lock().unwrap();
        state.scb[0x28 / 4] |= 1 << 16; // CFSR.UNDEFINSTR
        Self::configurable_fault(&mut state, 6, active, exception_masks, basepri)
    }

    /// Record an MPU violation: a data access at `address`, or an
    /// instruction fetch. Returns MemManage, or HardFault when MemManage is
    /// disabled or cannot preempt.
    pub(crate) fn mem_manage_exception(
        &self,
        active: u16,
        exception_masks: u32,
        basepri: u8,
        address: Option<u32>,
    ) -> u16 {
        let mut state = self.state.lock().unwrap();
        match address {
            Some(address) => {
                state.scb[0x28 / 4] |= (1 << 7) | (1 << 1); // MMARVALID, DACCVIOL
                state.scb[0x34 / 4] = address; // MMFAR
            }
            None => state.scb[0x28 / 4] |= 1, // IACCVIOL
        }
        Self::configurable_fault(&mut state, 4, active, exception_masks, basepri)
    }

    /// MemManage (4) or UsageFault (6) if enabled in SHCSR and able to
    /// preempt; otherwise escalate to HardFault.
    fn configurable_fault(
        state: &mut Registers,
        number: u16,
        active: u16,
        exception_masks: u32,
        basepri: u8,
    ) -> u16 {
        let priority = (state.scb[6] >> ((number - 4) * 8)) as u8;
        // SHCSR.MEMFAULTENA (16) and USGFAULTENA (18).
        if Self::can_preempt(state, priority, active, exception_masks, basepri)
            && state.scb[0x24 / 4] & (1 << (number + 12)) != 0
        {
            return number;
        }
        state.scb[0x2c / 4] |= 1 << 30; // HFSR.FORCED
        3
    }

    /// Whether a synchronous exception of `priority` preempts the current
    /// execution priority.
    fn can_preempt(
        state: &Registers,
        priority: u8,
        active: u16,
        exception_masks: u32,
        basepri: u8,
    ) -> bool {
        let preempts = match active {
            0 => true,
            4..=6 => priority < (state.scb[6] >> ((active - 4) * 8)) as u8,
            11 => priority < (state.scb[7] >> 24) as u8,
            14 => priority < (state.scb[8] >> 16) as u8,
            15 => priority < (state.scb[8] >> 24) as u8,
            16..=255 => {
                let irq = usize::from(active - 16);
                priority < (state.priority[irq / 4] >> ((irq % 4) * 8)) as u8
            }
            _ => false,
        };
        exception_masks == 0 && (basepri == 0 || priority < basepri) && preempts
    }

    /// The exception an SVC instruction takes: SVCall when its priority
    /// preempts the current execution priority, else HardFault (with
    /// HFSR.FORCED), as for any synchronous exception that cannot be taken.
    pub(crate) fn supervisor_call_exception(
        &self,
        active: u16,
        exception_masks: u32,
        basepri: u8,
    ) -> u16 {
        let mut state = self.state.lock().unwrap();
        let priority = (state.scb[7] >> 24) as u8; // SHPR2.PRI_11
        if Self::can_preempt(&state, priority, active, exception_masks, basepri) {
            return 11;
        }
        state.scb[0x2c / 4] |= 1 << 30; // HFSR.FORCED
        3
    }

    pub(crate) fn event(&self) {
        self.state.lock().unwrap().event = true;
    }

    pub(crate) fn take_event(&self) -> bool {
        std::mem::take(&mut self.state.lock().unwrap().event)
    }

    pub(crate) fn advance_sleep(&mut self, idle_ticks: u64, pace_deadline: Option<u64>) {
        let mut state = self.state.lock().unwrap();
        let now = self.cycles.load(Ordering::Relaxed);
        state.update_systick(now);
        let deadline = state.systick_deadline().min(self.cycle_events.deadline());
        let ticks = if deadline != u64::MAX {
            deadline.saturating_sub(now)
        } else {
            idle_ticks
        };
        // The current tick is due. Stop fast-forwarding at the first tick
        // outside the host pacing budget, leaving guest deadlines intact.
        let due_ticks =
            pace_deadline.map_or(u64::MAX, |due| due.wrapping_sub(now).saturating_add(1));
        let advance = ticks.clamp(1, 32_768).min(due_ticks);
        self.cycles
            .store(now.wrapping_add(advance), Ordering::Relaxed);
    }

    /// Spend up to `core_cycles` of a busy-wait at once, stopping at the same
    /// guest deadlines and pacing budget as sleep. Returns core cycles spent.
    pub(crate) fn advance_busy(&mut self, core_cycles: u64, pace_deadline: Option<u64>) -> u64 {
        let mut state = self.state.lock().unwrap();
        let now = self.cycles.load(Ordering::Relaxed);
        state.update_systick(now);
        let clock = state.systick_clock;
        let core_now = clock.now(now);
        let target = clock.board_deadline(core_now.saturating_add(core_cycles));
        let deadline = state.systick_deadline().min(self.cycle_events.deadline());
        let due_ticks =
            pace_deadline.map_or(u64::MAX, |due| due.wrapping_sub(now).saturating_add(1));
        let advance = target
            .saturating_sub(now)
            .min(deadline.saturating_sub(now))
            .min(due_ticks)
            .max(1);
        let end = now.wrapping_add(advance);
        self.cycles.store(end, Ordering::Relaxed);
        (clock.now(end) - core_now).min(core_cycles)
    }

    pub(crate) fn pend_irq(&self, irq: u8) {
        if irq < 240 {
            let mut state = self.state.lock().unwrap();
            state.pending[usize::from(irq) / 32] |= 1 << (irq % 32);
            self.update_interrupt_check(&state);
        }
    }

    pub(crate) fn set_irq_level(&self, irq: u8, high: bool) {
        if irq >= 240 {
            return;
        }
        let mut state = self.state.lock().unwrap();
        let index = usize::from(irq) / 32;
        let bit = 1 << (irq % 32);
        if high {
            if state.asserted[index] & bit == 0 {
                state.asserted[index] |= bit;
                state.pending[index] |= bit;
                self.update_interrupt_check(&state);
            }
        } else {
            state.asserted[index] &= !bit;
        }
    }

    pub(crate) fn fpu_enabled(&self) -> bool {
        self.fp.load(Ordering::Relaxed) & FPU_ENABLED != 0
    }

    pub(crate) fn automatic_fp_context(&self) -> bool {
        self.fp.load(Ordering::Relaxed) & AUTOMATIC_FP_CONTEXT != 0
    }

    fn read_word(&self, offset: u32) -> u32 {
        let mut state = self.state.lock().unwrap();
        match offset {
            0x004 => {
                if self.cpu == CpuType::CortexM7 {
                    7
                } else {
                    0
                }
            }
            0x10 | 0x18 => {
                state.update_systick(self.cycles.load(Ordering::Relaxed));
                self.update_interrupt_check(&state);
                if offset == 0x18 {
                    return state.systick.current;
                }
                let overflow = std::mem::take(&mut state.systick.overflow);
                state.systick.control | (u32::from(overflow) << 16)
            }
            0x14 => state.systick.reload,
            0x1c => 1 << 31, // No calibrated reference clock.
            0x100..=0x11c | 0x180..=0x19c => state.enabled[((offset & 31) / 4) as usize],
            0x200..=0x21c | 0x280..=0x29c => state.pending[((offset & 31) / 4) as usize],
            0x400..=0x4ec => state.priority[((offset - 0x400) / 4) as usize],
            0xd00 => match self.cpu {
                CpuType::CortexM0 => 0x410c_c200,
                CpuType::CortexM7 => 0x411f_c271,
            },
            0xd04 => (u32::from(state.systick.pending) << 26) | state.scb[1],
            0xd0c => 0xfa05_0000 | (state.scb[3] & 0x700),
            0xd08..=0xd8c => state.scb[((offset - 0xd00) / 4) as usize],
            0xd90 if self.cpu == CpuType::CortexM7 => 16 << 8,
            0xd94 => state.mpu_ctrl,
            0xd98 => state.mpu_region as u32,
            0xd9c | 0xda0 => state.mpu[state.mpu_region][usize::from(offset == 0xda0)],
            0xdfc => state.demcr,
            0xf34 if self.cpu == CpuType::CortexM7 => state.fpccr,
            0xf3c if self.cpu == CpuType::CortexM7 => state.fpdscr,
            _ => 0,
        }
    }
}

impl Device for System {
    fn save_state(&self) -> Result<Vec<u8>, SnapshotError> {
        let state = self.state.lock().unwrap();
        let mut bytes = LEVEL_STATE.to_vec();
        bytes.extend(snapshot::encode(&(
            &*state,
            state.systick_clock,
            state.asserted,
        ))?);
        Ok(bytes)
    }

    fn restore_state(&mut self, bytes: &[u8]) -> Result<(), SnapshotError> {
        let (mut restored, clock, asserted): (Registers, SysTickClock, [u32; 8]) =
            if let Some(versioned) = bytes.strip_prefix(LEVEL_STATE) {
                snapshot::decode(versioned)?
            } else if let Some(versioned) = bytes.strip_prefix(CLOCKED_STATE) {
                let (registers, clock) = snapshot::decode(versioned)?;
                (registers, clock, [0; 8])
            } else {
                (snapshot::decode(bytes)?, SysTickClock::default(), [0; 8])
            };
        if clock.core_hz == 0 || clock.board_hz == 0 || clock.fraction >= u64::from(clock.board_hz)
        {
            return Err(SnapshotError("invalid SysTick clock".into()));
        }
        restored.systick_clock = clock;
        restored.asserted = asserted;
        if restored.mpu_region >= restored.mpu.len() {
            return Err(SnapshotError("invalid MPU region selection".into()));
        }
        let mut state = self.state.lock().unwrap();
        // The separately mapped DWT device restores its own snapshot.
        restored.dwt = std::mem::take(&mut state.dwt);
        *state = restored;
        self.reset_requested
            .store(state.scb[3] & (1 << 2) != 0, Ordering::Relaxed);
        self.publish_fp(&state);
        self.update_interrupt_check(&state);
        Ok(())
    }

    fn read(&self, offset: u32) -> u32 {
        self.read_word(offset)
    }

    fn write(&mut self, offset: u32, value: u32, mask: u32) {
        let mut state = self.state.lock().unwrap();
        let merge = |old: u32| (old & !mask) | (value & mask);
        match offset {
            0x100..=0x11c => state.enabled[((offset - 0x100) / 4) as usize] |= value & mask,
            0x180..=0x19c => state.enabled[((offset - 0x180) / 4) as usize] &= !(value & mask),
            0x200..=0x21c => state.pending[((offset - 0x200) / 4) as usize] |= value & mask,
            0x280..=0x29c => {
                let index = ((offset - 0x280) / 4) as usize;
                let active = (state.scb[1] & ACTIVE_EXCEPTION).checked_sub(16);
                let active_mask = active
                    .filter(|irq| *irq as usize / 32 == index)
                    .map_or(0, |irq| 1 << (irq % 32));
                let still_asserted = state.asserted[index] & !active_mask;
                state.pending[index] =
                    (state.pending[index] & !(value & mask)) | (still_asserted & value & mask);
            }
            0x400..=0x4ec => {
                let register = &mut state.priority[((offset - 0x400) / 4) as usize];
                *register = merge(*register)
                    & if self.cpu == CpuType::CortexM7 {
                        0xf0f0_f0f0
                    } else {
                        0xc0c0_c0c0
                    };
            }
            0xf00 if value & mask & 0x1ff < 240 => {
                let irq = (value & mask & 0x1ff) as usize;
                state.pending[irq / 32] |= 1 << (irq % 32);
            }
            0x10 | 0x14 | 0x18 => {
                let now = state.systick_clock.now(self.cycles.load(Ordering::Relaxed));
                let timer = &mut state.systick;
                timer.update(now);
                match offset {
                    0x10 => {
                        timer.control = merge(timer.control) & 7;
                        timer.origin = now;
                    }
                    0x14 => timer.reload = merge(timer.reload) & 0xff_ffff,
                    _ => {
                        timer.current = 0;
                        timer.overflow = false;
                        timer.origin = now;
                    }
                }
            }
            0xd08 => state.scb[2] = merge(state.scb[2]) & !0x7f,
            0xd04 => {
                if value & mask & NMI_SET != 0 {
                    state.scb[1] |= NMI_SET;
                }
                if value & mask & PENDSV_CLEAR != 0 {
                    state.scb[1] &= !PENDSV_SET;
                }
                if value & mask & PENDSV_SET != 0 {
                    state.scb[1] |= PENDSV_SET;
                }
                if value & mask & (1 << 25) != 0 {
                    state.systick.pending = false;
                }
                if value & mask & (1 << 26) != 0 {
                    state.systick.pending = true;
                }
            }
            0xd0c if value >> 16 == 0x05fa && mask >> 16 == 0xffff => {
                state.scb[3] = value & 0x704;
                self.reset_requested
                    .store(value & (1 << 2) != 0, Ordering::Relaxed);
            }
            0xd10..=0xd24 | 0xd34 | 0xd38 | 0xd84 | 0xd88 => {
                let cell = &mut state.scb[((offset - 0xd00) / 4) as usize];
                *cell = merge(*cell);
            }
            0xd28 | 0xd2c => state.scb[((offset - 0xd00) / 4) as usize] &= !(value & mask),
            0xd94 if self.cpu == CpuType::CortexM7 => state.mpu_ctrl = merge(state.mpu_ctrl) & 7,
            0xd98 if self.cpu == CpuType::CortexM7 => {
                state.mpu_region = merge(state.mpu_region as u32) as usize & 15
            }
            0xd9c | 0xda0 if self.cpu == CpuType::CortexM7 => {
                if offset == 0xd9c && value & mask & 0x10 != 0 {
                    state.mpu_region = value as usize & 15;
                }
                let region = state.mpu_region;
                let cell = &mut state.mpu[region][usize::from(offset == 0xda0)];
                *cell = merge(*cell);
            }
            0xdfc => {
                let next = merge(state.demcr);
                if (next ^ state.demcr) & TRACE_ENABLE != 0 {
                    state.latch_dwt_counter(self.ticks());
                }
                state.demcr = next;
            }
            0xf34 if self.cpu == CpuType::CortexM7 => {
                state.fpccr = merge(state.fpccr) & 0xc000_0000
            }
            0xf3c if self.cpu == CpuType::CortexM7 => {
                state.fpdscr = merge(state.fpdscr) & 0x07c0_0000
            }
            _ => {}
        }
        self.publish_fp(&state);
        self.update_interrupt_check(&state);
    }

    fn reset(&mut self) {
        let now = self.cycles.load(Ordering::Relaxed);
        let mut state = self.state.lock().unwrap();
        *state = Registers::new(self.vector_base);
        state.systick_clock.board_origin = now;
        self.reset_requested.store(false, Ordering::Relaxed);
        self.publish_fp(&state);
        self.update_interrupt_check(&state);
    }

    fn read_access(&self, offset: u32, width: Width) -> u32 {
        self.read_word(offset & !3) >> ((offset & 3) * 8) & width.mask()
    }
}

pub(crate) struct Dwt {
    system: System,
}

impl Dwt {
    pub(crate) fn new(system: System) -> Self {
        Self { system }
    }
}

impl Device for Dwt {
    fn save_state(&self) -> Result<Vec<u8>, SnapshotError> {
        let state = self.system.state.lock().unwrap();
        let mut bytes = DWT_STATE.to_vec();
        bytes.extend(snapshot::encode(&state.dwt)?);
        Ok(bytes)
    }

    fn restore_state(&mut self, bytes: &[u8]) -> Result<(), SnapshotError> {
        // Older snapshots used an untagged tuple with an anchor in board ticks.
        let counter = if bytes.len() == 16 {
            let (control, value, origin) = snapshot::decode(bytes)?;
            DwtCounter {
                control,
                value,
                origin,
                legacy_board_origin: true,
            }
        } else {
            let payload = bytes
                .strip_prefix(DWT_STATE)
                .ok_or_else(|| SnapshotError("invalid DWT state".into()))?;
            snapshot::decode(payload)?
        };
        self.system.state.lock().unwrap().dwt = counter;
        Ok(())
    }

    fn read(&self, offset: u32) -> u32 {
        let state = self.system.state.lock().unwrap();
        match offset {
            0 => state.dwt.control,
            4 => state.dwt_counter(self.system.ticks()),
            _ => 0,
        }
    }
    fn write(&mut self, offset: u32, value: u32, mask: u32) {
        let mut state = self.system.state.lock().unwrap();
        match offset {
            0 => {
                state.latch_dwt_counter(self.system.ticks());
                state.dwt.control = (state.dwt.control & !mask) | (value & mask);
            }
            4 => {
                state.latch_dwt_counter(self.system.ticks());
                state.dwt.value = (state.dwt.value & !mask) | (value & mask);
            }
            _ => {}
        }
    }
    fn reset(&mut self) {
        self.system.state.lock().unwrap().dwt = DwtCounter::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_dwt_snapshot_keeps_its_value_when_switching_to_the_core_clock() {
        let cycles = Arc::new(AtomicU64::new(100));
        let mut system = System::new(
            CpuType::CortexM7,
            0x0800_0000,
            cycles.clone(),
            CycleEvents::new(),
        );
        let mut dwt = Dwt::new(system.clone());
        system.write(0xdfc, TRACE_ENABLE, u32::MAX);
        let legacy = snapshot::encode(&(1u32, 10u32, 60u64)).unwrap();
        dwt.restore_state(&legacy).unwrap();
        assert_eq!(dwt.read(4), 50);
        system.set_systick_clock(64_000_000, 128_000_000);
        assert_eq!(dwt.read(4), 50);
        let system_snapshot = system.save_state().unwrap();
        system.restore_state(&system_snapshot).unwrap();
        assert_eq!(dwt.read(4), 50);
        cycles.store(104, Ordering::Relaxed);
        assert_eq!(dwt.read(4), 58);
    }

    #[test]
    fn systick_deadline_survives_register_reads_and_external_interrupts() {
        let cycles = Arc::new(AtomicU64::new(0));
        let vectors = 0x0800_0000;
        let mut system = System::new(
            CpuType::CortexM7,
            vectors,
            cycles.clone(),
            CycleEvents::new(),
        );
        system.write(0x14, 3, u32::MAX);
        system.write(0x10, 3, u32::MAX); // Enable with the divided clock.
        system.write(0x100, 1, u32::MAX);

        cycles.store(10, Ordering::Relaxed);
        assert_eq!(system.read(0x18), 3);
        assert_eq!(system.pending_exception_at(0, 0, system.ticks()), None);
        system.pend_irq(0);
        assert_eq!(
            system.pending_exception_at(0, 0, system.ticks()),
            Some((vectors, 16))
        );
        system.ack_exception(16);

        let saved = system.save_state().unwrap();
        system.reset();
        system.restore_state(&saved).unwrap();
        cycles.store(31, Ordering::Relaxed);
        assert_eq!(system.pending_exception_at(0, 0, system.ticks()), None);
        cycles.store(32, Ordering::Relaxed);
        assert_eq!(
            system.pending_exception_at(0, 0, system.ticks()),
            Some((vectors, 15))
        );
        assert_eq!(system.read(0x10), (1 << 16) | 3);
        assert_eq!(system.read(0x10), 3);
    }
}
