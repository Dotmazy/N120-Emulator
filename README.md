# STM32 emulator

A Cargo workspace for a Rust STM32 interpreter and a NumWorks N120 calculator emulator.

- `emulator/` provides the reusable `stm32_emulator` library and the `stm32-emulator` CLI debugger. It includes the `stm32f042k6` (default) and `stm32h725vet6` profiles.
- `numworks/` provides a portable N120 board model and a desktop frontend for Windows and Linux. It uses the library to boot user-supplied calculator firmware.
- `android/` packages the same board and CPU as an offline Android APK.

## Android APK

On Windows, install PowerShell 7.2+, JDK 17+, Android SDK Platform 33, Build Tools 32.0.0, Platform Tools, and Android NDK r28c. Run these commands from the workspace root to build and sideload the ARM64 APK.

```powershell
rustup target add aarch64-linux-android
./android/build-apk.ps1 -Sdk $env:ANDROID_HOME -Jdk $env:JAVA_HOME
adb -d install -r target/android/arm64-v8a/n120-emulator.apk
```

Pass `-Ndk` if the NDK is outside the SDK's `ndk/28.2.13676358` folder. The optional `-Abi x86_64` build uses the `x86_64-linux-android` Rust target. The APK supports Android 8.0 and later, is signed with a local development certificate, and contains no firmware.

Copy your firmware images to the phone. In **Firmware**, choose **Internal flash**, then the applicable **External slot A** and **External slot B** images. Select **Load and run**. Pick the files from local storage in Android's document picker. **Open .n120 session** also accepts saves from the Windows app. The Android app saves the active session in private storage when it goes into the background and restores it at the next launch.

Tap the calculator keys to interact with the firmware. Use **Run**, **Pause**, or **Reset** to control emulation and the speed button to switch between paced execution and **Unlimited**. The status line reports achieved speed from the emulated cycle clock. The CPU, Flash, peripherals, and LCD run inside the app, which requests no network permissions. For 500 ms speed samples over USB, set `adb -d shell setprop log.tag.N120Perf DEBUG` and read `adb -d logcat -s N120Perf:D`.

Build both packages with `cargo build --workspace`. On Windows, open the calculator with `cargo run --release -p numworks`. Root commands without a package selector default to the emulator package.

## NumWorks N120 desktop

Create or open a project in the searchable library. In the emulator, open **Tools → Project**, choose an **Internal Flash** binary and optional **External Slot A** or **External Slot B** images, then select **Load firmware**. Use **Run** in the top toolbar. Each loaded image starts paused at its reset handler. The internal image must fit 512 KiB and contain N120-compatible vectors. The 8 MiB external NOR window starts at `0x90000000`, with Slot B at `0x90400000`. A full 8 MiB image can be loaded as Slot A by itself.

The **Boot mode** selector sets the BOOT0 pin sampled on load and on **Hardware Reset**. The factory addresses are internal Flash at `0x08000000` for Normal Boot and system ROM at `0x1FF00000` for BOOT0. Load a compatible STM32H725 **System ROM** image to use the factory BOOT0 address. Hardware Reset resets the core and peripherals, retains SRAM and Flash, and resumes execution if the board was running. **Restart CPU** resets only the paused core from its latched reset vectors.

The optional **Internal sector 3** image must be a complete 128 KiB dump. It overlays internal Flash at `0x08060000` on **Load firmware**, including the inverted PCB revision word at `0x0807FA00`, rollback metadata and bootloader trampolines. The loaded bytes and later firmware changes persist in project sessions.

The **Keyboard** selector sets the N120 keypad wiring and revision detection straps on the next **Load firmware**. **Auto** reads the PCB word from the loaded Flash, including a sector 3 overlay: revisions below 420 use **Original**, and 420 or above use **Revised**. Blank metadata falls back to **Original**. The panel shows the active wiring and stored PCB version. For the LibreCalc bootloader build using PC9 and PC11, select **Revised** before loading or supply a matching sector 3 dump. For headless key replay, set `N120_EXERCISE_KEYBOARD=revised` or provide a sector dump with `N120_EXERCISE_SECTOR3=/path/to/sector3.bin`.

**Internal Flash / DfuSe** also accepts a `.dfu` file, recognised by its `DfuSe` signature, which can supply the complete firmware without a separate internal image. On **Load firmware** its elements are written over the other selected images, after the **Internal sector 3** dump, as flashing the file onto a calculator holding them would. Unaddressed bytes keep the selected images' contents or stay erased. Element ranges and the CRC are checked as for **Install DfuSe…**, and the result must still begin with valid reset vectors at `0x08000000`. The project records the `.dfu` path as its internal source.

