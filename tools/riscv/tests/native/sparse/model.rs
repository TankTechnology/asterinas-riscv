// SPDX-License-Identifier: MPL-2.0

use sparse_id_alloc::SparseIdAlloc;

#[test]
fn all_free_subsets_allocate_in_order() {
    for min in [0u32, 17, u32::MAX - 7] {
        for mask in 0..256 {
            let mut ids = SparseIdAlloc::new(min, min + 7);
            for id in min..=min + 7 {
                assert_eq!(ids.alloc(), Some(id));
            }
            for bit in (0..8).rev() {
                if mask & (1 << bit) != 0 {
                    ids.free(min + bit);
                }
            }
            for bit in 0..8 {
                if mask & (1 << bit) != 0 {
                    assert_eq!(ids.alloc(), Some(min + bit));
                }
            }
            assert_eq!(ids.alloc(), None);
        }
    }
}
