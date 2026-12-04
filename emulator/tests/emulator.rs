use stm32_emulator::{
    engine::{Engine, State, StopReason},
    memory::{Bus, WatchpointHit, WatchpointKind, Width},
    peripherals::Device,
    profile::Profile,
};

const FLASH: u32 = 0x0800_0000;

#[test]
fn uqsub16_saturates_each_halfword_independently_and_preserves_flags() {
    let firmware = image(FLASH, 0x2405_0000, &[0xfad0, 0xf151]); // UQSUB16 r1, r0, r1
    for xpsr in [0xa100_0000, 0xa900_0000] {
        for (left, right, expected) in [
            (0x0001_0000, 1, 0x0001_0000),
            (0x0001_0009, 0x0002_0003, 6),
            (0xffff_0001, 0x0001_ffff, 0xfffe_0000),
            (0x1234_5678, 0x1234_5678, 0),
            (u32::MAX, 0, u32::MAX),
        ] {
            let mut engine =
                Engine::boot(&Profile::stm32h725vet6(), &firmware, None, None).unwrap();
            engine.set_debug_register(0, left).unwrap();
            engine.set_debug_register(1, right).unwrap();
            engine.set_debug_register(25, xpsr).unwrap();
            engine.step().unwrap();
            assert_eq!(engine.cpu().registers()[1], expected);
            assert_eq!(engine.cpu().registers()[0], left);
            assert_eq!(engine.cpu().xpsr(), xpsr);
        }
    }
}

#[test]
fn thumb2_halfword_packing_shifts_both_forms_and_preserves_flags() {
    let firmware = image(
        FLASH,
        0x2405_0000,
        &[
            0xeac5, 0x4101, // PKHBT r1, r5, r1, LSL #16 (LibreCalc UI)
            0xeac5, 0x0806, // PKHBT r8, r5, r6
            0xeac5, 0x4926, // PKHTB r9, r5, r6, ASR #16
            0xeac5, 0x0a26, // PKHTB r10, r5, r6, ASR #32
            0xeac5, 0x0b67, // PKHTB r11, r5, r7, ASR #1
            0xeac5, 0x7cc6, // PKHBT r12, r5, r6, LSL #31
        ],
    );
    let mut engine = Engine::boot(&Profile::stm32h725vet6(), &firmware, None, None).unwrap();
    for (register, value) in [
        (1, 0x89ab_cdef),
        (5, 0x1234_5678),
        (6, 0xfedc_ba99),
        (7, 0x7fff_1234),
        (25, 0xa900_0000),
    ] {
        engine.set_debug_register(register, value).unwrap();
    }
    for (dst, result) in [
        (1, 0xcdef_5678),
        (8, 0xfedc_5678),
        (9, 0x1234_fedc),
        (10, 0x1234_ffff),
        (11, 0x1234_891a),
        (12, 0x8000_5678),
    ] {
        engine.step().unwrap();
        assert_eq!(engine.cpu().registers()[dst], result);
        assert_eq!(engine.cpu().xpsr(), 0xa900_0000);
    }
    assert_eq!(
        engine.cpu().registers()[5..8],
        [0x1234_5678, 0xfedc_ba99, 0x7fff_1234]
    );
}

#[test]
fn faultmask_reads_writes_and_snapshots_preserve_independent_interrupt_masks() {
    let firmware = image(
        FLASH,
        0x2405_0000,
        &[
            0xb672, // CPSID i
            0xf382, 0x8813, // MSR FAULTMASK, r2 (LibreCalc boot handoff)
            0xf3ef, 0x8013, // MRS r0, FAULTMASK
            0xb662, // CPSIE i
            0xf3ef, 0x8113, // MRS r1, FAULTMASK
            0xf383, 0x8813, // MSR FAULTMASK, r3
            0xf3ef, 0x8413, // MRS r4, FAULTMASK
        ],
    );
    let mut engine = Engine::boot(&Profile::stm32h725vet6(), &firmware, None, None).unwrap();
    engine.set_debug_register(2, 3).unwrap();
    engine.set_debug_register(3, 2).unwrap();
    for _ in 0..3 {
        engine.step().unwrap();
    }
    assert_eq!(engine.cpu().registers()[0], 1);
    assert_eq!(engine.cpu().primask(), 1);
    let saved = engine.save_state().unwrap();
    engine.reset().unwrap();
    assert_eq!(engine.cpu().primask(), 0);
    assert_eq!(engine.cpu().faultmask(), 0);
    engine.restore_state(&saved).unwrap();
    assert_eq!(engine.cpu().faultmask(), 1);
    for _ in 0..4 {
        engine.step().unwrap();
    }
    assert_eq!(engine.cpu().registers()[1], 1);
    assert_eq!(engine.cpu().registers()[4], 0);
    assert_eq!(engine.cpu().primask(), 0);
    assert_eq!(engine.cpu().xpsr(), 1 << 24);
}

