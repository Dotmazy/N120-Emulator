use std::{
    error::Error,
    fs,
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use semver::Version;

use super::{Offer, Settings, command_output, download};

const SIGNATURE: &str = "release.sig";
const KEY: &str = "release-key.der";
const MANIFEST: &str = "release-manifest";

pub(super) fn asset_name() -> Result<(&'static str, u16), Box<dyn Error>> {
    match std::env::consts::ARCH {
        "x86_64" => Ok(("numworks-linux-x86_64", 62)),
        "aarch64" => Ok(("numworks-linux-aarch64", 183)),
        _ => Err("This Linux architecture has no supported update asset.".into()),
    }
}

pub(super) fn curl_command() -> io::Result<Command> {
    Ok(Command::new("/usr/bin/curl"))
}

fn openssl() -> Command {
    Command::new("/usr/bin/openssl")
}

pub(super) fn create_stage(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)
}

pub(super) fn prepare(
    settings: &Settings,
    offer: &Offer,
    directory: &Path,
) -> Result<(), Box<dyn Error>> {
    download(&offer.signature, &directory.join(SIGNATURE))?;
    let key = command_output(
        openssl()
            .args(["pkey", "-pubin", "-outform", "DER", "-in"])
            .arg(&settings.signing_key),
        Duration::from_secs(3),
        8192,
    )?;
    fs::write(directory.join(KEY), key)?;
    Ok(())
}

fn digest(path: &Path) -> Result<String, Box<dyn Error>> {
    let bytes = command_output(
        openssl().args(["dgst", "-sha256", "-binary"]).arg(path),
        Duration::from_secs(3),
        32,
    )?;
    if bytes.len() != 32 {
        return Err("OpenSSL did not produce a SHA-256 digest.".into());
    }
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub(super) fn verify(path: &Path, pin: &str, version: &Version) -> Result<(), Box<dyn Error>> {
    let directory = path.parent().ok_or("Missing update staging directory.")?;
    let (asset, machine) = asset_name()?;
    let mut header = [0; 20];
    fs::File::open(path)?.read_exact(&mut header)?;
    if &header[..7] != b"\x7fELF\x02\x01\x01"
        || !matches!(u16::from_le_bytes([header[16], header[17]]), 2 | 3)
        || u16::from_le_bytes([header[18], header[19]]) != machine
    {
        return Err("Release asset is not an ELF executable for this Linux architecture.".into());
    }
    let key = directory.join(KEY);
    if !digest(&key)?.eq_ignore_ascii_case(pin) {
        return Err("The release public key does not match the configured fingerprint.".into());
    }
    let manifest = directory.join(MANIFEST);
    fs::write(&manifest, signed_manifest(asset, version, &digest(path)?))?;
    command_output(
        openssl()
            .args(["dgst", "-sha256", "-keyform", "DER", "-verify"])
            .arg(key)
            .arg("-signature")
            .arg(directory.join(SIGNATURE))
            .arg(manifest),
        Duration::from_secs(3),
        8192,
    )?;
    Ok(())
}

fn signed_manifest(asset: &str, version: &Version, digest: &str) -> String {
    format!("NumWorks N120 Emulator update v1\n{asset}\n{version}\n{digest}\n")
}

pub(super) fn make_executable(path: &Path) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    fs::File::open(path)?.sync_all()
}

pub(super) fn replace(destination: &Path, source: &Path, backup: Option<&Path>) -> io::Result<()> {
    if let Some(backup) = backup {
        fs::hard_link(destination, backup)?;
    }
    if let Err(error) = fs::rename(source, destination) {
        if let Some(backup) = backup {
            let _ = fs::remove_file(backup);
        }
        return Err(error);
    }
    Ok(())
}

pub(super) fn wait_for_exit(pid: u32) -> io::Result<()> {
    let stat = format!("/proc/{pid}/stat");
    let start_time = || -> io::Result<Option<String>> {
        let record = match fs::read(&stat) {
            Ok(record) => record,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        // The process name can contain spaces or parentheses. Field 22 is starttime.
        String::from_utf8_lossy(&record)
            .rsplit_once(')')
            .and_then(|(_, tail)| {
                let mut fields = tail.split_ascii_whitespace();
                let state = fields.next()?;
                let start = fields.nth(18)?;
                Some((state != "Z" && state != "X").then(|| start.to_owned()))
            })
            .ok_or_else(|| io::Error::other("Could not read the old emulator process state."))
    };
    let Some(initial) = start_time()? else {
        return Ok(());
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if start_time()?.as_ref() != Some(&initial) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(io::Error::other("The old emulator process did not exit."))
}

pub(super) fn clean_stage(directory: &Path) {
    for file in [KEY, SIGNATURE, MANIFEST] {
        let _ = fs::remove_file(directory.join(file));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_binds_the_asset_architecture_version_and_digest() {
        assert_eq!(
            signed_manifest("numworks-linux-aarch64", &Version::new(1, 2, 3), "abc"),
            "NumWorks N120 Emulator update v1\nnumworks-linux-aarch64\n1.2.3\nabc\n"
        );
    }

    #[test]
    fn signed_assets_reject_a_changed_executable_version_or_pin() {
        let stage = std::env::current_exe()
            .unwrap()
            .with_file_name(format!("n120-signature-test-{}", std::process::id()));
        create_stage(&stage).unwrap();
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let stage = Cleanup(stage);
        let key = stage.0.join(KEY);
        let secret = stage.0.join("test-signing-key.pem");
        command_output(
            openssl()
                .args([
                    "ecparam",
                    "-name",
                    "prime256v1",
                    "-genkey",
                    "-noout",
                    "-out",
                ])
                .arg(&secret),
            Duration::from_secs(3),
            8192,
        )
        .unwrap();
        let der = command_output(
            openssl()
                .args(["pkey", "-pubout", "-outform", "DER", "-in"])
                .arg(&secret),
            Duration::from_secs(3),
            8192,
        )
        .unwrap();
        fs::write(&key, der).unwrap();
        let pin = digest(&key).unwrap();
        let (asset, machine) = asset_name().unwrap();
        let candidate = stage.0.join("candidate");
        let mut header = [0; 64];
        header[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        header[16..18].copy_from_slice(&2_u16.to_le_bytes());
        header[18..20].copy_from_slice(&machine.to_le_bytes());
        fs::write(&candidate, header).unwrap();
        let version = Version::new(1, 2, 3);
        let manifest = stage.0.join(MANIFEST);
        fs::write(
            &manifest,
            signed_manifest(asset, &version, &digest(&candidate).unwrap()),
        )
        .unwrap();
        command_output(
            openssl()
                .args(["dgst", "-sha256", "-sign"])
                .arg(&secret)
                .arg("-out")
                .arg(stage.0.join(SIGNATURE))
                .arg(manifest),
            Duration::from_secs(3),
            8192,
        )
        .unwrap();
        verify(&candidate, &pin, &version).unwrap();
        assert!(verify(&candidate, &pin, &Version::new(1, 2, 4)).is_err());
        assert!(verify(&candidate, &"0".repeat(64), &version).is_err());
        header[63] = 1;
        fs::write(&candidate, header).unwrap();
        assert!(verify(&candidate, &pin, &version).is_err());
    }
}
