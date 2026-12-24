// SPDX-License-Identifier: MPL-2.0

//! Standalone checks run in a private, disposable directory on the board.

mod eic7700_contract;

use std::{
    fs::{self, File},
    io::{Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    process::Command,
    time::Duration,
};

#[test]
fn child_reads_renamed_file_through_a_pipe() {
    let path = "中文 sample.txt";
    let data = "Megrez 开发板\n".repeat(8192);
    let mut file = File::create_new("pending").unwrap();
    file.write_all(data.as_bytes()).unwrap();
    file.sync_all().unwrap();
    drop(file);
    fs::rename("pending", path).unwrap();
    let output = Command::new("cat").arg(path).output().unwrap();
    fs::remove_file(path).unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, data.as_bytes());
}

#[test]
fn loopback_half_close_preserves_the_reply() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut server, peer) = listener.accept().unwrap();
    assert_eq!(peer, client.local_addr().unwrap());
    for stream in [&client, &server] {
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    }

    client.write_all(b"request").unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let mut request = Vec::new();
    server.read_to_end(&mut request).unwrap();
    assert_eq!(request, b"request");

    server.write_all(b"reply").unwrap();
    server.shutdown(Shutdown::Write).unwrap();
    let mut reply = Vec::new();
    client.read_to_end(&mut reply).unwrap();
    assert_eq!(reply, b"reply");
}
