//! Branch manifest checks and staged replacement.

use std::{
    error::Error,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use semver::Version;
use serde::{Deserialize, Serialize};

use crate::{
    desktop::write_file_atomically,
    host_process::{bounded_output, hide_console},
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "windows")]
mod windows;
use host::{replace, verify, wait_for_exit};
#[cfg(target_os = "linux")]
use linux as host;
#[cfg(target_os = "windows")]
use windows as host;

const READY_ENV: &str = "N120_UPDATE_READY";
const SKIP_ENV: &str = "N120_UPDATE_SKIP_STARTUP";
const SOURCE: &str =
    "https://raw.githubusercontent.com/Dotmazy/N120-Emulator/refs/heads/rust-emulator-autoupdate";
#[cfg(target_os = "linux")]
const CANDIDATE: &str = "candidate";
#[cfg(target_os = "windows")]
const CANDIDATE: &str = "candidate.exe";
#[cfg(target_os = "linux")]
const HELPER: &str = "helper";
#[cfg(target_os = "windows")]
const HELPER: &str = "helper.exe";
#[cfg(target_os = "linux")]
const BACKUP: &str = "previous";
#[cfg(target_os = "windows")]
const BACKUP: &str = "previous.exe";
const MAX_METADATA: u64 = 512 * 1024;
const MAX_ASSET: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Policy {
    Automatic,
    Prompt,
    #[default]
    Disabled,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Settings {
    pub policy: Policy,
}

impl Settings {
    pub fn load(path: &Path) -> Self {
        crate::read_image(path, 16 * 1024)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }
}

#[derive(Deserialize)]
struct Manifest {
    latest: String,
    window: Option<String>,
    linux_x86_64: Option<String>,
    linux_aarm64: Option<String>,
}

struct Offer {
    version: Version,
    asset: String,
}

struct Staged {
    destination: PathBuf,
    directory: PathBuf,
    version: Version,
}

enum Outcome {
    Current,
    Offer(Offer),
    Staged(Staged),
}

struct Job {
    receiver: Receiver<Result<Outcome, String>>,
    report_failure: bool,
    before_project: bool,
}

#[derive(Default)]
pub(crate) struct Updates {
    pub settings: Settings,
    job: Option<Job>,
    offer: Option<Offer>,
    message: Option<String>,
    restart: bool,
    ready: Option<(Staged, bool)>,
    install_on_close: bool,
    close_after_stage: bool,
}

impl Updates {
    pub fn startup(&mut self) {
        if self.settings.policy != Policy::Disabled && std::env::var_os(SKIP_ENV).is_none() {
            let automatic = self.settings.policy == Policy::Automatic;
            self.check(false, automatic);
        }
    }

    pub fn gate_project(&self) -> bool {
        self.restart
            || (self.ready.is_some() && !self.install_on_close)
            || self.job.as_ref().is_some_and(|job| job.before_project)
    }

    pub fn ready_to_install(&self) -> bool {
        self.ready.is_some() && (!self.install_on_close || self.close_after_stage)
    }

    pub fn install_when_closing(&self) -> bool {
        self.ready.is_some() && self.install_on_close
    }

    pub fn staging_for_close(&mut self) -> bool {
        if self.install_on_close && self.job.is_some() {
            self.close_after_stage = true;
            true
        } else {
            false
        }
    }

    pub fn restarting(&self) -> bool {
        self.restart
    }

    pub fn install(&mut self, ctx: &eframe::egui::Context, saved: Result<(), String>) {
        let Some((staged, report)) = self.ready.take() else {
            return;
        };
        self.install_on_close = false;
        self.close_after_stage = false;
        let result = saved.and_then(|()| restart(&staged).map_err(|error| error.to_string()));
        match result {
            Ok(()) => {
                self.restart = true;
                ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Close);
            }
            Err(error) => {
                clean_stage(&staged.directory);
                if report {
                    self.message = Some(error);
                }
            }
        }
    }

    fn check(&mut self, manual: bool, automatic: bool) {
        let settings = self.settings.clone();
        self.offer = None;
        self.message = None;
        self.launch(manual, automatic, move || {
            let Some(offer) = check(&settings)? else {
                return Ok(Outcome::Current);
            };
            if automatic {
                Ok(Outcome::Staged(stage(&settings, offer)?))
            } else {
                Ok(Outcome::Offer(offer))
            }
        });
    }

    fn launch(
        &mut self,
        report_failure: bool,
        before_project: bool,
        work: impl FnOnce() -> Result<Outcome, Box<dyn Error>> + Send + 'static,
    ) {
        let (send, receiver) = mpsc::channel();
        match thread::Builder::new()
            .name("N120 updates".into())
            .spawn(move || {
                let _ = send.send(work().map_err(|error| error.to_string()));
            }) {
            Ok(_) => {
                self.job = Some(Job {
                    receiver,
                    report_failure,
                    before_project,
                })
            }
            Err(error) if report_failure => self.message = Some(error.to_string()),
            Err(_) => {}
        }
    }

    pub fn poll(&mut self, ctx: &eframe::egui::Context) {
        let Some(job) = &self.job else {
            return;
        };
        let report = job.report_failure;
        let result = match job.receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(80));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => Err("Update task ended unexpectedly.".into()),
        };
        self.job = None;
        match result {
            Ok(Outcome::Offer(offer)) => self.offer = Some(offer),
            Ok(Outcome::Current) if report => {
                self.message = Some("No newer compatible release was found.".into())
            }
            Ok(Outcome::Staged(update)) => {
                self.ready = Some((update, report));
                if self.install_on_close {
                    self.message =
                        Some("Update is ready and will install when the app closes.".into());
                }
            }
            Err(error) if report => {
                self.install_on_close = false;
                self.close_after_stage = false;
                self.message = Some(error);
            }
            _ => {}
        }
        ctx.request_repaint();
    }

    pub fn offer_ui(&mut self, ui: &mut eframe::egui::Ui) {
        if let Some(version) = self.offer.as_ref().map(|offer| offer.version.to_string()) {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("Update {version} is available."));
                if ui.button("Update now").clicked() {
                    let settings = self.settings.clone();
                    let offer = self.offer.take().unwrap();
                    self.install_on_close = false;
                    self.launch(true, true, move || {
                        stage(&settings, offer).map(Outcome::Staged)
                    });
                }
                if ui.button("Update when closing").clicked() {
                    let settings = self.settings.clone();
                    let offer = self.offer.take().unwrap();
                    self.install_on_close = true;
                    self.message =
                        Some("Downloading update for installation when the app closes…".into());
                    self.launch(true, false, move || {
                        stage(&settings, offer).map(Outcome::Staged)
                    });
                }
                if ui.button("Don't update").clicked() {
                    self.offer = None;
                }
            });
        }
    }

    pub fn settings_ui(&mut self, ui: &mut eframe::egui::Ui, path: Option<&Path>) {
        ui.group(|ui| {
            ui.heading("Application updates");
            ui.label("Source: Dotmazy/N120-Emulator · rust-emulator-autoupdate");
            ui.add_enabled_ui(self.job.is_none(), |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.selectable_value(&mut self.settings.policy, Policy::Automatic, "Automatic");
                    ui.selectable_value(&mut self.settings.policy, Policy::Prompt, "Prompt");
                    ui.selectable_value(&mut self.settings.policy, Policy::Disabled, "Disabled");
                });
                if ui.button("Save update settings").clicked() {
                    self.message = Some(match save_settings(path, &self.settings) {
                        Ok(()) => "Update settings saved.".into(),
                        Err(error) => error.to_string(),
                    });
                }
                if ui.button("Check for updates").clicked() {
                    self.check(true, false);
                }
            });
            if let Some(message) = &self.message {
                ui.label(message);
            }
        });
    }
}

