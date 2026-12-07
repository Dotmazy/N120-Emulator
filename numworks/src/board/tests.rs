use super::*;

#[test]
fn timer_compare_wakes_wfi_at_the_deadline_and_rearms_after_session_restore() {
    for (timer, irq, control) in [
        (0x4000_0000, 28u32, 1), // TIM2 shares its update and compare IRQ.
        (0x4000_0000, 28, 3),    // UDIS suppresses updates, not compare interrupts.
        (0x4001_0000, 27, 1),    // TIM1 has a separate compare IRQ.
        (0x4001_0400, 46, 1),    // TIM8 also has a separate compare IRQ.
    ] {
        let mut image = firmware(&[0xbf30, 0xbf30, 0xbe07], &[]);
        let vector = ((16 + irq) * 4) as usize;
        image.internal.resize(0x104, 0);
        image.internal[vector..vector + 4].copy_from_slice(&(FLASH_BASE + 0x101).to_le_bytes());
        image.internal[0x100..0x104].copy_from_slice(&[5, 0xbe, 0x70, 0x47]); // BKPT #5; BX LR.
        let mut calc = Calculator::boot(&image).unwrap();
        for (address, value) in [
            (0x5802_4418, 8), // 32 MHz timer input, 64 MHz board time.
            (0xe000_e100 + (irq / 32) * 4, 1 << (irq % 32)),
            (timer + 0x28, 31), // 1 MHz counter.
            (timer + 0x14, 1),
            (timer + 0x10, 0),
            (timer + 0x34, 1000),
            (timer + 0x0c, 2), // CC1IE; no update interrupt.
            (timer, control),
        ] {
            calc.engine
                .bus_mut()
                .write(address, Width::Word, value)
                .unwrap();
        }
        calc.step().unwrap(); // WFI
        let mut calc = Calculator::load_session(&calc.save_session().unwrap()).unwrap();
        calc.set_speed(0);
        for (compare, expected_cycle) in [(1000, 64_001), (1020, 65_281)] {
            calc.run(None).unwrap();
            for _ in 0..16 {
                if calc.tick().is_none() {
                    break;
                }
            }
            assert!(matches!(
                calc.status(),
                State::Paused(StopReason::Breakpoint(5))
            ));
            assert_eq!(calc.cycles(), expected_cycle);
            assert_eq!(calc.engine.cpu().xpsr() & 0x1ff, 16 + irq);
            assert_eq!(calc.read_memory(timer + 0x10, Width::Word).unwrap() & 2, 2);
            calc.engine
                .bus_mut()
                .write(timer + 0x10, Width::Word, !2)
                .unwrap();
            calc.engine
                .bus_mut()
                .write(timer + 0x34, Width::Word, compare + 20)
                .unwrap();
            calc.step().unwrap(); // Exception return.
            calc.step().unwrap(); // WFI again, or the final BKPT #7.
        }
        assert!(matches!(
            calc.status(),
            State::Paused(StopReason::Breakpoint(7))
        ));
    }
}

#[test]
fn timer_update_wakes_wfi_at_the_clock_deadline_and_reasserts_until_acknowledged() {
    let mut image = firmware(&[0xbf30, 0xbe07], &[]); // WFI; BKPT #7.
    let irq = 28;
    let vector = (16 + irq) * 4;
    let handler = 0x100;
    image.internal.resize(handler + 4, 0);
    image.internal[vector..vector + 4]
        .copy_from_slice(&(FLASH_BASE + handler as u32 + 1).to_le_bytes());
    // BKPT #5; BX LR.
    image.internal[handler..handler + 4].copy_from_slice(&[5, 0xbe, 0x70, 0x47]);
    let mut calc = Calculator::boot(&image).unwrap();
    let tim2 = 0x4000_0000;
    for (address, val) in [
        (0x5802_4418, 8), // HCLK and the APB1 timer clock run at 32 MHz.
        (0xe000_e100, 1 << irq),
        (tim2 + 0x2c, 999),
        (tim2 + 0x0c, 1), // Update interrupt enable.
        (tim2, 1),
    ] {
        calc.engine
            .bus_mut()
            .write(address, Width::Word, val)
            .unwrap();
    }
    calc.set_speed(0);
    calc.run(None).unwrap();
    for _ in 0..16 {
        if calc.tick().is_none() {
            break;
        }
    }
    assert!(matches!(
        calc.status(),
        State::Paused(StopReason::Breakpoint(5))
    ));
    assert_eq!(calc.cycles(), 2001);
    assert_eq!(calc.engine.cpu().xpsr() & 0x1ff, (16 + irq) as u32);
    let mut calc = Calculator::load_session(&calc.save_session().unwrap()).unwrap();

    // The asserted line remains pending after exception return.
    calc.step().unwrap();
    calc.step().unwrap();
    assert!(matches!(
        calc.status(),
        State::Paused(StopReason::Breakpoint(5))
    ));
    calc.engine
        .bus_mut()
        .write(tim2 + 0x10, Width::Word, 0)
        .unwrap();
    calc.step().unwrap();
    calc.step().unwrap();
    assert!(matches!(
        calc.status(),
        State::Paused(StopReason::Breakpoint(7))
    ));
}

#[test]
fn gated_timer_update_wakes_a_restored_cpu_after_qualified_ticks() {
    let mut image = firmware(&[0xbf30, 0xbe07], &[]);
    let irq = 29;
    let vector = (16 + irq) * 4;
    let handler = 0x100;
    image.internal.resize(handler + 2, 0);
    image.internal[vector..vector + 4]
        .copy_from_slice(&(FLASH_BASE + handler as u32 + 1).to_le_bytes());
    image.internal[handler..handler + 2].copy_from_slice(&[5, 0xbe]);
    let mut calc = Calculator::boot(&image).unwrap();
    let tim1 = 0x4001_0000;
    let tim3 = 0x4000_0400;
    for (address, val) in [
        (0x5802_4418, 8),
        (0x5802_441c, 5 << 4),
        (0xe000_e100, 1 << irq),
        (tim1 + 0x2c, 7),
        (tim1 + 0x34, 4),
        (tim1 + 0x18, 6 << 4),
        (tim1 + 4, 4 << 4),
        (tim1, 1), // TIM1 runs at 32 MHz and gates TIM3 for 4 of every 8 ticks.
        (tim3 + 8, 5),
        (tim3 + 0x2c, 3), // TIM3 needs 4 ticks at 16 MHz to raise the update IRQ.
        (tim3 + 0x0c, 1),
        (tim3, 1),
    ] {
        calc.engine
            .bus_mut()
            .write(address, Width::Word, val)
            .unwrap();
    }
    calc.step().unwrap();
    let mut calc = Calculator::load_session(&calc.save_session().unwrap()).unwrap();
    calc.set_speed(0);
    calc.run(None).unwrap();
    assert!(calc.tick().is_none());
    assert!(matches!(
        calc.status(),
        State::Paused(StopReason::Breakpoint(5))
    ));
    assert_eq!(calc.cycles(), 25);
}

#[test]
fn systick_follows_the_stm32h7_clock_during_firmware_clock_switches() {
    let mut calc = Calculator::boot(&firmware(&[0xe7fe], &[])).unwrap();
    let rcc = 0x5802_4400;
    let systick = 0xe000_e010;
    assert_eq!(calc.core_clock_hz(), Some(64_000_000));
    let write = |calc: &mut Calculator, addr, value| {
        calc.engine
            .bus_mut()
            .write(addr, Width::Word, value)
            .unwrap();
    };
    let count = |calc: &Calculator| calc.read_memory(systick + 8, Width::Word).unwrap();
    let run = |calc: &mut Calculator, ticks| {
        let end = calc.cycles() + ticks;
        while calc.cycles() < end {
            calc.step().unwrap();
        }
        assert_eq!(calc.cycles(), end);
    };

    // PLL1P = 8 MHz / 4 * 270 / 1 = 540 MHz. Clock source is core / 8.
    write(&mut calc, rcc + 0x28, (4 << 4) | 2);
    write(&mut calc, rcc + 0x30, 269);
    write(&mut calc, rcc + 0x10, 3);
    assert_eq!(calc.core_clock_hz(), Some(540_000_000));
    write(&mut calc, systick + 4, 67_499);
    write(&mut calc, systick, 1);
    run(&mut calc, 32_000);
    assert_eq!(count(&calc), 33_750);

    // CSI / 4 = 1 MHz, so the remaining 33,750 counts take 270 ms.
    write(&mut calc, rcc + 0x18, 9 << 8);
    write(&mut calc, rcc + 0x10, 1);
    let saved = calc.save_session().unwrap();
    let mut calc = Calculator::load_session(&saved).unwrap();
    assert_eq!(calc.core_clock_hz(), Some(1_000_000));
    run(&mut calc, 64_000);
    assert_eq!(count(&calc), 33_625);

    // Instructions take one 1 MHz core cycle, 64 board ticks: the flag sets
    // with the 1000th, not the 999th.
    write(&mut calc, systick + 4, 124);
    write(&mut calc, systick + 8, 0);
    run(&mut calc, 63_936);
    let flag = |calc: &Calculator| calc.read_memory(systick, Width::Word).unwrap() & (1 << 16);
    assert_eq!(flag(&calc), 0);
    run(&mut calc, 64);
    assert_eq!(flag(&calc), 1 << 16);
}

#[test]
fn dwt_cycle_counter_follows_rcc_and_preserves_its_value_across_trace_gates() {
    let mut calc = Calculator::boot(&firmware(&[0xe7fe], &[])).unwrap();
    let rcc = 0x5802_4400;
    let demcr = 0xe000_edfc;
    let dwt_ctrl = 0xe000_1000;
    let cyccnt = dwt_ctrl + 4;
    let write = |calc: &mut Calculator, address, value| {
        calc.engine
            .bus_mut()
            .write(address, Width::Word, value)
            .unwrap();
    };
    let count = |calc: &Calculator| calc.read_memory(cyccnt, Width::Word).unwrap();
    let step = |calc: &mut Calculator, ticks| {
        for _ in 0..ticks {
            calc.step().unwrap();
        }
    };

    write(&mut calc, rcc + 0x28, (4 << 4) | 2);
    write(&mut calc, rcc + 0x30, 269);
    write(&mut calc, rcc + 0x10, 3); // 540 MHz core
    write(&mut calc, demcr, 1 << 24);
    write(&mut calc, cyccnt, u32::MAX - 10);
    write(&mut calc, dwt_ctrl, 1);
    // One core cycle per instruction, across the 32-bit wrap.
    step(&mut calc, 540);
    assert_eq!(count(&calc), 529);

    write(&mut calc, demcr, 0);
    step(&mut calc, 8);
    assert_eq!(count(&calc), 529);
    write(&mut calc, rcc + 0x10, 1); // 4 MHz core
    write(&mut calc, demcr, 1 << 24);
    let snapshot = calc.save_session().unwrap();
    for calc in [&mut calc, &mut Calculator::load_session(&snapshot).unwrap()] {
        step(calc, 16);
        assert_eq!(count(calc), 545);
        write(calc, dwt_ctrl, 0);
        step(calc, 16);
        assert_eq!(count(calc), 545);
    }
}

