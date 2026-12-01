//! Native code for hot decoded blocks, generated with Cranelift.
//!
//! Every exit leaves the core exactly where the interpreter would: same
//! registers, flags, PC, memory and cycle count. Instructions without native
//! code run through the interpreter one at a time from inside the block, so
//! their semantics live in one place.

use std::mem::{offset_of, transmute};

use cranelift_codegen::{
    Context,
    ir::{
        AbiParam, InstBuilder, MemFlagsData, SigRef, Signature, Type, Value,
        condcodes::IntCC,
        types::{I32, I64},
    },
    isa::TargetFrontendConfig,
    settings::{self, Configurable},
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{Module, default_libcall_names};

use super::{
    Block, C, Cpu, CpuError, N, StepOutcome, V, Z,
    decode::{Adjust, Alu, Instruction, Operand},
};
use crate::memory::{Bus, Width};

/// Runs a compiled block. The caller guarantees the whole block fits in the
/// step budget and before the next interrupt check. Returns how many instructions it processed, including the last one, whose
/// outcome is in `Run::result` unless it is plain `Executed`. The core's PC
/// is current on return.
pub(super) type BlockFn = unsafe extern "C" fn(*mut Cpu, *mut Run) -> u32;

/// State a compiled block and its helpers share for one run.
#[repr(C)]
pub(super) struct Run {
    /// The banked stack pointer selected when the block started.
    pub(super) sp: *mut u32,
    /// The board clock and `Bus::retire_state`: board ticks per core cycle
    /// and the uncounted fraction of a tick.
    pub(super) cycles: *mut u64,
    pub(super) scale: *const u64,
    pub(super) fraction: *mut u64,
    pub(super) bus: *mut Bus,
    pub(super) block: *const Block,
    pub(super) idle_ticks: u64,
    pub(super) result: Option<Result<StepOutcome, CpuError>>,
    pub(super) tlb: *mut Tlb,
    /// `Bus::access_epoch` when the block started; a change ends it.
    pub(super) access_epoch: u64,
}

const TLB_SLOTS: usize = 256;

#[repr(C)]
#[derive(Clone, Copy)]
struct TlbEntry {
    /// Guest page number; `u32::MAX` never matches.
    tag: u32,
    host: *mut u8,
}

/// Guest RAM pages that native loads and stores reach without the bus.
#[repr(C)]
pub(super) struct Tlb {
    read: [TlbEntry; TLB_SLOTS],
    write: [TlbEntry; TLB_SLOTS],
    epoch: u64,
    // Pages known not to qualify, per table, so device polling does not
    // retry `fast_page` on every access.
    refused: [[u32; TLB_SLOTS]; 2],
}

impl Tlb {
    pub(super) fn new() -> Box<Self> {
        let empty = TlbEntry {
            tag: u32::MAX,
            host: std::ptr::null_mut(),
        };
        Box::new(Self {
            read: [empty; TLB_SLOTS],
            write: [empty; TLB_SLOTS],
            epoch: u64::MAX,
            refused: [[u32::MAX; TLB_SLOTS]; 2],
        })
    }

    /// Forget every page if the bus may have moved or freed one.
    pub(super) fn sync(&mut self, bus: &Bus) {
        if self.epoch != bus.memory_epoch() {
            for entry in self.read.iter_mut().chain(&mut self.write) {
                entry.tag = u32::MAX;
            }
            self.refused = [[u32::MAX; TLB_SLOTS]; 2];
            self.epoch = bus.memory_epoch();
        }
    }

    fn fill(&mut self, bus: &mut Bus, address: u32, write: bool) {
        self.sync(bus);
        let page = address >> 12;
        let slot = page as usize % TLB_SLOTS;
        let refused = &mut self.refused[usize::from(write)][slot];
        if *refused == page {
            return;
        }
        match bus.fast_page(address, write) {
            Some(host) => {
                let table = if write { &mut self.write } else { &mut self.read };
                table[slot] = TlbEntry { tag: page, host };
            }
            None => *refused = page,
        }
    }
}

// The TLB only holds pointers into the bus that owns it.
unsafe impl Send for Tlb {}

/// Memory helper status when the access faulted and the instruction did not
/// run.
const FAULT: u32 = u32::MAX;


pub(super) struct Jit {
    module: JITModule,
    context: Context,
    builder: FunctionBuilderContext,
    pub(super) compiled: usize,
}

// The module is only used through the block cache that owns it.
unsafe impl Send for Jit {}

impl Jit {
    pub(super) fn new() -> Option<Self> {
        let mut flags = settings::builder();
        flags.set("opt_level", "none").ok()?;
        flags.set("is_pic", "false").ok()?;
        flags.set("enable_verifier", "false").ok()?;
        flags.set("regalloc_algorithm", "single_pass").ok()?;
        flags.set("use_colocated_libcalls", "false").ok()?;
        let isa = cranelift_native::builder()
            .ok()?
            .finish(settings::Flags::new(flags))
            .ok()?;
        let module = JITModule::new(JITBuilder::with_isa(isa, default_libcall_names()));
        Some(Self {
            context: module.make_context(),
            builder: FunctionBuilderContext::new(),
            module,
            compiled: 0,
        })
    }

    /// Compile `block`, or `None` when nothing in it has native code.
    pub(super) fn compile(&mut self, block: &Block) -> Option<BlockFn> {
        if !block
            .entries
            .iter()
            .any(|entry| native(entry.first, entry.instruction))
        {
            return None;
        }
        let pointer = self.module.target_config().pointer_type();
        let signature = |params: &[Type], ret: Type| {
            let mut signature = self.module.make_signature();
            signature.params = params.iter().map(|&ty| AbiParam::new(ty)).collect();
            signature.returns = vec![AbiParam::new(ret)];
            signature
        };
        let function = signature(&[pointer, pointer], I32);
        let helpers = [
            signature(&[pointer, pointer, I32, I32], I32),
            signature(&[pointer, I32, I32, I32], I64),
            signature(&[pointer, I32, I32, I32, I32], I32),
            signature(&[pointer, I32, pointer, I32, I32, I32], I32),
        ];
        let id = self.module.declare_anonymous_function(&function).ok()?;
        self.context.func.signature = function;
        let config = self.module.target_config();
        {
            let builder = FunctionBuilder::new(&mut self.context.func, &mut self.builder);
            Gen::new(builder, pointer, helpers).block(block, config);
        }
        let defined = self.module.define_function(id, &mut self.context);
        self.module.clear_context(&mut self.context);
        defined.ok()?;
        self.module.finalize_definitions().ok()?;
        self.compiled += 1;
        // SAFETY: the function was generated with the `BlockFn` signature.
        Some(unsafe { transmute::<*const u8, BlockFn>(self.module.get_finalized_function(id)) })
    }
}

/// Whether an entry gets native code rather than an interpreter call.
fn native(first: u16, instruction: Option<Instruction>) -> bool {
    use Instruction::*;
    // `bne .-2` keeps the interpreter's busy-wait fast-forward, and UDF
    // encodings its undefined-instruction handling.
    if first == 0xd1fd || first & 0xff00 == 0xde00 || first & 0xfff0 == 0xf7f0 {
        return false;
    }
    match instruction {
        Some(Alu { op, dst, .. }) => {
            use self::Alu::*;
            (dst != 15 || matches!(op, Cmp | Cmn | Tst | Teq)) && !matches!(op, Rrx)
        }
        Some(Stack { .. } | Multiple { .. } | WideMultiple { .. }) => true,
        Some(Transfer { reg, .. } | WideTransfer { reg, .. }) => reg != 15,
        Some(
            Address { dst, .. }
            | Adjust { dst, .. }
            | WideMove { dst, .. }
            | Divide { dst, .. }
            | BitField { dst, .. }
            | CountLeadingZeros { dst, .. },
        ) => dst != 15,
        Some(Multiply { dst, halfwords, .. }) => dst != 15 && halfwords.is_none(),
        Some(LongMultiply { low, high, .. }) => low != 15 && high != 15,
        Some(Branch { .. } | CompareBranch { .. } | Nop | Exchange { .. }) => true,
        _ => false,
    }
}

/// Native instructions without memory access or control flow, which can run
/// conditionally inside an IT block.
fn pure(first: u16, instruction: Option<Instruction>) -> bool {
    use Instruction::*;
    native(first, instruction)
        && !matches!(
            instruction,
            Some(
                Transfer { .. }
                    | WideTransfer { .. }
                    | Branch { .. }
                    | CompareBranch { .. }
                    | Exchange { .. }
                    | Stack { .. }
                    | Multiple { .. }
                    | WideMultiple { .. }
            )
        )
}

/// `Cpu::step`'s IT state after one instruction.
fn advance_it(it: u8) -> u8 {
    if it & 7 == 0 {
        0
    } else {
        (it & 0xe0) | ((it << 1) & 0x1f)
    }
}

/// Whether an IT instruction at `index` can run natively: every instruction
/// it covers in this block is pure, except a final plain branch.
fn native_it(entries: &[super::Entry], index: usize, state: u8) -> bool {
    let covered = 4 - (state & 0xf).trailing_zeros() as usize;
    let end = (index + 1 + covered).min(entries.len());
    entries[index + 1..end].iter().enumerate().all(|(offset, entry)| {
        pure(entry.first, entry.instruction)
            || (native(entry.first, entry.instruction)
                && matches!(
                    entry.instruction,
                    Some(Instruction::Transfer { .. } | Instruction::WideTransfer { .. })
                ))
            || (offset + 1 == covered
                && matches!(
                    entry.instruction,
                    Some(Instruction::Branch {
                        condition: None,
                        link: false,
                        ..
                    })
                ))
    })
}

const REGISTERS: i32 = offset_of!(Cpu, registers) as i32;
const XPSR: i32 = offset_of!(Cpu, xpsr) as i32;
const IT: i32 = offset_of!(Cpu, it) as i32;

fn flags() -> MemFlagsData {
    MemFlagsData::trusted()
}

fn width_bytes(width: Width) -> i64 {
    i64::from(width.bytes())
}

/// Generates one block. Guest registers and xPSR are cached in SSA values and
/// written back at exits and before the interpreter helper. The main path is
/// straight-line; every exit branches off to its own returning block.
struct Gen<'a> {
    b: FunctionBuilder<'a>,
    pointer: Type,
    cpu: Value,
    run: Value,
    sp: Value,
    cycles: Value,
    step: SigRef,
    load: SigRef,
    store: SigRef,
    multiple: SigRef,
    /// Instructions retired since the clock was last advanced (I64).
    pending: Variable,
    scale: Value,
    fraction: Value,
    /// Instructions processed so far.
    count: u32,
    /// Cached registers; index 13 is the banked SP.
    regs: [Option<Value>; 16],
    dirty: u16,
    xpsr: Option<Value>,
    xpsr_dirty: bool,
    /// The IT state the interpreter would hold before the next instruction.
    it: u8,
    /// While emitting an IT-covered instruction: its condition, and the IT
    /// state to restore if it faults.
    guard: Option<(Value, u8)>,
}