fn save_settings(path: Option<&Path>, settings: &Settings) -> Result<(), Box<dyn Error>> {
    let path = path.ok_or("The application configuration directory is unavailable")?;
    fs::create_dir_all(path.parent().ok_or("missing settings directory")?)?;
    write_file_atomically(path, &serde_json::to_vec_pretty(settings)?)?;
    Ok(())
}

fn check(_settings: &Settings) -> Result<Option<Offer>, Box<dyn Error>> {
    let url = format!("{SOURCE}/version.json");
    let mut curl = curl(3, MAX_METADATA)?;
    let output = command_output(curl.arg(&url), Duration::from_secs(4), MAX_METADATA)?;
    select_manifest(&output, &Version::parse(env!("CARGO_PKG_VERSION"))?)
}

fn select_manifest(bytes: &[u8], current: &Version) -> Result<Option<Offer>, Box<dyn Error>> {
    let manifest: Manifest = serde_json::from_slice(bytes)?;
    let version = Version::parse(&manifest.latest)?;
    if version.cmp_precedence(current).is_le() {
        return Ok(None);
    }
    let asset = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64" | "aarch64") => manifest.window,
        ("linux", "x86_64") => manifest.linux_x86_64,
        ("linux", "aarch64") => manifest.linux_aarm64,
        _ => None,
    }
    .ok_or("No update executable is listed for this platform.")?;
    if asset.split('/').any(|part| {
        part.is_empty()
            || matches!(part, "." | "..")
            || !part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    }) {
        return Err("The update executable path must stay within the update branch.".into());
    }
    Ok(Some(Offer { version, asset }))
}

