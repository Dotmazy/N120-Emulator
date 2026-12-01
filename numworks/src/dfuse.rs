// DfuSe uses a 274-byte target prefix, including a four-byte target-named flag.
pub(crate) fn elements(bytes: &[u8]) -> Result<Vec<(u32, &[u8])>, &'static str> {
    if bytes.len() < 27 || bytes.len() > 16 * 1024 * 1024 {
        return Err("DfuSe file must be between 27 bytes and 16 MiB");
    }
    let payload_end = bytes.len() - 16;
    if &bytes[..5] != b"DfuSe" || bytes[5] != 1 || bytes[10] == 0 {
        return Err("invalid DfuSe file header");
    }
    if u32::from_le_bytes(bytes[6..10].try_into().unwrap()) as usize != payload_end {
        return Err("DfuSe image size does not match the file");
    }
    let suffix = &bytes[payload_end..];
    if &suffix[6..8] != b"\x1a\x01" || &suffix[8..11] != b"UFD" || suffix[11] != 16 {
        return Err("invalid DfuSe suffix");
    }
    if crc(&bytes[..bytes.len() - 4]) != u32::from_le_bytes(suffix[12..16].try_into().unwrap()) {
        return Err("DfuSe CRC does not match");
    }
    let mut elements = Vec::new();
    let mut offset = 11;
    for _ in 0..bytes[10] {
        let header = bytes[..payload_end]
            .get(offset..offset + 274)
            .ok_or("truncated DfuSe target header")?;
        if &header[..6] != b"Target" || u32::from_le_bytes(header[7..11].try_into().unwrap()) > 1 {
            return Err("invalid DfuSe target header");
        }
        offset += 274;
        let size = u32::from_le_bytes(header[266..270].try_into().unwrap()) as usize;
        let end = offset
            .checked_add(size)
            .filter(|&end| end <= payload_end)
            .ok_or("DfuSe target exceeds the file")?;
        let count = u32::from_le_bytes(header[270..274].try_into().unwrap());
        for _ in 0..count {
            let header = bytes[..end]
                .get(offset..offset + 8)
                .ok_or("truncated DfuSe element header")?;
            let address = u32::from_le_bytes(header[..4].try_into().unwrap());
            let size = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
            offset += 8;
            let next = offset
                .checked_add(size)
                .filter(|&next| size > 0 && next <= end)
                .ok_or("invalid DfuSe element size")?;
            elements.push((address, &bytes[offset..next]));
            offset = next;
        }
        if offset != end {
            return Err("DfuSe target size does not match its elements");
        }
    }
    if offset != payload_end || elements.is_empty() {
        return Err("DfuSe image has trailing data or no elements");
    }
    Ok(elements)
}

fn crc(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    crc
}

#[cfg(test)]
pub(crate) fn fixture(targets: &[&[(u32, &[u8])]]) -> Vec<u8> {
    let mut bytes = b"DfuSe\x01\0\0\0\0".to_vec();
    bytes.push(targets.len() as u8);
    for elements in targets {
        let mut target = b"Target\0".to_vec();
        target.extend(1u32.to_le_bytes());
        target.resize(266, 0);
        let size: usize = elements.iter().map(|(_, data)| 8 + data.len()).sum();
        target.extend((size as u32).to_le_bytes());
        target.extend((elements.len() as u32).to_le_bytes());
        bytes.extend(target);
        for &(address, data) in *elements {
            bytes.extend(address.to_le_bytes());
            bytes.extend((data.len() as u32).to_le_bytes());
            bytes.extend(data);
        }
    }
    let size = bytes.len() as u32;
    bytes[6..10].copy_from_slice(&size.to_le_bytes());
    bytes.extend([
        0xff, 0xff, 0x91, 0xa2, 0x83, 4, 0x1a, 1, b'U', b'F', b'D', 16,
    ]);
    bytes.extend(crc(&bytes).to_le_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multiple_targets_and_elements_with_the_dfuse_crc() {
        assert_eq!(crc(b"123456789"), 0x340b_c6d9);
        let first: &[(u32, &[u8])] = &[(0x0800_0000, b"boot"), (0x0807_fc00, b"table")];
        let second: &[(u32, &[u8])] = &[(0x9000_0000, b"kernel")];
        assert_eq!(
            elements(&fixture(&[first, second])).unwrap(),
            [first, second].concat()
        );
    }

    #[test]
    fn rejects_truncation_crc_and_inconsistent_headers_before_installation() {
        let original = fixture(&[&[(0x0800_0000, b"boot")]]);
        for end in 0..original.len() {
            assert!(elements(&original[..end]).is_err(), "length {end}");
        }
        let mut corrupt = original.clone();
        corrupt[293] ^= 1;
        assert_eq!(elements(&corrupt).unwrap_err(), "DfuSe CRC does not match");
        for (offset, value) in [
            (0, b'X'),
            (5, 2),
            (6, 0),
            (10, 2),
            (11, b'X'),
            (18, 2),
            (277, 0xff),
            (281, 2),
            (289, 0),
            (original.len() - 5, 15),
        ] {
            let mut invalid = original.clone();
            invalid[offset] = value;
            let end = invalid.len() - 4;
            let crc = crc(&invalid[..end]);
            invalid[end..].copy_from_slice(&crc.to_le_bytes());
            assert!(elements(&invalid).is_err(), "offset {offset}");
        }
    }
}