impl<'a> Gen<'a> {
    fn new(mut b: FunctionBuilder<'a>, pointer: Type, helpers: [Signature; 4]) -> Self {
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let params = b.block_params(entry).to_vec();
        let (cpu, run) = (params[0], params[1]);
        let sp = b.ins().load(pointer, flags(), run, offset_of!(Run, sp) as i32);
        let cycles = b
            .ins()
            .load(pointer, flags(), run, offset_of!(Run, cycles) as i32);
        let scale = b
            .ins()
            .load(pointer, flags(), run, offset_of!(Run, scale) as i32);
        let fraction = b
            .ins()
            .load(pointer, flags(), run, offset_of!(Run, fraction) as i32);
        let pending = b.declare_var(I64);
        let zero = b.ins().iconst(I64, 0);
        b.def_var(pending, zero);
        let [step, load, store, multiple] = helpers.map(|signature| b.import_signature(signature));
        Self {
            b,
            pointer,
            cpu,
            run,
            sp,
            cycles,
            step,
            load,
            store,
            multiple,
            pending,
            scale,
            fraction,
            count: 0,
            regs: [None; 16],
            dirty: 0,
            xpsr: None,
            xpsr_dirty: false,
            it: 0,
            guard: None,
        }
    }

    fn block(mut self, block: &Block, config: TargetFrontendConfig) {
        let total = block.entries.len() as u32;
        let mut end = block.pc;
        let mut open = true;
        for (index, entry) in block.entries.iter().enumerate() {
            let (pc, next) = (entry.pc, entry.next);
            let left = total - index as u32 - 1;
            open = match entry.instruction {
                _ if self.it != 0 => {
                    self.conditional(entry, index as u32, pc, next, left);
                    true
                }
                Some(Instruction::It(state))
                    if native_it(&block.entries, index, state) =>
                {
                    self.it = state;
                    self.retire();
                    true
                }
                Some(instruction) if native(entry.first, entry.instruction) => {
                    self.native(instruction, index as u32, pc, next, left)
                }
                _ => {
                    self.interpret(index as u32, pc, left);
                    true
                }
            };
            if !open {
                break;
            }
            end = next;
        }
        if open {
            self.leave(Some(end), self.count);
        }
        self.b.seal_all_blocks();
        self.b.finalize(config);
    }

    // ---- Exits and bookkeeping ----

    fn i32(&mut self, value: u32) -> Value {
        self.b.ins().iconst(I32, i64::from(value as i32))
    }

    /// Store cached registers and flags that changed.
    fn spill(&mut self) {
        for index in 0..16 {
            if self.dirty & (1 << index) != 0 {
                let value = self.regs[index].unwrap();
                if index == 13 {
                    self.b.ins().store(flags(), value, self.sp, 0);
                } else {
                    self.b
                        .ins()
                        .store(flags(), value, self.cpu, REGISTERS + index as i32 * 4);
                }
            }
        }
        if self.xpsr_dirty {
            let value = self.xpsr.unwrap();
            self.b.ins().store(flags(), value, self.cpu, XPSR);
        }
    }

    /// The TLB entry for `address`: (tag, host page, guest page number).
    fn tlb_lookup(&mut self, address: Value, write: bool) -> (Value, Value, Value) {
        let page = self.b.ins().ushr_imm_s(address, 12);
        let slot = self.b.ins().band_imm_s(page, (TLB_SLOTS - 1) as i64);
        let slot = self.b.ins().uextend(I64, slot);
        let slot = self.b.ins().ishl_imm_s(slot, 4);
        let table = if write { TLB_SLOTS as i32 * 16 } else { 0 };
        let tlb = self
            .b
            .ins()
            .load(self.pointer, flags(), self.run, offset_of!(Run, tlb) as i32);
        let entry = self.b.ins().iadd(tlb, slot);
        let tag = self.b.ins().load(I32, flags(), entry, table);
        let host = self.b.ins().load(self.pointer, flags(), entry, table + 8);
        (tag, host, page)
    }

    fn add_pending(&mut self, instructions: i64) {
        let pending = self.b.use_var(self.pending);
        let pending = self.b.ins().iadd_imm_s(pending, instructions);
        self.b.def_var(self.pending, pending);
    }

    /// Advance the clock for pending instructions, one core cycle each at the
    /// current core clock, exactly like as many `Bus::instruction_retired`.
    fn flush_clock(&mut self) {
        let pending = self.b.use_var(self.pending);
        let scale = self.b.ins().load(I64, flags(), self.scale, 0);
        let fraction = self.b.ins().load(I64, flags(), self.fraction, 0);
        let ticks = self.b.ins().imul(pending, scale);
        let total = self.b.ins().iadd(fraction, ticks);
        let rest = self.b.ins().band_imm_s(total, 0xffff_ffff);
        self.b.ins().store(flags(), rest, self.fraction, 0);
        let whole = self.b.ins().ushr_imm_s(total, 32);
        let now = self.b.ins().load(I64, flags(), self.cycles, 0);
        let now = self.b.ins().iadd(now, whole);
        self.b.ins().store(flags(), now, self.cycles, 0);
        let zero = self.b.ins().iconst(I64, 0);
        self.b.def_var(self.pending, zero);
    }

    /// Write back state, optionally set PC, and return `count`.
    fn leave(&mut self, pc: Option<u32>, count: u32) {
        let pc = pc.map(|pc| self.i32(pc));
        self.leave_at(pc, count);
    }

    fn leave_at(&mut self, pc: Option<Value>, count: u32) {
        self.spill();
        self.flush_clock();
        if let Some(pc) = pc {
            self.b.ins().store(flags(), pc, self.cpu, REGISTERS + 15 * 4);
        }
        if self.it != 0 {
            let it = self.b.ins().iconst(cranelift_codegen::ir::types::I8, i64::from(self.it));
            self.b.ins().store(flags(), it, self.cpu, IT);
        }
        let count = self.i32(count);
        self.b.ins().return_(&[count]);
    }