#[test]
fn faultmask_blocks_pendsv_but_allows_nmi_and_clears_on_other_exception_returns() {
    let profile = Profile::stm32h725vet6();
    let mut firmware = vec![0; 0x11c];
    for (offset, value) in [
        (0, 0x2405_0000u32),
        (4, FLASH + 0x81),
        (8, FLASH + 0x101),
        (56, FLASH + 0x111),
    ] {
        firmware[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    for (offset, code) in [
        (
            0x80,
            &[
                0xb672u16, 0xf382, 0x8811, 0xf380, 0x8813, 0xbf00, 0xf381, 0x8813, 0xb662, 0xbf00,
            ][..],
        ),
        (0x100, &[0xf3ef, 0x8413, 0x4770][..]),
        (0x110, &[0xf380, 0x8813, 0xf3ef, 0x8513, 0x4770][..]),
    ] {
        for (index, opcode) in code.iter().enumerate() {
            firmware[offset + index * 2..offset + index * 2 + 2]
                .copy_from_slice(&opcode.to_le_bytes());
        }
    }
    let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
    engine
        .bus_mut()
        .map_cortex_system(profile.cpu, FLASH)
        .unwrap();
    engine.set_debug_register(0, 1).unwrap();
    engine.set_debug_register(2, 0x80).unwrap();
    for _ in 0..3 {
        engine.step().unwrap();
    }
    let icsr = 0xe000_ed04;
    engine.bus_mut().write(icsr, Width::Word, 1 << 28).unwrap();
    engine.step().unwrap(); // PendSV stays pending while masked.
    assert_eq!(engine.cpu().pc(), FLASH + 0x8c);
    engine.bus_mut().write(icsr, Width::Word, 1 << 31).unwrap();
    engine.step().unwrap(); // NMI reads FAULTMASK despite all three masks.
    assert_eq!(engine.cpu().xpsr() & 0x1ff, 2);
    assert_eq!(engine.cpu().registers()[4], 1);
    engine.bus_mut().write(icsr, Width::Word, 1 << 31).unwrap();
    engine.step().unwrap(); // NMI return preserves FAULTMASK.
    assert_eq!(engine.cpu().faultmask(), 1);
    assert_eq!(engine.cpu().xpsr() & 0x1ff, 0);
    engine.step().unwrap(); // Re-pended NMI runs after the first handler returns.
    assert_eq!(engine.cpu().xpsr() & 0x1ff, 2);
    engine.step().unwrap();
    engine.step().unwrap(); // MSR FAULTMASK, r1 clears it.
    engine.step().unwrap(); // CPSIE i
    engine.step().unwrap(); // PendSV sets FAULTMASK.
    assert_eq!(engine.cpu().xpsr() & 0x1ff, 14);
    engine.step().unwrap(); // MRS r5, FAULTMASK
    assert_eq!(engine.cpu().registers()[5], 1);
    engine.step().unwrap(); // PendSV return clears FAULTMASK.
    assert_eq!(engine.cpu().faultmask(), 0);
    engine.bus_mut().write(icsr, Width::Word, 1 << 28).unwrap();
    engine.step().unwrap(); // A second PendSV can run.
    assert_eq!(engine.cpu().xpsr() & 0x1ff, 14);
}

#[test]
fn cps_can_change_each_exception_mask_without_overwriting_the_other() {
    let firmware = image(
        FLASH,
        0x2405_0000,
        &[0xb671, 0xb672, 0xb661, 0xb663, 0xb673, 0xb662, 0xb661],
    );
    let mut engine = Engine::boot(&Profile::stm32h725vet6(), &firmware, None, None).unwrap();
    for (primask, faultmask) in [(0, 1), (1, 1), (1, 0), (0, 0), (1, 1), (0, 1), (0, 0)] {
        engine.step().unwrap();
        assert_eq!(
            (engine.cpu().primask(), engine.cpu().faultmask()),
            (primask, faultmask)
        );
    }
}

#[test]
fn unprivileged_thread_cannot_read_or_clear_faultmask() {
    let firmware = image(
        FLASH,
        0x2405_0000,
        &[
            0xb671, // CPSID f
            0xf380, 0x8814, // MSR CONTROL, r0
            0xf381, 0x8813, // MSR FAULTMASK, r1
            0xb661, // CPSIE f
            0xf3ef, 0x8213, // MRS r2, FAULTMASK
        ],
    );
    let mut engine = Engine::boot(&Profile::stm32h725vet6(), &firmware, None, None).unwrap();
    engine.set_debug_register(0, 1).unwrap();
    for _ in 0..5 {
        engine.step().unwrap();
    }
    assert_eq!(engine.cpu().faultmask(), 1);
    assert_eq!(engine.cpu().registers()[2], 0);
}

#[test]
fn nmi_and_hardfault_cannot_set_faultmask() {
    let profile = Profile::stm32h725vet6();
    let mut firmware = vec![0; 0xa0];
    for (offset, value) in [
        (0, 0x2405_0000u32),
        (4, FLASH + 0x81),
        (8, FLASH + 0x91),
        (12, FLASH + 0x91),
    ] {
        firmware[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    firmware[0x80..0x82].copy_from_slice(&0xde00u16.to_le_bytes()); // UDF enters HardFault.
    for (index, opcode) in [0xb671u16, 0xf380, 0x8813, 0xf3ef, 0x8413, 0x4770]
        .into_iter()
        .enumerate()
    {
        firmware[0x90 + index * 2..0x92 + index * 2].copy_from_slice(&opcode.to_le_bytes());
    }
    for exception in [2, 3] {
        let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
        engine
            .bus_mut()
            .map_cortex_system(profile.cpu, FLASH)
            .unwrap();
        engine.set_debug_register(0, 1).unwrap();
        if exception == 2 {
            engine
                .bus_mut()
                .write(0xe000_ed04, Width::Word, 1 << 31)
                .unwrap();
        } else {
            engine.step().unwrap();
        }
        for _ in 0..3 {
            // CPSID f; MSR FAULTMASK, r0; MRS r4, FAULTMASK
            engine.step().unwrap();
            assert_eq!(engine.cpu().faultmask(), 0);
            assert_eq!(engine.cpu().xpsr() & 0x1ff, exception);
        }
        assert_eq!(engine.cpu().registers()[4], 0);
    }
}

#[test]
fn synchronous_faults_lock_up_instead_of_entering_hardfault_when_faultmask_is_set() {
    let profile = Profile::stm32h725vet6();
    for fault in [0xde00, 0xdf00] {
        // UDF and SVC
        let firmware = image(FLASH, 0x2405_0000, &[0xb671, fault]);
        let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
        engine
            .bus_mut()
            .map_cortex_system(profile.cpu, FLASH)
            .unwrap();
        engine.step().unwrap();
        engine.step().unwrap();
        assert!(matches!(
            engine.state(),
            State::Paused(StopReason::CpuLockUp)
        ));
        assert_eq!(engine.cpu().pc(), FLASH + 10);
        assert_eq!(engine.cpu().xpsr() & 0x1ff, 0);
        assert!(engine.lock_up().is_some());
    }
}

#[test]
fn thumb2_reversals_accept_high_registers_and_preserve_flags() {
    let firmware = image(
        FLASH,
        0x2405_0000,
        &[
            0x2801, // CMP r0, #1
            0xfa98, 0xf488, // REV.W r4, r8 (used by LibreCalc)
            0xfa98, 0xf998, // REV16.W r9, r8
            0xfa98, 0xfaa8, // RBIT r10, r8
            0xfa98, 0xfbb8, // REVSH.W r11, r8
        ],
    );
    let mut engine = Engine::boot(&Profile::stm32h725vet6(), &firmware, None, None).unwrap();
    engine.set_debug_register(8, 0x1234_80a5).unwrap();
    engine.step().unwrap();
    let xpsr = engine.cpu().xpsr();
    for (index, (dst, expected)) in [
        (4, 0xa580_3412),
        (9, 0x3412_a580),
        (10, 0xa501_2c48),
        (11, 0xffff_a580),
    ]
    .into_iter()
    .enumerate()
    {
        engine.step().unwrap();
        assert_eq!(engine.cpu().registers()[dst], expected);
        assert_eq!(engine.cpu().pc(), FLASH + 10 + (index as u32 + 1) * 4);
        assert_eq!(engine.cpu().xpsr(), xpsr);
    }
    assert_eq!(engine.cpu().registers()[8], 0x1234_80a5);
}

#[test]
fn thumb2_most_significant_multiplies_keep_the_top_word_and_preserve_flags() {
    let firmware = image(
        FLASH,
        0x2405_0000,
        &[
            0xfb50, 0xf201, // SMMUL r2, r0, r1
            0xfb50, 0xf311, // SMMULR r3, r0, r1
            0xfb50, 0x4501, // SMMLA r5, r0, r1, r4
            0xfb60, 0x4601, // SMMLS r6, r0, r1, r4
            0xfb60, 0x4711, // SMMLSR r7, r0, r1, r4
            0xfb51, 0xf106, // SMMUL r1, r1, r6 (Rust's float formatting, LibreCalc)
        ],
    );
    for (left, right, expected) in [
        (
            0x8000_0001,
            0x7fff_ffff,
            [
                0xc000_0000,
                0xc000_0001,
                0xd234_5678,
                0x5234_5677,
                0x5234_5677,
            ],
        ),
        (
            0x0001_8000,
            0x0000_8000,
            [0, 1, 0x1234_5678, 0x1234_5677, 0x1234_5677],
        ),
    ] {
        let mut engine = Engine::boot(&Profile::stm32h725vet6(), &firmware, None, None).unwrap();
        engine.set_debug_register(0, left).unwrap();
        engine.set_debug_register(1, right).unwrap();
        engine.set_debug_register(4, 0x1234_5678).unwrap();
        let xpsr = engine.cpu().xpsr();
        for (dst, expected) in [2, 3, 5, 6, 7].into_iter().zip(expected) {
            engine.step().unwrap();
            assert_eq!(engine.cpu().registers()[dst], expected, "r{dst}");
        }
        engine.step().unwrap();
        let top = (i64::from(right as i32) * i64::from(expected[3] as i32)) >> 32;
        assert_eq!(engine.cpu().registers()[1], top as u32);
        assert_eq!(engine.cpu().registers()[0], left);
        assert_eq!(engine.cpu().xpsr(), xpsr);
    }
}

#[test]
fn thumb2_saturating_arithmetic_clamps_both_stages_and_sets_sticky_q() {
    let firmware = image(
        FLASH,
        0x2405_0000,
        &[
            0xfa80, 0xf486, // QADD r4, r6, r0 (used by LibreCalc)
            0xfa81, 0xf595, // QDADD r5, r5, r1
            0xfa82, 0xf7a3, // QSUB r7, r3, r2
            0xfa82, 0xf8b1, // QDSUB r8, r1, r2
        ],
    );
    let mut engine = Engine::boot(&Profile::stm32h725vet6(), &firmware, None, None).unwrap();
    for (register, value) in [
        (0, 7),
        (1, 0x4000_0000),
        (2, 3),
        (3, 0x8000_0000),
        (5, u32::MAX),
        (6, 5),
        (25, 0xa100_0000),
    ] {
        engine.set_debug_register(register, value).unwrap();
    }
    for (dst, result, psr) in [
        (4, 12, 0xa100_0000),
        (5, 0x7fff_fffe, 0xa900_0000),
        (7, 0x8000_0000, 0xa900_0000),
        (8, 0x3fff_fffa, 0xa900_0000),
    ] {
        engine.step().unwrap();
        assert_eq!(engine.cpu().registers()[dst], result);
        assert_eq!(engine.cpu().xpsr(), psr);
    }
}

#[test]
fn thumb2_ssat_usat_shift_then_clamp_and_set_sticky_q() {
    // USAT r0, #4, r0 (i16::clamp in LibreCalc's slider), SSAT r1, #8, r2, ASR #4.
    let firmware = image(FLASH, 0x2405_0000, &[0xf380, 0x0004, 0xf322, 0x1107]);
    for (value, usat, usat_q, ssat, ssat_q) in [
        (7, 7, false, 0, false),
        (u32::MAX - 4, 0, true, u32::MAX, false),
        (100, 15, true, 6, false),
        (0x8000, 15, true, 127, true),
        (0xffff_7000, 0, true, (-128i32) as u32, true),
    ] {
        let mut engine = Engine::boot(&Profile::stm32h725vet6(), &firmware, None, None).unwrap();
        engine.set_debug_register(0, value).unwrap();
        engine.set_debug_register(2, value).unwrap();
        engine.set_debug_register(25, 0xa100_0000).unwrap();
        engine.step().unwrap();
        assert_eq!(engine.cpu().registers()[0], usat);
        assert_eq!(engine.cpu().xpsr(), 0xa100_0000 | u32::from(usat_q) << 27);
        engine.set_debug_register(25, 0xa100_0000).unwrap();
        engine.step().unwrap();
        assert_eq!(engine.cpu().registers()[1], ssat);
        assert_eq!(engine.cpu().xpsr(), 0xa100_0000 | u32::from(ssat_q) << 27);
    }
}

#[test]
fn thumb2_parallel_arithmetic_works_per_lane_and_sets_ge_for_plain_forms() {
    let firmware = image(
        FLASH,
        0x2405_0000,
        &[
            0xfa82, 0xf213, // QADD8 r2, r2, r3 (i8::saturating_add in LibreCalc's Units)
            0xfa80, 0xf441, // UADD8 r4, r0, r1
            0xfad0, 0xf561, // UHSUB16 r5, r0, r1
        ],
    );
    let mut engine = Engine::boot(&Profile::stm32h725vet6(), &firmware, None, None).unwrap();
    for (register, value) in [
        (0, 0xff01_8000),
        (1, 0x0201_8001),
        (2, 0x7f80_0110),
        (3, 0x01ff_f001),
        (25, 0xa100_0000),
    ] {
        engine.set_debug_register(register, value).unwrap();
    }
    for (dst, result, psr) in [
        (2, 0x7f80_f111, 0xa100_0000),
        (4, 0x0102_0001, 0xa10a_0000),
        (5, 0x7e80_ffff, 0xa10a_0000),
    ] {
        engine.step().unwrap();
        assert_eq!(engine.cpu().registers()[dst], result);
        assert_eq!(engine.cpu().xpsr(), psr);
    }
}

#[test]
fn debugger_watchpoints_stop_before_overlapping_guest_accesses() {
    let ram = 0x2400_0000;
    let image = image(FLASH, 0x2405_0000, &[0x6008, 0x680a, 0xbe03]); // STR, LDR, BKPT.
    let mut engine = Engine::boot(&Profile::stm32h725vet6(), &image, None, None).unwrap();
    engine.set_debug_register(0, 0x1234_5678).unwrap();
    engine.set_debug_register(1, ram).unwrap();
    engine
        .set_debug_watchpoint(WatchpointKind::Write, ram + 1, 2, true)
        .unwrap();
    engine
        .set_debug_watchpoint(WatchpointKind::Read, ram + 3, 1, true)
        .unwrap();
    engine.bus_mut().write(ram, Width::Word, 0).unwrap();
    assert_eq!(engine.bus().read(ram, Width::Word).unwrap(), 0);

    engine.set_speed(0);
    engine.run(None).unwrap();
    assert_eq!(engine.tick(), None);
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::DebugWatchpoint(WatchpointHit { kind: WatchpointKind::Write, address }))
            if *address == ram + 1
    ));
    assert_eq!(engine.cpu().pc(), FLASH + 8);
    assert_eq!(engine.executed(), 0);
    assert_eq!(engine.bus().read(ram, Width::Word).unwrap(), 0);

    engine
        .set_debug_watchpoint(WatchpointKind::Write, ram + 1, 2, false)
        .unwrap();
    engine.step().unwrap();
    assert_eq!(engine.cpu().pc(), FLASH + 10);
    assert_eq!(engine.executed(), 1);
    assert_eq!(engine.bus().read(ram, Width::Word).unwrap(), 0x1234_5678);
    engine.step().unwrap();
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::DebugWatchpoint(WatchpointHit { kind: WatchpointKind::Read, address }))
            if *address == ram + 3
    ));
    assert_eq!(engine.cpu().registers()[2], 0);
    assert_eq!(engine.cpu().pc(), FLASH + 10);
    assert_eq!(engine.executed(), 1);
    engine.clear_debug_points();
    engine.step().unwrap();
    assert_eq!(engine.cpu().registers()[2], 0x1234_5678);
    assert_eq!(engine.cpu().pc(), FLASH + 12);
    engine.step().unwrap();
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::Breakpoint(3))
    ));
}

