//! Headless, repeatable throughput benchmark.
//!
//! The workload is defined in guest time: boot for a fixed number of guest
//! seconds, then press a key sequence on a fixed guest-time schedule while
//! measuring how much host time the emulator needs. Results therefore compare
//! across builds and machines for the same firmware and options.

use std::{
    error::Error,
    ffi::OsString,
    path::Path,
    time::{Duration, Instant},
};

use numworks::{Calculator, Firmware, Key};

const USAGE: &str = "usage: numworks --bench INTERNAL.bin|FIRMWARE.dfu [EXTERNAL.bin|-] \
[--boot SECONDS] [--setup INDEX,...] [--settle SECONDS] [--seconds SECONDS] [--keys INDEX,...] [--period MS] [--hold MS] \
[--speed MULTIPLIER] [--window MS] [--screens DIRECTORY]";

struct Options {
    internal: OsString,
    external: Option<OsString>,
    boot: f64,
    seconds: f64,
    keys: Vec<Key>,
    setup: Vec<Key>,
    settle: f64,
    period: f64,
    hold: f64,
    speed: Option<f64>,
    window: f64,
    screens: Option<std::path::PathBuf>,
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Options, Box<dyn Error>> {
    let internal = args.next().ok_or(USAGE)?;
    let mut options = Options {
        internal,
        external: None,
        boot: 3.0,
        seconds: 10.0,
        // Right then Left: moves focus back and forth, animating each time.
        keys: vec![Key::new(3).unwrap(), Key::new(0).unwrap()],
        setup: Vec::new(),
        settle: 2.0,
        // Long enough for firmware debouncing, like the desktop frontend.
        period: 400.0,
        hold: 150.0,
        speed: None,
        window: 250.0,
        screens: None,
    };
    while let Some(arg) = args.next() {
        let mut value = || -> Result<String, Box<dyn Error>> {
            Ok(args
                .next()
                .ok_or_else(|| format!("{} needs a value\n{USAGE}", arg.to_string_lossy()))?
                .to_string_lossy()
                .into_owned())
        };
        match arg.to_str() {
            Some("--boot") => options.boot = value()?.parse()?,
            Some("--seconds") => options.seconds = value()?.parse()?,
            Some("--period") => options.period = value()?.parse()?,
            Some("--hold") => options.hold = value()?.parse()?,
            Some("--window") => options.window = value()?.parse()?,
            Some("--screens") => options.screens = Some(value()?.into()),
            Some("--speed") => options.speed = Some(value()?.parse()?),
            Some("--keys") => options.keys = keys(&value()?)?,
            Some("--setup") => options.setup = keys(&value()?)?,
            Some("--settle") => options.settle = value()?.parse()?,
            Some(flag) if flag.starts_with("--") => {
                return Err(format!("unknown option {flag}\n{USAGE}").into());
            }
            _ if options.external.is_none() => options.external = Some(arg),
            _ => return Err(USAGE.into()),
        }
    }
    if !(options.seconds > 0.0
        && options.window > 0.0
        && options.boot >= 0.0
        && options.settle >= 0.0)
    {
        return Err(
            "--seconds and --window must be positive, --boot and --settle non-negative".into(),
        );
    }
    if !(options.period > 0.0 && options.hold < options.period) {
        return Err("--period must be positive and longer than --hold".into());
    }
    Ok(options)
}

fn keys(list: &str) -> Result<Vec<Key>, Box<dyn Error>> {
    list.split(',')
        .filter(|key| !key.trim().is_empty())
        .map(|key| {
            let index = key.trim().parse::<u8>()?;
            Key::new(index).ok_or_else(|| format!("invalid key index {index}").into())
        })
        .collect()
}

/// One measurement window.
struct Window {
    host: f64,
    guest: f64,
    instructions: u64,
}

impl Window {
    fn speed(&self) -> f64 {
        self.guest / self.host
    }
}

pub fn run(args: impl Iterator<Item = OsString>) -> Result<(), Box<dyn Error>> {
    let options = parse(args)?;
    let mut images = Firmware::default();
    crate::read_internal(Path::new(&options.internal), &mut images)?;
    if let Some(external) = options.external.as_ref().filter(|path| *path != "-") {
        images.slot_a = crate::read_image(Path::new(external), 8 * 1024 * 1024)?;
    }
    let mut calc = Calculator::boot(&images)?;
    match options.speed {
        Some(speed) => calc.set_virtual_speed(speed)?,
        None => calc.set_speed(0),
    }
    let board_hz = f64::from(calc.engine().clock_hz());
    let ticks = |seconds: f64| (seconds * board_hz) as u64;
    calc.run(None)?;

    let boot_start = Instant::now();
    advance(&mut calc, ticks(options.boot))?;
    // Each setup key is one press of the measurement schedule's shape.
    for &key in &options.setup {
        calc.key(key, true);
        advance(&mut calc, ticks(options.hold / 1000.0))?;
        calc.key(key, false);
        advance(&mut calc, ticks((options.period - options.hold) / 1000.0))?;
    }
    advance(&mut calc, ticks(options.settle))?;
    let boot_host = boot_start.elapsed().as_secs_f64();
    let core_mhz = calc.core_clock_hz().map_or(0.0, |hz| f64::from(hz) / 1e6);
    println!(
        "boot and setup: {:.2} guest s in {boot_host:.2} host s | core clock {core_mhz:.0} MHz",
        calc.cycles() as f64 / board_hz
    );

    screenshot(&calc, &options, 0, "boot")?;
    let origin = calc.cycles();
    let end = origin + ticks(options.seconds);
    let window_ticks = ticks(options.window / 1000.0).max(1);
    let mut schedule = Schedule::new(&options, origin, ticks);
    let mut windows = Vec::new();
    let measure_start = Instant::now();
    let first_instructions = calc.engine().executed();
    while calc.cycles() < end {
        let start = (Instant::now(), calc.cycles(), calc.engine().executed());
        let window_end = (start.1 + window_ticks).min(end);
        while calc.cycles() < window_end {
            schedule.apply(&mut calc);
            let until = schedule.next_edge(calc.cycles()).min(window_end);
            advance_to(&mut calc, until)?;
        }
        let host = start.0.elapsed().as_secs_f64();
        if windows.len() < 8 {
            screenshot(&calc, &options, windows.len() + 1, "window")?;
        }
        windows.push(Window {
            host,
            guest: (calc.cycles() - start.1) as f64 / board_hz,
            instructions: executed_since(&calc, start.2),
        });
    }
    let host = measure_start.elapsed().as_secs_f64();
    let guest = (calc.cycles() - origin) as f64 / board_hz;
    let instructions = executed_since(&calc, first_instructions);
    let core_hz = calc.core_clock_hz().map_or(1.0, f64::from);
    println!(
        "measured: {guest:.2} guest s in {host:.2} host s | speed x{:.3} | {:.1} M instr/s | {:.2} instructions per core cycle | {} key presses",
        guest / host,
        instructions as f64 / host / 1e6,
        instructions as f64 / (guest * core_hz),
        schedule.presses,
    );
    report("windows", &windows, options.window);
    println!(
        "final state: {} | PC={:#010x}",
        calc.status(),
        calc.engine().cpu().pc()
    );
    Ok(())
}

/// Save the LCD as a PNG when `--screens` was given.
fn screenshot(
    calc: &Calculator,
    options: &Options,
    number: usize,
    label: &str,
) -> Result<(), Box<dyn Error>> {
    let Some(directory) = &options.screens else {
        return Ok(());
    };
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        std::fs::create_dir_all(directory)?;
        crate::diagnostics::snapshot(calc, directory, number, label)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = (calc, number, label);
        Err(format!("--screens is unsupported here: {}", directory.display()).into())
    }
}