#[test]
fn apb_timers_and_the_gated_pwm_follow_rcc_prescalers() {
    let mut calc = Calculator::boot(&firmware(&[0xe7fe], &[])).unwrap();
    let rcc = 0x5802_4400;
    let tim1 = 0x4001_0000;
    let tim2 = 0x4000_0000;
    let tim3 = 0x4000_0400;
    let tim8 = 0x4001_0400;
    let write = |calc: &mut Calculator, address, value| {
        calc.engine
            .bus_mut()
            .write(address, Width::Word, value)
            .unwrap();
    };
    let counts = |calc: &Calculator| {
        [tim2, tim8, tim3].map(|base| calc.read_memory(base + 0x24, Width::Word).unwrap())
    };
    let run = |calc: &mut Calculator| {
        for _ in 0..256 {
            calc.step().unwrap();
        }
    };

    // HCLK = HSI / 2. With TIMPRE=0, APB1 timers run at HCLK / 2 and APB2 at HCLK.
    write(&mut calc, rcc + 0x18, 8);
    write(&mut calc, rcc + 0x1c, (5 << 4) | (4 << 8));
    write(&mut calc, tim1 + 0x2c, 7);
    write(&mut calc, tim1 + 0x34, 4);
    write(&mut calc, tim1 + 0x18, 6 << 4); // PWM mode 1.
    write(&mut calc, tim1 + 4, 4 << 4); // OC1REF as the internal trigger.
    write(&mut calc, tim1, 1);
    write(&mut calc, tim3 + 8, 5); // Gate TIM3 with TIM1's output.
    for timer in [tim2, tim3, tim8] {
        write(&mut calc, timer, 1);
    }
    run(&mut calc);
    assert_eq!(counts(&calc), [64, 128, 32]);
    for _ in 0..3 {
        calc.step().unwrap();
    }

    let mut calc = Calculator::load_session(&calc.save_session().unwrap()).unwrap();
    write(&mut calc, rcc + 0x10, 1 << 15); // TIMPRE=1 raises APB1 timer input to HCLK.
    calc.step().unwrap();
    assert_eq!(counts(&calc), [65, 130, 33]); // Each timer retains its fractional tick.
    run(&mut calc);
    assert_eq!(counts(&calc), [193, 258, 97]);
}

#[test]
fn power_switch_wakes_wfe_and_latches_the_dedicated_wakeup_flag() {
    let mut calc = Calculator::boot(&firmware(&[0xbf20, 0x2007, 0xbe00], &[])).unwrap();
    let pwr = 0x5802_4800;
    let switch = Key::new(8).unwrap();
    calc.step().unwrap();
    let waiting_pc = calc.engine().cpu().pc();
    calc.key(switch, true);
    calc.step().unwrap();
    assert_eq!(calc.engine().cpu().pc(), waiting_pc);
    calc.key(switch, false);

    calc.engine
        .bus_mut()
        .write(pwr + 0x28, Width::Word, 0x0002_0001)
        .unwrap();
    calc.key(switch, true);
    assert_eq!(calc.read_memory(pwr + 0x24, Width::Word).unwrap(), 1);
    calc.step().unwrap();
    assert_eq!(calc.engine().cpu().registers()[0], 7);
    calc.engine
        .bus_mut()
        .write(pwr + 0x20, Width::Word, 1)
        .unwrap();
    assert_eq!(calc.read_memory(pwr + 0x24, Width::Word).unwrap(), 0);
}

#[test]
fn standby_pin_wake_restarts_at_boot_vectors_and_retains_backup_state() {
    let mut calc = Calculator::boot(&firmware(&[0xbf20, 0x2007, 0xbe00], &[])).unwrap();
    let pwr = 0x5802_4800;
    let write = |calc: &mut Calculator, addr, value| {
        calc.engine
            .bus_mut()
            .write(addr, Width::Word, value)
            .unwrap();
    };
    write(&mut calc, 0xe000_ed10, 4); // SLEEPDEEP
    write(&mut calc, pwr + 0x08, 1); // Backup regulator
    write(&mut calc, pwr + 0x10, 7); // Standby in all domains
    write(&mut calc, pwr + 0x28, 0x0002_0001);
    write(&mut calc, 0x2400_0000, 0xdead_beef);
    write(&mut calc, 0x3880_0000, 0x1234_5678);

    let boot_pc = calc.engine().cpu().pc();
    calc.step().unwrap();
    assert_ne!(calc.engine().cpu().pc(), boot_pc);
    calc.key(Key::new(8).unwrap(), true);
    assert_eq!(calc.engine().cpu().pc(), boot_pc);
    let read = |calc: &Calculator, addr| calc.read_memory(addr, Width::Word).unwrap();
    assert_eq!(read(&calc, 0x2400_0000), 0);
    assert_eq!(read(&calc, 0x3880_0000), 0x1234_5678);
    assert_eq!(read(&calc, pwr + 0x10), 1 << 6);
    assert_eq!(read(&calc, pwr + 0x24), 1);
    assert_eq!(read(&calc, pwr + 0x28), 0x0002_0001);
    write(&mut calc, pwr + 0x10, 1 << 9);
    assert_eq!(read(&calc, pwr + 0x10), 0);
}

#[test]
fn usb_endpoint_nak_is_acknowledged_before_fifo_flush() {
    let mut calc = Calculator::boot(&firmware(&[0xbe00], &[])).unwrap();
    let base = 0x4004_0000u32;
    let write = |calc: &mut Calculator, offset, value| {
        calc.engine
            .bus_mut()
            .write(base + offset, Width::Word, value)
            .unwrap();
    };
    let read = |calc: &Calculator, offset| calc.read_memory(base + offset, Width::Word).unwrap();
    write(&mut calc, 0x900, 1 << 27);
    assert_eq!(read(&calc, 0x900), 1 << 17);
    assert_ne!(read(&calc, 0x908) & (1 << 6), 0);
    calc.usb_host_attach();
    // SNAK must take effect even with a packet ready to transmit.
    write(&mut calc, 0x900, (1 << 31) | (1 << 27));
    write(&mut calc, 0x910, (1 << 19) | 4);
    write(&mut calc, 0x1000, 0x0403_0201);
    assert_eq!(calc.usb_read_in(), UsbPacket::Nak);
    write(&mut calc, 0x900, (1 << 31) | (1 << 26));
    assert_eq!(read(&calc, 0x908) & (1 << 6), 0);
    assert_eq!(calc.usb_read_in(), UsbPacket::Ack(vec![1, 2, 3, 4]));

    // A guest can arm the next packet before clearing the previous XFRC.
    write(&mut calc, 0x910, (1 << 19) | 4);
    write(&mut calc, 0x900, (1 << 31) | (1 << 26));
    write(&mut calc, 0x1000, 0x0807_0605);
    assert_eq!(calc.usb_read_in(), UsbPacket::Nak);
    write(&mut calc, 0x908, 1);
    assert_eq!(calc.usb_read_in(), UsbPacket::Ack(vec![5, 6, 7, 8]));
    assert_eq!(read(&calc, 0x908) & 1, 1);

    let bulk = (1 << 31) | (2 << 18) | (1 << 15) | 8;
    write(&mut calc, 0xb20, bulk);
    write(&mut calc, 0xb20, bulk | (1 << 30));
    assert_eq!(read(&calc, 0xb20) & (3 << 30), 0);
    assert_ne!(read(&calc, 0xb28) & 2, 0);

    write(&mut calc, 0x10, 2 << 6);
    assert_eq!(read(&calc, 0x10), (1 << 31) | (2 << 6));
    let reset_control = read(&calc, 0x10);
    write(&mut calc, 0x10, reset_control | (1 << 5));
    assert_eq!(read(&calc, 0x10), (1 << 31) | (2 << 6));
}

#[test]
fn usb_data_endpoints_route_packets_and_completion_independently() {
    let mut calc = Calculator::boot(&firmware(&[0xbe00], &[])).unwrap();
    let base = 0x4004_0000u32;
    calc.usb_host_attach();
    let write = |calc: &mut Calculator, offset, value| {
        calc.engine
            .bus_mut()
            .write(base + offset, Width::Word, value)
            .unwrap();
    };
    let read = |calc: &Calculator, offset| calc.read_memory(base + offset, Width::Word).unwrap();
    let enabled_bulk = (1 << 31) | (2 << 18) | (1 << 15) | 8;
    write(&mut calc, 0x810, 1);
    write(&mut calc, 0x814, 1);
    write(&mut calc, 0x81c, (1 << 2) | (1 << 17));
    write(&mut calc, 0x950, (2 << 19) | 11);
    write(&mut calc, 0x940, enabled_bulk | (2 << 22));
    write(&mut calc, 0xb30, (2 << 19) | 16);
    write(&mut calc, 0xb20, enabled_bulk);
    assert_eq!(calc.usb_endpoint_read(2), UsbPacket::Nak);
    for word in [*b"abcd", *b"efgh", *b"ijk!"] {
        write(&mut calc, 0x3000, u32::from_le_bytes(word));
    }
    assert_eq!(
        calc.usb_endpoint_read(2),
        UsbPacket::Ack(b"abcdefgh".to_vec())
    );
    assert_eq!(read(&calc, 0x948) & 1, 0);
    assert_eq!(calc.usb_endpoint_read(2), UsbPacket::Ack(b"ijk".to_vec()));
    assert_eq!(read(&calc, 0x948) & 1, 1);

    assert_eq!(calc.usb_endpoint_write(1, b"12345678"), UsbPacket::Ack(()));
    assert_eq!(calc.usb_endpoint_write(1, b"9"), UsbPacket::Nak);
    assert_eq!(read(&calc, 0x20), (2 << 17) | (8 << 4) | 1);
    assert_eq!(read(&calc, 0x1000), u32::from_le_bytes(*b"1234"));
    assert_eq!(read(&calc, 0x1000), u32::from_le_bytes(*b"5678"));
    assert_eq!(read(&calc, 0xb28) & 1, 0);
    assert_eq!(calc.usb_endpoint_write(1, b"9"), UsbPacket::Ack(()));
    assert_eq!(read(&calc, 0x20), (2 << 17) | (1 << 4) | 1);
    assert_eq!(read(&calc, 0x1000), u32::from(b'9'));
    assert_eq!(read(&calc, 0x20), (3 << 17) | 1);
    assert_eq!(read(&calc, 0x818), (1 << 2) | (1 << 17));
    write(&mut calc, 0x948, 1);
    assert_eq!(read(&calc, 0x818), 1 << 17);
}

