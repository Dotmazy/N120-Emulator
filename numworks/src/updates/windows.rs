use semver::Version;
use std::{
    error::Error,
    fs,
    io::{self, Read},
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0},
    Storage::FileSystem::ReplaceFileW,
    System::Threading::{OpenProcess, WaitForSingleObject},
};

use super::{PIN_ENV, command_output};
const SYNCHRONIZE: u32 = 0x0010_0000;

pub(super) fn asset_name() -> Result<(&'static str, u16), Box<dyn Error>> {
    match std::env::consts::ARCH {
        "x86_64" => Ok(("numworks-windows-x64.exe", 0x8664)),
        "aarch64" => Ok(("numworks-windows-arm64.exe", 0xaa64)),
        _ => Err("This Windows architecture has no supported update asset.".into()),
    }
}

pub(super) fn curl_command() -> io::Result<Command> {
    Ok(Command::new(system_tool("curl.exe")?))
}

pub(super) fn create_stage(path: &Path) -> io::Result<()> {
    fs::create_dir(path)
}

fn system_tool(name: &str) -> io::Result<PathBuf> {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .filter(|root| root.is_absolute())
        .ok_or_else(|| io::Error::other("SystemRoot is unavailable"))?;
    Ok(root.join("System32").join(name))
}

pub(super) fn verify(path: &Path, pin: &str, version: &Version) -> Result<(), Box<dyn Error>> {
    use std::io::{Seek, SeekFrom};
    let mut file = fs::File::open(path)?;
    let mut header = [0; 64];
    file.read_exact(&mut header)?;
    if &header[..2] != b"MZ" {
        return Err("Release asset is not a Windows executable.".into());
    }
    let pe = u32::from_le_bytes(header[60..64].try_into().unwrap());
    file.seek(SeekFrom::Start(u64::from(pe)))?;
    let mut signature = [0; 6];
    file.read_exact(&mut signature)?;
    if &signature[..4] != b"PE\0\0"
        || u16::from_le_bytes(signature[4..].try_into().unwrap()) != asset_name()?.1
    {
        return Err("Release asset targets a different Windows architecture.".into());
    }
    const SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
$path = $env:N120_VERIFY_EXECUTABLE
$signature = Get-AuthenticodeSignature -LiteralPath $path
if ($signature.Status -ne 'Valid' -or !$signature.SignerCertificate) { throw 'Authenticode verification failed.' }
$hash = [System.Security.Cryptography.SHA256]::Create()
try { $pin = [BitConverter]::ToString($hash.ComputeHash($signature.SignerCertificate.RawData)).Replace('-', '') }
finally { $hash.Dispose() }
if ($pin -ne $env:N120_UPDATE_SIGNER) { throw 'The certificate does not match the configured signing certificate.' }
$info = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($path)
$version = '{0}.{1}.{2}' -f $info.FileMajorPart,$info.FileMinorPart,$info.FileBuildPart
if ($info.ProductName -ne 'NumWorks N120 Emulator' -or $version -ne $env:N120_VERIFY_VERSION) { throw 'Signed product or file version does not match the release.' }
"#;
    let expected = format!("{}.{}.{}", version.major, version.minor, version.patch);
    command_output(
        Command::new(system_tool(r"WindowsPowerShell\v1.0\powershell.exe")?)
            .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
            .env("N120_VERIFY_EXECUTABLE", path)
            .env(PIN_ENV, pin)
            .env("N120_VERIFY_VERSION", expected),
        Duration::from_secs(8),
        8192,
    )?;
    Ok(())
}

pub(super) fn replace(destination: &Path, source: &Path, backup: Option<&Path>) -> io::Result<()> {
    let wide = |path: &Path| -> Vec<u16> { path.as_os_str().encode_wide().chain([0]).collect() };
    let destination = wide(destination);
    let source = wide(source);
    let backup = backup.map(wide);
    // Pointers refer to NUL-terminated UTF-16 buffers kept alive through the call.
    let done = unsafe {
        ReplaceFileW(
            destination.as_ptr(),
            source.as_ptr(),
            backup
                .as_ref()
                .map_or(std::ptr::null(), |path| path.as_ptr()),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if done != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

pub(super) fn wait_for_exit(pid: u32) -> io::Result<()> {
    // SYNCHRONIZE permits only waiting for the existing process handle.
    let process = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
    if process.is_null() {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            Ok(())
        } else {
            Err(error)
        };
    }
    let result = unsafe { WaitForSingleObject(process, 20_000) };
    unsafe {
        CloseHandle(process);
    }
    if result == WAIT_OBJECT_0 {
        Ok(())
    } else {
        Err(io::Error::other("The old emulator process did not exit."))
    }
}
