//! Inflating a request's zlib stream (RFC 1950) on the CPU, straight into its destination, with
//! the console's errors: a bad header, bad data, a checksum that doesn't match, or a stream that
//! doesn't fit the destination.

use std::cell::RefCell;

use zlib_rs::{Inflate, InflateFlush, Status};

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use crate::abi::error;

/// Whether `src` opens with a zlib header: deflate, a window of at most 32 KiB, no preset
/// dictionary, and the check bits.
fn header_ok(src: &[u8]) -> bool {
    let [cmf, flg, ..] = *src else { return false };
    cmf & 0x0F == 8 && cmf >> 4 <= 7 && flg & 0x20 == 0 && (u16::from(cmf) << 8 | u16::from(flg)) % 31 == 0
}

/// Inflates the zlib stream `src` into `dst`; the bytes written. The deflate data is inflated raw
/// and the stream's Adler-32 checked here, so a checksum that doesn't match is told apart from bad
/// data. Each thread keeps its own inflater (its window and tables), reset for every stream.
pub fn zlib(src: &[u8], dst: &mut [u8]) -> Result<usize, i32> {
    if !header_ok(src) {
        return Err(error::ZLIB_BAD_HEADER);
    }
    thread_local! {
        static RAW: RefCell<Option<Inflate>> = const { RefCell::new(None) };
    }
    RAW.with_borrow_mut(|raw| {
        let raw = match raw {
            Some(r) => {
                r.reset(false);
                r
            }
            None => {
                let _scope = owner_scope(Owner::Storage);
                raw.insert(Inflate::new(false, 15))
            }
        };
        let status = raw.decompress(&src[2..], dst, InflateFlush::Finish);
        let written = raw.total_out() as usize;
        match status {
            Ok(Status::StreamEnd) => {
                let end = 2 + raw.total_in() as usize;
                let sum = src.get(end..end + 4).ok_or(error::ZLIB_BAD_DATA)?;
                if u32::from_be_bytes([sum[0], sum[1], sum[2], sum[3]]) != zlib_rs::adler32::adler32(1, &dst[..written]) {
                    return Err(error::ZLIB_PARITY_FAIL);
                }
                Ok(written)
            }
            Ok(_) if written == dst.len() => Err(error::INVALID_DESTINATION_SIZE),
            _ => Err(error::ZLIB_BAD_DATA),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use miniz_oxide::deflate::compress_to_vec_zlib;

    fn data() -> Vec<u8> {
        (0..20_000u32).map(|i| (i * 7 % 251) as u8).collect()
    }

    #[test]
    fn a_stream_inflates_into_its_destination() {
        let packed = compress_to_vec_zlib(&data(), 6);
        let mut out = vec![0; 20_000];
        assert_eq!(zlib(&packed, &mut out), Ok(20_000));
        assert_eq!(out, data());
    }

    #[test]
    fn one_thread_inflates_stream_after_stream_and_after_a_failure() {
        let other: Vec<u8> = (0..5_000u32).map(|i| (i * 31 % 199) as u8).collect();
        let (a, b) = (compress_to_vec_zlib(&data(), 6), compress_to_vec_zlib(&other, 1));
        let mut out = vec![0; 20_000];
        assert_eq!(zlib(&a, &mut out), Ok(20_000));
        assert_eq!(zlib(&a[..a.len() / 3], &mut out), Err(error::ZLIB_BAD_DATA));
        assert_eq!(zlib(&b, &mut out), Ok(5_000));
        assert_eq!(out[..5_000], other[..]);
        assert_eq!(zlib(&a, &mut out), Ok(20_000));
        assert_eq!(out, data());
    }

    #[test]
    fn errors_are_the_consoles() {
        let packed = compress_to_vec_zlib(&data(), 6);
        let mut out = vec![0; 20_000];
        assert_eq!(zlib(&[0x78], &mut out), Err(error::ZLIB_BAD_HEADER));
        assert_eq!(zlib(&[0x79, 0x9c, 0, 0], &mut out), Err(error::ZLIB_BAD_HEADER), "not deflate");
        assert_eq!(zlib(&packed, &mut out[..1000]), Err(error::INVALID_DESTINATION_SIZE));
        let mut sum = packed.clone();
        let last = sum.len() - 1;
        sum[last] ^= 1;
        assert_eq!(zlib(&sum, &mut out), Err(error::ZLIB_PARITY_FAIL));
        assert_eq!(zlib(&packed[..packed.len() / 2], &mut out), Err(error::ZLIB_BAD_DATA), "cut short");
        let mut bad = packed.clone();
        bad[2] = 0xFF;
        assert!(matches!(zlib(&bad, &mut out), Err(e) if e == error::ZLIB_BAD_DATA || e == error::ZLIB_PARITY_FAIL));
    }
}
