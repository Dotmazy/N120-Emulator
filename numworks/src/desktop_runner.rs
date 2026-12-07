use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use numworks::Calculator;
#[cfg(target_os = "windows")]
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, SetThreadInformation, THREAD_POWER_THROTTLING_CURRENT_VERSION,
    THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE, ThreadPowerThrottling,
};

use crate::{gdb::Gdb, usb_ip::UsbIp};

#[derive(Default)]
pub(crate) struct Machine {
    pub calc: Option<Calculator>,
    pub usb_ip: Option<UsbIp>,
    pub gdb: Option<Gdb>,
    pub execution: Duration,
    pub usb_service: Duration,
    pub wait_requested: Duration,
    pub wait_actual: Duration,
    pub ui_wait: Duration,
    pub ui_lock_held: Duration,
    pub worker_lock_wait: Duration,
    pub generation: u64,
}

#[derive(Default)]
struct Shared {
    machine: Mutex<Machine>,
    ui_waiting: AtomicBool,
    stop: AtomicBool,
    wait_requested: AtomicU64,
    wait_actual: AtomicU64,
    worker_ui_park: AtomicU64,
}

pub(crate) struct Runner {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl Runner {
    pub fn start(machine: Machine, benchmark: bool) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            machine: Mutex::new(machine),
            ..Shared::default()
        });
        let worker_state = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("n120-emulation".into())
            .spawn(move || {
                #[cfg(target_os = "windows")]
                prefer_foreground_performance(benchmark);
                worker_state.run(benchmark);
            })?;
        Ok(Self {
            shared,
            worker: Some(worker),
        })
    }

    pub fn access(&self, benchmark: bool, update: impl FnOnce(&mut Machine)) {
        let start = benchmark.then(Instant::now);
        self.shared.ui_waiting.store(true, Ordering::Release);
        {
            let mut machine = self.shared.machine.lock().unwrap();
            let locked = benchmark.then(Instant::now);
            if let (Some(start), Some(locked)) = (start, locked) {
                machine.ui_wait += locked.duration_since(start);
                machine.wait_requested +=
                    Duration::from_nanos(self.shared.wait_requested.swap(0, Ordering::Relaxed));
                machine.wait_actual +=
                    Duration::from_nanos(self.shared.wait_actual.swap(0, Ordering::Relaxed));
            }
            update(&mut machine);
            if let Some(locked) = locked {
                machine.ui_lock_held += locked.elapsed();
            }
        }
        self.shared.ui_waiting.store(false, Ordering::Release);
        self.worker.as_ref().unwrap().thread().unpark();
    }

    pub fn take_worker_ui_park(&self) -> Duration {
        Duration::from_nanos(self.shared.worker_ui_park.swap(0, Ordering::Relaxed))
    }
}

#[cfg(target_os = "windows")]
fn prefer_foreground_performance(benchmark: bool) {
    if benchmark && std::env::var_os("N120_PACE_DEFAULT_QOS").is_some() {
        return;
    }
    let profile = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    // Apply the foreground performance hint to the emulation worker. The
    // current-thread pseudo-handle requires no explicit cleanup.
    let applied = unsafe {
        SetThreadInformation(
            GetCurrentThread(),
            ThreadPowerThrottling,
            std::ptr::from_ref(&profile).cast(),
            std::mem::size_of_val(&profile) as u32,
        )
    };
    if benchmark && applied == 0 {
        eprintln!("Emulation worker QoS: {}", io::Error::last_os_error());
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        let worker = self.worker.take().unwrap();
        worker.thread().unpark();
        let _ = worker.join();
    }
}