#[test]
fn usb_control_packets_pass_through_the_guest_fifo_and_restore_manual_power() {
    let fifo = 0x4004_1000;
    // A guest program writes a four-byte response, then stops.
    let program = firmware(
        &[0xe7fe, 0xbf00, 0x4800, 0x4900, 0x6001, 0xbe00],
        &[(2, fifo), (3, 0x0200_0104)],
    );
    let mut calc = Calculator::boot(&program).unwrap();
    let base = 0x4004_0000u32;
    let write = |calc: &mut Calculator, offset, value| {
        calc.engine
            .bus_mut()
            .write(base + offset, Width::Word, value)
            .unwrap();
    };
    let read = |calc: &Calculator, offset| calc.read_memory(base + offset, Width::Word).unwrap();
    let setup = [0x80, 0x06, 0x00, 0x01, 0, 0, 4, 0];
    assert_eq!(calc.usb_setup(setup), UsbPacket::Disconnected);
    calc.engine
        .bus_mut()
        .write(0x5802_44e0, Width::Word, 1)
        .unwrap();
    write(&mut calc, 0x08, 1);
    write(&mut calc, 0x18, (1 << 12) | (1 << 13));
    calc.usb_host_attach();
    assert!(calc.usb_host_attached());
    assert_ne!(
        calc.read_memory(0x5802_0010, Width::Word).unwrap() & (1 << 9),
        0
    );
    assert_ne!(
        calc.read_memory(0xe000_e208, Width::Word).unwrap() & (1 << 13),
        0
    );
    assert_eq!(calc.usb_setup(setup), UsbPacket::Nak);
    assert_ne!(read(&calc, 0x14) & (1 << 12), 0);
    assert_eq!(read(&calc, 0x14) & (1 << 13), 0);
    calc.set_speed(0);
    calc.run(Some(640_000)).unwrap();
    while calc.tick().is_some() {}
    assert_ne!(read(&calc, 0x14) & (1 << 13), 0);
    // ENUMDNE arrives even if firmware has not acknowledged USBRST.
    write(&mut calc, 0x14, 1 << 13);
    calc.debug_engine_mut()
        .set_debug_register(15, 0x0800_000c)
        .unwrap();
    write(&mut calc, 0xb10, (3 << 29) | (1 << 19) | 24);
    let mut transfer = crate::UsbControl::new(setup, Vec::new()).unwrap();
    assert_eq!(transfer.poll(&mut calc), std::task::Poll::Pending);
    assert_eq!(read(&calc, 0xb08) & (1 << 3), 0);
    assert_eq!(read(&calc, 0x20), (6 << 17) | (8 << 4));
    assert_eq!(
        read(&calc, 0x1000),
        u32::from_le_bytes(setup[..4].try_into().unwrap())
    );
    assert_eq!(
        read(&calc, 0x1000),
        u32::from_le_bytes(setup[4..].try_into().unwrap())
    );
    assert_eq!(read(&calc, 0xb08) & (1 << 3), 0);
    assert_eq!(read(&calc, 0x20), 4 << 17);
    assert_ne!(read(&calc, 0xb08) & (1 << 3), 0);
    assert_eq!(calc.usb_read_in(), UsbPacket::Nak);

    write(&mut calc, 0xb08, 1 << 3);
    write(&mut calc, 0x910, (1 << 19) | 4);
    write(&mut calc, 0x900, 1 << 31);
    assert_eq!(calc.usb_read_in(), UsbPacket::Nak);
    for _ in 0..3 {
        calc.step().unwrap();
    }
    assert_eq!(transfer.poll(&mut calc), std::task::Poll::Pending);
    assert_eq!(read(&calc, 0x908) & 1, 1);

    write(&mut calc, 0xb00, 1 << 27);
    assert_eq!(transfer.poll(&mut calc), std::task::Poll::Pending);
    write(&mut calc, 0xb00, 1 << 26);
    assert_eq!(calc.usb_write_out(&[]), UsbPacket::Nak);
    assert_eq!(
        transfer.poll(&mut calc),
        std::task::Poll::Ready(Ok(vec![4, 1, 0, 2]))
    );
    assert_eq!(read(&calc, 0x20), 2 << 17);
    assert_eq!(read(&calc, 0x20), 3 << 17);

    // Delta flushes RX and clears DOEPTSIZ0 in SET_CONFIGURATION.
    write(&mut calc, 0x10, 1 << 4);
    write(&mut calc, 0xb10, 0);
    write(&mut calc, 0xb00, 1 << 27);
    assert_eq!(calc.usb_setup(setup), UsbPacket::Nak);
    write(&mut calc, 0x24, 128);
    assert_eq!(calc.usb_setup(setup), UsbPacket::Ack(()));
    assert_eq!(read(&calc, 0x20), (6 << 17) | (8 << 4));

    // Discard the previous request and reproduce a slave-mode DFU control write.
    write(&mut calc, 0x10, 1 << 4);
    assert_eq!(
        calc.usb_setup([0x21, 1, 0, 0, 0, 0, 5, 0]),
        UsbPacket::Ack(())
    );
    assert_eq!(read(&calc, 0x20), (6 << 17) | (8 << 4));
    read(&calc, 0x1000);
    read(&calc, 0x1000);
    assert_eq!(read(&calc, 0x20), 4 << 17);
    let pointer = [0x21, 0, 0, 3, 0x90];
    assert_eq!(calc.usb_write_out(&pointer), UsbPacket::Nak);
    write(&mut calc, 0xb00, 1 << 26);
    assert_eq!(calc.usb_write_out(&[0; 6]), UsbPacket::Stall);
    assert_eq!(calc.usb_write_out(&pointer), UsbPacket::Ack(()));
    assert_eq!(read(&calc, 0x20), (2 << 17) | (5 << 4));
    assert_eq!(read(&calc, 0x1000), 0x0300_0021);
    assert_eq!(read(&calc, 0x1000), 0x90);
    assert_eq!(read(&calc, 0x20), 3 << 17);
    assert_eq!(calc.usb_write_out(&pointer), UsbPacket::Nak);

    assert_eq!(
        calc.usb_setup([0x21, 1, 0, 0, 0, 0, 65, 0]),
        UsbPacket::Ack(())
    );
    assert_eq!(read(&calc, 0x20), (6 << 17) | (8 << 4));
    read(&calc, 0x1000);
    read(&calc, 0x1000);
    assert_eq!(read(&calc, 0x20), 4 << 17);
    write(&mut calc, 0xb10, (1 << 19) | 64);
    write(&mut calc, 0xb00, (1 << 31) | (1 << 26));
    assert_eq!(calc.usb_write_out(&[0x55; 64]), UsbPacket::Ack(()));
    assert_eq!(read(&calc, 0x20), (2 << 17) | (64 << 4));
    for _ in 0..16 {
        assert_eq!(read(&calc, 0x1000), 0x5555_5555);
    }
    assert_eq!(read(&calc, 0x20), 3 << 17);
    write(&mut calc, 0xb00, 1 << 26);
    assert_eq!(calc.usb_write_out(&[0x56]), UsbPacket::Ack(()));
    assert_eq!(read(&calc, 0x20), (2 << 17) | (1 << 4));
    assert_eq!(read(&calc, 0x1000), 0x56);
    assert_eq!(read(&calc, 0x20), 3 << 17);

    calc.usb_host_detach();
    assert_eq!(
        calc.read_memory(0x5802_0010, Width::Word).unwrap() & (1 << 9),
        0
    );
    calc.set_usb_power(UsbPower::Charging);
    calc.usb_host_attach();
    calc.usb_host_detach();
    assert_eq!(calc.usb_power(), UsbPower::Charging);
    assert!(calc.charger_active());
    assert_ne!(
        calc.read_memory(0x5802_0010, Width::Word).unwrap() & (1 << 9),
        0
    );
}

#[test]
fn session_restores_running_board_and_resumes_deterministically() {
    let mut image = firmware(&[0x3001, 0xe7fd], &[]); // adds r0,#1; repeat.
    image.lcd_id = Some(0x4e5401);
    let mut calc = Calculator::boot(&image).unwrap();
    calc.set_speed(0);
    calc.set_usb_power(UsbPower::Charging);
    calc.set_battery_percent(42);
    calc.key(Key::new(17).unwrap(), true);
    let bus = calc.engine.bus_mut();
    bus.write(0x2400_0000, Width::Word, 0x1234_5678).unwrap();
    bus.load(FLASH_BASE + 0x1000, &[0x78, 0x56]).unwrap();
    for (offset, value) in [
        (0x110, 6),
        (0x100, 0x100),
        (0x40, 0),
        (0x110, 2),
        (0x48, 0x123),
    ] {
        bus.write(flash::OCTOSPI + offset, Width::Word, value)
            .unwrap();
    }
    bus.write(flash::OCTOSPI + 0x50, Width::Byte, 0x5a).unwrap();
    bus.write(0x4004_0800, Width::Word, 0x456).unwrap();
    bus.write(0xe000_edfc, Width::Word, 1 << 24).unwrap();
    bus.write(0xe000_1000, Width::Word, 1).unwrap();
    bus.write(0x4000_0000, Width::Word, 1).unwrap();
    for command in [0x11, 0x29, 0x3a] {
        bus.write(lcd::BASE, Width::Half, command).unwrap();
    }
    bus.write(lcd::BASE + lcd::DATA, Width::Half, 0x55).unwrap();
    bus.write(lcd::BASE, Width::Half, 0x2c).unwrap();
    bus.write(lcd::BASE + lcd::DATA, Width::Half, 0xf800)
        .unwrap();
    // More steps than one tick runs, so the session is saved mid-run.
    calc.run(Some(3000)).unwrap();
    assert!(calc.tick().is_some());

    let mut bytes = calc.save_session().unwrap();
    if let Some(path) = std::env::var_os("N120_SESSION_FIXTURE_OUT") {
        std::fs::write(path, &bytes).unwrap();
    }
    if let Some(path) = std::env::var_os("N120_SESSION_FIXTURE_IN") {
        let imported = std::fs::read(path).unwrap();
        assert_eq!(imported, bytes, "session bytes differed across platforms");
        bytes = imported;
    }
    let mut restored = Calculator::load_session(&bytes).unwrap();
    assert_eq!(restored.save_session().unwrap(), bytes);
    assert!(restored.engine().is_running());
    assert_eq!(
        restored.engine().cpu().registers(),
        calc.engine().cpu().registers()
    );
    assert_eq!(restored.cycles(), calc.cycles());
    assert_eq!(restored.usb_power(), UsbPower::Charging);
    assert_eq!(restored.battery_percent(), 42);
    assert_eq!(restored.lcd_diagnostics().id, 0x4e5401);
    let mut frame = Vec::new();
    assert!(restored.frame(None, &mut frame).unwrap().1);
    assert_eq!(frame[lcd::WIDTH - 1], 0xf800);
    assert_eq!(
        restored
            .read_memory(FLASH_BASE + 0x1000, Width::Half)
            .unwrap(),
        0x5678
    );
    assert_eq!(
        restored
            .read_memory(flash::BASE + 0x123, Width::Byte)
            .unwrap(),
        0x5a
    );
    assert_eq!(
        restored.read_memory(0x2400_0000, Width::Word).unwrap(),
        0x1234_5678
    );
    assert_eq!(
        restored.read_memory(0x4004_0800, Width::Word).unwrap(),
        0x456
    );

    assert_eq!(calc.tick(), None);
    assert_eq!(restored.tick(), None);
    assert_eq!(restored.engine().executed(), 3000);
    assert_eq!(
        restored.save_session().unwrap(),
        calc.save_session().unwrap()
    );
    *bytes.last_mut().unwrap() ^= 0xff;
    assert!(
        Calculator::load_session(&bytes)
            .err()
            .unwrap()
            .to_string()
            .contains("checksum")
    );
    assert!(Calculator::load_session(&bytes[..19]).is_err());
}

