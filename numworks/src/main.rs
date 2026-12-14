mod bench;
#[cfg(any(target_os = "windows", target_os = "linux"))]
mod capture;
#[cfg(any(target_os = "windows", target_os = "linux"))]
mod desktop;
#[cfg(any(target_os = "windows", target_os = "linux"))]
mod desktop_host;
#[cfg(any(target_os = "windows", target_os = "linux"))]
mod desktop_runner;
#[cfg(any(target_os = "windows", target_os = "linux"))]
mod diagnostics;
mod gdb;
#[cfg(any(target_os = "windows", target_os = "linux"))]
mod host_process;
#[cfg(any(target_os = "windows", target_os = "linux"))]
mod local_usb;
#[cfg(any(target_os = "windows", target_os = "linux"))]
mod projects;
#[cfg(any(target_os = "windows", target_os = "linux"))]
mod updates;
mod usb_ip;

#[cfg(any(target_os = "windows", target_os = "linux"))]
use numworks::SWITCH_DWELL;

use std::{error::Error, fs::File, io::Read, path::Path};

use numworks::{Calculator, Firmware, UsbControl};

fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let first = args.next();
    if first.as_deref().is_some_and(|arg| arg == "--n120-version") {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    if first
        .as_deref()
        .is_some_and(|arg| arg == "--apply-n120-update")
    {
        return updates::apply(args);
    }
    if first.as_deref().is_some_and(|arg| arg == "--bench") {
        return bench::run(args);
    }
    if first.as_deref().is_some_and(|arg| arg == "--gdb-serve") {
        return gdb::serve(args);
    }
    if first.as_deref().is_some_and(|arg| arg == "--usbip-serve") {
        let internal = args
            .next()
            .ok_or("usage: numworks --usbip-serve INTERNAL.bin EXTERNAL.bin [PORT]")?;
        let external = args
            .next()
            .ok_or("usage: numworks --usbip-serve INTERNAL.bin EXTERNAL.bin [PORT]")?;
        let port = args
            .next()
            .map(|value| value.to_string_lossy().parse())
            .transpose()?
            .unwrap_or(3240);
        if args.next().is_some() {
            return Err("usage: numworks --usbip-serve INTERNAL.bin EXTERNAL.bin [PORT]".into());
        }
        let mut images = Firmware {
            slot_a: read_image(Path::new(&external), 8 * 1024 * 1024)?,
            keyboard_revision: match std::env::var("N120_USBIP_KEYBOARD").as_deref() {
                Ok("auto") | Err(std::env::VarError::NotPresent) => {
                    numworks::KeyboardRevision::Auto
                }
                Ok("original") => numworks::KeyboardRevision::Original,
                Ok("revised") => numworks::KeyboardRevision::Revised,
                _ => return Err("N120_USBIP_KEYBOARD must be auto, original, or revised".into()),
            },
            ..Firmware::default()
        };
        read_internal(Path::new(&internal), &mut images)?;
        let mut calc = Calculator::boot(&images)?;
        let mut server = usb_ip::UsbIp::start(port)?;
        match std::env::var("N120_USBIP_SPEED").as_deref() {
            Ok("unlimited") | Err(std::env::VarError::NotPresent) => calc.set_speed(0),
            Ok(speed) => calc.set_virtual_speed(speed.parse()?)?,
            Err(error) => return Err(error.clone().into()),
        }
        calc.run(None)?;
        println!("USB/IP listening on {} (bus 1-1)", server.address);
        let keys = std::env::var("N120_USBIP_KEYS").unwrap_or_default();
        let mut keys = keys
            .split_whitespace()
            .map(|key| {
                key.parse::<u8>()
                    .ok()
                    .and_then(numworks::Key::new)
                    .ok_or("invalid key in N120_USBIP_KEYS")
            })
            .collect::<Result<std::collections::VecDeque<_>, _>>()?;
        let snapshot = std::env::var_os("N120_USBIP_SNAPSHOT");
        let started = std::time::Instant::now();
        let (mut next_key, mut held, mut next_snapshot) = (1.0, None, 1.0);
        let mut previous = (false, None);
        loop {
            let elapsed = started.elapsed().as_secs_f64();
            if let Some(key) = held.filter(|_| elapsed >= next_key - 0.8) {
                calc.key(key, false);
                held = None;
            }
            if elapsed >= next_key {
                if let Some(key) = keys.pop_front() {
                    if key.index() != 7 {
                        calc.key(key, true);
                        held = Some(key);
                    }
                }
                next_key += 1.0;
            }
            #[cfg(any(target_os = "windows", target_os = "linux"))]
            if let Some(path) = snapshot.as_ref().filter(|_| elapsed >= next_snapshot) {
                let mut pixels = Vec::new();
                if calc.frame(None, &mut pixels).is_some() {
                    capture::save_lcd_png(Path::new(path), &pixels)?;
                }
                next_snapshot += 1.0;
            }
            server.service(&mut calc);
            if let Some(delay) = calc.tick() {
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
            } else {
                return Err(format!("emulation stopped: {}", calc.status()).into());
            }
            let status = server.status();
            if status != previous {
                if let Some(error) = &status.1 {
                    eprintln!("USB/IP: {error}");
                }
                previous = status;
            }
        }
    }
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    if first.as_deref().is_some_and(|arg| arg == "--exercise") {
        return diagnostics::exercise(args);
    }
    let usb_probe = first.as_deref().is_some_and(|arg| arg == "--usb-probe");
    if usb_probe || first.as_deref().is_some_and(|arg| arg == "--probe") {
        let internal = args
            .next()
            .ok_or("usage: numworks --probe INTERNAL.bin|FIRMWARE.dfu [EXTERNAL.bin|-]")?;
        let mut external = args.next();
        let mut limit = args.next();
        if args.next().is_some() {
            return Err(
                "usage: numworks --probe INTERNAL.bin|FIRMWARE.dfu [EXTERNAL.bin|-] [INSTRUCTIONS]"
                    .into(),
            );
        }
        // A DfuSe file usually supplies the external Flash, so allow omitting
        // it: a lone number that names no file is the instruction limit.
        if limit.is_none()
            && external.as_ref().is_some_and(|value| {
                value.to_string_lossy().parse::<u64>().is_ok() && !Path::new(value).exists()
            })
        {
            limit = external.take();
        }
        let limit = limit
            .map(|value| value.to_string_lossy().parse())
            .transpose()?
            .unwrap_or(5_000_000);
        let mut images = Firmware::default();
        read_internal(Path::new(&internal), &mut images)?;
        if let Some(external) = external.filter(|path| path != "-") {
            images.slot_a = read_image(Path::new(&external), 8 * 1024 * 1024)?;
        }
        let mut calc = Calculator::boot(&images)?;
        calc.set_speed(0);
        if usb_probe {
            return probe_usb(&mut calc, limit);
        }
        calc.run(Some(limit))?;
        while calc.tick().is_some() {}
        #[cfg(feature = "performance-profile")]
        print!("{}", stm32_emulator::perf::report());
        println!(
            "{} | PC={:#010x} | instructions={} | LCD writes={}",
            calc.status(),
            calc.engine().cpu().pc(),
            calc.engine().executed(),
            calc.pixel_writes()
        );
        let cpu = calc.engine().cpu();
        let registers = cpu.registers();
        println!(
            "R0={:#010x} R1={:#010x} R2={:#010x} R3={:#010x} SP={:#010x} LR={:#010x} xPSR={:#010x}",
            registers[0],
            registers[1],
            registers[2],
            registers[3],
            registers[13],
            registers[14],
            cpu.xpsr(),
        );
        if let Some(error) = calc.engine().lock_up() {
            return Err(error.to_string().into());
        }
        if matches!(calc.status(), stm32_emulator::State::Faulted(_)) {
            return Err("firmware execution faulted".into());
        }
        match std::env::var("N120_PROBE_TRACE_STEPS") {
            Ok(value) => trace_steps(&mut calc, value.parse()?)?,
            Err(std::env::VarError::NotPresent) => {}
            Err(error) => return Err(error.into()),
        }
        return Ok(());
    }
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        if first.as_deref().is_some_and(|arg| arg == "--window-smoke") {
            let internal = args.next().map(std::path::PathBuf::from);
            let external = args.next().map(std::path::PathBuf::from);
            if args.next().is_some() {
                return Err("usage: numworks --window-smoke [INTERNAL.bin [EXTERNAL.bin]]".into());
            }
            return desktop::open(internal, external, true);
        }
        let external = args.next().map(std::path::PathBuf::from);
        if args.next().is_some() {
            return Err("usage: numworks [INTERNAL.bin|FIRMWARE.dfu [EXTERNAL.bin]]".into());
        }
        desktop::open(first.map(std::path::PathBuf::from), external, false)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        Err("desktop frontend requires Windows or Linux; use --probe for headless execution".into())
    }
}

