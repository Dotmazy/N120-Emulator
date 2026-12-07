# AGENTS.md — Rust STM32 / NumWorks N120 Emulator

## What this project is

A Cargo workspace containing a Rust STM32 (Cortex-M0/M7) emulator and a NumWorks N120
calculator emulator built on top of it. It boots unmodified, user-supplied calculator
firmware (stock NumWorks Epsilon, Delta, other custom builds) and emulates the hardware it
touches closely enough for firmware to run: LCD, backlight, keyboard matrix, external NOR
Flash, internal Flash controller, timers, RTC, USB device controller, and power modes.

| Crate | Path | Role |
| --- | --- | --- |
| `stm32-emulator` | `emulator/` | Reusable MCU library: Thumb/Thumb-2 interpreter with a Cranelift JIT for hot blocks (`cpu/`), bus and memory permissions (`memory/`), device trait and generic peripherals (`peripherals/`), MCU profiles (`profiles/`), execution/pacing (`engine.rs`), snapshots (`snapshot.rs`), perf sampling (`perf.rs`). Ships the `stm32-emulator` CLI debugger (`src/bin/`). Default workspace member. |
| `numworks` | `numworks/` | N120 board model (`board.rs`, `lcd.rs`, `backlight.rs`, `keyboard.rs`, `flash.rs`, `usb.rs`, `timer.rs`, `rtc.rs`, `exti.rs`, …) plus the desktop app for Windows and Linux (eframe/glow): project library (`projects.rs`), UI (`desktop.rs`), emulation thread and pacing (`desktop_runner.rs`), USB/IP server (`usb_ip.rs`), local virtual-USB attach (`local_usb/`), GDB RSP server (`gdb.rs`), updater (`updates/`), DfuSe parsing (`dfuse.rs`), headless benchmark (`bench.rs`). |
| `n120-android` | `android/` | Static library + Java/JNI shell packaging the same board as an offline APK (`android/build-apk.ps1`). |

`README.md` is the user-facing reference (features, CLI flags, file formats, memory maps,
instruction coverage, platform setup). Read the relevant README section before changing a
feature, and update it when behavior or flags change.

## Architecture rules

- `emulator/` must not depend on NumWorks, UI frameworks, USB/IP, or OS-specific APIs.
  Generic MCU behavior goes there; N120-specific devices go in `numworks/`; host/OS
  integrations (Windows, Linux, Android) sit behind interfaces (`desktop_host/`,
  `local_usb/`, `updates/` each have `windows.rs` / `linux.rs`).
- The board model (`numworks::Calculator`) has no GUI or OS dependencies so the desktop,
  headless tools, and Android share it.
- Guest virtual time is distinct from host wall-clock time. The board time base is a fixed
  64 MHz tick clock; peripherals derive timing from it and from firmware-programmed clock
  trees, never from host time. Speed limits, pause, and single-step must not distort
  guest-visible timing. Unlimited mode only removes the host throttle.
- Session format (`.n120`, `N120SESS` header + CRC, bincode payload with nested
  `STM32SAV`) is versioned and must stay byte-identical across platforms (CI checks
  this). Bump the version and add migration when changing serialized state.
- Project data (`project.json` + `session.n120` per project directory) is distinct from
  exportable single-file save states. Saves are atomic (temp file + flush + rename).

## Engineering rules

- Preserve real STM32/NumWorks hardware semantics: boot, LCD/backlight, Flash writes,
  IRQs, peripheral timing, USB, power button. Never fake timing, hardcode display output,
  inject synthetic key presses, force the screen on, or report invented diagnostics to
  work around a bug — find the mis-modeled hardware instead.
- Support both stock and Delta firmware; avoid firmware-specific hacks that break either.
- Prefer measured fixes over speculative optimizations. Use release builds for
  performance work and report the firmware, speed target, measurement window, and host.
- Never invent benchmark numbers, register meanings, root causes, endpoints, or proof of
  USB compatibility. If something was not verified (no driver, no firmware, no hardware),
  say so.
- Avoid new dependencies unless they solve a concrete problem and keep the core portable.
- Keep firmware blobs, driver binaries, generated artifacts, and user project files out of
  version control.
- All code, identifiers, comments, tests, and docs are in English.

## Build

```sh
cargo build --workspace                       # everything (debug)
cargo build --release -p numworks             # desktop app
cargo run --release -p numworks               # open the project library
cargo run --release -p numworks -- INTERNAL.bin EXTERNAL.bin   # open with firmware
cargo build --release -p numworks --features performance-profile  # host-side sampler
bash linux/build.sh                           # packaged Linux release under target/dist/
```

Linux needs the packages listed in README (“NumWorks N120 on Linux”). Firmware is never
in the repo; ask the user for paths when a check needs it.

## Verifying changes

Run what CI runs (`.github/workflows/desktop.yml`) before considering work done:

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets
cargo test --locked --workspace
cargo build --locked --release -p numworks
```

Desktop UI smoke test (opens, renders, exits; works headless under `xvfb-run` or a
headless Weston as in CI):

```sh
cargo run -p numworks -- --window-smoke
N120_LIBRARY_SMOKE=1 N120_SMOKE_PANEL=diagnostics N120_SMOKE_THEME=light \
  N120_SMOKE_SIZE=900x640 N120_SMOKE_SCALE=1.5 N120_SMOKE_SCREENSHOT=/abs/path/shot.png \
  cargo run -p numworks -- --window-smoke [INTERNAL.bin EXTERNAL.bin]