    /// Leave when `condition` holds, retiring `extra` more instructions on
    /// the way out; then continue on the main path.
    fn leave_if(&mut self, condition: Value, pc: Option<u32>, count: u32, extra: i64) {
        let exit = self.b.create_block();
        let stay = self.b.create_block();
        self.b.ins().brif(condition, exit, &[], stay, &[]);
        self.b.switch_to_block(exit);
        if extra != 0 {
            self.add_pending(extra);
        }
        self.leave(pc, count);
        self.b.switch_to_block(stay);
    }

    fn retire(&mut self) {
        self.add_pending(1);
        self.count += 1;
    }

    fn call(&mut self, signature: SigRef, helper: i64, args: &[Value]) -> Value {
        let helper = self.b.ins().iconst(self.pointer, helper);
        let call = self.b.ins().call_indirect(signature, helper, args);
        self.b.inst_results(call)[0]
    }

    // ---- Interpreter fallback ----

    fn interpret(&mut self, index: u32, pc: u32, left: u32) {
        // The interpreter sees and may change all core state.
        self.spill();
        self.flush_clock();
        let pc_value = self.i32(pc);
        self.b
            .ins()
            .store(flags(), pc_value, self.cpu, REGISTERS + 15 * 4);
        let index = self.i32(index);
        let left = self.i32(left);
        let status = self.call(
            self.step,
            jit_step as *const () as i64,
            &[self.cpu, self.run, index, left],
        );
        self.regs = [None; 16];
        self.dirty = 0;
        self.xpsr = None;
        self.xpsr_dirty = false;
        self.count += 1;
        let done = self.b.ins().icmp_imm_s(IntCC::Equal, status, 0);
        // The interpreter already set PC and retired the instruction.
        self.leave_if(done, None, self.count, 0);
    }

    // ---- Registers and flags ----

    fn register(&mut self, index: usize) -> Value {
        if let Some(value) = self.regs[index] {
            return value;
        }
        let value = if index == 13 {
            self.b.ins().load(I32, flags(), self.sp, 0)
        } else {
            self.b
                .ins()
                .load(I32, flags(), self.cpu, REGISTERS + index as i32 * 4)
        };
        self.regs[index] = Some(value);
        value
    }

    /// `Cpu::operand_register`.
    fn operand(&mut self, index: usize, pc: u32) -> Value {
        match index {
            15 => self.i32(pc.wrapping_add(4)),
            _ => self.register(index),
        }
    }

    /// `Cpu::registers[index]` while executing: PC already holds `next`, and
    /// slot 13 is not the banked SP.
    fn raw(&mut self, index: usize, next: u32) -> Value {
        match index {
            15 => self.i32(next),
            13 => self
                .b
                .ins()
                .load(I32, flags(), self.cpu, REGISTERS + 13 * 4),
            _ => self.register(index),
        }
    }

    /// `Cpu::write` for any register but PC.
    fn write(&mut self, index: usize, value: Value) {
        let value = if index == 13 {
            self.b.ins().band_imm_s(value, !3)
        } else {
            value
        };
        self.regs[index] = Some(value);
        self.dirty |= 1 << index;
    }

    fn xpsr(&mut self) -> Value {
        if let Some(value) = self.xpsr {
            return value;
        }
        let value = self.b.ins().load(I32, flags(), self.cpu, XPSR);
        self.xpsr = Some(value);
        value
    }

    fn set_xpsr(&mut self, value: Value) {
        self.xpsr = Some(value);
        self.xpsr_dirty = true;
    }

    /// One xPSR bit as 0 or 1.
    fn flag(&mut self, bit: u32) -> Value {
        let xpsr = self.xpsr();
        let shifted = self
            .b
            .ins()
            .ushr_imm_s(xpsr, i64::from(bit.trailing_zeros()));
        self.b.ins().band_imm_s(shifted, 1)
    }

    /// Replace the bits in `mask` from 0/1 values.
    fn set_flags(&mut self, mask: u32, bits: &[(u32, Value)]) {
        let xpsr = self.xpsr();
        let mut value = self.b.ins().band_imm_s(xpsr, i64::from(!mask as i32));
        for &(bit, set) in bits {
            let shifted = self
                .b
                .ins()
                .ishl_imm_s(set, i64::from(bit.trailing_zeros()));
            value = self.b.ins().bor(value, shifted);
        }
        self.set_xpsr(value);
    }

    fn bool32(&mut self, condition: Value) -> Value {
        self.b.ins().uextend(I32, condition)
    }

    /// `Cpu::condition_met` as a truth value.
    fn condition(&mut self, cond: u8) -> Value {
        let n = self.flag(N);
        let z = self.flag(Z);
        let c = self.flag(C);
        let v = self.flag(V);
        let positive = match cond >> 1 {
            0 => z,
            1 => c,
            2 => n,
            3 => v,
            4 => {
                let not_z = self.b.ins().bxor_imm_s(z, 1);
                self.b.ins().band(c, not_z)
            }
            5 => {
                let differ = self.b.ins().bxor(n, v);
                self.b.ins().bxor_imm_s(differ, 1)
            }
            _ => {
                let differ = self.b.ins().bxor(n, v);
                let either = self.b.ins().bor(differ, z);
                self.b.ins().bxor_imm_s(either, 1)
            }
        };
        let truth = self.b.ins().bxor_imm_s(positive, i64::from(cond & 1));
        self.b.ins().icmp_imm_s(IntCC::NotEqual, truth, 0)
    }

    // ---- Arithmetic ----

    /// `add_with_carry` returning (result, carry, overflow) as 0/1 values.
    fn add_with_carry(&mut self, left: Value, right: Value, carry: Value) -> [Value; 3] {
        let ins = self.b.ins();
        let wide_left = ins.uextend(I64, left);
        let wide_right = self.b.ins().uextend(I64, right);
        let wide_carry = self.b.ins().uextend(I64, carry);
        let sum = self.b.ins().iadd(wide_left, wide_right);
        let sum = self.b.ins().iadd(sum, wide_carry);
        let result = self.b.ins().ireduce(I32, sum);
        let high = self.b.ins().ushr_imm_s(sum, 32);
        let carry = self.b.ins().ireduce(I32, high);
        let left_change = self.b.ins().bxor(left, result);
        let right_change = self.b.ins().bxor(right, result);
        let both = self.b.ins().band(left_change, right_change);
        let overflow = self.b.ins().ushr_imm_s(both, 31);
        [result, carry, overflow]
    }

    /// `shift` with a constant count.
    fn shift_const(&mut self, op: Alu, value: Value, count: u32, carry: Value) -> (Value, Value) {
        if count == 0 {
            return (value, carry);
        }
        let bit = |g: &mut Self, amount: u32| {
            let shifted = g.b.ins().ushr_imm_s(value, i64::from(amount));
            g.b.ins().band_imm_s(shifted, 1)
        };
        match op {
            Alu::Lsl => {
                let result = if count < 32 {
                    self.b.ins().ishl_imm_s(value, i64::from(count))
                } else {
                    self.i32(0)
                };
                let carry = if count <= 32 {
                    bit(self, 32 - count)
                } else {
                    self.i32(0)
                };
                (result, carry)
            }
            Alu::Lsr => {
                let result = if count < 32 {
                    self.b.ins().ushr_imm_s(value, i64::from(count))
                } else {
                    self.i32(0)
                };
                let carry = if count <= 32 {
                    bit(self, count - 1)
                } else {
                    self.i32(0)
                };
                (result, carry)
            }
            Alu::Asr => {
                let result = self.b.ins().sshr_imm_s(value, i64::from(count.min(31)));
                (result, bit(self, (count - 1).min(31)))
            }
            Alu::Ror => {
                let result = self.b.ins().rotr_imm_s(value, i64::from(count % 32));
                let carry = self.b.ins().ushr_imm_s(result, 31);
                (result, carry)
            }
            Alu::Rrx => {
                let top = self.b.ins().ishl_imm_s(carry, 31);
                let rest = self.b.ins().ushr_imm_s(value, 1);
                let result = self.b.ins().bor(top, rest);
                (result, bit(self, 0))
            }
            _ => unreachable!("only shift operations shift"),
        }
    }

