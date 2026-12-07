use eframe::egui::{self, Color32, Pos2, Rect, Vec2};
use numworks::{BootMode, SessionCapture, UsbPower};
use numworks::{
    Calculator, DEFAULT_LCD_ID, Firmware, GammaStatus, HEIGHT, Key, KeyboardRevision, LCD_IDS,
    WIDTH, artwork_keys as keys,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    error::Error,
    io::Write,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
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
    System,
    #[default]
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
        desktop_style(ctx);
    }
}

fn desktop_style(ctx: &egui::Context) {
    let accent = Color32::from_rgb(89, 158, 255);
    let mut dark = egui::Visuals::dark();
    dark.panel_fill = Color32::from_rgb(17, 22, 30);
    dark.window_fill = Color32::from_rgb(27, 35, 46);
    dark.faint_bg_color = Color32::from_rgb(30, 39, 51);
    dark.extreme_bg_color = Color32::from_rgb(13, 18, 25);
    dark.widgets.active.bg_fill = accent;
    dark.widgets.hovered.bg_fill = Color32::from_rgb(46, 74, 106);
    dark.widgets.inactive.corner_radius = 8.into();
    dark.widgets.hovered.corner_radius = 8.into();
    dark.widgets.active.corner_radius = 8.into();
    dark.window_corner_radius = 14.into();
    dark.selection.bg_fill = accent.gamma_multiply(0.35);
    ctx.set_visuals_of(egui::Theme::Dark, dark);

    let mut light = egui::Visuals::light();
    light.panel_fill = Color32::from_rgb(244, 247, 251);
    light.window_fill = Color32::WHITE;
    light.faint_bg_color = Color32::from_rgb(230, 236, 244);
    light.widgets.active.bg_fill = accent;
    light.widgets.inactive.corner_radius = 8.into();
    light.widgets.hovered.corner_radius = 8.into();
    light.widgets.active.corner_radius = 8.into();
    light.window_corner_radius = 14.into();
    light.selection.bg_fill = accent.gamma_multiply(0.28);
    ctx.set_visuals_of(egui::Theme::Light, light);
    for theme in [egui::Theme::Dark, egui::Theme::Light] {
        ctx.style_mut_of(theme, |style| {
            style.spacing.item_spacing = Vec2::new(10.0, 10.0);
            style.spacing.button_padding = Vec2::new(12.0, 7.0);
        });
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ToolPanel {
    #[default]
    Closed,
    Project,
    Display,
    Connections,
    Debugger,
    Diagnostics,
    Preferences,
}

impl ToolPanel {
    const ALL: [(Self, &'static str); 6] = [
        (Self::Project, "Project"),
        (Self::Display, "Display & input"),
        (Self::Connections, "Connections"),
        (Self::Debugger, "Debugger"),
        (Self::Diagnostics, "Diagnostics"),
        (Self::Preferences, "Preferences"),
    ];

    fn title(self) -> &'static str {
        Self::ALL
            .iter()
            .find_map(|(panel, title)| (*panel == self).then_some(*title))
            .unwrap_or("")
    }
}

#[derive(Clone)]
enum ProjectDialog {
    Create,
    Rename(PathBuf),
    Duplicate(PathBuf),
    Delete(PathBuf),
}

enum LibraryAction {
    Open(PathBuf),
    Create,
    Rename(PathBuf),
    Duplicate(PathBuf),
    Delete(PathBuf),
    Import,
    ImportLegacy,
}

#[derive(Clone, Copy, Default)]
struct MachineView {
    loaded: bool,
    running: bool,
    clock_hz: u32,
    lcd_transfers: u64,
    cycles: u64,
    backlight_fraction: f32,
    backlight_on: bool,
    led: [f32; 3],
}

enum WorkspaceCommand {
    Shortcut(Binding),
    RestartCpu,
    Speed(Option<f64>),
    SaveProject,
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
            theme: DesktopTheme::Dark,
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
        screenshot_requested: false,
        screenshot_done: Arc::new(AtomicBool::new(false)),
    });
    let app_smoke = smoke.clone();
    let smoke_size = smoke_test
        .then(|| std::env::var("N120_SMOKE_SIZE").ok())
        .flatten()
        .and_then(|value| {
            let (width, height) = value.split_once('x')?;
            Some([width.parse::<f32>().ok()?, height.parse::<f32>().ok()?])
        });
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("io.github.Dotmazy.N120Emulator")
            .with_inner_size(smoke_size.unwrap_or([1280.0, 840.0]))
            .with_min_inner_size([900.0, 640.0]),
        ..Default::default()
    };
    eframe::run_native(
        "N120 Calculator Emulator",
        options,
        Box::new(move |creation| {
            if smoke_test
                && let Ok(scale) = std::env::var("N120_SMOKE_SCALE")
                && let Ok(scale) = scale.parse::<f32>()
                && (1.0..=2.0).contains(&scale)
            {
                creation.egui_ctx.set_pixels_per_point(scale);
            }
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
                device_zoom: 1.0,
                ..Desktop::default()
            };
            app.appearance.theme.apply(&creation.egui_ctx);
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
            if smoke_test && std::env::var("N120_SMOKE_THEME").is_ok_and(|theme| theme == "light") {
                app.appearance.theme = DesktopTheme::Light;
                app.appearance.theme.apply(&creation.egui_ctx);
            }
            if smoke_test && let Ok(panel) = std::env::var("N120_SMOKE_PANEL") {
                app.tool_panel = match panel.as_str() {
                    "project" => ToolPanel::Project,
                    "display" => ToolPanel::Display,
                    "connections" => ToolPanel::Connections,
                    "debugger" => ToolPanel::Debugger,
                    "diagnostics" => ToolPanel::Diagnostics,
                    "preferences" => ToolPanel::Preferences,
                    _ => ToolPanel::Closed,
                };
            }
            if app.smoke.as_ref().is_some_and(|smoke| smoke.boot_firmware) {
                let error = app
                    .error
                    .clone()
                    .unwrap_or_else(|| "failed to load firmware".into());
                let calc = app.calc.as_mut().ok_or(error)?;
                if let Some(Some(multiplier)) = bench_target {
                    calc.set_virtual_speed(multiplier)?;
                    app.target_speed = Some(multiplier);
                } else {
                    calc.set_speed(0);
                    app.target_speed = None;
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
    screenshot_requested: bool,
    screenshot_done: Arc<AtomicBool>,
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
    ImportProject,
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
    project_saved: HashSet<PathBuf>,
    project_search: String,
    project_dialog: Option<ProjectDialog>,
    project_name: String,
    tool_panel: ToolPanel,
    device_zoom: f32,
    device_body: Option<(Rect, f32)>,
    lcd_render_size: Vec2,
    view: MachineView,
    workspace_commands: Vec<WorkspaceCommand>,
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
                egui::Event::Text(text)
                    if !std::mem::take(&mut suppress_bound_text)
                        && !entering_text
                        && !modifiers.ctrl
                        && !modifiers.command =>
                {
                    for character in text.chars() {
                        self.text.extend(text_keys(character));
                        self.text.truncate(128);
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
        ui.group(|ui| {
            ui.heading("Key bindings");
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
        self.device_body = None;
        self.device_zoom = 1.0;
        self.tool_panel = ToolPanel::Closed;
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
                self.project_saved = projects
                    .iter()
                    .filter(|project| project.session().is_file())
                    .map(|project| project.directory.clone())
                    .collect();
                self.projects = projects;
                self.project_warnings = warnings;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn draw_library(&mut self, ui: &mut egui::Ui) {
        let rect = ui.available_rect_before_wrap();
        let background = if ui.visuals().dark_mode {
            Color32::from_rgb(17, 22, 30)
        } else {
            Color32::from_rgb(244, 247, 251)
        };
        ui.painter()
            .rect_filled(ui.available_rect_before_wrap(), 0, background);
        egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(30, 20))
            .show(ui, |ui| {
                self.draw_library_content(ui);
            });
        ui.painter().text(
            rect.left_bottom() + Vec2::new(30.0, -12.0),
            egui::Align2::LEFT_BOTTOM,
            format!("Version {}", env!("CARGO_PKG_VERSION")),
            egui::FontId::proportional(12.0),
            ui.visuals().weak_text_color(),
        );
    }

    fn draw_library_content(&mut self, ui: &mut egui::Ui) {
        let mut action = None;
        ui.add_space(12.0);
        if ui.available_width() < 950.0 {
            ui.vertical(|ui| {
                library_title(ui);
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| self.library_header_actions(ui, &mut action));
            });
        } else {
            ui.horizontal(|ui| {
                library_title(ui);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.library_header_actions(ui, &mut action);
                });
            });
        }
        ui.add_space(18.0);
        ui.add_sized(
            [ui.available_width().min(360.0), 34.0],
            egui::TextEdit::singleline(&mut self.project_search).hint_text("Search projects"),
        );
        ui.add_space(12.0);
        let query = self.project_search.trim().to_lowercase();
        let visible: Vec<_> = self
            .projects
            .iter()
            .filter(|project| project.name.to_lowercase().contains(&query))
            .cloned()
            .collect();
        ui.label(
            egui::RichText::new(format!("RECENT PROJECTS  ·  {}", visible.len()))
                .strong()
                .weak(),
        );
        ui.add_space(4.0);
        if visible.is_empty() {
            egui::Frame::group(ui.style())
                .inner_margin(24)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width().max(300.0));
                    ui.label(
                        egui::RichText::new(if self.projects.is_empty() {
                            "Your library is ready"
                        } else {
                            "No projects found"
                        })
                        .size(22.0)
                        .strong(),
                    );
                    ui.label(if self.projects.is_empty() {
                        "Create a project for your firmware, or import a saved session."
                    } else {
                        "Try another name or clear the search."
                    });
                    if self.projects.is_empty() && ui.button("Create your first project").clicked()
                    {
                        action = Some(LibraryAction::Create);
                    }
                });
        } else {
            egui::ScrollArea::vertical().show(ui, |ui| {
                let columns = if ui.available_width() >= 930.0 {
                    3
                } else if ui.available_width() >= 590.0 {
                    2
                } else {
                    1
                };
                ui.columns(columns, |columns_ui| {
                    for (index, project) in visible.iter().enumerate() {
                        let card_ui = &mut columns_ui[index % columns];
                        let surface = if card_ui.visuals().dark_mode {
                            Color32::from_rgb(27, 35, 46)
                        } else {
                            Color32::WHITE
                        };
                        egui::Frame::group(card_ui.style())
                            .fill(surface)
                            .corner_radius(14)
                            .inner_margin(16)
                            .show(card_ui, |ui| {
                                ui.set_min_height(160.0);
                                ui.label(egui::RichText::new(&project.name).size(19.0).strong());
                                ui.label(
                                    egui::RichText::new(project_last_opened(project.last_opened))
                                        .weak(),
                                );
                                ui.add_space(4.0);
                                let firmware = project.images[0]
                                    .as_ref()
                                    .and_then(|path| path.file_name())
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| "No internal firmware selected".into());
                                ui.label(format!("Firmware: {firmware}"));
                                ui.label(if self.project_saved.contains(&project.directory) {
                                    "Saved calculator state"
                                } else {
                                    "No saved state yet"
                                });
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    if ui.button("Open project").clicked() {
                                        action =
                                            Some(LibraryAction::Open(project.directory.clone()));
                                    }
                                    ui.menu_button("More", |ui| {
                                        if ui.button("Rename…").clicked() {
                                            action = Some(LibraryAction::Rename(
                                                project.directory.clone(),
                                            ));
                                            ui.close();
                                        }
                                        if ui.button("Duplicate…").clicked() {
                                            action = Some(LibraryAction::Duplicate(
                                                project.directory.clone(),
                                            ));
                                            ui.close();
                                        }
                                        ui.separator();
                                        if ui.button("Delete…").clicked() {
                                            action = Some(LibraryAction::Delete(
                                                project.directory.clone(),
                                            ));
                                            ui.close();
                                        }
                                    });
                                });
                            });
                        card_ui.add_space(12.0);
                    }
                });
            });
        }
        if data_path("session.n120").is_some_and(|path| path.is_file())
            && ui
                .small_button("Import previous automatic session")
                .clicked()
        {
            action = Some(LibraryAction::ImportLegacy);
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        for warning in &self.project_warnings {
            ui.colored_label(ui.visuals().warn_fg_color, warning);
        }
        if let Some(action) = action {
            self.library_action(action);
        }
        self.draw_project_dialog(ui.ctx());
    }

    fn library_header_actions(&mut self, ui: &mut egui::Ui, action: &mut Option<LibraryAction>) {
        if ui.button("Preferences").clicked() {
            self.tool_panel = if self.tool_panel == ToolPanel::Preferences {
                ToolPanel::Closed
            } else {
                ToolPanel::Preferences
            };
        }
        if ui.button("Import session…").clicked() {
            *action = Some(LibraryAction::Import);
        }
        if ui
            .add(
                egui::Button::new(egui::RichText::new("+  New project").color(Color32::WHITE))
                    .fill(Color32::from_rgb(45, 105, 187)),
            )
            .clicked()
        {
            *action = Some(LibraryAction::Create);
        }
    }

    fn library_action(&mut self, action: LibraryAction) {
        let duplicate = matches!(&action, LibraryAction::Duplicate(_));
        let rename = matches!(&action, LibraryAction::Rename(_));
        match action {
            LibraryAction::Open(path) => {
                let result = (|| -> Result<(), Box<dyn Error>> {
                    let project = self
                        .projects
                        .iter()
                        .find(|project| project.directory == path)
                        .ok_or("Project no longer exists")?
                        .clone();
                    self.open_project(project)
                })();
                if let Err(error) = result {
                    self.error = Some(error.to_string());
                }
            }
            LibraryAction::Create => {
                self.project_name = "New project".into();
                self.project_dialog = Some(ProjectDialog::Create);
                self.error = None;
            }
            LibraryAction::Rename(path)
            | LibraryAction::Duplicate(path)
            | LibraryAction::Delete(path) => {
                if let Some(project) = self
                    .projects
                    .iter()
                    .find(|project| project.directory == path)
                {
                    self.project_name = if duplicate {
                        format!("{} copy", project.name)
                    } else {
                        project.name.clone()
                    };
                }
                self.project_dialog = Some(if rename {
                    ProjectDialog::Rename(path)
                } else if duplicate {
                    ProjectDialog::Duplicate(path)
                } else {
                    ProjectDialog::Delete(path)
                });
                self.error = None;
            }
            LibraryAction::Import => self.file_dialog = Some(FileDialog::ImportProject),
            LibraryAction::ImportLegacy => {
                let result = (|| -> Result<(), Box<dyn Error>> {
                    let root = self
                        .project_root
                        .as_ref()
                        .ok_or("Project directory unavailable")?;
                    let path = data_path("session.n120").ok_or("Previous session unavailable")?;
                    let bytes = crate::read_image(&path, stm32_emulator::snapshot::MAX_FILE_SIZE)?;
                    let project = Project::import(root, "Previous session", &bytes)?;
                    self.refresh_projects();
                    self.open_project(project)
                })();
                if let Err(error) = result {
                    self.error = Some(error.to_string());
                }
            }
        }
    }

    fn draw_project_dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = self.project_dialog.clone() else {
            return;
        };
        let (title, destructive) = match &dialog {
            ProjectDialog::Create => ("Create project", false),
            ProjectDialog::Rename(_) => ("Rename project", false),
            ProjectDialog::Duplicate(_) => ("Duplicate project", false),
            ProjectDialog::Delete(_) => ("Delete project", true),
        };
        let mut confirm = false;
        let mut cancel = false;
        let mut open = true;
        egui::Window::new(title)
            .fade_in(false)
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(420.0)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                if destructive {
                    ui.label(format!(
                        "Delete ‘{}’ and its saved calculator state? This cannot be undone.",
                        self.project_name
                    ));
                } else {
                    ui.label("Project name");
                    ui.add_sized(
                        [ui.available_width(), 34.0],
                        egui::TextEdit::singleline(&mut self.project_name),
                    );
                    confirm = ui.input(|input| input.key_pressed(egui::Key::Enter));
                }
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    cancel = ui.button("Cancel").clicked();
                    let label = if destructive {
                        "Delete permanently"
                    } else {
                        title
                    };
                    confirm |= ui
                        .add(
                            egui::Button::new(egui::RichText::new(label).color(Color32::WHITE))
                                .fill(if destructive {
                                    Color32::from_rgb(170, 53, 53)
                                } else {
                                    Color32::from_rgb(45, 105, 187)
                                }),
                        )
                        .clicked();
                });
                if let Some(error) = &self.error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
            });
        if !open || cancel || ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.project_dialog = None;
            return;
        }
        if !confirm {
            return;
        }
        let result = (|| -> Result<(), Box<dyn Error>> {
            let root = self
                .project_root
                .as_ref()
                .ok_or("Project directory unavailable")?;
            match dialog {
                ProjectDialog::Create => {
                    let project = Project::create(root, &self.project_name)?;
                    self.refresh_projects();
                    self.open_project(project)?;
                }
                ProjectDialog::Rename(path) => {
                    let mut project = self
                        .projects
                        .iter()
                        .find(|project| project.directory == path)
                        .ok_or("Project no longer exists")?
                        .clone();
                    project.rename(&self.project_name)?;
                    self.refresh_projects();
                }
                ProjectDialog::Duplicate(path) => {
                    let project = self
                        .projects
                        .iter()
                        .find(|project| project.directory == path)
                        .ok_or("Project no longer exists")?
                        .clone();
                    project.duplicate(root, &self.project_name)?;
                    self.refresh_projects();
                }
                ProjectDialog::Delete(path) => {
                    let project = self
                        .projects
                        .iter()
                        .find(|project| project.directory == path)
                        .ok_or("Project no longer exists")?
                        .clone();
                    project.delete()?;
                    self.refresh_projects();
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.project_dialog = None;
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn session_controls(&mut self, ui: &mut egui::Ui) {
        ui.group(|ui| {
            ui.heading("Sessions");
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
        if self.tool_panel == ToolPanel::Project {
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
                    ui.selectable_value(
                        &mut self.keyboard_revision,
                        KeyboardRevision::Auto,
                        "Auto",
                    );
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
                .on_hover_text(
                    "Replace the file's addressed Flash bytes in this calculator and pause.",
                )
                .clicked()
            {
                self.file_dialog = Some(FileDialog::InstallDfu);
            }
            self.session_controls(ui);
            if let Some(project) = &mut self.project {
                ui.separator();
                ui.heading("Project saving");
                let changed = ui.checkbox(&mut project.autosave, "Save on exit").changed()
                    | ui.checkbox(&mut project.periodic_save, "Save every minute")
                        .changed();
                if changed {
                    self.project_preferences_dirty = true;
                    if let Err(error) = self.write_project_preferences() {
                        self.session_status = Some(error.to_string());
                    }
                }
            }
            ui.separator();
        }
        if self.tool_panel == ToolPanel::Diagnostics {
            ui.heading("Emulation");
        }
        if let Some(calc) = &mut self.calc {
            if self.tool_panel == ToolPanel::Diagnostics {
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
                    if calc.charger_active() {
                        ", charging"
                    } else {
                        ""
                    }
                ));
            }
            if self.tool_panel == ToolPanel::Connections {
                ui.group(|ui| {
                    ui.heading("USB");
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
                                    self.usb_error = Some(format!(
                                        "Could not start USB/IP on port 3240. {error}"
                                    ))
                                }
                            }
                        }
                    }
                    if let Some(error) = &self.usb_error {
                        ui.label(error);
                        local_usb::setup_ui(ui);
                    }
                });
            }
            if self.tool_panel == ToolPanel::Display {
                ui.checkbox(&mut self.respect_backlight, "Respect firmware backlight");
                if ui.checkbox(&mut self.always_on, "Always-On Display")
                .on_hover_text("Show retained LCD pixels even while firmware blanks the panel. Guest hardware state is unchanged.")
                .changed() {
                self.frame = None;
            }
                ui.checkbox(&mut self.statistics, "Statistics overlay");
            }
            if self.tool_panel == ToolPanel::Debugger {
                ui.group(|ui| {
                    ui.heading("GDB remote debugging");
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
            }
            if self.tool_panel == ToolPanel::Diagnostics {
                ui.group(|ui| {
                    ui.heading("LCD diagnostics");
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
                ui.group(|ui| {
                    ui.heading("LED diagnostics");
                    let [red, green, blue] = calc.exam_led().map(|duty| duty * 100.0);
                    ui.label(format!(
                        "Red {red:.0}% · Green {green:.0}% · Blue {blue:.0}%"
                    ));
                });
            }
        } else {
            if self.tool_panel != ToolPanel::Project && self.tool_panel != ToolPanel::Preferences {
                ui.label("Load an internal Flash image to begin.");
            }
        }
        if self.tool_panel == ToolPanel::Preferences {
            ui.group(|ui| {
                ui.heading("Appearance");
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
                    self.appearance_error =
                        self.appearance.save().err().map(|error| error.to_string());
                }
                if let Some(error) = &self.appearance_error {
                    ui.label(error);
                }
            });
            if let Some(error) = &self.error {
                ui.colored_label(Color32::from_rgb(180, 40, 35), error);
            }
        }
        if self.tool_panel == ToolPanel::Display {
            self.binding_settings(ui);
        }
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

    fn calculator(&mut self, ui: &mut egui::Ui, viewport: Vec2) {
        let fit = ((viewport.x - 48.0) / ART_SIZE.x)
            .min((viewport.y - 48.0) / ART_SIZE.y)
            .max(0.02);
        let scale = fit * self.device_zoom.clamp(1.0, 2.0);
        let body_size = ART_SIZE * scale;
        let content_size = Vec2::new(body_size.x.max(viewport.x), body_size.y.max(viewport.y));
        let (content, _) = ui.allocate_exact_size(content_size, egui::Sense::hover());
        let body = Rect::from_center_size(content.center(), body_size);
        let rect = |x, y, width, height| {
            Rect::from_min_size(
                body.min + Vec2::new(x, y) * scale,
                Vec2::new(width, height) * scale,
            )
        };
        let lcd = rect(185.0, 184.0, 792.0, 594.0);
        self.lcd_render_size = lcd.size();
        self.device_body = Some((body, scale));
        let hit = |position| hit_key(Pos2::ZERO + (position - body.min) / scale);
        let painter = ui.painter();
        if let Some(skin) = &self.skin {
            painter.image(skin.id(), body, TEXTURE_UV, Color32::WHITE);
        }
        if self.frame.is_some()
            && let Some(texture) = &self.texture
        {
            painter.image(texture.id(), lcd, TEXTURE_UV, Color32::WHITE);
        }
        if self.view.loaded {
            if self.frame.is_some() && self.respect_backlight && !self.always_on {
                let alpha = ((1.0 - self.view.backlight_fraction) * 190.0).round() as u8;
                if !self.view.backlight_on {
                    painter.rect_filled(lcd, 0, LCD_OFF);
                } else if alpha != 0 {
                    painter.rect_filled(lcd, 0, Color32::from_black_alpha(alpha));
                }
            }
            let [red, green, blue] = self.view.led.map(|level| (level * 255.0).round() as u8);
            let led = rect(563., 25., 34., 28.).center();
            painter.circle_filled(led, 20.0 * scale, Color32::from_gray(116));
            painter.circle_filled(led, 15.0 * scale, Color32::from_rgb(red, green, blue));
            if self.always_on && (!self.guest_lcd_visible || !self.view.backlight_on) {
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
                let hz = f64::from(self.view.clock_hz);
                let text = format!(
                    "×{:.2} / {}   {:.1} M ticks/s\n{:.0} FPS   {:.0} LCD updates/s\nVirtual {:.3} s   Backlight {:.0}%",
                    self.measured_speed.0 / hz,
                    target,
                    self.measured_speed.0 / 1e6,
                    self.display_rates.1,
                    self.display_rates.0,
                    self.view.cycles as f64 / hz,
                    self.view.backlight_fraction * 100.0,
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
        self.with_machine(|app| {
            app.update_status(ctx);
            app.capture_machine_view(ctx);
        });
        if let Some(line) = self
            .benchmark
            .as_mut()
            .and_then(|bench| bench.pending_line.take())
        {
            eprintln!("{line}");
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        if self.library_open || self.pending_firmware {
            self.with_machine(|app| app.draw(ui));
        } else {
            self.draw(ui);
            let commands = std::mem::take(&mut self.workspace_commands);
            if !commands.is_empty() {
                self.with_machine(|app| app.apply_workspace_commands(commands));
            }
            if let Some((body, scale)) = self.device_body {
                self.with_machine(|app| {
                    app.input(ui.ctx(), |point| {
                        hit_key(Pos2::ZERO + (point - body.min) / scale)
                    });
                    app.draw_smoke(ui);
                });
            }
        }
        if let Some(dialog) = self.file_dialog.take() {
            if let Err(error) = self.show_file_dialog(dialog) {
                self.error = Some(error.to_string());
            }
            ui.ctx().request_repaint();
        }
    }
}

impl Desktop {
    fn capture_machine_view(&mut self, ctx: &egui::Context) {
        self.view = self
            .calc
            .as_ref()
            .map_or_else(MachineView::default, |calc| MachineView {
                loaded: true,
                running: calc.engine().is_running(),
                clock_hz: calc.engine().clock_hz(),
                lcd_transfers: calc.lcd_diagnostics().changed_transfers,
                cycles: calc.cycles(),
                backlight_fraction: calc.backlight_fraction(),
                backlight_on: calc.backlight(),
                led: calc.exam_led(),
            });
        if self.view.loaded {
            let size = if self.lcd_render_size.x > 0.0 && self.lcd_render_size.y > 0.0 {
                self.lcd_render_size
            } else {
                Vec2::new(WIDTH as f32, HEIGHT as f32)
            };
            self.screen(ctx, Rect::from_min_size(Pos2::ZERO, size));
        }
    }

    fn apply_workspace_commands(&mut self, commands: Vec<WorkspaceCommand>) {
        for command in commands {
            match command {
                WorkspaceCommand::Shortcut(binding) => self.execute_shortcut(binding),
                WorkspaceCommand::RestartCpu => {
                    if let Some(calc) = &mut self.calc {
                        self.error = calc.restart_cpu().err().map(|error| error.to_string());
                    }
                }
                WorkspaceCommand::Speed(speed) => {
                    if let Some(calc) = &mut self.calc {
                        let result = if let Some(multiplier) = speed {
                            calc.set_virtual_speed(multiplier).map(|()| {
                                self.target_speed = Some(multiplier);
                                self.speed_input = multiplier.to_string();
                            })
                        } else {
                            calc.set_speed(0);
                            self.target_speed = None;
                            Ok(())
                        };
                        self.error = result.err().map(String::from);
                    }
                }
                WorkspaceCommand::SaveProject => {
                    self.session_status = Some(match self.save_project() {
                        Ok(()) => "Project saved".into(),
                        Err(error) => error.to_string(),
                    });
                }
            }
        }
    }

    fn show_file_dialog(&mut self, dialog: FileDialog) -> Result<(), Box<dyn Error>> {
        self.with_machine(|app| app.release_inputs());
        let path = match dialog {
            FileDialog::Firmware(0) => pick_file(
                false,
                "Firmware (*.bin;*.dfu)\0*.bin;*.dfu\0Firmware binary (*.bin)\0*.bin\0DfuSe firmware (*.dfu)\0*.dfu\0All files\0*.*\0\0",
                "bin",
            ),
            FileDialog::Firmware(_) => select_file(false),
            FileDialog::ImportProject => pick_file(false, SESSION_FILTER, "n120"),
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
            FileDialog::ImportProject => {
                let bytes = crate::read_image(&path, stm32_emulator::snapshot::MAX_FILE_SIZE)?;
                let name = path
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .unwrap_or("Imported session");
                let root = self
                    .project_root
                    .as_ref()
                    .ok_or("Project directory unavailable")?;
                let project = Project::import(root, name, &bytes)?;
                let mut result = None;
                self.with_machine(|app| {
                    app.refresh_projects();
                    result = Some(app.open_project(project));
                });
                result.ok_or("Project import did not complete")??;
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
        if ctx.input(|input| input.viewport().close_requested())
            && self.updates.install_when_closing()
        {
            let saved = self.save_on_leave().map_err(|error| error.to_string());
            self.updates.install(ctx, saved);
            if !self.updates.restarting() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
            return;
        }
        if ctx.input(|input| input.viewport().close_requested()) && self.updates.staging_for_close()
        {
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

    fn return_to_library(&mut self) {
        match self.save_on_leave() {
            Ok(()) => {
                self.stop_usb_ip();
                self.gdb = None;
                self.release_inputs();
                self.calc = None;
                self.frame = None;
                self.device_body = None;
                self.project = None;
                self.library_open = true;
                self.tool_panel = ToolPanel::Closed;
                self.refresh_projects();
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    fn draw_toolbar(&mut self, ui: &mut egui::Ui) -> bool {
        let running = self.view.running;
        let loaded = self.view.loaded;
        let mut back = false;
        let mut command = None;
        let mut restart_cpu = false;
        let mut save = false;
        let mut speed = None;
        ui.horizontal_wrapped(|ui| {
            if self.project_root.is_some() {
                back = ui.button("‹  Projects").clicked();
            }
            ui.label(
                egui::RichText::new(
                    self.project
                        .as_ref()
                        .map_or("NumWorks emulator", |project| &project.name),
                )
                .size(18.0)
                .strong(),
            );
            ui.separator();
            if ui
                .add_enabled(
                    loaded,
                    egui::Button::new(
                        egui::RichText::new(if running { "Pause" } else { "Run" })
                            .color(Color32::WHITE),
                    )
                    .fill(Color32::from_rgb(45, 105, 187)),
                )
                .clicked()
            {
                command = Some(Binding::RunPause);
            }
            if ui
                .add_enabled(loaded && !running, egui::Button::new("Step"))
                .clicked()
            {
                command = Some(Binding::Step);
            }
            ui.add_enabled_ui(loaded, |ui| {
                ui.menu_button("Reset", |ui| {
                    if ui
                        .add_enabled(!running, egui::Button::new("Restart CPU"))
                        .clicked()
                    {
                        restart_cpu = true;
                        ui.close();
                    }
                    if ui.button("Hardware Reset").clicked() {
                        command = Some(Binding::HardwareReset);
                        ui.close();
                    }
                });
                ui.menu_button(
                    self.target_speed
                        .map_or_else(|| "Unlimited".into(), |value| format!("×{value}")),
                    |ui| {
                        ui.label("Target virtual speed");
                        for preset in [0.1, 0.5, 1.0, 2.0, 10.0, 100.0] {
                            if ui.button(format!("×{preset}")).clicked() {
                                speed = Some(Some(preset));
                                ui.close();
                            }
                        }
                        if ui.button("Unlimited").clicked() {
                            speed = Some(None);
                            ui.close();
                        }
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.speed_input)
                                    .desired_width(80.0),
                            );
                            if ui.button("Apply").clicked() {
                                match self.speed_input.trim().parse::<f64>() {
                                    Ok(value) => {
                                        speed = Some(Some(value));
                                        ui.close();
                                    }
                                    Err(_) => {
                                        self.error = Some("Enter a valid speed multiplier.".into())
                                    }
                                }
                            }
                        });
                    },
                );
            });
            ui.menu_button(
                format!("Zoom {}%", (self.device_zoom * 100.0).round() as u32),
                |ui| {
                    ui.add(egui::Slider::new(&mut self.device_zoom, 1.0..=2.0).text("Device zoom"));
                    if ui.button("Fit to window").clicked() {
                        self.device_zoom = 1.0;
                        ui.close();
                    }
                },
            );
            if self.project.is_some() && ui.button("Save").clicked() {
                save = true;
            }
            if ui
                .add_enabled(loaded, egui::Button::new("Screenshot"))
                .clicked()
            {
                command = Some(Binding::Screenshot);
            }
            ui.menu_button("Tools", |ui| {
                for (panel, title) in ToolPanel::ALL {
                    if ui
                        .selectable_label(self.tool_panel == panel, title)
                        .clicked()
                    {
                        self.tool_panel = if self.tool_panel == panel {
                            ToolPanel::Closed
                        } else {
                            panel
                        };
                        ui.close();
                    }
                }
            });
        });
        if restart_cpu {
            self.workspace_commands.push(WorkspaceCommand::RestartCpu);
        }
        if let Some(command) = command {
            self.workspace_commands
                .push(WorkspaceCommand::Shortcut(command));
        }
        if let Some(speed) = speed {
            self.workspace_commands.push(WorkspaceCommand::Speed(speed));
        }
        if save {
            self.workspace_commands.push(WorkspaceCommand::SaveProject);
        }
        back
    }

    fn draw_panel_contents(&mut self, ui: &mut egui::Ui, docked: bool) {
        if docked {
            ui.horizontal(|ui| {
                ui.heading(self.tool_panel.title());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Close").clicked() {
                        self.tool_panel = ToolPanel::Closed;
                    }
                });
            });
            ui.separator();
        }
        egui::ScrollArea::vertical().show(ui, |ui| {
            self.controls(ui);
            if self.tool_panel == ToolPanel::Preferences && self.project_root.is_some() {
                self.updates
                    .settings_ui(ui, settings_path("updates.json").as_deref());
            }
        });
    }

    fn draw_status(&self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            if self.view.loaded {
                let hz = f64::from(self.view.clock_hz);
                ui.label(format!(
                    "Actual ×{:.2} / {}",
                    self.measured_speed.0 / hz,
                    self.target_speed
                        .map_or_else(|| "Unlimited".into(), |speed| format!("×{speed}"))
                ));
                ui.separator();
                ui.label(format!(
                    "{:.0} FPS  ·  {:.0} LCD updates/s",
                    self.display_rates.1, self.display_rates.0
                ));
                ui.separator();
                ui.label(if self.local_usb.is_some() {
                    "USB: local connection"
                } else if self.usb_ip.is_some() {
                    "USB: server active"
                } else {
                    "USB: disconnected"
                });
            } else {
                ui.label("No firmware running");
            }
            if let Some(status) = &self.session_status {
                ui.separator();
                ui.label(status);
            }
            if let Some(error) = &self.error {
                ui.separator();
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
        });
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        let begin = self.benchmark.as_ref().map(|_| Instant::now());
        if !self.startup_confirmed {
            updates::confirm_started();
            self.startup_confirmed = true;
        }
        if self.project_root.is_some() {
            self.updates.offer_ui(ui);
        }
        if self.library_open {
            ui.add_enabled_ui(!self.updates.gate_project(), |ui| self.draw_library(ui));
            if self.tool_panel == ToolPanel::Preferences {
                let mut open = true;
                egui::Window::new("Preferences")
                    .fade_in(false)
                    .open(&mut open)
                    .default_width(420.0)
                    .anchor(egui::Align2::RIGHT_TOP, Vec2::new(-16.0, 80.0))
                    .show(ui.ctx(), |ui| self.draw_panel_contents(ui, false));
                if !open {
                    self.tool_panel = ToolPanel::Closed;
                }
            }
            self.draw_smoke(ui);
            return;
        }
        if self.pending_firmware {
            ui.label("Checking for application updates…");
            return;
        }
        self.gui_frames = self.gui_frames.wrapping_add(1);
        if self.view.loaded {
            let now = Instant::now();
            let changes = self.view.lcd_transfers;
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
        let back = egui::Panel::top("workspace_toolbar")
            .frame(
                egui::Frame::new()
                    .fill(ui.visuals().panel_fill)
                    .inner_margin(10),
            )
            .show(ui, |ui| self.draw_toolbar(ui))
            .inner;
        if back {
            self.with_machine(|app| app.return_to_library());
            return;
        }
        egui::Panel::bottom("workspace_status")
            .frame(
                egui::Frame::new()
                    .fill(ui.visuals().panel_fill)
                    .inner_margin(8),
            )
            .show(ui, |ui| self.draw_status(ui));
        let floating_tools = self.tool_panel != ToolPanel::Closed && ui.available_width() < 1100.0;
        if self.tool_panel != ToolPanel::Closed && !floating_tools {
            egui::Panel::right("workspace_tools")
                .default_size(350.0)
                .resizable(true)
                .show(ui, |ui| {
                    self.with_machine(|app| app.draw_panel_contents(ui, true))
                });
        }
        egui::CentralPanel::default().show(ui, |ui| {
            let stage = if ui.visuals().dark_mode {
                Color32::from_rgb(22, 29, 39)
            } else {
                Color32::from_rgb(229, 235, 243)
            };
            egui::Frame::new()
                .fill(stage)
                .corner_radius(18)
                .inner_margin(12)
                .show(ui, |ui| {
                    let viewport = ui.available_size();
                    egui::ScrollArea::both()
                        .auto_shrink([false, false])
                        .show(ui, |ui| self.calculator(ui, viewport));
                });
        });
        if floating_tools && self.tool_panel != ToolPanel::Closed {
            let mut open = true;
            egui::Window::new(self.tool_panel.title())
                .fade_in(false)
                .open(&mut open)
                .default_width(350.0)
                .anchor(egui::Align2::RIGHT_TOP, Vec2::new(-16.0, 72.0))
                .show(ui.ctx(), |ui| {
                    self.with_machine(|app| app.draw_panel_contents(ui, false))
                });
            if !open {
                self.tool_panel = ToolPanel::Closed;
            }
        }
        if let (Some(begin), Some(benchmark)) = (begin, &mut self.benchmark) {
            benchmark.ui_work += begin.elapsed();
        }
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
            let screenshot = std::env::var_os("N120_SMOKE_SCREENSHOT").map(PathBuf::from);
            if smoke.render_count >= 8
                && !smoke.screenshot_requested
                && let Some(path) = screenshot.as_ref()
            {
                smoke.screenshot_requested = true;
                let path = path.clone();
                let done = Arc::clone(&smoke.screenshot_done);
                ui.ctx().request_screenshot(move |image| {
                    let rgba: Vec<u8> = image
                        .pixels
                        .iter()
                        .flat_map(|pixel| pixel.to_array())
                        .collect();
                    if let Err(error) = image::save_buffer(
                        &path,
                        &rgba,
                        image.size[0] as u32,
                        image.size[1] as u32,
                        image::ColorType::Rgba8,
                    ) {
                        eprintln!("Desktop screenshot failed: {error}");
                    }
                    done.store(true, Ordering::Relaxed);
                });
            }
            if smoke.render_count >= if screenshot.is_some() { 9 } else { 3 }
                && self.benchmark.is_none()
                && (screenshot.is_none() || smoke.screenshot_done.load(Ordering::Relaxed))
            {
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

fn library_title(ui: &mut egui::Ui) {
    ui.vertical(|ui| {
        ui.label(
            egui::RichText::new("YOUR WORKSPACE")
                .strong()
                .color(Color32::from_rgb(89, 158, 255)),
        );
        ui.label(egui::RichText::new("NumWorks projects").size(30.0).strong());
        ui.label("Pick up where you left off, or start with a new calculator.");
    });
}

fn project_last_opened(timestamp: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = now.saturating_sub(timestamp) / 86_400;
    match days {
        0 => "Opened today".into(),
        1 => "Opened yesterday".into(),
        n if n < 30 => format!("Opened {n} days ago"),
        n if n < 365 => format!("Opened {} months ago", n / 30),
        n => format!("Opened {} years ago", n / 365),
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
        assert!(Appearance::default().theme == DesktopTheme::Dark);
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
