mod decode;
mod float;
mod jit;

use serde::{Deserialize, Serialize};
use std::{error::Error, fmt};

use crate::{
    memory::{Bus, CodeSource, MemoryError, WatchpointHit, Watchpoints, Width},
    profiles::CpuType,
};
use decode::{Adjust, Alu, Instruction, Lanes, Operand, Parallel};

#[derive(Clone, Copy)]
struct Decoded {
    opcode: u32,
    instruction: Option<Instruction>,
}

/// Derived host state. A hit is valid only after fetching the live opcode.
pub(crate) struct DecodeCache {
    kind: CpuType,
    entries: Box<[Option<Decoded>]>,
}

impl DecodeCache {
    const INDEX_BITS: u32 = 11;

    pub(crate) fn new(kind: CpuType) -> Self {
        Self {
            kind,
            entries: vec![None; 1 << Self::INDEX_BITS].into_boxed_slice(),
        }
    }

    fn get(&mut self, first: u16, second: Option<u16>) -> Option<Instruction> {
        let opcode = u32::from(first) | (u32::from(second.unwrap_or(0)) << 16);
        let slot = (opcode.wrapping_mul(0x9e37_79b1) >> (32 - Self::INDEX_BITS)) as usize;
        let entry = &mut self.entries[slot];
        if let Some(decoded) = entry
            && decoded.opcode == opcode
        {
            return decoded.instruction;
        }
        let instruction = decode_opcode(first, second, self.kind);
        *entry = Some(Decoded {
            opcode,
            instruction,
        });
        instruction
    }
}

#[derive(Clone, Copy)]
struct Entry {
    /// This instruction's address and the next one's.
    pc: u32,
    next: u32,
    first: u16,
    second: Option<u16>,
    instruction: Option<Instruction>,
}

struct Block {
    pc: u32,
    source: CodeSource,
    version: u64,
    /// `Bus::code_counter` for `source`: checks the version without a
    /// device call while chaining.
    counter: Option<std::sync::Arc<std::sync::atomic::AtomicU64>>,
    entries: Box<[Entry]>,
    runs: u32,
    native: Option<jit::BlockFn>,
    /// Whether `native` is the optimized recompilation.
    optimized: bool,
    /// `Bus::mpu_epoch` when fetching was last allowed, per privilege.
    fetch_checked: [u64; 2],
}

impl Block {
    const MAX_ENTRIES: usize = 64;

    /// Decode a straight-line run starting at `pc`, within one code page.
    fn build(bus: &mut Bus, kind: CpuType, pc: u32) -> Option<Self> {
        let (source, version, range) = bus.code_source(pc)?;
        let mut entries = Vec::new();
        let mut address = pc;
        while entries.len() < Self::MAX_ENTRIES && range.contains(&address) {
            let Ok((first, second)) = bus.fetch_instruction(address, decode::is_wide) else {
                break;
            };
            let size = if decode::is_wide(first) { 4 } else { 2 };
            if size == 4 && (second.is_none() || range.end - address < 4) {
                break;
            }
            let instruction = decode_opcode(first, second, kind);
            entries.push(Entry {
                pc: address,
                next: address + size,
                first,
                second,
                instruction,
            });
            address += size;
            if ends_block(instruction) {
                break;
            }
        }
        (!entries.is_empty()).then(|| Self {
            pc,
            counter: bus.code_counter(source),
            source,
            version,
            entries: entries.into_boxed_slice(),
            runs: 0,
            native: None,
            optimized: false,
            fetch_checked: [u64::MAX; 2],
        })
    }
}

/// Instructions after which straight-line decoding is wasted work. Others that
/// leave the block (taken branches, PC loads) are caught when they run.
fn ends_block(instruction: Option<Instruction>) -> bool {
    match instruction {
        None => true,
        Some(Instruction::Branch { condition, .. }) => condition.is_none(),
        Some(Instruction::Stack { registers, pop }) => pop && registers & 0x8000 != 0,
        Some(
            Instruction::Exchange { .. }
            | Instruction::TableBranch { .. }
            | Instruction::Wait { .. }
            | Instruction::Break(_)
            | Instruction::SupervisorCall,
        ) => true,
        _ => false,
    }
}

/// Decoded straight-line guest code, reused until its bytes change. Hot
/// blocks also get native code.
pub(crate) struct BlockCache {
    epoch: u64,
    slots: Box<[Option<Box<Block>>]>,
    native: Native,
    /// Native blocks installed since the cache was last cleared.
    compiled: usize,
    tlb: Box<jit::Tlb>,
}

/// How hot blocks get native code.
enum Native {
    None,
    /// Compile on the emulation thread before the block's next run.
    Inline(Box<jit::Jit>),
    /// Compile on a background thread; blocks are interpreted until then.
    Background(jit::Compiler),
}

impl BlockCache {
    const SLOT_BITS: u32 = 15;
    /// Runs before a block is worth compiling.
    const HOT: u32 = 32;
    /// Runs before a block is worth recompiling with the slower, better
    /// register allocator, off the emulation thread.
    const HOTTER: u32 = 1024;
    /// Compiled blocks kept before all code memory is released.
    const MAX_COMPILED: usize = 20_000;

    pub(crate) fn new(kind: CpuType) -> Self {
        // shortcut: native code assumes Cortex-M7 alignment rules, and is
        // untested on Android, where executable memory may be refused;
        // those keep the block interpreter.
        let supported = kind == CpuType::CortexM7 && cfg!(not(target_os = "android"));
        // Unit tests compile inline so native code runs deterministically.
        let native = if !supported {
            Native::None
        } else if cfg!(test) {
            jit::Jit::new(false).map_or(Native::None, |jit| Native::Inline(Box::new(jit)))
        } else {
            jit::Compiler::new().map_or(Native::None, Native::Background)
        };
        Self {
            epoch: 0,
            slots: (0..1 << Self::SLOT_BITS).map(|_| None).collect(),
            native,
            compiled: 0,
            tlb: jit::Tlb::new(),
        }
    }

    /// Drop every block, and with them all native code.
    fn clear(&mut self) {
        self.slots.iter_mut().for_each(|slot| *slot = None);
        if self.compiled > 0 {
            match &mut self.native {
                Native::None => {}
                Native::Inline(jit) => {
                    if let Some(new) = jit::Jit::new(false) {
                        let old = std::mem::replace(&mut **jit, new);
                        // SAFETY: the blocks holding its function pointers are
                        // gone, and no native code runs while the cache is
                        // borrowed mutably.
                        unsafe { old.free_memory() };
                    } else {
                        self.native = Native::None;
                    }
                }
                Native::Background(compiler) => compiler.retire(),
            }
        }
        self.compiled = 0;
    }

    /// Request or produce native code for a block that just became hot, or
    /// optimized code for one that became very hot.
    fn compile(&mut self, slot: usize, optimize: bool) {
        let block = self.slots[slot].as_mut().unwrap();
        match &mut self.native {
            Native::None => {}
            Native::Inline(_) if optimize => {}
            Native::Inline(jit) => {
                block.native = jit.compile(block.pc, &block.entries);
                self.compiled += usize::from(block.native.is_some());
            }
            Native::Background(compiler) => compiler.request(jit::Request {
                generation: compiler.generation(),
                optimize,
                slot,
                pc: block.pc,
                version: block.version,
                entries: block.entries.clone(),
            }),
        }
    }

    /// Install native code the background compiler finished, if its block
    /// is still cached unchanged.
    fn collect(&mut self) {
        let Native::Background(compiler) = &mut self.native else {
            return;
        };
        if compiler.outstanding == 0 {
            return;
        }
        while let Some(done) = compiler.try_result() {
            if done.generation != compiler.generation() {
                continue;
            }
            if let Some(block) = &mut self.slots[done.slot]
                && block.pc == done.pc
                && block.version == done.version
                && block.entries.len() == done.length
                && !block.optimized
                && let Some(code) = done.code
            {
                // An earlier native version stays mapped until the
                // generation retires.
                self.compiled += 1;
                block.native = Some(code);
                block.optimized = done.optimized;
            }
        }
    }
}

fn decode_opcode(first: u16, second: Option<u16>, kind: CpuType) -> Option<Instruction> {
    match second {
        Some(second) => decode::decode32(first, second, kind),
        None => decode::decode16(first, kind),
    }
}

