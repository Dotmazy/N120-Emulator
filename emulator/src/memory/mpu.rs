//! ARMv7-M protected memory system architecture (the Cortex-M7 MPU).

const ENABLE: u32 = 1;
const HFNMIENA: u32 = 2;
const PRIVDEFENA: u32 = 4;
const XN: u32 = 1 << 28;

/// MPU_CTRL and each region's MPU_RBAR and MPU_RASR.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Mpu {
    pub(crate) ctrl: u32,
    pub(crate) regions: [[u32; 2]; 16],
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Use {
    Read,
    Write,
    Fetch,
}

impl Mpu {
    /// Whether accesses are checked at all. HardFault, NMI and FAULTMASK
    /// (negative execution priority) bypass the MPU unless HFNMIENA is set.
    pub(crate) fn applies(&self, negative_priority: bool) -> bool {
        self.ctrl & ENABLE != 0 && (!negative_priority || self.ctrl & HFNMIENA != 0)
    }

    /// Enabled regions as (base, log2 size, RASR).
    fn regions(&self) -> impl Iterator<Item = (u64, u32, u32)> + '_ {
        self.regions.iter().filter_map(|&[rbar, rasr]| {
            let log = ((rasr >> 1) & 0x1f) + 1;
            // Sizes below 32 bytes are UNPREDICTABLE; treat them as disabled.
            (rasr & 1 != 0 && log >= 5)
                .then(|| (u64::from(rbar) & !((1u64 << log) - 1), log, rasr))
        })
    }

    /// The attributes of the highest-numbered region containing `address`.
    fn region(&self, address: u32) -> Option<u32> {
        let address = u64::from(address);
        self.regions()
            .filter(|&(base, log, rasr)| {
                let offset = address.wrapping_sub(base);
                if offset >= 1 << log {
                    return false;
                }
                // Regions of 256 bytes or more have eight disableable subregions.
                log < 8 || rasr >> (8 + (offset >> (log - 3))) & 1 == 0
            })
            .last()
            .map(|(_, _, rasr)| rasr)
    }

    /// Whether an access to `address` is permitted while the MPU applies.
    pub(crate) fn allows(&self, address: u32, access: Use, privileged: bool) -> bool {
        // The Private Peripheral Bus always uses the default memory map.
        if address >> 20 == 0xe00 {
            return true;
        }
        let Some(rasr) = self.region(address) else {
            return privileged && self.ctrl & PRIVDEFENA != 0;
        };
        if access == Use::Fetch && rasr & XN != 0 {
            return false;
        }
        // Fetches need read permission.
        let (read, write) = match ((rasr >> 24) & 7, privileged) {
            (1 | 2, true) | (3, _) => (true, true),
            (2, false) | (5, true) | (6 | 7, _) => (true, false),
            _ => (false, false),
        };
        if access == Use::Write { write } else { read }
    }

    /// Whether every byte of the 4 KiB page at `page` is treated like its
    /// first byte, so one check covers the page.
    pub(crate) fn uniform(&self, page: u32) -> bool {
        let (start, end) = (u64::from(page), u64::from(page) + 4096);
        self.regions().all(|(base, log, rasr)| {
            let region_end = base + (1 << log);
            region_end <= start
                || base >= end
                || (base <= start
                    && region_end >= end
                    // Subregions smaller than a page may differ inside it.
                    && (log - 3 >= 12 || log < 8 || (rasr >> 8) & 0xff == 0))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Mpu, Use};

    fn region(base: u32, log: u32, ap: u32, srd: u32) -> [u32; 2] {
        [base, ap << 24 | srd << 8 | (log - 1) << 1 | 1]
    }

    #[test]
    fn regions_follow_priority_subregions_and_access_permissions() {
        let mut mpu = Mpu {
            ctrl: 1 | 4,
            ..Mpu::default()
        };
        mpu.regions[0] = region(0x2000_0000, 16, 3, 0); // 64 KiB, full access
        mpu.regions[1] = region(0x2000_0000, 12, 6, 0b10); // 4 KiB read-only, 2nd 512 B off
        mpu.regions[2] = region(0x9000_0000, 20, 6, 0); // 1 MiB read-only
        mpu.regions[2][1] |= 1 << 28; // XN
        assert!(mpu.allows(0x2000_0000, Use::Read, false));
        assert!(!mpu.allows(0x2000_0000, Use::Write, false));
        // The disabled subregion falls through to the full-access region.
        assert!(mpu.allows(0x2000_0200, Use::Write, false));
        assert!(mpu.allows(0x2000_1000, Use::Write, false));
        assert!(!mpu.allows(0x9000_0000, Use::Fetch, true));
        // Background: privileged default map only.
        assert!(mpu.allows(0x2400_0000, Use::Write, true));
        assert!(!mpu.allows(0x2400_0000, Use::Read, false));
        assert!(mpu.allows(0xe000_ed00, Use::Write, false));
        assert!(mpu.uniform(0x2000_1000) && !mpu.uniform(0x2000_0000));
        assert!(mpu.applies(false) && !mpu.applies(true));
    }
}
