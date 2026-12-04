//! Little-endian integer helpers for reading and writing fixed positions in a buffer.
//!
//! They panic if the slice is too short; callers use offsets that are constants of the
//! file format, so an out-of-range offset is a programming error, not bad data.

pub fn get_u32(buf: &[u8], offset: usize) -> u32 {
    let mut b = [0u8; 4];
    b.copy_from_slice(&buf[offset..offset + 4]);
    u32::from_le_bytes(b)
}

pub fn put_u32(buf: &mut [u8], offset: usize, value: u32) {
    buf[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

pub fn get_u64(buf: &[u8], offset: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[offset..offset + 8]);
    u64::from_le_bytes(b)
}

pub fn put_u64(buf: &mut [u8], offset: usize, value: u64) {
    buf[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_byte_order() {
        let mut buf = [0u8; 16];
        put_u32(&mut buf, 0, 0x0102_0304);
        put_u64(&mut buf, 4, u64::MAX - 1);
        assert_eq!(&buf[0..4], &[0x04, 0x03, 0x02, 0x01]);
        assert_eq!(get_u32(&buf, 0), 0x0102_0304);
        assert_eq!(get_u64(&buf, 4), u64::MAX - 1);
    }
}