const N: u32 = 1 << 31;
const Z: u32 = 1 << 30;
const C: u32 = 1 << 29;
const V: u32 = 1 << 28;
const T: u32 = 1 << 24;
const Q: u32 = 1 << 27;
/// APSR.GE[3:0], one bit per byte lane, set by the plain parallel add/subtracts.
const GE: u32 = 0xf << 16;
const PRIMASK: u32 = 1;
const FAULTMASK: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepOutcome {
    Executed,
    Waiting,
    ExceptionTaken,
    Breakpoint(u8),
    DebugBreakpoint,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum CpuError {
    Memory(MemoryError),
    InvalidThumbTarget(u32),
    Misaligned(u32),
    UndefinedInstruction(u32),
    LockUp {
        pc: u32,
        exception: u16,
        cause: Box<CpuError>,
    },
    Unsupported {
        pc: u32,
        first: u16,
        second: Option<u16>,
    },
    SystemReset(String),
}

impl fmt::Display for CpuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory(error) => error.fmt(f),
            Self::InvalidThumbTarget(target) => {
                write!(f, "invalid Thumb target {target:#010x} (bit 0 must be set)")
            }
            Self::Misaligned(address) => write!(f, "unaligned CPU access at {address:#010x}"),
            Self::UndefinedInstruction(pc) => write!(f, "UDF at {pc:#010x}"),
            Self::LockUp {
                pc,
                exception,
                cause,
            } => {
                write!(
                    f,
                    "CPU lock-up at {pc:#010x}, active exception {exception}: {cause}"
                )
            }
            Self::Unsupported { pc, first, second } => {
                write!(f, "unsupported instruction at {pc:#010x}: {first:04x}")?;
                if let Some(second) = second {
                    write!(f, " {second:04x}")?;
                }
                Ok(())
            }
            Self::SystemReset(message) => write!(f, "system reset failed ({message})"),
        }
    }
}

impl Error for CpuError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Memory(error) => Some(error),
            _ => None,
        }
    }
}