impl Shared {
    fn run(&self, benchmark: bool) {
        while !self.stop.load(Ordering::Acquire) {
            if self.ui_waiting.load(Ordering::Acquire) {
                let start = benchmark.then(Instant::now);
                thread::park();
                if let Some(start) = start {
                    self.worker_ui_park
                        .fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                continue;
            }
            let delay = {
                let start = benchmark.then(Instant::now);
                let mut machine = self.machine.lock().unwrap();
                if let Some(start) = start {
                    machine.worker_lock_wait += start.elapsed();
                }
                machine.advance(benchmark)
            };
            match delay {
                Some(delay) if delay.is_zero() => {}
                // On Windows std::thread::sleep uses a high-resolution timer
                // when available. Cap the sleep so UI changes can take effect
                // promptly, and group sub-millisecond waits into small bursts.
                Some(delay) => {
                    let wait = delay.clamp(Duration::from_micros(150), Duration::from_millis(2));
                    let start = benchmark.then(Instant::now);
                    thread::sleep(wait);
                    if let Some(start) = start {
                        self.wait_requested
                            .fetch_add(wait.as_nanos() as u64, Ordering::Relaxed);
                        self.wait_actual
                            .fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    }
                }
                None => thread::park(),
            }
        }
        #[cfg(feature = "performance-profile")]
        if benchmark {
            eprintln!("{}", stm32_emulator::perf::report());
        }
    }
}

impl Machine {
    fn advance(&mut self, benchmark: bool) -> Option<Duration> {
        let calc = self.calc.as_mut()?;
        if let Some(gdb) = &mut self.gdb {
            gdb.service(calc);
        }
        let servicing = self.usb_ip.is_some() || self.gdb.is_some();
        let deadline = Instant::now() + Duration::from_micros(500);
        if self.generation != calc.reset_generation() {
            self.generation = calc.reset_generation();
            if let Some(server) = &mut self.usb_ip {
                server.disconnect_for_reset(calc);
            }
        }
        loop {
            if let Some(server) = &mut self.usb_ip {
                let start = benchmark.then(Instant::now);
                server.service(calc);
                if let Some(start) = start {
                    self.usb_service += start.elapsed();
                }
            }
            if !calc.engine().is_running() {
                return servicing.then_some(Duration::from_millis(2));
            }
            let start = benchmark.then(Instant::now);
            let delay = calc.tick();
            if let Some(start) = start {
                self.execution += start.elapsed();
            }
            if self.generation != calc.reset_generation() {
                self.generation = calc.reset_generation();
                if let Some(server) = &mut self.usb_ip {
                    server.disconnect_for_reset(calc);
                }
                return Some(Duration::ZERO);
            }
            if delay != Some(Duration::ZERO) || Instant::now() >= deadline {
                return if servicing {
                    Some(delay.unwrap_or(Duration::MAX).min(Duration::from_millis(2)))
                } else {
                    delay
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use numworks::{Calculator, Firmware};

    use super::*;

    /// Internal Flash whose reset handler requests a system reset at once.
    fn rebooting_firmware() -> Firmware {
        let code: [u16; 4] = [0x4801, 0x4902, 0x6001, 0xe7fe]; // AIRCR <- VECTKEY | SYSRESETREQ
        let internal = 0x2405_0000u32
            .to_le_bytes()
            .into_iter()
            .chain(0x0800_0009u32.to_le_bytes())
            .chain(code.into_iter().flat_map(u16::to_le_bytes))
            .chain(0xe000_ed0cu32.to_le_bytes())
            .chain(0x05fa_0004u32.to_le_bytes())
            .collect();
        Firmware {
            internal,
            ..Firmware::default()
        }
    }

    #[test]
    fn firmware_reboots_end_the_batch_so_the_ui_can_take_the_lock() {
        let mut calc = Calculator::boot(&rebooting_firmware()).unwrap();
        calc.set_speed(0);
        calc.run(None).unwrap();
        let mut machine = Machine {
            calc: Some(calc),
            ..Machine::default()
        };
        for expected in 1..=3 {
            let started = Instant::now();
            assert_eq!(machine.advance(false), Some(Duration::ZERO));
            assert!(started.elapsed() < Duration::from_secs(1));
            let calc = machine.calc.as_ref().unwrap();
            assert_eq!(calc.reset_generation(), expected);
            assert!(calc.engine().is_running());
        }
    }
}
