// SPDX-License-Identifier: MPL-2.0
#![no_std]

pub fn demo(first: u32) -> u32 {
    let mut ids = sparse_id_alloc::SparseIdAlloc::new(first, first + 1);
    jhash::jhash_1vals(ids.alloc().unwrap(), 10)
}

pub fn check_archive(bytes: &[u8]) -> cpio_decoder::CpioDecoder<&[u8]> {
    cpio_decoder::CpioDecoder::new(bytes)
}

pub fn enum_error() -> int_to_c_enum::TryFromIntError {
    int_to_c_enum::TryFromIntError
}