impl From<MemoryError> for CpuError {
    fn from(error: MemoryError) -> Self {
        Self::Memory(error)
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Cpu {
    kind: CpuType,
    // SP is banked separately. The PC holds the address of the next instruction to fetch.
    registers: [u32; 16],
    xpsr: u32,
    msp: u32,
    psp: u32,
    control: u32,
    // Pack PRIMASK and FAULTMASK into the original snapshot's mask word.
    exception_masks: u32,
    basepri: u8,
    it: u8,
    fpu: [u64; 16],
    fpscr: u32,
    wait_for_event: Option<bool>,
    /// The local exclusive monitor: the address and size an LDREX tagged, or
    /// `None` in Open Access. Not saved: a restored core starts in Open
    /// Access, so an interrupted LDREX/STREX sequence simply retries, which
    /// the architecture permits at any time.
    #[serde(skip)]
    exclusive: Option<(u32, Width)>,
}

impl Cpu {
    pub(crate) fn kind(&self) -> CpuType {
        self.kind
    }

    pub fn new(kind: CpuType) -> Self {
        Self {
            kind,
            registers: [0; 16],
            xpsr: T,
            msp: 0,
            psp: 0,
            control: 0,
            exception_masks: 0,
            basepri: 0,
            it: 0,
            fpu: [0; 16],
            fpscr: 0,
            wait_for_event: None,
            exclusive: None,
        }
    }

    pub fn reset(&mut self, bus: &Bus, vector_base: u32) -> Result<(), CpuError> {
        if !vector_base.is_multiple_of(4) {
            return Err(CpuError::Misaligned(vector_base));
        }
        let msp = bus.read(vector_base, Width::Word)?;
        let reset_word = vector_base
            .checked_add(4)
            .ok_or(CpuError::Misaligned(vector_base))?;
        let target = bus.read(reset_word, Width::Word)?;
        let mut cpu = Self::new(self.kind);
        cpu.msp = msp & !3;
        cpu.exchange(target)?;
        bus.fetch(cpu.registers[15])?;
        *self = cpu;
        bus.set_active_exception(0);
        Ok(())
    }

    pub fn registers(&self) -> [u32; 16] {
        let mut registers = self.registers;
        registers[13] = self.sp();
        registers
    }

    pub fn is_waiting_for_interrupt_or_event(&self) -> bool {
        self.wait_for_event.is_some()
    }
    pub fn xpsr(&self) -> u32 {
        self.xpsr | (u32::from(self.it & 3) << 25) | (u32::from(self.it & 0xfc) << 8)
    }
    pub fn msp(&self) -> u32 {
        self.msp
    }
    pub fn psp(&self) -> u32 {
        self.psp
    }
    pub fn control(&self) -> u32 {
        self.control
    }
    pub fn primask(&self) -> u32 {
        self.exception_masks & PRIMASK
    }
    pub fn faultmask(&self) -> u32 {
        (self.exception_masks & FAULTMASK) >> 1
    }
    pub fn pc(&self) -> u32 {
        self.registers[15]
    }

    pub(crate) fn set_debug_register(
        &mut self,
        index: usize,
        value: u32,
    ) -> Result<(), &'static str> {
        match index {
            0..=15 => {
                self.write(index, value);
                if index == 15 {
                    self.wait_for_event = None;
                }
            }
            25 if value & T != 0 && (value ^ self.xpsr) & 0x1ff == 0 => {
                self.xpsr = value & (N | Z | C | V | T | Q | 0x1ff);
                self.it = (((value >> 25) & 3) | ((value >> 8) & 0xfc)) as u8;
            }
            _ => return Err("invalid register or processor state"),
        }
        Ok(())
    }

    pub fn step(&mut self, bus: &mut Bus) -> Result<StepOutcome, CpuError> {
        self.step_cached(bus, None, 1, |_| (false, None))
    }

    pub(crate) fn step_cached<'a>(
        &mut self,
        bus: &mut Bus,
        cache: Option<&mut DecodeCache>,
        idle_ticks: u64,
        debug_points: impl FnOnce(u32) -> (bool, Option<&'a Watchpoints>),
    ) -> Result<StepOutcome, CpuError> {
        let _sample = crate::perf::instruction();
        self.sync_core(bus);
        let result = self.step_instruction(bus, cache, idle_ticks, debug_points);
        let result = self.finish_step(bus, result);
        bus.set_core(None);
        result
    }

    /// Tell the bus the context the MPU checks accesses in.
    fn sync_core(&self, bus: &mut Bus) {
        let active = self.xpsr & 0x1ff;
        let privileged = active != 0 || self.control & 1 == 0;
        let negative_priority = matches!(active, 2 | 3) || self.faultmask() != 0;
        bus.set_core(Some((privileged, negative_priority)));
    }

    /// Enter a synchronous fault's handler, escalating to HardFault if that
    /// fails, and locking up if HardFault fails.
    fn take_fault(
        &mut self,
        bus: &mut Bus,
        vectors: u32,
        exception: u16,
        active: u16,
    ) -> Result<StepOutcome, CpuError> {
        match self.enter_exception(bus, vectors, exception) {
            Ok(()) => {
                bus.instruction_retired();
                Ok(StepOutcome::ExceptionTaken)
            }
            Err(error) if exception == 3 => Err(self.lock_up(active, error)),
            Err(_) => match self.enter_exception(bus, vectors, 3) {
                Ok(()) => {
                    bus.instruction_retired();
                    Ok(StepOutcome::ExceptionTaken)
                }
                Err(error) => Err(self.lock_up(active, error)),
            },
        }
    }

    /// Turn faults that the core handles itself into exceptions or lock-up.
    fn finish_step(
        &mut self,
        bus: &mut Bus,
        result: Result<StepOutcome, CpuError>,
    ) -> Result<StepOutcome, CpuError> {
        let active = (self.xpsr & 0x1ff) as u16;
        let mpu_fault = match result {
            Err(CpuError::Memory(_)) => bus.take_mpu_fault(),
            _ => None,
        };
        match result {
            Err(error)
                if (matches!(active, 2 | 3) || self.faultmask() != 0)
                    && matches!(
                        error,
                        CpuError::Memory(_)
                            | CpuError::Misaligned(_)
                            | CpuError::InvalidThumbTarget(_)
                            | CpuError::UndefinedInstruction(_)
                    ) =>
            {
                if matches!(error, CpuError::UndefinedInstruction(_)) {
                    bus.undefined_instruction_exception(active, self.exception_masks, self.basepri);
                }
                Err(self.lock_up(active, error))
            }
            Err(CpuError::UndefinedInstruction(pc)) => {
                let Some(vectors) = bus.vector_base() else {
                    return Err(CpuError::UndefinedInstruction(pc));
                };
                let exception =
                    bus.undefined_instruction_exception(active, self.exception_masks, self.basepri);
                self.take_fault(bus, vectors, exception, active)
            }
            // An MPU violation is a precise MemManage fault: the instruction
            // did not run and PC still addresses it.
            Err(error @ CpuError::Memory(_)) if mpu_fault.is_some() => {
                let Some(vectors) = bus.vector_base() else {
                    return Err(error);
                };
                let (address, fetch) = mpu_fault.unwrap();
                let exception = bus.mem_manage_exception(
                    active,
                    self.exception_masks,
                    self.basepri,
                    (!fetch).then_some(address),
                );
                self.take_fault(bus, vectors, exception, active)
            }
            other => other,
        }
    }

    fn lock_up(&self, exception: u16, cause: CpuError) -> CpuError {
        CpuError::LockUp {
            pc: self.pc(),
            exception,
            cause: Box::new(cause),
        }
    }

    fn step_instruction<'a>(
        &mut self,
        bus: &mut Bus,
        cache: Option<&mut DecodeCache>,
        idle_ticks: u64,
        debug_points: impl FnOnce(u32) -> (bool, Option<&'a Watchpoints>),
    ) -> Result<StepOutcome, CpuError> {
        if self.take_interrupts(bus, idle_ticks)? {
            return Ok(StepOutcome::Waiting);
        }
        self.fetch_and_execute(bus, cache, idle_ticks, debug_points)
    }

    /// Run up to `budget` instructions from a decoded block at PC. Returns the
    /// last instruction's outcome and how many instructions retired before it.
    pub(crate) fn run_block(
        &mut self,
        bus: &mut Bus,
        blocks: &mut BlockCache,
        budget: u64,
        idle_ticks: u64,
    ) -> (Result<StepOutcome, CpuError>, u64) {
        let _sample = crate::perf::instruction();
        self.sync_core(bus);
        // Chain blocks while each ends normally, so the engine loop runs once
        // per budget rather than once per block.
        let mut retired = 0;
        loop {
            let (result, done) = self.run_block_inner(bus, blocks, budget - retired, idle_ticks);
            retired += done;
            if !matches!(result, Ok(StepOutcome::Executed))
                || retired + 1 >= budget
                || bus.reset_pending()
            {
                let result = self.finish_step(bus, result);
                bus.set_core(None);
                return (result, retired);
            }
            retired += 1;
        }
    }

    fn run_block_inner(
        &mut self,
        bus: &mut Bus,
        blocks: &mut BlockCache,
        budget: u64,
        idle_ticks: u64,
    ) -> (Result<StepOutcome, CpuError>, u64) {
        match self.take_interrupts(bus, idle_ticks) {
            Ok(false) => {}
            Ok(true) => return (Ok(StepOutcome::Waiting), 0),
            Err(error) => return (Err(error), 0),
        }
        if blocks.epoch != bus.code_epoch() || blocks.compiled >= BlockCache::MAX_COMPILED {
            blocks.clear();
            blocks.epoch = bus.code_epoch();
        }
        blocks.collect();
        let pc = self.pc();
        let index = (pc >> 1) as usize & ((1 << BlockCache::SLOT_BITS) - 1);
        let slot = &mut blocks.slots[index];
        if !slot.as_ref().is_some_and(|block| {
            block.pc == pc && bus.code_valid(block.source, block.version, true)
        }) {
            *slot = Block::build(bus, self.kind, pc).map(Box::new);
        }
        let Some(block) = slot else {
            // Uncacheable code still runs, one instruction at a time.
            return (
                self.fetch_and_execute(bus, None, idle_ticks, |_| (false, None)),
                0,
            );
        };
        // Cached blocks skip fetches, so check the MPU allows fetching them in
        // this privilege level once per MPU configuration. A refused block
        // runs as single fetched instructions, which fault exactly.
        if let Some(privileged) = bus.fetch_context() {
            let checked = &mut block.fetch_checked[usize::from(privileged)];
            if *checked != bus.mpu_epoch() {
                if !block
                    .entries
                    .iter()
                    .all(|entry| bus.may_fetch(entry.pc, entry.next - entry.pc, privileged))
                {
                    return (
                        self.fetch_and_execute(bus, None, idle_ticks, |_| (false, None)),
                        0,
                    );
                }
                *checked = bus.mpu_epoch();
            }
        }
        let access_epoch = bus.access_epoch();
        block.runs = block.runs.saturating_add(1);
        if block.runs == BlockCache::HOT {
            blocks.compile(index, false);
        } else if block.runs == BlockCache::HOTTER {
            blocks.compile(index, true);
        }
        let block = blocks.slots[index].as_mut().unwrap();
        // Native code runs whole blocks; a block that may need to stop early
        // for the budget or a due interrupt check is interpreted instead.
        let length = block.entries.len() as u64;
        if block.native.is_some() && self.it == 0 && budget >= length && bus.due_in() >= length {
            return self.run_native_chain(bus, blocks, index, budget, idle_ticks, access_epoch);
        }
        let block = blocks.slots[index].as_mut().unwrap();
        let budget = budget.clamp(1, block.entries.len() as u64) as usize;
        for (retired, entry) in block.entries[..budget].iter().enumerate() {
            let next = entry.next;
            let result = self.execute_fetched(
                bus,
                entry.pc,
                entry.first,
                entry.second,
                || entry.instruction,
                None,
                idle_ticks,
            );
            // Leave on anything a following instruction must not run past:
            // control flow, waits, due interrupts or writes to this code.
            if retired + 1 == budget
                || !matches!(result, Ok(StepOutcome::Executed))
                || self.pc() != next
                || self.wait_for_event.is_some()
                || bus.interrupt_due()
                || !bus.code_valid(block.source, block.version, false)
                || bus.access_epoch() != access_epoch
            {
                return (result, retired as u64);
            }
        }
        unreachable!("the last budgeted entry returns")
    }

    /// Run the native block in slot `index`, then directly every following
    /// native block `chain_next` admits, without returning to the engine
    /// loop. Returns like `run_block_inner`: the last block's outcome and the
    /// instructions retired before the last one.
    fn run_native_chain(
        &mut self,
        bus: &mut Bus,
        blocks: &mut BlockCache,
        mut index: usize,
        budget: u64,
        idle_ticks: u64,
        mut access_epoch: u64,
    ) -> (Result<StepOutcome, CpuError>, u64) {
        let mut scratch = 0;
        let (scale, fraction) = bus.retire_state();
        let cycles = bus.cycles_ptr().unwrap_or(&raw mut scratch);
        let tlb: *mut jit::Tlb = &mut *blocks.tlb;
        let cpu: *mut Cpu = self;
        let mut run = jit::Run {
            sp: std::ptr::null_mut(),
            cycles,
            scale,
            fraction,
            bus,
            block: std::ptr::null(),
            idle_ticks,
            result: None,
            tlb,
            access_epoch,
        };
        let mut processed = 0;
        loop {
            let block = blocks.slots[index].as_deref().unwrap();
            let code = block.native.unwrap();
            // SAFETY: the TLB is boxed in the cache and not otherwise borrowed.
            unsafe { (*tlb).sync(bus) };
            // SAFETY: `cpu` is live; the block only uses it through raw pointers.
            run.sp = unsafe { (*cpu).stack_pointer() };
            run.bus = bus;
            run.block = block;
            run.access_epoch = access_epoch;
            // SAFETY: the code was compiled from this block, and every pointer
            // in `run` stays valid and unaliased for the call.
            processed += u64::from(unsafe { code(cpu, &mut run) });
            if let Some(result) = run.result.take() {
                return (result, processed - 1);
            }
            match self.chain_next(bus, blocks, budget - processed) {
                Some(next) => {
                    index = next;
                    access_epoch = bus.access_epoch();
                }
                None => return (Ok(StepOutcome::Executed), processed - 1),
            }
        }
    }

    /// The slot of the native block to run next without leaving
    /// `run_block`, when the generic path would run exactly that block with
    /// no other work first: no interrupt or wait to handle, no reset, no
    /// cache invalidation, the cached block still valid and fetchable, and
    /// its native code allowed by the budget and the next interrupt check.
    /// Finished background compiles are collected on the generic path.
    #[inline(always)]
    fn chain_next(&mut self, bus: &Bus, blocks: &mut BlockCache, budget: u64) -> Option<usize> {
        if self.it != 0
            || self.wait_for_event.is_some()
            || bus.reset_pending()
            || blocks.epoch != bus.code_epoch()
            || blocks.compiled >= BlockCache::MAX_COMPILED
        {
            return None;
        }
        let pc = self.pc();
        let index = (pc >> 1) as usize & ((1 << BlockCache::SLOT_BITS) - 1);
        let block = blocks.slots[index].as_deref_mut()?;
        let length = block.entries.len() as u64;
        // A due interrupt check (`due_in` below the block length, including
        // zero) goes back through `take_interrupts`.
        if block.pc != pc
            || block.native.is_none()
            || budget < length
            || bus.due_in() < length
            || !match &block.counter {
                // The same counter `code_valid` reads through the device.
                Some(counter) => {
                    counter.load(std::sync::atomic::Ordering::Acquire) == block.version
                }
                None => bus.code_valid(block.source, block.version, true),
            }
        {
            return None;
        }
        if let Some(privileged) = bus.fetch_context()
            && block.fetch_checked[usize::from(privileged)] != bus.mpu_epoch()
        {
            return None;
        }
        block.runs = block.runs.saturating_add(1);
        if block.runs == BlockCache::HOT {
            blocks.compile(index, false);
        } else if block.runs == BlockCache::HOTTER {
            blocks.compile(index, true);
        }
        Some(index)
    }

    fn fetch_and_execute<'a>(
        &mut self,
        bus: &mut Bus,
        cache: Option<&mut DecodeCache>,
        idle_ticks: u64,
        debug_points: impl FnOnce(u32) -> (bool, Option<&'a Watchpoints>),
    ) -> Result<StepOutcome, CpuError> {
        let pc = self.pc();
        let (breakpoint, watchpoints) = debug_points(pc);
        if breakpoint {
            return Ok(StepOutcome::DebugBreakpoint);
        }
        let fetch_sample = crate::perf::scope(crate::perf::Area::Fetch);
        let (first, mut second) = bus.fetch_instruction(pc, decode::is_wide)?;
        if second.is_none() && decode::is_wide(first) {
            let next = pc.checked_add(2).ok_or(CpuError::Misaligned(pc))?;
            second = Some(bus.fetch(next)?);
        }
        fetch_sample.finish();
        let kind = self.kind;
        let decode = || match cache {
            Some(cache) => cache.get(first, second),
            None => decode_opcode(first, second, kind),
        };
        self.execute_fetched(bus, pc, first, second, decode, watchpoints, idle_ticks)
    }

    /// Wake from WFI/WFE and enter a pending exception before the next
    /// instruction. Returns true while the core keeps waiting.
    #[inline(always)]
    fn take_interrupts(&mut self, bus: &mut Bus, idle_ticks: u64) -> Result<bool, CpuError> {
        let _interrupt_sample = crate::perf::scope(crate::perf::Area::Interrupts);
        let pending = bus.pending_exception(self.basepri, (self.xpsr & 0x1ff) as u16);
        if let Some(event) = self.wait_for_event {
            if pending.is_none() && !(event && bus.take_event()) {
                bus.advance_sleep(idle_ticks);
                return Ok(true);
            }
            if event {
                bus.take_event();
            }
            self.wait_for_event = None;
        }
        if let Some((vectors, number)) = pending
            && (number == 2 || (self.faultmask() == 0 && (number == 3 || self.primask() == 0)))
        {
            self.enter_exception(bus, vectors, number)?;
        }
        Ok(false)
    }

    /// Execute one fetched instruction at `pc`. `decode` is only called when
    /// no fast path applies.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn execute_fetched(
        &mut self,
        bus: &mut Bus,
        pc: u32,
        first: u16,
        second: Option<u16>,
        decode: impl FnOnce() -> Option<Instruction>,
        watchpoints: Option<&Watchpoints>,
        idle_ticks: u64,
    ) -> Result<StepOutcome, CpuError> {
        let decode_sample = crate::perf::scope(crate::perf::Area::Decode);
        let unsupported = || CpuError::Unsupported { pc, first, second };
        let next_pc = pc.wrapping_add(if second.is_some() { 4 } else { 2 });
        let old_it = self.it;
        let next_it = if old_it & 7 == 0 {
            0
        } else {
            (old_it & 0xe0) | ((old_it << 1) & 0x1f)
        };
        if old_it != 0 && !self.condition_met(old_it >> 4) {
            self.registers[15] = next_pc;
            self.it = next_it;
            bus.instruction_retired();
            return Ok(StepOutcome::Executed);
        }
        // Fast-forward `cortex_m::asm::delay` (`subs rN, #1; bne .-2`) at two
        // core cycles per iteration. Only Z is live here; the last iteration
        // runs normally. Bounded runs and watchpoints keep exact stepping.
        if first == 0xd1fd
            && old_it == 0
            && idle_ticks > 1
            && watchpoints.is_none()
            && self.xpsr & Z == 0
            && let Ok(previous) = bus.fetch(pc.wrapping_sub(2))
            && previous & 0xf8ff == 0x3801
        {
            let n = usize::from(previous >> 8 & 7);
            let remaining = u64::from(self.registers[n].saturating_sub(1));
            if remaining > 0 {
                let spent = bus.advance_busy(remaining * 2) / 2;
                self.registers[n] -= spent.clamp(1, remaining) as u32;
                return Ok(StepOutcome::Executed);
            }
        }
        // These Thumb encodings can run directly after IT and breakpoint
        // checks. In handler mode, keep the exception-return path for PC
        // values that may unstack an exception frame.
        let stack_word = first >> 12 == 9 && watchpoints.is_none();
        let conditional_branch = (0xd000..=0xddff).contains(&first);
        let short_arithmetic = first >> 11 == 3 || first >> 12 == 3 || first & 0xffc0 == 0x4280;
        if first == 0xbf00 || stack_word || conditional_branch || short_arithmetic {
            let destination = if conditional_branch && self.condition_met((first >> 8 & 15) as u8) {
                let displacement = i32::from(first as i8) * 2;
                pc.wrapping_add(4).wrapping_add_signed(displacement)
            } else {
                next_pc
            };
            if self.xpsr & 0x1ff == 0 || !is_exception_return(destination) {
                decode_sample.finish();
                let _execution_sample = crate::perf::scope(crate::perf::Area::Execute);
                if stack_word {
                    self.stack_word(
                        bus,
                        usize::from((first >> 8) & 7),
                        u32::from(first & 0xff) * 4,
                        first & 0x800 != 0,
                    )?;
                }
                if short_arithmetic {
                    self.thumb_arithmetic(first, old_it == 0);
                }
                self.registers[15] = destination;
                self.it = next_it;
                bus.instruction_retired();
                return Ok(StepOutcome::Executed);
            }
        }
        if first & 0xff00 == 0xde00
            || (self.kind == CpuType::CortexM7
                && first & 0xfff0 == 0xf7f0
                && second.is_some_and(|word| word & 0xf000 == 0xa000))
        {
            return Err(CpuError::UndefinedInstruction(pc));
        }
        let mut instruction = decode().ok_or_else(unsupported)?;
        if self.it != 0
            && second.is_none()
            && let Instruction::Alu { op, flags, .. } = &mut instruction
            && !matches!(op, Alu::Cmp | Alu::Cmn | Alu::Tst)
        {
            *flags = false;
        }
        decode_sample.finish();
        let _execution_sample = crate::perf::scope(crate::perf::Area::Execute);
        if let Some(watchpoints) = watchpoints
            && let Some(hit) = self.watchpoint(watchpoints, bus, pc, instruction)
        {
            watchpoints.record_hit(hit);
            return Ok(StepOutcome::DebugBreakpoint);
        }
        // These instructions cannot fault after committing a CPU register write.
        // Handler mode retains the full transaction for exception return.
        if self.xpsr & 0x1ff == 0
            && matches!(
                instruction,
                Instruction::Alu { .. }
                    | Instruction::Branch { .. }
                    | Instruction::CompareBranch { .. }
                    | Instruction::Transfer { .. }
                    | Instruction::WideTransfer { .. }
                    | Instruction::UnprivilegedTransfer { .. }
                    | Instruction::LoadExclusive { .. }
                    | Instruction::StoreExclusive { .. }
            )
        {
            self.registers[15] = next_pc;
            self.it = next_it;
            let result = self.execute(bus, pc, instruction, unsupported);
            if result.is_err() {
                self.registers[15] = pc;
                self.it = old_it;
            } else {
                bus.instruction_retired();
            }
            return result;
        }
        let previous = self.clone();
        self.registers[15] = next_pc;
        self.it = next_it;
        let result = self
            .execute(bus, pc, instruction, unsupported)
            .and_then(|outcome| {
                if self.xpsr & 0x1ff != 0 && is_exception_return(self.pc()) {
                    self.return_from_interrupt(bus)?;
                    self.sync_core(bus);
                }
                Ok(outcome)
            });
        if result.is_err() {
            *self = previous;
        } else {
            bus.instruction_retired();
        }
        result
    }