#[test]
fn hardware_crc_uses_guest_write_width_and_reset_seed() {
    let mut calc = Calculator::boot(&firmware(&[0xbe00], &[])).unwrap();
    let base = 0x5802_4c00;
    let bus = calc.engine.bus_mut();
    for byte in b"123456789" {
        bus.write(base, Width::Byte, u32::from(*byte)).unwrap();
    }
    assert_eq!(bus.read(base, Width::Word).unwrap(), 0x0376_e6e7);

    bus.write(base + 8, Width::Word, 0xa1).unwrap();
    bus.write(base, Width::Word, u32::from_be_bytes(*b"1234"))
        .unwrap();
    bus.write(base, Width::Word, u32::from_be_bytes(*b"5678"))
        .unwrap();
    bus.write(base, Width::Byte, u32::from(b'9')).unwrap();
    assert_eq!(!bus.read(base, Width::Word).unwrap(), 0xcbf4_3926);
    assert_eq!(bus.read(base + 8, Width::Word).unwrap(), 0xa0);

    bus.write(base + 0x10, Width::Word, 0).unwrap();
    bus.write(base + 0x14, Width::Word, 0x07).unwrap();
    bus.write(base + 8, Width::Word, 0x11).unwrap();
    for byte in b"123456789" {
        bus.write(base, Width::Byte, u32::from(*byte)).unwrap();
    }
    assert_eq!(bus.read(base, Width::Word).unwrap(), 0xf4);
    calc.hardware_reset(BootMode::Normal).unwrap();
    assert_eq!(calc.read_memory(base, Width::Word).unwrap(), u32::MAX);
}

fn firmware(code: &[u16], literals: &[(usize, u32)]) -> Firmware {
    let mut code = code.to_vec();
    let mut pool = Vec::new();
    if !code.len().is_multiple_of(2) {
        code.push(0xbf00);
    }
    for &(index, word) in literals {
        let pc = (8 + index * 2 + 4) & !3;
        let address = 8 + code.len() * 2 + pool.len();
        code[index] |= ((address - pc) / 4) as u16;
        pool.extend(word.to_le_bytes());
    }
    let internal = 0x2405_0000u32
        .to_le_bytes()
        .into_iter()
        .chain((FLASH_BASE + 9).to_le_bytes())
        .chain(code.into_iter().flat_map(u16::to_le_bytes))
        .chain(pool)
        .collect();
    Firmware {
        internal,
        ..Firmware::default()
    }
}

#[test]
fn hardware_reset_samples_boot0_and_retains_mapped_memory() {
    let mut images = firmware(&[0x2001, 0xe7fe], &[]);
    images.system_rom = firmware(&[0x2002, 0xe7fe], &[]).internal;
    images.system_rom[4..8].copy_from_slice(&(ROM_BASE + 9).to_le_bytes());
    let mut calc = Calculator::boot(&images).unwrap();
    let ram = 0x2400_0000;
    let timer_control = 0x4000_0000;
    calc.engine
        .bus_mut()
        .write(ram, Width::Word, 0xabcd)
        .unwrap();
    calc.engine
        .bus_mut()
        .write(timer_control, Width::Word, 1)
        .unwrap();
    calc.restart_cpu().unwrap();
    assert_eq!(calc.read_memory(timer_control, Width::Word).unwrap() & 1, 1);
    calc.step().unwrap();
    assert_eq!(calc.engine().cpu().registers()[0], 1);

    calc.hardware_reset(BootMode::Boot0).unwrap();
    assert_eq!(calc.boot_mode(), BootMode::Boot0);
    assert_eq!(calc.engine().cpu().pc(), ROM_BASE + 8);
    assert_eq!(
        calc.read_memory(0xe000_ed08, Width::Word).unwrap(),
        ROM_BASE
    );
    assert_eq!(calc.read_memory(timer_control, Width::Word).unwrap() & 1, 0);
    assert_eq!(calc.read_memory(ram, Width::Word).unwrap(), 0xabcd);
    calc.step().unwrap();
    assert_eq!(calc.engine().cpu().registers()[0], 2);

    calc.run(None).unwrap();
    calc.hardware_reset(BootMode::Normal).unwrap();
    assert!(calc.engine().is_running());
    assert_eq!(calc.engine().cpu().pc(), FLASH_BASE + 8);
    assert_eq!(
        calc.read_memory(0xe000_ed08, Width::Word).unwrap(),
        FLASH_BASE
    );
    assert_eq!(calc.read_memory(ram, Width::Word).unwrap(), 0xabcd);

    images.boot_system_rom = true;
    let calc = Calculator::boot(&images).unwrap();
    assert_eq!(calc.boot_mode(), BootMode::Boot0);
    assert_eq!(calc.engine().cpu().pc(), ROM_BASE + 8);
}

#[test]
fn boot_option_addresses_are_unlocked_programmed_and_sampled_on_reset() {
    let mut calc = Calculator::boot(&firmware(&[0x2001, 0xe7fe], &[])).unwrap();
    let alternate = 0x2401_0000;
    let programmed = alternate | (FLASH_BASE >> 16);
    let optcr = FLASH_INTERFACE + 0x18;
    let optkeyr = FLASH_INTERFACE + 0x08;
    let boot_cur = FLASH_INTERFACE + 0x40;
    let boot_prg = FLASH_INTERFACE + 0x44;
    let bus = calc.engine.bus_mut();
    bus.write(alternate, Width::Word, 0x2405_0000).unwrap();
    bus.write(alternate + 4, Width::Word, alternate + 9)
        .unwrap();
    bus.write(alternate + 8, Width::Half, 0x2003).unwrap();

    assert_eq!(bus.read(optcr, Width::Word).unwrap(), 1);
    bus.write(boot_prg, Width::Word, programmed).unwrap();
    assert_eq!(bus.read(boot_prg, Width::Word).unwrap(), 0x1ff0_0800);
    bus.write(optkeyr, Width::Word, 0x0819_2a3b).unwrap();
    bus.write(optkeyr, Width::Word, 0x4c5d_6e7f).unwrap();
    bus.write(boot_prg, Width::Word, programmed).unwrap();
    assert_eq!(bus.read(boot_cur, Width::Word).unwrap(), 0x1ff0_0800);
    bus.write(optcr, Width::Word, 2).unwrap();
    assert_eq!(bus.read(boot_cur, Width::Word).unwrap(), programmed);
    assert_eq!(calc.engine().reset_vector_base(), FLASH_BASE);

    let mut calc = Calculator::load_session(&calc.save_session().unwrap()).unwrap();
    calc.hardware_reset(BootMode::Boot0).unwrap();
    assert_eq!(calc.engine().reset_vector_base(), alternate);
    assert_eq!(
        calc.read_memory(0xe000_ed08, Width::Word).unwrap(),
        alternate
    );
    assert_eq!(calc.read_memory(optcr, Width::Word).unwrap(), 1);
    calc.step().unwrap();
    assert_eq!(calc.engine().cpu().registers()[0], 3);
    calc.hardware_reset(BootMode::Normal).unwrap();
    assert_eq!(calc.engine().reset_vector_base(), FLASH_BASE);
    assert_eq!(calc.read_memory(boot_cur, Width::Word).unwrap(), programmed);

    let bus = calc.engine.bus_mut();
    bus.write(optkeyr, Width::Word, 0).unwrap(); // Incorrect key locks until reset.
    bus.write(optkeyr, Width::Word, 0x0819_2a3b).unwrap();
    bus.write(optkeyr, Width::Word, 0x4c5d_6e7f).unwrap();
    assert_eq!(bus.read(optcr, Width::Word).unwrap(), 1);
    calc.hardware_reset(BootMode::Normal).unwrap();

    let bus = calc.engine.bus_mut();
    bus.write(0, Width::Word, 0x2405_0000).unwrap();
    bus.write(4, Width::Word, 9).unwrap();
    bus.write(8, Width::Half, 0x2004).unwrap();
    bus.write(optkeyr, Width::Word, 0x0819_2a3b).unwrap();
    bus.write(optkeyr, Width::Word, 0x4c5d_6e7f).unwrap();
    bus.write(boot_prg, Width::Word, 0x6000_0800).unwrap();
    bus.write(optcr, Width::Word, 2).unwrap();
    calc.hardware_reset(BootMode::Boot0).unwrap();
    assert_eq!(calc.engine().reset_vector_base(), 0);
    calc.step().unwrap();
    assert_eq!(calc.engine().cpu().registers()[0], 4);
}

#[test]
fn internal_flash_programming_resumes_from_a_partial_word_in_session() {
    let mut rom = firmware(&[0xbe00], &[]).internal;
    rom[4..8].copy_from_slice(&(ROM_BASE + 9).to_le_bytes());
    let mut calc = Calculator::boot(&Firmware {
        system_rom: rom,
        boot_system_rom: true,
        ..Default::default()
    })
    .unwrap();
    let key = FLASH_INTERFACE + 4;
    let cr = FLASH_INTERFACE + 0x0c;
    let sr = FLASH_INTERFACE + 0x10;
    let ccr = FLASH_INTERFACE + 0x14;
    let bus = calc.engine.bus_mut();
    bus.write(FLASH_BASE, Width::Word, 0).unwrap();
    assert_eq!(bus.read(FLASH_BASE, Width::Word).unwrap(), u32::MAX);
    assert_ne!(bus.read(sr, Width::Word).unwrap() & (1 << 18), 0);
    bus.write(ccr, Width::Word, 1 << 18).unwrap();
    bus.write(key, Width::Word, 0x4567_0123).unwrap();
    bus.write(key, Width::Word, 0xcdef_89ab).unwrap();
    bus.write(cr, Width::Word, (1 << 16) | 2).unwrap();
    bus.write(FLASH_BASE, Width::Word, 0x2405_0000).unwrap();
    bus.write(FLASH_BASE + 4, Width::Word, FLASH_BASE + 9)
        .unwrap();
    assert_eq!(bus.read(sr, Width::Word).unwrap() & 2, 2);
    assert_eq!(bus.read(FLASH_BASE, Width::Word).unwrap(), u32::MAX);

    let mut calc = Calculator::load_session(&calc.save_session().unwrap()).unwrap();
    let bus = calc.engine.bus_mut();
    assert_eq!(bus.read(sr, Width::Word).unwrap() & 2, 2);
    bus.write(FLASH_BASE + 8, Width::Word, 0xbe00_2025).unwrap(); // MOVS r0,#37; BKPT
    for offset in (12..32).step_by(4) {
        bus.write(FLASH_BASE + offset, Width::Word, u32::MAX)
            .unwrap();
    }
    assert_eq!(bus.read(sr, Width::Word).unwrap(), 1 << 16);
    assert_eq!(
        bus.read(0xe000_e200, Width::Word).unwrap() & (1 << 4),
        1 << 4
    );

    let mut calc = Calculator::load_session(&calc.save_session().unwrap()).unwrap();
    calc.hardware_reset(BootMode::Normal).unwrap();
    calc.step().unwrap();
    assert_eq!(calc.engine().cpu().registers()[0], 37);

    let bus = calc.engine.bus_mut();
    bus.write(key, Width::Word, 0x4567_0123).unwrap();
    bus.write(key, Width::Word, 0xcdef_89ab).unwrap();
    let sector_one = FLASH_BASE + 128 * 1024;
    bus.write(cr, Width::Word, 2).unwrap();
    bus.write(sector_one + 1, Width::Byte, 0x12).unwrap();
    bus.write(cr, Width::Word, 2 | (1 << 6)).unwrap();
    assert_eq!(bus.read(sector_one, Width::Word).unwrap(), 0xffff_12ff);
    bus.write(cr, Width::Word, (1 << 2) | (1 << 7) | (1 << 8))
        .unwrap();
    assert_eq!(bus.read(sector_one, Width::Word).unwrap(), u32::MAX);
    assert_eq!(bus.fetch(FLASH_BASE + 8).unwrap(), 0x2025);
    bus.write(cr, Width::Word, (1 << 3) | (1 << 7)).unwrap();
    assert_eq!(bus.fetch(FLASH_BASE + 8).unwrap(), u16::MAX);
    assert_eq!(bus.fetch(ROM_BASE + 8).unwrap(), 0xbe00);
}