#[test]
fn stack_relative_word_transfers_use_the_selected_stack_and_respect_watchpoints() {
    let psp = 0x2400_0100;
    let firmware = image(
        FLASH,
        0x2405_0000,
        &[
            0xf382, 0x8809, // MSR PSP, r2
            0xf383, 0x8814, // MSR CONTROL, r3
            0x429b, 0xbf18, // CMP r3, r3; IT NE
            0x9000, 0x9001, // STRNE r0, [sp]; STR r0, [sp, #4]
            0x9901, 0x9902, // LDR r1, [sp, #4]; LDR r1, [sp, #8]
        ],
    );
    let mut engine = Engine::boot(&Profile::stm32h725vet6(), &firmware, None, None).unwrap();
    engine.set_debug_register(0, 0x1234_5678).unwrap();
    engine.set_debug_register(2, psp).unwrap();
    engine.set_debug_register(3, 2).unwrap();
    for _ in 0..6 {
        engine.step().unwrap();
    }
    assert_eq!(engine.bus().read(psp, Width::Word).unwrap(), 0);
    assert_eq!(
        engine.bus().read(psp + 4, Width::Word).unwrap(),
        0x1234_5678
    );
    assert_eq!(engine.executed(), 6);

    let pc = engine.cpu().pc();
    engine
        .set_debug_watchpoint(WatchpointKind::Read, psp + 4, 4, true)
        .unwrap();
    engine.step().unwrap();
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::DebugWatchpoint(WatchpointHit { kind: WatchpointKind::Read, address }))
            if *address == psp + 4
    ));
    assert_eq!(engine.cpu().pc(), pc);
    assert_eq!(engine.cpu().registers()[1], 0);
    assert_eq!(engine.executed(), 6);
    engine.clear_debug_points();
    engine.step().unwrap();
    assert_eq!(engine.cpu().registers()[1], 0x1234_5678);
    assert_eq!(engine.cpu().pc(), pc + 2);

    engine.set_debug_register(13, 0xffff_0000).unwrap();
    let registers = engine.cpu().registers();
    engine.step().unwrap();
    assert!(matches!(engine.state(), State::Faulted(_)));
    assert_eq!(engine.cpu().registers(), registers);
    assert_eq!(engine.executed(), 7);
}

#[test]
fn thumb_arithmetic_preserves_carry_overflow_and_it_flags() {
    let firmware = image(
        FLASH,
        0x2405_0000,
        &[
            0x3001, // ADDS r0, #1
            0x4281, // CMP r1, r0
            0x3101, // ADDS r1, #1
            0x1e4a, // SUBS r2, r1, #1
            0x184b, // ADDS r3, r1, r1
            0x1a42, // SUBS r2, r0, r1
            0xbf48, 0x3201, // IT MI; ADDMI r2, #1
            0xbf58, 0x4280, // IT PL; skipped CMPPL r0, r0
            0xbf48, 0x4280, // IT MI; CMPMI r0, r0
            0x3a01, // SUBS r2, #1
        ],
    );
    let mut engine = Engine::boot(&Profile::stm32h725vet6(), &firmware, None, None).unwrap();
    engine.set_debug_register(0, u32::MAX).unwrap();
    engine.set_debug_register(1, i32::MAX as u32).unwrap();

    for (register, result, nzcv) in [
        (0, 0, 0b0110),
        (1, 0x7fff_ffff, 0b0010),
        (1, 0x8000_0000, 0b1001),
        (2, 0x7fff_ffff, 0b0011),
        (3, 0, 0b0111),
        (2, 0x8000_0000, 0b1001),
        (2, 0x8000_0000, 0b1001),
        (2, 0x8000_0001, 0b1001),
        (0, 0, 0b1001),
        (0, 0, 0b1001),
        (0, 0, 0b1001),
        (0, 0, 0b0110),
        (2, 0x8000_0000, 0b1010),
    ] {
        engine.step().unwrap();
        assert_eq!(engine.cpu().registers()[register], result);
        assert_eq!(engine.cpu().xpsr() >> 28, nzcv);
    }
}

#[test]
fn handler_fast_paths_preserve_conditional_flow_and_exception_return() {
    let profile = Profile::stm32h725vet6();
    let mut firmware = vec![0; 0xa0];
    for (offset, word) in [(0, 0x2405_0000u32), (4, FLASH + 0x81), (44, FLASH + 0x91)] {
        firmware[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
    }
    firmware[0x80..0x84].copy_from_slice(&[0, 0xdf, 3, 0xbe]); // SVC; BKPT #3
    // NOP; ADDS r4,#1; BEQ; BNE; skipped ADDS r4,#2; MOV pc,lr.
    firmware[0x90..0x9c]
        .copy_from_slice(&[0, 0xbf, 1, 0x34, 0, 0xd0, 0, 0xd1, 2, 0x34, 0xf7, 0x46]);
    let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
    engine
        .bus_mut()
        .map_cortex_system(profile.cpu, FLASH)
        .unwrap();

    engine.step().unwrap();
    engine.step().unwrap();
    engine.step().unwrap();
    assert_eq!(engine.cpu().xpsr() & 0x1ff, 11);
    assert_eq!(engine.cpu().pc(), FLASH + 0x94);
    assert_eq!(engine.cpu().registers()[4], 1);
    engine.step().unwrap();
    assert_eq!(engine.cpu().pc(), FLASH + 0x96);
    engine.step().unwrap();
    assert_eq!(engine.cpu().pc(), FLASH + 0x9a);
    assert_eq!(engine.cpu().registers()[4], 1);
    engine.step().unwrap();
    assert_eq!(engine.cpu().xpsr() & 0x1ff, 0);
    assert_eq!(engine.cpu().pc(), FLASH + 0x82);
    engine.step().unwrap();
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::Breakpoint(3))
    ));
}

