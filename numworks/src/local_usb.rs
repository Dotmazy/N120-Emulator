use std::{
    sync::mpsc::{self, Receiver, Sender},
    thread,
};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "windows")]
mod windows;

pub(crate) use host::setup_ui;
#[cfg(target_os = "linux")]
use linux as host;
#[cfg(target_os = "windows")]
use windows as host;

pub(crate) struct LocalUsb {
    stop: Option<Sender<()>>,
    pub updates: Receiver<Update>,
    pub connection: Option<Attachment>,
}

pub(crate) struct Attachment {
    port: Option<u16>,
}

impl Attachment {
    pub fn label(&self) -> String {
        match self.port {
            Some(port) => format!("Connected to this PC via USB/IP port {port}"),
            None => "Connected to this PC via USB/IP".into(),
        }
    }
}

pub(crate) enum Update {
    Attached(Attachment),
    Finished(Result<(), String>),
}

impl LocalUsb {
    pub fn start(server_port: u16) -> Result<Self, String> {
        let client = host::client()?;
        let (stop, shutdown) = mpsc::channel();
        let (send, updates) = mpsc::channel();
        thread::Builder::new()
            .name("N120 local USB importer".into())
            .spawn(move || {
                let result = host::connect(&client, server_port, &shutdown, &send);
                let _ = send.send(Update::Finished(result));
            })
            .map_err(|error| error.to_string())?;
        Ok(Self {
            stop: Some(stop),
            updates,
            connection: None,
        })
    }

    pub fn disconnect(&mut self) {
        self.stop = None;
    }

    pub fn disconnecting(&self) -> bool {
        self.stop.is_none()
    }
}