#[test]
fn firmware_aircr_reset_restarts_the_board_before_the_next_instruction() {
    let mut calc = Calculator::boot(&firmware(
        &[0x4800, 0x4900, 0x6001, 0xbe00], // Load AIRCR and key, store, then BKPT.
        &[(0, 0xe000_ed0c), (1, 0x05fa_0004)],
    ))
    .unwrap();
    let ram = 0x2400_0000;
    calc.engine
        .bus_mut()
        .write(ram, Width::Word, 0xfeed)
        .unwrap();
    calc.set_speed(0);
    calc.run(Some(3)).unwrap();
    assert!(calc.tick().is_none());
    assert_eq!(calc.reset_generation(), 1);
    assert_eq!(calc.engine().cpu().pc(), FLASH_BASE + 8);
    assert_eq!(calc.read_memory(ram, Width::Word).unwrap(), 0xfeed);
}

#[test]
fn firmware_reset_keeps_board_time_monotonic_and_physical_keys_held() {
    let mut calc = Calculator::boot(&firmware(
        &[0x4800, 0x4900, 0x6001, 0xbe00], // Load AIRCR and key, store, then BKPT.
        &[(0, 0xe000_ed0c), (1, 0x05fa_0004)],
    ))
    .unwrap();
    let ok = Key::new(4).unwrap();
    calc.key(ok, true);
    calc.set_speed(0);
    calc.run(Some(3)).unwrap();
    let before = calc.cycles();
    assert!(calc.tick().is_none());
    assert_eq!(calc.reset_generation(), 1);
    // The reset happened after three retired instructions; board time, which
    // devices outside the reset domain and host input deadlines rely on,
    // must not jump back to zero.
    assert!(
        calc.cycles() >= before + 3,
        "{} < {before} + 3",
        calc.cycles()
    );
    // SysTick's clock domain restarts with the core.
    assert_eq!(calc.read_memory(0xe000_e018, Width::Word).unwrap(), 0);
    // The key matrix is outside the MCU and the key is still held.
    assert_ne!(calc.keyboard.lock().unwrap().pressed() & (1 << 4), 0);
}

#[test]
fn standby_entry_stops_driving_gpio_outputs_until_the_wake_reset() {
    let mut calc = Calculator::boot(&firmware(&[0xbf20, 0xbf20, 0xbe00], &[])).unwrap();
    let pwr = 0x5802_4800;
    let gpio_d = 0x5802_0c00;
    let write = |calc: &mut Calculator, addr, value| {
        calc.engine
            .bus_mut()
            .write(addr, Width::Word, value)
            .unwrap();
    };
    write(&mut calc, 0x5802_44e0, 0x7ff); // GPIO clocks
    let mode = calc.read_memory(gpio_d, Width::Word).unwrap();
    write(&mut calc, gpio_d, (mode & !(3 << 6)) | (1 << 6)); // PD3 output
    write(&mut calc, gpio_d + 0x14, 1 << 3); // Backlight enable high
    assert!(calc.backlight());

    // An ordinary sleep keeps the outputs driven.
    let boot_pc = calc.engine().cpu().pc();
    calc.step().unwrap();
    calc.step().unwrap();
    assert!(calc.engine().cpu().is_waiting_for_interrupt_or_event());
    assert!(calc.backlight());

    write(&mut calc, 0xe000_ed10, 4); // SLEEPDEEP
    write(&mut calc, pwr + 0x10, 7); // Standby in all domains
    write(&mut calc, pwr + 0x28, 0x0002_0001); // WKUP1, rising edge
    calc.step().unwrap();
    assert!(!calc.backlight());
    assert_eq!(calc.read_memory(gpio_d + 0x14, Width::Word).unwrap(), 0);
    // A session saved in Standby restores with the outputs released.
    let restored = Calculator::load_session(&calc.save_session().unwrap()).unwrap();
    assert!(!restored.backlight());

    let switch = Key::new(8).unwrap();
    calc.key(switch, true);
    assert_eq!(calc.engine().cpu().pc(), boot_pc);
    assert!(!calc.engine().cpu().is_waiting_for_interrupt_or_event());
    assert_ne!(
        calc.keyboard.lock().unwrap().pressed() & (1 << switch.index()),
        0
    );
}

#[test]
fn rtc_calendar_and_backup_registers_survive_reset_and_session_restore() {
    let mut calc = Calculator::boot(&firmware(&[0xe7fe], &[])).unwrap();
    for (address, value) in [
        (0x5802_4470, 0x8101), // LSE source and RTC enable.
        (0x5800_4024, 0xca),
        (0x5800_4024, 0x53),
        (0x5800_400c, 0x80),
        (0x5800_4000, 0x123456),
        (0x5800_4004, 0x264711),
        (0x5800_400c, 0),
        (0x5800_4050, 0x52544331),
    ] {
        calc.engine
            .bus_mut()
            .write(address, Width::Word, value)
            .unwrap();
    }
    let mut calc = Calculator::load_session(&calc.save_session().unwrap()).unwrap();
    calc.hardware_reset(BootMode::Normal).unwrap();
    assert_eq!(
        calc.read_memory(0x5800_4000, Width::Word).unwrap(),
        0x123456
    );
    assert_eq!(
        calc.read_memory(0x5800_4004, Width::Word).unwrap(),
        0x264711
    );
    assert_eq!(
        calc.read_memory(0x5800_4050, Width::Word).unwrap(),
        0x52544331
    );
}

#[test]
fn guest_firmware_paints_rgb565_and_boot_reset_clears_lcd() {
    let program = firmware(
        &[
            0x4800, 0x4900, // Load command and data addresses.
            0x2211, 0x8002, // Sleep out.
            0x2229, 0x8002, // Display on.
            0x223a, 0x8002, 0x2255, 0x800a, // RGB565.
            0x2236, 0x8002, 0x22a0, 0x800a, // Landscape.
            0x222c, 0x8002, 0x4a00, 0x800a, // Pixel write.
            0xbe00,
        ],
        &[(0, lcd::BASE), (1, lcd::BASE + lcd::DATA), (16, 0xf800)],
    );
    let mut calc = Calculator::boot(&program).unwrap();
    calc.set_speed(0);
    calc.run(Some(30)).unwrap();
    assert_eq!(calc.tick(), None);
    assert!(matches!(
        calc.status(),
        State::Paused(stm32_emulator::StopReason::Breakpoint(0))
    ));
    let mut pixels = Vec::new();
    let (previous, visible) = calc.frame(None, &mut pixels).unwrap();
    assert!(visible);
    assert_eq!(pixels[0], 0xf800);
    assert_eq!(calc.pixel_writes(), 1);
    assert!(calc.frame(Some(previous), &mut pixels).is_none());

    calc.reset().unwrap();
    let (_, visible) = calc.frame(Some(previous), &mut pixels).unwrap();
    assert!(!visible);
    assert!(pixels.iter().all(|pixel| *pixel == 0));
}

#[test]
fn virtual_speed_paces_cycles_and_respects_instruction_limit() {
    let mut calc = Calculator::boot(&firmware(&[0xe7fe], &[])).unwrap();
    assert!(calc.set_virtual_speed(f64::NAN).is_err());
    assert!(calc.set_virtual_speed(0.0).is_err());
    calc.set_virtual_speed(1e-12).unwrap();
    calc.run(Some(4)).unwrap();
    assert!(calc.tick().is_some_and(|delay| !delay.is_zero()));
    assert_eq!(calc.engine().executed(), 1);
    assert!(calc.cycles() > 0);

    calc.set_virtual_speed(1e20).unwrap();
    while calc.tick().is_some() {}
    assert_eq!(calc.engine().executed(), 4);
    assert!(matches!(
        calc.status(),
        State::Paused(stm32_emulator::StopReason::LimitReached)
    ));
}

#[test]
fn paced_wait_never_jumps_guest_time_past_the_current_budget() {
    let mut calc = Calculator::boot(&firmware(&[0xbf30, 0xe7fe], &[])).unwrap(); // WFI
    calc.engine
        .bus_mut()
        .write(0xe000_e014, Width::Word, 20_000)
        .unwrap();
    calc.engine
        .bus_mut()
        .write(0xe000_e010, Width::Word, 7)
        .unwrap();
    calc.step().unwrap();
    assert!(calc.engine().cpu().is_waiting_for_interrupt_or_event());

    // For this speed, the first board tick after run starts is due at time
    // zero. The second is over four hours away in host time.
    calc.set_virtual_speed(1e-12).unwrap();
    let start = calc.cycles();
    calc.run(None).unwrap();
    assert!(calc.tick().is_some_and(|delay| !delay.is_zero()));
    assert_eq!(calc.cycles() - start, 1);
    assert_eq!(calc.engine().executed(), 1);
    assert!(calc.engine().cpu().is_waiting_for_interrupt_or_event());

    calc.pause();
    calc.set_speed(0);
    calc.run(Some(1)).unwrap();
    assert_eq!(calc.tick(), None);
    assert_eq!(calc.cycles() - start, 20_000);
    assert_eq!(calc.engine().executed(), 1);
}

