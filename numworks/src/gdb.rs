//! Bounded GDB RSP service polled by the thread that owns the emulated board.

use std::{
    error::Error,
    ffi::OsString,
    fmt::Write as _,
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::Path,
    time::Duration,
};

use numworks::{Calculator, Firmware};
use stm32_emulator::{State, Width, engine::StopReason, memory::WatchpointKind};

const PACKET: usize = 4096;
const REGISTERS: [&str; 17] = [
    "r0", "r1", "r2", "r3", "r4", "r5", "r6", "r7", "r8", "r9", "r10", "r11", "r12", "sp", "lr",
    "pc", "xpsr",
];

pub(crate) struct Gdb {
    listener: TcpListener,
    client: Option<Client>,
    pub address: SocketAddr,
    pub error: Option<String>,
    xml: String,
}

struct Client {
    stream: TcpStream,
    input: Vec<u8>,
    output: Vec<u8>,
    last_reply: Vec<u8>,
    waiting_for_stop: bool,
    detached: bool,
}

impl Gdb {
    pub fn start(address: SocketAddr) -> io::Result<Self> {
        let listener = TcpListener::bind(address)?;
        listener.set_nonblocking(true)?;
        let mut xml = String::from(
            r#"<?xml version="1.0"?><!DOCTYPE target SYSTEM "gdb-target.dtd"><target><architecture>arm</architecture><feature name="org.gnu.gdb.arm.m-profile">"#,
        );
        for (index, register) in REGISTERS.into_iter().enumerate() {
            let (number, kind) = match index {
                13 => (13, "data_ptr"),
                15 => (15, "code_ptr"),
                16 => (25, "uint32"),
                _ => (index, "uint32"),
            };
            write!(
                xml,
                r#"<reg name="{register}" bitsize="32" regnum="{number}" type="{kind}"/>"#
            )
            .unwrap();
        }
        xml.push_str("</feature></target>");
        Ok(Self {
            address: listener.local_addr()?,
            listener,
            client: None,
            error: None,
            xml,
        })
    }

    pub fn connected(&self) -> bool {
        self.client.is_some()
    }

