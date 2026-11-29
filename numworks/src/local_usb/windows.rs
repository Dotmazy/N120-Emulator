//! Windows host importer using an installed usbip-win2 client.

use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::{self, Receiver, Sender},
    time::Duration,
};

use super::{Attachment, Update};
use crate::host_process::bounded_output;

pub(crate) const SETUP_URL: &str = "https://github.com/vadimgrn/usbip-win2/releases";
const MAX_IMPORTER_OUTPUT: u64 = 512 * 1024;

pub(crate) fn setup_ui(ui: &mut eframe::egui::Ui) {
    ui.hyperlink_to("Windows USB/IP driver setup", SETUP_URL);
}

pub(super) fn client() -> Result<PathBuf, String> {
    installed_client()
        .ok_or_else(|| "Install the signed usbip-win2 Windows importer to connect locally.".into())
}

fn installed_client() -> Option<PathBuf> {
    ["ProgramW6432", "ProgramFiles"]
        .into_iter()
        .filter_map(std::env::var_os)
        .filter(|directory| Path::new(directory).is_absolute())
        .map(|directory| PathBuf::from(directory).join(r"USBip\usbip.exe"))
        .find(|path| path.is_file())
}

pub(super) fn connect(
    client: &Path,
    server_port: u16,
    stop: &Receiver<()>,
    updates: &Sender<Update>,
) -> Result<(), String> {
    run(client, &["port"], Duration::from_secs(3)).map_err(|error| {
        format!("The Windows USB/IP driver is unavailable to this process. {error}")
    })?;
    if matches!(stop.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
        return Ok(());
    }
    let uri = format!("usbip://127.0.0.1:{server_port}/1-1");
    let server_port = server_port.to_string();
    let attached = run(
        client,
        &["-t", &server_port, "attach", "-r", "127.0.0.1", "-b", "1-1"],
        Duration::from_secs(15),
    );
    let port_list = run(client, &["port"], Duration::from_secs(3));
    let port = match (attached, port_list) {
        (Ok(_), Ok(list)) => find_port(&list, &uri)
            .ok_or("Windows did not report an imported device at the emulator's address.")?,
        (Err(error), Ok(list)) => {
            if let Some(port) = find_port(&list, &uri) {
                detach(client, port)?;
            }
            return Err(format!("Windows USB/IP attachment failed. {error}"));
        }
        (_, Err(error)) => {
            return Err(format!(
                "Could not query the Windows USB/IP driver. {error}"
            ));
        }
    };
    let _ = updates.send(Update::Attached(Attachment { port: Some(port) }));
    let _ = stop.recv();
    let list = run(client, &["port"], Duration::from_secs(3))?;
    if find_port(&list, &uri) == Some(port) {
        detach(client, port)?;
    }
    Ok(())
}

fn detach(client: &Path, port: u16) -> Result<(), String> {
    run(
        client,
        &["detach", "-p", &port.to_string()],
        Duration::from_secs(3),
    )
    .map(drop)
    .map_err(|error| format!("Could not detach Windows USB/IP port {port}. {error}"))
}

fn find_port(list: &str, uri: &str) -> Option<u16> {
    let mut port = None;
    for line in list.lines().map(str::trim) {
        if let Some((number, _)) = line
            .strip_prefix("Port ")
            .and_then(|line| line.split_once(':'))
        {
            port = number.trim().parse().ok();
        } else if line.strip_prefix("-> ") == Some(uri) {
            return port;
        }
    }
    None
}

fn run(client: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    let output = bounded_output(
        Command::new(client).args(args),
        timeout,
        MAX_IMPORTER_OUTPUT,
        MAX_IMPORTER_OUTPUT,
    )
    .map_err(|error| format!("usbip.exe {}. {error}", args.join(" ")))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let message = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "usbip.exe exited with {}. {}",
            output.status,
            message.trim()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{local_usb::LocalUsb, usb_ip::UsbIp};
    use std::time::Instant;

    #[test]
    fn importer_output_larger_than_the_pipe_buffer_does_not_stall() {
        let powershell = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        let output = run(
            &powershell,
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "[Console]::Out.Write('x' * 262144); [Console]::Error.Write('e' * 262144)",
            ],
            Duration::from_secs(5),
        )
        .unwrap();
        assert_eq!(output, "x".repeat(262_144));
    }

    #[test]
    fn recognizes_only_the_emulators_imported_port() {
        let list = "Port 01: device in use\r\n    -> usbip://127.0.0.1:3240/1-1\r\n\
                    Port 02: device in use\r\n    -> usbip://127.0.0.1:65002/1-1\r\n";
        assert_eq!(find_port(list, "usbip://127.0.0.1:65002/1-1"), Some(2));
        assert_eq!(find_port(list, "usbip://127.0.0.1:65002/1"), None);
    }

    #[test]
    #[ignore = "requires the Windows USB/IP driver, localhost access, and CDC fixture firmware"]
    fn windows_importer_connects_disconnects_and_reconnects() {
        let fixture = PathBuf::from(std::env::var_os("N120_USB_CDC_FIXTURE").unwrap());
        let mut calc = numworks::Calculator::boot(&numworks::Firmware {
            internal: std::fs::read(fixture.join("internal.bin")).unwrap(),
            slot_a: std::fs::read(fixture.join("persistent.bin")).unwrap(),
            ..Default::default()
        })
        .unwrap();
        calc.set_usb_power(numworks::UsbPower::Charging);
        calc.set_speed(0);
        calc.run(None).unwrap();
        let mut bridge = UsbIp::start(0).unwrap();
        let importer = installed_client().expect("installed usbip-win2 importer");
        for external_detach in [false, true, false] {
            let mut client = LocalUsb::start(bridge.port).unwrap();
            let deadline = Instant::now() + Duration::from_secs(22);
            let mut port = None;
            loop {
                bridge.service(&mut calc);
                calc.tick();
                if external_detach && port.is_some() && !bridge.status().0 {
                    // The desktop uses the same bridge status to stop an importer
                    // whose connection has been removed outside the emulator.
                    client.disconnect();
                }
                match client.updates.try_recv() {
                    Ok(Update::Attached(Attachment {
                        port: Some(attached_port),
                    })) => {
                        assert_ne!(attached_port, 0);
                        assert!(bridge.status().0);
                        assert!(calc.usb_host_attached());
                        port = Some(attached_port);
                        if external_detach {
                            detach(&importer, attached_port).unwrap();
                        } else {
                            client.disconnect();
                        }
                    }
                    Ok(Update::Attached(_)) => panic!("missing Windows importer port"),
                    Ok(Update::Finished(result)) => {
                        result.unwrap();
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => {}
                    Err(error) => panic!("Windows importer exited: {error}"),
                }
                assert!(
                    Instant::now() < deadline,
                    "Windows USB/IP operation timed out"
                );
            }
            let port = port.expect("host must have reported an imported port");
            let deadline = Instant::now() + Duration::from_secs(2);
            while calc.usb_host_attached() {
                bridge.service(&mut calc);
                calc.tick();
                assert!(
                    Instant::now() < deadline,
                    "emulated VBUS did not return to its base state"
                );
            }
            assert_eq!(calc.usb_power(), numworks::UsbPower::Charging);
            let list = run(&importer, &["port"], Duration::from_secs(3)).unwrap();
            let uri = format!("usbip://127.0.0.1:{}/1-1", bridge.port);
            assert_ne!(find_port(&list, &uri), Some(port));
        }
    }
}