fn report(label: &str, windows: &[Window], window_ms: f64) {
    if windows.is_empty() {
        println!("{label}: none");
        return;
    }
    let mut speeds: Vec<f64> = windows.iter().map(Window::speed).collect();
    speeds.sort_by(f64::total_cmp);
    let at = |fraction: f64| speeds[((speeds.len() - 1) as f64 * fraction).round() as usize];
    let host: f64 = windows.iter().map(|w| w.host).sum();
    let instructions: u64 = windows.iter().map(|w| w.instructions).sum();
    println!(
        "{label} ({} x {window_ms} guest ms): speed min x{:.3} p10 x{:.3} median x{:.3} p90 x{:.3} max x{:.3} | {:.1} M instr/s",
        windows.len(),
        speeds[0],
        at(0.1),
        at(0.5),
        at(0.9),
        speeds[speeds.len() - 1],
        instructions as f64 / host / 1e6,
    );
}

/// Key presses at fixed guest times: each key in turn is held for `hold`
/// milliseconds, one press every `period` milliseconds.
struct Schedule {
    keys: Vec<Key>,
    origin: u64,
    period: u64,
    hold: u64,
    held: Option<Key>,
    presses: u64,
}

impl Schedule {
    fn new(options: &Options, origin: u64, ticks: impl Fn(f64) -> u64) -> Self {
        // `hold < period` is checked when parsing.
        Self {
            keys: options.keys.clone(),
            origin,
            period: ticks(options.period / 1000.0).max(1),
            hold: ticks(options.hold / 1000.0),
            held: None,
            presses: 0,
        }
    }

    /// Press or release keys due at the current guest time.
    fn apply(&mut self, calc: &mut Calculator) {
        if self.keys.is_empty() {
            return;
        }
        let elapsed = calc.cycles() - self.origin;
        let slot = elapsed / self.period;
        let pressed = elapsed % self.period < self.hold;
        let key = self.keys[(slot % self.keys.len() as u64) as usize];
        let wanted = pressed.then_some(key);
        if wanted != self.held {
            if let Some(old) = self.held.take() {
                calc.key(old, false);
            }
            if let Some(new) = wanted {
                calc.key(new, true);
                self.presses += 1;
            }
            self.held = wanted;
        }
    }

    /// The guest time of the next press or release after `now`. Edges are
    /// applied at the first batch boundary after they fall due, as a
    /// frontend would apply them.
    fn next_edge(&self, now: u64) -> u64 {
        if self.keys.is_empty() {
            return u64::MAX;
        }
        let elapsed = now - self.origin;
        let start = self.origin + elapsed / self.period * self.period;
        if elapsed % self.period < self.hold {
            start + self.hold
        } else {
            start + self.period
        }
    }
}

fn executed_since(calc: &Calculator, start: u64) -> u64 {
    let executed = calc.engine().executed();
    executed.checked_sub(start).unwrap_or(executed)
}

fn advance(calc: &mut Calculator, ticks: u64) -> Result<(), Box<dyn Error>> {
    let target = calc.cycles() + ticks;
    advance_to(calc, target)
}

/// Run until the guest clock reaches `target`, sleeping as a frontend would
/// when the speed is limited.
fn advance_to(calc: &mut Calculator, target: u64) -> Result<(), Box<dyn Error>> {
    while calc.cycles() < target {
        match calc.tick() {
            Some(delay) if delay.is_zero() => {}
            Some(delay) => std::thread::sleep(delay.min(Duration::from_millis(2))),
            None => {
                return Err(format!("emulation stopped: {}", calc.status()).into());
            }
        }
    }
    Ok(())
}