    // Inspect the entire instruction before any transfer has a side effect.
    #[cold]
    fn watchpoint(
        &self,
        watchpoints: &Watchpoints,
        bus: &Bus,
        pc: u32,
        instruction: Instruction,
    ) -> Option<WatchpointHit> {
        use float::FloatInstruction;

        let register = |base| self.operand_register(base, pc);
        let base_address = |base| {
            let value = register(base);
            if base == 15 { value & !3 } else { value }
        };
        let words = |address, count, load| {
            if address & 3 != 0 {
                return None;
            }
            watchpoints.match_access(bus, address, Width::Word, count, load)
        };
        match instruction {
            Instruction::Transfer {
                base,
                offset,
                width,
                load,
                ..
            } => {
                let address = base_address(base).wrapping_add(self.operand(offset, pc));
                if self.kind == CpuType::CortexM0 && !address.is_multiple_of(width.bytes()) {
                    return None;
                }
                watchpoints.match_access(bus, address, width, 1, load)
            }
            Instruction::WideTransfer {
                base,
                offset,
                width,
                load,
                add,
                pre,
                ..
            } => {
                let address = base_address(base);
                let offset = self.operand(offset, pc);
                let address = match (pre, add) {
                    (true, true) => address.wrapping_add(offset),
                    (true, false) => address.wrapping_sub(offset),
                    (false, _) => address,
                };
                watchpoints.match_access(bus, address, width, 1, load)
            }
            Instruction::UnprivilegedTransfer {
                base,
                offset,
                width,
                load,
                ..
            } => watchpoints.match_access(
                bus,
                self.registers[base].wrapping_add(offset),
                width,
                1,
                load,
            ),
            Instruction::LoadExclusive {
                base,
                offset,
                width,
                ..
            } => watchpoints.match_access(
                bus,
                self.registers[base].wrapping_add(offset),
                width,
                1,
                true,
            ),
            // Only a store the monitor permits accesses memory.
            Instruction::StoreExclusive {
                base,
                offset,
                width,
                ..
            } => {
                let address = self.registers[base].wrapping_add(offset);
                (self.exclusive == Some((address, width)))
                    .then(|| watchpoints.match_access(bus, address, width, 1, false))
                    .flatten()
            }
            Instruction::DualTransfer {
                base,
                offset,
                load,
                pre,
                ..
            } => {
                let address = base_address(base).wrapping_add(if pre { offset } else { 0 });
                words(address, 2, load)
            }
            Instruction::TableBranch { base, index, half } => {
                let width = if half { Width::Half } else { Width::Byte };
                let address =
                    register(base).wrapping_add(self.registers[index].wrapping_mul(width.bytes()));
                watchpoints.match_access(bus, address, width, 1, true)
            }
            Instruction::Stack { registers, pop } => {
                let count = registers.count_ones();
                let address = if pop {
                    self.sp()
                } else {
                    self.sp().wrapping_sub(count * 4)
                };
                words(address, count, pop)
            }
            Instruction::Multiple {
                registers,
                base,
                load,
            } => words(self.registers[base], registers.count_ones(), load),
            Instruction::WideMultiple {
                registers,
                base,
                load,
                decrement,
                ..
            } => {
                let count = registers.count_ones();
                let address = register(base).wrapping_sub(if decrement { count * 4 } else { 0 });
                words(address, count, load)
            }
            Instruction::Float(FloatInstruction::Multiple {
                base,
                words: count,
                load,
                decrement,
                ..
            }) if bus.fpu_enabled() => {
                let count = count as u32;
                let address = register(base).wrapping_sub(if decrement { count * 4 } else { 0 });
                watchpoints.match_access(bus, address, Width::Word, count, load)
            }
            Instruction::Float(FloatInstruction::Load {
                base,
                offset,
                double,
                load,
                ..
            }) if bus.fpu_enabled() => words(
                base_address(base).wrapping_add(offset),
                1 + u32::from(double),
                load,
            ),
            _ => None,
        }
    }