#[test]
fn partial_frame_tracks_changed_rows_and_visibility() {
    let calc = Calculator::boot(&firmware(&[0xbe00], &[])).unwrap();
    let mut pixels = Vec::new();
    let (initial, _, _) = calc.frame_rows(None, &mut pixels).unwrap();
    let mut device = LcdBus::new(calc.lcd.clone());
    device.write(0, 0x3a, 0xffff);
    device.write(lcd::DATA, 0x55, 0xffff);
    device.write(0, 0x2c, 0xffff);
    device.write(lcd::DATA, 0, 0xffff);
    assert!(calc.frame_rows(Some(initial), &mut pixels).is_none());
    assert!(calc.frame_region(Some(initial), &mut pixels).is_none());
    assert_eq!(calc.lcd_diagnostics().changed_transfers, 0);

    device.write(lcd::DATA, 0xf800, 0xffff);
    let (updated, visible, row) = calc.frame_rows(Some(initial), &mut pixels).unwrap();
    assert!(!visible);
    assert_eq!(row, 1);
    assert_eq!(pixels.len(), lcd::WIDTH);
    assert_eq!(pixels[lcd::WIDTH - 1], 0xf800);
    let patch = calc.frame_region(Some(initial), &mut pixels).unwrap();
    assert_eq!(patch.origin, [319, 1]);
    assert_eq!(patch.size, [1, 1]);
    assert_eq!(pixels, [0xf800]);
    device.write(lcd::DATA, 0x07e0, 0xffff);
    let patch = calc.frame_region(Some(initial), &mut pixels).unwrap();
    assert_eq!(patch.origin, [319, 1]);
    assert_eq!(patch.size, [1, 2]);
    assert_eq!(pixels, [0xf800, 0x07e0]);
    let patch = calc.frame_region(Some(updated), &mut pixels).unwrap();
    assert_eq!(patch.origin, [319, 2]);
    assert_eq!(patch.size, [1, 1]);
    assert_eq!(calc.pixel_writes(), 3);
    assert_eq!(calc.lcd_diagnostics().changed_transfers, 1);

    device.write(0, 0x11, 0xffff);
    device.write(0, 0x29, 0xffff);
    let (_, visible, row) = calc.frame_rows(Some(updated), &mut pixels).unwrap();
    assert!(visible);
    assert_eq!(row, 0);
    assert_eq!(pixels.len(), lcd::WIDTH * lcd::HEIGHT);
    let patch = calc.frame_region(Some(updated), &mut pixels).unwrap();
    assert_eq!(patch.origin, [0, 0]);
    assert_eq!(patch.size, [lcd::WIDTH, lcd::HEIGHT]);
    assert!(patch.visible);
}

#[test]
fn lcd_orientation_maps_writes_and_reads_through_the_same_coordinates() {
    let cases = [
        (0x00, 314, 3),
        (0x20, 316, 5),
        (0x40, 314, 236),
        (0x60, 316, 234),
        (0x80, 5, 3),
        (0xa0, 3, 5),
        (0xc0, 5, 236),
        (0xe0, 3, 234),
    ];
    for (mode, x, y) in cases {
        let mut calc = Calculator::boot(&firmware(&[0xbe00], &[])).unwrap();
        let bus = calc.engine.bus_mut();
        for (command, data) in [
            (0x36, &[mode][..]),
            (0x3a, &[0x55][..]),
            (0x2a, &[0, 3, 0, 4][..]),
            (0x2b, &[0, 5, 0, 5][..]),
            (0x2c, &[0xf800][..]),
            (0x3c, &[0x07e0][..]),
        ] {
            bus.write(lcd::BASE, Width::Half, command).unwrap();
            for &word in data {
                bus.write(lcd::BASE + lcd::DATA, Width::Half, word).unwrap();
            }
        }
        bus.write(lcd::BASE, Width::Half, 0x2e).unwrap();
        assert_eq!(bus.read(lcd::BASE + lcd::DATA, Width::Half).unwrap(), 0);
        assert_eq!(
            bus.read(lcd::BASE + lcd::DATA, Width::Half).unwrap(),
            0xf800
        );
        assert_eq!(bus.read(lcd::BASE + lcd::DATA, Width::Half).unwrap(), 0);
        assert_eq!(
            bus.read(lcd::BASE + lcd::DATA, Width::Half).unwrap(),
            0xfc00
        );
        let mut pixels = Vec::new();
        calc.frame(None, &mut pixels).unwrap();
        assert_eq!(pixels[y * lcd::WIDTH + x], 0xf800, "MADCTL {mode:#04x}");
        assert_eq!(pixels.iter().filter(|&&pixel| pixel == 0x07e0).count(), 1);
    }
}

#[test]
fn panel_gamma_tracks_guest_configuration() {
    let mut program = firmware(&[0xbe00], &[]);
    program.lcd_id = Some(0x4e5401);
    let calc = Calculator::boot(&program).unwrap();
    let mut device = LcdBus::new(calc.lcd.clone());
    let gamma = || calc.lcd_diagnostics().gamma;
    assert_eq!(gamma(), crate::GammaStatus::NotProgrammed);
    device.write(0, 0xe0, 0xffff);
    for byte in [0xf0, 13, 18, 9, 8, 20, 45, 34, 67, 56, 23, 25, 44, 48] {
        device.write(lcd::DATA, byte, 0xffff);
    }
    assert_eq!(gamma(), crate::GammaStatus::Incomplete);
    device.write(0, 0xe1, 0xffff);
    for byte in [0xf0, 9, 13, 10, 9, 5, 41, 67, 64, 57, 24, 22, 46, 46] {
        device.write(lcd::DATA, byte, 0xffff);
    }
    assert_eq!(gamma(), crate::GammaStatus::MatchesPanel);
    device.write(lcd::DATA, 0, 0xffff);
    assert_eq!(gamma(), crate::GammaStatus::Mismatch);
    device.reset();
    assert_eq!(gamma(), crate::GammaStatus::NotProgrammed);
}

#[test]
fn gpio_matrix_reports_press_release_and_ghost_connection() {
    let mut calc = Calculator::boot(&firmware(&[0xbe00], &[])).unwrap();
    let rcc = 0x5802_44e0;
    let gpio_a = 0x5802_0000;
    let columns = 0x5802_0810;
    let write = |calc: &mut Calculator, addr, value| {
        calc.engine
            .bus_mut()
            .write(addr, Width::Word, value)
            .unwrap()
    };
    write(&mut calc, rcc, 0b101);
    // PA1 is row zero and drives low; PA0/row one is high impedance.
    write(&mut calc, gpio_a, !(2 << 2));
    let read = |calc: &Calculator| calc.read_memory(columns, Width::Word).unwrap();
    assert_ne!(read(&calc) & 6, 0);
    for key in [0, 6, 7] {
        calc.key(Key::new(key).unwrap(), true);
    }
    // Row one connects column one to the low row through column zero.
    assert_eq!(read(&calc) & 6, 0);
    calc.key(Key::new(6).unwrap(), false);
    assert_eq!(read(&calc) & 6, 4);
    calc.release_keys();
    assert_eq!(read(&calc) & 6, 6);
}

#[test]
fn dfuse_installation_replaces_addressed_flash_and_persists_in_sessions() {
    let mut image = firmware(&[0x2001, 0xbe00], &[]);
    image.sector3 = vec![0xff; SECTOR3_SIZE];
    image.sector3[0x1fa00..0x1fa04].copy_from_slice(&(!425u32).to_le_bytes());
    image.slot_a = vec![0x11, 0x22, 0x33, 0x44, 0xaa];
    let mut calc = Calculator::boot(&image).unwrap();
    assert_eq!(calc.engine.bus().fetch(flash::BASE).unwrap(), 0x2211);
    calc.engine
        .bus_mut()
        .write(0x2400_0100, Width::Word, 123)
        .unwrap();
    calc.run(None).unwrap();
    let dfu = crate::dfuse::fixture(&[
        &[(flash::BASE, &[0x2a, 0x20, 0, 0xbe])],
        &[
            (FLASH_BASE + 8, &[0x25, 0x20, 0, 0xbe]),
            (PCB_REVISION + 0x200, &[1, 2, 3, 4]),
        ],
    ]);
    assert_eq!(calc.install_dfuse(&dfu).unwrap(), 12);
    assert!(!calc.engine.is_running());
    let mut restored = Calculator::load_session(&calc.save_session().unwrap()).unwrap();
    for board in [&mut calc, &mut restored] {
        assert_eq!(board.engine.bus().fetch(flash::BASE).unwrap(), 0x202a);
        assert_eq!(
            board.read_memory(flash::BASE + 4, Width::Byte).unwrap(),
            0xaa
        );
        assert_eq!(board.read_memory(0x2400_0100, Width::Word).unwrap(), 123);
        assert_eq!(
            board
                .read_memory(PCB_REVISION + 0x200, Width::Word)
                .unwrap(),
            0x0403_0201
        );
        assert_eq!(board.pcb_revision(), Some(425));
        board.hardware_reset(BootMode::Normal).unwrap();
        board.set_speed(0);
        board.run(Some(2)).unwrap();
        while board.tick().is_some() {}
        assert_eq!(board.engine.cpu().registers()[0], 37);
    }
}

#[test]
fn invalid_dfuse_leaves_flash_and_execution_unchanged() {
    let mut calc = Calculator::boot(&firmware(&[0x2001, 0xe7fe], &[])).unwrap();
    calc.run(None).unwrap();
    for (address, data) in [
        (0x2400_0000, &[1u8][..]),
        (0x0807_ffff, &[1, 2][..]),
        (0x907f_ffff, &[1, 2][..]),
        (u32::MAX, &[1, 2][..]),
        (FLASH_BASE + 9, &[1][..]),
    ] {
        let dfu = crate::dfuse::fixture(&[&[
            (FLASH_BASE + 8, &[0x2a, 0x20]),
            (flash::BASE, &[0xaa]),
            (address, data),
        ]]);
        assert!(calc.install_dfuse(&dfu).is_err(), "{address:#010x}");
        assert!(calc.engine.is_running());
        assert_eq!(
            calc.read_memory(FLASH_BASE + 8, Width::Half).unwrap(),
            0x2001
        );
        assert_eq!(calc.read_memory(flash::BASE, Width::Byte).unwrap(), 0xff);
    }
    let mut dfu = crate::dfuse::fixture(&[&[(FLASH_BASE + 8, &[0x2a, 0x20])]]);
    *dfu.last_mut().unwrap() ^= 1;
    assert!(calc.install_dfuse(&dfu).is_err());
    assert!(calc.engine.is_running());
    assert_eq!(
        calc.read_memory(FLASH_BASE + 8, Width::Half).unwrap(),
        0x2001
    );
}

#[test]
#[ignore = "requires local DfuSe files listed in N120_DFUSE_FIXTURES"]
fn local_dfuse_files_install_exact_bytes_and_restore_from_sessions() {
    let paths = std::env::var_os("N120_DFUSE_FIXTURES").expect("set N120_DFUSE_FIXTURES");
    for path in std::env::split_paths(&paths) {
        let bytes = std::fs::read(&path).unwrap();
        let elements = crate::dfuse::elements(&bytes).unwrap();
        let mut calc = Calculator::boot(&firmware(&[0xbe00], &[])).unwrap();
        let written = calc.install_dfuse(&bytes).unwrap();
        assert_eq!(
            written,
            elements.iter().map(|(_, data)| data.len()).sum::<usize>()
        );
        let restored = Calculator::load_session(&calc.save_session().unwrap()).unwrap();
        for board in [&calc, &restored] {
            for &(address, data) in &elements {
                for (offset, &byte) in data.iter().enumerate() {
                    assert_eq!(
                        board
                            .read_memory(address + offset as u32, Width::Byte)
                            .unwrap(),
                        u32::from(byte)
                    );
                }
            }
        }
        eprintln!(
            "{}: {written} bytes in {} elements installed and restored",
            path.display(),
            elements.len()
        );
    }
}