#[test]
fn watchpoint_on_second_word_leaves_multiple_store_unexecuted() {
    let ram = 0x2400_0000;
    let image = image(FLASH, 0x2405_0000, &[0xc105]); // STMIA r1!, {r0,r2}.
    let mut engine = Engine::boot(&Profile::stm32h725vet6(), &image, None, None).unwrap();
    engine.set_debug_register(0, 10).unwrap();
    engine.set_debug_register(1, ram).unwrap();
    engine.set_debug_register(2, 20).unwrap();
    engine
        .set_debug_watchpoint(WatchpointKind::Access, ram + 4, 4, true)
        .unwrap();
    engine.step().unwrap();
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::DebugWatchpoint(WatchpointHit { kind: WatchpointKind::Access, address }))
            if *address == ram + 4
    ));
    assert_eq!(engine.cpu().pc(), FLASH + 8);
    assert_eq!(engine.cpu().registers()[1], ram);
    assert_eq!(engine.bus().read(ram, Width::Word).unwrap(), 0);
    assert_eq!(engine.bus().read(ram + 4, Width::Word).unwrap(), 0);
    engine.clear_debug_points();
    engine.step().unwrap();
    assert_eq!(engine.cpu().registers()[1], ram + 8);
    assert_eq!(engine.bus().read(ram, Width::Word).unwrap(), 10);
    assert_eq!(engine.bus().read(ram + 4, Width::Word).unwrap(), 20);
}

#[test]
fn instruction_decode_cache_checks_both_thumb2_halfwords_after_ram_changes() {
    let ram = 0x2400_0000;
    let image = image(ram, 0x2405_0000, &[0xf240, 0x1023]); // MOVW r0,#0x123
    let mut engine = Engine::boot(&Profile::stm32h725vet6(), &image, Some(ram), None).unwrap();
    engine.step().unwrap();
    assert_eq!(engine.cpu().registers()[0], 0x123);
    engine
        .bus_mut()
        .write(ram + 10, Width::Half, 0x1067)
        .unwrap();
    engine.reset().unwrap();
    engine.step().unwrap();
    assert_eq!(engine.cpu().registers()[0], 0x167);
}

#[test]
fn thumb2_fetch_checks_execute_permission_for_each_mapping() {
    let mut profile = Profile::stm32h725vet6();
    let flash = profile.memory.iter_mut().find(|r| r.base == FLASH).unwrap();
    flash.size = 10;
    let mut upper_half = flash.clone();
    upper_half.name = "upper halfword".into();
    upper_half.base = FLASH + 10;
    upper_half.size = 2;
    let firmware = image(FLASH, 0x2405_0000, &[0xf240]);

    for (permissions, executable) in [("r", false), ("rx", true)] {
        upper_half.permissions = permissions.into();
        profile.memory.push(upper_half.clone());
        let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
        engine
            .bus_mut()
            .load(upper_half.base, &0x1023u16.to_le_bytes())
            .unwrap();
        let step = engine.step();
        if executable {
            step.unwrap();
            assert_eq!(engine.cpu().registers()[0], 0x123);
        } else {
            assert_eq!(engine.cpu().registers()[0], 0);
            assert!(matches!(engine.state(), State::Faulted(_)));
        }
        profile.memory.pop();
    }
}

#[test]
fn failed_conditional_load_preserves_pc_and_it_state() {
    // MVNS r0, r0; CMP r1, #0; IT EQ; LDREQ r1, [r0].
    let firmware = image(FLASH, 0x2405_0000, &[0x43c0, 0x2900, 0xbf08, 0x6801]);
    let mut engine = Engine::boot(&Profile::stm32h725vet6(), &firmware, None, None).unwrap();
    for _ in 0..3 {
        engine.step().unwrap();
    }
    let registers = engine.cpu().registers();
    let xpsr = engine.cpu().xpsr();
    assert_eq!(registers[0], u32::MAX);
    assert_eq!(registers[15], FLASH + 14);

    engine.step().unwrap();
    assert!(matches!(engine.state(), State::Faulted(_)));
    assert_eq!(engine.cpu().registers(), registers);
    assert_eq!(engine.cpu().xpsr(), xpsr);
}

#[test]
fn pendsv_waits_for_svc_to_return_and_can_be_canceled() {
    let mut firmware = vec![0; 0xb0];
    for (offset, value) in [
        (0, 0x2405_0000),
        (4, FLASH + 0x81),
        (44, FLASH + 0x91),
        (56, FLASH + 0xa1),
    ] {
        firmware[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    firmware[0x80..0x84].copy_from_slice(&[0x00, 0xdf, 0x00, 0xbe]); // SVC; BKPT
    firmware[0x90..0x94].copy_from_slice(&[0x01, 0x34, 0x70, 0x47]); // ADDS r4,#1; BX LR
    firmware[0xa0..0xa4].copy_from_slice(&[0x01, 0x35, 0x70, 0x47]); // ADDS r5,#1; BX LR
    let profile = Profile::stm32h725vet6();
    let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
    let bus = engine.bus_mut();
    bus.map_cortex_system(profile.cpu, FLASH).unwrap();
    let icsr = 0xe000_ed04;
    bus.write(0xe000_ed20, Width::Word, 0x00f0_0000).unwrap();
    bus.write(icsr, Width::Word, 1 << 28).unwrap();
    assert_eq!(bus.read(icsr, Width::Word).unwrap(), 1 << 28);
    bus.write(icsr, Width::Word, 1 << 27).unwrap();
    engine.step().unwrap(); // SVC
    assert_eq!(engine.bus().read(icsr, Width::Word).unwrap(), 11);
    engine.bus_mut().write(icsr, Width::Word, 1 << 28).unwrap();
    engine.step().unwrap(); // SVC handler increments r4.
    assert_eq!(
        engine.bus().read(icsr, Width::Word).unwrap(),
        (1 << 28) | 11
    );
    engine.step().unwrap(); // SVC handler returns.
    assert_eq!(engine.bus().read(icsr, Width::Word).unwrap(), 1 << 28);
    engine.step().unwrap(); // PendSV handler increments r5.
    assert_eq!(engine.bus().read(icsr, Width::Word).unwrap(), 14);
    engine.step().unwrap();
    assert_eq!(engine.bus().read(icsr, Width::Word).unwrap(), 0);
    assert_eq!(engine.cpu().registers()[4..6], [1, 1]);
}

#[test]
fn paged_reads_preserve_little_endian_order_and_erased_bytes() {
    let mut bus = Bus::new(&Profile::stm32f042k6()).unwrap();
    bus.load(FLASH + 4094, &[0x12, 0x34, 0x56, 0x78]).unwrap();
    assert_eq!(bus.fetch(4094).unwrap(), 0x3412);
    assert_eq!(bus.read(FLASH + 4094, Width::Word).unwrap(), 0x7856_3412);
    assert_eq!(bus.read(FLASH + 4095, Width::Half).unwrap(), 0x5634);
    assert_eq!(bus.read(FLASH + 4096, Width::Word).unwrap(), 0xffff_7856);
    assert_eq!(bus.read(FLASH + 8192, Width::Word).unwrap(), u32::MAX);
    assert_eq!(bus.read(0x2000_0000, Width::Word).unwrap(), 0);
}

#[test]
fn restoring_memory_preserves_cross_page_writes_and_clears_new_pages() {
    let ram = 0x2400_0000;
    let profile = Profile::stm32h725vet6();
    let mut engine =
        Engine::boot(&profile, &image(FLASH, ram + 0x1000, &[0xbe00]), None, None).unwrap();
    engine
        .bus_mut()
        .write(ram + 4095, Width::Word, 0xabcd_1234)
        .unwrap();
    let saved = engine.save_state().unwrap();
    engine
        .bus_mut()
        .write(ram + 4095, Width::Word, u32::MAX)
        .unwrap();
    engine
        .bus_mut()
        .write(ram + 8192, Width::Word, u32::MAX)
        .unwrap();
    engine.restore_state(&saved).unwrap();
    assert_eq!(
        engine.bus().read(ram + 4095, Width::Word).unwrap(),
        0xabcd_1234
    );
    assert_eq!(engine.bus().read(ram + 8192, Width::Word).unwrap(), 0);
}

#[test]
fn instruction_fetch_rechecks_the_mapping_and_reads_live_bytes() {
    let mut bus = Bus::new(&Profile::stm32h725vet6()).unwrap();
    let ram = 0x2400_0000;
    bus.load(FLASH, &[0x12, 0x34]).unwrap();
    bus.write(ram, Width::Half, 0xbf00).unwrap();
    assert_eq!(bus.fetch(FLASH).unwrap(), 0x3412);
    assert_eq!(bus.fetch(ram).unwrap(), 0xbf00);
    assert!(bus.fetch(0x5802_0000).is_err());
    assert!(bus.fetch(ram + 1).is_err());
    bus.write(ram, Width::Half, 0xbe07).unwrap();
    assert_eq!(bus.fetch(ram).unwrap(), 0xbe07);
    assert_eq!(bus.fetch(FLASH).unwrap(), 0x3412);
}

#[test]
fn udf_in_hardfault_locks_the_core_until_reset() {
    let profile = Profile::stm32h725vet6();
    let mut firmware = vec![0; 0x84];
    for (offset, value) in [(0, 0x2002_0000u32), (4, FLASH + 0x81), (12, FLASH + 0x83)] {
        firmware[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    firmware[0x80..].copy_from_slice(&[0x00, 0xde, 0x00, 0xde]);
    let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
    engine
        .bus_mut()
        .map_cortex_system(profile.cpu, FLASH)
        .unwrap();
    engine.set_speed(0);
    engine.run(None).unwrap();
    assert_eq!(engine.tick(), None);
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::CpuLockUp)
    ));
    assert!(matches!(
        engine.lock_up(),
        Some(stm32_emulator::cpu::CpuError::LockUp { exception: 3, .. })
    ));
    assert_eq!(engine.cpu().pc(), FLASH + 0x82);
    assert!(engine.run(None).is_err());
    assert!(engine.step().is_err());
    assert_ne!(
        engine.bus().read(0xe000_ed28, Width::Word).unwrap() & (1 << 16),
        0
    );

    engine.reset().unwrap();
    assert!(engine.lock_up().is_none());
    engine.set_pause_on_lock_up(false);
    engine.run(None).unwrap();
    assert!(engine.tick().is_some());
    assert!(engine.is_running());
    let clock = engine.bus().instruction_clock().unwrap();
    let before = clock.ticks();
    assert!(engine.tick().is_some());
    assert!(clock.ticks() > before);
    assert_eq!(engine.executed(), 0);
    assert_eq!(engine.cpu().pc(), FLASH + 0x82);
    engine.set_pause_on_lock_up(true);
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::CpuLockUp)
    ));
}