fn curl(seconds: u64, max_size: u64) -> io::Result<Command> {
    let mut command = host::curl_command()?;
    command.args([
        "--disable",
        "--fail",
        "--silent",
        "--show-error",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
        "2",
        "--max-time",
        &seconds.to_string(),
        "--max-filesize",
        &max_size.to_string(),
        "--user-agent",
        "NumWorks-N120-Emulator",
    ]);
    Ok(command)
}

fn stage(settings: &Settings, offer: Offer) -> Result<Staged, Box<dyn Error>> {
    let _ = settings;
    let destination = std::env::current_exe()?.canonicalize()?;
    let parent = destination
        .parent()
        .ok_or("The executable has no installation directory.")?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let directory = parent.join(format!(".n120-update-{}-{stamp}", std::process::id()));
    host::create_stage(&directory)?;
    let staged = directory.join(CANDIDATE);
    let result = (|| {
        download(&offer.asset, &staged)?;
        verify_candidate(&staged, &offer.version)?;
        #[cfg(target_os = "linux")]
        host::make_executable(&staged)?;
        fs::copy(&destination, directory.join(HELPER))?;
        Ok(Staged {
            destination,
            directory: directory.clone(),
            version: offer.version,
        })
    })();
    if result.is_err() {
        clean_stage(&directory);
    }
    result
}

fn download(asset: &str, path: &Path) -> Result<(), Box<dyn Error>> {
    let mut curl = curl(15, MAX_ASSET)?;
    let url = format!("{SOURCE}/{asset}");
    command_output(
        curl.args(["--location", "--max-redirs", "4", "--output"])
            .arg(path)
            .arg(&url),
        Duration::from_secs(16),
        8192,
    )?;
    let file = fs::OpenOptions::new().read(true).write(true).open(path)?;
    if !(4096..=MAX_ASSET).contains(&file.metadata()?.len()) {
        return Err("Update executable size is invalid.".into());
    }
    file.sync_all()?;
    Ok(())
}

fn verify_candidate(path: &Path, version: &Version) -> Result<(), Box<dyn Error>> {
    verify(path, version)?;
    let output = command_output(
        Command::new(path).arg("--n120-version"),
        Duration::from_secs(3),
        64,
    )?;
    if String::from_utf8(output)?.trim() != version.to_string() {
        return Err("The update executable version does not match version.json.".into());
    }
    Ok(())
}

fn clean_stage(directory: &Path) {
    for file in [CANDIDATE, HELPER] {
        let _ = fs::remove_file(directory.join(file));
    }
    let _ = fs::remove_dir(directory);
}

fn restart(update: &Staged) -> io::Result<()> {
    let mut command = Command::new(update.directory.join(HELPER));
    hide_console(&mut command);
    command
        .arg("--apply-n120-update")
        .arg(std::process::id().to_string())
        .arg(&update.destination)
        .arg(update.version.to_string())
        .spawn()?;
    Ok(())
}

