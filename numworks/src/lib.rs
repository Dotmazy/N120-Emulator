//! Platform-independent NumWorks N120 board model.

mod backlight;
mod board;
mod crc;
mod dfuse;
mod exti;
mod flash;
mod keyboard;
mod lcd;
mod rtc;
mod timer;
mod usb;

const BOARD_CLOCK_HZ: u32 = 64_000_000;

pub use board::{BootMode, Calculator, Firmware, SessionCapture, Slot, UsbPower};
pub use keyboard::{Key, KeyboardRevision, artwork_keys};
pub use lcd::{
    DEFAULT_ID as DEFAULT_LCD_ID, FrameUpdate, GammaStatus, HEIGHT, IDS as LCD_IDS, LcdDiagnostics,
    WIDTH,
};
pub use usb::{UsbControl, UsbPacket};

/// Three firmware keyboard scans at the programmed N120 scan interval.
pub const SWITCH_DWELL: u64 = 8_100_000;
