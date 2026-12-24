// SPDX-License-Identifier: MPL-2.0
use cpio_decoder::CpioDecoder;
use lending_iterator::LendingIterator;

fn main() {
    let data = std::fs::read("sample.cpio").unwrap();
    let mut decoder = CpioDecoder::new(data.as_slice());
    for (name, expected) in [
        ("hello.txt", "hello Megrez\n"),
        ("test file", "second\n"),
    ] {
        let mut entry = decoder.next().unwrap().unwrap();
        assert_eq!(entry.name(), name);
        let mut bytes = Vec::new();
        entry.read_all(&mut bytes).unwrap();
        assert_eq!(bytes, expected.as_bytes());
        println!("decoded {name} {} bytes", bytes.len());
    }
    assert!(decoder.next().is_none());
}
