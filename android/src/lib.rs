use std::{
    ffi::{CStr, c_char},
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
    slice,
    time::{Duration, Instant},
};

use numworks::{Calculator, Firmware, HEIGHT, Key, SWITCH_DWELL, WIDTH};
use stm32_emulator::snapshot::MAX_FILE_SIZE;

struct Mobile {
    calc: Option<Calculator>,
    speed: f64,
    revision: Option<u64>,
    generation: u64,
    pixels: Vec<u16>,
    held: u64,
    pending: u64,
    release_at: [u64; 54],
    sample: Option<(Instant, u64, u64)>,
}

impl Default for Mobile {
    fn default() -> Self {
        Self {
            calc: None,
            speed: 1.0,
            revision: None,
            generation: 0,
            pixels: Vec::with_capacity(WIDTH * HEIGHT),
            held: 0,
            pending: 0,
            release_at: [0; 54],
            sample: None,
        }
    }
}

impl Mobile {
    fn install(&mut self, mut calc: Calculator) -> Result<(), &'static str> {
        calc.pause();
        calc.release_keys();
        set_speed(&mut calc, self.speed)?;
        self.generation = calc.reset_generation();
        self.calc = Some(calc);
        self.revision = None;
        self.sample = None;
        self.held = 0;
        self.pending = 0;
        Ok(())
    }

    fn advance(&mut self) -> i64 {
        let Some(calc) = &mut self.calc else {
            return -1;
        };
        let deadline = Instant::now() + Duration::from_millis(3);
        loop {
            if self.generation != calc.reset_generation() {
                self.revision = None;
                self.generation = calc.reset_generation();
                self.release_at.fill(calc.cycles());
            }
            let mut keys = self.pending;
            while keys != 0 {
                let index = keys.trailing_zeros() as usize;
                let bit = 1 << index;
                keys &= !bit;
                if calc.cycles() >= self.release_at[index] {
                    calc.key(Key::new(index as u8).unwrap(), false);
                    self.pending &= !bit;
                }
            }
            match calc.tick() {
                Some(delay) if delay.is_zero() && Instant::now() < deadline => {}
                Some(delay) => return delay.as_micros() as i64,
                None => return -1,
            }
        }
    }

    fn key(&mut self, key: Key, down: bool) {
        let Some(calc) = &mut self.calc else { return };
        if !calc.engine().is_running() {
            return;
        }
        let i = key.index() as usize;
        let bit = 1u64 << i;
        if down && self.held & bit == 0 {
            self.held |= bit;
            self.pending &= !bit;
            calc.key(key, true);
            self.release_at[i] = calc.cycles().saturating_add(SWITCH_DWELL);
        } else if !down && self.held & bit != 0 {
            self.held &= !bit;
            self.pending |= bit;
        }
    }

    fn frame(&mut self, buffer: &mut [u16]) -> i32 {
        let Some(calc) = &self.calc else { return 0 };
        let brightness = if calc.lcd_visible() {
            (calc.backlight_fraction() * 100.0).round() as i32
        } else {
            0
        };
        let Some(update) = calc.frame_region(self.revision, &mut self.pixels) else {
            return brightness;
        };
        self.revision = Some(update.revision);
        let [x, y] = update.origin;
        let [width, _] = update.size;
        for (row, pixels) in self.pixels.chunks_exact(width).enumerate() {
            let start = (y + row) * WIDTH + x;
            buffer[start..start + width].copy_from_slice(pixels);
        }
        brightness | 0x100
    }

    fn status(&mut self) -> String {
        let Some(calc) = &self.calc else {
            return String::new();
        };
        if !calc.engine().is_running() {
            self.sample = None;
            return calc.status().to_string();
        }
        let cycles = calc.cycles();
        let now = Instant::now();
        let generation = calc.reset_generation();
        let rate = self
            .sample
            .replace((now, cycles, generation))
            .filter(|(_, _, previous)| *previous == generation)
            .map_or(0.0, |(when, previous, _)| {
                cycles.saturating_sub(previous) as f64
                    / f64::from(calc.engine().clock_hz())
                    / now.duration_since(when).as_secs_f64().max(1e-6)
            });
        let target = if self.speed == 0.0 {
            "Unlimited".into()
        } else {
            format!("x{}", self.speed)
        };
        format!(
            "x{rate:.2} / {target}   |   {:.2} s guest time",
            cycles as f64 / f64::from(calc.engine().clock_hz())
        )
    }
}

fn set_speed(calc: &mut Calculator, speed: f64) -> Result<(), &'static str> {
    if speed == 0.0 {
        calc.set_speed(0);
        Ok(())
    } else {
        calc.set_virtual_speed(speed)
    }
}

