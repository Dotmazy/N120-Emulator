//! GitHub release checks, signature verification and staged replacement.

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
use host::{asset_name, replace, verify, wait_for_exit};
#[cfg(target_os = "linux")]
use linux as host;
#[cfg(target_os = "windows")]
use windows as host;

const PIN_ENV: &str = "N120_UPDATE_SIGNER";
const READY_ENV: &str = "N120_UPDATE_READY";
const SKIP_ENV: &str = "N120_UPDATE_SKIP_STARTUP";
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
    pub repository: String,
    pub signer_sha256: String,
    #[cfg(target_os = "linux")]
    pub signing_key: PathBuf,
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
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Clone, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    size: u64,
}

struct Offer {
    version: Version,
    asset: Asset,
    #[cfg(target_os = "linux")]
    signature: Asset,
}

struct Staged {
    destination: PathBuf,
    directory: PathBuf,
    version: Version,
    signer: String,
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
            || self.ready.is_some()
            || self.job.as_ref().is_some_and(|job| job.before_project)
    }

    pub fn ready_to_install(&self) -> bool {
        self.ready.is_some()
    }

    pub fn restarting(&self) -> bool {
        self.restart
    }

    pub fn install(&mut self, ctx: &eframe::egui::Context, saved: Result<(), String>) {
        let Some((staged, report)) = self.ready.take() else {
            return;
        };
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
            Ok(Outcome::Staged(update)) => self.ready = Some((update, report)),
            Err(error) if report => self.message = Some(error),
            _ => {}
        }
        ctx.request_repaint();
    }

    pub fn offer_ui(&mut self, ui: &mut eframe::egui::Ui) {
        if let Some(version) = self.offer.as_ref().map(|offer| offer.version.to_string()) {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("Update {version} is available."));
                if ui.button("Verify and install").clicked() {
                    let settings = self.settings.clone();
                    let offer = self.offer.take().unwrap();
                    self.launch(true, true, move || {
                        stage(&settings, offer).map(Outcome::Staged)
                    });
                }
                if ui.button("Later").clicked() {
                    self.offer = None;
                }
            });
        }
    }

    pub fn settings_ui(&mut self, ui: &mut eframe::egui::Ui, path: Option<&Path>) {
        ui.group(|ui| {
            ui.heading("Application updates");
            ui.add_enabled_ui(self.job.is_none(), |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.selectable_value(&mut self.settings.policy, Policy::Automatic, "Automatic");
                    ui.selectable_value(&mut self.settings.policy, Policy::Prompt, "Prompt");
                    ui.selectable_value(&mut self.settings.policy, Policy::Disabled, "Disabled");
                });
                ui.label("GitHub repository");
                ui.add(
                    eframe::egui::TextEdit::singleline(&mut self.settings.repository)
                        .hint_text("owner/repository"),
                );
                #[cfg(target_os = "windows")]
                ui.label("Signing certificate SHA-256");
                #[cfg(target_os = "linux")]
                {
                    ui.label("Release public key (PEM)");
                    let mut path = self.settings.signing_key.to_string_lossy().into_owned();
                    if ui.text_edit_singleline(&mut path).changed() {
                        self.settings.signing_key = PathBuf::from(path);
                    }
                    ui.label("Release public key SHA-256 (DER)");
                }
                ui.text_edit_singleline(&mut self.settings.signer_sha256);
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
    if settings.policy != Policy::Disabled {
        validated_source(settings)?;
    }
    fs::create_dir_all(path.parent().ok_or("missing settings directory")?)?;
    write_file_atomically(path, &serde_json::to_vec_pretty(settings)?)?;
    Ok(())
}

fn validated_source(settings: &Settings) -> Result<(&str, &str), Box<dyn Error>> {
    let repo = settings.repository.trim();
    let (owner, name) = repo
        .split_once('/')
        .ok_or("Set the GitHub repository as owner/repository.")?;
    if ![owner, name].into_iter().all(|part| {
        !part.is_empty()
            && !matches!(part, "." | "..")
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    }) {
        return Err("Set the GitHub repository as owner/repository.".into());
    }
    let signer = settings.signer_sha256.trim();
    if signer.len() != 64 || !signer.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("Set the release signer’s 64-digit SHA-256 fingerprint.".into());
    }
    #[cfg(target_os = "linux")]
    if !settings.signing_key.is_absolute() {
        return Err("Set the absolute path to the trusted release public key.".into());
    }
    Ok((repo, signer))
}

