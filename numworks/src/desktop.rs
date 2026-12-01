use eframe::egui::{self, Color32, Pos2, Rect, Vec2};
use numworks::{BootMode, SessionCapture, UsbPower};
use numworks::{
    Calculator, DEFAULT_LCD_ID, Firmware, GammaStatus, HEIGHT, Key, KeyboardRevision, LCD_IDS,
    WIDTH, artwork_keys as keys,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    error::Error,
    io::Write,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const ART_SIZE: Vec2 = Vec2::new(1160.0, 2221.0);
const TEXTURE_UV: Rect = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
const SESSION_FILTER: &str = "N120 session (*.n120)\0*.n120\0\0";
use crate::SWITCH_DWELL;
use crate::capture::{rgb565, save_lcd_png};
use crate::desktop_host::{data_path, pick_file, settings_path};
use crate::desktop_runner::{Machine, Runner};
use crate::gdb::Gdb;
use crate::local_usb::{self, LocalUsb, Update as UsbUpdate};
use crate::projects::Project;
use crate::updates::{self, Updates};
use crate::usb_ip::UsbIp;
use stm32_emulator::Width;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Binding {
    Calculator(u8),
    RunPause,
    Step,
    HardwareReset,
    Screenshot,
}

impl Binding {
    const SHORTCUTS: [(Self, &'static str); 4] = [
        (Self::RunPause, "Run / Pause"),
        (Self::Step, "Step"),
        (Self::HardwareReset, "Hardware Reset"),
        (Self::Screenshot, "Save LCD screenshot"),
    ];

    fn label(self) -> &'static str {
        const LABELS: [&str; 54] = [
            "Left",
            "Up",
            "Down",
            "Right",
            "OK",
            "Back",
            "Home",
            "",
            "Power",
            "",
            "",
            "",
            "Shift",
            "Alpha",
            "X,N,T",
            "Variable",
            "Toolbox",
            "Backspace",
            "Exp",
            "Ln",
            "Log",
            "Imaginary",
            "Comma",
            "Power operator",
            "Sin",
            "Cos",
            "Tan",
            "Pi",
            "Square root",
            "Square",
            "7",
            "8",
            "9",
            "Left parenthesis",
            "Right parenthesis",
            "",
            "4",
            "5",
            "6",
            "Multiply",
            "Divide",
            "",
            "1",
            "2",
            "3",
            "Plus",
            "Minus",
            "",
            "0",
            "Decimal point",
            "Scientific notation",
            "Ans",
            "EXE",
            "",
        ];
        match self {
            Self::Calculator(index) => LABELS[index as usize],
            shortcut => {
                Self::SHORTCUTS
                    .iter()
                    .find(|&&(binding, _)| binding == shortcut)
                    .unwrap()
                    .1
            }
        }
    }
}

struct Bindings(HashMap<egui::Key, Binding>);

impl Default for Bindings {
    fn default() -> Self {
        let mut bindings: HashMap<_, _> = egui::Key::ALL
            .iter()
            .filter_map(|&key| physical_key(key).map(|index| (key, Binding::Calculator(index))))
            .collect();
        bindings.extend([
            (egui::Key::F5, Binding::RunPause),
            (egui::Key::F6, Binding::Step),
            (egui::Key::F8, Binding::HardwareReset),
            (egui::Key::F12, Binding::Screenshot),
        ]);
        Self(bindings)
    }
}

impl Bindings {
    const HEADER: &str = "N120 key bindings v1";

    fn assign(&mut self, key: egui::Key, binding: Binding) -> Result<(), String> {
        if let Some(existing) = self.0.get(&key)
            && *existing != binding
        {
            return Err(format!(
                "{} is bound to {}. Remove that binding first.",
                key.name(),
                existing.label()
            ));
        }
        self.0.insert(key, binding);
        Ok(())
    }

    fn encode(&self) -> String {
        let mut result = format!("{}\n", Self::HEADER);
        for &key in egui::Key::ALL {
            if let Some(binding) = self.0.get(&key) {
                result.push_str(&format!("{}\t{}\n", key.name(), binding.label()));
            }
        }
        result
    }

    fn decode(text: &str) -> Result<Self, String> {
        let mut lines = text.lines();
        if lines.next() != Some(Self::HEADER) {
            return Err("unsupported key binding file".into());
        }
        let mut result = Self(HashMap::new());
        for (index, line) in lines.enumerate() {
            let entry = line.split_once('\t').and_then(|(key, label)| {
                let key = egui::Key::from_name(key)?;
                let binding = Binding::SHORTCUTS
                    .into_iter()
                    .find_map(|(binding, name)| (label == name).then_some(binding))
                    .or_else(|| {
                        keys()
                            .map(|(index, _)| Binding::Calculator(index))
                            .find(|binding| binding.label() == label)
                    })?;
                Some((key, binding))
            });
            let (key, binding) =
                entry.ok_or_else(|| format!("invalid binding on line {}", index + 2))?;
            result.assign(key, binding)?;
        }
        Ok(result)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DesktopTheme {
    #[default]
    System,
    Dark,
    Light,
}

impl DesktopTheme {
    fn apply(self, ctx: &egui::Context) {
        ctx.set_theme(match self {
            Self::System => egui::ThemePreference::System,
            Self::Dark => egui::ThemePreference::Dark,
            Self::Light => egui::ThemePreference::Light,
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Appearance {
    theme: DesktopTheme,
    smooth_lcd: bool,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            theme: DesktopTheme::System,
            smooth_lcd: true,
        }
    }
}

impl Appearance {
    const FILE: &str = "appearance.json";

    fn load() -> Result<Self, Box<dyn Error>> {
        let Some(path) = settings_path(Self::FILE) else {
            return Ok(Self::default());
        };
        match std::fs::read(path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error.into()),
        }
    }

    fn save(self) -> Result<(), Box<dyn Error>> {
        let path = settings_path(Self::FILE).ok_or("The application directory is unavailable")?;
        std::fs::create_dir_all(path.parent().unwrap())?;
        write_file_atomically(&path, &serde_json::to_vec_pretty(&self)?)?;
        Ok(())
    }
}

pub fn open(
    internal: Option<PathBuf>,
    external: Option<PathBuf>,
    smoke_test: bool,
) -> Result<(), Box<dyn Error>> {
    let bench_target = if smoke_test && internal.is_some() {
        std::env::var("N120_PACE_BENCH")
            .ok()
            .map(|speed| -> Result<_, Box<dyn Error>> {
                Ok(if speed == "unlimited" {
                    None
                } else {
                    Some(speed.parse::<f64>()?)
                })
            })
            .transpose()?
    } else {
        None
    };
    let benchmark = bench_target.is_some();
    let library = !smoke_test || std::env::var_os("N120_LIBRARY_SMOKE").is_some();
    let smoke = smoke_test.then(|| SmokeTest {
        complete: Arc::new(AtomicBool::new(false)),
        deadline: Instant::now() + Duration::from_secs(45),
        render_count: 0,
        boot_firmware: internal.is_some(),
    });
    let app_smoke = smoke.clone();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("io.github.Dotmazy.N120Emulator")
            .with_inner_size([810.0, 780.0])
            .with_min_inner_size([600.0, 650.0]),
        ..Default::default()
    };
    eframe::run_native(
        "N120 Calculator Emulator",
        options,
        Box::new(move |creation| {
            let art = image::load_from_memory_with_format(
                include_bytes!("../assets/calculator.png"),
                image::ImageFormat::Png,
            )?;
            let limit = creation.egui_ctx.input(|input| input.max_texture_side) as u32;
            let art = if art.width() > limit || art.height() > limit {
                art.resize(limit, limit, image::imageops::FilterType::Triangle)
            } else {
                art
            }
            .into_rgba8();
            let skin = creation.egui_ctx.load_texture(
                "Calculator housing",
                egui::ColorImage::from_rgba_unmultiplied(
                    [art.width() as usize, art.height() as usize],
                    art.as_raw(),
                ),
                egui::TextureOptions::LINEAR,
            );
            let mut app = Desktop {
                internal,
                slot_a: external,
                rom: data_path("stm32h725-system-rom.bin").filter(|path| path.is_file()),
                skin: Some(skin),
                respect_backlight: true,
                pause_on_lock_up: true,
                speed_input: "1".into(),
                target_speed: Some(1.0),
                smoke: app_smoke,
                host_start: Some(Instant::now()),
                benchmark: benchmark.then(PaceBenchmark::default),
                project_root: library.then(|| data_path("projects")).flatten(),
                ..Desktop::default()
            };
            if library {
                if let Some(path) = settings_path("updates.json") {
                    app.updates.settings = updates::Settings::load(&path);
                }
                app.updates.startup();
            }
            app.pending_firmware = app.internal.is_some() && app.updates.gate_project();
            if app.internal.is_some() && !app.pending_firmware {
                app.load();
            }
            if !smoke_test && let Some(path) = settings_path("key-bindings.txt") {
                match std::fs::read_to_string(path) {
                    Ok(text) => match Bindings::decode(&text) {
                        Ok(bindings) => app.bindings = bindings,
                        Err(error) => app.binding_error = Some(error),
                    },
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => app.binding_error = Some(error.to_string()),
                }
            }
            if library {
                match Appearance::load() {
                    Ok(appearance) => {
                        app.appearance = appearance;
                        appearance.theme.apply(&creation.egui_ctx);
                    }
                    Err(error) => app.appearance_error = Some(error.to_string()),
                }
                app.automatic_session = settings_path("automatic-session")
                    .and_then(|path| std::fs::read(path).ok())
                    .is_some_and(|bytes| bytes == b"1");
                app.library_open = app.internal.is_none();
                if app.library_open {
                    app.refresh_projects();
                }
            }
            if app.smoke.as_ref().is_some_and(|smoke| smoke.boot_firmware) {
                let error = app
                    .error
                    .clone()
                    .unwrap_or_else(|| "failed to load firmware".into());
                let calc = app.calc.as_mut().ok_or(error)?;
                if let Some(Some(multiplier)) = bench_target {
                    calc.set_virtual_speed(multiplier)?;
                } else {
                    calc.set_speed(0);
                }
                calc.run(None)?;
            }
            app.runner = Some(Runner::start(
                Machine {
                    calc: app.calc.take(),
                    usb_ip: app.usb_ip.take(),
                    ..Machine::default()
                },
                benchmark,
            )?);
            Ok(Box::new(app))
        }),
    )?;
    if smoke.is_some_and(|smoke| !smoke.complete.load(Ordering::Relaxed)) {
        return Err("native window smoke did not reach its rendering milestone".into());
    }
    Ok(())
}

#[derive(Clone)]
struct SmokeTest {
    complete: Arc<AtomicBool>,
    deadline: Instant,
    render_count: u8,
    boot_firmware: bool,
}

#[derive(Default)]
struct PaceBenchmark {
    start: Option<Instant>,
    last: Option<(Instant, u64)>,
    active: Duration,
    usb_service: Duration,
    wait_requested: Duration,
    wait_actual: Duration,
    ui_wait: Duration,
    ui_work: Duration,
    worker_lock_wait: Duration,
    worker_ui_park: Duration,
    ui_lock_held: Duration,
    pending_line: Option<String>,
}

#[derive(Clone, Copy)]
enum FileDialog {
    Firmware(usize),
    InstallDfu,
    LoadSession,
    SaveSession,
    ExportFlash,
    Screenshot,
}

impl PaceBenchmark {
    fn sample(&mut self, calc: &Calculator, now: Instant) -> bool {
        let start = *self.start.get_or_insert(now);
        let (last, last_cycles) = *self.last.get_or_insert((now, calc.cycles()));
        let window = now.duration_since(last);
        if window >= Duration::from_millis(25) {
            self.pending_line = Some(format!(
                "pace,{:.6},{:.6},{:.6},{:.6},{},{:#010x},{},{:.4},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6}",
                now.duration_since(start).as_secs_f64(),
                window.as_secs_f64(),
                calc.cycles().saturating_sub(last_cycles) as f64
                    / f64::from(calc.engine().clock_hz())
                    / window.as_secs_f64(),
                self.active.as_secs_f64(),
                calc.engine().executed(),
                calc.engine().cpu().pc(),
                calc.pixel_writes(),
                calc.backlight_fraction(),
                self.usb_service.as_secs_f64(),
                self.wait_requested.as_secs_f64(),
                self.wait_actual.as_secs_f64(),
                self.ui_wait.as_secs_f64(),
                self.ui_work.as_secs_f64(),
                self.worker_lock_wait.as_secs_f64(),
                self.worker_ui_park.as_secs_f64(),
                self.ui_lock_held.as_secs_f64(),
            ));
            self.last = Some((now, calc.cycles()));
            self.active = Duration::ZERO;
            self.usb_service = Duration::ZERO;
            self.wait_requested = Duration::ZERO;
            self.wait_actual = Duration::ZERO;
            self.ui_wait = Duration::ZERO;
            self.ui_work = Duration::ZERO;
            self.worker_lock_wait = Duration::ZERO;
            self.worker_ui_park = Duration::ZERO;
            self.ui_lock_held = Duration::ZERO;
        }
        now.duration_since(start) >= Duration::from_secs(6)
    }
}

#[derive(Default)]
struct Desktop {
    internal: Option<PathBuf>,
    slot_a: Option<PathBuf>,
    slot_b: Option<PathBuf>,
    rom: Option<PathBuf>,
    sector3: Option<PathBuf>,
    boot_rom: bool,
    lcd_id: Option<u32>,
    keyboard_revision: KeyboardRevision,
    calc: Option<Calculator>,
    runner: Option<Runner>,
    file_dialog: Option<FileDialog>,
    gdb: Option<Gdb>,
    gdb_port: Option<String>,
    error: Option<String>,
    automatic_session: bool,
    project_root: Option<PathBuf>,
    updates: Updates,
    pending_firmware: bool,
    startup_confirmed: bool,
    project: Option<Project>,
    library_open: bool,
    projects: Vec<Project>,
    project_warnings: Vec<String>,
    selected_project: Option<PathBuf>,
    project_name: String,
    confirm_delete: Option<PathBuf>,
    last_project_save: Option<Instant>,
    periodic_save_job: Option<JoinHandle<Result<(), String>>>,
    project_preferences_dirty: bool,
    session_status: Option<String>,
    pixels: Vec<u16>,
    frame: Option<u64>,
    texture: Option<egui::TextureHandle>,
    texture_options: Option<egui::TextureOptions>,
    texture_visible: bool,
    skin: Option<egui::TextureHandle>,
    keyboard: HashMap<egui::Key, u8>,
    bindings: Bindings,
    binding_key: Option<egui::Key>,
    binding_action: Option<Binding>,
    binding_error: Option<String>,
    mouse: Option<u8>,
    minimum_hold: HashMap<u8, u64>,
    text: VecDeque<u8>,
    stroke: Option<(Option<u8>, u64)>,
    held: u64,
    address: String,
    respect_backlight: bool,
    always_on: bool,
    statistics: bool,
    guest_lcd_visible: bool,
    appearance: Appearance,
    appearance_error: Option<String>,
    usb_power: UsbPower,
    usb_ip: Option<UsbIp>,
    usb_lan: bool,
    local_usb: Option<LocalUsb>,
    usb_error: Option<String>,
    close_after_usb: bool,
    pause_on_lock_up: bool,
    memory: Option<String>,
    smoke: Option<SmokeTest>,
    host_start: Option<Instant>,
    benchmark: Option<PaceBenchmark>,
    speed_input: String,
    target_speed: Option<f64>,
    speed_sample: Option<(Instant, u64, u64)>,
    sample_generation: Option<u64>,
    measured_speed: (f64, f64),
    display_sample: Option<(Instant, u64, u64)>,
    gui_frames: u64,
    display_rates: (f64, f64),
}

impl Desktop {
    fn load(&mut self) {
        let result = (|| {
            let mut images = Firmware {
                sector3: optional_image(self.sector3.as_deref(), 128 * 1024)?,
                slot_a: optional_image(self.slot_a.as_deref(), 8 * 1024 * 1024)?,
                slot_b: optional_image(self.slot_b.as_deref(), 4 * 1024 * 1024)?,
                system_rom: optional_image(self.rom.as_deref(), 128 * 1024)?,
                boot_system_rom: self.boot_rom,
                lcd_id: self.lcd_id,
                keyboard_revision: self.keyboard_revision,
                ..Firmware::default()
            };
            if let Some(internal) = &self.internal {
                crate::read_internal(internal, &mut images)?;
            }
            Calculator::boot(&images)
        })();
        match result {
            Ok(mut calc) => {
                calc.set_usb_power(self.usb_power);
                calc.set_pause_on_lock_up(self.pause_on_lock_up);
                if let Some(target) = self.target_speed {
                    if let Err(error) = calc.set_virtual_speed(target) {
                        self.error = Some(error.into());
                        return;
                    }
                } else {
                    calc.set_speed(0);
                }
                self.speed_sample = None;
                self.measured_speed = (0.0, 0.0);
                self.display_sample = None;
                self.display_rates = (0.0, 0.0);
                self.stop_usb_ip();
                self.gdb = None;
                self.release_inputs();
                self.calc = Some(calc);
                self.frame = None;
                self.memory = None;
                self.error = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn release_inputs(&mut self) {
        self.mouse = None;
        self.keyboard.clear();
        self.minimum_hold.clear();
        self.text.clear();
        self.stroke = None;
        self.held = 0;
        if let Some(calc) = &mut self.calc {
            calc.release_keys();
        }
    }

    fn stop_usb_ip(&mut self) {
        if let Some(local) = &mut self.local_usb {
            local.disconnect();
        }
        self.usb_ip = None;
        if let Some(calc) = &mut self.calc {
            calc.usb_host_detach();
        }
    }

    fn input(&mut self, ctx: &egui::Context, hit: impl Fn(Pos2) -> Option<u8>) {
        let (focused, events, modifiers) =
            ctx.input(|input| (input.focused, input.events.clone(), input.modifiers));
        if !focused {
            self.release_inputs();
            return;
        }
        let entering_text = ctx.text_edit_focused();
        let running = self
            .calc
            .as_ref()
            .is_some_and(|calc| calc.engine().is_running());
        let now = self.calc.as_ref().map_or(0, Calculator::cycles);
        let mut shortcuts = Vec::new();
        let mut suppress_bound_text = false;
        for event in events {
            match event {
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    ..
                } => {
                    self.mouse = pressed.then(|| hit(pos)).flatten();
                    if running && let Some(index) = self.mouse {
                        self.minimum_hold.insert(index, now + SWITCH_DWELL);
                    }
                }
                egui::Event::PointerGone => self.mouse = None,
                egui::Event::Key {
                    key,
                    pressed: false,
                    ..
                } => {
                    self.keyboard.remove(&key);
                }
                egui::Event::Key {
                    key,
                    pressed: true,
                    repeat,
                    modifiers,
                    ..
                } => {
                    let binding =
                        (!entering_text && !modifiers.ctrl && !modifiers.command && !modifiers.alt)
                            .then(|| self.bindings.0.get(&key).copied())
                            .flatten();
                    suppress_bound_text = binding.is_some();
                    if !repeat && let Some(binding) = binding {
                        match binding {
                            Binding::Calculator(index) => {
                                self.keyboard.insert(key, index);
                                if running {
                                    self.minimum_hold.insert(index, now + SWITCH_DWELL);
                                }
                            }
                            shortcut => shortcuts.push(shortcut),
                        }
                    }
                }
                egui::Event::Text(text) => {
                    if !std::mem::take(&mut suppress_bound_text)
                        && !entering_text
                        && !modifiers.ctrl
                        && !modifiers.command
                    {
                        for character in text.chars() {
                            self.text.extend(text_keys(character));
                            self.text.truncate(128);
                        }
                    }
                }
                _ => {}
            }
        }
        if running {
            if let Some((stroke, deadline)) = self.stroke
                && now >= deadline
            {
                self.stroke = if stroke.is_some() {
                    Some((None, now + SWITCH_DWELL))
                } else {
                    None
                };
            }
            if self.stroke.is_none() {
                self.stroke = self
                    .text
                    .pop_front()
                    .map(|key| (Some(key), now + SWITCH_DWELL));
            }
        }
        self.minimum_hold.retain(|_, until| running && *until > now);
        let held = self
            .keyboard
            .values()
            .copied()
            .chain(self.mouse)
            .chain(self.minimum_hold.keys().copied())
            .chain(self.stroke.and_then(|(key, _)| key))
            .fold(0, |bits, key| bits | (1 << key));
        if let Some(calc) = &mut self.calc {
            let mut changes = held ^ self.held;
            while changes != 0 {
                let key = changes.trailing_zeros() as u8;
                calc.key(Key::new(key).unwrap(), held & (1 << key) != 0);
                changes &= changes - 1;
            }
        }
        self.held = held;
        for shortcut in shortcuts {
            self.execute_shortcut(shortcut);
        }
    }

    fn execute_shortcut(&mut self, shortcut: Binding) {
        let Some(calc) = &mut self.calc else {
            return;
        };
        match shortcut {
            Binding::RunPause if calc.engine().is_running() => calc.pause(),
            Binding::RunPause => self.error = calc.run(None).err().map(String::from),
            Binding::Step if !calc.engine().is_running() => {
                self.error = calc.step().err().map(String::from)
            }
            Binding::HardwareReset => {
                let mode = if self.boot_rom {
                    BootMode::Boot0
                } else {
                    BootMode::Normal
                };
                let reset = (|| {
                    if mode == BootMode::Boot0
                        && let Some(path) = &self.rom
                    {
                        calc.load_system_rom(&crate::read_image(path, 128 * 1024)?)?;
                    }
                    calc.hardware_reset(mode)
                })();
                self.error = reset.err().map(|error| error.to_string());
                if self.error.is_none() {
                    if let Some(server) = &mut self.usb_ip {
                        server.disconnect_for_reset(calc);
                    }
                    self.release_inputs();
                    self.speed_sample = None;
                    self.measured_speed = (0.0, 0.0);
                }
            }
            Binding::Screenshot => self.file_dialog = Some(FileDialog::Screenshot),
            _ => {}
        }
    }

    fn binding_settings(&mut self, ui: &mut egui::Ui) {
        ui.collapsing("Key bindings", |ui| {
            egui::ComboBox::from_id_salt("binding_key")
                .selected_text(
                    self.binding_key
                        .map_or("Choose a keyboard key", egui::Key::name),
                )
                .show_ui(ui, |ui| {
                    for &key in egui::Key::ALL {
                        let label = self.bindings.0.get(&key).map_or_else(
                            || key.name().to_owned(),
                            |binding| format!("{} · {}", key.name(), binding.label()),
                        );
                        ui.selectable_value(&mut self.binding_key, Some(key), label);
                    }
                });
            egui::ComboBox::from_id_salt("binding_action")
                .selected_text(
                    self.binding_action
                        .map_or("Choose an action", Binding::label),
                )
                .show_ui(ui, |ui| {
                    for (binding, label) in Binding::SHORTCUTS {
                        ui.selectable_value(&mut self.binding_action, Some(binding), label);
                    }
                    ui.separator();
                    for (index, _) in keys() {
                        let binding = Binding::Calculator(index);
                        ui.selectable_value(
                            &mut self.binding_action,
                            Some(binding),
                            binding.label(),
                        );
                    }
                });
            ui.horizontal_wrapped(|ui| {
                if ui.button("Assign").clicked()
                    && let (Some(key), Some(action)) = (self.binding_key, self.binding_action)
                {
                    match self.bindings.assign(key, action) {
                        Ok(()) => self.save_bindings(),
                        Err(error) => self.binding_error = Some(error),
                    }
                }
                if ui.button("Remove binding").clicked()
                    && let Some(key) = self.binding_key
                {
                    self.bindings.0.remove(&key);
                    self.save_bindings();
                }
                if ui.button("Restore defaults").clicked() {
                    self.bindings = Bindings::default();
                    self.save_bindings();
                }
            });
            if let Some(error) = &self.binding_error {
                ui.label(error);
            }
        });
    }

    fn save_bindings(&mut self) {
        self.release_inputs();
        self.binding_error = (|| {
            let path = settings_path("key-bindings.txt")
                .ok_or("The application directory is unavailable")?;
            std::fs::create_dir_all(path.parent().unwrap()).map_err(|error| error.to_string())?;
            write_file_atomically(&path, self.bindings.encode().as_bytes())
                .map_err(|error| error.to_string())
        })()
        .err();
    }

    fn load_session(&mut self, path: &Path) -> Result<(), Box<dyn Error>> {
        let bytes = crate::read_image(path, stm32_emulator::snapshot::MAX_FILE_SIZE)?;
        self.restore_session(Calculator::load_session(&bytes)?);
        Ok(())
    }

    fn restore_session(&mut self, mut calc: Calculator) {
        self.stop_usb_ip();
        self.gdb = None;
        self.release_inputs();
        // Host input is transient. Release any keys that were down at capture.
        calc.release_keys();
        self.boot_rom = calc.boot_mode() == BootMode::Boot0;
        self.lcd_id = Some(calc.lcd_diagnostics().id);
        self.usb_power = calc.usb_power();
        self.pause_on_lock_up = calc.engine().pause_on_lock_up();
        self.target_speed = calc
            .engine()
            .virtual_speed()
            .or_else(|| (calc.engine().speed() != 0).then_some(1.0));
        self.speed_input = self.target_speed.unwrap_or(1.0).to_string();
        self.frame = None;
        self.memory = None;
        self.speed_sample = None;
        self.measured_speed = (0.0, 0.0);
        self.display_sample = None;
        self.display_rates = (0.0, 0.0);
        self.calc = Some(calc);
        self.error = None;
    }

    fn save_automatic_session(&self) -> Result<(), Box<dyn Error>> {
        if let Some(calc) = &self.calc {
            let path =
                data_path("session.n120").ok_or("The application directory is unavailable")?;
            std::fs::create_dir_all(path.parent().unwrap())?;
            write_file_atomically(&path, &calc.save_session()?)?;
        }
        Ok(())
    }

    fn save_on_leave(&mut self) -> Result<(), Box<dyn Error>> {
        if self
            .project
            .as_ref()
            .is_some_and(|project| project.autosave)
        {
            self.save_project()?;
        } else {
            self.finish_periodic_save();
            self.write_project_preferences()?;
            if self.project.is_none() && self.automatic_session {
                self.save_automatic_session()?;
            }
        }
        Ok(())
    }

    fn save_project(&mut self) -> Result<(), Box<dyn Error>> {
        // An older checkpoint must finish before this save can replace it.
        self.finish_periodic_save();
        let (project, session) = self.capture_project()?;
        project.write_checkpoint(session)?;
        self.project_preferences_dirty = false;
        self.last_project_save = Some(Instant::now());
        Ok(())
    }

    fn capture_project(&mut self) -> Result<(Project, Option<SessionCapture>), Box<dyn Error>> {
        let project = self.project.as_mut().ok_or("no project is open")?;
        project.images = [
            self.internal.clone(),
            self.slot_a.clone(),
            self.slot_b.clone(),
            self.rom.clone(),
        ];
        project.boot_rom = self.boot_rom;
        project.sector3 = self.sector3.clone();
        project.lcd_id = self.lcd_id;
        project.keyboard_revision = self.keyboard_revision;
        project.respect_backlight = self.respect_backlight;
        project.always_on = self.always_on;
        project.statistics = self.statistics;
        let session = self
            .calc
            .as_ref()
            .map(Calculator::capture_session)
            .transpose()?;
        Ok((project.clone(), session))
    }

    fn start_periodic_save(&mut self) -> Result<(), Box<dyn Error>> {
        let (project, session) = self.capture_project()?;
        self.periodic_save_job = Some(
            thread::Builder::new()
                .name("N120 project checkpoint".into())
                .spawn(move || {
                    project
                        .write_checkpoint(session)
                        .map_err(|error| error.to_string())
                })?,
        );
        Ok(())
    }

    fn finish_periodic_save(&mut self) {
        if let Some(job) = self.periodic_save_job.take()
            && let Err(error) = job
                .join()
                .unwrap_or_else(|_| Err("Save worker stopped.".into()))
        {
            self.session_status = Some(format!("Periodic project save failed. {error}"));
        }
    }

    fn write_project_preferences(&mut self) -> Result<(), Box<dyn Error>> {
        if self.project_preferences_dirty
            && self.periodic_save_job.is_none()
            && let Some(project) = &self.project
        {
            project.save()?;
            self.project_preferences_dirty = false;
        }
        Ok(())
    }

    fn poll_periodic_save(&mut self, ctx: &egui::Context) {
        if let Some(job) = &self.periodic_save_job {
            if !job.is_finished() {
                ctx.request_repaint_after(Duration::from_millis(50));
                return;
            }
            self.finish_periodic_save();
            if let Err(error) = self.write_project_preferences() {
                self.session_status =
                    Some(format!("Project preferences could not be saved. {error}"));
            }
        }
        if let Some(last) = self.last_project_save
            && self
                .project
                .as_ref()
                .is_some_and(|project| project.periodic_save)
        {
            let due = Duration::from_secs(60).saturating_sub(last.elapsed());
            if due.is_zero() {
                self.last_project_save = Some(Instant::now());
                if let Err(error) = self.start_periodic_save() {
                    self.session_status = Some(format!("Periodic project save failed. {error}"));
                } else {
                    ctx.request_repaint_after(Duration::from_millis(50));
                }
            } else {
                ctx.request_repaint_after(due);
            }
        }
    }

    fn open_project(&mut self, mut project: Project) -> Result<(), Box<dyn Error>> {
        let session = project.session();
        if session.try_exists()? {
            self.load_session(&session)?;
            // Older imports wrote a default manifest even for custom hardware.
            if project.images.iter().all(Option::is_none)
                && project.lcd_id.is_none()
                && !project.boot_rom
            {
                project.boot_rom = self.boot_rom;
                project.lcd_id = self.lcd_id;
            }
        } else {
            self.stop_usb_ip();
            self.gdb = None;
            self.release_inputs();
            self.calc = None;
            self.usb_power = UsbPower::Disconnected;
            self.target_speed = Some(1.0);
            self.speed_input = "1".into();
            self.pause_on_lock_up = true;
        }
        [self.internal, self.slot_a, self.slot_b, self.rom] = project.images.clone();
        self.sector3 = project.sector3.clone();
        self.boot_rom = project.boot_rom;
        self.lcd_id = project.lcd_id;
        self.keyboard_revision = project.keyboard_revision;
        self.respect_backlight = project.respect_backlight;
        self.always_on = project.always_on;
        self.statistics = project.statistics;
        self.frame = None;
        self.guest_lcd_visible = false;
        self.session_status = None;
        self.project_preferences_dirty = false;
        self.last_project_save = Some(Instant::now());
        self.library_open = false;
        project.mark_opened();
        self.error = project.save().err().map(|error| error.to_string());
        self.project = Some(project);
        Ok(())
    }

    fn refresh_projects(&mut self) {
        let Some(root) = &self.project_root else {
            self.error = Some(
                "The application directory is unavailable. Projects could not be opened.".into(),
            );
            return;
        };
        match Project::list(root) {
            Ok((projects, warnings)) => {
                self.projects = projects;
                self.project_warnings = warnings;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn draw_library(&mut self, ui: &mut egui::Ui) {
        ui.heading("NumWorks projects");
        if self.projects.is_empty() {
            ui.label("Create a project for your firmware, or import a saved session.");
        }
        let Some(root) = self.project_root.clone() else {
            if let Some(error) = &self.error {
                ui.label(error);
            }
            return;
        };
        let selected = self
            .projects
            .iter()
            .find(|project| Some(&project.directory) == self.selected_project.as_ref())
            .cloned();
        let mut open = None;
        egui::ScrollArea::vertical()
            .max_height(400.0)
            .show(ui, |ui| {
                for project in &self.projects {
                    let row = ui.selectable_label(
                        Some(&project.directory) == self.selected_project.as_ref(),
                        &project.name,
                    );
                    if row.clicked() {
                        self.selected_project = Some(project.directory.clone());
                        self.project_name = project.name.clone();
                    }
                    if row.double_clicked() {
                        open = Some(project.clone());
                    }
                }
            });
        ui.add(egui::TextEdit::singleline(&mut self.project_name).hint_text("Project name"));
        let result = (|| -> Result<(), Box<dyn Error>> {
            let mut create = false;
            let mut import = false;
            ui.horizontal_wrapped(|ui| {
                create = ui.button("Create project").clicked();
                import = ui.button("Import session…").clicked();
            });
            if create {
                open = Some(Project::create(&root, &self.project_name)?);
            }
            let legacy = data_path("session.n120").filter(|path| path.is_file());
            let path = if import {
                pick_file(false, SESSION_FILTER, "n120")?
            } else {
                legacy.filter(|_| ui.button("Import previous automatic session").clicked())
            };
            if let Some(path) = path {
                let bytes = crate::read_image(&path, stm32_emulator::snapshot::MAX_FILE_SIZE)?;
                let name = if self.project_name.trim().is_empty() {
                    path.file_stem()
                        .and_then(|name| name.to_str())
                        .unwrap_or("Imported session")
                } else {
                    &self.project_name
                };
                open = Some(Project::import(&root, name, &bytes)?);
            }
            if let Some(mut project) = selected {
                let mut rename = false;
                let mut duplicate = false;
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Open").clicked() {
                        open = Some(project.clone());
                    }
                    rename = ui.button("Rename").clicked();
                    duplicate = ui.button("Duplicate").clicked();
                    if ui.button("Delete…").clicked() {
                        self.confirm_delete = Some(project.directory.clone());
                    }
                });
                if rename {
                    project.rename(&self.project_name)?;
                    self.refresh_projects();
                }
                if duplicate {
                    let name = if self.project_name == project.name {
                        format!("{} copy", project.name)
                    } else {
                        self.project_name.clone()
                    };
                    let copy = project.duplicate(&root, &name)?;
                    self.selected_project = Some(copy.directory);
                    self.project_name = name;
                    self.refresh_projects();
                }
                if self.confirm_delete.as_ref() == Some(&project.directory) {
                    ui.label(format!(
                        "Delete ‘{}’ and its saved calculator state?",
                        project.name
                    ));
                    if ui.button("Delete project permanently").clicked() {
                        let deleted = project.delete();
                        self.confirm_delete = None;
                        self.selected_project = None;
                        self.refresh_projects();
                        deleted?;
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm_delete = None;
                    }
                }
            }
            if let Some(project) = open {
                self.open_project(project)?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            self.error = Some(error.to_string());
        }
        if let Some(error) = &self.error {
            ui.label(error);
        }
        for warning in &self.project_warnings {
            ui.label(warning);
        }
    }

    fn session_controls(&mut self, ui: &mut egui::Ui) {
        ui.collapsing("Sessions", |ui| {
            if ui
                .add_enabled(self.calc.is_some(), egui::Button::new("Save Session…"))
                .clicked()
            {
                self.file_dialog = Some(FileDialog::SaveSession);
            }
            if ui.button("Load Session…").clicked() {
                self.file_dialog = Some(FileDialog::LoadSession);
            }
            let mut automatic = self.automatic_session;
            if self.project.is_none()
                && ui
                    .checkbox(&mut automatic, "Save a legacy session on exit")
                    .changed()
            {
                let result = (|| -> Result<(), Box<dyn Error>> {
                    let path = settings_path("automatic-session")
                        .ok_or("The application directory is unavailable")?;
                    std::fs::create_dir_all(path.parent().unwrap())?;
                    write_file_atomically(&path, if automatic { b"1" } else { b"0" })?;
                    Ok(())
                })();
                match result {
                    Ok(()) => self.automatic_session = automatic,
                    Err(error) => self.session_status = Some(error.to_string()),
                }
            }
        });
        if let Some(status) = &self.session_status {
            ui.label(status);
        }
    }

    fn controls(&mut self, ui: &mut egui::Ui) {
        let mut action = None;
        ui.heading("Firmware");
        for (index, (name, path)) in [
            ("Internal Flash / DfuSe", &mut self.internal),
            ("External Slot A", &mut self.slot_a),
            ("External Slot B", &mut self.slot_b),
            ("System ROM", &mut self.rom),
            ("Internal sector 3", &mut self.sector3),
        ]
        .into_iter()
        .enumerate()
        {
            if choose(ui, name, path) {
                self.file_dialog = Some(FileDialog::Firmware(index));
            }
        }
        egui::ComboBox::from_label("Boot mode")
            .selected_text(if self.boot_rom {
                "BOOT0"
            } else {
                "Normal Boot"
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.boot_rom, false, "Normal Boot");
                ui.selectable_value(&mut self.boot_rom, true, "BOOT0");
            });
        egui::ComboBox::from_id_salt("lcd_identity")
            .selected_text(format!(
                "LCD ID {:06X}",
                self.lcd_id.unwrap_or(DEFAULT_LCD_ID)
            ))
            .show_ui(ui, |ui| {
                for id in LCD_IDS {
                    ui.selectable_value(&mut self.lcd_id, Some(id), format!("{id:06X}"));
                }
            });
        egui::ComboBox::from_id_salt("keyboard_revision")
            .selected_text(match self.keyboard_revision {
                KeyboardRevision::Auto => "Keyboard: Auto",
                KeyboardRevision::Original => "Keyboard: Original",
                KeyboardRevision::Revised => "Keyboard: Revised",
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.keyboard_revision, KeyboardRevision::Auto, "Auto");
                ui.selectable_value(
                    &mut self.keyboard_revision,
                    KeyboardRevision::Original,
                    "Original",
                );
                ui.selectable_value(
                    &mut self.keyboard_revision,
                    KeyboardRevision::Revised,
                    "Revised",
                );
            });
        if let Some(calc) = &self.calc {
            let pcb = calc.pcb_revision().map_or_else(
                || "blank".into(),
                |revision| format!("{}.{:02}", revision / 100, revision % 100),
            );
            ui.small(format!(
                "Active keyboard: {:?}; PCB {pcb}",
                calc.keyboard_revision()
            ));
        }
        ui.small("Hardware selection applies on Load firmware.");
        if ui.button("Load firmware").clicked() {
            self.load();
        }
        if ui
            .add_enabled(self.calc.is_some(), egui::Button::new("Install DfuSe…"))
            .on_hover_text("Replace the file's addressed Flash bytes in this calculator and pause.")
            .clicked()
        {
            self.file_dialog = Some(FileDialog::InstallDfu);
        }
        self.session_controls(ui);
        ui.separator();
        ui.heading("Emulation");
        if let Some(calc) = &mut self.calc {
            let running = calc.engine().is_running();
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(!running, egui::Button::new("Run")).clicked() {
                    self.error = calc.run(None).err().map(String::from);
                }
                if ui
                    .add_enabled(running, egui::Button::new("Pause"))
                    .clicked()
                {
                    calc.pause();
                }
                if ui
                    .add_enabled(!running, egui::Button::new("Step"))
                    .clicked()
                {
                    self.error = calc.step().err().map(String::from);
                }
                if ui
                    .add_enabled(!running, egui::Button::new("Restart CPU"))
                    .clicked()
                {
                    self.error = calc.restart_cpu().err().map(|error| error.to_string());
                }
                if ui.button("Hardware Reset").clicked() {
                    action = Some(Binding::HardwareReset);
                }
            });
            let boot_pin = match calc.boot_mode() {
                BootMode::Normal => "BOOT0 low",
                BootMode::Boot0 => "BOOT0 high",
            };
            ui.label(format!(
                "{boot_pin} · Reset vectors {:#010x}",
                calc.engine().reset_vector_base()
            ));
            ui.label(calc.status().to_string());
            if ui
                .checkbox(&mut self.pause_on_lock_up, "Pause on CPU lock-up")
                .changed()
            {
                calc.set_pause_on_lock_up(self.pause_on_lock_up);
            }
            if let Some(lock_up) = calc.engine().lock_up() {
                ui.label(lock_up.to_string());
            }
            ui.label("Target virtual speed");
            let mut apply_speed = false;
            ui.horizontal_wrapped(|ui| {
                for preset in ["0.1", "0.5", "1", "2", "10", "100"] {
                    if ui.button(format!("×{preset}")).clicked() {
                        self.speed_input = preset.into();
                        apply_speed = true;
                    }
                }
                if ui.button("Unlimited").clicked() {
                    calc.set_speed(0);
                    self.target_speed = None;
                }
            });
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut self.speed_input).desired_width(90.0));
                apply_speed |= ui.button("Apply speed").clicked();
            });
            if apply_speed {
                let result = self
                    .speed_input
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| "enter a finite speed multiplier greater than zero")
                    .and_then(|multiplier| {
                        calc.set_virtual_speed(multiplier)?;
                        self.target_speed = Some(multiplier);
                        Ok(())
                    });
                self.error = result.err().map(String::from);
            }
            let nominal_hz = f64::from(calc.engine().clock_hz());
            let (cycles_per_second, instructions_per_second) = self.measured_speed;
            ui.label(format!(
                "Actual ×{:.2} / {} · {:.3} M ticks/s",
                cycles_per_second / nominal_hz,
                self.target_speed
                    .map_or_else(|| "Unlimited".into(), |speed| format!("×{speed}")),
                cycles_per_second / 1e6
            ));
            ui.label(format!(
                "Virtual time {:.3} s · {:.3} M instructions/s",
                calc.cycles() as f64 / nominal_hz,
                instructions_per_second / 1e6
            ));
            if let Some(cpu_hz) = calc.core_clock_hz() {
                ui.label(format!(
                    "Guest CPU clock {:.3} MHz",
                    f64::from(cpu_hz) / 1e6
                ));
            }
            if let Some(start) = self.host_start {
                ui.label(format!(
                    "Host elapsed {:.3} s",
                    start.elapsed().as_secs_f64()
                ));
            }
            let cpu = calc.engine().cpu();
            ui.monospace(format!(
                "PC   {:08X}\nMSP  {:08X}\nxPSR {:08X}",
                cpu.pc(),
                cpu.msp(),
                cpu.xpsr()
            ));
            ui.label(format!(
                "{} instructions · {} LCD writes",
                calc.engine().executed(),
                calc.pixel_writes()
            ));
            let (programmed, erases) = calc.flash_activity();
            ui.label(format!(
                "NOR: {programmed} programmed bytes · {erases} erases"
            ));
            if ui.button("Save external Flash…").clicked() {
                self.file_dialog = Some(FileDialog::ExportFlash);
            }
            if ui.button("Save LCD screenshot…").clicked() {
                action = Some(Binding::Screenshot);
            }
            ui.collapsing("Registers", |ui| {
                for (index, value) in cpu.registers().iter().enumerate() {
                    ui.monospace(format!("R{index:02}  {value:08X}"));
                }
            });
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.address)
                        .hint_text("0x08000000")
                        .desired_width(100.0),
                );
                if ui.button("Read word").clicked() {
                    let address = stm32_emulator::profiles::parse_number(&self.address);
                    self.memory = Some(match address {
                        Ok(address) => match calc.read_memory(address, Width::Word) {
                            Ok(value) => format!("{value:#010x}"),
                            Err(error) => error.to_string(),
                        },
                        Err(_) => "Enter a valid address".into(),
                    });
                }
            });
            if let Some(value) = &self.memory {
                ui.monospace(value);
            }
            let mut battery = calc.battery_percent();
            if ui
                .add(egui::Slider::new(&mut battery, 0..=100).text("Battery %"))
                .changed()
            {
                calc.set_battery_percent(battery);
            }
            ui.label(format!(
                "Battery {:.2} V{}",
                calc.battery_voltage(),
                if calc.charger_active() { ", charging" } else { "" }
            ));
            ui.collapsing("USB", |ui| {
                let mut power = calc.usb_power();
                ui.horizontal_wrapped(|ui| {
                    ui.selectable_value(&mut power, UsbPower::Disconnected, "Disconnected");
                    ui.selectable_value(&mut power, UsbPower::Charging, "Charging");
                });
                if power != calc.usb_power() {
                    self.usb_power = power;
                    calc.set_usb_power(power);
                }
                if power == UsbPower::Charging || calc.usb_host_attached() {
                    ui.label(if calc.charger_active() {
                        "Charger active"
                    } else {
                        "Battery full"
                    });
                }
                if let Some(local) = &mut self.local_usb {
                    if local.disconnecting() {
                        ui.label("Disconnecting from this PC…");
                    } else {
                        match &local.connection {
                            Some(connection) => {
                                ui.label(connection.label());
                            }
                            None => {
                                ui.label("Connecting to this PC…");
                            }
                        }
                        if ui.button("Disconnect from this PC").clicked() {
                            local.disconnect();
                        }
                    }
                } else if let Some(server) = &self.usb_ip {
                    let (imported, error) = server.status();
                    ui.label(if imported {
                        "USB/IP client connected"
                    } else if calc.usb_host_attached() {
                        "USB/IP client reading firmware descriptors"
                    } else {
                        "Waiting for a USB/IP client"
                    });
                    ui.monospace(format!("{} · bus 1-1", server.address));
                    if let Some(error) = error {
                        ui.label(error);
                    }
                    if ui.button("Stop server").clicked() {
                        self.usb_ip = None;
                        calc.usb_host_detach();
                    }
                } else {
                    let running = calc.engine().is_running();
                    if ui
                        .add_enabled(running, egui::Button::new("Connect to this PC"))
                        .clicked()
                    {
                        let result = (|| {
                            let server = UsbIp::start(0).map_err(|error| error.to_string())?;
                            let local = LocalUsb::start(server.port)?;
                            self.usb_ip = Some(server);
                            self.local_usb = Some(local);
                            Ok(())
                        })();
                        self.usb_error = result.err();
                    }
                    ui.checkbox(&mut self.usb_lan, "Allow USB/IP clients on the network");
                    if ui
                        .add_enabled(running, egui::Button::new("Start server only"))
                        .clicked()
                    {
                        let interface = if self.usb_lan {
                            Ipv4Addr::UNSPECIFIED
                        } else {
                            Ipv4Addr::LOCALHOST
                        };
                        match UsbIp::listen(interface, 3240) {
                            Ok(server) => {
                                self.usb_ip = Some(server);
                                self.usb_error = None;
                            }
                            Err(error) => {
                                self.usb_error =
                                    Some(format!("Could not start USB/IP on port 3240. {error}"))
                            }
                        }
                    }
                }
                if let Some(error) = &self.usb_error {
                    ui.label(error);
                    local_usb::setup_ui(ui);
                }
            });
            ui.checkbox(&mut self.respect_backlight, "Respect firmware backlight");
            if ui.checkbox(&mut self.always_on, "Always-On Display")
                .on_hover_text("Show retained LCD pixels even while firmware blanks the panel. Guest hardware state is unchanged.")
                .changed() {
                self.frame = None;
            }
            ui.checkbox(&mut self.statistics, "Statistics overlay");
            ui.collapsing("GDB remote debugging", |ui| {
                if let Some(gdb) = &self.gdb {
                    ui.label(if gdb.connected() {
                        "Debugger connected"
                    } else {
                        "Waiting for GDB"
                    });
                    ui.monospace(gdb.address.to_string());
                    if let Some(error) = &gdb.error {
                        ui.label(error);
                    }
                    if ui.button("Stop debugger server").clicked() {
                        calc.debug_engine_mut().clear_debug_points();
                        calc.pause();
                        self.gdb = None;
                    }
                } else {
                    let port = self.gdb_port.get_or_insert_with(|| "3333".into());
                    ui.horizontal(|ui| {
                        ui.label("Local TCP port");
                        ui.add(egui::TextEdit::singleline(port).desired_width(65.0));
                    });
                    if ui.button("Start debugger server").clicked() {
                        match port.trim().parse() {
                            Ok(port) => match Gdb::start(([127, 0, 0, 1], port).into()) {
                                Ok(gdb) => {
                                    self.gdb = Some(gdb);
                                    self.error = None;
                                }
                                Err(error) => {
                                    self.error = Some(format!("Could not start GDB. {error}"))
                                }
                            },
                            Err(_) => self.error = Some("Enter a valid TCP port.".into()),
                        }
                    }
                }
            });
            ui.collapsing("LCD diagnostics", |ui| {
                let lcd = calc.lcd_diagnostics();
                ui.label(format!("N120 panel 0x{:08X}", lcd.id));
                ui.label(format!(
                    "Backlight {:.1}%",
                    calc.backlight_fraction() * 100.0
                ));
                ui.label(format!("LCD updates {:.1}/s", self.display_rates.0))
                    .on_hover_text(
                        "LCD memory-write transfers that changed at least one framebuffer pixel",
                    );
                ui.label(format!("GUI redraws {:.1}/s", self.display_rates.1));
                ui.label(lcd.tearing_signal_hz.map_or_else(
                    || "Tearing signal inactive".into(),
                    |hz| format!("Modeled tearing signal {hz} Hz"),
                ));
                ui.label(match lcd.gamma {
                    GammaStatus::NotProgrammed => "Gamma awaiting firmware configuration",
                    GammaStatus::Incomplete => "Gamma configuration incomplete",
                    GammaStatus::MatchesPanel => "Gamma matches selected panel",
                    GammaStatus::Mismatch => "Gamma does not match selected panel",
                });
                for (index, command) in ["E0", "E1"].into_iter().enumerate() {
                    let len = lcd.gamma_lengths[index];
                    if len != 0 {
                        ui.monospace(format!(
                            "{command} {:02X?}",
                            &lcd.gamma_bytes[index][..len.min(14)]
                        ));
                        if len > 14 {
                            ui.label(format!("{len} bytes received"));
                        }
                    }
                }
            });
            ui.collapsing("LED diagnostics", |ui| {
                let [red, green, blue] = calc.exam_led().map(|duty| duty * 100.0);
                ui.label(format!(
                    "Red {red:.0}% · Green {green:.0}% · Blue {blue:.0}%"
                ));
            });
        } else {
            ui.label("Load an internal Flash image to begin.");
        }
        if let Some(action) = action {
            self.execute_shortcut(action);
        }
        ui.collapsing("Appearance", |ui| {
            let previous = self.appearance;
            ui.checkbox(
                &mut self.appearance.smooth_lcd,
                "Smooth LCD when downscaled",
            );
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.appearance.theme, DesktopTheme::System, "System");
                ui.selectable_value(&mut self.appearance.theme, DesktopTheme::Dark, "Dark");
                ui.selectable_value(&mut self.appearance.theme, DesktopTheme::Light, "Light");
            });
            if previous.theme != self.appearance.theme {
                self.appearance.theme.apply(ui.ctx());
            }
            if previous != self.appearance {
                self.appearance_error = self.appearance.save().err().map(|error| error.to_string());
            }
            if let Some(error) = &self.appearance_error {
                ui.label(error);
            }
        });
        if let Some(error) = &self.error {
            ui.colored_label(Color32::from_rgb(180, 40, 35), error);
        }
        self.binding_settings(ui);
    }

    fn screen(&mut self, ctx: &egui::Context, lcd: Rect) {
        let options = lcd_texture_options(
            self.appearance.smooth_lcd,
            lcd.size() * ctx.pixels_per_point(),
        );
        let filter_changed = self.texture_options != Some(options);
        if filter_changed {
            self.frame = None;
        }
        if let Some(calc) = &self.calc
            && let Some(update) = calc.frame_region(self.frame, &mut self.pixels)
        {
            self.frame = Some(update.revision);
            self.guest_lcd_visible = update.visible;
            let visible = update.visible || self.always_on;
            if !filter_changed && !visible && !self.texture_visible {
                return;
            }
            let pixels = if visible {
                self.pixels
                    .iter()
                    .map(|&pixel| {
                        let [r, g, b] = rgb565(pixel);
                        Color32::from_rgb(r, g, b)
                    })
                    .collect()
            } else {
                vec![LCD_OFF; self.pixels.len()]
            };
            let image = egui::ColorImage::new(update.size, pixels);
            if let Some(texture) = &mut self.texture {
                if filter_changed {
                    texture.set(image, options);
                } else {
                    texture.set_partial(update.origin, image, options);
                }
            } else {
                self.texture = Some(ctx.load_texture("N120 LCD", image, options));
            }
            self.texture_options = Some(options);
            self.texture_visible = visible;
        }
    }

    fn calculator(&mut self, ui: &mut egui::Ui) {
        let available = ui.available_rect_before_wrap().shrink(10.0);
        let scale = (available.width() / ART_SIZE.x)
            .min(available.height() / ART_SIZE.y)
            .max(0.02);
        let body = Rect::from_center_size(available.center(), ART_SIZE * scale);
        let rect = |x, y, width, height| {
            Rect::from_min_size(
                body.min + Vec2::new(x, y) * scale,
                Vec2::new(width, height) * scale,
            )
        };
        let lcd = rect(185.0, 184.0, 792.0, 594.0);
        self.screen(ui.ctx(), lcd);
        let hit = |position| hit_key(Pos2::ZERO + (position - body.min) / scale);
        self.input(ui.ctx(), hit);
        let painter = ui.painter();
        if let Some(skin) = &self.skin {
            painter.image(skin.id(), body, TEXTURE_UV, Color32::WHITE);
        }
        if self.frame.is_some()
            && let Some(texture) = &self.texture
        {
            painter.image(texture.id(), lcd, TEXTURE_UV, Color32::WHITE);
        }
        if let Some(calc) = &self.calc {
            if self.frame.is_some() && self.respect_backlight && !self.always_on {
                let alpha = ((1.0 - calc.backlight_fraction()) * 190.0).round() as u8;
                if alpha != 0 {
                    painter.rect_filled(lcd, 0, Color32::from_black_alpha(alpha));
                }
            }
            let [red, green, blue] = calc.exam_led().map(|level| (level * 255.0).round() as u8);
            let led = rect(563., 25., 34., 28.).center();
            painter.circle_filled(led, 20.0 * scale, Color32::from_gray(116));
            painter.circle_filled(led, 15.0 * scale, Color32::from_rgb(red, green, blue));
            if self.always_on && (!self.guest_lcd_visible || !calc.backlight()) {
                painter.text(
                    lcd.center_bottom() + Vec2::new(0.0, 6.0),
                    egui::Align2::CENTER_TOP,
                    "Always-On Display · firmware display is dark",
                    egui::FontId::proportional(12.0),
                    Color32::WHITE,
                );
            }
            if self.statistics {
                let target = self
                    .target_speed
                    .map_or_else(|| "Unlimited".into(), |rate| format!("×{rate}"));
                let hz = f64::from(calc.engine().clock_hz());
                let text = format!(
                    "×{:.2} / {}   {:.1} M ticks/s\n{:.0} FPS   {:.0} LCD updates/s\nVirtual {:.3} s   Backlight {:.0}%",
                    self.measured_speed.0 / hz,
                    target,
                    self.measured_speed.0 / 1e6,
                    self.display_rates.1,
                    self.display_rates.0,
                    calc.cycles() as f64 / hz,
                    calc.backlight_fraction() * 100.0,
                );
                let galley =
                    painter.layout_no_wrap(text, egui::FontId::monospace(11.0), Color32::WHITE);
                let origin = lcd.min + Vec2::splat(6.0);
                painter.rect_filled(
                    Rect::from_min_size(origin, galley.size()).expand(3.0),
                    4,
                    Color32::from_black_alpha(200),
                );
                painter.galley(origin, galley, Color32::WHITE);
            }
        }
        let hovered = ui.ctx().pointer_hover_pos().and_then(hit);
        for (index, [x, y, width, height]) in keys() {
            let pressed = self.held & (1 << index) != 0;
            if pressed || hovered == Some(index) {
                let alpha = if pressed { 105 } else { 45 };
                painter.rect_filled(
                    rect(x, y, width, height),
                    8,
                    Color32::from_rgba_unmultiplied(39, 130, 225, alpha),
                );
            }
        }
    }
}