```

With firmware paths, the smoke run also verifies a guest frame with the backlight on.

Add unit tests next to the code (`numworks/src/board/tests.rs` for board behavior,
`emulator/tests/emulator.rs` for the library). Tests that need firmware, drivers, or OS
privileges are `#[ignore]` and driven by environment variables:

| Ignored test | Requirement |
| --- | --- |
| `raspberry_pi_app_presents_a_bulk_usb_frame` | `N120_USB_PI_FIXTURE=<dir with Delta internal.bin + external.bin>` |
| `windows_importer_connects_disconnects_and_reconnects` | Windows + usbip-win2, `N120_USB_CDC_FIXTURE` |
| `linux_importer_attaches_and_reconnects` | Linux `usbip` + `vhci_hcd` + polkit, `N120_USB_CDC_FIXTURE` |
| `benchmark_periodic_project_checkpoint` | `N120_PROJECT_BENCH_FIRMWARE=<dir with stock firmware>` |
| `local_dfuse_files_install_exact_bytes_and_restore_from_sessions` | `N120_DFUSE_FIXTURES=<path list of .dfu files>` |

Run them with
`cargo test --release -p numworks --bin numworks <name> -- --ignored --nocapture`.
`N120_SESSION_FIXTURE_OUT` / `N120_SESSION_FIXTURE_IN` export/compare the session
portability fixture.

## Debugging tools

Headless commands (all accept a `.dfu` in place of `INTERNAL.bin`; use `-` for no external image):

| Command | Use |
| --- | --- |
| `numworks --probe INTERNAL.bin EXTERNAL.bin [INSTRUCTIONS]` | Bounded run; reports PC, stop reason, instruction count, LCD writes. `N120_PROBE_TRACE_STEPS=N` appends an instruction trace (cycles, PC, opcode, exception, registers). |
| `numworks --exercise INTERNAL.bin EXTERNAL.bin OUTDIR KEY…` | Boots, replays key presses, saves LCD PNGs per step, and logs backlight/LED/LCD-power samples. Tune with `N120_EXERCISE_BOOT_INSTRUCTIONS`, `_BOOT_LCD_WRITES`, `_OBSERVE_SECONDS`, `_SPEED`, `_PRESS_CYCLES`, `_RELEASE_CYCLES`, `_KEYBOARD`, `_SECTOR3`, `_WATCH` (guest addresses to sample). |
| `numworks --bench INTERNAL.bin [EXTERNAL.bin] [--boot S] [--seconds S] [--keys …] [--speed X] [--window MS] [--screens DIR]` | Repeatable throughput benchmark defined in guest time; compare builds with identical options. |
| `numworks --usb-probe INTERNAL.bin EXTERNAL.bin [INSTRUCTIONS]` | Exercises endpoint zero directly (`N120_USB_PROBE_SEQUENCE=1` also fetches the configuration descriptor). |
| `numworks --usbip-serve INTERNAL.bin EXTERNAL.bin [PORT]` | Headless USB/IP server (default loopback:3240). |
| `numworks --gdb-serve INTERNAL.bin EXTERNAL.bin 127.0.0.1:3333` | Headless GDB RSP server; connect with `arm-none-eabi-gdb` / `gdb-multiarch` and `target remote`. |
| `stm32-emulator [--mcu …] [--profile …] firmware.bin` | Interactive library-level debugger (`step`, `regs`, `run`, `wait`, `read32`, `write8`, `speed`, `map`). |

Tracing and measurement switches:

- `N120_PACE_BENCH=1|0.5|unlimited` with `--window-smoke` — six seconds of per-window CSV
  on stderr: achieved multiplier, CPU time, instructions, PC, LCD writes, backlight,
  USB service time, sleep requested/actual, and GUI/worker lock contention. Use it for
  any change touching pacing, the emulation thread, or the UI.
  `N120_PACE_DEFAULT_QOS=1` skips the Windows foreground-priority tweak for comparison.
- `--features performance-profile` — host-time breakdown of fetch/decode/execute,
  interrupts, waits, memory/peripheral dispatch, LCD and timer callbacks (device and
  memory times overlap CPU time; don't sum them).
- `N120_USBIP_TRACE=1` — USB/IP handshake and transfer log. `N120_USB_REG_TRACE=1` — guest
  writes to USB controller/EP0 registers with virtual timestamps.
- In the GUI: **Tools → Diagnostics** (registers, memory reads, virtual vs host time,
  guest CPU clock, external Flash export), **LCD diagnostics**, the statistics overlay,
  and **Tools → Connections** for USB status.
- Updater test hooks: `N120_UPDATE_SKIP_STARTUP`, `N120_UPDATE_READY`, `N120_VERIFY_EXECUTABLE`.

Ad-hoc `eprintln!`/env-gated traces are fine while investigating, but remove them (or turn
them into a documented, named switch) before finishing.

## Reporting

When finishing a task, state what was implemented, what was actually verified (which
commands, firmware, platform, speed target), measured before/after numbers with test
conditions, and what remains unverified or blocked (missing firmware, drivers, GDB client,
second host, etc.).

## Known open areas

See README for the authoritative list. Notable gaps: isochronous USB transfers;
end-to-end `.nwa` application installation over USB; Linux update provenance relies on
HTTPS only; timer capture/compare, DMA, cache/MPU, advanced LCD gamma/orientation, and
oscillator startup timing are limited; option-byte programming beyond boot addresses and
the genuine STM32 ROM bootloader are unverified.
