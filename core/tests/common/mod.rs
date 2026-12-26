//! A one-response-per-connection HTTP stub for the client tests.
#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc::{self, Receiver};
use std::thread;

#[derive(Debug)]
pub struct Captured {
    pub request_line: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
    /// The body as received, for a compressed request.
    pub raw_body: Vec<u8>,
}

impl Captured {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

pub struct Canned {
    pub status: u16,
    pub body: &'static str,
}

/// A canned answer with its own header lines (each ending in `\r\n`, the status line first) and its raw body.
pub struct RawCanned {
    pub head: String,
    pub body: Vec<u8>,
}

/// Serves one canned response per connection and sends what it received to the returned channel.
pub fn spawn_stub(responses: Vec<Canned>) -> (String, Receiver<Captured>) {
    let raw = responses
        .into_iter()
        .map(|canned| RawCanned {
            head: format!(
                "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\n",
                canned.status,
                reason(canned.status)
            ),
            body: canned.body.as_bytes().to_vec(),
        })
        .collect();
    spawn_raw_stub(raw)
}

/// Serves the given raw answers, one per connection. The stub adds `Content-Length` and `Connection: close`.
pub fn spawn_raw_stub(responses: Vec<RawCanned>) -> (String, Receiver<Captured>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub");
    let addr = listener.local_addr().expect("addr");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for canned in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let captured = capture(&mut stream);
            let _ = tx.send(captured);
            let mut response = canned.head.into_bytes();
            response.extend_from_slice(
                format!(
                    "Content-Length: {}\r\nConnection: close\r\n\r\n",
                    canned.body.len()
                )
                .as_bytes(),
            );
            response.extend_from_slice(&canned.body);
            // A client that stops reading early (a refused body) is not a failure of the stub.
            let _ = stream.write_all(&response);
        }
    });
    (format!("http://{addr}"), rx)
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        401 => "Unauthorized",
        _ => "Status",
    }
}

/// Reads one request: its request line, its headers and its body (by `Content-Length`).
fn capture(stream: &mut std::net::TcpStream) -> Captured {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        let n = stream.read(&mut chunk).expect("read");
        if n == 0 {
            break buf.len();
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_owned();
    let headers: Vec<(String, String)> = lines
        .filter(|l| !l.is_empty())
        .filter_map(|l| {
            l.split_once(':')
                .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        })
        .collect();
    let length = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    while buf.len() < header_end + length {
        let n = stream.read(&mut chunk).expect("read body");
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let raw_body = buf[header_end..].to_vec();
    let body = String::from_utf8_lossy(&raw_body).into_owned();
    Captured {
        request_line,
        headers,
        body,
        raw_body,
    }
}
