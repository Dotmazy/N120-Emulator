use super::{HEADER, PIPE, Status, UsbIp, management, put, reply_header, word};
use numworks::{Calculator, Firmware, Key, UsbPower};
use std::{
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, TcpStream},
    path::PathBuf,
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

const FRAME_PIXELS: usize = 320 * 240;
const PIXELS_PER_RECORD: usize = 48;
const COLORS: [u16; 2] = [0x07e0, 0x001f];

#[test]
#[ignore = "requires localhost access and Delta Raspberry Pi firmware in N120_USB_PI_FIXTURE"]
fn raspberry_pi_app_presents_a_bulk_usb_frame() {
    let fixture = PathBuf::from(std::env::var_os("N120_USB_PI_FIXTURE").unwrap());
    let firmware = Firmware {
        internal: fs::read(fixture.join("internal.bin")).unwrap(),
        slot_a: fs::read(fixture.join("external.bin")).unwrap(),
        ..Firmware::default()
    };
    for speed in [Some(1.0), None] {
        let mut calc = Calculator::boot(&firmware).unwrap();
        if let Some(multiplier) = speed {
            calc.set_virtual_speed(multiplier).unwrap();
        } else {
            calc.set_speed(0);
        }
        calc.run(None).unwrap();
        let boot_deadline = Instant::now() + Duration::from_secs(10);
        while calc.pixel_writes() < 122316 {
            assert!(Instant::now() < boot_deadline, "Delta boot timed out");
            tick(&mut calc);
        }
        for index in [2, 2, 2, 2, 3, 4, 2, 4] {
            for pressed in [true, false] {
                calc.key(Key::new(index).unwrap(), pressed);
                let edge_deadline = Instant::now() + Duration::from_secs(6);
                let end = calc.cycles() + crate::SWITCH_DWELL;
                while calc.cycles() < end {
                    assert!(Instant::now() < edge_deadline, "key replay timed out");
                    tick(&mut calc);
                }
            }
        }

        let mut bridge = UsbIp::start(0).unwrap();
        let port = bridge.port;
        for color_offset in [0, 1] {
            let bridge_status = bridge.status.clone();
            let host = thread::spawn(move || send_frame(port, color_offset, &bridge_status));
            let transfer_deadline = Instant::now() + Duration::from_secs(14);
            while !host.is_finished() {
                assert!(Instant::now() < transfer_deadline, "USB frame timed out");
                bridge.service(&mut calc);
                tick(&mut calc);
            }
            host.join().unwrap();

            let mut pixels = Vec::new();
            assert!(calc.frame(None, &mut pixels).unwrap().1);
            assert_eq!(pixels.len(), FRAME_PIXELS);
            assert!(pixels.iter().enumerate().all(|(index, &color)| {
                color == COLORS[(index / PIXELS_PER_RECORD + color_offset) % COLORS.len()]
            }));
            let detach_deadline = Instant::now() + Duration::from_secs(2);
            while calc.usb_host_attached() {
                assert!(Instant::now() < detach_deadline, "USB detach timed out");
                bridge.service(&mut calc);
                tick(&mut calc);
            }
            assert_eq!(calc.usb_power(), UsbPower::Disconnected);
        }
        println!(
            "Verified descriptor, settings, both {FRAME_PIXELS}-pixel frames, and reconnect at {speed:?}"
        );
    }
}

fn tick(calc: &mut Calculator) {
    let delay = calc
        .tick()
        .unwrap_or_else(|| panic!("guest stopped: {}", calc.status()));
    if !delay.is_zero() {
        thread::sleep(delay.clamp(Duration::from_micros(150), Duration::from_millis(2)));
    }
}

