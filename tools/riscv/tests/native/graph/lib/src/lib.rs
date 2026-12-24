// SPDX-License-Identifier: MPL-2.0
pub fn answer() -> u32 {
    allocate(native_limits::START)
}

fn allocate(first: u32) -> u32 {
    let mut ids = sparse_id_alloc::SparseIdAlloc::new(first, first + 1);
    assert_eq!(jhash::jhash_1vals(1, 10), 1508237099);
    let id = ids.alloc().unwrap();
    ids.free(id);
    ids.alloc().unwrap()
}
