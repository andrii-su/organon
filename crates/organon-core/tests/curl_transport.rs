//! `CurlTransport` against a one-shot local server: what curl really sends
//! and how much it reads. One test per process state: `CURL_HOME` is set for
//! this whole test binary, so no other test runs curl alongside.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::thread::JoinHandle;

use organon_core::sources::http::{CurlTransport, HttpRequest, HttpTransport};

/// Answer one request with `body` and no Content-Length (the body ends when
/// the connection closes); returns the URL and the request's header lines.
fn serve_once(body: Vec<u8>) -> (String, JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/x", listener.local_addr().unwrap());
    let handle = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                break;
            }
            headers.push(line.trim_end().to_string());
        }
        let mut stream = stream;
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
        let _ = stream.write_all(&body);
        headers
    });
    (url, handle)
}

fn get(url: &str) -> HttpRequest {
    HttpRequest {
        method: "GET".into(),
        url: url.into(),
        ..HttpRequest::default()
    }
}

#[test]
fn curl_ignores_curlrc_caps_bodies_and_cleans_up() {
    // A ~/.curlrc that would add a header and send everything elsewhere.
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join(".curlrc"),
        "header = \"X-From-Curlrc: yes\"\nproxy = \"http://127.0.0.1:9\"\n",
    )
    .unwrap();
    std::env::set_var("CURL_HOME", home.path());
    std::env::set_var("HOME", home.path());
    let tmp = tempfile::tempdir().unwrap();
    std::env::set_var("TMPDIR", tmp.path());

    let (url, server) = serve_once(b"hello".to_vec());
    let resp = CurlTransport::new(None).send(&get(&url)).unwrap();
    assert_eq!((resp.status, resp.body.as_slice()), (200, &b"hello"[..]));
    let headers = server.join().unwrap();
    assert!(
        headers.iter().all(|h| !h.starts_with("X-From-Curlrc")),
        "{headers:?}"
    );

    // No Content-Length: the cap is enforced while reading.
    let (url, server) = serve_once(vec![b'x'; 64 * 1024]);
    let err = CurlTransport::new(None)
        .with_max_response_bytes(1000)
        .send(&get(&url))
        .unwrap_err();
    assert!(err.to_string().contains("larger than 1000 bytes"), "{err}");
    let _ = server.join();

    // The private header-dump directories are gone.
    let left: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
}