    /// `shift` with a count known only at run time (0 to 255).
    fn shift_dynamic(&mut self, op: Alu, value: Value, count: Value, carry: Value) -> (Value, Value) {
        let zero = self.i32(0);
        let below_32 = self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, count, 32);
        let above_32 = self.b.ins().icmp_imm_s(IntCC::UnsignedGreaterThan, count, 32);
        let low_bit = |g: &mut Self, amount: Value| {
            let amount = g.b.ins().band_imm_s(amount, 31);
            let shifted = g.b.ins().ushr(value, amount);
            g.b.ins().band_imm_s(shifted, 1)
        };
        let (result, shifted_carry) = match op {
            Alu::Lsl => {
                let shifted = self.b.ins().ishl(value, count);
                let result = self.b.ins().select(below_32, shifted, zero);
                let thirty_two = self.i32(32);
                let amount = self.b.ins().isub(thirty_two, count);
                let out = low_bit(self, amount);
                (result, self.b.ins().select(above_32, zero, out))
            }
            Alu::Lsr => {
                let shifted = self.b.ins().ushr(value, count);
                let result = self.b.ins().select(below_32, shifted, zero);
                let amount = self.b.ins().iadd_imm_s(count, -1);
                let out = low_bit(self, amount);
                (result, self.b.ins().select(above_32, zero, out))
            }
            Alu::Asr => {
                let thirty_one = self.i32(31);
                let amount = self.b.ins().umin(count, thirty_one);
                let result = self.b.ins().sshr(value, amount);
                let before = self.b.ins().iadd_imm_s(count, -1);
                let before = self.b.ins().umin(before, thirty_one);
                (result, low_bit(self, before))
            }
            Alu::Ror => {
                let amount = self.b.ins().band_imm_s(count, 31);
                let result = self.b.ins().rotr(value, amount);
                (result, self.b.ins().ushr_imm_s(result, 31))
            }
            _ => unreachable!("only shift operations shift"),
        };
        let none = self.b.ins().icmp_imm_s(IntCC::Equal, count, 0);
        let result = self.b.ins().select(none, value, result);
        let carry = self.b.ins().select(none, carry, shifted_carry);
        (result, carry)
    }

    /// `Cpu::operand_with_carry`.
    fn operand_with_carry(&mut self, operand: Operand, pc: u32) -> (Value, Value) {
        match operand {
            Operand::Reg(index) => {
                let value = self.operand(index, pc);
                (value, self.flag(C))
            }
            Operand::Imm(value) => {
                let carry = self.flag(C);
                (self.i32(value), carry)
            }
            Operand::Expanded(value, carry) => {
                let value = self.i32(value);
                (value, self.i32(u32::from(carry)))
            }
            Operand::Shifted(index, op, count) => {
                let value = self.operand(index, pc);
                let carry = self.flag(C);
                self.shift_const(op, value, count, carry)
            }
        }
    }

    // ---- Instructions ----

    /// Emit one instruction. Returns false when the block always ends here.
    fn native(&mut self, instruction: Instruction, index: u32, pc: u32, next: u32, left: u32) -> bool {
        use Instruction::*;
        match instruction {
            Alu {
                op,
                dst,
                lhs,
                rhs,
                flags,
            } => self.alu(op, dst, lhs, rhs, flags, pc),
            Transfer {
                reg,
                base,
                offset,
                width,
                load,
                signed,
            } => {
                let start = self.base(base, pc);
                let offset = self.operand_with_carry(offset, pc).0;
                let address = self.b.ins().iadd(start, offset);
                return self.access(reg, address, width, load, signed, None, pc, next, left);
            }
            WideTransfer {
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
                let offset = self.operand_with_carry(offset, pc).0;
                let start = self.base(base, pc);
                let end = if add {
                    self.b.ins().iadd(start, offset)
                } else {
                    self.b.ins().isub(start, offset)
                };
                let address = if pre { end } else { start };
                let writeback = writeback.then_some((base, end));
                return self.access(reg, address, width, load, signed, writeback, pc, next, left);
            }
            Address { dst, base, offset } => {
                let start = self.operand(base, pc);
                let start = self.b.ins().band_imm_s(start, !3);
                let value = self.b.ins().iadd_imm_s(start, i64::from(offset));
                self.write(dst, value);
            }
            Branch {
                displacement,
                condition,
                link,
            } => {
                let target = pc.wrapping_add(4).wrapping_add(displacement);
                let taken = condition.map(|cond| self.condition(cond));
                return self.branch(taken, link, target, next);
            }
            CompareBranch {
                reg,
                nonzero,
                displacement,
            } => {
                let value = self.raw(reg, next);
                let cc = if nonzero { IntCC::NotEqual } else { IntCC::Equal };
                let taken = self.b.ins().icmp_imm_s(cc, value, 0);
                let target = pc.wrapping_add(4).wrapping_add(displacement);
                return self.branch(Some(taken), false, target, next);
            }
            Adjust {
                op,
                dst,
                src,
                rotate,
                add,
            } => {
                let value = self.raw(src, next);
                let value = self.b.ins().rotr_imm_s(value, i64::from(rotate % 32));
                let ins = self.b.ins();
                let result = match op {
                    self::Adjust::Sxth => {
                        let half = ins.ireduce(cranelift_codegen::ir::types::I16, value);
                        self.b.ins().sextend(I32, half)
                    }
                    self::Adjust::Sxtb => {
                        let byte = ins.ireduce(cranelift_codegen::ir::types::I8, value);
                        self.b.ins().sextend(I32, byte)
                    }
                    self::Adjust::Uxth => ins.band_imm_s(value, 0xffff),
                    self::Adjust::Uxtb => ins.band_imm_s(value, 0xff),
                    self::Adjust::Rev => ins.bswap(value),
                    self::Adjust::Rev16 => {
                        let swapped = ins.bswap(value);
                        self.b.ins().rotl_imm_s(swapped, 16)
                    }
                    self::Adjust::Rbit => ins.bitrev(value),
                    self::Adjust::Revsh => {
                        let half = ins.ireduce(cranelift_codegen::ir::types::I16, value);
                        let swapped = self.b.ins().bswap(half);
                        self.b.ins().sextend(I32, swapped)
                    }
                };
                let result = match add {
                    Some(register) => {
                        let addend = self.raw(register, next);
                        self.b.ins().iadd(result, addend)
                    }
                    None => result,
                };
                self.write(dst, result);
            }
            WideMove { dst, imm, top } => {
                let value = if top {
                    let low = self.raw(dst, next);
                    let low = self.b.ins().band_imm_s(low, 0xffff);
                    self.b.ins().bor_imm_s(low, i64::from(imm << 16))
                } else {
                    self.i32(imm)
                };
                self.write(dst, value);
            }
            Divide {
                dst,
                lhs,
                rhs,
                signed,
            } => {
                let left = self.raw(lhs, next);
                let right = self.raw(rhs, next);
                let one = self.i32(1);
                let zero = self.i32(0);
                let by_zero = self.b.ins().icmp_imm_s(IntCC::Equal, right, 0);
                let result = if signed {
                    // Avoid the host trap for MIN / -1, which wraps to MIN.
                    let min = self.b.ins().icmp_imm_s(IntCC::Equal, left, i64::from(i32::MIN));
                    let minus_one = self.b.ins().icmp_imm_s(IntCC::Equal, right, -1);
                    let overflow = self.b.ins().band(min, minus_one);
                    let unsafe_divisor = self.b.ins().bor(by_zero, overflow);
                    let divisor = self.b.ins().select(unsafe_divisor, one, right);
                    let quotient = self.b.ins().sdiv(left, divisor);
                    let quotient = self.b.ins().select(overflow, left, quotient);
                    self.b.ins().select(by_zero, zero, quotient)
                } else {
                    let divisor = self.b.ins().select(by_zero, one, right);
                    let quotient = self.b.ins().udiv(left, divisor);
                    self.b.ins().select(by_zero, zero, quotient)
                };
                self.write(dst, result);
            }
            LongMultiply {
                low,
                high,
                lhs,
                rhs,
                signed,
                accumulate,
            } => {
                let left = self.raw(lhs, next);
                let right = self.raw(rhs, next);
                let (left, right) = if signed {
                    (self.b.ins().sextend(I64, left), self.b.ins().sextend(I64, right))
                } else {
                    (self.b.ins().uextend(I64, left), self.b.ins().uextend(I64, right))
                };
                let mut output = self.b.ins().imul(left, right);
                if accumulate {
                    let previous_high = self.raw(high, next);
                    let previous_low = self.raw(low, next);
                    let previous_high = self.b.ins().uextend(I64, previous_high);
                    let previous_high = self.b.ins().ishl_imm_s(previous_high, 32);
                    let previous_low = self.b.ins().uextend(I64, previous_low);
                    let previous = self.b.ins().bor(previous_high, previous_low);
                    output = self.b.ins().iadd(output, previous);
                }
                let low_word = self.b.ins().ireduce(I32, output);
                let high_word = self.b.ins().ushr_imm_s(output, 32);
                let high_word = self.b.ins().ireduce(I32, high_word);
                self.write(low, low_word);
                self.write(high, high_word);
            }
            Multiply {
                dst,
                lhs,
                rhs,
                acc,
                subtract,
                ..
            } => {
                let left = self.raw(lhs, next);
                let right = self.raw(rhs, next);
                let product = self.b.ins().imul(left, right);
                let result = match acc {
                    Some(index) => {
                        let addend = self.raw(index, next);
                        if subtract {
                            self.b.ins().isub(addend, product)
                        } else {
                            self.b.ins().iadd(addend, product)
                        }
                    }
                    None if subtract => self.b.ins().ineg(product),
                    None => product,
                };
                self.write(dst, result);
            }
            BitField {
                dst,
                src,
                lsb,
                count,
                signed,
                insert,
            } => {
                let mask = u32::MAX >> (32 - count);
                let result = if insert {
                    let source = if src == 15 {
                        self.i32(0)
                    } else {
                        self.raw(src, next)
                    };
                    let target = self.raw(dst, next);
                    let kept = self.b.ins().band_imm_s(target, i64::from(!(mask << lsb) as i32));
                    let field = self.b.ins().band_imm_s(source, i64::from(mask as i32));
                    let field = self.b.ins().ishl_imm_s(field, i64::from(lsb));
                    self.b.ins().bor(kept, field)
                } else {
                    let source = self.raw(src, next);
                    let shifted = self.b.ins().ushr_imm_s(source, i64::from(lsb));
                    if signed {
                        let up = self.b.ins().ishl_imm_s(shifted, i64::from(32 - count));
                        self.b.ins().sshr_imm_s(up, i64::from(32 - count))
                    } else {
                        self.b.ins().band_imm_s(shifted, i64::from(mask as i32))
                    }
                };
                self.write(dst, result);
            }
            CountLeadingZeros { dst, src } => {
                let value = self.raw(src, next);
                let result = self.b.ins().clz(value);
                self.write(dst, result);
            }
            Nop => {}
            Exchange { reg, link } => {
                let value = self.operand(reg, pc);
                let target = self.jump_target(value, index, pc, left);
                if link {
                    let lr = self.i32(next | 1);
                    self.write(14, lr);
                }
                self.add_pending(1);
                self.leave_at(Some(target), self.count + 1);
                return false;
            }
            Stack { registers, pop } => {
                let sp = self.operand(13, pc);
                let size = i64::from(registers.count_ones() * 4);
                let start = if pop { sp } else { self.b.ins().iadd_imm_s(sp, -size) };
                let end = if pop { self.b.ins().iadd_imm_s(sp, size) } else { start };
                return self.multiple(registers, start, pop, Some((13, end)), index, pc, next, left);
            }
            Multiple {
                registers,
                base,
                load,
            } => {
                let address = self.raw(base, next);
                let writeback = (!load || registers & (1 << base) == 0).then(|| {
                    let end = self
                        .b
                        .ins()
                        .iadd_imm_s(address, i64::from(registers.count_ones() * 4));
                    (base, end)
                });
                return self.multiple(registers, address, load, writeback, index, pc, next, left);
            }
            WideMultiple {
                registers,
                base,
                load,
                decrement,
                writeback,
            } => {
                let base_value = self.operand(base, pc);
                let size = i64::from(registers.count_ones() * 4);
                let address = if decrement {
                    self.b.ins().iadd_imm_s(base_value, -size)
                } else {
                    base_value
                };
                let writeback = writeback.then(|| {
                    let end = if decrement {
                        address
                    } else {
                        self.b.ins().iadd_imm_s(address, size)
                    };
                    (base, end)
                });
                return self.multiple(registers, address, load, writeback, index, pc, next, left);
            }
            _ => unreachable!("`native` admits only the instructions above"),
        }
        self.retire();
        true
    }

    /// An instruction covered by an IT block: it runs only when the block's
    /// condition holds, and retires either way.
    fn conditional(&mut self, entry: &super::Entry, index: u32, pc: u32, next: u32, left: u32) {
        let condition = self.condition(self.it >> 4);
        let in_it = self.it;
        self.it = advance_it(in_it);
        let mut instruction = entry.instruction.expect("`native_it` checked this entry");
        if let Instruction::Branch { displacement, .. } = instruction {
            let target = pc.wrapping_add(4).wrapping_add(displacement);
            self.branch(Some(condition), false, target, next);
            return;
        }
        // 16-bit data processing does not set flags inside an IT block.
        if entry.second.is_none()
            && let Instruction::Alu { op, flags, .. } = &mut instruction
            && !matches!(op, Alu::Cmp | Alu::Cmn | Alu::Tst)
        {
            *flags = false;
        }
        let (regs, dirty, xpsr) = (self.regs, self.dirty, self.xpsr);
        self.guard = Some((condition, in_it));
        self.native(instruction, index, pc, next, left);
        self.guard = None;
        for (register, &cached) in regs.iter().enumerate() {
            if self.dirty & (1 << register) != 0 && self.regs[register] != cached {
                let after = self.regs[register].unwrap();
                let before = match cached {
                    Some(value) => value,
                    None => {
                        // Not dirty before, so memory still holds the old value.
                        debug_assert!(dirty & (1 << register) == 0);
                        self.regs[register] = None;
                        self.register(register)
                    }
                };
                self.regs[register] = Some(self.b.ins().select(condition, after, before));
            }
        }
        if self.xpsr_dirty && self.xpsr != xpsr {
            let before = xpsr.expect("the condition read xPSR");
            let after = self.xpsr.unwrap();
            self.xpsr = Some(self.b.ins().select(condition, after, before));
        }
    }

    /// Push, pop, LDM and STM through one bus helper.
    #[allow(clippy::too_many_arguments)]
    fn multiple(
        &mut self,
        registers: u16,
        start: Value,
        load: bool,
        writeback: Option<(usize, Value)>,
        index: u32,
        pc: u32,
        next: u32,
        left: u32,
    ) -> bool {
        use cranelift_codegen::ir::{StackSlotData, StackSlotKind};
        let list: Vec<usize> = (0..16).filter(|&reg| registers & (1 << reg) != 0).collect();
        let slot = self.b.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            64,
            2,
        ));
        if !load {
            for (word, &register) in list.iter().enumerate() {
                let value = self.raw(register, next);
                self.b.ins().stack_store(self.pointer, value, slot, word as i32 * 4);
            }
        }
        let words = list.len() as u32;
        let slow = self.b.create_block();
        let merge = self.b.create_block();
        let status = self.b.append_block_param(merge, I32);
        {
            // Aligned, within one cached RAM page: copy words directly.
            let host = self.tlb_lookup(start, !load);
            let (tag, host, page) = host;
            let within = self.b.ins().band_imm_s(start, 0xfff);
            let same = self.b.ins().icmp(IntCC::Equal, tag, page);
            let fits = self.b.ins().icmp_imm_s(
                IntCC::UnsignedLessThanOrEqual,
                within,
                i64::from(4096 - 4 * words),
            );
            let misaligned = self.b.ins().band_imm_s(start, 3);
            let aligned = self.b.ins().icmp_imm_s(IntCC::Equal, misaligned, 0);
            let hit = self.b.ins().band(same, fits);
            let hit = self.b.ins().band(hit, aligned);
            let fast = self.b.create_block();
            self.b.ins().brif(hit, fast, &[], slow, &[]);
            self.b.switch_to_block(fast);
            let within = self.b.ins().uextend(I64, within);
            let host = self.b.ins().iadd(host, within);
            let memory = MemFlagsData::new().with_notrap();
            for word in 0..words as i32 {
                if load {
                    let value = self.b.ins().load(I32, memory, host, word * 4);
                    self.b.ins().stack_store(self.pointer, value, slot, word * 4);
                } else {
                    let value = self.b.ins().stack_load(self.pointer, I32, slot, word * 4);
                    self.b.ins().store(memory, value, host, word * 4);
                }
            }
            let one = self.i32(1);
            self.b.ins().jump(merge, &[one.into()]);
        }
        self.b.switch_to_block(slow);
        self.flush_clock();
        let buffer = self.b.ins().stack_addr(self.pointer, slot, 0);
        let registers_value = self.i32(u32::from(registers));
        let load_value = self.i32(u32::from(load));
        let left_value = self.i32(left);
        let slow_status = self.call(
            self.multiple,
            jit_multiple as *const () as i64,
            &[self.run, start, buffer, registers_value, load_value, left_value],
        );
        self.b.ins().jump(merge, &[slow_status.into()]);
        self.b.switch_to_block(merge);
        let fault = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, status, i64::from(FAULT as i32));
        self.leave_if(fault, Some(pc), self.count + 1, 0);
        let mut target = None;
        if load {
            let values: Vec<Value> = (0..list.len())
                .map(|word| self.b.ins().stack_load(self.pointer, I32, slot, word as i32 * 4))
                .collect();
            if list.last() == Some(&15) {
                // Exception returns and ARM-state targets replay through the
                // interpreter, which re-reads the (stack) words.
                let value = *values.last().unwrap();
                target = Some(self.jump_target(value, index, pc, left));
            }
            for (&register, &value) in list.iter().zip(&values) {
                if register != 15 {
                    self.write(register, value);
                }
            }
        }
        if let Some((base, end)) = writeback {
            self.write(base, end);
        }
        if let Some(target) = target {
            self.add_pending(1);
            self.leave_at(Some(target), self.count + 1);
            return false;
        }
        self.retire();
        let done = self.b.ins().icmp_imm_s(IntCC::Equal, status, 0);
        self.leave_if(done, Some(next), self.count, 0);
        true
    }

    /// A Thumb branch target loaded or read at run time. Exception returns
    /// and ARM-state targets replay the instruction through the interpreter,
    /// before anything here is written back.
    fn jump_target(&mut self, value: Value, index: u32, pc: u32, left: u32) -> Value {
        let even = self.b.ins().band_imm_s(value, 1);
        let even = self.b.ins().icmp_imm_s(IntCC::Equal, even, 0);
        let high = self.b.ins().icmp_imm_s(
            IntCC::UnsignedGreaterThanOrEqual,
            value,
            0xffff_ffe0u32 as i32 as i64,
        );
        let xpsr = self.xpsr();
        let active = self.b.ins().band_imm_s(xpsr, 0x1ff);
        let handler = self.b.ins().icmp_imm_s(IntCC::NotEqual, active, 0);
        let special = self.b.ins().band(high, handler);
        let slow = self.b.ins().bor(even, special);
        let replay = self.b.create_block();
        let fast = self.b.create_block();
        self.b.ins().brif(slow, replay, &[], fast, &[]);
        self.b.switch_to_block(replay);
        self.spill();
        // This path returns; the main path keeps its own pending count.
        self.flush_clock();
        let pc_value = self.i32(pc);
        self.b
            .ins()
            .store(flags(), pc_value, self.cpu, REGISTERS + 15 * 4);
        let index = self.i32(index);
        let left = self.i32(left);
        self.call(
            self.step,
            jit_step as *const () as i64,
            &[self.cpu, self.run, index, left],
        );
        let count = self.i32(self.count + 1);
        self.b.ins().return_(&[count]);
        self.b.switch_to_block(fast);
        self.b.ins().band_imm_s(value, !1)
    }

    /// Transfer base: `operand_register`, word-aligned for PC.
    fn base(&mut self, base: usize, pc: u32) -> Value {
        if base == 15 {
            self.i32(pc.wrapping_add(4) & !3)
        } else {
            self.operand(base, pc)
        }
    }

    fn branch(&mut self, taken: Option<Value>, link: bool, target: u32, next: u32) -> bool {
        match taken {
            Some(taken) => {
                // Taken: retire and leave at the target. Otherwise continue.
                self.leave_if(taken, Some(target), self.count + 1, 1);
                self.retire();
                true
            }
            None => {
                if link {
                    let value = self.i32(next | 1);
                    self.write(14, value);
                }
                self.add_pending(1);
                self.leave(Some(target), self.count + 1);
                false
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn access(
        &mut self,
        reg: usize,
        address: Value,
        width: Width,
        load: bool,
        signed: bool,
        writeback: Option<(usize, Value)>,
        pc: u32,
        next: u32,
        left: u32,
    ) -> bool {
        let size = width.bytes();
        let store_value = (!load).then(|| self.operand(reg, pc));
        let slow = self.b.create_block();
        let merge = self.b.create_block();
        let status = self.b.append_block_param(merge, I32);
        let merged_value = self.b.append_block_param(merge, I32);
        let zero = self.i32(0);
        let one = self.i32(1);
        if let Some((condition, _)) = self.guard {
            // A failed IT condition skips the access; `conditional` keeps the
            // old register values.
            let run = self.b.create_block();
            self.b
                .ins()
                .brif(condition, run, &[], merge, &[one.into(), zero.into()]);
            self.b.switch_to_block(run);
        }
        {
            // RAM hit in the software TLB: access host memory directly.
            let (tag, host, page) = self.tlb_lookup(address, !load);
            let within = self.b.ins().band_imm_s(address, 0xfff);
            let same = self.b.ins().icmp(IntCC::Equal, tag, page);
            let fits = self
                .b
                .ins()
                .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, within, i64::from(4096 - size));
            let hit = self.b.ins().band(same, fits);
            let fast = self.b.create_block();
            self.b.ins().brif(hit, fast, &[], slow, &[]);
            self.b.switch_to_block(fast);
            let within = self.b.ins().uextend(I64, within);
            let host = self.b.ins().iadd(host, within);
            let memory = MemFlagsData::new().with_notrap();
            let value = if let Some(value) = store_value {
                match width {
                    Width::Byte => self.b.ins().istore8(memory, value, host, 0),
                    Width::Half => self.b.ins().istore16(memory, value, host, 0),
                    Width::Word => self.b.ins().store(memory, value, host, 0),
                };
                zero
            } else {
                match width {
                    Width::Byte => self.b.ins().uload8(I32, memory, host, 0),
                    Width::Half => self.b.ins().uload16(I32, memory, host, 0),
                    Width::Word => self.b.ins().load(I32, memory, host, 0),
                }
            };
            self.b.ins().jump(merge, &[one.into(), value.into()]);
        }
        // Devices may read the clock, so it is current during the call; the
        // pending ticks are backed out again so both paths merge alike. The
        // bus never sees core registers, so the register cache stays valid.
        self.b.switch_to_block(slow);
        self.flush_clock();
        let width_value = self.b.ins().iconst(I32, width_bytes(width));
        let left = self.i32(left);
        let (slow_status, slow_value) = if let Some(value) = store_value {
            let status = self.call(
                self.store,
                jit_store as *const () as i64,
                &[self.run, address, width_value, value, left],
            );
            (status, zero)
        } else {
            let packed = self.call(
                self.load,
                jit_load as *const () as i64,
                &[self.run, address, width_value, left],
            );
            let high = self.b.ins().ushr_imm_s(packed, 32);
            let status = self.b.ins().ireduce(I32, high);
            (status, self.b.ins().ireduce(I32, packed))
        };
        self.b.ins().jump(merge, &[slow_status.into(), slow_value.into()]);
        self.b.switch_to_block(merge);
        let value = load.then_some(merged_value);
        // A fault leaves the instruction unexecuted at its own address.
        let fault = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, status, i64::from(FAULT as i32));
        let after = self.it;
        self.it = self.guard.map_or(after, |(_, before)| before);
        self.leave_if(fault, Some(pc), self.count + 1, 0);
        self.it = after;
        if let Some(value) = value {
            let value = match (signed, width) {
                (true, Width::Byte) => {
                    let byte = self.b.ins().ireduce(cranelift_codegen::ir::types::I8, value);
                    self.b.ins().sextend(I32, byte)
                }
                (true, Width::Half) => {
                    let half = self.b.ins().ireduce(cranelift_codegen::ir::types::I16, value);
                    self.b.ins().sextend(I32, half)
                }
                _ => value,
            };
            self.write(reg, value);
        }
        if let Some((base, end)) = writeback {
            self.write(base, end);
        }
        self.retire();
        let done = self.b.ins().icmp_imm_s(IntCC::Equal, status, 0);
        self.leave_if(done, Some(next), self.count, 0);
        true
    }

    fn alu(&mut self, op: Alu, dst: usize, lhs: usize, rhs: Operand, set: bool, pc: u32) {
        use Alu::*;
        let left = self.operand(lhs, pc);
        let (right, operand_carry) = self.operand_with_carry(rhs, pc);
        let carry_in = if set || matches!(op, Adc | Sbc) {
            Some(self.flag(C))
        } else {
            None
        };
        let one = self.i32(1);
        let zero = self.i32(0);
        let (result, carry, overflow) = match op {
            Add | Cmn => {
                let [r, c, v] = self.add_with_carry(left, right, zero);
                (r, Some(c), Some(v))
            }
            Adc => {
                let [r, c, v] = self.add_with_carry(left, right, carry_in.unwrap());
                (r, Some(c), Some(v))
            }
            Sub | Cmp => {
                let inverted = self.b.ins().bnot(right);
                let [r, c, v] = self.add_with_carry(left, inverted, one);
                (r, Some(c), Some(v))
            }
            Sbc => {
                let inverted = self.b.ins().bnot(right);
                let [r, c, v] = self.add_with_carry(left, inverted, carry_in.unwrap());
                (r, Some(c), Some(v))
            }
            Neg => {
                let inverted = self.b.ins().bnot(right);
                let [r, c, v] = self.add_with_carry(zero, inverted, one);
                (r, Some(c), Some(v))
            }
            Rsb => {
                let inverted = self.b.ins().bnot(left);
                let [r, c, v] = self.add_with_carry(right, inverted, one);
                (r, Some(c), Some(v))
            }
            Lsl | Lsr | Asr | Ror => {
                let carry = carry_in.unwrap_or(zero);
                let (result, carry) = match rhs {
                    Operand::Imm(count) | Operand::Expanded(count, _) => {
                        self.shift_const(op, left, count & 0xff, carry)
                    }
                    _ => {
                        let count = self.b.ins().band_imm_s(right, 0xff);
                        self.shift_dynamic(op, left, count, carry)
                    }
                };
                (result, Some(carry), None)
            }
            _ => {
                let ins = self.b.ins();
                let result = match op {
                    And | Tst => ins.band(left, right),
                    Xor | Teq => ins.bxor(left, right),
                    Orr => ins.bor(left, right),
                    Orn => ins.bor_not(left, right),
                    Pkhbt => {
                        let low = ins.band_imm_s(left, 0xffff);
                        let high = self.b.ins().band_imm_s(right, 0xffff_0000u32 as i32 as i64);
                        self.b.ins().bor(low, high)
                    }
                    Pkhtb => {
                        let high = ins.band_imm_s(left, 0xffff_0000u32 as i32 as i64);
                        let low = self.b.ins().band_imm_s(right, 0xffff);
                        self.b.ins().bor(high, low)
                    }
                    Uqsub16 => {
                        let left_low = ins.band_imm_s(left, 0xffff);
                        let right_low = self.b.ins().band_imm_s(right, 0xffff);
                        let low = self.b.ins().usub_sat(left_low, right_low);
                        let left_high = self.b.ins().ushr_imm_s(left, 16);
                        let right_high = self.b.ins().ushr_imm_s(right, 16);
                        let high = self.b.ins().usub_sat(left_high, right_high);
                        let high = self.b.ins().ishl_imm_s(high, 16);
                        self.b.ins().bor(low, high)
                    }
                    Bic => ins.band_not(left, right),
                    Mvn => ins.bnot(right),
                    Mul => ins.imul(left, right),
                    Mov => right,
                    _ => unreachable!("`native` excludes RRX"),
                };
                (result, None, None)
            }
        };
        if set {
            let n = self.b.ins().ushr_imm_s(result, 31);
            let is_zero = self.b.ins().icmp_imm_s(IntCC::Equal, result, 0);
            let z = self.bool32(is_zero);
            let c = carry.unwrap_or_else(|| carry_in.unwrap());
            let mut bits = vec![(N, n), (Z, z), (C, c)];
            let mut mask = N | Z | C;
            if let Some(v) = overflow {
                bits.push((V, v));
                mask |= V;
            }
            // Logical operations take C from the shifted operand.
            if matches!(op, And | Xor | Tst | Teq | Orr | Orn | Bic | Mvn | Mov) {
                bits[2].1 = operand_carry;
            }
            self.set_flags(mask, &bits);
        }
        if !matches!(op, Tst | Teq | Cmp | Cmn) {
            self.write(dst, result);
        }
    }
}