fn image(base: u32, sp: u32, code: &[u16]) -> Vec<u8> {
    sp.to_le_bytes()
        .into_iter()
        .chain((base + 9).to_le_bytes())
        .chain(code.iter().flat_map(|word| word.to_le_bytes()))
        .collect()
}

#[test]
fn f042_boot_alias_executes_a_thumb_subroutine_and_reports_faults() {
    let profile = Profile::stm32f042k6();
    let sp = 0x2000_1800;
    let firmware = image(
        FLASH,
        sp,
        &[
            0x2005, // movs r0, #5
            0xf000, 0xf805, // bl subroutine
            0x2808, // cmp r0, #8
            0xd101, // bne failure
            0xbe07, // bkpt #7
            0xde00, // udf #0
            0xbe01, // failure: bkpt #1
            0xb502, // subroutine: push {r1, lr}
            0x3003, // adds r0, #3
            0xbd02, // pop {r1, pc}
        ],
    );
    let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
    assert_eq!(engine.bus().read(0, Width::Word).unwrap(), sp);
    assert_eq!(engine.cpu().msp(), sp);
    assert_eq!(engine.cpu().pc(), FLASH + 8);
    engine.set_speed(0);
    engine.step().unwrap();
    assert_eq!(engine.cpu().registers()[0], 5);

    engine.run(Some(1)).unwrap();
    assert_eq!(engine.tick(), None);
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::LimitReached)
    ));
    assert_eq!(engine.cpu().pc(), FLASH + 0x18);
    engine.run(None).unwrap();
    engine.pause();
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::Requested)
    ));
    assert_eq!(engine.tick(), None);

    engine.run(None).unwrap();
    assert_eq!(engine.tick(), None);
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::Breakpoint(7))
    ));
    assert_eq!(engine.executed(), 8);
    assert_eq!(engine.cpu().registers()[0], 8);
    assert_eq!(engine.cpu().msp(), sp);
    assert_ne!(engine.cpu().xpsr() & (1 << 30), 0);

    engine.step().unwrap();
    assert!(matches!(engine.state(), State::Faulted(_)));
    assert_eq!(engine.cpu().pc(), FLASH + 0x14);
    assert_eq!(engine.executed(), 8);
    engine.reset().unwrap();
    assert_eq!(engine.cpu().pc(), FLASH + 8);
    assert_eq!(engine.executed(), 0);
}

#[test]
fn h725_boots_from_an_offset_and_decodes_wide_moves_and_banked_sp() {
    let profile = Profile::stm32h725vet6();
    let base = FLASH + 0x200;
    let sp = 0x2002_0000;
    let firmware = image(
        base,
        sp,
        &[
            0xf64a, 0x30cd, // movw r0, #0xabcd
            0xf2c1, 0x2034, // movt r0, #0x1234
            0x2102, // movs r1, #2
            0xf380, 0x8809, // msr psp, r0
            0xf381, 0x8814, // msr control, r1
            0xf3ef, 0x8209, // mrs r2, psp
            0xbe00, // bkpt
        ],
    );
    let mut engine = Engine::boot(&profile, &firmware, Some(base), None).unwrap();
    assert_eq!(engine.cpu().pc(), base + 8);
    engine.set_speed(0);
    engine.run(None).unwrap();
    assert_eq!(engine.tick(), None);
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::Breakpoint(0))
    ));
    let registers = engine.cpu().registers();
    assert_eq!(registers[0], 0x1234_abcd);
    assert_eq!(registers[2], 0x1234_abcc);
    assert_eq!(registers[13], 0x1234_abcc);
    assert_eq!(engine.cpu().msp(), sp);

    let bus = engine.bus();
    assert!(bus.read(FLASH + 512 * 1024 - 1, Width::Byte).is_ok());
    assert!(bus.read(FLASH + 512 * 1024, Width::Byte).is_err());
    assert!(bus.read(0x2404_fffc, Width::Word).is_ok());
    assert!(bus.read(0x2405_0000, Width::Byte).is_err());
}

#[test]
fn firmware_drives_gpio_on_both_profiles_and_reset_retains_ram() {
    for (profile, rcc_enable, mask, gpio, sp) in [
        (
            Profile::stm32f042k6(),
            0x4002_1014,
            1 << 17,
            0x4800_0000,
            0x2000_1800,
        ),
        (
            Profile::stm32h725vet6(),
            0x5802_44e0,
            1,
            0x5802_0000,
            0x2002_0000,
        ),
    ] {
        let mut firmware = image(
            FLASH,
            sp,
            &[
                0x4805, // ldr r0, =RCC enable register
                0x4906, // ldr r1, =GPIO clock mask
                0x6001, // str r1, [r0]
                0x4806, // ldr r0, =GPIO base
                0x2101, // movs r1, #1
                0x6001, // str r1, [r0] (MODER)
                0x6181, // str r1, [r0, #24] (BSRR)
                0x6902, // ldr r2, [r0, #16] (IDR)
                0xbe00, 0, 0, 0,
            ],
        );
        let literals: [u32; 3] = [rcc_enable, mask, gpio];
        for literal in literals {
            firmware.extend(literal.to_le_bytes());
        }
        let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
        engine.set_speed(0);
        engine.run(Some(20)).unwrap();
        assert_eq!(engine.tick(), None);
        assert!(matches!(
            engine.state(),
            State::Paused(StopReason::Breakpoint(0))
        ));
        assert_eq!(engine.cpu().registers()[2], 1);
        engine.reset().unwrap();

        let bus = engine.bus_mut();
        assert!(bus.write(FLASH, Width::Word, 0).is_err());
        assert!(bus.fetch(gpio).is_err());
        assert!(bus.write(gpio + 1, Width::Half, 0).is_err());
        bus.write(0x2000_0000, Width::Word, 42).unwrap();
        bus.write(gpio + 0x14, Width::Word, 1).unwrap(); // Gate closed.
        bus.write(rcc_enable, Width::Word, mask).unwrap();
        assert_eq!(bus.read(gpio + 0x14, Width::Word).unwrap(), 0);
        bus.write(gpio, Width::Byte, 1).unwrap();
        bus.write(gpio + 0x18, Width::Half, 3).unwrap();
        assert_eq!(bus.read(gpio + 0x14, Width::Word).unwrap(), 3);
        assert_eq!(bus.read(gpio + 0x10, Width::Word).unwrap(), 1);
        bus.write(gpio + 0x1a, Width::Half, 1).unwrap();
        assert_eq!(bus.read(gpio + 0x14, Width::Word).unwrap(), 2);
        assert_eq!(bus.read(gpio + 0x10, Width::Word).unwrap(), 0);
        engine.reset().unwrap();
        let bus = engine.bus_mut();
        assert_eq!(bus.read(rcc_enable, Width::Word).unwrap(), 0);
        bus.write(rcc_enable, Width::Word, mask).unwrap();
        assert_eq!(bus.read(gpio + 0x14, Width::Word).unwrap(), 0);
        assert_eq!(bus.read(0x2000_0000, Width::Word).unwrap(), 42);
    }
}

