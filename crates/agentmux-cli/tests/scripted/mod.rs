//! A scripted model endpoint on loopback, which the real vendor CLIs call in place of their
//! vendor's models, and what the tests that drive them share.

#![allow(
    dead_code,
    reason = "each test binary that includes this module uses only part of it"
)]

pub mod chat;
pub mod cli;
pub mod conversation;
pub mod lifecycle;
pub mod mcp;
pub mod terminal;

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use googletest::prelude::*;
use serde_json::Value;

/// How long a scripted turn is given, which takes seconds; a test's turns all fit well inside
/// nextest's limit for a test, so a stalled turn is cancelled rather than left running when
/// nextest ends the test.
pub const TURN_WAIT: Duration = Duration::from_secs(20);

/// One HTTP request a CLI sent, with its headers, names in lower case, and its JSON body.
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

impl Request {
    /// The value of the header `name`, in lower case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }
}

/// The answer to a request: a body of server-sent events, or a refusal of a request the script
/// did not expect.
pub enum Reply {
    Events(String),
    Refused,
}

/// A scripted endpoint, which records what its script saw of each request, in order.
///
/// It also prints when it had read each request and whether it could write the answer, which nextest
/// shows of a test that fails or is stopped, to be read beside the CLI's own log.
pub struct Endpoint<S> {
    pub address: String,
    seen: Arc<Mutex<Vec<S>>>,
    bodies: Arc<Mutex<Vec<String>>>,
}

impl<S: Clone + Send + 'static> Endpoint<S> {
    /// Serve `script` on loopback until the test ends.
    ///
    /// The script answers each request and says what it saw of it, if anything worth asserting;
    /// a request that is not JSON over HTTP is recorded as `unreadable`.
    pub fn serve(
        script: impl Fn(&Request) -> (Option<S>, Reply) + Send + Sync + 'static,
        unreadable: S,
    ) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").or_fail()?;
        let address = format!("http://{}", listener.local_addr().or_fail()?);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::clone(&bodies);
        let (log, script) = (Arc::clone(&seen), Arc::new(script));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (log, script, unreadable) =
                    (Arc::clone(&log), Arc::clone(&script), unreadable.clone());
                let received = Arc::clone(&received);
                std::thread::spawn(move || {
                    let peer = stream.peer_addr().map_or(0, |peer| peer.port());
                    let print = |what: &str| {
                        let time = chrono::Local::now().format("%H:%M:%S%.6f");
                        eprintln!("{time} endpoint, port {peer}: {what}");
                    };
                    let (step, reply) = match read_request(&stream) {
                        Some(request) => {
                            print(&format!("read {}", request.path));
                            if let Ok(mut received) = received.lock() {
                                received.push(request.body.to_string());
                            }
                            script(&request)
                        }
                        None => (Some(unreadable), Reply::Refused),
                    };
                    if let Some(step) = step
                        && let Ok(mut log) = log.lock()
                    {
                        log.push(step);
                    }
                    let written = write_reply(stream, reply);
                    print(&format!("wrote the answer: {written:?}"));
                });
            }
        });
        Ok(Self {
            address,
            seen,
            bodies,
        })
    }

    /// How many requests so far held `text` anywhere in their bodies.
    pub fn requests_with(&self, text: &str) -> usize {
        self.bodies
            .lock()
            .map(|bodies| bodies.iter().filter(|body| body.contains(text)).count())
            .unwrap_or_default()
    }

    pub fn seen(&self) -> Vec<S> {
        self.seen
            .lock()
            .map(|seen| seen.clone())
            .unwrap_or_default()
    }
}

/// Write `reply` to `stream` and close the connection.
fn write_reply(mut stream: TcpStream, reply: Reply) -> std::io::Result<()> {
    let (status, content_type, body) = match reply {
        Reply::Events(body) => ("200 OK", "text/event-stream", body),
        Reply::Refused => (
            "400 Bad Request",
            "application/json",
            // An invalid request in the shape each vendor's client reads; Claude retries it anyway.
            r#"{"type":"error","error":{"type":"invalid_request_error","code":400,"status":"INVALID_ARGUMENT","message":"unexpected request"}}"#.to_owned(),
        ),
    };
    let response = indoc::formatdoc!(
        "
        HTTP/1.1 {status}\r
        content-type: {content_type}\r
        content-length: {}\r
        connection: close\r
        \r
        {body}",
        body.len()
    );
    stream.write_all(response.as_bytes())
}

/// The HTTP request on `stream`, which every CLI's client sends with a `content-length`.
fn read_request(stream: &TcpStream) -> Option<Request> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let mut request_line = line.split_whitespace();
    let method = request_line.next()?.to_owned();
    let path = request_line.next()?.to_owned();
    let mut headers = Vec::new();
    loop {
        line.clear();
        reader.read_line(&mut line).ok()?;
        let Some((name, value)) = line.trim_end().split_once(':') else {
            break;
        };
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
    }
    let length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .map_or(Some(0), |(_, value)| value.parse().ok())?;
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some(Request {
        method,
        path,
        headers,
        body: serde_json::from_slice(&body).ok()?,
    })
}

/// Whether `output` holds `marker` on a line of its own, as a command's own output does, and a
/// refusal that quotes the command line does not.
pub fn printed(output: &str, marker: &str) -> bool {
    output.lines().any(|line| line.trim_end() == marker)
}

/// The real `name` executable as an absolute path, since a wrapper runs it from another
/// directory: the one the variable `named_by` names, or `name` on `PATH`.
///
/// Links are kept, so a shim that dispatches on its own name, as mise's do, still runs the CLI.
pub fn real_executable(named_by: &str, name: &str) -> Result<PathBuf> {
    let named = match std::env::var_os(named_by) {
        Some(path) => PathBuf::from(path),
        None => std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
            .or_fail()?,
    };
    std::path::absolute(named).or_fail()
}

/// `text` as one shell word.
pub fn shell_quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}
