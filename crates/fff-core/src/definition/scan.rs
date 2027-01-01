const IDENTIFIER_BYTES: [bool; 256] = {
    let mut table = [false; 256];
    let mut i = 0;
    while i < table.len() {
        table[i] = is_identifier(i as u8);
        i += 1;
    }
    table
};

#[inline(always)]
pub(super) fn identifier_end(line: &[u8], mut pos: usize) -> usize {
    // Most keywords end before a full vector is needed.
    for _ in 0..3 {
        if pos >= line.len() || !IDENTIFIER_BYTES[line[pos] as usize] {
            return pos;
        }
        pos += 1;
    }
    while let Some(bytes) = line[pos..].first_chunk::<16>() {
        let count = identifier_mask(bytes).trailing_ones() as usize;
        pos += count;
        if count < 16 {
            return pos;
        }
    }
    if pos < line.len()
        && let Some(bytes) = line.last_chunk::<16>()
    {
        let consumed = pos - (line.len() - 16);
        return pos + (identifier_mask(bytes) >> consumed).trailing_ones() as usize;
    }
    while pos < line.len() && IDENTIFIER_BYTES[line[pos] as usize] {
        pos += 1;
    }
    pos
}

#[inline(always)]
fn identifier_mask(bytes: &[u8; 16]) -> u16 {
    // LLVM combines the fixed-size comparisons into a vector mask.
    let mut mask = 0;
    for (i, &byte) in bytes.iter().enumerate() {
        mask |= u16::from(is_identifier(byte)) << i;
    }
    mask
}

#[inline(always)]
const fn is_identifier(b: u8) -> bool {
    ((b | 0x20).wrapping_sub(b'a') < 26)
        | (b.wrapping_sub(b'0') < 10)
        | (b == b'_')
        | (b == b'$')
        | (b >= 128)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_scans_match_scalar_at_every_byte_and_boundary() {
        for offset in 0..16 {
            for length in [
                0usize, 1, 2, 3, 4, 7, 8, 15, 16, 17, 18, 19, 31, 32, 33, 63, 64, 65, 127, 128,
                129, 255, 256,
            ] {
                let mut storage = [b'a'; 288];
                for byte in 0..=255 {
                    for stop in [
                        0,
                        1,
                        2,
                        3,
                        7,
                        8,
                        15,
                        16,
                        17,
                        31,
                        32,
                        length.saturating_sub(1),
                    ] {
                        if stop >= length {
                            continue;
                        }
                        storage[offset + stop] = byte;
                        let line = &storage[offset..offset + length];
                        assert_eq!(
                            identifier_end(line, 0),
                            scalar_end(line, 0),
                            "{offset} {length} {stop} {byte}"
                        );
                        storage[offset + stop] = b'a';
                    }
                }
                let line = &storage[offset..offset + length];
                for from in 0..=length {
                    assert_eq!(
                        identifier_end(line, from),
                        length,
                        "{offset} {length} {from}"
                    );
                }
            }
        }
    }

    #[test]
    fn identifier_scans_match_scalar_for_mixed_bytes() {
        let mut random = 0xdecafbad_u64;
        let mut bytes = [0; 256];
        for length in 0..=bytes.len() {
            for _ in 0..16 {
                for byte in &mut bytes[..length] {
                    random ^= random << 13;
                    random ^= random >> 7;
                    random ^= random << 17;
                    *byte = random as u8;
                }
                for from in 0..=length {
                    assert_eq!(
                        identifier_end(&bytes[..length], from),
                        scalar_end(&bytes[..length], from)
                    );
                }
            }
        }
    }

    fn scalar_end(line: &[u8], from: usize) -> usize {
        from + line[from..]
            .iter()
            .take_while(|&&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 128)
            .count()
    }
}
