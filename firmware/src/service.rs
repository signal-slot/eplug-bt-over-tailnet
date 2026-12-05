//! The TCP service on the tailnet: one command per line (see
//! `eplug_core::HELP`), answered with lines of data and then `ok`, or with
//! a line that starts with `error:` (`eplug_node::answer`).
//!
//!     $ echo on desk | nc -N eplug 35930
//!     desk on
//!     ok
//!
//! One client is served at a time; the next one waits its turn.

use eplug_node::{answer, Plugs};
use log::info;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tailnet::netstack::TcpStream;
use tailnet::node::Node;

/// A client that says nothing for this long is dropped, so that it does not
/// keep the others out.
const IDLE: Duration = Duration::from_secs(120);

pub fn run(node: Node, plugs: Arc<Plugs>, port: u16) {
    let listener = node.listen(port);
    info!("service: listening on tailnet port {port}");
    loop {
        if let Some(conn) = listener.accept(Duration::from_secs(1)) {
            serve(&conn, &plugs);
            conn.close();
        }
    }
}

fn serve(conn: &TcpStream, plugs: &Plugs) {
    let mut line = Vec::new();
    let mut buf = [0u8; 128];
    let mut last = Instant::now();
    loop {
        let n = match conn.read(&mut buf, Duration::from_millis(500)) {
            Ok(0) => return,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                if last.elapsed() > IDLE {
                    return;
                }
                continue;
            }
            Err(_) => return,
        };
        last = Instant::now();
        for &b in &buf[..n] {
            if b != b'\n' {
                if line.len() < 128 {
                    line.push(b);
                }
                continue;
            }
            let text = String::from_utf8_lossy(&line).into_owned();
            line.clear();
            let Some(answer) = answer(&text, plugs) else {
                return;
            };
            if !answer.is_empty() && conn.write_all(answer.as_bytes()).is_err() {
                return;
            }
        }
    }
}

/// The plugs as an MCP server on the tailnet, at `http://HOST/mcp` (all of
/// them) and `/mcp/NAME` (one plug): see `eplug_node::mcp`. One request per
/// connection, one connection at a time.
pub fn run_mcp(node: Node, plugs: Arc<Plugs>, port: u16) {
    let listener = node.listen(port);
    info!("service: MCP on tailnet port {port}");
    // The plugs say their state only at power-up and after a command.
    plugs.refresh();
    info!("service: plugs: {}", plugs.describe());
    loop {
        if let Some(conn) = listener.accept(Duration::from_secs(1)) {
            eplug_node::mcp::serve(&mut Http(&conn), &plugs);
            conn.close();
        }
    }
}

struct Http<'a>(&'a TcpStream);

impl eplug_node::mcp::Conn for Http<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf, Duration::from_secs(10))
    }
    fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.0.write_all(data)
    }
}