fn trace_steps(calc: &mut Calculator, steps: u64) -> Result<(), Box<dyn Error>> {
    for _ in 0..steps {
        let cpu = calc.engine().cpu();
        let pc = cpu.pc();
        let opcode = calc.engine().bus().fetch(pc)?;
        let [r0, r1, r2, r3, r4, r5, r6, r7, _, _, _, _, _, sp, lr, _] = cpu.registers();
        let psr = cpu.xpsr();
        println!(
            "cycle={} PC={pc:08x} opcode={opcode:04x} exception={} xPSR={psr:08x} SP={sp:08x} LR={lr:08x} R0-R7={r0:08x},{r1:08x},{r2:08x},{r3:08x},{r4:08x},{r5:08x},{r6:08x},{r7:08x}",
            calc.cycles(),
            psr & 0x1ff,
        );
        calc.step()?;
        if let Some(error) = calc.engine().lock_up() {
            return Err(error.to_string().into());
        }
        if let stm32_emulator::State::Faulted(error) = calc.status() {
            return Err(error.to_string().into());
        }
    }
    Ok(())
}

fn probe_usb(calc: &mut Calculator, limit: u64) -> Result<(), Box<dyn Error>> {
    calc.usb_host_attach();
    calc.run(Some(limit))?;
    let descriptor = probe_control(calc, [0x80, 6, 0, 1, 0, 0, 18, 0])?;
    if descriptor.len() != 18 || descriptor[..2] != [18, 1] {
        return Err(format!("invalid device descriptor from guest: {descriptor:02x?}").into());
    }
    println!("Firmware USB device descriptor {descriptor:02x?}");
    if std::env::var_os("N120_USB_PROBE_SEQUENCE").is_some() {
        let header = probe_control(calc, [0x80, 6, 0, 2, 0, 0, 9, 0])?;
        if header.len() != 9 || header[..2] != [9, 2] {
            return Err(format!("invalid firmware configuration descriptor: {header:02x?}").into());
        }
        let config = probe_control(calc, [0x80, 6, 0, 2, 0, 0, header[2], header[3]])?;
        println!("Firmware USB configuration descriptor {config:02x?}");
        probe_control(calc, [0, 5, 1, 0, 0, 0, 0, 0])?;
        println!("Firmware completed SET_ADDRESS");
    }
    Ok(())
}

