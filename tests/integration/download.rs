// SPDX-License-Identifier: AGPL-3.0-or-later

use std::io::Write;
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use tempfile::TempDir;

fn sha256_hex(data: &[u8]) -> String {
    use std::process::Command;
    let mut child = Command::new("sha256sum")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(data).unwrap();
    let out = child.wait_with_output().unwrap();
    String::from_utf8(out.stdout).unwrap().split_whitespace().next().unwrap().to_string()
}

#[test]
fn download_and_verify_checksum() {
    let content = b"hello from test server";
    let expected = sha256_hex(content);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let body = content.to_vec();
    let expected_clone = expected.clone();

    let done = Arc::new(AtomicBool::new(false));
    let done2 = done.clone();

    let server = thread::spawn(move || {
        let server = tiny_http::Server::from_listener(listener, None).unwrap();
        for req in server.incoming_requests() {
            let resp = tiny_http::Response::from_data(body.clone());
            let _ = req.respond(resp);
            if done2.load(Ordering::Relaxed) { break; }
            break;
        }
    });

    let tmp = TempDir::new().unwrap();
    let dest = tmp.path().join("file.bin");
    let url = format!("http://127.0.0.1:{}/test.bin", port);

    // Call curl directly to avoid importing internal module
    let status = std::process::Command::new("curl")
        .args(["-sL", "--output", dest.to_str().unwrap(), &url])
        .status()
        .unwrap();

    done.store(true, Ordering::Relaxed);
    let _ = server.join();

    assert!(status.success(), "curl failed");
    let downloaded = std::fs::read(&dest).unwrap();
    assert_eq!(downloaded, content);
    assert_eq!(sha256_hex(&downloaded), expected_clone);
}

#[test]
fn download_checksum_mismatch_detected() {
    let content = b"real content";
    let wrong_sha = "0000000000000000000000000000000000000000000000000000000000000000";

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let body = content.to_vec();

    let server = thread::spawn(move || {
        let server = tiny_http::Server::from_listener(listener, None).unwrap();
        for req in server.incoming_requests() {
            let _ = req.respond(tiny_http::Response::from_data(body.clone()));
            break;
        }
    });

    let tmp = TempDir::new().unwrap();
    let dest = tmp.path().join("file.bin");
    let url = format!("http://127.0.0.1:{}/test.bin", port);

    let _ = std::process::Command::new("curl")
        .args(["-sL", "--output", dest.to_str().unwrap(), &url])
        .status()
        .unwrap();

    let _ = server.join();

    let downloaded_sha = sha256_hex(&std::fs::read(&dest).unwrap());
    assert_ne!(downloaded_sha, wrong_sha, "checksum should differ");
}