    fn enter_exception(
        &mut self,
        bus: &mut Bus,
        vectors: u32,
        number: u16,
    ) -> Result<(), CpuError> {
        // Vector table reads use the default memory map, never the MPU.
        let target =
            bus.default_map(|bus| bus.read(vectors.wrapping_add(u32::from(number) * 4), Width::Word))?;
        if target & 1 == 0 {
            return Err(CpuError::InvalidThumbTarget(target));
        }
        bus.fetch(target & !1)?;
        let sp = self.sp();
        let aligned = sp & !7;
        let extended = self.control & 4 != 0;
        let words = if extended { 26 } else { 8 };
        let address = aligned.wrapping_sub(words * 4);
        let alignment_flag = u32::from(aligned != sp) << 9;
        let mut frame = [0; 8];
        frame[..4].copy_from_slice(&self.registers[..4]);
        frame[4..].copy_from_slice(&[
            self.registers[12],
            self.registers[14],
            self.pc(),
            self.xpsr() | alignment_flag,
        ]);
        for i in 0..words {
            bus.check_write(address.wrapping_add(i * 4), Width::Word)?;
        }
        for (i, value) in frame.into_iter().enumerate() {
            bus.write(address.wrapping_add(i as u32 * 4), Width::Word, value)?;
        }
        if extended {
            for register in 0..16 {
                bus.write(
                    address.wrapping_add(32 + register * 4),
                    Width::Word,
                    self.float_bits(register as usize, false) as u32,
                )?;
            }
            bus.write(address.wrapping_add(96), Width::Word, self.fpscr)?;
            bus.write(address.wrapping_add(100), Width::Word, 0)?;
        }
        let handler = self.xpsr & 0x1ff != 0;
        let psp = !handler && self.control & 2 != 0;
        self.write(13, address);
        let return_address = if handler {
            0xffff_fff1
        } else if psp {
            0xffff_fffd
        } else {
            0xffff_fff9
        };
        self.write(
            14,
            if extended {
                return_address & !0x10
            } else {
                return_address
            },
        );
        self.write(15, target);
        self.xpsr = (self.xpsr & !0x1ff) | u32::from(number);
        self.it = 0;
        self.control &= !4;
        self.exclusive = None;
        bus.ack_exception(number);
        self.sync_core(bus);
        Ok(())
    }

    fn return_from_interrupt(&mut self, bus: &Bus) -> Result<(), CpuError> {
        let returning_from_nmi = self.xpsr & 0x1ff == 2;
        let return_address = self.pc();
        let returning_to_handler = return_address & 8 == 0;
        let psp = return_address & 4 != 0;
        let extended = return_address & 0x10 == 0;
        let address = if psp { self.psp } else { self.msp };
        let mut frame = [0; 8];
        for (index, value) in frame.iter_mut().enumerate() {
            *value = bus.read(address.wrapping_add(index as u32 * 4), Width::Word)?;
        }
        if extended {
            for register in 0..16 {
                let value = bus.read(address.wrapping_add(32 + register * 4), Width::Word)?;
                self.set_float_bits(register as usize, false, u64::from(value));
            }
            self.fpscr = bus.read(address.wrapping_add(96), Width::Word)?;
        }
        self.registers[..4].copy_from_slice(&frame[..4]);
        self.write(12, frame[4]);
        self.write(14, frame[5]);
        self.write(15, frame[6]);
        self.it = (((frame[7] >> 25) & 3) | ((frame[7] >> 8) & 0xfc)) as u8;
        self.xpsr = frame[7] & (N | Z | C | V | T | Q | 0x1ff);
        if !returning_to_handler {
            self.control = (self.control & 1) | (u32::from(psp) * 2);
        }
        self.control = (self.control & !4) | (u32::from(extended) << 2);
        self.write(
            13,
            address.wrapping_add(
                (if extended { 104 } else { 32 }) + if frame[7] & (1 << 9) != 0 { 4 } else { 0 },
            ),
        );
        bus.set_active_exception((self.xpsr & 0x1ff) as u16);
        self.exclusive = None;
        if !returning_from_nmi {
            self.exception_masks &= !FAULTMASK;
        }
        Ok(())
    }

    fn write_exception_masks(&mut self, mut mask: u32, value: u32) {
        let active = self.xpsr & 0x1ff;
        if active == 0 && self.control & 1 != 0 {
            return;
        }
        if matches!(active, 2 | 3) && value & FAULTMASK != 0 {
            mask &= !FAULTMASK;
        }
        self.exception_masks = (self.exception_masks & !mask) | (value & mask);
    }

    /// The banked SP register that `sp` reads, for native code.
    fn stack_pointer(&mut self) -> *mut u32 {
        if self.control & 2 == 0 || self.xpsr & 0x1ff != 0 {
            &raw mut self.msp
        } else {
            &raw mut self.psp
        }
    }

    fn sp(&self) -> u32 {
        if self.control & 2 == 0 || self.xpsr & 0x1ff != 0 {
            self.msp
        } else {
            self.psp
        }
    }

    fn operand_register(&self, index: usize, pc: u32) -> u32 {
        match index {
            13 => self.sp(),
            15 => pc.wrapping_add(4),
            _ => self.registers[index],
        }
    }