// ---- Helpers called from generated code ----

/// Whether the block may run its `left` remaining instructions without an
/// interrupt check coming due, after `pending` more clock ticks. Exiting early
/// is always safe: the next block starts with the same checks.
fn may_continue(bus: &Bus, left: u32, pending: u64) -> bool {
    bus.due_in().saturating_sub(pending) >= u64::from(left.max(1))
}

/// Run entry `index` through the interpreter, then apply the same exit
/// checks as interpreted blocks. Returns 1 to continue, 0 to leave.
unsafe extern "C" fn jit_step(cpu: *mut Cpu, run: *mut Run, index: u32, left: u32) -> u32 {
    // SAFETY: the block's caller passes live, exclusive pointers.
    let (cpu, run) = unsafe { (&mut *cpu, &mut *run) };
    let (bus, block) = unsafe { (&mut *run.bus, &*run.block) };
    let entry = block.entries[index as usize];
    let pc = entry.pc;
    let next = entry.next;
    let result = cpu.execute_fetched(
        bus,
        pc,
        entry.first,
        entry.second,
        || entry.instruction,
        None,
        run.idle_ticks,
    );
    unsafe { &mut *run.tlb }.sync(bus);
    if !matches!(result, Ok(StepOutcome::Executed))
        || cpu.pc() != next
        || cpu.wait_for_event.is_some()
        || cpu.it != 0
        || cpu.stack_pointer() != run.sp
        || !bus.code_valid(block.source, block.version, false)
        || bus.access_epoch() != run.access_epoch
    {
        run.result = Some(result);
        return 0;
    }
    u32::from(may_continue(bus, left, 0))
}