pub(crate) fn apply(mut args: impl Iterator<Item = OsString>) -> Result<(), Box<dyn Error>> {
    let pid: u32 = args
        .next()
        .ok_or("missing update process")?
        .to_string_lossy()
        .parse()?;
    let destination = PathBuf::from(args.next().ok_or("missing destination")?).canonicalize()?;
    let version = Version::parse(&args.next().ok_or("missing version")?.to_string_lossy())?;
    let helper = std::env::current_exe()?.canonicalize()?;
    let directory = helper.parent().ok_or("missing staging directory")?;
    if args.next().is_some()
        || directory.parent() != destination.parent()
        || !directory
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(".n120-update-"))
        || helper.file_name() != Some(OsStr::new(HELPER))
        || !version.pre.is_empty()
        || version
            .cmp_precedence(&Version::parse(env!("CARGO_PKG_VERSION"))?)
            .is_le()
    {
        return Err("invalid update staging parameters".into());
    }
    let candidate = directory.join(CANDIDATE);
    let backup = directory.join(BACKUP);
    let marker = directory.join("healthy");
    let verification = verify_candidate(&candidate, &version);
    wait_for_exit(pid)?;
    if verification.is_err() || replace(&destination, &candidate, Some(&backup)).is_err() {
        if !destination.exists() && backup.is_file() {
            fs::rename(&backup, &destination)?;
        }
        clean_stage(directory);
        restart_installed(&destination)?;
        return Ok(());
    }
    let mut launch = Command::new(&destination);
    hide_console(&mut launch);
    let started = launch.env(SKIP_ENV, "1").env(READY_ENV, &marker).spawn();
    if let Ok(mut child) = started {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if marker.is_file() {
                let _ = fs::remove_file(&marker);
                let _ = fs::remove_file(&backup);
                clean_stage(directory);
                return Ok(());
            }
            if child.try_wait()?.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    replace(&destination, &backup, None)?;
    clean_stage(directory);
    restart_installed(&destination)?;
    Ok(())
}

fn restart_installed(destination: &Path) -> io::Result<()> {
    let mut command = Command::new(destination);
    hide_console(&mut command);
    command.env(SKIP_ENV, "1").env_remove(READY_ENV).spawn()?;
    Ok(())
}