fn probe_control(calc: &mut Calculator, setup: [u8; 8]) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut request = UsbControl::new(setup, Vec::new())?;
    loop {
        if let std::task::Poll::Ready(result) = request.poll(calc) {
            return Ok(result?);
        }
        if calc.tick().is_none() {
            let read = |offset| {
                calc.read_memory(0x4004_0000u32 + offset, stm32_emulator::Width::Word)
                    .unwrap_or(0)
            };
            return Err(format!(
                "firmware USB setup {setup:02x?} incomplete at {} at PC {:#010x} ({}). GINTSTS={:#010x} GINTMSK={:#010x} DCTL={:#010x} DIEPCTL0={:#010x} DIEPINT0={:#010x} DOEPCTL0={:#010x} DOEPTSIZ0={:#010x}",
                request.stage(), calc.engine().cpu().pc(), calc.status(), read(0x14), read(0x18), read(0x804), read(0x900), read(0x908), read(0xb00), read(0xb10)
            ).into());
        }
    }
}

/// Read the internal Flash source. A DfuSe file, recognised by its signature,
/// becomes the firmware's DfuSe overlay; any other file is the 512 KiB image.
fn read_internal(path: &Path, images: &mut Firmware) -> Result<(), Box<dyn Error>> {
    let data = read_image(path, 16 * 1024 * 1024)?;
    if data.starts_with(b"DfuSe") {
        images.internal = Vec::new();
        images.dfuse = data;
    } else if data.len() > 512 * 1024 {
        return Err(format!(
            "{} must be between 1 and {} bytes",
            path.display(),
            512 * 1024
        )
        .into());
    } else {
        images.internal = data;
        images.dfuse = Vec::new();
    }
    Ok(())
}

fn read_image(path: &Path, max: usize) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut data = Vec::new();
    File::open(path)?
        .take(max as u64 + 1)
        .read_to_end(&mut data)?;
    if data.len() > max || data.is_empty() {
        return Err(format!("{} must be between 1 and {max} bytes", path.display()).into());
    }
    Ok(data)
}