fn send_frame(port: u16, color_offset: usize, bridge_status: &Mutex<Status>) {
    let mut connection = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    connection
        .set_read_timeout(Some(Duration::from_secs(6)))
        .unwrap();
    connection
        .set_write_timeout(Some(Duration::from_secs(6)))
        .unwrap();
    let mut import = [0; 40];
    import[..2].copy_from_slice(&0x0111u16.to_be_bytes());
    import[2..4].copy_from_slice(&0x8003u16.to_be_bytes());
    import[8..11].copy_from_slice(b"1-1");
    connection.write_all(&import).unwrap();
    let mut reply = [0; 8];
    connection.read_exact(&mut reply).unwrap();
    assert_eq!(reply, management(0x8003, 0));
    let mut device = [0; 312];
    connection.read_exact(&mut device).unwrap();
    assert_eq!(&device[300..304], &[0x04, 0x83, 0xa2, 0x91]);

    let mut sequence = 0;
    let mut control = |kind, request, value: u16, length: u16, body: &[u8]| {
        let [value_low, value_high] = value.to_le_bytes();
        let [length_low, length_high] = length.to_le_bytes();
        send_urb(
            &mut connection,
            &mut sequence,
            0,
            [
                kind,
                request,
                value_low,
                value_high,
                0,
                0,
                length_low,
                length_high,
            ],
            body,
        )
        .unwrap_or_else(|status| panic!("USB control {kind:#04x}/{request:#04x} failed: {status}"))
    };
    let product = control(0x80, 6, 0x0302, 64, &[]);
    assert_eq!(product.get(1), Some(&3));
    let (units, trailing) = product[2..].as_chunks::<2>();
    assert!(trailing.is_empty());
    let name: Vec<_> = units.iter().copied().map(u16::from_le_bytes).collect();
    assert_eq!(String::from_utf16(&name).unwrap(), "Delta Raspberry Pi");
    let config = control(0x80, 6, 0x0200, u16::MAX, &[]);
    let config_length = u16::from_le_bytes([config[2], config[3]]);
    assert_eq!(config.len(), usize::from(config_length));
    assert_eq!(control(0x80, 6, 0x0200, config_length, &[]), config);
    control(0, 9, 1, 0, &[]);
    let capabilities = control(0xc0, 0x54, 1, 32, &[]);
    assert_eq!(&capabilities[..4], b"DPF1");
    control(0x40, 0x51, 1, 8, b"DPI1\x01\x00\x01\x00"); // Hello
    control(0x40, 0x51, 1, 8, b"DPI1\x01\x00\x02\x00"); // Ready
    let settings = control(0xc0, 0x53, 1, 280, &[]);
    assert_eq!(settings.len(), 280);
    assert_eq!(&settings[..5], b"DPS1\x01");
    for _ in 0..12 {
        assert_eq!(control(0xc0, 0x53, 1, 280, &[]), settings);
    }
    control(0x40, 0x59, 1, 4, b"DPB1"); // Enable bulk streaming
    control(0x40, 0x55, 1, 8, b"\x01\x00\x00\x00\x00\x00\x00\x00"); // Begin frame 1

    // Eight protocol chunks split across USB transfers and endpoint packets.
    let mut frame = Vec::new();
    for chunk in 0..8u32 {
        frame.extend_from_slice(b"DPB1");
        frame.extend_from_slice(&1000u32.to_le_bytes());
        frame.extend_from_slice(&1u32.to_le_bytes());
        frame.extend_from_slice(&chunk.to_le_bytes());
        for record in 0..200 {
            frame.push(1); // RGB565 fill record
            frame.extend_from_slice(&(PIXELS_PER_RECORD as u16).to_le_bytes());
            frame.extend_from_slice(&COLORS[(record + color_offset) % COLORS.len()].to_le_bytes());
        }
    }
    for transfer in frame.chunks(2017) {
        send_urb(&mut connection, &mut sequence, 1, [0; 8], transfer).unwrap();
    }
    let end_frame = [0x40, 0x57, 1, 0, 0, 0, 8, 0];
    let status = [0xc0, 0x50, 1, 0, 0, 0, 32, 0];
    send_urb(
        &mut connection,
        &mut sequence,
        0,
        end_frame,
        b"\x01\x00\x00\x00\x08\x00\x00\x00",
    )
    .unwrap();
    let status = send_urb(&mut connection, &mut sequence, 0, status, &[]).unwrap();
    assert_eq!(&status[..7], b"DPI1\x01\x03\x00"); // Streaming, no protocol error
    assert_eq!(&status[16..20], &1u32.to_le_bytes());

    // The firmware rejects GET_STATUS for endpoint zero. A supported request
    // on the same connection must still succeed and clear the bridge error.
    let endpoint_status = [0x82, 0, 0, 0, 0, 0, 2, 0];
    assert_eq!(
        send_urb(&mut connection, &mut sequence, 0, endpoint_status, &[]),
        Err(PIPE)
    );
    assert!(bridge_status.lock().unwrap().error.is_some());
    let settings_request = [0xc0, 0x53, 1, 0, 0, 0, 24, 1];
    assert_eq!(
        send_urb(&mut connection, &mut sequence, 0, settings_request, &[]).unwrap(),
        settings
    );
    assert!(bridge_status.lock().unwrap().error.is_none());
}

fn send_urb(
    stream: &mut TcpStream,
    sequence: &mut u32,
    endpoint: u32,
    setup: [u8; 8],
    body: &[u8],
) -> Result<Vec<u8>, i32> {
    *sequence += 1;
    let input = setup[0] & 0x80 != 0;
    let length = if input {
        u16::from_le_bytes([setup[6], setup[7]]) as usize
    } else {
        body.len()
    };
    let mut header = reply_header(1, *sequence);
    put(&mut header, 8, 0x10001);
    put(&mut header, 12, u32::from(input));
    put(&mut header, 16, endpoint);
    put(&mut header, 24, length as u32);
    header[40..].copy_from_slice(&setup);
    stream.write_all(&header).unwrap();
    stream.write_all(body).unwrap();

    let mut reply = [0; HEADER];
    stream.read_exact(&mut reply).unwrap();
    assert_eq!(word(&reply, 0), 3);
    assert_eq!(word(&reply, 4), *sequence);
    let status = word(&reply, 20) as i32;
    let received = word(&reply, 24) as usize;
    if status != 0 {
        assert_eq!(received, 0);
        return Err(status);
    }
    if input {
        assert!(received <= length);
        let mut data = vec![0; received];
        stream.read_exact(&mut data).unwrap();
        Ok(data)
    } else {
        assert_eq!(received, length);
        Ok(Vec::new())
    }
}