impl eframe::App for Desktop {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.with_machine(|app| app.update_status(ctx));
        if let Some(line) = self
            .benchmark
            .as_mut()
            .and_then(|bench| bench.pending_line.take())
        {
            eprintln!("{line}");
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        self.with_machine(|app| app.draw(ui));
        if let Some(dialog) = self.file_dialog.take() {
            if let Err(error) = self.show_file_dialog(dialog) {
                self.error = Some(error.to_string());
            }
            ui.ctx().request_repaint();
        }
    }
}

impl Desktop {
    fn show_file_dialog(&mut self, dialog: FileDialog) -> Result<(), Box<dyn Error>> {
        self.with_machine(|app| app.release_inputs());
        let path = match dialog {
            FileDialog::Firmware(0) => pick_file(
                false,
                "Firmware (*.bin;*.dfu)\0*.bin;*.dfu\0Firmware binary (*.bin)\0*.bin\0DfuSe firmware (*.dfu)\0*.dfu\0All files\0*.*\0\0",
                "bin",
            ),
            FileDialog::Firmware(_) => select_file(false),
            FileDialog::InstallDfu => pick_file(false, "DfuSe firmware (*.dfu)\0*.dfu\0\0", "dfu"),
            FileDialog::LoadSession => pick_file(false, SESSION_FILTER, "n120"),
            FileDialog::SaveSession => pick_file(true, SESSION_FILTER, "n120"),
            FileDialog::ExportFlash => select_file(true),
            FileDialog::Screenshot => pick_file(true, "PNG image (*.png)\0*.png\0\0", "png"),
        };
        let Some(path) = path? else {
            return Ok(());
        };
        match dialog {
            FileDialog::Firmware(index) => {
                *[
                    &mut self.internal,
                    &mut self.slot_a,
                    &mut self.slot_b,
                    &mut self.rom,
                    &mut self.sector3,
                ][index] = Some(path);
            }
            FileDialog::InstallDfu => {
                let bytes = crate::read_image(&path, 16 * 1024 * 1024)?;
                let mut result = None;
                self.with_machine(|app| {
                    result = app.calc.as_mut().map(|calc| calc.install_dfuse(&bytes));
                });
                let written = result.ok_or("Load firmware before installing a DfuSe file")??;
                self.memory = None;
                self.session_status = Some(format!(
                    "Installed {written} bytes. Paused; use Hardware Reset to boot the updated Flash."
                ));
            }
            FileDialog::LoadSession => {
                let bytes = crate::read_image(&path, stm32_emulator::snapshot::MAX_FILE_SIZE)?;
                let calc = Calculator::load_session(&bytes)?;
                self.with_machine(|app| app.restore_session(calc));
                self.session_status = Some("Session restored".into());
            }
            FileDialog::SaveSession => {
                let mut result = None;
                self.with_machine(|app| result = app.calc.as_ref().map(Calculator::save_session));
                if let Some(bytes) = result {
                    write_file_atomically(&path, &bytes?)?;
                    self.session_status = Some("Session saved".into());
                }
            }
            FileDialog::ExportFlash => {
                let mut bytes = None;
                self.with_machine(|app| {
                    bytes = app.calc.as_ref().map(Calculator::external_flash_image)
                });
                if let Some(bytes) = bytes {
                    write_file_atomically(&path, &bytes)?;
                }
            }
            FileDialog::Screenshot => {
                let mut pixels = Vec::new();
                self.with_machine(|app| {
                    if let Some(calc) = &app.calc {
                        calc.frame(None, &mut pixels);
                    }
                });
                if !pixels.is_empty() {
                    save_lcd_png(&path, &pixels)?;
                }
            }
        }
        self.error = None;
        Ok(())
    }