#[test]
fn bus_rejects_overlaps_bad_aliases_and_cross_region_access() {
    let mut profile = Profile::stm32f042k6();
    let mut bus = Bus::new(&profile).unwrap();
    assert!(bus.load(FLASH + 32 * 1024 - 1, &[1, 2]).is_err());
    assert_eq!(bus.read(FLASH + 32 * 1024 - 1, Width::Byte).unwrap(), 0xff);

    profile.memory[0].size = 64 * 1024;
    assert!(Bus::new(&profile).is_err());
    profile.memory[0].size = 32 * 1024;
    profile.peripherals[0].base = FLASH;
    assert!(Bus::new(&profile).is_err());
}

#[test]
fn firmware_can_use_a_peripheral_supplied_by_a_library_consumer() {
    #[derive(Default)]
    struct Register(u32);

    impl Device for Register {
        fn read(&self, _: u32) -> u32 {
            self.0
        }

        fn write(&mut self, _: u32, value: u32, mask: u32) {
            self.0 = (self.0 & !mask) | (value & mask);
        }

        fn reset(&mut self) {
            self.0 = 0;
        }
    }

    const DEVICE_ADDRESS: u32 = 0x6000_0000;
    let profile = Profile::stm32h725vet6();
    let mut firmware = image(
        FLASH,
        0x2002_0000,
        &[
            0x4801, // ldr r0, =DEVICE_ADDRESS
            0x212a, // movs r1, #42
            0x6001, // str r1, [r0]
            0x6802, // ldr r2, [r0]
        ],
    );
    firmware.extend(DEVICE_ADDRESS.to_le_bytes());
    let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
    let bus = engine.bus_mut();
    assert!(
        bus.map_device("Custom", FLASH, 4, Register::default())
            .is_err()
    );
    bus.map_device("Custom", DEVICE_ADDRESS, 4, Register::default())
        .unwrap();
    assert!(
        bus.map_device("Another", DEVICE_ADDRESS, 4, Register::default())
            .is_err()
    );

    for _ in 0..4 {
        engine.step().unwrap();
    }
    assert_eq!(engine.cpu().registers()[2], 42);
    assert_eq!(engine.bus().read(DEVICE_ADDRESS, Width::Word).unwrap(), 42);
    engine.reset().unwrap();
    assert_eq!(engine.bus().read(DEVICE_ADDRESS, Width::Word).unwrap(), 0);
}

#[test]
fn systick_vectors_to_guest_handler_and_restores_thread_registers() {
    let mut firmware = vec![0; 0x98];
    let stack = 0x2405_0000u32;
    firmware[..4].copy_from_slice(&stack.to_le_bytes());
    firmware[4..8].copy_from_slice(&(FLASH + 0x81).to_le_bytes());
    firmware[60..64].copy_from_slice(&(FLASH + 0x91).to_le_bytes());
    firmware[0x80..0x84].copy_from_slice(&[0x05, 0x20, 0xfd, 0xe7]); // movs r0,#5; b 0x80
    firmware[0x90..0x96].copy_from_slice(&[0x01, 0x34, 0x00, 0x20, 0x70, 0x47]); // adds r4,#1; movs r0,#0; bx lr
    let profile = Profile::stm32h725vet6();
    let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
    let bus = engine.bus_mut();
    bus.map_cortex_system(profile.cpu, FLASH).unwrap();
    bus.write(0xe000_e014, Width::Word, 10).unwrap();
    bus.write(0xe000_e010, Width::Word, 7).unwrap();
    for _ in 0..14 {
        engine.step().unwrap();
    }
    let cpu = engine.cpu();
    assert_eq!(cpu.registers()[4], 1);
    assert_eq!(cpu.registers()[0], 5);
    assert_eq!(cpu.msp(), stack);
    assert_eq!(cpu.xpsr() & 0x1ff, 0);
}

#[test]
fn systick_wakes_and_preempts_svc_waiting_on_msp() {
    let mut firmware = vec![0; 0xe0];
    let stack = 0x2405_0000u32;
    firmware[..4].copy_from_slice(&stack.to_le_bytes());
    firmware[4..8].copy_from_slice(&(FLASH + 0xa1).to_le_bytes());
    firmware[44..48].copy_from_slice(&(FLASH + 0xc1).to_le_bytes());
    firmware[60..64].copy_from_slice(&(FLASH + 0xd1).to_le_bytes());
    firmware[0xa0..0xa6].copy_from_slice(&[0x05, 0x20, 0x00, 0xdf, 0x00, 0xbe]); // MOVS, SVC, BKPT
    firmware[0xc0..0xc6].copy_from_slice(&[0x30, 0xbf, 0x01, 0x34, 0x70, 0x47]); // WFI, ADDS r4, BX
    firmware[0xd0..0xd6].copy_from_slice(&[0x01, 0x35, 0x00, 0x20, 0x70, 0x47]); // ADDS r5, MOVS, BX
    let profile = Profile::stm32h725vet6();
    let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
    let bus = engine.bus_mut();
    bus.map_cortex_system(profile.cpu, FLASH).unwrap();
    bus.write(0xe000_ed1c, Width::Word, 0x8000_0000).unwrap();
    bus.write(0xe000_e014, Width::Word, 31).unwrap();
    bus.write(0xe000_e010, Width::Word, 7).unwrap();
    let mut active = Vec::new();
    for _ in 0..15 {
        engine.step().unwrap();
        let icsr = engine.bus().read(0xe000_ed04, Width::Word).unwrap();
        assert_eq!(icsr & 0x1ff, engine.cpu().xpsr() & 0x1ff);
        if active.last() != Some(&(icsr & 0x1ff)) {
            active.push(icsr & 0x1ff);
        }
        if matches!(engine.state(), State::Paused(StopReason::Breakpoint(0))) {
            break;
        }
    }
    assert_eq!(active, [0, 11, 15, 11, 0]);
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::Breakpoint(0))
    ));
    let cpu = engine.cpu();
    assert_eq!(cpu.registers()[4..6], [1, 1]);
    assert_eq!(cpu.registers()[0], 5);
    assert_eq!(cpu.msp(), stack);
    assert_eq!(cpu.xpsr() & 0x1ff, 0);
}

#[test]
fn svc_extended_frame_exposes_float_argument_and_restores_s0() {
    let mut firmware = vec![0; 0xd0];
    let stack = 0x2405_0000u32;
    firmware[..4].copy_from_slice(&stack.to_le_bytes());
    firmware[4..8].copy_from_slice(&(FLASH + 0xa1).to_le_bytes());
    firmware[44..48].copy_from_slice(&(FLASH + 0xc1).to_le_bytes());
    // VMOV s0,#2.5; SVC #0; VMOV r0,s0; BKPT #0.
    firmware[0xa0..0xac].copy_from_slice(&[
        0xb0, 0xee, 0x04, 0x0a, 0, 0xdf, 0x10, 0xee, 0x10, 0x0a, 0, 0xbe,
    ]);
    // Read the stacked S0 into R4; VMOV s0,#1; return from the exception.
    firmware[0xc0..0xc8].copy_from_slice(&[0x08, 0x9c, 0xb7, 0xee, 0, 0x0a, 0x70, 0x47]);
    let profile = Profile::stm32h725vet6();
    let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
    let bus = engine.bus_mut();
    bus.map_cortex_system(profile.cpu, FLASH).unwrap();
    bus.write(0xe000_ed88, Width::Word, 0x00f0_0000).unwrap();
    engine.set_speed(0);
    engine.run(Some(20)).unwrap();
    assert_eq!(engine.tick(), None);
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::Breakpoint(0))
    ));
    assert_eq!(engine.cpu().registers()[4], 2.5f32.to_bits());
    assert_eq!(engine.cpu().registers()[0], 2.5f32.to_bits());
    assert_eq!(engine.cpu().msp(), stack);
}