#[test]
fn sector3_revision_selects_matching_hardware_and_survives_reset_and_restore() {
    for (encoded, expected) in [
        (u32::MAX, KeyboardRevision::Original),
        (0, KeyboardRevision::Original),
        (!415u32, KeyboardRevision::Original),
        (!419u32, KeyboardRevision::Original),
        (!420u32, KeyboardRevision::Revised),
        (!425u32, KeyboardRevision::Revised),
    ] {
        let mut image = firmware(&[0xbe00], &[]);
        image.internal.resize(FLASH_SIZE, 0xff);
        image.internal[0x7fa00..0x7fa04].copy_from_slice(&(!415u32).to_le_bytes());
        image.sector3 = vec![0xff; SECTOR3_SIZE];
        image.sector3[0x1fa00..0x1fa04].copy_from_slice(&encoded.to_le_bytes());
        image.sector3[0x1fa20..0x1fa24].copy_from_slice(&0xffff_ff00u32.to_le_bytes());
        image.sector3[0x1fc00..0x1fc04].copy_from_slice(&0x0800_812du32.to_le_bytes());
        let mut calc = Calculator::boot(&image).unwrap();
        let mut restored = Calculator::load_session(&calc.save_session().unwrap()).unwrap();
        for board in [&mut calc, &mut restored] {
            board.hardware_reset(BootMode::Normal).unwrap();
            assert_eq!(board.keyboard_revision(), expected);
            assert_eq!(
                board.pcb_revision(),
                (encoded != 0 && encoded != u32::MAX).then_some(!encoded)
            );
            assert_eq!(
                board.read_memory(PCB_REVISION, Width::Word).unwrap(),
                encoded
            );
            assert_eq!(
                board.read_memory(PCB_REVISION + 0x20, Width::Word).unwrap(),
                0xffff_ff00
            );
            assert_eq!(
                board
                    .read_memory(PCB_REVISION + 0x200, Width::Word)
                    .unwrap(),
                0x0800_812d
            );
            let bus = board.engine.bus_mut();
            bus.write(0x5802_44e0, Width::Word, 0b101).unwrap();
            bus.write(0x5802_0000, Width::Word, !(2 << 2)).unwrap();
            board.key(Key::new(2).unwrap(), true);
            let pin = if expected == KeyboardRevision::Revised {
                11
            } else {
                3
            };
            assert_eq!(
                board.read_memory(0x5802_0810, Width::Word).unwrap() & (1 << pin),
                0
            );
        }
    }
    let mut image = firmware(&[0xbe00], &[]);
    for size in [1, SECTOR3_SIZE - 1, SECTOR3_SIZE + 1] {
        image.sector3 = vec![0xff; size];
        assert!(Calculator::boot(&image).is_err());
    }
}

#[test]
fn open_drain_rows_read_the_resolved_matrix_level() {
    let mut calc = Calculator::boot(&firmware(&[0xbe00], &[])).unwrap();
    let bus = calc.engine.bus_mut();
    bus.write(0x5802_44e0, Width::Word, 0b101).unwrap();
    bus.write(0x5802_0014, Width::Word, 1).unwrap(); // PA0 released; PA1 low.
    bus.write(0x5802_0004, Width::Word, 3).unwrap(); // Open-drain PA0/PA1.
    bus.write(0x5802_0000, Width::Word, !0xf | 0b0101).unwrap();
    for key in [0, 6] {
        calc.key(Key::new(key).unwrap(), true);
    }
    assert_eq!(calc.read_memory(0x5802_0010, Width::Word).unwrap() & 3, 0);
    calc.release_keys();
    assert_eq!(calc.read_memory(0x5802_0010, Width::Word).unwrap() & 3, 1);
}

#[test]
fn pcb_revision_straps_follow_the_selected_hardware() {
    for revision in [KeyboardRevision::Original, KeyboardRevision::Revised] {
        let mut image = firmware(&[0xbe00], &[]);
        image.keyboard_revision = revision;
        let mut calc = Calculator::boot(&image).unwrap();
        let bus = calc.engine.bus_mut();
        bus.write(0x5802_44e0, Width::Word, 1 << 2).unwrap();
        // Kutworks samples PC3 and PC11 as inputs with pull-downs on first boot.
        bus.write(0x5802_0800, Width::Word, !(3 << 6 | 3 << 22))
            .unwrap();
        bus.write(0x5802_080c, Width::Word, 2 << 6 | 2 << 22)
            .unwrap();
        let input = calc.read_memory(0x5802_0810, Width::Word).unwrap();
        let expected = if revision == KeyboardRevision::Revised {
            1 << 11
        } else {
            1 << 3
        };
        assert_eq!(input & (1 << 3 | 1 << 11), expected, "{revision:?}");
        assert_eq!(
            calc.read_memory(FLASH_BASE + 0x7fa00, Width::Word).unwrap(),
            u32::MAX
        );
    }
}

#[test]
fn keyboard_revision_override_uses_the_selected_gpio_wiring_after_restore() {
    let mut image = firmware(&[0xbe00], &[]);
    image.keyboard_revision = KeyboardRevision::Revised;
    let mut calc = Calculator::boot(&image).unwrap();
    let bus = calc.engine.bus_mut();
    bus.write(0x5802_44e0, Width::Word, 0b101).unwrap(); // GPIOA and GPIOC clocks.
    bus.write(0x5802_0000, Width::Word, !(2 << 2)).unwrap(); // PA1 drives row zero low.
    let mut restored = Calculator::load_session(&calc.save_session().unwrap()).unwrap();
    for board in [&mut calc, &mut restored] {
        let down = Key::new(2).unwrap();
        board.key(down, true);
        let columns = board.read_memory(0x5802_0810, Width::Word).unwrap();
        assert_eq!(columns & ((1 << 3) | (1 << 11)), 1 << 3);
        board.key(down, false);
        assert_ne!(
            board.read_memory(0x5802_0810, Width::Word).unwrap() & (1 << 11),
            0
        );
    }
}

#[test]
fn external_nor_executes_and_shares_programmed_bytes_with_octospi() {
    let mut program = firmware(&[0x4800, 0x4700], &[(0, flash::BASE | 1)]);
    program.slot_a = vec![0x2a, 0x20, 0x00, 0xbe];
    program.slot_b = vec![0x42];
    let mut calc = Calculator::boot(&program).unwrap();
    calc.set_speed(0);
    calc.run(Some(8)).unwrap();
    assert_eq!(calc.tick(), None);
    assert_eq!(calc.engine.cpu().registers()[0], 42);
    assert_eq!(
        calc.read_memory(flash::BASE + flash::SLOT_SIZE as u32, Width::Byte)
            .unwrap(),
        0x42
    );
    let bus = calc.engine.bus_mut();
    let spi = flash::OCTOSPI;
    assert!(bus.write(flash::BASE, Width::Byte, 0).is_err());
    bus.write(spi + 0x110, Width::Word, 0x06).unwrap(); // Write-enable.
    bus.write(spi + 0x100, Width::Word, 0x100).unwrap(); // Address phase enabled.
    bus.write(spi + 0x40, Width::Word, 1).unwrap(); // Two data bytes.
    bus.write(spi + 0x110, Width::Word, 0x02).unwrap();
    bus.write(spi + 0x48, Width::Word, 0xff).unwrap();
    bus.write(spi + 0x50, Width::Half, 0x7201).unwrap(); // Wrap the page.
    assert_eq!(bus.read(flash::BASE + 0xff, Width::Byte).unwrap(), 1);
    assert_eq!(bus.read(flash::BASE, Width::Byte).unwrap(), 0x22);
    assert_eq!(bus.fetch(flash::BASE).unwrap(), 0x2022);
    let programmed = calc.engine.save_state().unwrap();
    calc.reset().unwrap();
    assert_eq!(calc.read_memory(flash::BASE, Width::Byte).unwrap(), 0x22);

    let bus = calc.engine.bus_mut();
    assert_eq!(bus.fetch(flash::BASE).unwrap(), 0x2022);
    bus.write(spi + 0x110, Width::Word, 0x06).unwrap();
    bus.write(spi + 0x100, Width::Word, 0x100).unwrap();
    bus.write(spi + 0x110, Width::Word, 0x20).unwrap(); // Erase sector zero.
    bus.write(spi + 0x48, Width::Word, 0).unwrap();
    assert_eq!(bus.fetch(flash::BASE).unwrap(), 0xffff);
    calc.engine.restore_state(&programmed).unwrap();
    assert_eq!(calc.engine.bus().fetch(flash::BASE).unwrap(), 0x2022);
}

#[test]
fn falling_key_edge_reaches_the_firmware_exti_handler() {
    let mut internal = vec![0u8; 0xe0];
    internal[..4].copy_from_slice(&0x2405_0000u32.to_le_bytes());
    internal[4..8].copy_from_slice(&(FLASH_BASE + 0xc1).to_le_bytes());
    let vector = (16 + 7) * 4; // EXTI1
    internal[vector..vector + 4].copy_from_slice(&(FLASH_BASE + 0xd1).to_le_bytes());
    internal[0xc0..0xc2].copy_from_slice(&[0x00, 0xbe]); // bkpt #0
    internal[0xd0..0xd4].copy_from_slice(&[0x01, 0x34, 0x70, 0x47]); // adds r4,#1; bx lr
    let mut calc = Calculator::boot(&Firmware {
        internal,
        ..Default::default()
    })
    .unwrap();
    let bus = calc.engine.bus_mut();
    for (address, value) in [
        (0x5802_44e0, 0b101),     // GPIOA and GPIOC clocks.
        (0x5802_0000, !(2 << 2)), // Row zero output, driven low.
        (0x5800_0408, 2 << 4),    // PC1 selects EXTI1.
        (0x5800_0004, 2),         // EXTI1 falling edge.
        (0x5800_0080, 2),         // Unmask EXTI1.
    ] {
        bus.write(address, Width::Word, value).unwrap();
    }
    calc.key(Key::new(0).unwrap(), true);
    assert_eq!(calc.read_memory(0x5800_0088, Width::Word).unwrap() & 2, 2);
    // A pending edge must become visible when firmware later enables the IRQ.
    calc.engine
        .bus_mut()
        .write(0xe000_e100, Width::Word, 1 << 7)
        .unwrap();
    for _ in 0..3 {
        calc.step().unwrap();
    }
    assert_eq!(calc.engine.cpu().registers()[4], 1);
    assert!(matches!(
        calc.status(),
        State::Paused(stm32_emulator::StopReason::Breakpoint(0))
    ));
}