    pub fn service(&mut self, calc: &mut Calculator) {
        if let Some(client) = &mut self.client {
            match client.poll(calc, &self.xml) {
                Ok(true) => return,
                result => {
                    calc.debug_engine_mut().clear_debug_points();
                    if !client.detached {
                        calc.pause();
                    }
                    self.error = result.err().map(|error| error.to_string());
                    self.client = None;
                }
            }
        }
        match self.listener.accept() {
            Ok((stream, _)) => {
                let result = stream
                    .set_nonblocking(true)
                    .and_then(|()| stream.set_nodelay(true));
                if let Err(error) = result {
                    self.error = Some(error.to_string());
                    return;
                }
                calc.pause();
                self.error = None;
                self.client = Some(Client {
                    stream,
                    input: Vec::new(),
                    output: Vec::new(),
                    last_reply: Vec::new(),
                    waiting_for_stop: false,
                    detached: false,
                });
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => self.error = Some(error.to_string()),
        }
    }
}

impl Client {
    fn poll(&mut self, calc: &mut Calculator, xml: &str) -> io::Result<bool> {
        if self.output.is_empty() && !self.detached {
            let mut received = [0; PACKET + 4];
            match self.stream.read(&mut received) {
                Ok(0) => return Ok(false),
                Ok(size) => self.input.extend_from_slice(&received[..size]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }

            while self.output.is_empty() && !self.input.is_empty() {
                match self.input[0] {
                    3 => {
                        self.input.remove(0);
                        calc.pause();
                        self.waiting_for_stop = false;
                        self.reply("S02");
                    }
                    b'$' => {
                        let Some(hash) = self.input.iter().position(|&byte| byte == b'#') else {
                            if self.input.len() > PACKET + 1 {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "GDB packet exceeds the size limit",
                                ));
                            }
                            break;
                        };
                        if self.input.len() < hash + 3 {
                            break;
                        }
                        let frame: Vec<_> = self.input.drain(..hash + 3).collect();
                        let payload = &frame[1..hash];
                        let expected = std::str::from_utf8(&frame[hash + 1..])
                            .ok()
                            .and_then(|text| u8::from_str_radix(text, 16).ok());
                        if payload.len() > PACKET || expected != Some(checksum(payload)) {
                            self.output.push(b'-');
                        } else {
                            self.output.push(b'+');
                            if let Ok(command) = std::str::from_utf8(payload) {
                                self.command(calc, xml, command);
                            } else {
                                self.reply("");
                            }
                        }
                    }
                    b'-' => {
                        self.input.remove(0);
                        self.output.extend_from_slice(&self.last_reply);
                    }
                    _ => {
                        self.input.remove(0);
                    }
                }
            }
        }
        if self.waiting_for_stop && !calc.engine().is_running() {
            self.waiting_for_stop = false;
            self.reply(&stop_reply(calc));
        }
        if !self.output.is_empty() {
            match self.stream.write(&self.output) {
                Ok(0) => return Ok(false),
                Ok(length) => {
                    self.output.drain(..length);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        Ok(!self.detached || !self.output.is_empty())
    }

    fn reply(&mut self, text: &str) {
        self.last_reply = format!("${text}#{:02x}", checksum(text.as_bytes())).into_bytes();
        self.output.extend_from_slice(&self.last_reply);
    }

    fn command(&mut self, calc: &mut Calculator, xml: &str, command: &str) {
        let Some((verb, args)) = command.split_at_checked(1) else {
            self.reply("");
            return;
        };
        let result = match (verb, args) {
            ("?", "") => Ok(stop_reply(calc)),
            ("q", "Attached") => Ok("1".into()),
            ("q", "C") => Ok("QC1".into()),
            ("q", "fThreadInfo") => Ok("m1".into()),
            ("q", "sThreadInfo") => Ok("l".into()),
            ("q", _) if args.starts_with("Supported") => {
                Ok("PacketSize=1000;qXfer:features:read+;hwbreak+".into())
            }
            ("q", _) if args.starts_with("Xfer:features:read:target.xml:") => {
                xml_section(xml, &args["Xfer:features:read:target.xml:".len()..])
            }
            ("H", "g0" | "g1" | "g-1" | "c0" | "c1" | "c-1") | ("T", "1") => Ok("OK".into()),
            ("g" | "p" | "G" | "P" | "m" | "M", _) if calc.engine().is_running() => Err(()),
            ("g", "") => {
                let cpu = calc.engine().cpu();
                let mut response = String::new();
                for value in cpu.registers().into_iter().chain([cpu.xpsr()]) {
                    push_hex(&mut response, &value.to_le_bytes());
                }
                Ok(response)
            }
            ("p", _) => read_register(calc, args),
            ("P", _) => write_register(calc, args).map(|()| "OK".into()),
            ("G", _) => write_registers(calc, args).map(|()| "OK".into()),
            ("m", _) => read_memory(calc, args),
            ("M", _) => write_memory(calc, args).map(|()| "OK".into()),
            ("Z" | "z", _) if args.starts_with("0,") || args.starts_with("1,") => {
                breakpoint(calc, &args[2..], verb == "Z").map(|()| "OK".into())
            }
            ("Z" | "z", _) if matches!(args.as_bytes(), [b'2'..=b'4', b',', ..]) => {
                watchpoint(calc, args, verb == "Z").map(|()| "OK".into())
            }
            ("v", "Cont?") => Ok("vCont;c;s".into()),
            ("c", _) | ("v", "Cont;c" | "Cont;c:1") => {
                if resume(calc, if verb == "v" { "" } else { args }).is_ok() {
                    self.waiting_for_stop = true;
                    return;
                }
                Err(())
            }
            ("s", _) | ("v", "Cont;s" | "Cont;s:1") => {
                set_pc(calc, if verb == "v" { "" } else { args })
                    .and_then(|()| calc.step().map_err(|_| ()))
                    .map(|()| stop_reply(calc))
            }
            ("D", "") => {
                self.detached = true;
                let engine = calc.debug_engine_mut();
                engine.clear_debug_points();
                if matches!(engine.state(), State::Paused(_)) {
                    let _ = calc.run(None);
                }
                Ok("OK".into())
            }
            _ => Ok(String::new()),
        };
        self.reply(&result.unwrap_or_else(|()| "E01".into()));
    }
}

fn stop_reply(calc: &Calculator) -> String {
    match calc.status() {
        State::Paused(StopReason::DebugWatchpoint(hit)) => {
            let kind = match hit.kind {
                WatchpointKind::Write => "watch",
                WatchpointKind::Read => "rwatch",
                WatchpointKind::Access => "awatch",
            };
            return format!("T05thread:1;{kind}:{:x};", hit.address);
        }
        State::Paused(StopReason::DebugBreakpoint) => "T05thread:1;hwbreak:;",
        State::Paused(StopReason::CpuLockUp) => "S0b",
        State::Faulted(stm32_emulator::cpu::CpuError::Unsupported { .. }) => "S04",
        State::Faulted(_) => "S0b",
        _ => "S05",
    }
    .into()
}

fn checksum(payload: &[u8]) -> u8 {
    payload.iter().copied().fold(0, u8::wrapping_add)
}

fn xml_section(xml: &str, args: &str) -> Result<String, ()> {
    let (offset, length) = pair(args)?;
    let offset = offset as usize;
    let end = offset.saturating_add(length.min(PACKET - 1)).min(xml.len());
    if offset >= xml.len() {
        return Ok("l".into());
    }
    let mark = if end == xml.len() { 'l' } else { 'm' };
    Ok(format!("{mark}{}", &xml[offset..end]))
}

fn read_register(calc: &Calculator, args: &str) -> Result<String, ()> {
    let cpu = calc.engine().cpu();
    let value = match number(args)? {
        25 => cpu.xpsr(),
        index => *cpu.registers().get(index as usize).ok_or(())?,
    };
    let mut response = String::new();
    push_hex(&mut response, &value.to_le_bytes());
    Ok(response)
}

fn write_register(calc: &mut Calculator, args: &str) -> Result<(), ()> {
    let (index, encoded) = args.split_once('=').ok_or(())?;
    let value = u32::from_le_bytes(parse_hex(encoded)?.try_into().map_err(|_| ())?);
    calc.debug_engine_mut()
        .set_debug_register(number(index)? as usize, value)
        .map_err(|_| ())
}

fn write_registers(calc: &mut Calculator, args: &str) -> Result<(), ()> {
    let data: [u8; 68] = parse_hex(args)?.try_into().map_err(|_| ())?;
    let engine = calc.debug_engine_mut();
    engine
        .set_debug_register(25, u32::from_le_bytes(data[64..].try_into().unwrap()))
        .map_err(|_| ())?;
    for (index, &bytes) in data[..64].as_chunks::<4>().0.iter().enumerate() {
        let value = u32::from_le_bytes(bytes);
        // A bulk write of unchanged registers must preserve WFI/WFE state.
        if value != engine.cpu().registers()[index] {
            engine.set_debug_register(index, value).map_err(|_| ())?;
        }
    }
    Ok(())
}

fn read_memory(calc: &Calculator, args: &str) -> Result<String, ()> {
    let (address, length) = pair(args)?;
    let mut response = String::new();
    for (address, width) in addresses(address, length)? {
        let value = calc.read_memory(address, width).map_err(|_| ())?;
        push_hex(
            &mut response,
            &value.to_le_bytes()[..width.bytes() as usize],
        );
    }
    Ok(response)
}

fn write_memory(calc: &mut Calculator, args: &str) -> Result<(), ()> {
    let (range, encoded) = args.split_once(':').ok_or(())?;
    let (start, length) = pair(range)?;
    let data = parse_hex(encoded)?;
    if length != data.len() {
        return Err(());
    }
    let bus = calc.debug_engine_mut().bus_mut();
    for (address, width) in addresses(start, length)? {
        bus.check_write(address, width).map_err(|_| ())?;
    }
    for (address, width) in addresses(start, length)? {
        let offset = (address - start) as usize;
        let mut value = [0; 4];
        value[..width.bytes() as usize]
            .copy_from_slice(&data[offset..offset + width.bytes() as usize]);
        bus.write(address, width, u32::from_le_bytes(value))
            .map_err(|_| ())?;
    }
    Ok(())
}

fn addresses(start: u32, length: usize) -> Result<impl Iterator<Item = (u32, Width)>, ()> {
    if length > PACKET / 2 || (length != 0 && start.checked_add(length as u32 - 1).is_none()) {
        return Err(());
    }
    let mut offset = 0;
    Ok(std::iter::from_fn(move || {
        let remaining = length - offset;
        if remaining == 0 {
            return None;
        }
        let address = start + offset as u32;
        let width = if address.is_multiple_of(4) && remaining >= 4 {
            Width::Word
        } else if address.is_multiple_of(2) && remaining >= 2 {
            Width::Half
        } else {
            Width::Byte
        };
        offset += width.bytes() as usize;
        Some((address, width))
    }))
}

fn set_pc(calc: &mut Calculator, args: &str) -> Result<(), ()> {
    if !args.is_empty() {
        calc.debug_engine_mut()
            .set_debug_register(15, number(args)?)
            .map_err(|_| ())?;
    }
    Ok(())
}

fn resume(calc: &mut Calculator, args: &str) -> Result<(), ()> {
    set_pc(calc, args)?;
    calc.run(None).map_err(|_| ())
}

fn breakpoint(calc: &mut Calculator, args: &str, enabled: bool) -> Result<(), ()> {
    let (address, kind) = pair(args)?;
    if !matches!(kind, 2..=4) {
        return Err(());
    }
    calc.debug_engine_mut()
        .set_debug_breakpoint(address, enabled);
    Ok(())
}

fn watchpoint(calc: &mut Calculator, args: &str, enabled: bool) -> Result<(), ()> {
    let kind = match args.as_bytes()[0] {
        b'2' => WatchpointKind::Write,
        b'3' => WatchpointKind::Read,
        b'4' => WatchpointKind::Access,
        _ => return Err(()),
    };
    let (address, length) = pair(&args[2..])?;
    calc.debug_engine_mut()
        .set_debug_watchpoint(kind, address, length as u32, enabled)
        .map_err(|_| ())
}

fn pair(text: &str) -> Result<(u32, usize), ()> {
    let (a, b) = text.split_once(',').ok_or(())?;
    Ok((number(a)?, number(b)? as usize))
}

fn number(text: &str) -> Result<u32, ()> {
    u32::from_str_radix(text, 16).map_err(|_| ())
}

fn parse_hex(text: &str) -> Result<Vec<u8>, ()> {
    if !text.is_ascii() || !text.len().is_multiple_of(2) {
        return Err(());
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&text[index..index + 2], 16).map_err(|_| ()))
        .collect()
}

fn push_hex(output: &mut String, bytes: &[u8]) {
    for byte in bytes {
        write!(output, "{byte:02x}").unwrap();
    }
}

pub(crate) fn serve(mut args: impl Iterator<Item = OsString>) -> Result<(), Box<dyn Error>> {
    let usage = "usage: numworks --gdb-serve INTERNAL.bin [EXTERNAL.bin|-] [BIND_ADDRESS:PORT]";
    let internal = args.next().ok_or(usage)?;
    let external = args.next();
    let address = args
        .next()
        .map_or(Ok(([127, 0, 0, 1], 3333).into()), |address| {
            address.to_string_lossy().parse()
        })?;
    if args.next().is_some() {
        return Err(usage.into());
    }
    let mut images = Firmware {
        slot_a: match external {
            Some(path) if path != "-" => crate::read_image(Path::new(&path), 8 * 1024 * 1024)?,
            _ => Vec::new(),
        },
        ..Firmware::default()
    };
    crate::read_internal(Path::new(&internal), &mut images)?;
    let mut calc = Calculator::boot(&images)?;
    calc.set_virtual_speed(1.0)?;
    let mut server = Gdb::start(address)?;
    println!("GDB listening on {}", server.address);
    loop {
        server.service(&mut calc);
        let delay = calc.tick().unwrap_or(Duration::from_millis(2));
        if !delay.is_zero() {
            std::thread::sleep(delay.min(Duration::from_millis(2)));
        }
    }
}