#[test]
fn delay_loops_fast_forward_while_running_but_single_step_exactly() {
    // movs r0,#200; subs r0,#1; bne .-2; movs r1,#1; b .
    let code = [0x20c8, 0x3801, 0xd1fd, 0x2101, 0xe7fe];
    let profile = Profile::stm32h725vet6();
    let boot = |engine: &mut Engine| {
        engine
            .bus_mut()
            .map_cortex_system(profile.cpu, FLASH)
            .unwrap();
    };
    let firmware = image(FLASH, 0x2405_0000, &code);

    let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
    boot(&mut engine);
    let clock = engine.bus().instruction_clock().unwrap();
    engine.set_speed(0);
    engine.run(None).unwrap();
    // One 256-step batch finishes all 400 loop instructions, and guest time
    // still covers every iteration.
    engine.tick().unwrap();
    assert_eq!(engine.cpu().registers()[..2], [0, 1]);
    assert!(clock.ticks() >= 400, "{}", clock.ticks());

    let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
    boot(&mut engine);
    for _ in 0..5 {
        engine.step().unwrap();
    }
    assert_eq!(engine.cpu().registers()[0], 198);
}

/// Boot an H725 whose MPU gives unprivileged code all of AXI SRAM except
/// a privileged-only page at 0x2400_1000, and read-only flash. Vectors:
/// HardFault hits `bkpt #3`, MemManage `bkpt #4`.
fn mpu_engine(code: &[u16], shcsr: u32, ram_attributes: u32) -> Engine {
    let profile = Profile::stm32h725vet6();
    let mut firmware = vec![0; 0x40];
    let handlers = FLASH + 0x40;
    firmware[..4].copy_from_slice(&0x2401_0000u32.to_le_bytes());
    firmware[4..8].copy_from_slice(&(FLASH + 0x45).to_le_bytes());
    firmware[12..16].copy_from_slice(&(handlers | 1).to_le_bytes());
    firmware[16..20].copy_from_slice(&(handlers + 3).to_le_bytes());
    for word in [0xbe03, 0xbe04].into_iter().chain(code.iter().copied()) {
        firmware.extend(u16::to_le_bytes(word));
    }
    let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
    let bus = engine.bus_mut();
    bus.map_cortex_system(profile.cpu, FLASH).unwrap();
    for (address, value) in [
        (0xe000_ed9c, 0x2400_0010), // region 0: AXI SRAM 128 KiB
        (0xe000_eda0, ram_attributes | (16 << 1) | 1),
        (0xe000_ed9c, 0x2400_1011), // region 1: 4 KiB privileged only
        (0xe000_eda0, (1 << 24) | (11 << 1) | 1),
        (0xe000_ed9c, FLASH | 0x12), // region 2: flash read-only
        (0xe000_eda0, (6 << 24) | (18 << 1) | 1),
        (0xe000_ed24, shcsr),
        (0xe000_ed94, 5), // ENABLE | PRIVDEFENA
    ] {
        bus.write(address, Width::Word, value).unwrap();
    }
    engine.set_speed(0);
    engine.run(Some(100)).unwrap();
    while engine.tick().is_some() {}
    engine
}

const DROP_PRIVILEGE: [u16; 3] = [0x2001, 0xf380, 0x8814]; // movs r0, #1; msr control, r0
const R1_PROTECTED: [u16; 4] = [0xf241, 0x0100, 0xf2c2, 0x4100]; // r1 = 0x2400_1000

#[test]
fn mpu_violation_takes_a_precise_mem_manage_fault() {
    let mut code = DROP_PRIVILEGE.to_vec();
    code.extend(R1_PROTECTED);
    code.extend([0x680a, 0xbe01]); // ldr r2, [r1]; bkpt #1
    let load = FLASH + 0x44 + 2 * (code.len() as u32 - 2);
    let engine = mpu_engine(&code, 1 << 16, 3 << 24);
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::Breakpoint(4))
    ));
    let bus = engine.bus();
    let read = |address| bus.read(address, Width::Word).unwrap();
    assert_eq!(read(0xe000_ed28), 0x82); // MMARVALID | DACCVIOL
    assert_eq!(read(0xe000_ed34), 0x2400_1000);
    assert_eq!(read(0xe000_ed2c), 0);
    // The frame returns to the load, which did not run.
    assert_eq!(read(engine.cpu().msp() + 24), load);
    assert_eq!(read(engine.cpu().msp() + 8), 0);
}

#[test]
fn disabled_mem_manage_escalates_and_privileged_code_uses_the_default_map() {
    let mut code = DROP_PRIVILEGE.to_vec();
    code.extend(R1_PROTECTED);
    code.extend([0x600a, 0xbe01]); // str r2, [r1]; bkpt #1
    let engine = mpu_engine(&code, 0, 3 << 24);
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::Breakpoint(3))
    ));
    assert_eq!(
        engine.bus().read(0xe000_ed2c, Width::Word).unwrap(),
        1 << 30
    );

    // Privileged: the protected page is allowed, and so is unmapped-by-MPU
    // SRAM4 through PRIVDEFENA.
    let mut code = R1_PROTECTED.to_vec();
    code.extend([0x600a, 0xf241, 0x0100, 0xf6c3, 0x0100, 0x600a, 0xbe01]);
    let engine = mpu_engine(&code, 1 << 16, 3 << 24);
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::Breakpoint(1))
    ));
}

#[test]
fn fetching_from_execute_never_memory_is_an_instruction_access_violation() {
    // AXI SRAM is XN; branch to 0x2400_0000 in thread mode.
    let mut code = vec![0xf240, 0x0101, 0xf2c2, 0x4100]; // r1 = 0x2400_0001
    code.extend([0x4708, 0xbe01]); // bx r1
    let engine = mpu_engine(&code, 1 << 16, (1 << 28) | (3 << 24));
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::Breakpoint(4))
    ));
    let read = |address| engine.bus().read(address, Width::Word).unwrap();
    assert_eq!(read(0xe000_ed28), 1); // IACCVIOL, no fault address
    assert_eq!(read(engine.cpu().msp() + 24), 0x2400_0000);
}

const AXI_SRAM: u32 = 0x2400_0000;

#[test]
fn exclusive_store_succeeds_only_after_a_matching_exclusive_load() {
    let firmware = image(
        FLASH,
        0x2405_0000,
        &[
            0xe851, 0x2f00, // LDREX r2, [r1]
            0xe841, 0x4300, // STREX r3, r4, [r1]: succeeds
            0xe841, 0x5300, // STREX r3, r5, [r1]: monitor open, fails
            0xe8d1, 0x2f4f, // LDREXB r2, [r1]
            0xe8c1, 0x4f53, // STREXH r3, r4, [r1]: size differs, fails
            0xe8d1, 0x2f5f, // LDREXH r2, [r1]
            0xf3bf, 0x8f2f, // CLREX
            0xe8c1, 0x5f53, // STREXH r3, r5, [r1]: cleared, fails
            0xe851, 0x2f00, // LDREX r2, [r1]
            0xe841, 0x5301, // STREX r3, r5, [r1, #4]: address differs, fails
            0xe851, 0x2f01, // LDREX r2, [r1, #4]
            0xe841, 0x5301, // STREX r3, r5, [r1, #4]: succeeds
        ],
    );
    let mut engine = Engine::boot(&Profile::stm32h725vet6(), &firmware, None, None).unwrap();
    engine
        .bus_mut()
        .write(AXI_SRAM, Width::Word, 0x1234_5678)
        .unwrap();
    for (register, value) in [(1, AXI_SRAM), (3, 7), (4, 0xcafe_f00d), (5, 0xdead_beef)] {
        engine.set_debug_register(register, value).unwrap();
    }
    let word = |engine: &Engine, address| engine.bus().read(address, Width::Word).unwrap();
    for (r2, r3, memory) in [
        (0x1234_5678, 7, 0x1234_5678),
        (0x1234_5678, 0, 0xcafe_f00d),
        (0x1234_5678, 1, 0xcafe_f00d),
        (0x0d, 1, 0xcafe_f00d),
        (0x0d, 1, 0xcafe_f00d),
        (0xf00d, 1, 0xcafe_f00d),
        (0xf00d, 1, 0xcafe_f00d),
        (0xf00d, 1, 0xcafe_f00d),
        (0xcafe_f00d, 1, 0xcafe_f00d),
        (0xcafe_f00d, 1, 0xcafe_f00d),
        (0, 1, 0xcafe_f00d),
    ] {
        engine.step().unwrap();
        let registers = engine.cpu().registers();
        assert_eq!((registers[2], registers[3]), (r2, r3));
        assert_eq!(word(&engine, AXI_SRAM), memory);
    }
    engine.step().unwrap();
    assert_eq!(engine.cpu().registers()[3], 0);
    assert_eq!(word(&engine, AXI_SRAM + 4), 0xdead_beef);
}

