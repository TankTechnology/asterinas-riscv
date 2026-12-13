// SPDX-License-Identifier: MPL-2.0

use align_ext::AlignExt;

use super::{
    constants::UNICODE_SIZE,
    dentry::{ExfatUpcaseDentry, UTF16Char},
    fat::ExfatChain,
    fs::ExfatFs,
    utils::calc_checksum_32,
};
use crate::{fs::exfat::fat::FatChainFlags, prelude::*};

const UPCASE_MANDATORY_SIZE: usize = 128;
const UPCASE_UNICODE_SIZE: usize = 1 << 16;

#[derive(Debug)]
pub(super) struct ExfatUpcaseTable {
    upcase_table: Vec<u16>,
}

impl ExfatUpcaseTable {
    pub(super) fn empty() -> Self {
        Self {
            upcase_table: Vec::new(),
        }
    }

    pub(super) fn load_table_from_dentry(
        fs_weak: Weak<ExfatFs>,
        dentry: &ExfatUpcaseDentry,
    ) -> Result<Self> {
        let size = usize::try_from(dentry.size)
            .map_err(|_| errno!(EINVAL, "invalid upcase table size"))?;
        if size < UPCASE_MANDATORY_SIZE * UNICODE_SIZE
            || size > UPCASE_UNICODE_SIZE * UNICODE_SIZE * 2
            || !size.is_multiple_of(UNICODE_SIZE)
        {
            return Err(errno!(EINVAL, "invalid upcase table size"));
        }

        let fs = fs_weak.upgrade().unwrap();
        let num_clusters = size.align_up(fs.cluster_size()) / fs.cluster_size();
        let chain = ExfatChain::new(
            fs_weak,
            dentry.start_cluster,
            Some(num_clusters as u32),
            FatChainFlags::ALLOC_POSSIBLE,
        )?;

        let mut buf = vec![0; size];
        fs.read_meta_at(chain.physical_cluster_start_offset(), &mut buf)?;

        if dentry.checksum != calc_checksum_32(&buf) {
            return Err(errno!(EINVAL, "invalid checksum"));
        }

        Ok(Self {
            upcase_table: decode_upcase_table(&buf)?,
        })
    }

    pub(super) fn str_to_upcase(&self, value: &str) -> Result<Vec<UTF16Char>> {
        value
            .encode_utf16()
            .map(|character| self.char_to_upcase(character))
            .collect()
    }

    pub(super) fn char_to_upcase(&self, value: UTF16Char) -> Result<UTF16Char> {
        self.upcase_table
            .get(value as usize)
            .copied()
            .ok_or_else(|| errno!(EINVAL, "upcase table not loaded"))
    }
}

// A 0xffff word introduces a run of identity mappings, except for the
// literal mapping at U+FFFF. Name hashing and lookup must use this volume's
// one-to-one UTF-16 mapping, including for non-ASCII names.
fn decode_upcase_table(data: &[u8]) -> Result<Vec<u16>> {
    if !data.len().is_multiple_of(UNICODE_SIZE) {
        return Err(errno!(EINVAL, "unaligned upcase table"));
    }

    let mut mappings = Vec::new();
    mappings
        .try_reserve_exact(UPCASE_UNICODE_SIZE)
        .map_err(|_| errno!(ENOMEM, "cannot allocate upcase table"))?;
    let mut words = data.chunks_exact(UNICODE_SIZE);
    while let Some(bytes) = words.next() {
        let value = u16::from_le_bytes([bytes[0], bytes[1]]);
        if value == u16::MAX && mappings.len() == u16::MAX as usize {
            mappings.push(value);
        } else if value == u16::MAX {
            let count_bytes = words
                .next()
                .ok_or_else(|| errno!(EINVAL, "truncated upcase identity run"))?;
            let count = u16::from_le_bytes([count_bytes[0], count_bytes[1]]) as usize;
            if count == 0 || count > UPCASE_UNICODE_SIZE - mappings.len() {
                return Err(errno!(EINVAL, "invalid upcase identity run"));
            }
            let start = mappings.len();
            mappings.extend((start..start + count).map(|character| character as u16));
        } else if mappings.len() < UPCASE_UNICODE_SIZE {
            mappings.push(value);
        } else {
            return Err(errno!(EINVAL, "upcase table has trailing mappings"));
        }
    }
    if mappings.len() != UPCASE_UNICODE_SIZE {
        return Err(errno!(EINVAL, "incomplete upcase table"));
    }
    for (code, &mapped) in mappings.iter().take(UPCASE_MANDATORY_SIZE).enumerate() {
        if mapped != (code as u8).to_ascii_uppercase() as u16 {
            return Err(errno!(EINVAL, "invalid mandatory upcase mapping"));
        }
    }
    Ok(mappings)
}

#[cfg(ktest)]
mod test {
    use ostd::prelude::*;

    use super::*;

    fn compressed_table() -> Vec<u8> {
        let mut data: Vec<u8> = (0..=127u8)
            .flat_map(|byte| (byte.to_ascii_uppercase() as u16).to_le_bytes())
            .collect();
        for word in [u16::MAX, u16::MAX - 128, u16::MAX] {
            data.extend_from_slice(&word.to_le_bytes());
        }
        data
    }

    #[ktest]
    fn upcase_decodes_identity_runs_and_final_literal() {
        let table = decode_upcase_table(&compressed_table()).unwrap();
        assert_eq!(table.len(), UPCASE_UNICODE_SIZE);
        assert_eq!(table[b'z' as usize], b'Z' as u16);
        assert_eq!(table[128], 128);
        assert_eq!(table[65535], u16::MAX);
    }

    #[ktest]
    fn upcase_rejects_malformed_mappings() {
        let mut data = compressed_table();
        for len in [255, 256, 258, 260] {
            assert!(decode_upcase_table(&data[..len]).is_err());
        }
        data[2 * b'a' as usize] = b'a';
        assert!(decode_upcase_table(&data).is_err());
        data[2 * b'a' as usize] = b'A';
        data.extend_from_slice(&0u16.to_le_bytes());
        assert!(decode_upcase_table(&data).is_err());
        for count in [0, u16::MAX] {
            data[258..260].copy_from_slice(&count.to_le_bytes());
            assert!(decode_upcase_table(&data).is_err());
        }
    }
}