    fn operand(&self, operand: Operand, pc: u32) -> u32 {
        self.operand_with_carry(operand, pc).0
    }

    fn operand_with_carry(&self, operand: Operand, pc: u32) -> (u32, bool) {
        match operand {
            Operand::Reg(index) => (self.operand_register(index, pc), self.flag(C)),
            Operand::Imm(value) => (value, self.flag(C)),
            Operand::Expanded(value, carry) => (value, carry),
            Operand::Shifted(index, op, count) => {
                shift(op, self.operand_register(index, pc), count, self.flag(C))
            }
        }
    }

    fn write(&mut self, register: usize, value: u32) {
        match register {
            13 if self.control & 2 == 0 || self.xpsr & 0x1ff != 0 => self.msp = value & !3,
            13 => self.psp = value & !3,
            15 => self.registers[15] = value & !1,
            _ => self.registers[register] = value,
        }
    }

    #[inline]
    fn stack_word(
        &mut self,
        bus: &mut Bus,
        reg: usize,
        offset: u32,
        load: bool,
    ) -> Result<(), CpuError> {
        let address = self.sp().wrapping_add(offset);
        if self.kind == CpuType::CortexM0 && address & 3 != 0 {
            return Err(CpuError::Misaligned(address));
        }
        if load {
            self.registers[reg] = bus.read(address, Width::Word)?;
        } else {
            bus.write(address, Width::Word, self.registers[reg])?;
        }
        Ok(())
    }

    fn exchange(&mut self, target: u32) -> Result<(), CpuError> {
        if target & 1 == 0 {
            return Err(CpuError::InvalidThumbTarget(target));
        }
        self.write(15, target);
        Ok(())
    }