    fn with_machine(&mut self, update: impl FnOnce(&mut Self)) {
        let runner = self.runner.take().expect("desktop machine worker");
        runner.access(self.benchmark.is_some(), |machine| {
            self.calc = machine.calc.take();
            self.usb_ip = machine.usb_ip.take();
            self.gdb = machine.gdb.take();
            if let Some(benchmark) = &mut self.benchmark {
                benchmark.active += std::mem::take(&mut machine.execution);
                benchmark.usb_service += std::mem::take(&mut machine.usb_service);
                benchmark.wait_requested += std::mem::take(&mut machine.wait_requested);
                benchmark.wait_actual += std::mem::take(&mut machine.wait_actual);
                benchmark.ui_wait += std::mem::take(&mut machine.ui_wait);
                benchmark.worker_lock_wait += std::mem::take(&mut machine.worker_lock_wait);
                benchmark.worker_ui_park += runner.take_worker_ui_park();
                benchmark.ui_lock_held += std::mem::take(&mut machine.ui_lock_held);
            }
            update(self);
            machine.calc = self.calc.take();
            machine.usb_ip = self.usb_ip.take();
            machine.gdb = self.gdb.take();
        });
        self.runner = Some(runner);
    }

    fn update_status(&mut self, ctx: &egui::Context) {
        self.poll_usb(ctx);
        self.updates.poll(ctx);
        if self.updates.ready_to_install() {
            if let Some(local) = &mut self.local_usb {
                local.disconnect();
            } else {
                let saved = self.save_on_leave().map_err(|error| error.to_string());
                self.updates.install(ctx, saved);
            }
        }
        if self.pending_firmware && !self.updates.gate_project() {
            self.pending_firmware = false;
            self.load();
        }
        if ctx.input(|input| input.viewport().close_requested())
            && let Some(local) = &mut self.local_usb
        {
            local.disconnect();
            self.close_after_usb = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            return;
        }
        if self.close_after_usb && self.local_usb.is_none() {
            self.close_after_usb = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if ctx.input(|input| input.viewport().close_requested()) {
            if !self.updates.restarting()
                && let Err(error) = self.save_on_leave()
            {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                let message = format!("Automatic session could not be saved. {error}");
                eprintln!("{message}");
                self.error = Some(message);
            }
            return;
        }
        self.poll_periodic_save(ctx);
        if let Some(calc) = &mut self.calc {
            if self.usb_ip.is_some() || self.gdb.is_some() {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
            if !calc.engine().is_running() {
                self.speed_sample = None;
                self.measured_speed = (0.0, 0.0);
                return;
            }
            ctx.request_repaint_after(Duration::from_millis(16));
            if self.sample_generation != Some(calc.reset_generation()) {
                self.sample_generation = Some(calc.reset_generation());
                self.speed_sample = None;
                self.display_sample = None;
                self.measured_speed = (0.0, 0.0);
            }
            let now = Instant::now();
            if let Some(benchmark) = &mut self.benchmark
                && benchmark.sample(calc, now)
            {
                if let Some(smoke) = &self.smoke {
                    smoke.complete.store(true, Ordering::Relaxed);
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            let cycles = calc.cycles();
            let executed = calc.engine().executed();
            let (start, initial_cycles, initial_executed) =
                *self.speed_sample.get_or_insert((now, cycles, executed));
            let elapsed = now.duration_since(start).as_secs_f64();
            if elapsed >= 0.25 {
                self.measured_speed = (
                    cycles.saturating_sub(initial_cycles) as f64 / elapsed,
                    executed.saturating_sub(initial_executed) as f64 / elapsed,
                );
                self.speed_sample = Some((now, cycles, executed));
            }
        } else {
            self.speed_sample = None;
            self.measured_speed = (0.0, 0.0);
        }
    }

    fn poll_usb(&mut self, ctx: &egui::Context) {
        let Some(local) = &mut self.local_usb else {
            return;
        };
        ctx.request_repaint_after(Duration::from_millis(50));
        let (imported, bridge_error) = self.usb_ip.as_ref().map_or((false, None), UsbIp::status);
        loop {
            match local.updates.try_recv() {
                Ok(UsbUpdate::Attached(connection)) => local.connection = Some(connection),
                Ok(UsbUpdate::Finished(result)) => {
                    self.usb_error = bridge_error.or_else(|| result.err());
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    if local.connection.is_some() && !imported {
                        local.disconnect();
                    }
                    return;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.usb_error = Some("The local USB/IP importer stopped unexpectedly.".into());
                    break;
                }
            }
        }
        self.local_usb = None;
        self.stop_usb_ip();
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        let begin = self.benchmark.as_ref().map(|_| Instant::now());
        if !self.startup_confirmed {
            updates::confirm_started();
            self.startup_confirmed = true;
        }
        if self.project_root.is_some() {
            self.updates
                .ui(ui, settings_path("updates.json").as_deref());
        }
        if self.library_open {
            ui.add_enabled_ui(!self.updates.gate_project(), |ui| self.draw_library(ui));
            self.draw_smoke(ui);
            return;
        }
        if self.pending_firmware {
            ui.label("Checking for application updates…");
            return;
        }
        if self.project_root.is_some() {
            let mut back = false;
            ui.horizontal(|ui| {
                back = ui.button("Projects").clicked();
                if let Some(project) = &self.project {
                    ui.strong(&project.name);
                    if ui.button("Save project").clicked() {
                        self.session_status = Some(match self.save_project() {
                            Ok(()) => "Project saved".into(),
                            Err(error) => error.to_string(),
                        });
                    }
                }
            });
            if let Some(project) = &mut self.project {
                let changed = ui
                    .horizontal_wrapped(|ui| {
                        let changed = ui.checkbox(&mut project.autosave, "Save on exit").changed()
                            | ui.checkbox(&mut project.periodic_save, "Save every minute")
                                .changed();
                        if let Some(status) = &self.session_status {
                            ui.label(status);
                        }
                        changed
                    })
                    .inner;
                if changed {
                    self.project_preferences_dirty = true;
                    if let Err(error) = self.write_project_preferences() {
                        self.session_status = Some(error.to_string());
                    }
                }
            }
            if back {
                match self.save_on_leave() {
                    Ok(()) => {
                        self.stop_usb_ip();
                        self.gdb = None;
                        self.release_inputs();
                        self.calc = None;
                        self.frame = None;
                        self.project = None;
                        self.library_open = true;
                        self.refresh_projects();
                        return;
                    }
                    Err(error) => self.error = Some(error.to_string()),
                }
            }
            ui.separator();
        }
        self.gui_frames = self.gui_frames.wrapping_add(1);
        if let Some(calc) = &self.calc {
            let now = Instant::now();
            let changes = calc.lcd_diagnostics().changed_transfers;
            let (start, initial_changes, initial_frames) =
                *self
                    .display_sample
                    .get_or_insert((now, changes, self.gui_frames));
            let elapsed = now.duration_since(start).as_secs_f64();
            if elapsed >= 0.25 {
                self.display_rates = (
                    changes.wrapping_sub(initial_changes) as f64 / elapsed,
                    self.gui_frames.wrapping_sub(initial_frames) as f64 / elapsed,
                );
                self.display_sample = Some((now, changes, self.gui_frames));
            }
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
        egui::Panel::right("controls")
            .default_size(280.0)
            .resizable(true)
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| self.controls(ui));
            });
        egui::CentralPanel::default().show(ui, |ui| self.calculator(ui));
        if let (Some(begin), Some(benchmark)) = (begin, &mut self.benchmark) {
            benchmark.ui_work += begin.elapsed();
        }
        self.draw_smoke(ui);
    }

    fn draw_smoke(&mut self, ui: &mut egui::Ui) {
        if let Some(smoke) = &mut self.smoke {
            let ready = !self.updates.gate_project()
                && (!smoke.boot_firmware
                    || (self.texture.is_some()
                        && self.calc.as_ref().is_some_and(|calc| {
                            calc.pixel_writes() >= (WIDTH * HEIGHT) as u64 && calc.backlight()
                        })));
            if ready {
                smoke.render_count = smoke.render_count.saturating_add(1);
            }
            if smoke.render_count >= 3 && self.benchmark.is_none() {
                smoke.complete.store(true, Ordering::Relaxed);
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            } else if Instant::now() >= smoke.deadline
                || self.calc.as_ref().is_some_and(|calc| {
                    calc.engine().lock_up().is_some()
                        || matches!(calc.status(), stm32_emulator::State::Faulted(_))
                })
            {
                if let Some(calc) = &self.calc {
                    eprintln!("Desktop firmware smoke: {}", calc.status());
                }
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                ui.ctx().request_repaint_after(Duration::from_millis(12));
            }
        }
    }
}

fn optional_image(path: Option<&Path>, max: usize) -> Result<Vec<u8>, Box<dyn Error>> {
    path.map_or_else(|| Ok(Vec::new()), |path| crate::read_image(path, max))
}

fn choose(ui: &mut egui::Ui, name: &str, path: &mut Option<PathBuf>) -> bool {
    let mut select = false;
    ui.horizontal(|ui| {
        select = ui.button(name).clicked();
        if path.is_some() && ui.small_button("Clear").clicked() {
            *path = None;
        }
    });
    if let Some(path) = path {
        ui.label(
            egui::RichText::new(path.file_name().unwrap_or_default().to_string_lossy()).small(),
        );
    }
    select
}

fn select_file(save: bool) -> Result<Option<PathBuf>, String> {
    pick_file(
        save,
        "Firmware binary (*.bin)\0*.bin\0All files\0*.*\0\0",
        "bin",
    )
}

const LCD_OFF: Color32 = Color32::from_rgb(28, 35, 38);

fn lcd_texture_options(smooth: bool, physical_size: Vec2) -> egui::TextureOptions {
    if smooth && (physical_size.x.round() < WIDTH as f32 || physical_size.y.round() < HEIGHT as f32)
    {
        egui::TextureOptions {
            magnification: egui::TextureFilter::Nearest,
            ..egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear))
        }
    } else {
        egui::TextureOptions::NEAREST
    }
}

