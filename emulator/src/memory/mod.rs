use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap},
    error::Error,
    fmt,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::{
    peripherals::{Device, Gpio, Rcc, StorageOperation, system},
    profiles::{CpuType, MemoryKind, PeripheralKind, Profile},
    snapshot::SnapshotError,
};

mod mpu;

pub(crate) use mpu::Mpu;
use mpu::Use;

const PAGE_SIZE: usize = 4096;

/// Extra core cycles a core access to a peripheral register takes, for the
/// Cortex-M7's bus matrix and AHB/APB bridges. shortcut: one figure for every
/// peripheral; measure per bus on hardware if timing needs to be closer.
const PERIPHERAL_WAIT_CYCLES: u64 = 16;

const DATA_MAPPING_SLOTS: usize = 16;

/// The `Bus::data_mappings` slot for `address`, by 1 KiB block: the
/// smallest peripheral mapping.
#[inline(always)]
fn data_mapping_slot(address: u32) -> usize {
    ((address >> 10).wrapping_mul(0x9e37_79b1) >> 28) as usize
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum Width {
    Byte = 1,
    Half = 2,
    Word = 4,
}

impl Width {
    pub fn bytes(self) -> u32 {
        self as u32
    }

    /// The width of a 1, 2 or 4 byte access.
    pub(crate) fn from_bytes(bytes: u32) -> Self {
        match bytes {
            1 => Self::Byte,
            2 => Self::Half,
            _ => Self::Word,
        }
    }

    pub(crate) fn mask(self) -> u32 {
        match self {
            Self::Byte => 0xff,
            Self::Half => 0xffff,
            Self::Word => u32::MAX,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Access {
    Read = 1,
    Write = 2,
    Execute = 4,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryError(String);

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for MemoryError {}

pub struct Bus {
    mappings: Vec<Mapping>,
    fetch_mapping: Cell<Option<usize>>,
    /// Recently used data mappings by address hash, so alternating accesses
    /// to a few peripherals skip the search. Entries are hints: a hit is
    /// used only if that mapping covers the address.
    data_mappings: [Cell<u32>; DATA_MAPPING_SLOTS],
    storage: Vec<Storage>,
    devices: Vec<Box<dyn Device>>,
    optional_snapshot_devices: Vec<usize>,
    controlled_storage: Vec<Option<usize>>,
    system_cycles: Option<Arc<AtomicU64>>,
    system: Option<system::System>,
    // Board ticks per core cycle (32.32) and the fraction of a tick not yet
    // counted. Instructions take one core cycle; peripheral accesses more.
    // shortcut: the fraction is not saved in sessions, so a resumed session
    // may be up to one board tick off; save it if exact resumes matter.
    retire_scale: Arc<AtomicU64>,
    retire_fraction: Cell<u64>,
    timed_devices: Vec<usize>,
    cycle_events: CycleEvents,
    sleep_pace_deadline: Option<u64>,
    // Bumped when mappings or devices change, which drops all decoded blocks.
    code_epoch: u64,
    // Bumped when host pointers from `fast_page` may no longer be valid.
    memory_epoch: u64,
    // The MPU configuration, and the core's (privileged, negative priority)
    // context while it runs. Host accesses have no context and are not
    // checked.
    mpu: Mpu,
    core: Option<(bool, bool)>,
    last_core: (bool, bool),
    // Bumped when the MPU configuration (`mpu_epoch`) or, with the MPU on,
    // the core's context (`access_epoch`) changes.
    mpu_epoch: u64,
    access_epoch: u64,
    // The address of the last access the MPU refused, and whether it was a
    // fetch, for the MemManage fault.
    mpu_fault: Cell<Option<(u32, bool)>>,
    // Per 4 KiB page: low 32 bits of `mpu_epoch`, page number, privilege
    // and the permitted uses, for pages one MPU check covers.
    mpu_pages: [Cell<u64>; 64],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WatchpointKind {
    Write,
    Read,
    Access,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchpointHit {
    pub kind: WatchpointKind,
    pub address: u32,
}

#[derive(PartialEq, Eq)]
struct Watchpoint {
    kind: WatchpointKind,
    start: u32,
    end: u64,
}

#[derive(Default)]
pub(crate) struct Watchpoints {
    points: Vec<Watchpoint>,
    hit: Cell<Option<WatchpointHit>>,
}

impl Watchpoints {
    pub(crate) fn set(
        &mut self,
        kind: WatchpointKind,
        start: u32,
        length: u32,
        enabled: bool,
    ) -> Result<(), &'static str> {
        let end = u64::from(start) + u64::from(length);
        if length == 0 || end > 1 << 32 {
            return Err("invalid watchpoint range");
        }
        let watchpoint = Watchpoint { kind, start, end };
        if let Some(index) = self.points.iter().position(|point| *point == watchpoint) {
            if !enabled {
                self.points.remove(index);
            }
        } else if enabled {
            if self.points.len() == 16 {
                return Err("debugger watchpoint limit reached");
            }
            self.points.push(watchpoint);
        }
        Ok(())
    }

    pub(crate) fn clear(&mut self) {
        self.points.clear();
        self.hit.set(None);
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.points.is_empty()
    }

    pub(crate) fn record_hit(&self, hit: WatchpointHit) {
        self.hit.set(Some(hit));
    }

    pub(crate) fn take_hit(&self) -> Option<WatchpointHit> {
        self.hit.take()
    }

    #[cold]
    pub(crate) fn match_access(
        &self,
        bus: &Bus,
        start: u32,
        width: Width,
        count: u32,
        load: bool,
    ) -> Option<WatchpointHit> {
        let (access, kind) = if load {
            (Access::Read, WatchpointKind::Read)
        } else {
            (Access::Write, WatchpointKind::Write)
        };
        for index in 0..count {
            let address = start.wrapping_add(index * width.bytes());
            bus.access(address, width, access).ok()?;
            let end = u64::from(address) + u64::from(width.bytes());
            if let Some(point) = self.points.iter().find(|point| {
                (point.kind == kind || point.kind == WatchpointKind::Access)
                    && u64::from(point.start) < end
                    && u64::from(address) < point.end
            }) {
                return Some(WatchpointHit {
                    kind: point.kind,
                    address: point.start.max(address),
                });
            }
        }
        None
    }
}

/// A shared view of modeled core cycles, including idle advances while asleep.
#[derive(Clone)]
pub struct InstructionClock(Arc<AtomicU64>);

impl InstructionClock {
    pub fn ticks(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Shared earliest deadline for peripherals that wake the virtual CPU.
#[derive(Clone)]
pub struct CycleEvents {
    deadline: Arc<AtomicU64>,
    pub(crate) interrupt_check: Arc<AtomicU64>,
}

impl CycleEvents {
    pub(crate) fn new() -> Self {
        Self {
            deadline: Arc::new(AtomicU64::new(u64::MAX)),
            interrupt_check: Arc::new(AtomicU64::new(u64::MAX)),
        }
    }

    pub fn schedule(&self, ticks: u64) {
        self.deadline.fetch_min(ticks, Ordering::Relaxed);
        self.interrupt_check.fetch_min(ticks, Ordering::Relaxed);
    }

    pub(crate) fn deadline(&self) -> u64 {
        self.deadline.load(Ordering::Relaxed)
    }

    fn clear(&self) {
        self.deadline.store(u64::MAX, Ordering::Relaxed);
    }
}

/// Handle for board devices to pend external Cortex-M interrupt lines.
#[derive(Clone)]
pub struct InterruptLines(system::System);

impl InterruptLines {
    pub fn pend(&self, irq: u8) {
        self.0.pend_irq(irq);
    }
    pub fn set_level(&self, irq: u8, high: bool) {
        self.0.set_irq_level(irq, high);
    }
    pub fn event(&self) {
        self.0.event();
    }

    /// Drive SysTick from the modeled core clock while keeping board time monotonic.
    pub fn set_systick_clock(&self, board_hz: u32, core_hz: u32) {
        self.0.set_systick_clock(board_hz, core_hz);
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Mapping {
    name: String,
    base: u32,
    size: u32,
    permissions: u8,
    target: Target,
}

impl Mapping {
    fn end(&self) -> u64 {
        u64::from(self.base) + u64::from(self.size)
    }

    fn offset(&self, address: u32, len: u64) -> Option<u32> {
        let offset = address.checked_sub(self.base)?;
        (offset < self.size && len <= u64::from(self.size - offset)).then_some(offset)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Target {
    Storage(usize),
    Device { index: usize, gate: Option<Gate> },
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Gate {
    device: usize,
    offset: u32,
    mask: u32,
}

struct Storage {
    fill: u8,
    size: u32,
    controller: Option<usize>,
    pages: Vec<Option<Box<[u8; PAGE_SIZE]>>>,
    // Per page: version << 1 | holds decoded code. Writing a code page
    // clears the flag and bumps the version, invalidating its blocks.
    code: Vec<u32>,
}

/// Where a decoded block's bytes come from, for checking it is still current.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CodeSource {
    Page { storage: usize, page: usize },
    Device(usize),
}

#[derive(Serialize, Deserialize)]
pub(crate) struct BusSnapshot {
    mappings: Vec<Mapping>,
    pages: Vec<BTreeMap<u32, Vec<u8>>>,
    devices: Vec<Vec<u8>>,
    cycles: Option<u64>,
}

impl Storage {
    fn apply(&mut self, operation: StorageOperation) -> Result<(), MemoryError> {
        let (offset, len) = match &operation {
            StorageOperation::Program { offset, bytes } => (*offset, bytes.len() as u64),
            StorageOperation::Erase { offset, len } => (*offset, u64::from(*len)),
        };
        if u64::from(offset) + len > u64::from(self.size) {
            return Err(MemoryError(
                "Flash operation is outside the storage region".into(),
            ));
        }
        match operation {
            StorageOperation::Program { offset, mut bytes } => {
                for (index, byte) in bytes.iter_mut().enumerate() {
                    *byte &= self.read(offset + index as u32);
                }
                self.write(offset, &bytes);
            }
            StorageOperation::Erase { offset, len } => {
                let mut start = offset as usize;
                let end = start + len as usize;
                while start < end {
                    let within = start % PAGE_SIZE;
                    let count = (end - start).min(PAGE_SIZE - within);
                    self.touch(start / PAGE_SIZE);
                    let page = &mut self.pages[start / PAGE_SIZE];
                    if count == PAGE_SIZE {
                        *page = None;
                    } else if let Some(page) = page {
                        page[within..within + count].fill(self.fill);
                    }
                    start += count;
                }
            }
        }
        Ok(())
    }

    #[inline(always)]
    fn touch(&mut self, page: usize) {
        let code = &mut self.code[page];
        if *code & 1 != 0 {
            *code = code.wrapping_add(1);
        }
    }

    fn read(&self, offset: u32) -> u8 {
        let page = offset as usize / PAGE_SIZE;
        let within = offset as usize % PAGE_SIZE;
        self.pages[page]
            .as_ref()
            .map_or(self.fill, |data| data[within])
    }

    fn read_width(&self, offset: u32, width: Width) -> u32 {
        let start = offset as usize % PAGE_SIZE;
        let count = width.bytes() as usize;
        let end = start + count;
        if end <= PAGE_SIZE {
            let Some(page) = &self.pages[offset as usize / PAGE_SIZE] else {
                return u32::from_le_bytes([self.fill; 4]) & width.mask();
            };
            return match width {
                Width::Byte => u32::from(page[start]),
                Width::Half => u32::from(u16::from_le_bytes(page[start..end].try_into().unwrap())),
                Width::Word => u32::from_le_bytes(page[start..end].try_into().unwrap()),
            };
        }
        let mut bytes = [0; 4];
        for (i, byte) in bytes[..count].iter_mut().enumerate() {
            *byte = self.read(offset + i as u32);
        }
        u32::from_le_bytes(bytes)
    }

    fn write(&mut self, mut offset: u32, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let page = offset as usize / PAGE_SIZE;
            let within = offset as usize % PAGE_SIZE;
            let count = bytes.len().min(PAGE_SIZE - within);
            self.touch(page);
            let data = self.pages[page].get_or_insert_with(|| Box::new([self.fill; PAGE_SIZE]));
            data[within..within + count].copy_from_slice(&bytes[..count]);
            bytes = &bytes[count..];
            if !bytes.is_empty() {
                offset += count as u32;
            }
        }
    }
}

impl Bus {
    fn device_name(&self, index: usize) -> &str {
        self.mappings
            .iter()
            .find_map(|mapping| match mapping.target {
                Target::Device { index: mapped, .. } if mapped == index => {
                    Some(mapping.name.as_str())
                }
                _ => None,
            })
            .unwrap_or("unmapped device")
    }

    pub(crate) fn save_state(&self) -> Result<BusSnapshot, SnapshotError> {
        let devices = self
            .devices
            .iter()
            .enumerate()
            .map(|(index, device)| {
                device
                    .save_state()
                    .map_err(|error| SnapshotError(format!("{}: {error}", self.device_name(index))))
            })
            .collect::<Result<_, _>>()?;
        Ok(BusSnapshot {
            mappings: self.mappings.clone(),
            pages: self
                .storage
                .iter()
                .map(|storage| {
                    storage
                        .pages
                        .iter()
                        .enumerate()
                        .filter_map(|(index, page)| Some((index as u32, page.as_ref()?.to_vec())))
                        .collect()
                })
                .collect(),
            devices,
            cycles: self.instruction_clock().map(|clock| clock.ticks()),
        })
    }

    pub(crate) fn restore_state(&mut self, saved: BusSnapshot) -> Result<(), SnapshotError> {
        let device_count = saved.devices.len();
        let older_map = device_count < self.devices.len()
            && (device_count..self.devices.len()).all(|index| self.optional_snapshot_devices.contains(&index))
            && self.mappings.iter().filter(|mapping| {
                !matches!(mapping.target, Target::Device { index, .. } if index >= device_count)
            }).eq(&saved.mappings);
        if !(older_map || saved.mappings == self.mappings && device_count == self.devices.len())
            || saved.pages.len() != self.storage.len()
            || saved.cycles.is_some() != self.system_cycles.is_some()
        {
            return Err(SnapshotError(
                "save-state memory map differs from the running machine".into(),
            ));
        }
        let pages = saved
            .pages
            .into_iter()
            .zip(&self.storage)
            .map(|(saved, region)| {
                let mut pages = vec![None; region.pages.len()];
                for (index, bytes) in saved {
                    let page = pages.get_mut(index as usize).ok_or_else(|| {
                        SnapshotError("save-state page is outside its region".into())
                    })?;
                    *page = Some(bytes.into_boxed_slice().try_into().map_err(|_| {
                        SnapshotError("invalid save-state memory page length".into())
                    })?);
                }
                Ok(pages)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let backup = self
            .devices
            .iter()
            .enumerate()
            .map(|(index, device)| {
                device
                    .save_state()
                    .map_err(|error| SnapshotError(format!("{}: {error}", self.device_name(index))))
            })
            .collect::<Result<Vec<_>, _>>()?;
        for (index, bytes) in saved.devices.iter().enumerate() {
            if let Err(error) = self.devices[index].restore_state(bytes) {
                for (prior, original) in self.devices[..index].iter_mut().zip(&backup) {
                    prior.restore_state(original)?;
                }
                return Err(SnapshotError(format!(
                    "{}: {error}",
                    self.device_name(index)
                )));
            }
        }
        for device in &mut self.devices[device_count..] {
            device.restore_missing_state();
        }
        for (region, pages) in self.storage.iter_mut().zip(pages) {
            region.pages = pages;
            self.memory_epoch += 1;
            self.access_epoch += 1;
            for page in 0..region.code.len() {
                region.touch(page);
            }
        }
        self.retire_fraction.set(0);
        if let (Some(clock), Some(cycles)) = (&self.system_cycles, saved.cycles) {
            clock.store(cycles, Ordering::Relaxed);
            if !self.timed_devices.is_empty() {
                self.cycle_events.schedule(cycles);
            }
        }
        self.refresh_mpu();
        Ok(())
    }

    pub fn new(profile: &Profile) -> Result<Self, MemoryError> {
        let mut bus = Self {
            mappings: Vec::new(),
            fetch_mapping: Cell::new(None),
            data_mappings: std::array::from_fn(|_| Cell::new(u32::MAX)),
            storage: Vec::new(),
            devices: Vec::new(),
            optional_snapshot_devices: Vec::new(),
            controlled_storage: Vec::new(),
            system_cycles: None,
            system: None,
            retire_scale: Arc::new(AtomicU64::new(system::UNIT_SCALE)),
            retire_fraction: Cell::new(0),
            timed_devices: Vec::new(),
            cycle_events: CycleEvents::new(),
            sleep_pace_deadline: None,
            code_epoch: 0,
            memory_epoch: 0,
            mpu: Mpu::default(),
            core: None,
            last_core: (true, false),
            mpu_epoch: 0,
            access_epoch: 0,
            mpu_fault: Cell::new(None),
            mpu_pages: [const { Cell::new(0) }; 64],
        };
        let mut backing = HashMap::new();
        for region in &profile.memory {
            if region.alias_of.is_none() {
                let fill = if region.kind == MemoryKind::Ram {
                    0
                } else {
                    0xff
                };
                backing.insert(&region.name, (bus.storage.len(), region));
                bus.storage.push(Storage {
                    fill,
                    size: region.size,
                    controller: None,
                    pages: vec![None; (region.size as usize).div_ceil(PAGE_SIZE)],
                    code: vec![0; (region.size as usize).div_ceil(PAGE_SIZE)],
                });
            }
        }
        for region in &profile.memory {
            let name = region.alias_of.as_ref().unwrap_or(&region.name);
            let (index, original) = backing.get(name).ok_or_else(|| {
                MemoryError(format!(
                    "{} refers to unknown backing region {name}",
                    region.name
                ))
            })?;
            let access_bits = permissions(&region.permissions)?;
            if region.size > original.size
                || region.kind != original.kind
                || access_bits & !permissions(&original.permissions)? != 0
            {
                return Err(MemoryError(format!(
                    "invalid backing region for {}",
                    region.name
                )));
            }
            bus.insert_mapping(Mapping {
                name: region.name.clone(),
                base: region.base,
                size: region.size,
                permissions: access_bits,
                target: Target::Storage(*index),
            })?;
        }

        let indices: HashMap<_, _> = profile
            .peripherals
            .iter()
            .enumerate()
            .map(|(index, device)| (&device.name, (index, device)))
            .collect();
        for (index, peripheral) in profile.peripherals.iter().enumerate() {
            let gate = if let Some(clock) = &peripheral.clock {
                let (device, rcc) = indices.get(&clock.rcc).ok_or_else(|| {
                    MemoryError(format!(
                        "{} refers to unknown RCC {}",
                        peripheral.name, clock.rcc
                    ))
                })?;
                let offset = Rcc::gpio_enable_offset(rcc.kind)
                    .filter(|offset| offset + 4 <= rcc.size)
                    .ok_or_else(|| {
                        MemoryError(format!("{} has no GPIO clock register", clock.rcc))
                    })?;
                if clock.bit >= 32 || peripheral.kind != PeripheralKind::Gpio {
                    return Err(MemoryError(format!(
                        "invalid clock gate for {}",
                        peripheral.name
                    )));
                }
                Some(Gate {
                    device: *device,
                    offset,
                    mask: 1 << clock.bit,
                })
            } else {
                None
            };
            let device: Box<dyn Device> = match peripheral.kind {
                PeripheralKind::Gpio => Box::new(Gpio::default()),
                kind => Box::new(Rcc::new(kind)),
            };
            let permissions = permissions(&peripheral.permissions)?;
            if permissions & Access::Execute as u8 != 0 {
                return Err(MemoryError(format!(
                    "{} cannot be executable",
                    peripheral.name
                )));
            }
            bus.insert_mapping(Mapping {
                name: peripheral.name.clone(),
                base: peripheral.base,
                size: peripheral.size,
                permissions,
                target: Target::Device { index, gate },
            })?;
            bus.devices.push(device);
        }
        Ok(bus)
    }

    /// Attach a caller-supplied, ungated read/write peripheral to an unused,
    /// word-aligned address range. The device participates in engine resets.
    pub fn map_device(
        &mut self,
        name: impl Into<String>,
        base: u32,
        size: u32,
        device: impl Device + 'static,
    ) -> Result<(), MemoryError> {
        self.map_backing(
            name.into(),
            base,
            size,
            Access::Read as u8 | Access::Write as u8,
            device,
        )
    }

    /// Append a peripheral whose reset state is used when loading older sessions.
    pub fn map_optional_snapshot_device(
        &mut self,
        name: impl Into<String>,
        base: u32,
        size: u32,
        device: impl Device + 'static,
    ) -> Result<(), MemoryError> {
        let index = self.devices.len();
        self.map_device(name, base, size, device)?;
        self.optional_snapshot_devices.push(index);
        Ok(())
    }

    /// Attach basic memory-mapped Cortex-M system registers, SysTick, and M7 DWT.
    pub fn map_cortex_system(&mut self, cpu: CpuType, vector_base: u32) -> Result<(), MemoryError> {
        let cycles = Arc::new(AtomicU64::new(0));
        let system =
            system::System::new(cpu, vector_base, cycles.clone(), self.cycle_events.clone());
        self.map_device(
            "Cortex-M system",
            system::BASE,
            system::SIZE,
            system.clone(),
        )?;
        if cpu == CpuType::CortexM7
            && let Err(error) = self.map_device(
                "Cortex-M DWT",
                0xe000_1000,
                0x1000,
                system::Dwt::new(system.clone()),
            )
        {
            let index = self
                .mappings
                .partition_point(|mapping| mapping.base < system::BASE);
            self.mappings.remove(index);
            self.devices.pop();
            return Err(error);
        }
        self.system_cycles = Some(cycles);
        self.retire_scale = system.retire_scale();
        self.system = Some(system);
        Ok(())
    }

    pub(crate) fn pending_exception(&self, basepri: u8, current: u16) -> Option<(u32, u16)> {
        let system = self.system.as_ref()?;
        let now = system.ticks();
        if now < self.cycle_events.interrupt_check.load(Ordering::Acquire) {
            return None;
        }
        if now >= self.cycle_events.deadline() {
            self.cycle_events.clear();
            for &index in &self.timed_devices {
                self.devices[index].service_cycle_events();
            }
        }
        system.pending_exception_at(basepri, current, now)
    }

    /// Board ticks until `pending_exception` could report anything.
    pub(crate) fn due_in(&self) -> u64 {
        self.system.as_ref().map_or(u64::MAX, |system| {
            self.cycle_events
                .interrupt_check
                .load(Ordering::Acquire)
                .saturating_sub(system.ticks())
        })
    }

    /// The board clock `instruction_retired` advances, for native code.
    pub(crate) fn cycles_ptr(&self) -> Option<*mut u64> {
        self.system_cycles.as_ref().map(|cycles| cycles.as_ptr())
    }

    /// Whether `pending_exception` could report anything right now.
    #[inline(always)]
    pub(crate) fn interrupt_due(&self) -> bool {
        self.system.as_ref().is_some_and(|system| {
            system.ticks() >= self.cycle_events.interrupt_check.load(Ordering::Acquire)
        })
    }

    /// Whether a system reset is waiting for `take_reset_request`.
    pub(crate) fn reset_pending(&self) -> bool {
        self.system
            .as_ref()
            .is_some_and(system::System::reset_pending)
    }

    pub(crate) fn take_reset_request(&self) -> bool {
        self.system
            .as_ref()
            .is_some_and(system::System::take_reset_request)
    }

    pub(crate) fn ack_exception(&self, number: u16) {
        if let Some(system) = &self.system {
            system.ack_exception(number);
        }
    }

    pub(crate) fn set_active_exception(&self, number: u16) {
        if let Some(system) = &self.system {
            system.set_active_exception(number);
        }
    }

    pub(crate) fn vector_base(&self) -> Option<u32> {
        self.system.as_ref().map(system::System::vector_base)
    }

    pub(crate) fn supervisor_call_exception(
        &self,
        active: u16,
        exception_masks: u32,
        basepri: u8,
    ) -> u16 {
        self.system.as_ref().map_or(11, |system| {
            system.supervisor_call_exception(active, exception_masks, basepri)
        })
    }

    pub(crate) fn unprivileged<R>(&mut self, access: impl FnOnce(&mut Self) -> R) -> R {
        let saved = self.core;
        if let Some((_, negative)) = saved {
            self.set_core(Some((false, negative)));
        }
        let result = access(self);
        if saved.is_some() {
            self.set_core(saved);
        }
        result
    }

    pub(crate) fn default_map<R>(&mut self, access: impl FnOnce(&mut Self) -> R) -> R {
        let saved = self.core.take();
        let result = access(self);
        self.set_core(saved);
        result
    }

    pub(crate) fn undefined_instruction_exception(
        &self,
        active: u16,
        exception_masks: u32,
        basepri: u8,
    ) -> u16 {
        self.system.as_ref().map_or(3, |system| {
            system.undefined_instruction_exception(active, exception_masks, basepri)
        })
    }

    pub(crate) fn advance_sleep(&mut self, idle_ticks: u64) {
        if let Some(system) = &mut self.system {
            system.advance_sleep(idle_ticks, self.sleep_pace_deadline);
        }
    }

    pub(crate) fn advance_busy(&mut self, core_cycles: u64) -> u64 {
        self.system.as_mut().map_or(0, |system| {
            system.advance_busy(core_cycles, self.sleep_pace_deadline)
        })
    }

    pub(crate) fn set_sleep_pace_deadline(&mut self, deadline: Option<u64>) {
        self.sleep_pace_deadline = deadline;
    }

    pub(crate) fn take_event(&self) -> bool {
        self.system.as_ref().is_some_and(system::System::take_event)
    }

    pub(crate) fn event(&self) {
        if let Some(system) = &self.system {
            system.event();
        }
    }

    pub fn interrupt_lines(&self) -> Option<InterruptLines> {
        self.system.clone().map(InterruptLines)
    }

    pub(crate) fn fpu_enabled(&self) -> bool {
        self.system
            .as_ref()
            .is_some_and(system::System::fpu_enabled)
    }

    pub(crate) fn automatic_fp_context(&self) -> bool {
        self.system
            .as_ref()
            .is_some_and(system::System::automatic_fp_context)
    }

    pub(crate) fn instruction_retired(&mut self) {
        self.spend_core_cycles(1);
    }

    /// Advance the board clock by core cycles at the current core clock.
    fn spend_core_cycles(&self, core_cycles: u64) {
        if let Some(cycles) = &self.system_cycles {
            let total = self.retire_fraction.get()
                + core_cycles * self.retire_scale.load(Ordering::Relaxed);
            self.retire_fraction.set(total & 0xffff_ffff);
            // Only the owning bus advances the clock. Shared handles can read
            // it while the core runs, so publish with a relaxed atomic store.
            let next = cycles.load(Ordering::Relaxed).wrapping_add(total >> 32);
            cycles.store(next, Ordering::Relaxed);
        }
    }

    /// The core-cycle scale and tick fraction, for native code that retires
    /// instructions in batches like `instruction_retired`.
    pub(crate) fn retire_state(&self) -> (*const u64, *mut u64) {
        (self.retire_scale.as_ptr(), self.retire_fraction.as_ptr())
    }

    pub fn instruction_clock(&self) -> Option<InstructionClock> {
        self.system_cycles.clone().map(InstructionClock)
    }

    pub fn cycle_events(&self) -> CycleEvents {
        self.cycle_events.clone()
    }

    pub fn map_timed_device(
        &mut self,
        name: impl Into<String>,
        base: u32,
        size: u32,
        device: impl Device + 'static,
    ) -> Result<(), MemoryError> {
        let index = self.devices.len();
        self.map_device(name, base, size, device)?;
        self.timed_devices.push(index);
        Ok(())
    }

    /// Map read-only executable storage whose contents are supplied by a device.
    pub fn map_executable_storage(
        &mut self,
        name: impl Into<String>,
        base: u32,
        size: u32,
        device: impl Device + 'static,
    ) -> Result<(), MemoryError> {
        self.map_backing(
            name.into(),
            base,
            size,
            Access::Read as u8 | Access::Execute as u8,
            device,
        )
    }

    fn map_backing(
        &mut self,
        name: String,
        base: u32,
        size: u32,
        permissions: u8,
        device: impl Device + 'static,
    ) -> Result<(), MemoryError> {
        self.insert_mapping(Mapping {
            name,
            base,
            size,
            permissions,
            target: Target::Device {
                index: self.devices.len(),
                gate: None,
            },
        })?;
        self.devices.push(Box::new(device));
        Ok(())
    }

    /// Replace a device model while retaining its address, permissions, and clock gate.
    pub fn replace_device(
        &mut self,
        name: &str,
        device: impl Device + 'static,
    ) -> Result<(), MemoryError> {
        let target = self
            .mappings
            .iter()
            .find(|mapping| mapping.name == name)
            .map(|mapping| mapping.target);
        let Some(Target::Device { index, .. }) = target else {
            return Err(MemoryError(format!("no mapped device named {name}")));
        };
        self.devices[index] = Box::new(device);
        self.code_epoch += 1;
        self.memory_epoch += 1;
        Ok(())
    }

    /// Return one mapped device to its reset state, as when its power domain
    /// is switched off, without touching the rest of the bus.
    pub fn reset_device(&mut self, name: &str) -> Result<(), MemoryError> {
        let target = self
            .mappings
            .iter()
            .find(|mapping| mapping.name == name)
            .map(|mapping| mapping.target);
        let Some(Target::Device { index, .. }) = target else {
            return Err(MemoryError(format!("no mapped device named {name}")));
        };
        self.devices[index].reset();
        Ok(())
    }

    /// Route writes to a read-only Flash window through an existing MMIO controller.
    /// The backing bytes and mapping remain part of the normal bus snapshot.
    pub fn link_storage_controller(
        &mut self,
        region: &str,
        device: &str,
    ) -> Result<(), MemoryError> {
        let find = |name: &str| self.mappings.iter().find(|mapping| mapping.name == name);
        let Some(Target::Storage(storage)) = find(region).map(|mapping| mapping.target) else {
            return Err(MemoryError(format!("no storage region named {region}")));
        };
        let Some(Target::Device { index, .. }) = find(device).map(|mapping| mapping.target) else {
            return Err(MemoryError(format!("no mapped device named {device}")));
        };
        if self.storage[storage].controller.is_some()
            || self
                .controlled_storage
                .get(index)
                .is_some_and(Option::is_some)
        {
            return Err(MemoryError(
                "storage or controller is already linked".into(),
            ));
        }
        if self.controlled_storage.len() <= index {
            self.controlled_storage.resize(index + 1, None);
        }
        self.controlled_storage[index] = Some(storage);
        self.storage[storage].controller = Some(index);
        // Writes to the region can no longer bypass the controller.
        self.memory_epoch += 1;
        Ok(())
    }

    fn insert_mapping(&mut self, mapping: Mapping) -> Result<(), MemoryError> {
        if mapping.size == 0 || mapping.end() > (1u64 << 32) {
            return Err(MemoryError(format!("invalid bounds for {}", mapping.name)));
        }
        if mapping.name.is_empty()
            || self
                .mappings
                .iter()
                .any(|existing| existing.name == mapping.name)
        {
            return Err(MemoryError(format!(
                "empty or duplicate mapping name {:?}",
                mapping.name
            )));
        }
        if matches!(mapping.target, Target::Device { .. })
            && (!mapping.base.is_multiple_of(4) || !mapping.size.is_multiple_of(4))
        {
            return Err(MemoryError(format!(
                "{} must be word-aligned and word-sized",
                mapping.name
            )));
        }

        let index = self
            .mappings
            .partition_point(|existing| existing.base < mapping.base);
        let preceding = index.checked_sub(1).and_then(|i| self.mappings.get(i));
        let following = self.mappings.get(index);
        if preceding.is_some_and(|previous| previous.end() > u64::from(mapping.base))
            || following.is_some_and(|next| mapping.end() > u64::from(next.base))
        {
            return Err(MemoryError(format!(
                "{} overlaps an existing mapping",
                mapping.name
            )));
        }
        self.mappings.insert(index, mapping);
        self.code_epoch += 1;
        self.memory_epoch += 1;
        Ok(())
    }

    fn locate_index(&self, address: u32, len: u64) -> Result<(usize, u32), MemoryError> {
        self.find_index(address, len).ok_or_else(|| {
            MemoryError(format!(
                "unmapped or cross-region access at {address:#010x} ({len} bytes)"
            ))
        })
    }

    /// `locate_index` without building an error, for lookups that may miss.
    fn find_index(&self, address: u32, len: u64) -> Option<(usize, u32)> {
        let index = self
            .mappings
            .partition_point(|region| region.base <= address)
            .checked_sub(1)?;
        Some((index, self.mappings[index].offset(address, len)?))
    }

    fn locate(&self, address: u32, len: u64) -> Result<(&Mapping, u32), MemoryError> {
        let (index, offset) = self.locate_index(address, len)?;
        Ok((&self.mappings[index], offset))
    }

    fn access(
        &self,
        address: u32,
        width: Width,
        access: Access,
    ) -> Result<(Target, u32), MemoryError> {
        let len = u64::from(width.bytes());
        let slot = &self.data_mappings[data_mapping_slot(address)];
        let (mapping, offset) = if let Some(mapping) = self.mappings.get(slot.get() as usize)
            && let Some(offset) = mapping.offset(address, len)
        {
            (mapping, offset)
        } else {
            let (index, offset) = self.locate_index(address, len)?;
            slot.set(index as u32);
            (&self.mappings[index], offset)
        };
        if mapping.permissions & access as u8 == 0
            && !(access == Access::Write
                && matches!(mapping.target, Target::Storage(index) if self.storage[index].controller.is_some()))
        {
            return Err(MemoryError(format!(
                "{access:?} denied in {} at {address:#010x}",
                mapping.name
            )));
        }
        if matches!(mapping.target, Target::Device { .. })
            && mapping.permissions & Access::Execute as u8 == 0
            && !address.is_multiple_of(width.bytes())
        {
            return Err(MemoryError(format!(
                "unaligned peripheral access at {address:#010x}"
            )));
        }
        let kind = if access == Access::Write {
            Use::Write
        } else {
            Use::Read
        };
        self.check_mpu(address, width.bytes(), kind)?;
        if self.core.is_some()
            && matches!(mapping.target, Target::Device { .. })
            && mapping.permissions & Access::Execute as u8 == 0
        {
            self.spend_core_cycles(PERIPHERAL_WAIT_CYCLES);
        }
        Ok((mapping.target, offset))
    }

    /// Refuse a core access the MPU does not permit, recording it for the
    /// MemManage fault.
    #[inline(always)]
    fn check_mpu(&self, address: u32, bytes: u32, access: Use) -> Result<(), MemoryError> {
        self.mpu_fault.set(None);
        let Some((privileged, negative)) = self.core else {
            return Ok(());
        };
        let last = address.wrapping_add(bytes - 1);
        if !self.mpu.applies(negative)
            || if address >> 12 == last >> 12 {
                self.page_allows(address, access, privileged)
            } else {
                self.mpu.allows(address, access, privileged)
                    && self.mpu.allows(last, access, privileged)
            }
        {
            return Ok(());
        }
        self.mpu_fault.set(Some((address, access == Use::Fetch)));
        Err(MemoryError(format!("MPU denies access at {address:#010x}")))
    }

    /// `Mpu::allows`, cached per page where the page is uniform.
    fn page_allows(&self, address: u32, access: Use, privileged: bool) -> bool {
        let page = address >> 12;
        let key = (self.mpu_epoch & 0xffff_ffff) << 32
            | u64::from(page) << 12
            | u64::from(privileged) << 3
            | 1 << 4;
        let bit = match access {
            Use::Read => 1,
            Use::Write => 2,
            Use::Fetch => 4,
        };
        let cell = &self.mpu_pages[page as usize % 64];
        let entry = cell.get();
        if entry & !7 == key {
            return entry & bit != 0;
        }
        if !self.mpu.uniform(page << 12) {
            return self.mpu.allows(address, access, privileged);
        }
        let permits = [Use::Read, Use::Write, Use::Fetch]
            .iter()
            .zip([1, 2, 4])
            .filter(|&(&kind, _)| self.mpu.allows(page << 12, kind, privileged))
            .fold(0, |bits, (_, bit)| bits | bit);
        cell.set(key | permits);
        permits & bit != 0
    }

    /// Set the core's context while it runs, or `None` for host accesses.
    pub(crate) fn set_core(&mut self, core: Option<(bool, bool)>) {
        if let Some(context) = core
            && context != self.last_core
        {
            if self.mpu.applies(false) {
                // Fast paths cached permissions for the old context.
                self.access_epoch += 1;
                self.memory_epoch += 1;
            }
            self.last_core = context;
        }
        self.core = core;
    }

    /// Changes whenever MPU permissions for the running core may differ.
    pub(crate) fn access_epoch(&self) -> u64 {
        self.access_epoch
    }

    /// Changes whenever the MPU registers change.
    pub(crate) fn mpu_epoch(&self) -> u64 {
        self.mpu_epoch
    }

    pub(crate) fn mem_manage_exception(
        &self,
        active: u16,
        exception_masks: u32,
        basepri: u8,
        address: Option<u32>,
    ) -> u16 {
        self.system.as_ref().map_or(3, |system| {
            system.mem_manage_exception(active, exception_masks, basepri, address)
        })
    }

    /// Whether the core may fetch the instruction at `address`, and the
    /// privilege the answer is for; `None` when the MPU does not apply.
    pub(crate) fn fetch_context(&self) -> Option<bool> {
        let (privileged, negative) = self.core?;
        self.mpu.applies(negative).then_some(privileged)
    }

    pub(crate) fn may_fetch(&self, address: u32, bytes: u32, privileged: bool) -> bool {
        self.page_allows(address, Use::Fetch, privileged)
            && self.page_allows(address.wrapping_add(bytes - 1), Use::Fetch, privileged)
    }

    /// The access the MPU refused, if the last error was that: (address,
    /// whether it was an instruction fetch).
    pub(crate) fn take_mpu_fault(&self) -> Option<(u32, bool)> {
        self.mpu_fault.take()
    }

    /// Reload the MPU registers after they may have changed.
    fn refresh_mpu(&mut self) {
        let mpu = self
            .system
            .as_ref()
            .map(system::System::mpu)
            .unwrap_or_default();
        if mpu != self.mpu {
            self.mpu = mpu;
            self.mpu_epoch += 1;
            self.access_epoch += 1;
            self.memory_epoch += 1;
        }
    }

    fn enabled(&self, gate: Option<Gate>) -> bool {
        gate.is_none_or(|gate| self.devices[gate.device].read(gate.offset) & gate.mask != 0)
    }

    fn read_access(&self, address: u32, width: Width, access: Access) -> Result<u32, MemoryError> {
        let (target, offset) = self.access(address, width, access)?;
        Ok(self.read_target(target, offset, width))
    }

    fn read_target(&self, target: Target, offset: u32, width: Width) -> u32 {
        match target {
            Target::Storage(index) => {
                let _sample = crate::perf::scope(crate::perf::Area::Memory);
                self.storage[index].read_width(offset, width)
            }
            Target::Device { index, gate } if self.enabled(gate) => {
                let _sample = crate::perf::scope(crate::perf::Area::Device);
                self.devices[index].read_access(offset, width) & width.mask()
            }
            Target::Device { .. } => 0,
        }
    }

    pub fn fetch(&self, address: u32) -> Result<u16, MemoryError> {
        let (mapping, offset) = self.fetch_mapping(address)?;
        Ok(self.read_target(mapping.target, offset, Width::Half) as u16)
    }

    /// Reuse the executable mapping for the second Thumb halfword when it fits.
    pub(crate) fn fetch_instruction(
        &self,
        address: u32,
        needs_second: impl FnOnce(u16) -> bool,
    ) -> Result<(u16, Option<u16>), MemoryError> {
        let (mapping, offset) = self.fetch_mapping(address)?;
        self.check_mpu(address, 2, Use::Fetch)?;
        let first = self.read_target(mapping.target, offset, Width::Half) as u16;
        let second = (needs_second(first) && mapping.size - offset >= 4)
            .then(|| self.read_target(mapping.target, offset + 2, Width::Half) as u16);
        if second.is_some() {
            self.check_mpu(address.wrapping_add(2), 2, Use::Fetch)?;
        }
        Ok((first, second))
    }

    fn fetch_mapping(&self, address: u32) -> Result<(&Mapping, u32), MemoryError> {
        if !address.is_multiple_of(2) {
            return Err(MemoryError(format!(
                "unaligned instruction fetch at {address:#010x}"
            )));
        }
        if let Some(index) = self.fetch_mapping.get()
            && let Some(mapping) = self.mappings.get(index)
            && mapping.permissions & Access::Execute as u8 != 0
            && let Some(offset) = mapping.offset(address, 2)
        {
            return Ok((mapping, offset));
        }
        let (index, offset) = self.locate_index(address, 2)?;
        let mapping = &self.mappings[index];
        if mapping.permissions & Access::Execute as u8 == 0 {
            return Err(MemoryError(format!(
                "Execute denied in {} at {address:#010x}",
                mapping.name
            )));
        }
        self.fetch_mapping.set(Some(index));
        Ok((mapping, offset))
    }

    /// The device counter behind a device code source's version, if any.
    pub(crate) fn code_counter(&self, source: CodeSource) -> Option<Arc<AtomicU64>> {
        match source {
            CodeSource::Page { .. } => None,
            CodeSource::Device(index) => self.devices[index].code_revision_counter(),
        }
    }

    pub(crate) fn code_epoch(&self) -> u64 {
        self.code_epoch
    }

    pub(crate) fn memory_epoch(&self) -> u64 {
        self.memory_epoch
    }

    /// Host memory for the whole 4 KiB guest page at `address`, when plain
    /// storage backs it: allocated, mapped page-aligned, and for writes
    /// writable without a controller and holding no decoded code. Valid
    /// until `memory_epoch` changes. `Err(true)` means the page cannot
    /// become direct until then either, `Err(false)` that it may.
    pub(crate) fn fast_page(&mut self, address: u32, write: bool) -> Result<*mut u8, bool> {
        let page_start = address & !(PAGE_SIZE as u32 - 1);
        let (index, offset) = self.find_index(page_start, PAGE_SIZE as u64).ok_or(true)?;
        let mapping = &self.mappings[index];
        let access = if write { Access::Write } else { Access::Read };
        let Target::Storage(storage) = mapping.target else {
            return Err(true);
        };
        if let Some((privileged, negative)) = self.core
            && self.mpu.applies(negative)
        {
            let kind = if write { Use::Write } else { Use::Read };
            // MPU or core-context changes bump `memory_epoch`.
            if !self.mpu.uniform(page_start) || !self.page_allows(page_start, kind, privileged) {
                return Err(true);
            }
        }
        let storage = &mut self.storage[storage];
        let page = offset as usize / PAGE_SIZE;
        if mapping.permissions & access as u8 == 0
            || !offset.is_multiple_of(PAGE_SIZE as u32)
            || (write && storage.controller.is_some())
        {
            return Err(true);
        }
        // Decoding code here or a first write allocating the page can
        // change these without a new epoch.
        if write && storage.code[page] & 1 != 0 {
            return Err(false);
        }
        storage.pages[page]
            .as_mut()
            .map(|data| data.as_mut_ptr())
            .ok_or(false)
    }

    /// Mark the code at `pc` as decoded. Returns its source, current version
    /// and the address range a block from it must stay within.
    pub(crate) fn code_source(&mut self, pc: u32) -> Option<(CodeSource, u64, Range<u32>)> {
        let (mapping, offset) = self.fetch_mapping(pc).ok()?;
        let mapping_end = mapping.end().min(u64::from(u32::MAX)) as u32;
        let mapping_start = mapping.base;
        match mapping.target {
            Target::Storage(storage) => {
                let page = offset as usize / PAGE_SIZE;
                let code = &mut self.storage[storage].code[page];
                if *code & 1 == 0 {
                    *code |= 1;
                    self.memory_epoch += 1;
                }
                let page_start = pc - offset % PAGE_SIZE as u32;
                let page_end = page_start.saturating_add(PAGE_SIZE as u32);
                Some((
                    CodeSource::Page { storage, page },
                    u64::from(*code),
                    page_start.max(mapping_start)..page_end.min(mapping_end),
                ))
            }
            Target::Device { index, gate: None } => {
                let revision = self.devices[index].code_revision()?;
                Some((
                    CodeSource::Device(index),
                    revision,
                    mapping_start..mapping_end,
                ))
            }
            Target::Device { .. } => None,
        }
    }

    /// Whether code decoded at `version` is still current. Device revisions
    /// only change through controller registers, so `devices` may skip them.
    #[inline(always)]
    pub(crate) fn code_valid(&self, source: CodeSource, version: u64, devices: bool) -> bool {
        match source {
            CodeSource::Page { storage, page } => {
                u64::from(self.storage[storage].code[page]) == version
            }
            CodeSource::Device(index) => {
                !devices || self.devices[index].code_revision() == Some(version)
            }
        }
    }

    pub fn read(&self, address: u32, width: Width) -> Result<u32, MemoryError> {
        self.read_access(address, width, Access::Read)
    }

    pub fn write(&mut self, address: u32, width: Width, value: u32) -> Result<(), MemoryError> {
        let (target, offset) = self.access(address, width, Access::Write)?;
        match target {
            Target::Storage(index) => {
                let _sample = crate::perf::scope(crate::perf::Area::Memory);
                if let Some(controller) = self.storage[index].controller {
                    let device = &mut self.devices[controller];
                    device.write_storage(offset, width, value & width.mask());
                    if let Some(operation) = device.take_storage_operation() {
                        self.memory_epoch += 1;
                        self.storage[index].apply(operation)?;
                    }
                } else {
                    self.storage[index]
                        .write(offset, &value.to_le_bytes()[..width.bytes() as usize]);
                }
            }
            Target::Device { index, gate } if self.enabled(gate) => {
                let _sample = crate::perf::scope(crate::perf::Area::Device);
                let device = &mut self.devices[index];
                device.write_access(offset, width, value & width.mask());
                if let Some(Some(storage)) = self.controlled_storage.get(index)
                    && let Some(operation) = device.take_storage_operation()
                {
                    self.memory_epoch += 1;
                    self.storage[*storage].apply(operation)?;
                }
                if (0xe000_ed94..0xe000_edbc).contains(&address) {
                    self.refresh_mpu();
                }
            }
            Target::Device { .. } => {}
        }
        Ok(())
    }

    /// Validate the mapped access without writing or triggering a device.
    pub fn check_write(&self, address: u32, width: Width) -> Result<(), MemoryError> {
        self.access(address, width, Access::Write).map(|_| ())
    }

    pub fn load(&mut self, address: u32, bytes: &[u8]) -> Result<(), MemoryError> {
        if bytes.is_empty() {
            return Err(MemoryError("firmware image is empty".into()));
        }
        let (mapping, offset) = self.locate(address, bytes.len() as u64)?;
        match mapping.target {
            Target::Storage(index) => {
                self.storage[index].write(offset, bytes);
                Ok(())
            }
            Target::Device { .. } => Err(MemoryError(
                "firmware must be loaded into a memory region".into(),
            )),
        }
    }

    pub(crate) fn reset_devices(&mut self, vector_base: u32) {
        self.cycle_events.clear();
        for device in &mut self.devices {
            device.reset();
        }
        if let Some(system) = &self.system {
            system.set_reset_vector_base(vector_base);
        }
        self.refresh_mpu();
    }
}

fn permissions(text: &str) -> Result<u8, MemoryError> {
    let mut bits = 0;
    for permission in text.bytes() {
        let bit = match permission {
            b'r' => Access::Read as u8,
            b'w' => Access::Write as u8,
            b'x' => Access::Execute as u8,
            _ => return Err(MemoryError(format!("invalid memory permissions {text:?}"))),
        };
        if bits & bit != 0 {
            return Err(MemoryError(format!(
                "duplicate memory permission in {text:?}"
            )));
        }
        bits |= bit;
    }
    Ok(bits)
}
