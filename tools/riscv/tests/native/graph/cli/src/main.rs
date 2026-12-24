// SPDX-License-Identifier: MPL-2.0
fn main() {
    println!("{}", native_lib::answer());
}

#[test]
fn recycled_id() {
    assert_eq!(native_lib::answer(), 42);
}