pub(crate) fn confirm_started() {
    let Some(marker) = std::env::var_os(READY_ENV).map(PathBuf::from) else {
        return;
    };
    let Some(directory) = marker.parent() else {
        return;
    };
    let Ok(executable) = std::env::current_exe().and_then(|path| path.canonicalize()) else {
        return;
    };
    if marker.file_name() != Some(OsStr::new("healthy"))
        || !directory
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(".n120-update-"))
        || directory.parent() != executable.parent()
    {
        return;
    }
    let ready = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker);
    #[cfg(target_os = "linux")]
    let _ = ready;
    #[cfg(target_os = "windows")]
    if ready.is_ok() {
        let directory = directory.to_owned();
        let _ = thread::Builder::new()
            .name("N120 update cleanup".into())
            .spawn(move || {
                // The helper must exit first because Windows holds its image open.
                for _ in 0..30 {
                    if fs::remove_file(directory.join(HELPER)).is_ok() {
                        let _ = fs::remove_dir(&directory);
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            });
    }
}

fn command_output(
    command: &mut Command,
    timeout: Duration,
    limit: u64,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let output = bounded_output(command, timeout, limit, 8192)?;
    if !output.status.success() {
        return Err(format!(
            "Update command failed. {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_startup_never_starts_the_network_worker() {
        let mut updates = Updates {
            settings: Settings {
                policy: Policy::Disabled,
            },
            ..Updates::default()
        };
        updates.startup();
        assert!(updates.job.is_none());
        assert!(!updates.gate_project());
    }

    #[test]
    fn old_repository_and_signer_settings_are_ignored() {
        let settings: Settings = serde_json::from_str(
            r#"{"policy":"prompt","repository":"old/repo","signer_sha256":"old"}"#,
        )
        .unwrap();
        assert_eq!(settings.policy, Policy::Prompt);
        assert_eq!(
            serde_json::to_string(&settings).unwrap(),
            r#"{"policy":"prompt"}"#
        );
    }

    #[test]
    fn deferred_update_does_not_gate_projects_until_close() {
        let mut updates = Updates {
            install_on_close: true,
            ..Updates::default()
        };
        let (send, receiver) = mpsc::channel();
        updates.job = Some(Job {
            receiver,
            report_failure: true,
            before_project: false,
        });
        assert!(!updates.gate_project());
        assert!(updates.staging_for_close());
        assert!(updates.close_after_stage);
        drop(send);
    }

    #[test]
    fn startup_failures_release_project_opening_and_manual_failures_are_visible() {
        let ctx = eframe::egui::Context::default();
        for (report_failure, before_project) in [(false, true), (false, false), (true, false)] {
            let (send, receiver) = mpsc::channel();
            let mut updates = Updates {
                job: Some(Job {
                    receiver,
                    report_failure,
                    before_project,
                }),
                ..Updates::default()
            };
            assert_eq!(updates.gate_project(), before_project);
            send.send(Err("update source timed out".into())).unwrap();
            updates.poll(&ctx);
            assert!(updates.job.is_none());
            assert!(!updates.gate_project());
            assert_eq!(
                updates.message.as_deref(),
                report_failure.then_some("update source timed out")
            );
        }
    }

    #[test]
    fn manifest_selects_newer_version_and_platform_asset() {
        let response = |version: &str, asset: &str| {
            format!(
                "{{\"latest\":\"{version}\",\"window\":\"{asset}\",\"linux_x86_64\":\"{asset}\",\"linux_aarm64\":\"{asset}\"}}"
            )
        };
        let installed = Version::parse("0.9.0").unwrap();
        for version in ["0.8.9", "0.9.0"] {
            assert!(
                select_manifest(response(version, "new.exe").as_bytes(), &installed)
                    .unwrap()
                    .is_none()
            );
        }
        let selected = select_manifest(response("0.10.0", "new.exe").as_bytes(), &installed)
            .unwrap()
            .unwrap();
        assert_eq!(selected.version, Version::new(0, 10, 0));
        assert_eq!(selected.asset, "new.exe");
        assert_eq!(
            select_manifest(response("1.0.0", "builds/new.exe").as_bytes(), &installed)
                .unwrap()
                .unwrap()
                .asset,
            "builds/new.exe"
        );
        assert!(select_manifest(b"invalid metadata", &installed).is_err());
        assert!(select_manifest(response("1.0.0", "../evil").as_bytes(), &installed).is_err());
        assert!(select_manifest(response("1.0.0", "https:evil").as_bytes(), &installed).is_err());
    }

    #[test]
    fn published_manifest_uses_the_running_platform_and_semver_order() {
        let manifest = br#"{
            "latest": "0.0.2",
            "window": "numwork-emulator_windows.exe",
            "linux_x86_64": "numwork-emulator_x86_64",
            "linux_aarm64": "numwork-emulator_aarm64"
        }"#;
        assert!(
            select_manifest(manifest, &Version::new(0, 1, 0))
                .unwrap()
                .is_none()
        );
        let offer = select_manifest(manifest, &Version::new(0, 0, 1))
            .unwrap()
            .unwrap();
        let expected = match (std::env::consts::OS, std::env::consts::ARCH) {
            ("windows", _) => "numwork-emulator_windows.exe",
            ("linux", "x86_64") => "numwork-emulator_x86_64",
            ("linux", "aarch64") => "numwork-emulator_aarm64",
            _ => unreachable!(),
        };
        assert_eq!(offer.asset, expected);
    }

    #[test]
    fn replacement_preserves_a_rollback_copy() {
        let directory = std::env::current_exe().unwrap().with_file_name(format!(
            "n120-update-replacement-test-{}",
            std::process::id()
        ));
        fs::create_dir(&directory).unwrap();
        let dest = directory.join("installed");
        let staged = directory.join("verified");
        let backup = directory.join("backup");
        fs::write(&dest, b"current").unwrap();
        fs::write(&staged, b"next").unwrap();
        replace(&dest, &staged, Some(&backup)).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"next");
        assert_eq!(fs::read(&backup).unwrap(), b"current");
        replace(&dest, &backup, None).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"current");
        fs::remove_file(&dest).unwrap();
        fs::remove_dir(&directory).unwrap();
    }
}