fn save(calc: &Calculator, path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let bytes = calc.save_session()?;
    let temp = path.with_extension("tmp");
    let result = (|| {
        let mut file = File::create(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    Ok(result?)
}

const MESSAGE_SIZE: usize = 512;

// The C adapter supplies writable buffers of MESSAGE_SIZE bytes and byte
// arrays of the given length. Each handle is owned by one Android worker.
fn message(out: *mut c_char, value: &str) {
    let bytes = value.as_bytes();
    let len = bytes.len().min(MESSAGE_SIZE - 1);
    // Keep messages safe for JNI's modified UTF-8 string constructor.
    let target = unsafe { slice::from_raw_parts_mut(out.cast::<u8>(), MESSAGE_SIZE) };
    for (dest, ch) in target[..len].iter_mut().zip(bytes) {
        *dest = if ch.is_ascii() && *ch != 0 { *ch } else { b'?' };
    }
    target[len] = 0;
}

fn result(out: *mut c_char, result: Result<(), impl std::fmt::Display>) {
    match result {
        Ok(()) => message(out, ""),
        Err(error) => message(out, &error.to_string()),
    }
}

unsafe fn image(data: *const u8, size: usize) -> Vec<u8> {
    if size == 0 {
        Vec::new()
    } else {
        unsafe { slice::from_raw_parts(data, size) }.to_vec()
    }
}

#[unsafe(no_mangle)]
extern "C" fn n120_create() -> *mut Mobile {
    Box::into_raw(Box::new(Mobile::default()))
}

#[unsafe(no_mangle)]
extern "C" fn n120_destroy(mobile: *mut Mobile) {
    unsafe { drop(Box::from_raw(mobile)) };
}

#[unsafe(no_mangle)]
extern "C" fn n120_boot(
    mobile: &mut Mobile,
    internal: *const u8,
    internal_len: usize,
    a: *const u8,
    a_len: usize,
    b: *const u8,
    b_len: usize,
    out: *mut c_char,
) {
    let firmware = unsafe {
        Firmware {
            internal: image(internal, internal_len),
            slot_a: image(a, a_len),
            slot_b: image(b, b_len),
            ..Firmware::default()
        }
    };
    result(
        out,
        Calculator::boot(&firmware).and_then(|calc| Ok(mobile.install(calc)?)),
    );
}

#[unsafe(no_mangle)]
extern "C" fn n120_restore(mobile: &mut Mobile, data: *const u8, size: usize, out: *mut c_char) {
    let bytes = if size == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(data, size) }
    };
    result(
        out,
        Calculator::load_session(bytes).and_then(|calc| Ok(mobile.install(calc)?)),
    );
}

#[unsafe(no_mangle)]
extern "C" fn n120_checkpoint(
    mobile: &mut Mobile,
    path: *const c_char,
    read: bool,
    out: *mut c_char,
) {
    let mut operation = || -> Result<(), Box<dyn std::error::Error>> {
        let path = Path::new(unsafe { CStr::from_ptr(path) }.to_str()?);
        if read {
            let mut bytes = Vec::new();
            File::open(path)?
                .take(MAX_FILE_SIZE as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > MAX_FILE_SIZE {
                return Err(
                    io::Error::new(io::ErrorKind::InvalidData, "session is too large").into(),
                );
            }
            mobile.install(Calculator::load_session(&bytes)?)?;
        } else if let Some(calc) = &mobile.calc {
            save(calc, path)?;
        }
        Ok(())
    };
    result(out, operation());
}

#[unsafe(no_mangle)]
extern "C" fn n120_run(mobile: &mut Mobile, run: bool, out: *mut c_char) {
    let mut operation = || {
        mobile.sample = None;
        let calc = mobile.calc.as_mut().ok_or("Load firmware first")?;
        if run && !calc.engine().is_running() {
            calc.run(None)?;
        } else if !run {
            calc.pause();
            calc.release_keys();
            mobile.held = 0;
            mobile.pending = 0;
        }
        Ok::<(), &'static str>(())
    };
    result(out, operation());
}

#[unsafe(no_mangle)]
extern "C" fn n120_reset(mobile: &mut Mobile, out: *mut c_char) {
    let mut operation = || -> Result<(), Box<dyn std::error::Error>> {
        let calc = mobile.calc.as_mut().ok_or("Load firmware first")?;
        calc.hardware_reset(calc.boot_mode())?;
        mobile.sample = None;
        mobile.revision = None;
        mobile.held = 0;
        mobile.pending = 0;
        Ok(())
    };
    result(out, operation());
}

#[unsafe(no_mangle)]
extern "C" fn n120_speed(mobile: &mut Mobile, speed: f64) {
    mobile.speed = speed;
    mobile.sample = None;
    if let Some(calc) = &mut mobile.calc {
        let _ = set_speed(calc, speed);
    }
}

#[unsafe(no_mangle)]
extern "C" fn n120_tick(mobile: &mut Mobile) -> i64 {
    mobile.advance()
}

#[unsafe(no_mangle)]
extern "C" fn n120_frame(mobile: &mut Mobile, pixels: *mut u16, len: usize) -> i32 {
    if len != WIDTH * HEIGHT || pixels.is_null() || !pixels.is_aligned() {
        return 0;
    }
    mobile.frame(unsafe { slice::from_raw_parts_mut(pixels, len) })
}

#[unsafe(no_mangle)]
extern "C" fn n120_hit_key(x: f32, y: f32) -> i32 {
    Key::from_artwork(x, y).map_or(-1, |key| i32::from(key.index()))
}

#[unsafe(no_mangle)]
extern "C" fn n120_key(mobile: &mut Mobile, index: i32, down: bool) {
    if let Some(key) = u8::try_from(index).ok().and_then(Key::new) {
        mobile.key(key, down);
    }
}

#[unsafe(no_mangle)]
extern "C" fn n120_status(mobile: &mut Mobile, out: *mut c_char) {
    message(out, &mobile.status());
}

#[unsafe(no_mangle)]
extern "C" fn n120_running(mobile: &Mobile) -> bool {
    mobile
        .calc
        .as_ref()
        .is_some_and(|calc| calc.engine().is_running())
}
