use semver::Version;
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

pub(super) fn curl_command() -> io::Result<Command> {
    Ok(Command::new("/usr/bin/curl"))
}
pub(super) fn create_stage(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)
}
pub(super) fn verify(path: &Path, _version: &Version) -> Result<(), Box<dyn Error>> {
    let machine = match std::env::consts::ARCH {
        "x86_64" => 62,
        "aarch64" => 183,
        _ => return Err("Unsupported Linux architecture".into()),
    };
    let mut header = [0; 20];
    fs::File::open(path)?.read_exact(&mut header)?;
    if &header[..7] != b"\x7fELF\x02\x01\x01"
        || !matches!(u16::from_le_bytes([header[16], header[17]]), 2 | 3)
        || u16::from_le_bytes([header[18], header[19]]) != machine
    {
        return Err("Update asset is not an ELF executable for this Linux architecture.".into());
    }
    Ok(())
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
