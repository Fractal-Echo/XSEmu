//! Inflating a request's zlib stream (RFC 1950) on the CPU, straight into its destination, with
//! the console's errors: a bad header, bad data, a checksum that doesn't match, or a stream that
//! doesn't fit the destination.

use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::DecompressorOxide;
use miniz_oxide::inflate::core::decompress;
use miniz_oxide::inflate::core::inflate_flags::{
    TINFL_FLAG_COMPUTE_ADLER32, TINFL_FLAG_PARSE_ZLIB_HEADER, TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
};

use xsemu_telemetry::Owner;
use xsemu_telemetry::alloc::owner_scope;

use crate::abi::error;

/// Whether `src` opens with a zlib header: deflate, a window of at most 32 KiB, no preset
/// dictionary, and the check bits.
fn header_ok(src: &[u8]) -> bool {
    let [cmf, flg, ..] = *src else { return false };
    cmf & 0x0F == 8 && cmf >> 4 <= 7 && flg & 0x20 == 0 && (u16::from(cmf) << 8 | u16::from(flg)) % 31 == 0
}

/// Inflates the zlib stream `src` into `dst`; the bytes written.
pub fn zlib(src: &[u8], dst: &mut [u8]) -> Result<usize, i32> {
    if !header_ok(src) {
        return Err(error::ZLIB_BAD_HEADER);
    }
    let _scope = owner_scope(Owner::Storage);
    let mut state = Box::<DecompressorOxide>::default();
    let flags = TINFL_FLAG_PARSE_ZLIB_HEADER | TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF | TINFL_FLAG_COMPUTE_ADLER32;
    let (status, _, written) = decompress(&mut state, src, dst, 0, flags);
    match status {
        TINFLStatus::Done => Ok(written),
        TINFLStatus::HasMoreOutput => Err(error::INVALID_DESTINATION_SIZE),
        TINFLStatus::Adler32Mismatch => Err(error::ZLIB_PARITY_FAIL),
        _ => Err(error::ZLIB_BAD_DATA),
    }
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