#[test]
fn exception_entry_clears_the_exclusive_monitor() {
    let mut firmware = vec![0; 0xa0];
    for (offset, word) in [(0, 0x2405_0000u32), (4, FLASH + 0x81), (44, FLASH + 0x91)] {
        firmware[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
    }
    // LDREX r2, [r1]; SVC; STREX r3, r4, [r1]
    for (index, half) in [0xe851u16, 0x2f00, 0xdf00, 0xe841, 0x4300]
        .into_iter()
        .enumerate()
    {
        firmware[0x80 + index * 2..0x82 + index * 2].copy_from_slice(&half.to_le_bytes());
    }
    firmware[0x90..0x92].copy_from_slice(&0x4770u16.to_le_bytes()); // BX LR
    let profile = Profile::stm32h725vet6();
    let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
    engine
        .bus_mut()
        .map_cortex_system(profile.cpu, FLASH)
        .unwrap();
    engine.set_debug_register(1, AXI_SRAM).unwrap();
    engine.set_debug_register(4, 5).unwrap();
    for _ in 0..4 {
        engine.step().unwrap(); // LDREX, SVC, BX LR, STREX
    }
    assert_eq!(engine.cpu().pc(), FLASH + 0x8a);
    assert_eq!(engine.cpu().registers()[3], 1);
    assert_eq!(engine.bus().read(AXI_SRAM, Width::Word).unwrap(), 0);
}

#[test]
fn exclusive_accesses_require_natural_alignment() {
    let firmware = image(FLASH, 0x2405_0000, &[0xe8d1, 0x2f5f]); // LDREXH r2, [r1]
    let mut engine = Engine::boot(&Profile::stm32h725vet6(), &firmware, None, None).unwrap();
    engine.set_debug_register(1, AXI_SRAM + 1).unwrap();
    engine.step().unwrap();
    assert!(matches!(engine.state(), State::Faulted(_)));
    assert_eq!(engine.cpu().pc(), FLASH + 8);
}

#[test]
fn preload_and_hint_instructions_execute_as_nops() {
    let code = [
        0xf891, 0xf000, // PLD [r1]
        0xf911, 0xfc04, // PLI [r1, #-4]
        0xf811, 0xf012, // PLD [r1, r2, LSL #1]
        0xf89f, 0xf010, // PLD [pc, #16]
        0xf8b1, 0xf000, // LDRH pc, [r1]: unallocated memory hint
        0xf3af, 0x8000, // NOP.W
        0xf3af, 0x8001, // YIELD.W
        0xf3af, 0x80f5, // DBG #5
        0xf3af, 0x8004, // SEV.W
        0xbf10, // YIELD
        0xbf50, // unallocated hint
    ];
    let firmware = image(FLASH, 0x2405_0000, &code);
    let mut engine = Engine::boot(&Profile::stm32h725vet6(), &firmware, None, None).unwrap();
    // Unmapped: a preload never faults.
    engine.set_debug_register(1, 0xdead_0000).unwrap();
    engine.set_debug_register(2, 0x40).unwrap();
    let before = engine.cpu().registers();
    for _ in 0..11 {
        engine.step().unwrap();
        assert!(!matches!(engine.state(), State::Faulted(_)));
    }
    let after = engine.cpu().registers();
    assert_eq!(after[..15], before[..15]);
    assert_eq!(engine.cpu().pc(), FLASH + 8 + 2 * code.len() as u32);
}

#[test]
fn unprivileged_loads_and_stores_are_checked_as_unprivileged_from_privileged_code() {
    // Privileged: LDR of the protected page succeeds, LDRT of it faults.
    let mut code = R1_PROTECTED.to_vec();
    code.extend([0x680a, 0xf851, 0x3e00, 0xbe01]); // ldr r2, [r1]; ldrt r3, [r1]; bkpt #1
    let ldrt = FLASH + 0x44 + 2 * (code.len() as u32 - 3);
    let engine = mpu_engine(&code, 1 << 16, 3 << 24);
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::Breakpoint(4))
    ));
    let read = |address| engine.bus().read(address, Width::Word).unwrap();
    assert_eq!(read(0xe000_ed28), 0x82); // MMARVALID | DACCVIOL
    assert_eq!(read(0xe000_ed34), 0x2400_1000);
    assert_eq!(read(engine.cpu().msp() + 24), ldrt);
    // The core is privileged again afterwards.
    assert_eq!(engine.cpu().control() & 1, 0);

    // STRT likewise.
    let mut code = R1_PROTECTED.to_vec();
    code.extend([0xf841, 0x2e04, 0xbe01]); // strt r2, [r1, #4]; bkpt #1
    let engine = mpu_engine(&code, 1 << 16, 3 << 24);
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::Breakpoint(4))
    ));
    assert_eq!(
        engine.bus().read(0xe000_ed34, Width::Word).unwrap(),
        0x2400_1004
    );

    // Permitted pages work, with sign extension and the immediate offset.
    let code = [
        0xf240, 0x0100, 0xf2c2, 0x4100, // r1 = 0x2400_0000
        0x2280, 0x704a, // movs r2, #0x80; strb r2, [r1, #1]
        0xf911, 0x3e01, // ldrsbt r3, [r1, #1]
        0xf841, 0x2e08, // strt r2, [r1, #8]
        0xf851, 0x4e08, // ldrt r4, [r1, #8]
        0xbe01,
    ];
    let engine = mpu_engine(&code, 1 << 16, 3 << 24);
    assert!(matches!(
        engine.state(),
        State::Paused(StopReason::Breakpoint(1))
    ));
    assert_eq!(engine.cpu().registers()[3], 0xffff_ff80);
    assert_eq!(engine.cpu().registers()[4], 0x80);
}

/// An H725 with HardFault at `bkpt #3`, SVCall at `svc_handler` and PendSV at
/// `svc` so a PendSV handler can make a supervisor call.
fn svc_engine(code: &[u16], svc_handler: &[u16]) -> Engine {
    let mut firmware = vec![0; 0xc0];
    for (offset, word) in [
        (0, 0x2405_0000u32),
        (4, FLASH + 0x81),
        (12, FLASH + 0xa1),
        (44, FLASH + 0x91),
        (56, FLASH + 0xb1),
    ] {
        firmware[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
    }
    let mut place = |at: usize, halves: &[u16]| {
        for (index, half) in halves.iter().enumerate() {
            firmware[at + index * 2..at + index * 2 + 2].copy_from_slice(&half.to_le_bytes());
        }
    };
    place(0x80, code);
    place(0x90, svc_handler);
    place(0xa0, &[0xbe03]);
    place(0xb0, &[0xdf00]);
    let profile = Profile::stm32h725vet6();
    let mut engine = Engine::boot(&profile, &firmware, None, None).unwrap();
    engine
        .bus_mut()
        .map_cortex_system(profile.cpu, FLASH)
        .unwrap();
    engine
}

#[test]
fn svc_that_cannot_preempt_escalates_to_hardfault() {
    const HFSR: u32 = 0xe000_ed2c;
    // With PRIMASK set.
    let mut engine = svc_engine(&[0xb672, 0xdf00], &[0x4770]);
    engine.step().unwrap();
    engine.step().unwrap();
    assert_eq!(engine.cpu().xpsr() & 0x1ff, 3);
    assert_eq!(engine.cpu().pc(), FLASH + 0xa0);
    assert_eq!(engine.bus().read(HFSR, Width::Word).unwrap(), 1 << 30);
    // The stacked return address follows the SVC.
    let stacked = engine.bus().read(engine.cpu().msp() + 24, Width::Word);
    assert_eq!(stacked.unwrap(), FLASH + 0x84);

    // From its own handler: equal priority cannot preempt.
    let mut engine = svc_engine(&[0xdf00], &[0xdf00]);
    engine.step().unwrap();
    assert_eq!(engine.cpu().xpsr() & 0x1ff, 11);
    engine.step().unwrap();
    assert_eq!(engine.cpu().xpsr() & 0x1ff, 3);
    assert_eq!(engine.bus().read(HFSR, Width::Word).unwrap(), 1 << 30);
}

#[test]
fn svc_from_a_lower_priority_handler_preempts_it() {
    let mut engine = svc_engine(&[0xbf00, 0xbf00, 0xbf00], &[0xbf00]);
    let bus = engine.bus_mut();
    bus.write(0xe000_ed20, Width::Word, 0x00f0_0000).unwrap(); // PendSV priority 0xf0
    bus.write(0xe000_ed04, Width::Word, 1 << 28).unwrap(); // PENDSVSET
    // PendSV is taken and its SVC preempts it.
    for _ in 0..4 {
        if engine.cpu().xpsr() & 0x1ff == 11 {
            break;
        }
        engine.step().unwrap();
    }
    assert_eq!(engine.cpu().xpsr() & 0x1ff, 11);
    assert_eq!(engine.cpu().pc(), FLASH + 0x90);
    assert_eq!(engine.cpu().registers()[14], 0xffff_fff1); // returns to a handler
    let frame = engine.cpu().msp();
    let read = |address| engine.bus().read(address, Width::Word).unwrap();
    assert_eq!(read(frame + 28) & 0x1ff, 14); // preempted PendSV
    assert_eq!(read(frame + 24), FLASH + 0xb2);
    assert_eq!(engine.bus().read(0xe000_ed2c, Width::Word).unwrap(), 0);
}