fn check(settings: &Settings) -> Result<Option<Offer>, Box<dyn Error>> {
    let (repo, _) = validated_source(settings)?;
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let mut curl = curl(3, MAX_METADATA)?;
    let output = command_output(
        curl.args(["--header", "Accept: application/vnd.github+json", &url]),
        Duration::from_secs(4),
        MAX_METADATA,
    )?;
    select_release(&output, repo, &Version::parse(env!("CARGO_PKG_VERSION"))?)
}

fn select_release(
    bytes: &[u8],
    repo: &str,
    current: &Version,
) -> Result<Option<Offer>, Box<dyn Error>> {
    let release: Release = serde_json::from_slice(bytes)?;
    let tag = release
        .tag_name
        .strip_prefix('v')
        .unwrap_or(&release.tag_name);
    let version = Version::parse(tag)?;
    if release.draft
        || release.prerelease
        || !version.pre.is_empty()
        || version.cmp_precedence(current).is_le()
    {
        return Ok(None);
    }
    let (filename, _) = asset_name()?;
    let expected_url = format!(
        "https://github.com/{repo}/releases/download/{}/{filename}",
        release.tag_name
    );
    #[cfg(target_os = "linux")]
    let signatures = release.assets.iter();
    let asset = release.assets.iter().find(|asset| {
        asset.name == filename
            && asset.browser_download_url == expected_url
            && (4096..=MAX_ASSET).contains(&asset.size)
    });
    let Some(asset) = asset else {
        return Ok(None);
    };
    #[cfg(target_os = "linux")]
    let signature = {
        let name = format!("{filename}.sig");
        let url = format!("{expected_url}.sig");
        let Some(signature) = signatures.into_iter().find(|entry| {
            entry.name == name
                && entry.browser_download_url == url
                && (1..=8192).contains(&entry.size)
        }) else {
            return Ok(None);
        };
        signature.clone()
    };
    Ok(Some(Offer {
        version,
        asset: asset.clone(),
        #[cfg(target_os = "linux")]
        signature,
    }))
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
    let (_, pin) = validated_source(settings)?;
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
        #[cfg(target_os = "linux")]
        host::prepare(settings, &offer, &directory)?;
        verify(&staged, pin, &offer.version)?;
        #[cfg(target_os = "linux")]
        host::make_executable(&staged)?;
        fs::copy(&destination, directory.join(HELPER))?;
        Ok(Staged {
            destination,
            directory: directory.clone(),
            version: offer.version,
            signer: pin.into(),
        })
    })();
    if result.is_err() {
        clean_stage(&directory);
    }
    result
}

fn download(asset: &Asset, path: &Path) -> Result<(), Box<dyn Error>> {
    let mut curl = curl(15, asset.size)?;
    command_output(
        curl.args(["--location", "--max-redirs", "4", "--output"])
            .arg(path)
            .arg(&asset.browser_download_url),
        Duration::from_secs(16),
        8192,
    )?;
    let file = fs::OpenOptions::new().read(true).write(true).open(path)?;
    if file.metadata()?.len() != asset.size {
        return Err("Release asset length does not match GitHub's metadata.".into());
    }
    file.sync_all()?;
    Ok(())
}

