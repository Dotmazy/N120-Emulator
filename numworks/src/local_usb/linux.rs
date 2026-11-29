//! Attach the loopback export to the kernel's VHCI host controller.

use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::{Receiver, Sender},
    time::Duration,
};

use super::{Attachment, Update};
use crate::host_process::bounded_output_until;

const PKEXEC: &str = "/usr/bin/pkexec";

pub(crate) fn setup_ui(ui: &mut eframe::egui::Ui) {
    ui.label("Install your distribution’s usbip client and polkit authentication agent, then load vhci_hcd with sudo modprobe vhci_hcd.");
}

pub(super) fn client() -> Result<PathBuf, String> {
    if !Path::new("/sys/bus/platform/drivers/vhci_hcd").is_dir() {
        return Err("The Linux USB/IP host driver is unavailable. Load vhci_hcd and retry.".into());
    }
    if !Path::new(PKEXEC).is_file() {
        return Err("Local USB on Linux requires pkexec and a desktop polkit agent.".into());
    }
    ["/usr/sbin/usbip", "/usr/bin/usbip"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .map(PathBuf::from)
        .ok_or_else(|| "Install the distribution's usbip client to connect locally.".into())
}

pub(super) fn connect(
    client: &Path,
    server_port: u16,
    stop: &Receiver<()>,
    updates: &Sender<Update>,
) -> Result<(), String> {
    let cancelled = || !matches!(stop.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
    let output = bounded_output_until(
        Command::new(PKEXEC)
            .arg("--disable-internal-agent")
            .arg(client)
            .args([
                "--tcp-port",
                &server_port.to_string(),
                "attach",
                "-r",
                "127.0.0.1",
                "-b",
                "1-1",
            ]),
        Duration::from_secs(60),
        32 * 1024,
        32 * 1024,
        cancelled,
    );
    if cancelled() {
        return Ok(());
    }
    let output = output.map_err(|error| format!("Linux USB/IP attachment failed. {error}"))?;
    if !output.status.success() {
        let details = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "Linux USB/IP attachment exited with {}. {}",
            output.status,
            details.trim()
        ));
    }
    let _ = updates.send(Update::Attached(Attachment { port: None }));
    let _ = stop.recv();
    // The desktop now closes this private listener and its session socket.
    // VHCI tears down the virtual device when its socket closes.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{local_usb::LocalUsb, usb_ip::UsbIp};
    use std::{fs, time::Instant};

    #[test]
    #[ignore = "needs vhci_hcd, an authorized usbip client, and N120_USB_CDC_FIXTURE"]
    fn linux_importer_attaches_and_reconnects() {
        let fixture = PathBuf::from(std::env::var_os("N120_USB_CDC_FIXTURE").unwrap());
        let mut calc = numworks::Calculator::boot(&numworks::Firmware {
            internal: fs::read(fixture.join("internal.bin")).unwrap(),
            slot_a: fs::read(fixture.join("persistent.bin")).unwrap(),
            ..Default::default()
        })
        .unwrap();
        calc.set_usb_power(numworks::UsbPower::Charging);
        calc.set_speed(0);
        calc.run(None).unwrap();

        for _ in 0..2 {
            let mut bridge = UsbIp::start(0).unwrap();
            let mut importer = LocalUsb::start(bridge.port).unwrap();
            let deadline = Instant::now() + Duration::from_secs(65);
            let mut attached = false;
            loop {
                bridge.service(&mut calc);
                calc.tick();
                match importer.updates.try_recv() {
                    Ok(Update::Attached(_)) => {
                        assert!(bridge.status().0);
                        assert!(calc.usb_host_attached());
                        attached = true;
                        importer.disconnect();
                    }
                    Ok(Update::Finished(result)) => {
                        result.unwrap();
                        break;
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                    Err(error) => panic!("Linux importer exited: {error}"),
                }
                assert!(
                    Instant::now() < deadline,
                    "Linux USB/IP operation timed out"
                );
            }
            assert!(attached);
            bridge.disconnect_for_reset(&mut calc);
            drop(bridge);
            assert!(!calc.usb_host_attached());
            assert_eq!(calc.usb_power(), numworks::UsbPower::Charging);
        }
    }
}