After loading a calculator, **Install DfuSe…** writes a `.dfu` file's elements into the active project's internal Flash (`0x08000000`–`0x0807FFFF`) and external NOR (`0x90000000`–`0x907FFFFF`). The complete file, CRC, element bounds and overlaps are validated before any bytes change. Only addressed bytes are replaced; other Flash contents, including sector 3 metadata not covered by an element, are retained. Installation leaves the calculator paused: use **Hardware Reset** to boot the updated Flash. Save the project or session to persist the installation. This action edits emulator storage directly and requires no USB connection.

Firmware can program `BOOT_ADD0` and `BOOT_ADD1` through `FLASH_OPTKEYR`, `FLASH_BOOT_PRG`, and `FLASH_OPTCR`. The committed addresses persist in sessions and take effect when **Hardware Reset** samples the selected pin. The emulator applies the STM32 fallback addresses when a programmed address has no executable mapping in the boot range. Programming the boot-address option bytes completes immediately in the model. Other option-byte programming, option-key bus faults, and execution of the genuine STM32 ROM bootloader remain unverified or unsupported. [STM32H725 reference manual, RM0468](https://www.st.com/resource/en/reference_manual/dm00603761.pdf)

The N120 internal Flash controller accepts the bank unlock sequence, 32-byte programming, forced writes, and sector or bank erase. Sessions preserve programmed bytes and a partially filled write buffer. Completed programming and erase operations take effect immediately in the model. Hardware wait times, ECC, and Flash protection beyond the controller lock are outside the emulated behavior. [STM32H725 reference manual, RM0468](https://www.st.com/resource/en/reference_manual/dm00603761.pdf)

To open the desktop with both images loaded, use `cargo run --release -p numworks -- internal.bin external.bin`. The first argument can instead be a DfuSe file, for example `cargo run --release -p numworks -- firmware.dfu`. `--probe`, `--usb-probe`, `--usbip-serve`, `--gdb-serve` and `--exercise` accept a `.dfu` in the same position. With `--probe`, pass `-` or omit the external image, as in `--probe firmware.dfu 400000000`.

The centered calculator displays pixels written by the firmware. Click a key on the calculator image or use the arrows, Enter (EXE), Esc (Back), Home, F1–F4, and typed characters. **Zoom** enlarges the full clickable device; scroll to reach keys outside the stage. The selected LCD identity is applied on load. Use **Pause**, **Step**, and **Reset** in the toolbar. Open **Tools → Diagnostics** to inspect CPU registers or read a 32-bit memory word. Register reads through the debugger follow bus semantics, including reads that consume peripheral FIFO data. **Save external Flash…** is in Diagnostics and exports the current 8 MiB NOR contents. Loading an image creates a new board and starts from the selected input files.

**LCD diagnostics** reports the backlight driver's programmed current relative to full scale. The model decodes the 16 brightness steps and shutdown timing from GPIOD pin 3. **Respect firmware backlight** uses that value for the desktop dimming overlay. Saved LCD PNGs contain the unscaled RGB565 framebuffer converted to PNG. [Richtek RT9365 datasheet](https://www.mouser.com/datasheet/2/1458/DS9365_04-3104579.pdf)

```text
cargo run --release -p numworks -- --probe internal.bin external.bin 50000000
cargo run --release -p numworks -- --exercise internal.bin external.bin target/n120-check 3 2 5
cargo run -p numworks -- --window-smoke
```

For repeatable UI screenshots, `--window-smoke` accepts `N120_LIBRARY_SMOKE=1` to show the library, `N120_SMOKE_SIZE=900x640` to set the window size, `N120_SMOKE_SCALE=1.5` for a 150% layout check, `N120_SMOKE_THEME=light` to preview Light, `N120_SMOKE_PANEL=project` (or `display`, `connections`, `debugger`, `diagnostics`, `preferences`) to open a tool panel, and `N120_SMOKE_SCREENSHOT` with a writable absolute PNG path. The screenshot is taken after the first layout frame. These options only affect smoke runs.

The bounded headless probe reports PC, stop reason, instruction count, and actual guest LCD writes. On Windows, `--exercise` injects physical switch indices using the desktop's keyboard debounce interval and saves the firmware's LCD output before input and after each press. It also reports LCD power, backlight and sampled RGB LED output. Set `N120_EXERCISE_BOOT_INSTRUCTIONS` to give firmware more startup time before replaying input. Set `N120_EXERCISE_WATCH` to comma-separated guest addresses to include their words in the LED sample CSV. The Windows smoke command opens and closes the GUI after rendering its initial frames. Pass both firmware paths to make it verify a guest frame with the backlight on.

Set `N120_EXERCISE_BOOT_LCD_WRITES` to start keyboard replay once firmware reaches a specific LCD write count. The configured boot instruction budget remains the limit. Set `N120_EXERCISE_OBSERVE_SECONDS` to change the 12-second guest idle observation after replay. Samples include the backlight fraction every 250 ms of guest time, and the final frame is saved as `99-after-idle.png`. Set `N120_PROBE_TRACE_STEPS` to append a bounded instruction trace after a `--probe` run. The trace records the modeled cycle count, instruction address and first halfword, active exception, and CPU registers.

Open **Tools → Display & input → Key bindings** to assign keyboard keys to calculator buttons or emulator actions. Defaults are F5 for Run/Pause, F6 for Step, F8 for Hardware Reset, and F12 for Save LCD Screenshot. Remove an existing assignment before using its key for another action. Bindings are saved under `%APPDATA%\NumWorks N120 Emulator\key-bindings.txt`. Typed letters and symbols still use the calculator’s text-entry mappings when the keyboard key has no explicit assignment.

**Preferences → Appearance** offers System, Dark, and Light themes and optional LCD smoothing when downscaled. New installations start with the dark theme; saved choices are restored on launch. Preferences can also be opened from the library.

### Timing and diagnostics

Select a target multiplier or **Unlimited** from the toolbar speed menu. The bottom status bar shows achieved versus target speed, UI redraw rate, LCD update rate, USB state, and save status. **Tools → Diagnostics** shows modeled virtual time, host elapsed time, board ticks per host second, and the firmware-selected **Guest CPU clock**. The virtual time base is currently 64 MHz, with ordinary instructions modeled at one cycle and the engine able to advance through idle waits. The scheduler limits catch-up after host stalls. **Tools → Display & input → Statistics overlay** adds guest diagnostics to the LCD. **Always-On Display** shows retained LCD pixels while firmware blanks the screen and labels the override on the calculator view.

To reproduce the release desktop measurement, set `N120_PACE_BENCH=1` and run `numworks --window-smoke INTERNAL.bin EXTERNAL.bin`. It records six seconds of data to stderr in windows of at least 25 ms. The CSV records wall elapsed, window duration, achieved multiplier, CPU tick time, retired instructions, PC, LCD writes, backlight fraction, USB service time, requested and actual sleep, GUI lock wait, GUI work, emulation-worker lock wait, time the emulation worker parks for GUI access, and time the GUI holds the machine lock. Set the variable to `0.5` or `unlimited` to repeat at those speeds. On Windows, `--exercise` accepts `N120_EXERCISE_SPEED`, `N120_EXERCISE_PRESS_CYCLES` and `N120_EXERCISE_RELEASE_CYCLES` for paced replay and defined switch intervals. Its backlight trace reports the key edge, guest ticks, guest milliseconds, and host milliseconds at the first observation after a change.

The N120 SysTick follows the STM32H7 clock source, PLL and core prescaler programmed by firmware. The DWT cycle counter follows the same core clock and retains its count when either trace enable or its own enable is cleared. TIM1, TIM2, TIM3, TIM4, TIM6 and TIM8 also follow the AHB and APB timer prescalers, including TIMPRE and the TIM1 gate for TIM3. Timer update interrupts reach the NVIC on the virtual clock and can wake the sleeping CPU. Counter phases and pending update interrupts survive session restore. The scheduler uses a fixed 64 MHz board time base. At a paced speed, WFI and WFE advance only through board ticks due in the current batch. Unlimited mode can advance directly toward the next modeled wake event. Waking system Standby through the calculator's power switch restarts from the boot vectors and preserves the standby status, wake-pin configuration, and regulator-backed SRAM.

Build with `cargo build --release -p numworks --features performance-profile` to collect host-side instruction samples in a headless probe or desktop pacing run. The sampler includes fetch, decode, execution, interrupt and wait handling, memory and peripheral dispatch, and the NumWorks LCD and timer callbacks. Device and memory times overlap execution or fetch time and should not be added to the CPU total.

In two interleaved six-second Windows release runs per build on an Intel Core i5-14600K, full link-time optimization with one code generation unit moved stock firmware from about ×0.43 to ×0.45 at a ×1 target. Delta moved from about ×0.95 to ×0.95 on average, with a lower 5th-percentile speed. In separate three-run headless probes, the optimized build shortened the median stock probe and lengthened the median Delta probe. The default builds use Cargo's standard release compiler settings for both firmware images.

### Projects and sessions

Each project directory contains a versioned `project.json` manifest and, once saved, a separate `session.n120` with the project's mutable Flash, RAM, and hardware state. Project directories live under `%APPDATA%\NumWorks N120 Emulator\projects`. Firmware file paths are recorded as sources for reloading. The project remembers the selected LCD identity and boot mode for the next firmware load. Hardware Reset samples the selected boot mode, and resuming a session restores its saved hardware state. A saved project can resume once its source files have moved because the session includes the loaded images and their modifications. Search and project cards offer Open, Rename, Duplicate, and Delete; Delete requires confirmation. The toolbar **Save** action and **Tools → Project** options for **Save on exit** and minute-by-minute saves write the project's own state. Periodic saves capture a consistent session, then encode and write it in the background. A manual save or clean project close waits for an earlier checkpoint to finish.

To benchmark the checkpoint pause on Windows, set `N120_PROJECT_BENCH_FIRMWARE` to a directory with stock `internal.bin` and `external.bin`. Run `cargo test --release -p numworks --bin numworks benchmark_periodic_project_checkpoint -- --ignored --nocapture`.

**Save Session…** exports the running or paused board to a single `.n120` file. **Load Session…** restores the selected snapshot. The library can also import a snapshot as a project, including the previous automatic session from `%APPDATA%\NumWorks N120 Emulator\session.n120`. Restoring releases captured host keys and opens fresh host resources. Saves use a flushed temporary file and atomic replacement. A failed load leaves the current board in place.

Version 1 starts with the eight-byte ASCII identifier `N120SESS`, followed by three little-endian 32-bit fields for version, payload size, and IEEE CRC-32 of the payload. The payload uses fixed-width little-endian bincode and contains the board state and a nested `STM32SAV` engine snapshot. Host resources such as texture handles, file handles, and the wall-clock pacing baseline are reconstructed after loading. A reader rejects unknown versions, mismatched lengths, or invalid checksums.

### Virtual USB on Windows

For a local Windows connection, install the signed [usbip-win2 importer](https://github.com/vadimgrn/usbip-win2/releases), run firmware with USB device support, and choose **Connect to this PC**. The application checks the driver through the installed client. The status changes to connected when Windows reports the emulator's imported port. Use **Disconnect from this PC** to detach that port. Driver setup requires the user's normal Windows installation permissions.

Use **Start server only** for external tools. It listens on loopback at port 3240 by default. Enable **Allow USB/IP clients on the network** before starting to bind all IPv4 interfaces. For manual access from the Windows importer on the same PC, run these PowerShell commands.

```powershell
& 'C:\Program Files\USBip\usbip.exe' attach -r 127.0.0.1 -b 1-1
& 'C:\Program Files\USBip\usbip.exe' port
# Replace 1 with the port reported by this attach command.
& 'C:\Program Files\USBip\usbip.exe' detach -p 1
```

**Tools → Connections** reports when a client attaches or a transfer fails. A client asserting VBUS temporarily overrides the manual power selection. Detaching restores the selected **Disconnected** or **Charging** state. **Hardware Reset** disconnects the client and keeps a server-only listener available. In local mode, reconnect after the previous Windows port detaches. Loading firmware or a session closes the bridge.

The bridge serves firmware-provided device and configuration descriptors and forwards control, bulk, and interrupt packets. To check endpoint zero directly, run `cargo run --release -p numworks -- --usb-probe internal.bin external.bin 70000000`. For headless USB/IP use `--usbip-serve internal.bin external.bin [PORT]`. Set `N120_USBIP_TRACE=1` to log handshake and transfer status. Set `N120_USB_REG_TRACE=1` to record guest writes to the endpoint-zero and controller registers with virtual timestamps. The Windows importer integration test uses a local CDC fixture selected through `N120_USB_CDC_FIXTURE` and verifies emulator-initiated detach, detach through the Windows client, reconnect, and restoration of the charging state. Isochronous transfers and the end-to-end calculator application installation workflow remain open.

To verify Delta's Raspberry Pi app, set `N120_USB_PI_FIXTURE` to the directory containing the matching `internal.bin` and `external.bin` images. Run `cargo test --release -p numworks --bin numworks raspberry_pi_app_presents_a_bulk_usb_frame -- --ignored --nocapture`. The test opens the app with calculator key presses and uses the production USB/IP bridge on loopback. It checks configuration descriptors, repeated 280-byte settings replies, recovery after a rejected control request, and a full RGB565 frame before and after reconnect at ×1 and Unlimited. It uses a local protocol client. Testing against the Raspberry Pi daemon requires a separate host.

External application installation still needs an N120 end-to-end test. NumWorks documents `nwlink` and its online uploader for `.nwa` files. A supported workflow needs to identify the firmware and its application storage, complete the transfer, and verify that the app appears and runs from Home. [NumWorks external applications guide](https://github.com/numworks/epsilon/blob/master/epsilon/external_apps/README.md)

### GDB remote debugging

The **GDB remote debugging** panel starts a local TCP server on a configurable port. It is off by default. You can also start the headless server with `numworks --gdb-serve INTERNAL.bin EXTERNAL.bin 127.0.0.1:3333`. Use `-` in place of the external image for an internal-only fixture. An explicitly supplied nonloopback address exposes the debugger to that network.

```text
arm-none-eabi-gdb firmware.elf
(gdb) target remote 127.0.0.1:3333
(gdb) info registers
(gdb) stepi
(gdb) hbreak *0x0800000c
(gdb) watch -location *(unsigned int *)0x24000000
(gdb) continue
(gdb) detach
```

The debugger advertises the ARM M-profile register layout and Thumb state. Register and memory access is serialized with CPU execution. Flash writes obey the modeled controller's lock and programming rules. Breakpoints work without patching the guest image. The `watch`, `rwatch`, and `awatch` commands monitor guest instruction data transfers. The emulator stops before the transfer so GDB can single-step it. Instruction fetches, debugger memory commands, and implicit exception stack accesses bypass watchpoints.

### Windows application updates

Updates default to **Disabled**, which makes no startup request. Open **Preferences → Application updates** from the library or emulator to set a GitHub `owner/repository` and the SHA-256 fingerprint of the release signing certificate from a trusted source. **Prompt** offers a compatible release for approval, and **Automatic** stages a compatible release before a project opens. Startup check failures leave the library available without a notification. **Check for updates** gives feedback on demand.

Publish stable SemVer GitHub releases with the matching signed executable `numworks-windows-x64.exe` or `numworks-windows-arm64.exe`. The executable's signed Windows version resource must identify the product as `NumWorks N120 Emulator` and match the release's major, minor, and patch version. The updater verifies the architecture, Authenticode trust, and configured signer pin before staging. A writable installation directory is required for the replacement and rollback copy. A signed release and signing fingerprint are required to validate a production installation.

### Reference and current coverage

The C++ reference uses Qt for presentation and input and a Renode backend for CPU execution, with a C# board model and a snapshot bridge. The Rust application uses an in-process `numworks::Calculator` for firmware loading, LCD snapshots, GPIO matrix/EXTI, keyboard ADC, OCTOSPI and NOR, and register-level startup peripherals. The Windows frontend takes that API as its boundary. The board library has no dependencies on the GUI or Windows. The calculator body uses the original `assets/calculator.png` from the C++ project, copied byte-for-byte. The LCD destination and key layout use the reference artwork coordinates.

The current model includes RGB565 LCD addressing and readback, panel identity, basic sleep/display state and tearing-effect output, timer counters and update interrupts, an adjustable battery ADC sample, GPIO backlight and exam LED PWM, executable NOR and selected write/erase commands, and Cortex-M exception and floating-point support used during bring-up. USB power drives the VBUS and charger status pins. Timer capture/compare interrupts, advanced LCD gamma and orientation handling, oscillator startup timing, DMA, and cache/MPU behavior remain limited.

The reconstructed N0120 `internal.bin` and combined `external.bin` were exercised through the home screen and into French exam mode. The replay verified firmware-driven LCD pixels and backlight, visible navigation after matrix presses, and red-only LED pulses separated by dark intervals.

## Boot and debugger

```text
cargo run -- --mcu stm32f042k6 firmware.bin
cargo run -- --mcu stm32h725vet6 --address 0x08020000 --vector 0x08020000 firmware.bin
cargo run -- --profile emulator/examples/minimal.toml --speed 1000 firmware.bin
```

Use a raw little-endian image linked for its load address. The image usually begins with the initial MSP and the reset handler pointer, whose low bit must be set for Thumb. The entire file must fit within one mapped memory region. `--address` sets where the file is loaded. When that address differs from the profile's firmware address, it also becomes the vector address unless you supply `--vector`. The default F042 profile reads its vectors through the Flash alias at address zero. The H725 uses its Flash base.

The emulator starts paused at the reset handler. For a quick F042 smoke test, create a 14-byte firmware image from any shell with Python available. It sets R0 to 5, adds 3, and executes `BKPT #0`.

```text
python -c "from pathlib import Path; Path('demo.bin').write_bytes(bytes.fromhex('00180020090000080520033000be'))"
cargo run -- demo.bin
```

```text
step
regs
run
wait
regs
quit
```

After `wait`, R0 should be 8 and the debugger should report `paused at BKPT #0`. Use `run [COUNT]` to execute in the background with an optional instruction budget, `pause` to stop, and `step` to execute a single instruction while paused. `wait` blocks until the current run stops and is useful for piped input. EOF exits the debugger, so put `wait` after `run` in scripts that need to observe the result.

| Command | Behavior |
| --- | --- |
| `status`, `regs`, `map` | Show execution state, register values, or the mapped address ranges |
| `read32 0x20000000 2` | Read two little-endian words |
| `write8 0x20000000 42` | Write one byte, respecting region permissions and device behavior |
| `speed 500` | Target 500 instructions per wall-clock second during a run |
| `speed 0` | Disable pacing |
| `reset` | Reload MSP and PC from the vectors, reset the peripheral models and instruction count, and retain memory contents |
| `help`, `quit` | Show debugger help or exit |

The read and write commands support 8-, 16-, and 32-bit widths. With no width suffix they use bytes. The profile clock sets the initial instruction rate target. The interpreter may run more slowly than the target, and the wall-clock rate is independent of guest RCC settings.

## Built-in memory maps

The tables list the internal memory and the MMIO blocks exposed by the emulator. Sizes are in KiB unless indicated otherwise. GPIO blocks are 1 KiB each and use their hardware port offsets at a stride of `0x400`.

| STM32F042K6 region | Start | Size or ports | Permissions |
| --- | --- | --- | --- |
| Flash boot alias | `0x00000000` | 32 | RX |
| Main Flash | `0x08000000` | 32 | RX |
| System ROM | `0x1FFFC400` | 13 | RX |
| Option bytes | `0x1FFFF800` | 16 bytes | R |
| SRAM | `0x20000000` | 6 | RWX |
| RCC | `0x40021000` | 1 | RW |
| GPIO banks | `0x48000000` | A, B, C, F | RW |

The F042 uses a Cortex-M0 with an 8 MHz reset clock. GPIO clock gates use RCC AHBENR at offset `0x14`, with GPIOA at bit 17 and subsequent ports at their corresponding offsets. See [ST's STM32F042K6 datasheet](https://www.st.com/resource/en/datasheet/stm32f042k6.pdf), [RM0091](https://www.st.com/web/en/resource/technical/document/reference_manual/DM00031936.pdf), and [the STM32F042 CMSIS header](https://raw.githubusercontent.com/STMicroelectronics/cmsis-device-f0/master/Include/stm32f042x6.h).

| STM32H725VET6 region | Start | Size or ports | Permissions |
| --- | --- | --- | --- |
| ITCM | `0x00000000` | 64 | RWX |
| Main Flash | `0x08000000` | 512 | RX |
| System ROM | `0x1FF00000` | 128 | RX |
| DTCM | `0x20000000` | 128 | RWX |
| AXI SRAM | `0x24000000` | 320 | RWX |
| SRAM1 | `0x30000000` | 16 | RWX |
| SRAM2 | `0x30004000` | 16 | RWX |
| SRAM4 | `0x38000000` | 16 | RWX |
| Backup SRAM | `0x38800000` | 4 | RWX |
| GPIO banks | `0x58020000` | A–H, J, K | RW |
| RCC | `0x58024400` | 1 | RW |

The H725 uses a Cortex-M7 with a 64 MHz HSI profile clock and the factory ITCM/AXI RAM split. GPIO gates use RCC AHB4ENR at offset `0xE0`, starting at bit 0 for GPIOA. The GPIO lists describe register blocks. Exposed pins vary by package. See [ST's STM32H725VET6 product data](https://estore.st.com/en/stm32h725vet6-cpn.html), [RM0468](https://www.st.com/resource/en/reference_manual/dm00603761.pdf), [AN2606](https://www.st.com/resource/en/application_note/an2606-stm32-microcontroller-system-memory-boot-mode-stmicroelectronics.pdf), and [the STM32H725 CMSIS header](https://raw.githubusercontent.com/STMicroelectronics/cmsis-device-h7/master/Include/stm32h725xx.h).

## Custom profiles

Pass a `.toml` or `.json` file with `--profile`. The [TOML example](emulator/examples/minimal.toml) includes RCC and a gated GPIO bank. This JSON profile models a minimal board with Flash and SRAM.

```json
{
  "name": "Minimal Cortex-M0",
  "cpu": "cortex_m0",
  "clock_hz": 8000000,
  "firmware_base": "0x08000000",
  "vector_base": "0x08000000",
  "memory": [
    {"name": "FLASH", "base": "0x08000000", "size": 32768, "kind": "flash", "permissions": "rx"},
    {"name": "SRAM", "base": "0x20000000", "size": 6144, "kind": "ram", "permissions": "rwx"}
  ]
}
```

- `cpu` accepts `cortex_m0` and `cortex_m7`. Sizes are in bytes. Numeric fields accept unsigned integers or quoted hexadecimal values.
- Memory kinds are `flash`, `ram`, and `rom`. Set `permissions` with a combination of `r`, `w`, and `x`. RAM starts at zero. Flash and ROM initially read as `0xff`. The host firmware loader can populate read-only memory.
- To alias another region, add `alias_of` with the backing region's name. An alias starts at offset zero of its backing region, can be smaller, and must match the backing kind with the same or fewer permissions.
- Optional `peripherals` entries specify `name`, `base`, `size`, and `kind` (`gpio`, `rcc_f0`, or `rcc_h7`). MMIO permissions default to `rw`. A GPIO entry can set `clock` with an RCC mapping name in `rcc` and an enable `bit` from 0 to 31. GPIO without a gate is always enabled.
- Give each mapping a unique name and a nonempty, nonoverlapping range. MMIO ranges and accesses must be naturally aligned for their widths. Each bus access must fit within a single mapping.

## Instruction coverage

| Area | Implemented forms |
| --- | --- |
| Data processing | Thumb-16 MOV, ADD, SUB, ADC, SBC, NEG/RSB #0, MUL, CMP, CMN, TST, AND, EOR, ORR, BIC, MVN, LSL, LSR, ASR, ROR, sign/zero extensions, REV, REV16, REVSH |
| Memory | Thumb-16 LDR/STR for words, bytes, and halfwords with immediate or register offsets as encoded, signed register-offset loads, PC-relative literal loads, SP-relative word loads/stores, ADR, PUSH/POP, LDMIA/STMIA |
| Control flow | Thumb-16 B and conditional B, BX, BLX register, Thumb-32 BL, NOP, BKPT. M7 additionally supports CBZ/CBNZ, IT, TBB/TBH, and conditional and unconditional B.W |
| Special registers | MRS/MSR for basic xPSR flags, MSP, PSP, PRIMASK and CONTROL.SPSEL, plus CPSIE/CPSID for PRIMASK and BASEPRI on M7. DMB, DSB, and ISB with the SY option execute as no-ops |
| M7 wide instructions | MOVW/MOVT, selected immediate and shifted-register arithmetic and logic, bitfield and sign/zero extensions, CLZ, division and selected multiply/accumulate, widening and signed halfword multiply, single/double/multiple loads and stores |
| M7 floating point | Selected FPv5 scalar moves, loads/stores, comparisons, conditional select, status transfer, conversions, rounding, and arithmetic with host floating point |

The CPU tracks NZCV and the Thumb bit in xPSR. The debugger shows an even PC address for the next fetch. BX, BLX register, and POP into PC use a Thumb-marked target. An unsupported instruction faults at its current PC and shows the encoding. BKPT advances PC and pauses the engine.

## Hardware and instruction limits

- Thumb-2 coverage is limited to the table. UDF exception delivery, exclusive and atomic accesses, most DSP/SIMD instructions, and MPU access enforcement are unsupported. The optional Cortex-M system block provides SysTick, DWT cycle counting, basic NVIC priorities, SVC, priority-based exception nesting, and WFI/WFE/SEV. FP exception frames are saved eagerly. [Arm Cortex-M0 Technical Reference Manual](https://support.arm.com/documentation/ddi0432/c/programmers-model/instruction-set-summary?lang=en)
- GPIO models configuration registers, the output latch, BSRR/BRR, and output-mode feedback through IDR. External inputs, alternate-function signals, pin locks, and device-specific GPIO reset modes are unsupported.
- RCC models GPIO clock gating, basic register storage, and immediate ready or switch status for selected oscillators and clocks. It omits reset lines, clock-tree timing, calibration, and power-domain behavior.
- Built-in profiles expose blank system ROM ranges. Internal Flash programming, configurable hardware boot remaps, ECC, and cache behavior are unsupported. Applications can supply ROM data, attach the Cortex-M system block, and map additional devices or external executable storage.
- Execution uses instruction counts. Fetch timing, wait states, pipeline behavior, and architectural fault exceptions are outside the model. M0 data accesses require natural alignment. M7 single loads/stores allow unaligned accesses to ordinary memory when they fit inside one region. Multi-register and MMIO transfers require alignment.

## Library API

Use `Profile::builtin` or `Profile::load` to select an MCU and `Engine::boot` to load firmware and reset the CPU. Both types are available at the crate root. Drive execution with `step` or with `run` and `tick`, and use `state` to inspect execution stops and faults. Read registers through `cpu()` and access memory through `bus()` and `bus_mut()`.

To add an application-specific peripheral, implement `peripherals::Device` and attach it with `bus_mut().map_device(...)`. The bus dispatches guest reads and writes to the device, and the engine calls its reset method.

## Module layout

`profiles` defines memory maps and loads configuration. `memory` validates mappings, enforces permissions, and dispatches memory-mapped accesses. `peripherals` defines the device interface and models. `cpu/decode` maps instruction encodings to typed operations, with execution in `cpu`. `engine` owns execution state, reset, and pacing. The debugger drives the engine in bounded batches so it can process commands during execution.

Run `cargo test --workspace` to check boot, instruction execution, memory permissions, and peripheral behavior.


## NumWorks N120 on Linux

The Linux desktop uses the shared OpenGL frontend on Wayland and X11. It supports the
same firmware, project library, calculator input, speed controls, diagnostics, save states,
PNG screenshots, GDB server, and USB/IP server as the Windows desktop.

### Build, launch, and install

Install current stable Rust and your distribution's C toolchain. On Ubuntu 24.04 or a
compatible distribution, install the build and graphics runtime packages below.
File dialogs use the desktop's native XDG FileChooser portal on Wayland and X11.
On a desktop that provides the portal, the emulator needs no additional file picker
packages. Mesa provides OpenGL where a hardware driver is unavailable.

```sh
sudo apt-get install build-essential pkg-config libwayland-dev libx11-dev \
    libxkbcommon-dev libegl-dev libgl-dev libgl1-mesa-dri curl openssl
bash linux/build.sh
```

The script builds the optimized GNU/Linux executable for the machine's architecture.
It writes a raw executable and a matching tarball under `target/dist/` (or
`$CARGO_TARGET_DIR/dist/`). The tarball contains `bin/numworks` and the desktop
entry and icon under `share/`. Run the raw executable directly or extract the
archive into your user prefix, for example `~/.local`. For the launcher to find
`numworks`, its `bin` directory must be on your desktop session's `PATH`.
The standard package targets glibc systems. The CI artifacts are built on Ubuntu
24.04. AppImage packaging is currently unavailable.

```sh
cargo run --locked --release -p numworks
cargo run --locked --release -p numworks -- --window-smoke
```

Use the project library to select firmware. The release includes no firmware. The
`--probe`, `--exercise`, `--usbip-serve`, `--gdb-serve`, and `--window-smoke`
commands are also available on Linux. See the firmware and diagnostic examples above.

### Application files and portability

- Configuration (appearance, key bindings and update settings) is in
  `${XDG_CONFIG_HOME:-$HOME/.config}/n120-emulator/`.
- Projects, an optional `stm32h725-system-rom.bin`, and legacy session data are in
  `${XDG_DATA_HOME:-$HOME/.local/share}/n120-emulator/`. XDG overrides must be absolute.
- Copy a project directory with its `project.json` and `session.n120` to the new
  machine's projects directory, or carry a single `.n120` file and import it in the
  library. Sessions include the emulated Flash, RAM, and guest state. A saved project
  can resume from its session even if firmware source paths refer to a different
  machine. Reselect firmware files before doing a fresh firmware load if their paths
  have changed.

### Virtual USB

**Start server only** uses the existing USB/IP bridge, with loopback and port 3240 as
the defaults. It requires no Linux VHCI driver on the machine that exports the
calculator. On a Linux machine importing a device, install the distribution's
`usbip` client and load `vhci_hcd`. For local attachment, also install `pkexec`
and have a running desktop polkit authentication agent. On Ubuntu the matching client
is normally provided by `linux-tools-common` and `linux-tools-$(uname -r)`.
Ubuntu images with a minimal kernel module set may also need
`linux-modules-extra-$(uname -r)`.

```sh
sudo modprobe vhci_hcd
```

Start firmware that exposes USB and select **Connect to this PC**. Authorize the
loopback import through the system prompt when asked. The application runs as your
normal user. It starts a private loopback server on an available port, reports when
the Linux client accepts the import, and closes the session socket when disconnected.
The Linux VHCI driver's socket teardown removes the imported device. Use `lsusb`
to check enumeration and `sudo usbip port` to inspect an active port. A manual
client can attach to server-only mode with the following commands.

```sh
sudo usbip attach -r 127.0.0.1 -b 1-1
sudo usbip port
# Use the actual VHCI port reported by usbip port.
sudo usbip detach -p PORT
```

For an external client, use the exporter's address after enabling network access in
the **Tools → Connections** panel. See the USB section above for firmware and bridge tracing.

To test the Linux local importer with real hardware integration, set
`N120_USB_CDC_FIXTURE` to a directory containing the CDC firmware's
`internal.bin` and `persistent.bin`. Run the ignored test in a session that can
authorize the USB/IP imports through polkit.

```sh
cargo test --locked --release -p numworks --bin numworks \
    linux_importer_attaches_and_reconnects -- --ignored --nocapture
```

### Signed Linux updates

The desktop supports **Disabled**, **Prompt**, and **Automatic** with the same
startup behavior as Windows. Linux updates replace a user-writable ELF executable
and restart it. Executables installed in a system-owned directory are updated by its
administrator or package manager. The updater never requests elevation.

Configure the GitHub `owner/repository`, absolute path to a trusted PEM release
public key, and the key's SHA-256 fingerprint. Obtain both from a trusted channel.
To get the fingerprint from the public key:

```sh
openssl pkey -pubin -in release-public.pem -outform DER | openssl dgst -sha256
```

Publish stable SemVer releases (for example, tag `v1.2.3`) with the raw executable
named `numworks-linux-x86_64` or `numworks-linux-aarch64`, plus a matching
`.sig` asset. Build with the same Cargo package version. On the signing machine,
use an RSA or ECDSA release key to sign this manifest. The asset name and version
are case-sensitive. The manifest uses LF and includes the final newline.

```sh
asset=numworks-linux-x86_64
version=1.2.3
digest=$(sha256sum "$asset")
printf 'NumWorks N120 Emulator update v1\n%s\n%s\n%s\n' \
    "$asset" "$version" "${digest%% *}" > release-manifest
openssl dgst -sha256 -sign release-private.pem -out "$asset.sig" release-manifest
```

The updater reconstructs the manifest locally and verifies the signature against the
pinned key before replacement. It keeps the previous executable until the restarted
app renders successfully. CI artifacts are build outputs. Sign the executable on the
release signing machine before publishing it as an update.