/// Returns the value, with the status (1 continue, 0 leave, or `FAULT`) in
/// the high word.
unsafe extern "C" fn jit_load(run: *mut Run, address: u32, width: u32, left: u32) -> u64 {
    // SAFETY: the block's caller passes live, exclusive pointers.
    let run = unsafe { &mut *run };
    let bus = unsafe { &mut *run.bus };
    match bus.read(address, Width::from_bytes(width)) {
        Ok(value) => {
            unsafe { &mut *run.tlb }.fill(bus, address, false);
            u64::from(value) | (u64::from(may_continue(bus, left, 1)) << 32)
        }
        Err(error) => {
            run.result = Some(Err(error.into()));
            u64::from(FAULT) << 32
        }
    }
}

/// Returns 1 to continue, 0 to leave, or `FAULT`.
unsafe extern "C" fn jit_store(run: *mut Run, address: u32, width: u32, value: u32, left: u32) -> u32 {
    // SAFETY: the block's caller passes live, exclusive pointers.
    let run = unsafe { &mut *run };
    let (bus, block) = unsafe { (&mut *run.bus, &*run.block) };
    match bus.write(address, Width::from_bytes(width), value) {
        Ok(()) => {
            unsafe { &mut *run.tlb }.fill(bus, address, true);
            u32::from(
                bus.code_valid(block.source, block.version, false)
                    && bus.access_epoch() == run.access_epoch
                    && may_continue(bus, left, 1),
            )
        }
        Err(error) => {
            run.result = Some(Err(error.into()));
            FAULT
        }
    }
}

