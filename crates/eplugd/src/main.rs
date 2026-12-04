//! eplugd: the plug service of eplug-bt-over-tailnet on a Linux machine,
//! with the machine's own Bluetooth adapter as the radio. It speaks the
//! same lines on its TCP port as the ESP32 firmware does on the tailnet.
//!
//!     sudo eplugd [--listen ADDRESS:PORT] [--mcp ADDRESS:PORT] [--state FILE] [--hci N]
//!
//! It needs CAP_NET_ADMIN for the Bluetooth management socket. By default
//! it listens on 127.0.0.1:35930; give the machine's tailnet address to
//! serve the tailnet.

mod mgmt;

use eplug_node::{answer, Plugs, Store};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const USAGE: &str =
    "usage: eplugd [--listen ADDRESS:PORT] [--mcp ADDRESS:PORT] [--state FILE] [--hci N]";

/// The key and the list of plugs in a file of `name=value` lines, readable
/// by its owner only: the key switches the plugs.
struct FileStore {
    path: PathBuf,
    values: Mutex<BTreeMap<String, String>>,
}

impl FileStore {
    fn open(path: PathBuf) -> std::io::Result<FileStore> {
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        let values = text
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Ok(FileStore {
            path,
            values: Mutex::new(values),
        })
    }
}

impl Store for FileStore {
    fn get(&self, key: &str) -> Option<String> {
        self.values.lock().unwrap().get(key).cloned()
    }

    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        use std::os::unix::fs::OpenOptionsExt;
        let mut values = self.values.lock().unwrap();
        values.insert(key.into(), value.into());
        let text: String = values.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
        // Written beside and renamed, so that a crash leaves the old file.
        let tmp = self.path.with_extension("tmp");
        let write = || -> std::io::Result<()> {
            if let Some(dir) = self.path.parent().filter(|d| !d.as_os_str().is_empty()) {
                std::fs::create_dir_all(dir)?;
            }
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(text.as_bytes())?;
            f.sync_all()?;
            std::fs::rename(&tmp, &self.path)
        };
        write().map_err(|e| format!("{}: {e}", self.path.display()))
    }
}

fn random(buf: &mut [u8]) {
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(buf))
        .expect("/dev/urandom");
}

fn serve(conn: TcpStream, plugs: &Plugs) {
    let Ok(mut out) = conn.try_clone() else {
        return;
    };
    for line in BufReader::new(conn).lines() {
        let Ok(line) = line else {
            return;
        };
        match answer(&line, plugs) {
            Some(text) => {
                if out.write_all(text.as_bytes()).is_err() {
                    return;
                }
            }
            None => return,
        }
    }
}

struct Http(TcpStream);

impl eplug_node::mcp::Conn for Http {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        Read::read(&mut self.0, buf)
    }
    fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
        Write::write_all(&mut self.0, data)
    }
}

fn main() {
    let mut listen = "127.0.0.1:35930".to_string();
    let mut mcp = None;
    let mut state = PathBuf::from("/var/lib/eplugd/state");
    let mut hci = 0u16;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next().unwrap_or_else(|| {
                eprintln!("{USAGE}");
                std::process::exit(2)
            })
        };
        match arg.as_str() {
            "--listen" => listen = value(),
            "--mcp" => mcp = Some(value()),
            "--state" => state = value().into(),
            "--hci" => {
                hci = value().parse().unwrap_or_else(|_| {
                    eprintln!("{USAGE}");
                    std::process::exit(2)
                })
            }
            _ => {
                eprintln!("{USAGE}");
                std::process::exit(2);
            }
        }
    }
    let fail = |what: &str, e: &dyn std::fmt::Display| -> ! {
        eprintln!("eplugd: {what}: {e}");
        std::process::exit(1)
    };
    let store =
        FileStore::open(state.clone()).unwrap_or_else(|e| fail(&state.display().to_string(), &e));
    let radio = mgmt::Mgmt::open(hci).unwrap_or_else(|e| fail("Bluetooth", &e));
    let plugs = Arc::new(
        Plugs::new(Box::new(radio), Box::new(store), &random).unwrap_or_else(|e| fail("plugs", &e)),
    );
    let receiver = plugs.clone();
    std::thread::spawn(move || receiver.receive());
    // The plugs say their state only at power-up and after a command.
    let asker = plugs.clone();
    std::thread::spawn(move || asker.refresh());
    if let Some(address) = mcp {
        // The plugs as an MCP server, at http://ADDRESS:PORT/mcp (all of
        // them) and /mcp/NAME (one plug): see `eplug_node::mcp`.
        let listener = TcpListener::bind(&address).unwrap_or_else(|e| fail(&address, &e));
        eprintln!("eplugd: MCP on http://{address}/mcp");
        let plugs = plugs.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let plugs = plugs.clone();
                std::thread::spawn(move || {
                    let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
                    eplug_node::mcp::serve(&mut Http(conn), &plugs);
                });
            }
        });
    }
    let listener = TcpListener::bind(&listen).unwrap_or_else(|e| fail(&listen, &e));
    eprintln!("eplugd: listening on {listen}; plugs: {}", plugs.describe());
    for conn in listener.incoming().flatten() {
        let plugs = plugs.clone();
        std::thread::spawn(move || serve(conn, &plugs));
    }
}