fn clean_stage(directory: &Path) {
    for file in [CANDIDATE, HELPER] {
        let _ = fs::remove_file(directory.join(file));
    }
    #[cfg(target_os = "linux")]
    host::clean_stage(directory);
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
        .env(PIN_ENV, &update.signer)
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
    let pin = std::env::var(PIN_ENV)?;
    let helper = std::env::current_exe()?.canonicalize()?;
    let directory = helper.parent().ok_or("missing staging directory")?;
    if args.next().is_some()
        || directory.parent() != destination.parent()
        || !directory
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(".n120-update-"))
        || helper.file_name() != Some(OsStr::new(HELPER))
        || pin.len() != 64
        || !pin.bytes().all(|byte| byte.is_ascii_hexdigit())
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
    let verification = verify(&candidate, &pin, &version);
    wait_for_exit(pid)?;
    if verification.is_err() || replace(&destination, &candidate, Some(&backup)).is_err() {
        if !destination.exists() && backup.is_file() {
            fs::rename(&backup, &destination)?;
        }
        #[cfg(target_os = "linux")]
        clean_stage(directory);
        restart_installed(&destination)?;
        return Ok(());
    }
    let started = Command::new(&destination)
        .env(SKIP_ENV, "1")
        .env(READY_ENV, &marker)
        .env_remove(PIN_ENV)
        .spawn();
    if let Ok(mut child) = started {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if marker.is_file() {
                let _ = fs::remove_file(&marker);
                let _ = fs::remove_file(&backup);
                #[cfg(target_os = "linux")]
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
    #[cfg(target_os = "linux")]
    clean_stage(directory);
    restart_installed(&destination)?;
    Ok(())
}

fn restart_installed(destination: &Path) -> io::Result<()> {
    Command::new(destination)
        .env(SKIP_ENV, "1")
        .env_remove(READY_ENV)
        .env_remove(PIN_ENV)
        .spawn()?;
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
    use serde_json::json;

    #[test]
    fn disabled_startup_never_starts_the_network_worker() {
        let mut updates = Updates {
            settings: Settings {
                policy: Policy::Disabled,
                repository: "owner/repo".into(),
                signer_sha256: "A".repeat(64),
                #[cfg(target_os = "linux")]
                signing_key: PathBuf::new(),
            },
            ..Updates::default()
        };
        updates.startup();
        assert!(updates.job.is_none());
        assert!(!updates.gate_project());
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
    fn updates_require_stable_semver_and_a_matching_repository_asset() {
        let (asset, _) = asset_name().unwrap();
        let response = |version: &str, origin: &str, prerelease: bool| {
            let url = format!("https://github.com/{origin}/releases/download/{version}/{asset}");
            json!({
                "tag_name": version, "draft": false, "prerelease": prerelease,
                "assets": [
                    {"name": asset, "size": 4096, "browser_download_url": url},
                    {"name": format!("{asset}.sig"), "size": 256, "browser_download_url": format!("{url}.sig")},
                ],
            }).to_string().into_bytes()
        };
        let installed = Version::parse("0.9.0").unwrap();
        for (tag, origin, prerelease) in [
            ("v0.8.9", "owner/repo", false),
            ("v0.9.0+rebuild", "owner/repo", false),
            ("v1.0.0", "another/repo", false),
            ("v1.0.0-rc.1", "owner/repo", true),
        ] {
            assert!(
                select_release(&response(tag, origin, prerelease), "owner/repo", &installed)
                    .unwrap()
                    .is_none()
            );
        }
        let selected = select_release(
            &response("v0.10.0", "owner/repo", false),
            "owner/repo",
            &installed,
        )
        .unwrap()
        .unwrap();
        assert_eq!(selected.version, Version::new(0, 10, 0));
        assert!(select_release(b"invalid metadata", "owner/repo", &installed).is_err());
        #[cfg(target_os = "linux")]
        {
            let mut release: serde_json::Value =
                serde_json::from_slice(&response("v0.10.0", "owner/repo", false)).unwrap();
            release["assets"][1]["browser_download_url"] = json!("https://example.com/other.sig");
            assert!(
                select_release(
                    &serde_json::to_vec(&release).unwrap(),
                    "owner/repo",
                    &installed
                )
                .unwrap()
                .is_none()
            );
        }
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