    fn execute(
        &mut self,
        bus: &mut Bus,
        pc: u32,
        instruction: Instruction,
        unsupported: impl Fn() -> CpuError,
    ) -> Result<StepOutcome, CpuError> {
        match instruction {
            Instruction::Float(instruction) => {
                if !bus.fpu_enabled() {
                    return Err(unsupported());
                }
                self.float(instruction, bus, pc)?;
                if bus.automatic_fp_context() {
                    self.control |= 4;
                }
            }
            Instruction::Alu {
                op,
                dst,
                lhs,
                rhs,
                flags,
            } => {
                let left = self.operand_register(lhs, pc);
                let (right, carry) = self.operand_with_carry(rhs, pc);
                self.alu(op, dst, left, right, flags);
                if flags
                    && matches!(
                        op,
                        Alu::And
                            | Alu::Xor
                            | Alu::Tst
                            | Alu::Teq
                            | Alu::Orr
                            | Alu::Orn
                            | Alu::Bic
                            | Alu::Mvn
                            | Alu::Mov
                    )
                {
                    self.set_flags(C, u32::from(carry) * C);
                }
            }
            Instruction::Transfer {
                reg,
                base,
                offset,
                width,
                load,
                signed,
            } => {
                let mut start = self.operand_register(base, pc);
                if base == 15 {
                    start &= !3;
                }
                let address = start.wrapping_add(self.operand(offset, pc));
                if self.kind == CpuType::CortexM0 && !address.is_multiple_of(width.bytes()) {
                    return Err(CpuError::Misaligned(address));
                }
                if load {
                    let value = bus.read(address, width)?;
                    let value = match (signed, width) {
                        (true, Width::Byte) => (value as i8 as i32) as u32,
                        (true, Width::Half) => (value as i16 as i32) as u32,
                        _ => value,
                    };
                    self.write(reg, value);
                } else {
                    bus.write(address, width, self.operand_register(reg, pc))?;
                }
            }
            Instruction::UnprivilegedTransfer {
                reg,
                base,
                offset,
                width,
                load,
                signed,
            } => {
                let address = self.registers[base].wrapping_add(offset);
                if load {
                    let value = bus.unprivileged(|bus| bus.read(address, width))?;
                    let value = match (signed, width) {
                        (true, Width::Byte) => value as i8 as i32 as u32,
                        (true, Width::Half) => value as i16 as i32 as u32,
                        _ => value,
                    };
                    self.write(reg, value);
                } else {
                    let value = self.registers[reg];
                    bus.unprivileged(|bus| bus.write(address, width, value))?;
                }
            }
            Instruction::LoadExclusive {
                reg,
                base,
                offset,
                width,
            } => {
                let address = self.registers[base].wrapping_add(offset);
                // Exclusive accesses fault when unaligned, whatever CCR.UNALIGN_TRP.
                if !address.is_multiple_of(width.bytes()) {
                    return Err(CpuError::Misaligned(address));
                }
                let value = bus.read(address, width)?;
                self.exclusive = Some((address, width));
                self.write(reg, value);
            }
            Instruction::StoreExclusive {
                status,
                reg,
                base,
                offset,
                width,
            } => {
                let address = self.registers[base].wrapping_add(offset);
                if !address.is_multiple_of(width.bytes()) {
                    return Err(CpuError::Misaligned(address));
                }
                let tagged = self.exclusive == Some((address, width));
                if tagged {
                    bus.write(address, width, self.registers[reg])?;
                }
                self.exclusive = None;
                self.write(status, u32::from(!tagged));
            }
            Instruction::ClearExclusive => self.exclusive = None,
            Instruction::Address { dst, base, offset } => {
                let address = self.operand_register(base, pc) & !3;
                self.write(dst, address.wrapping_add(offset));
            }
            Instruction::WideTransfer {
                reg,
                base,
                offset,
                width,
                load,
                signed,
                add,
                pre,
                writeback,
            } => {
                let offset = self.operand(offset, pc);
                let start = self.operand_register(base, pc);
                let start = if base == 15 { start & !3 } else { start };
                let end = if add {
                    start.wrapping_add(offset)
                } else {
                    start.wrapping_sub(offset)
                };
                let address = if pre { end } else { start };
                if load {
                    let value = bus.read(address, width)?;
                    let value = match (signed, width) {
                        (true, Width::Byte) => value as i8 as i32 as u32,
                        (true, Width::Half) => value as i16 as i32 as u32,
                        _ => value,
                    };
                    if reg == 15 {
                        self.exchange(value)?;
                    } else {
                        self.write(reg, value);
                    }
                } else {
                    bus.write(address, width, self.operand_register(reg, pc))?;
                }
                if writeback {
                    self.write(base, end);
                }
            }
            Instruction::Branch {
                displacement,
                condition,
                link,
            } => {
                if condition.is_none_or(|cond| self.condition_met(cond)) {
                    if link {
                        self.write(14, self.pc() | 1);
                    }
                    self.write(15, pc.wrapping_add(4).wrapping_add(displacement));
                }
            }
            Instruction::DualTransfer {
                reg,
                second,
                base,
                offset,
                load,
                pre,
                writeback,
            } => {
                let start = self.operand_register(base, pc);
                let start = if base == 15 { start & !3 } else { start };
                let end = start.wrapping_add(offset);
                let address = if pre { end } else { start };
                if address & 3 != 0 {
                    return Err(CpuError::Misaligned(address));
                }
                let other_address = address.wrapping_add(4);
                if load {
                    let first = bus.read(address, Width::Word)?;
                    let other = bus.read(other_address, Width::Word)?;
                    self.write(reg, first);
                    self.write(second, other);
                } else {
                    bus.check_write(address, Width::Word)?;
                    bus.check_write(other_address, Width::Word)?;
                    bus.write(address, Width::Word, self.registers[reg])?;
                    bus.write(other_address, Width::Word, self.registers[second])?;
                }
                if writeback {
                    self.write(base, end);
                }
            }
            Instruction::Exchange { reg, link } => {
                let target = self.operand_register(reg, pc);
                if link {
                    self.write(14, self.pc() | 1);
                }
                self.exchange(target)?;
            }
            Instruction::CompareBranch {
                reg,
                nonzero,
                displacement,
            } => {
                if (self.registers[reg] != 0) == nonzero {
                    self.write(15, pc.wrapping_add(4).wrapping_add(displacement));
                }
            }
            Instruction::TableBranch { base, index, half } => {
                let width = if half { Width::Half } else { Width::Byte };
                let table = self.operand_register(base, pc);
                let address = table.wrapping_add(self.registers[index].wrapping_mul(width.bytes()));
                let displacement = bus.read(address, width)? * 2;
                self.write(15, pc.wrapping_add(4).wrapping_add(displacement));
            }
            Instruction::Stack { registers, pop } => {
                let sp = self.sp();
                let size = registers.count_ones() * 4;
                let start = if pop { sp } else { sp.wrapping_sub(size) };
                self.transfer_multiple(bus, start, registers, pop)?;
                self.write(13, if pop { sp.wrapping_add(size) } else { start });
            }
            Instruction::Multiple {
                registers,
                base,
                load,
            } => {
                let address = self.registers[base];
                self.transfer_multiple(bus, address, registers, load)?;
                if !load || registers & (1 << base) == 0 {
                    self.write(base, address.wrapping_add(registers.count_ones() * 4));
                }
            }
            Instruction::WideMultiple {
                registers,
                base,
                load,
                decrement,
                writeback,
            } => {
                let base_value = self.operand_register(base, pc);
                let size = registers.count_ones() * 4;
                let address = if decrement {
                    base_value.wrapping_sub(size)
                } else {
                    base_value
                };
                self.transfer_multiple(bus, address, registers, load)?;
                if writeback {
                    self.write(
                        base,
                        if decrement {
                            address
                        } else {
                            address.wrapping_add(size)
                        },
                    );
                }
            }
            Instruction::Adjust {
                op,
                dst,
                src,
                rotate,
                add,
            } => {
                let value = self.registers[src].rotate_right(rotate);
                let result = match op {
                    Adjust::Sxth => value as i16 as i32 as u32,
                    Adjust::Sxtb => value as i8 as i32 as u32,
                    Adjust::Uxth => value & 0xffff,
                    Adjust::Uxtb => value & 0xff,
                    Adjust::Rev => value.swap_bytes(),
                    Adjust::Rev16 => value.swap_bytes().rotate_left(16),
                    Adjust::Rbit => value.reverse_bits(),
                    Adjust::Revsh => (value as u16).swap_bytes() as i16 as i32 as u32,
                };
                let result =
                    result.wrapping_add(add.map_or(0, |register| self.registers[register]));
                self.write(dst, result);
            }
            Instruction::ParallelArithmetic {
                op,
                lanes,
                signed,
                dst,
                lhs,
                rhs,
            } => {
                let (result, ge) =
                    parallel(op, lanes, signed, self.registers[lhs], self.registers[rhs]);
                if lanes == Lanes::Wrap {
                    self.xpsr = (self.xpsr & !GE) | ge << 16;
                }
                self.write(dst, result);
            }
            Instruction::Saturate {
                dst,
                src,
                shift,
                arithmetic,
                bits,
                signed,
            } => {
                let value = self.registers[src];
                let value = if arithmetic {
                    i64::from((value as i32) >> shift)
                } else {
                    i64::from((value << shift) as i32)
                };
                let (low, high) = if signed {
                    (-(1i64 << (bits - 1)), (1i64 << (bits - 1)) - 1)
                } else {
                    (0, (1i64 << bits) - 1)
                };
                let result = value.clamp(low, high);
                if result != value {
                    self.xpsr |= Q;
                }
                self.write(dst, result as u32);
            }
            Instruction::SaturatingArithmetic {
                dst,
                lhs,
                rhs,
                double,
                subtract,
            } => {
                let lhs = i64::from(self.registers[lhs] as i32);
                let rhs = i64::from(self.registers[rhs] as i32) << u32::from(double);
                let clamp = |value: i64| value.clamp(i64::from(i32::MIN), i64::from(i32::MAX));
                let operand = clamp(rhs);
                let result = if subtract {
                    lhs - operand
                } else {
                    lhs + operand
                };
                let saturated = clamp(result);
                if operand != rhs || saturated != result {
                    self.xpsr |= Q;
                }
                self.write(dst, saturated as u32);
            }
            Instruction::WideMove { dst, imm, top } => {
                let value = if top {
                    (self.registers[dst] & 0xffff) | (imm << 16)
                } else {
                    imm
                };
                self.write(dst, value);
            }
            Instruction::Divide {
                dst,
                lhs,
                rhs,
                signed,
            } => {
                let left = self.registers[lhs];
                let right = self.registers[rhs];
                let result = if right == 0 {
                    0
                } else if signed {
                    (left as i32).wrapping_div(right as i32) as u32
                } else {
                    left / right
                };
                self.write(dst, result);
            }
            Instruction::LongMultiply {
                low,
                high,
                lhs,
                rhs,
                signed,
                accumulate,
            } => {
                let left = self.registers[lhs];
                let right = self.registers[rhs];
                let product = if signed {
                    (i64::from(left as i32) * i64::from(right as i32)) as u64
                } else {
                    u64::from(left) * u64::from(right)
                };
                let previous = if accumulate {
                    (u64::from(self.registers[high]) << 32) | u64::from(self.registers[low])
                } else {
                    0
                };
                let output = product.wrapping_add(previous);
                self.write(low, output as u32);
                self.write(high, (output >> 32) as u32);
            }
            Instruction::MostSignificantMultiply {
                dst,
                lhs,
                rhs,
                acc,
                subtract,
                round,
            } => {
                let product =
                    i64::from(self.registers[lhs] as i32) * i64::from(self.registers[rhs] as i32);
                let addend = acc.map_or(0, |index| i64::from(self.registers[index] as i32) << 32);
                let mut result = if subtract {
                    addend.wrapping_sub(product)
                } else {
                    addend.wrapping_add(product)
                };
                if round {
                    result = result.wrapping_add(0x8000_0000);
                }
                self.write(dst, (result >> 32) as u32);
            }
            Instruction::Multiply {
                dst,
                lhs,
                rhs,
                acc,
                halfwords,
                subtract,
            } => {
                let left = self.registers[lhs];
                let right = self.registers[rhs];
                let addend = acc.map_or(0, |index| self.registers[index]);
                let result = if let Some((upper_left, upper_right)) = halfwords {
                    let signed_half =
                        |value: u32, upper| ((value >> if upper { 16 } else { 0 }) as i16) as i32;
                    let product = signed_half(left, upper_left) * signed_half(right, upper_right);
                    let (result, overflow) = product.overflowing_add(addend as i32);
                    if overflow {
                        self.xpsr |= Q;
                    }
                    result as u32
                } else {
                    let product = left.wrapping_mul(right);
                    if subtract {
                        addend.wrapping_sub(product)
                    } else {
                        addend.wrapping_add(product)
                    }
                };
                self.write(dst, result);
            }
            Instruction::BitField {
                dst,
                src,
                lsb,
                count,
                signed,
                insert,
            } => {
                let mask = u32::MAX >> (32 - count);
                let source = self.registers[src];
                let result = if insert {
                    let source = if src == 15 { 0 } else { source };
                    (self.registers[dst] & !(mask << lsb)) | ((source & mask) << lsb)
                } else if signed {
                    ((((source >> lsb) << (32 - count)) as i32) >> (32 - count)) as u32
                } else {
                    (source >> lsb) & mask
                };
                self.write(dst, result);
            }
            Instruction::ReadSpecial { dst, special } => {
                let value = match special {
                    0 | 2 => self.xpsr & (N | Z | C | V | Q),
                    1 | 3 => self.xpsr & (N | Z | C | V | Q | 0x1ff),
                    5 | 7 => self.xpsr & 0x1ff,
                    6 => 0,
                    8 => self.msp,
                    9 => self.psp,
                    16 => self.primask(),
                    17 | 18 if self.kind == CpuType::CortexM7 => u32::from(self.basepri),
                    19 if self.kind == CpuType::CortexM7 => {
                        if self.xpsr & 0x1ff == 0 && self.control & 1 != 0 {
                            0
                        } else {
                            self.faultmask()
                        }
                    }
                    20 => self.control,
                    _ => return Err(unsupported()),
                };
                self.write(dst, value);
            }
            Instruction::WriteSpecial { src, special } => {
                let value = self.registers[src];
                match special {
                    0..=3 => self.set_flags(N | Z | C | V | Q, value),
                    5..=7 => {}
                    8 => self.msp = value & !3,
                    9 => self.psp = value & !3,
                    16 => self.write_exception_masks(PRIMASK, value),
                    17 if self.kind == CpuType::CortexM7 => self.basepri = value as u8 & 0xf0,
                    18 if self.kind == CpuType::CortexM7 => {
                        let value = value as u8 & 0xf0;
                        if value != 0 && (self.basepri == 0 || value < self.basepri) {
                            self.basepri = value;
                        }
                    }
                    19 if self.kind == CpuType::CortexM7 => {
                        self.write_exception_masks(FAULTMASK, (value & 1) << 1);
                    }
                    20 => self.control = value & if self.kind == CpuType::CortexM7 { 7 } else { 2 },
                    _ => return Err(unsupported()),
                }
                self.sync_core(bus);
            }
            Instruction::InterruptMask { mask, disabled } => {
                self.write_exception_masks(u32::from(mask), if disabled { u32::MAX } else { 0 });
                self.sync_core(bus);
            }
            Instruction::It(state) => {
                if self.it != 0 {
                    return Err(unsupported());
                }
                self.it = state;
            }
            Instruction::CountLeadingZeros { dst, src } => {
                self.write(dst, self.registers[src].leading_zeros());
            }
            Instruction::Nop => {}
            Instruction::Break(immediate) => return Ok(StepOutcome::Breakpoint(immediate)),
            Instruction::SupervisorCall => {
                let vectors = bus.vector_base().ok_or_else(&unsupported)?;
                let active = (self.xpsr & 0x1ff) as u16;
                // At priority -1 or -2 even the HardFault an SVC escalates to
                // cannot be taken.
                if self.faultmask() != 0 || matches!(active, 2 | 3) {
                    return Err(self.lock_up(active, unsupported()));
                }
                let exception =
                    bus.supervisor_call_exception(active, self.exception_masks, self.basepri);
                self.enter_exception(bus, vectors, exception)?;
            }
            Instruction::Wait { event } => {
                if bus.vector_base().is_some() && (!event || !bus.take_event()) {
                    self.wait_for_event = Some(event);
                }
            }
            Instruction::SendEvent => bus.event(),
        }
        Ok(StepOutcome::Executed)
    }

