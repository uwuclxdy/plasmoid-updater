// SPDX-License-Identifier: GPL-3.0-or-later

//! Test-only harness: the request-reading HTTP server the API, store and
//! registry test modules answer their requests with, and the log capture the
//! installer and checker tests read back.

pub(crate) mod logs;

use std::fmt::Write as _;
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// One response: status, extra headers, body, and how the body is framed.
pub(crate) struct Reply {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(&'static str, String)>,
    pub(crate) body: String,
    pub(crate) framing: Framing,
    /// A pause before the head is written, standing in for a store slow to
    /// answer.
    pub(crate) delay: Duration,
}

/// How a served body is framed on the wire.
pub(crate) enum Framing {
    /// A `Content-Length` matching the body, as a complete answer carries.
    Length,
    /// Chunked transfer encoding and no `Content-Length`, as the live store's
    /// answers are.
    Chunked,
    /// A `Content-Length` promising more than the body sends before closing,
    /// so the reader sees the body break off.
    CutShort,
    /// A `Content-Length` matching the body, written one byte every given
    /// interval, so each read returns quickly while the whole answer takes far
    /// longer than one.
    Dripped(Duration),
}

/// A `200 OK` carrying `body`.
pub(crate) fn ok(body: impl Into<String>) -> Reply {
    Reply {
        status: 200,
        headers: Vec::new(),
        body: body.into(),
        framing: Framing::Length,
        delay: Duration::ZERO,
    }
}

/// A `200 OK` carrying `body` chunked, with no `Content-Length`.
pub(crate) fn chunked(body: impl Into<String>) -> Reply {
    Reply {
        framing: Framing::Chunked,
        ..ok(body)
    }
}

/// A `200 OK` whose `Content-Length` promises a longer body than it sends.
pub(crate) fn cut_short(body: impl Into<String>) -> Reply {
    Reply {
        framing: Framing::CutShort,
        ..ok(body)
    }
}

/// A `200 OK` sending `body` one byte every `per_byte`.
pub(crate) fn dripped(body: impl Into<String>, per_byte: Duration) -> Reply {
    Reply {
        framing: Framing::Dripped(per_byte),
        ..ok(body)
    }
}

/// `reply`, its head written after `delay`.
pub(crate) fn delayed(mut reply: Reply, delay: Duration) -> Reply {
    reply.delay = delay;
    reply
}

/// A `200 OK` carrying `body` and one extra header.
pub(crate) fn ok_with_header(body: impl Into<String>, name: &'static str, value: &str) -> Reply {
    Reply {
        headers: vec![(name, value.to_string())],
        ..ok(body)
    }
}

/// A response carrying `status` and nothing else.
pub(crate) fn with_status(status: u16) -> Reply {
    Reply { status, ..ok("") }
}

/// A `429 Too Many Requests`, carrying `retry_after` when given.
pub(crate) fn too_many_requests(retry_after: Option<&str>) -> Reply {
    let mut reply = with_status(429);
    if let Some(value) = retry_after {
        reply.headers.push(("Retry-After", value.to_string()));
    }
    reply
}

/// A `404 Not Found` with an empty body.
pub(crate) fn not_found() -> Reply {
    Reply {
        status: 404,
        ..ok("")
    }
}

/// A `302 Found` pointing at `location`.
pub(crate) fn redirect(location: &str) -> Reply {
    Reply {
        status: 302,
        headers: vec![("Location", location.to_string())],
        ..ok("")
    }
}

/// Serves the response `respond` picks for a request target, one connection
/// per request, and counts the requests. Returns the `/ocs/v1` base URL.
pub(crate) fn serve(
    respond: impl Fn(&str) -> Reply + Send + Sync + 'static,
) -> (String, Arc<AtomicUsize>) {
    let (base, requests, _written) = serve_counting(respond);
    (base, requests)
}

/// Serves like [`serve`], and also counts the body bytes each answer manages
/// to write: a reader that stops at a cap closes the socket before the server
/// reaches the body's end, so the count shows how much of it was read.
pub(crate) fn serve_counting(
    respond: impl Fn(&str) -> Reply + Send + Sync + 'static,
) -> (String, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(AtomicUsize::new(0));
    let written = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&requests);
    let sent = Arc::clone(&written);
    let respond = Arc::new(respond);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let respond = Arc::clone(&respond);
            let count = Arc::clone(&count);
            let sent = Arc::clone(&sent);
            std::thread::spawn(move || answer_request(stream, respond.as_ref(), &count, &sent));
        }
    });
    (format!("http://127.0.0.1:{port}/ocs/v1"), requests, written)
}

fn answer_request<F: Fn(&str) -> Reply>(
    mut stream: TcpStream,
    respond: &F,
    count: &AtomicUsize,
    written: &AtomicUsize,
) -> io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    loop {
        let mut header = String::new();
        match reader.read_line(&mut header)? {
            0 => break,
            _ if header == "\r\n" || header == "\n" => break,
            _ => {}
        }
    }
    count.fetch_add(1, Ordering::SeqCst);
    let target = request_line.split_whitespace().nth(1).unwrap_or("");
    let Reply {
        status,
        headers,
        body,
        framing,
        delay,
    } = respond(target);
    let mut head = format!("HTTP/1.1 {status} {}\r\n", reason(status));
    match framing {
        Framing::Length | Framing::Dripped(_) => {
            write!(head, "Content-Length: {}\r\n", body.len())
        }
        Framing::Chunked => write!(head, "Transfer-Encoding: chunked\r\n"),
        Framing::CutShort => write!(head, "Content-Length: {}\r\n", body.len() + 4096),
    }
    .expect("writing to a String cannot fail");
    for (name, value) in headers {
        write!(head, "{name}: {value}\r\n").expect("writing to a String cannot fail");
    }
    head.push_str("Connection: close\r\n\r\n");
    std::thread::sleep(delay);
    stream.write_all(head.as_bytes())?;
    match framing {
        Framing::Chunked => {
            for chunk in body.as_bytes().chunks(64 * 1024) {
                stream.write_all(format!("{:x}\r\n", chunk.len()).as_bytes())?;
                write_counted(&mut stream, chunk, written)?;
                stream.write_all(b"\r\n")?;
            }
            stream.write_all(b"0\r\n\r\n")
        }
        Framing::Dripped(per_byte) => {
            for byte in body.as_bytes().chunks(1) {
                write_counted(&mut stream, byte, written)?;
                std::thread::sleep(per_byte);
            }
            Ok(())
        }
        Framing::Length | Framing::CutShort => write_counted(&mut stream, body.as_bytes(), written),
    }
}

/// Writes `bytes` whole in 64 KiB chunks, adding each accepted chunk to
/// `written`: a reader can consume a chunk the moment the kernel queues it,
/// so a chunk-sized count is the most the counter lags the reader by.
fn write_counted(stream: &mut TcpStream, bytes: &[u8], written: &AtomicUsize) -> io::Result<()> {
    for chunk in bytes.chunks(64 * 1024) {
        let mut rest = chunk;
        while !rest.is_empty() {
            match stream.write(rest) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    written.fetch_add(n, Ordering::SeqCst);
                    rest = &rest[n..];
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        302 => "Found",
        404 => "Not Found",
        429 => "Too Many Requests",
        507 => "Insufficient Storage",
        508 => "Loop Detected",
        _ => "Unknown",
    }
}