#[test]
fn usb_power_drives_vbus_charger_pins_and_guest_interrupts() {
    let mut internal = vec![0u8; 0xe0];
    internal[..4].copy_from_slice(&0x2405_0000u32.to_le_bytes());
    internal[4..8].copy_from_slice(&(FLASH_BASE + 0xc1).to_le_bytes());
    let vector = (16 + 23) * 4; // EXTI9_5
    internal[vector..vector + 4].copy_from_slice(&(FLASH_BASE + 0xd1).to_le_bytes());
    internal[0xc0..0xc2].copy_from_slice(&[0x00, 0xbe]);
    internal[0xd0..0xd4].copy_from_slice(&[0x01, 0x34, 0x70, 0x47]);
    let mut calc = Calculator::boot(&Firmware {
        internal,
        ..Default::default()
    })
    .unwrap();
    let vbus = 1 << 9;
    let charger = 1 << 10;
    let pending = 0x5800_0088;
    for (address, value) in [
        (0x5802_44e0, 0b101),
        (0x5800_0410, 2 << 8), // PC10 selects EXTI10, PA9 selects EXTI9.
        (0x5800_0000, vbus | charger),
        (0x5800_0004, vbus | charger),
        (0x5800_0080, vbus),
        (0xe000_e100, 1 << 23),
    ] {
        calc.engine
            .bus_mut()
            .write(address, Width::Word, value)
            .unwrap();
    }
    let read = |calc: &Calculator, address| calc.read_memory(address, Width::Word).unwrap();
    assert_eq!(read(&calc, 0x5802_0010) & vbus, 0);
    assert_eq!(read(&calc, 0x5802_0810) & charger, charger);
    calc.set_usb_power(UsbPower::Charging);
    assert_eq!(read(&calc, 0x5802_0010) & vbus, vbus);
    assert_eq!(read(&calc, 0x5802_0810) & charger, 0);
    assert_eq!(read(&calc, pending) & (vbus | charger), vbus | charger);
    calc.step().unwrap();
    assert_eq!(calc.engine().cpu().registers()[4], 1);

    calc.engine
        .bus_mut()
        .write(pending, Width::Word, vbus | charger)
        .unwrap();
    calc.set_battery_percent(100);
    assert_eq!(read(&calc, 0x5802_0010) & vbus, vbus);
    assert_eq!(read(&calc, 0x5802_0810) & charger, charger);
    assert_eq!(read(&calc, pending) & (vbus | charger), charger);
    calc.set_usb_power(UsbPower::Disconnected);
    assert_eq!(read(&calc, 0x5802_0010) & vbus, 0);
    assert_eq!(read(&calc, pending) & vbus, vbus);
}

#[test]
fn configured_backlight_led_pwm_and_battery_are_visible_to_the_frontend() {
    let mut calc = Calculator::boot(&firmware(&[0xbe00], &[])).unwrap();
    let bus = calc.engine.bus_mut();
    for (address, value) in [
        (0x5802_44e0, 0b1010), // GPIOB and GPIOD clocks.
        (0x5802_0c00, 1 << 6),
        (0x5802_0c14, 1 << 3),
        (0x5802_0400, 2 << 8),  // PB4 in alternate function mode.
        (0x5802_0420, 2 << 16), // PB4 AF2 is TIM3 CH1.
        (0x4000_042c, 99),      // Period 100.
        (0x4000_0434, 25),
        (0x4000_0418, 6 << 4),
        (0x4000_0420, 1),
        (0x4000_0400, 1),
    ] {
        bus.write(address, Width::Word, value).unwrap();
    }
    assert!(calc.backlight());
    assert_eq!(calc.backlight_fraction(), 1.0);
    assert_eq!(calc.exam_led(), [0.25, 0.0, 0.0]);
    let read_adc = |calc: &Calculator| calc.read_memory(0x4002_2040, Width::Word).unwrap();
    assert_eq!(read_adc(&calc), 0); // channel 0 is not the battery
    let bus = calc.engine.bus_mut();
    bus.write(0x4002_2030, Width::Word, 9 << 6).unwrap(); // SQR1: channel 9 (PB0)
    let original = read_adc(&calc);
    calc.set_battery_percent(100);
    assert!(read_adc(&calc) > original);
    calc.set_battery_percent(0);
    assert!(read_adc(&calc) < original);
}

#[test]
fn battery_adc_keeps_set_only_control_bits_across_conversions() {
    let mut calc = Calculator::boot(&firmware(&[0xbe00], &[])).unwrap();
    calc.set_battery_percent(100);
    let bus = calc.engine.bus_mut();
    let (isr, cr, sqr1, dr) = (0x4002_2000, 0x4002_2008, 0x4002_2030, 0x4002_2040);
    bus.write(cr, Width::Word, 1 << 28).unwrap(); // ADVREGEN
    bus.write(sqr1, Width::Word, 9 << 6).unwrap(); // channel 9, the battery
    bus.write(cr, Width::Word, (1 << 28) | 1).unwrap(); // ADEN
    for _ in 0..3 {
        // Register helpers clear the set-only bits before setting ADSTART.
        bus.write(isr, Width::Word, 0x1c).unwrap();
        let control = bus.read(cr, Width::Word).unwrap() & 0x7fff_ffc0;
        bus.write(cr, Width::Word, control | 4).unwrap();
        assert_eq!(bus.read(cr, Width::Word).unwrap() & 5, 1); // enabled, idle
        assert_eq!(bus.read(isr, Width::Word).unwrap() & 4, 4); // EOC
        // 4.205 V (100%) through the 2:1 divider against 2.5 V, 16 bits.
        assert_eq!(bus.read(dr, Width::Word).unwrap(), 55_120);
    }
    bus.write(cr, Width::Word, (1 << 28) | 2).unwrap(); // ADDIS
    assert_eq!(bus.read(cr, Width::Word).unwrap() & 3, 0);
}

#[test]
fn backlight_pulse_continues_after_restoring_the_session() {
    let mut calc = Calculator::boot(&firmware(&[0xe7fe], &[])).unwrap();
    let bus = calc.engine.bus_mut();
    bus.write(0x5802_44e0, Width::Word, 8).unwrap(); // GPIOD clock.
    bus.write(0x5802_0c00, Width::Word, 1 << 6).unwrap();
    bus.write(0x5802_0c18, Width::Word, 8).unwrap();
    for _ in 0..2_000 {
        calc.step().unwrap();
    }
    calc.engine
        .bus_mut()
        .write(0x5802_0c18, Width::Word, 8 << 16)
        .unwrap();
    assert_eq!(calc.backlight_fraction(), 1.0);
    for _ in 0..64 {
        calc.step().unwrap();
    }
    let mut calc = Calculator::load_session(&calc.save_session().unwrap()).unwrap();
    calc.engine
        .bus_mut()
        .write(0x5802_0c18, Width::Word, 8)
        .unwrap();
    assert_eq!(calc.backlight_fraction(), 15.0 / 16.0);
    calc.hardware_reset(BootMode::Normal).unwrap();
    assert_eq!(calc.backlight_fraction(), 0.0);
}

#[test]
fn dfuse_source_boots_without_an_internal_image_and_keeps_unaddressed_external_bytes() {
    let program = firmware(&[0x2025, 0xbe00], &[]).internal; // MOVS R0, #37; BKPT.
    let dfu = crate::dfuse::fixture(&[
        &[(FLASH_BASE, &program)],
        &[
            (flash::BASE + 1, &[0xbb]),
            (flash::BASE + flash::SLOT_SIZE as u32 + 2, &[0xcc]),
        ],
    ]);
    let images = Firmware {
        slot_a: vec![0x11, 0x22, 0x33],
        slot_b: vec![0x44, 0x55, 0x66],
        dfuse: dfu,
        ..Firmware::default()
    };
    let mut calc = Calculator::boot(&images).unwrap();
    for (offset, value) in [(0, 0x11), (1, 0xbb), (2, 0x33), (3, 0xff)] {
        assert_eq!(
            calc.read_memory(flash::BASE + offset, Width::Byte).unwrap(),
            value
        );
    }
    let slot_b = flash::BASE + flash::SLOT_SIZE as u32;
    for (offset, value) in [(0, 0x44), (1, 0x55), (2, 0xcc)] {
        assert_eq!(
            calc.read_memory(slot_b + offset, Width::Byte).unwrap(),
            value
        );
    }
    assert_eq!(
        calc.read_memory(FLASH_BASE + program.len() as u32, Width::Word)
            .unwrap(),
        u32::MAX
    );
    calc.set_speed(0);
    calc.run(Some(2)).unwrap();
    while calc.tick().is_some() {}
    assert_eq!(calc.engine.cpu().registers()[0], 37);
    let restored = Calculator::load_session(&calc.save_session().unwrap()).unwrap();
    assert_eq!(
        restored.read_memory(flash::BASE + 1, Width::Byte).unwrap(),
        0xbb
    );
}

#[test]
fn dfuse_source_applies_after_the_sector3_dump_and_over_an_internal_image() {
    let mut images = firmware(&[0x2001, 0xbe00], &[]);
    images.sector3 = vec![0xff; SECTOR3_SIZE];
    images.sector3[0x1fa00..0x1fa04].copy_from_slice(&(!425u32).to_le_bytes());
    images.sector3[0x1fc00..0x1fc08].copy_from_slice(&[9; 8]);
    images.dfuse = crate::dfuse::fixture(&[&[
        (FLASH_BASE + 8, &[0x2a, 0x20]),
        (PCB_REVISION + 0x1fe, &[1, 2, 3, 4]),
    ]]);
    let calc = Calculator::boot(&images).unwrap();
    assert_eq!(
        calc.read_memory(FLASH_BASE + 8, Width::Half).unwrap(),
        0x202a
    );
    assert_eq!(
        calc.read_memory(PCB_REVISION + 0x1fc, Width::Word).unwrap(),
        0x0201_ffff
    );
    assert_eq!(
        calc.read_memory(PCB_REVISION + 0x200, Width::Word).unwrap(),
        0x0909_0403
    );
    assert_eq!(calc.pcb_revision(), Some(425));
    assert_eq!(calc.keyboard_revision(), KeyboardRevision::Revised);
}

#[test]
fn dfuse_source_rejects_missing_vectors_and_invalid_elements() {
    for elements in [
        &[(0x0807_fc00u32, &[1u8, 2][..])][..],
        &[(FLASH_BASE, &[0u8; 8][..]), (0x2400_0000, &[1][..])],
        &[(FLASH_BASE, &[0u8; 8][..]), (FLASH_BASE + 4, &[1][..])],
    ] {
        let images = Firmware {
            dfuse: crate::dfuse::fixture(&[elements]),
            ..Firmware::default()
        };
        assert!(Calculator::boot(&images).is_err());
    }
    let mut images = firmware(&[0x2001, 0xbe00], &[]);
    images.dfuse = vec![0; 32];
    assert!(Calculator::boot(&images).is_err());
}