pub(crate) fn write_file_atomically(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::sync::atomic::AtomicU64;
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let (temp, mut file) = loop {
        let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_extension(format!("n120-{}-{sequence}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    };
    let result = file.write_all(data).and_then(|()| file.sync_all());
    drop(file);
    let result = result.and_then(|()| std::fs::rename(&temp, path));
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}

fn physical_key(key: egui::Key) -> Option<u8> {
    use egui::Key::*;
    Some(match key {
        ArrowLeft => 0,
        ArrowUp => 1,
        ArrowDown => 2,
        ArrowRight => 3,
        F1 => 4,
        Escape => 5,
        Home => 6,
        F2 => 8,
        F3 => 12,
        F4 => 13,
        Backspace | Delete => 17,
        Enter => 52,
        _ => return None,
    })
}

fn text_keys(character: char) -> Vec<u8> {
    const ALPHA: [u8; 26] = [
        18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 36, 37, 38, 39, 40, 42,
        43, 44, 45,
    ];
    if character.is_ascii_alphabetic() {
        let key = ALPHA[(character.to_ascii_lowercase() as u8 - b'a') as usize];
        return if character.is_ascii_uppercase() {
            vec![12, 13, key]
        } else {
            vec![13, key]
        };
    }
    if let Some(index) = "0123456789()+-*/.,".find(character) {
        return vec![
            [
                48, 42, 43, 44, 36, 37, 38, 30, 31, 32, 33, 34, 45, 46, 39, 40, 49, 22,
            ][index],
        ];
    }
    if let Some(index) = ":;\"% ?!\\@".find(character) {
        return vec![13, [14, 15, 16, 17, 46, 48, 49, 50, 51][index]];
    }
    if let Some(index) = "[]{}=<>_".find(character) {
        return vec![12, [18, 19, 20, 21, 27, 28, 29, 46][index]];
    }
    Vec::new()
}

fn hit_key(point: Pos2) -> Option<u8> {
    Key::from_artwork(point.x, point.y).map(Key::index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_and_artwork_events_reach_both_board_revisions() {
        for revision in [KeyboardRevision::Original, KeyboardRevision::Revised] {
            let mut calc = Calculator::boot(&Firmware {
                internal: vec![0, 0, 5, 36, 9, 0, 0, 8, 0xfe, 0xe7],
                keyboard_revision: revision,
                ..Firmware::default()
            })
            .unwrap();
            let bus = calc.debug_engine_mut().bus_mut();
            bus.write(0x5802_44e0, Width::Word, 0b101).unwrap();
            bus.write(0x5802_0000, Width::Word, !(2 << 2)).unwrap();
            let mut desktop = Desktop {
                calc: Some(calc),
                ..Desktop::default()
            };
            let ctx = egui::Context::default();
            for pointer in [false, true] {
                for pressed in [true, false] {
                    let event = if pointer {
                        egui::Event::PointerButton {
                            pos: Pos2::new(277.0, 1120.0),
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        }
                    } else {
                        egui::Event::Key {
                            key: egui::Key::ArrowDown,
                            physical_key: Some(egui::Key::ArrowDown),
                            pressed,
                            repeat: false,
                            modifiers: egui::Modifiers::NONE,
                        }
                    };
                    let mut output = ctx.run_pass(
                        egui::RawInput {
                            events: vec![event],
                            focused: true,
                            ..Default::default()
                        },
                        |ctx| desktop.input(ctx, hit_key),
                    );
                    output.textures_delta.clear();
                    let input = desktop
                        .calc
                        .as_ref()
                        .unwrap()
                        .read_memory(0x5802_0810, Width::Word)
                        .unwrap();
                    let pin = if revision == KeyboardRevision::Revised {
                        11
                    } else {
                        3
                    };
                    assert_eq!(
                        input & (1 << pin) == 0,
                        pressed,
                        "{revision:?}, pointer={pointer}"
                    );
                }
            }
        }
    }

    #[test]
    fn appearance_round_trips_and_applies_an_explicit_theme() {
        let original = Appearance {
            theme: DesktopTheme::Light,
            smooth_lcd: false,
        };
        let saved = serde_json::to_vec(&original).unwrap();
        let loaded: Appearance = serde_json::from_slice(&saved).unwrap();
        assert!(original == loaded);
        assert!(!loaded.smooth_lcd);
        let ctx = egui::Context::default();
        loaded.theme.apply(&ctx);
        assert_eq!(ctx.theme(), egui::Theme::Light);
        let partial: Appearance = serde_json::from_str(r#"{"theme":"dark"}"#).unwrap();
        assert!(partial.smooth_lcd);
        partial.theme.apply(&ctx);
        assert_eq!(ctx.theme(), egui::Theme::Dark);
    }

    #[test]
    fn blank_lcd_skips_texture_updates_until_the_guest_turns_it_on() {
        let mut instructions = [
            0x4800u16, 0x4900, // Command and data addresses.
            0x223a, 0x8002, 0x2255, 0x800a, // RGB565.
            0x222c, 0x8002, 0x22f8, 0x800a, 0xbe00, // Write while blanked.
            0x2211, 0x8002, 0x2229, 0x8002, 0xbe00, // Wake and display on.
            0x222c, 0x8002, 0x22ff, 0x800a, 0xbe00, 0xbf00, // Replace one pixel.
        ];
        let literals = 8 + instructions.len() * 2;
        instructions[0] |= ((literals - 12) / 4) as u16;
        instructions[1] |= ((literals + 4 - 12) / 4) as u16;
        let internal = 0x2405_0000u32
            .to_le_bytes()
            .into_iter()
            .chain(0x0800_0009u32.to_le_bytes())
            .chain(instructions.into_iter().flat_map(u16::to_le_bytes))
            .chain(0x6000_0000u32.to_le_bytes())
            .chain(0x6002_0000u32.to_le_bytes())
            .collect();
        let mut calc = Calculator::boot(&Firmware {
            internal,
            ..Firmware::default()
        })
        .unwrap();
        calc.set_speed(0);
        let mut desktop = Desktop {
            calc: Some(calc),
            ..Desktop::default()
        };
        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(WIDTH as f32, HEIGHT as f32));
        desktop.screen(&ctx, rect);
        let manager = ctx.tex_manager();
        let texture = desktop.texture.as_ref().unwrap().id();
        let take_updates = || {
            let mut delta = manager.write().take_delta();
            let updates = delta.set.remove(&texture).unwrap_or_default();
            delta.clear();
            updates
        };
        assert_eq!(take_updates().len(), 1);
        let advance = |app: &mut Desktop| {
            let calc = app.calc.as_mut().unwrap();
            calc.run(None).unwrap();
            assert!(calc.tick().is_none());
            app.screen(&ctx, rect);
            take_updates()
        };

        assert!(advance(&mut desktop).is_empty());
        assert_eq!(desktop.calc.as_ref().unwrap().pixel_writes(), 1);
        let path = std::env::current_exe()
            .unwrap()
            .with_file_name(format!("n120-lcd-test-{}.png", std::process::id()));
        let mut pixels = Vec::new();
        desktop.calc.as_ref().unwrap().frame(None, &mut pixels);
        save_lcd_png(&path, &pixels).unwrap();
        let png = std::fs::read(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        let captured = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
            .unwrap()
            .into_rgb8();
        assert_eq!(captured.dimensions(), (WIDTH as u32, HEIGHT as u32));
        assert_eq!(captured.get_pixel((WIDTH - 1) as u32, 0).0, [0, 28, 197]);
        assert_eq!(captured.get_pixel(0, 0).0, [0, 0, 0]);
        let wake = advance(&mut desktop);
        assert_eq!(wake.len(), 1);
        let wake = &wake[0];
        assert_eq!(wake.image.size(), [WIDTH, HEIGHT]);
        let egui::ImageData::Color(image) = &wake.image;
        let [r, g, b] = rgb565(0xf8);
        assert_eq!(image.pixels[WIDTH - 1], Color32::from_rgb(r, g, b));
        let partial = advance(&mut desktop);
        assert_eq!(partial.len(), 1);
        let partial = &partial[0];
        assert_eq!(partial.pos, Some([WIDTH - 1, 0]));
        assert_eq!(partial.image.size(), [1, 1]);
    }

    #[test]
    fn atomic_writer_replaces_existing_session_file() {
        let path = std::env::current_exe()
            .unwrap()
            .with_file_name(format!("n120-session-test-{}.n120", std::process::id()));
        write_file_atomically(&path, b"old session").unwrap();
        write_file_atomically(&path, b"new session").unwrap();
        let result = std::fs::read(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(result, b"new session");
    }

    #[test]
    fn periodic_checkpoint_preserves_newer_preferences_and_manual_save() {
        let root = std::env::current_exe()
            .unwrap()
            .with_file_name(format!("n120-project-checkpoint-{}", std::process::id()));
        let mut project = Project::create(&root, "Periodic save").unwrap();
        project.periodic_save = true;
        let calc = Calculator::boot(&Firmware {
            internal: vec![0, 0, 5, 36, 9, 0, 0, 8, 0xfe, 0xe7],
            ..Firmware::default()
        })
        .unwrap();
        let mut desktop = Desktop {
            calc: Some(calc),
            project: Some(project.clone()),
            last_project_save: Some(Instant::now() - Duration::from_secs(61)),
            ..Desktop::default()
        };
        let ctx = egui::Context::default();
        desktop.poll_periodic_save(&ctx);
        assert!(desktop.periodic_save_job.is_some());

        let ram = 0x2400_0100;
        desktop
            .calc
            .as_mut()
            .unwrap()
            .debug_engine_mut()
            .bus_mut()
            .write(ram, Width::Word, 41)
            .unwrap();
        desktop.project.as_mut().unwrap().autosave = false;
        desktop.project_preferences_dirty = true;
        desktop.write_project_preferences().unwrap();
        assert!(desktop.project_preferences_dirty);
        desktop.finish_periodic_save();
        desktop.write_project_preferences().unwrap();
        assert!(!Project::list(&root).unwrap().0[0].autosave);
        let checkpoint =
            Calculator::load_session(&std::fs::read(project.session()).unwrap()).unwrap();
        assert_eq!(checkpoint.read_memory(ram, Width::Word).unwrap(), 0);

        desktop.start_periodic_save().unwrap();
        desktop
            .calc
            .as_mut()
            .unwrap()
            .debug_engine_mut()
            .bus_mut()
            .write(ram, Width::Word, 42)
            .unwrap();
        desktop.save_project().unwrap();
        assert!(desktop.periodic_save_job.is_none());
        let loaded = Calculator::load_session(&std::fs::read(project.session()).unwrap()).unwrap();
        assert_eq!(loaded.read_memory(ram, Width::Word).unwrap(), 42);
        project.delete().unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    #[ignore = "release benchmark with stock firmware in N120_PROJECT_BENCH_FIRMWARE"]
    fn benchmark_periodic_project_checkpoint() {
        let fixture = PathBuf::from(std::env::var_os("N120_PROJECT_BENCH_FIRMWARE").unwrap());
        let root = std::env::current_exe()
            .unwrap()
            .with_file_name(format!("n120-checkpoint-benchmark-{}", std::process::id()));
        let project = Project::create(&root, "Checkpoint benchmark").unwrap();
        let mut calc = Calculator::boot(&Firmware {
            internal: std::fs::read(fixture.join("internal.bin")).unwrap(),
            slot_a: std::fs::read(fixture.join("external.bin")).unwrap(),
            ..Firmware::default()
        })
        .unwrap();
        calc.set_speed(0);
        calc.run(Some(10_000_000)).unwrap();
        while calc.tick().is_some() {}
        let mut desktop = Desktop {
            calc: Some(calc),
            project: Some(project.clone()),
            ..Desktop::default()
        };
        println!("checkpoint,trial,mode,machine_ms,total_ms");
        for trial in 1..=5 {
            let modes = if trial % 2 == 1 {
                ["synchronous", "background"]
            } else {
                ["background", "synchronous"]
            };
            let mut previous = None;
            for mode in modes {
                let start = Instant::now();
                let machine_time = if mode == "synchronous" {
                    desktop.save_project().unwrap();
                    start.elapsed()
                } else {
                    desktop.start_periodic_save().unwrap();
                    let capture = start.elapsed();
                    desktop.finish_periodic_save();
                    assert!(desktop.session_status.is_none());
                    capture
                };
                let total = start.elapsed();
                let saved = std::fs::read(project.session()).unwrap();
                assert!(saved.len() > 8 * 1024 * 1024);
                if let Some(first) = previous.take() {
                    assert!(saved == first);
                } else {
                    previous = Some(saved);
                }
                println!(
                    "checkpoint,{trial},{mode},{:.3},{:.3}",
                    machine_time.as_secs_f64() * 1000.0,
                    total.as_secs_f64() * 1000.0
                );
            }
        }
        project.delete().unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn project_restores_saved_hardware_choices_with_a_running_session() {
        let root = std::env::current_exe()
            .unwrap()
            .with_file_name(format!("n120-project-hardware-{}", std::process::id()));
        let project = Project::create(&root, "Hardware choices").unwrap();
        let running_lcd = LCD_IDS
            .into_iter()
            .find(|id| *id != DEFAULT_LCD_ID)
            .unwrap();
        let calc = Calculator::boot(&Firmware {
            internal: vec![0, 0, 5, 36, 9, 0, 0, 8, 0xfe, 0xe7],
            lcd_id: Some(running_lcd),
            ..Firmware::default()
        })
        .unwrap();
        let lcd_id = DEFAULT_LCD_ID;
        let mut desktop = Desktop {
            calc: Some(calc),
            project: Some(project),
            boot_rom: true,
            lcd_id: Some(lcd_id),
            ..Desktop::default()
        };
        desktop.calc.as_mut().unwrap().run(None).unwrap();
        desktop.save_project().unwrap();
        let mut saved = Project::list(&root).unwrap().0.pop().unwrap();
        let mut restored = Desktop::default();
        restored.open_project(saved.clone()).unwrap();

        assert!(restored.boot_rom);
        assert_eq!(restored.lcd_id, Some(lcd_id));
        let resumed = restored.calc.as_ref().unwrap();
        assert!(resumed.engine().is_running());
        assert_eq!(resumed.boot_mode(), BootMode::Normal);
        assert_eq!(resumed.lcd_diagnostics().id, running_lcd);

        // Older imported manifests did not capture hardware preferences.
        saved.boot_rom = false;
        saved.lcd_id = None;
        saved.save().unwrap();
        restored.open_project(saved.clone()).unwrap();
        let migrated = Project::list(&root).unwrap().0.pop().unwrap();
        migrated.delete().unwrap();
        std::fs::remove_dir(root).unwrap();
        assert_eq!(migrated.lcd_id, Some(running_lcd));
        assert_eq!(restored.lcd_id, Some(running_lcd));
    }

    #[test]
    fn key_bindings_round_trip_and_reject_reassigning_a_bound_key() {
        let mut bindings = Bindings::default();
        let key = egui::Key::F5;
        assert!(bindings.assign(key, Binding::Calculator(42)).is_err());
        assert_eq!(bindings.0.remove(&key), Some(Binding::RunPause));
        bindings.assign(key, Binding::Calculator(42)).unwrap();
        bindings.assign(egui::Key::K, Binding::RunPause).unwrap();
        bindings.0.remove(&egui::Key::Delete);
        let encoded = bindings.encode();
        assert_eq!(Bindings::decode(&encoded).unwrap().0, bindings.0);
        assert!(Bindings::decode(&format!("{encoded}F5\tStep\n")).is_err());
        assert!(Bindings::decode(&format!("{encoded}F9\tUnknown\n")).is_err());
    }

    #[test]
    fn lcd_smoothing_only_runs_below_native_size_when_enabled() {
        let small = Vec2::new(117.0, 89.0);
        assert_eq!(
            lcd_texture_options(true, small).mipmap_mode,
            Some(egui::TextureFilter::Linear)
        );
        assert_eq!(
            lcd_texture_options(false, small),
            egui::TextureOptions::NEAREST
        );
        assert_eq!(
            lcd_texture_options(true, Vec2::new(320.0, 240.0)),
            egui::TextureOptions::NEAREST
        );
    }

    #[test]
    fn artwork_clicks_match_matrix_switches() {
        for (index, [x, y, w, h]) in keys() {
            assert_eq!(hit_key(Pos2::new(x + w / 2.0, y + h / 2.0)), Some(index));
        }
        assert_eq!(hit_key(Pos2::new(277.0, 1030.0)), None);
        assert_eq!(hit_key(Pos2::new(500.0, 500.0)), None);
    }
}