    fn transfer_multiple(
        &mut self,
        bus: &mut Bus,
        start: u32,
        registers: u16,
        load: bool,
    ) -> Result<(), CpuError> {
        if !start.is_multiple_of(4) {
            return Err(CpuError::Misaligned(start));
        }
        let transfers = || {
            (0..16)
                .filter(|&reg| registers & (1 << reg) != 0)
                .enumerate()
                .map(|(index, reg)| (start.wrapping_add(index as u32 * 4), reg))
        };
        if !load {
            for (address, _) in transfers() {
                bus.check_write(address, Width::Word)?;
            }
        }
        for (address, register) in transfers() {
            if load {
                let value = bus.read(address, Width::Word)?;
                if register == 15 {
                    self.exchange(value)?;
                } else {
                    self.write(register, value);
                }
            } else {
                bus.write(address, Width::Word, self.registers[register])?;
            }
        }
        Ok(())
    }

    fn condition_met(&self, cond: u8) -> bool {
        let (n, z, c, v) = (self.flag(N), self.flag(Z), self.flag(C), self.flag(V));
        let positive = match cond >> 1 {
            0 => z,
            1 => c,
            2 => n,
            3 => v,
            4 => c && !z,
            5 => n == v,
            6 => !z && n == v,
            _ => unreachable!("decoder accepts conditions 0 to 13"),
        };
        positive ^ (cond & 1 != 0)
    }

    fn flag(&self, bit: u32) -> bool {
        self.xpsr & bit != 0
    }

    fn set_flags(&mut self, mask: u32, value: u32) {
        self.xpsr = (self.xpsr & !mask) | (value & mask);
    }

    fn thumb_arithmetic(&mut self, first: u16, flags: bool) {
        let low = |shift: u32| usize::from((first >> shift) & 7);
        if first >> 11 == 3 {
            let operand = low(6);
            let right = if first & 0x400 == 0 {
                self.registers[operand]
            } else {
                operand as u32
            };
            let op = if first & 0x200 == 0 {
                Alu::Add
            } else {
                Alu::Sub
            };
            self.alu(op, low(0), self.registers[low(3)], right, flags);
        } else if first >> 12 == 3 {
            let dst = low(8);
            let op = if first & 0x800 == 0 {
                Alu::Add
            } else {
                Alu::Sub
            };
            self.alu(op, dst, self.registers[dst], u32::from(first as u8), flags);
        } else {
            let left = self.registers[low(0)];
            let right = self.registers[low(3)];
            self.alu(Alu::Cmp, low(0), left, right, true);
        }
    }

    fn alu(&mut self, op: Alu, dst: usize, left: u32, right: u32, flags: bool) {
        use Alu::*;
        let carry_in = self.flag(C);
        let (result, carry, overflow) = match op {
            Add | Cmn => add_with_carry(left, right, false),
            Adc => add_with_carry(left, right, carry_in),
            Sub | Cmp => add_with_carry(left, !right, true),
            Sbc => add_with_carry(left, !right, carry_in),
            Neg => add_with_carry(0, !right, true),
            Rsb => add_with_carry(right, !left, true),
            Lsl | Lsr | Asr | Ror => {
                let (result, carry) = shift(op, left, right & 0xff, carry_in);
                (result, carry, self.flag(V))
            }
            _ => {
                let result = match op {
                    And | Tst => left & right,
                    Xor | Teq => left ^ right,
                    Orr => left | right,
                    Orn => left | !right,
                    Pkhbt => (left & 0xffff) | (right & 0xffff_0000),
                    Pkhtb => (left & 0xffff_0000) | (right & 0xffff),
                    Uqsub16 => {
                        (left & 0xffff).saturating_sub(right & 0xffff)
                            | ((left >> 16).saturating_sub(right >> 16) << 16)
                    }
                    Bic => left & !right,
                    Mvn => !right,
                    Mul => left.wrapping_mul(right),
                    Mov => right,
                    _ => unreachable!("other operations are handled above"),
                };
                (result, carry_in, self.flag(V))
            }
        };
        if flags {
            let nzcv = (result & N)
                | (u32::from(result == 0) * Z)
                | (u32::from(carry) * C)
                | (u32::from(overflow) * V);
            self.set_flags(N | Z | C | V, nzcv);
        }
        if !matches!(op, Tst | Teq | Cmp | Cmn) {
            self.write(dst, result);
        }
    }
}

fn is_exception_return(pc: u32) -> bool {
    matches!(pc | 0x10, 0xffff_fff0 | 0xffff_fff8 | 0xffff_fffc)
}

fn add_with_carry(left: u32, right: u32, carry: bool) -> (u32, bool, bool) {
    let wide = u64::from(left) + u64::from(right) + u64::from(carry);
    let result = wide as u32;
    let overflow = ((left ^ result) & (right ^ result) & N) != 0;
    (result, wide > u64::from(u32::MAX), overflow)
}

fn shift(op: Alu, value: u32, count: u32, carry: bool) -> (u32, bool) {
    if count == 0 {
        return (value, carry);
    }
    match op {
        Alu::Lsl => (
            value.checked_shl(count).unwrap_or(0),
            count <= 32 && (value >> (32 - count)) & 1 != 0,
        ),
        Alu::Lsr => (
            value.checked_shr(count).unwrap_or(0),
            count <= 32 && (value >> (count - 1)) & 1 != 0,
        ),
        Alu::Asr => {
            let result = ((value as i32) >> count.min(31)) as u32;
            (result, (value >> (count - 1).min(31)) & 1 != 0)
        }
        Alu::Ror => {
            let result = value.rotate_right(count);
            (result, result & N != 0)
        }
        Alu::Rrx => ((u32::from(carry) << 31) | (value >> 1), value & 1 != 0),
        _ => unreachable!("only shift operations reach this function"),
    }
}

/// A parallel add/subtract on the bytes or halfwords of `lhs` and `rhs`: the result, and the
/// GE bits (one per byte, both bytes of a halfword together) a plain one sets.
fn parallel(op: Parallel, lanes: Lanes, signed: bool, lhs: u32, rhs: u32) -> (u32, u32) {
    let width = if matches!(op, Parallel::Add8 | Parallel::Sub8) {
        8
    } else {
        16
    };
    let mask = (1u32 << width) - 1;
    let lane = |value: u32, index: u32| {
        let raw = (value >> (index * width)) & mask;
        if signed {
            i64::from(((raw << (32 - width)) as i32) >> (32 - width))
        } else {
            i64::from(raw)
        }
    };
    let (low, high) = if signed {
        (-(1i64 << (width - 1)), (1i64 << (width - 1)) - 1)
    } else {
        (0, i64::from(mask))
    };
    let (mut result, mut ge) = (0, 0);
    for index in 0..32 / width {
        let (other, subtract) = match op {
            Parallel::Asx => (1 - index, index == 0),
            Parallel::Sax => (1 - index, index == 1),
            Parallel::Sub8 | Parallel::Sub16 => (index, true),
            Parallel::Add8 | Parallel::Add16 => (index, false),
        };
        let (left, right) = (lane(lhs, index), lane(rhs, other));
        let value = if subtract { left - right } else { left + right };
        let out = match lanes {
            Lanes::Wrap => value,
            Lanes::Saturate => value.clamp(low, high),
            Lanes::Halve => value >> 1,
        };
        result |= (out as u32 & mask) << (index * width);
        // Signed lanes and unsigned differences: not negative; unsigned sums: a carry out.
        if if signed || subtract {
            value >= 0
        } else {
            value > high
        } {
            ge |= ((1 << (width / 8)) - 1) << (index * width / 8);
        }
    }
    (result, ge)
}