/// Transfer `registers` words at `start` to or from `buffer`, like
/// `Cpu::transfer_multiple`. Returns 1 to continue, 0 to leave, or `FAULT`.
unsafe extern "C" fn jit_multiple(
    run: *mut Run,
    start: u32,
    buffer: *mut u32,
    registers: u32,
    load: u32,
    left: u32,
) -> u32 {
    // SAFETY: the block's caller passes live, exclusive pointers, and the
    // buffer holds 16 words.
    let run = unsafe { &mut *run };
    let (bus, block) = unsafe { (&mut *run.bus, &*run.block) };
    let words = unsafe { std::slice::from_raw_parts_mut(buffer, registers.count_ones() as usize) };
    let address = |word: usize| start.wrapping_add(word as u32 * 4);
    let result = (|| {
        if !start.is_multiple_of(4) {
            return Err(CpuError::Misaligned(start));
        }
        if load != 0 {
            for (word, value) in words.iter_mut().enumerate() {
                *value = bus.read(address(word), Width::Word)?;
            }
        } else {
            for word in 0..words.len() {
                bus.check_write(address(word), Width::Word)?;
            }
            for (word, &value) in words.iter().enumerate() {
                bus.write(address(word), Width::Word, value)?;
            }
        }
        Ok(())
    })();
    let tlb = unsafe { &mut *run.tlb };
    tlb.sync(bus);
    if result.is_ok() {
        tlb.fill(bus, start, load == 0);
    }
    match result {
        Ok(()) => u32::from(
            bus.code_valid(block.source, block.version, false)
                && bus.access_epoch() == run.access_epoch
                && may_continue(bus, left, 1),
        ),
        Err(error) => {
            run.result = Some(Err(error));
            FAULT
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{native, Instruction};
    use crate::{
        cpu::decode,
        engine::Engine,
        memory::Width,
        profiles::{CpuType, Profile},
    };

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    /// A random instruction the native path compiles, without control flow.
    fn random_instruction(rng: &mut Rng) -> Vec<u16> {
        random_instruction_of(rng, false)
    }

    fn random_instruction_of(rng: &mut Rng, narrow: bool) -> Vec<u16> {
        loop {
            let (first, second) = (rng.next() as u16, rng.next() as u16);
            let wide = decode::is_wide(first);
            if narrow && wide {
                continue;
            }
            let instruction = if wide {
                decode::decode32(first, second, CpuType::CortexM7)
            } else {
                decode::decode16(first, CpuType::CortexM7)
            };
            let admissible = match instruction {
                Some(Instruction::It(_)) => true,
                Some(
                    Instruction::Branch { .. }
                    | Instruction::CompareBranch { .. }
                    | Instruction::Exchange { .. },
                ) => false,
                Some(
                    Instruction::Stack { registers, .. }
                    | Instruction::Multiple { registers, .. }
                    | Instruction::WideMultiple { registers, .. },
                ) => registers & 0x8000 == 0,
                _ => native(first, instruction),
            };
            if admissible {
                return if wide { vec![first, second] } else { vec![first] };
            }
        }
    }

    fn wide_move(top: bool, register: u16, value: u16) -> [u16; 2] {
        let first = if top { 0xf2c0 } else { 0xf240 } | ((value >> 11) & 1) << 10 | value >> 12;
        [first, ((value >> 8) & 7) << 12 | register << 8 | (value & 0xff)]
    }

    /// Host writes that enable the MPU with random AXI SRAM regions, for an
    /// unprivileged program.
    fn random_mpu(rng: &mut Rng) -> Vec<(u32, u32)> {
        let region = |number: u32, base: u32, log: u32, attributes: u32| {
            [
                (0xe000_ed9c, base | 0x10 | number),
                (0xe000_eda0, attributes | (log - 1) << 1 | 1),
            ]
        };
        let log = 5 + (rng.next() % 10) as u32;
        let base = (0x2400_0000 + (rng.next() as u32 % 0x1_8000)) & !((1 << log) - 1);
        let subregions = if log >= 8 { (rng.next() & 0xff) as u32 } else { 0 };
        let mut writes = Vec::new();
        writes.extend(region(0, 0x2400_0000, 17, 3 << 24));
        writes.extend(region(1, base, log, ((rng.next() % 8) as u32) << 24 | subregions << 8));
        // Flash read-only, sometimes not executable.
        let never_execute = u32::from(rng.next().is_multiple_of(8)) << 28;
        writes.extend(region(2, 0x0800_0000, 19, 6 << 24 | never_execute));
        writes.push((0xe000_ed24, ((rng.next() & 1) as u32) << 16)); // MEMFAULTENA
        writes.push((0xe000_ed94, 5)); // ENABLE | PRIVDEFENA
        writes
    }

    /// Registers start as AXI SRAM addresses, then a random body loops.
    /// With `unprivileged`, the program first drops privilege.
    fn program(rng: &mut Rng, unprivileged: bool) -> Vec<u8> {
        let base = Profile::stm32h725vet6().firmware_base;
        let mut code: Vec<u16> = Vec::new();
        if unprivileged {
            code.extend([0x2001, 0xf380, 0x8814]); // movs r0, #1; msr control, r0
        }
        for register in (0..13).chain([14]) {
            let value = 0x2400_0000 + ((rng.next() as u32 % 0x1_0000) & !3);
            code.extend(wide_move(false, register, value as u16));
            code.extend(wide_move(true, register, (value >> 16) as u16));
        }
        let start = code.len();
        for _ in 0..1 + rng.next() % 24 {
            match rng.next() % 8 {
                // b<cond> or cbz/cbnz over the next 16-bit instruction.
                0 => code.push(0xd000 | ((rng.next() % 14) as u16) << 8),
                1 => code.push(0xb100 | (rng.next() as u16 & 1) << 11 | ((rng.next() % 8) as u16)),
                _ => {
                    code.extend(random_instruction(rng));
                    continue;
                }
            }
            code.extend(random_instruction_of(rng, true));
        }
        let target = (base + 0x40 + 2 * start as u32) | 1;
        match rng.next() % 3 {
            0 => {
                let offset = (start as i32 - code.len() as i32 - 2) & 0x7ff;
                code.push(0xe000 | offset as u16); // b start
            }
            1 => {
                code.extend(wide_move(false, 12, target as u16));
                code.extend(wide_move(true, 12, (target >> 16) as u16));
                code.push(0x4760); // bx r12
            }
            _ => {
                code.extend(wide_move(false, 14, target as u16));
                code.extend(wide_move(true, 14, (target >> 16) as u16));
                code.extend([0xb500, 0xbd00]); // push {lr}; pop {pc}
            }
        }
        // HardFault and MemManage spin, so their entry state is kept.
        let handler = base + 0x40 + 2 * code.len() as u32;
        code.push(0xe7fe);
        let mut image = vec![0; 0x40];
        image[..4].copy_from_slice(&0x2401_8000u32.to_le_bytes());
        image[4..8].copy_from_slice(&(base + 0x41).to_le_bytes());
        image[12..16].copy_from_slice(&(handler | 1).to_le_bytes());
        image[16..20].copy_from_slice(&(handler | 1).to_le_bytes());
        image.extend(code.iter().flat_map(|word| word.to_le_bytes()));
        image
    }

    fn run(image: &[u8], mpu: &[(u32, u32)], interpreted: bool) -> (String, Vec<u32>) {
        let profile = Profile::stm32h725vet6();
        let mut engine = Engine::boot(&profile, image, None, None).unwrap();
        engine
            .bus_mut()
            .map_cortex_system(profile.cpu, profile.firmware_base)
            .unwrap();
        for &(address, value) in mpu {
            engine.bus_mut().write(address, Width::Word, value).unwrap();
        }
        // A core faster than the board clock: instructions retire fractions
        // of a board tick.
        let lines = engine.bus().interrupt_lines().unwrap();
        lines.set_systick_clock(64_000_000, 520_000_000);
        if interpreted {
            // Any debugger breakpoint keeps the engine on single steps.
            engine.set_debug_breakpoint(0xffff_fff0, true);
        }
        engine.set_speed(0);
        engine.run(Some(4000)).unwrap();
        while engine.tick().is_some() {}
        let cpu = engine.cpu();
        let mut state = cpu.registers().to_vec();
        state.extend([cpu.xpsr(), cpu.msp(), cpu.psp(), engine.executed() as u32]);
        state.push(engine.bus().instruction_clock().unwrap().ticks() as u32);
        for status in [0xe000_ed28, 0xe000_ed2c, 0xe000_ed34] {
            state.push(engine.bus().read(status, Width::Word).unwrap()); // CFSR, HFSR, MMFAR
        }
        for address in (0x2400_0000..0x2401_8000).step_by(4) {
            state.push(engine.bus().read(address, Width::Word).unwrap());
        }
        (format!("{}", engine.state()), state)
    }

    #[test]
    fn native_blocks_match_the_interpreter_on_random_code() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for round in 0..2_000 {
            let unprivileged = round % 2 == 1;
            let image = program(&mut rng, unprivileged);
            let mpu = if unprivileged { random_mpu(&mut rng) } else { Vec::new() };
            let (native_state, native_values) = run(&image, &mpu, false);
            let (reference_state, reference_values) = run(&image, &mpu, true);
            assert_eq!(native_state, reference_state, "round {round}");
            if let Some(index) = (0..native_values.len())
                .find(|&index| native_values[index] != reference_values[index])
            {
                panic!(
                    "round {round}: value {index} is {:#x}, interpreter has {:#x}",
                    native_values[index], reference_values[index]
                );
            }
        }
    }
}
