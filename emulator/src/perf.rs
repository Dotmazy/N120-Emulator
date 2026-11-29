//! Optional host-time sampling of the interpreter and memory/device callbacks.

#[derive(Clone, Copy, Debug)]
pub enum Area {
    Step,
    Interrupts,
    Fetch,
    Decode,
    Execute,
    Memory,
    Device,
    Timer,
    Lcd,
}

#[cfg(feature = "performance-profile")]
mod sampling {
    use super::Area;
    use std::{
        cell::RefCell,
        time::{Duration, Instant},
    };

    const AREAS: [Area; 9] = [
        Area::Step,
        Area::Interrupts,
        Area::Fetch,
        Area::Decode,
        Area::Execute,
        Area::Memory,
        Area::Device,
        Area::Timer,
        Area::Lcd,
    ];
    // An odd prime avoids regularly sampling the same instruction in short loops.
    const PERIOD: u64 = 997;

    struct Samples {
        steps: u64,
        active: bool,
        totals: [(u64, Duration); AREAS.len()],
    }

    thread_local! {
        static SAMPLES: RefCell<Samples> = const {
            RefCell::new(Samples { steps: 0, active: false, totals: [(0, Duration::ZERO); AREAS.len()] })
        };
    }

    pub struct Scope(Option<(Area, Instant)>);

    pub fn instruction() -> Scope {
        SAMPLES.with_borrow_mut(|samples| {
            samples.steps += 1;
            samples.active = samples.steps.is_multiple_of(PERIOD);
        });
        scope(Area::Step)
    }

    pub fn scope(area: Area) -> Scope {
        let active = SAMPLES.with_borrow(|samples| samples.active);
        Scope(active.then(|| (area, Instant::now())))
    }

    impl Drop for Scope {
        fn drop(&mut self) {
            if let Some((area, start)) = self.0 {
                let elapsed = start.elapsed();
                SAMPLES.with_borrow_mut(|samples| {
                    let (count, time) = &mut samples.totals[area as usize];
                    *count += 1;
                    *time += elapsed;
                    if matches!(area, Area::Step) {
                        samples.active = false;
                    }
                });
            }
        }
    }

    pub fn report() -> String {
        use std::fmt::Write;
        SAMPLES.with_borrow(|samples| {
            let mut report = String::from("Sampled host time (nested areas are inclusive)\n");
            for area in AREAS {
                let (count, elapsed) = samples.totals[area as usize];
                writeln!(
                    report,
                    "{area:?}: {count} samples, {:.3} ms",
                    elapsed.as_secs_f64() * 1000.0
                )
                .unwrap();
            }
            report
        })
    }
}

#[cfg(feature = "performance-profile")]
pub use sampling::{Scope, instruction, report, scope};

#[cfg(not(feature = "performance-profile"))]
pub struct Scope;

#[cfg(not(feature = "performance-profile"))]
#[inline(always)]
pub fn instruction() -> Scope {
    Scope
}

#[cfg(not(feature = "performance-profile"))]
#[inline(always)]
pub fn scope(_: Area) -> Scope {
    Scope
}

impl Scope {
    #[inline]
    pub fn finish(self) {}
}
