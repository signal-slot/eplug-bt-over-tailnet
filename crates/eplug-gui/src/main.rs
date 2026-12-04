//! A window to switch ePlug BT plugs. It is a client of the plug service,
//! so it works the same against `eplugd` on a Linux machine and against the
//! ESP32 on the tailnet:
//!
//!     eplug [HOST[:PORT]]
//!
//! The address may also come from EPLUG_ADDRESS; the default is
//! 127.0.0.1:35930.
//!
//! Nothing here waits in the window's thread: a command takes seconds (a
//! plug reports its state about four seconds after it is switched). One
//! worker thread keeps a session for the list, scanning and the rest; every
//! switching has a thread and a session of its own, so that two plugs are
//! switched at the same time. The window is told what came of it through
//! the event loop.

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

slint::include_modules!();

const DEFAULT_PORT: u16 = 35930;

/// Work for the worker thread.
enum Job {
    Connect(String),
    Refresh,
    Scan,
    Pair(String, String),
    Rename(String, String),
    Forget(String),
}

struct Plug {
    name: String,
    id: i32,
    device: String,
    state: String,
}

/// A session with the plug service: a line out, lines back until `ok` or
/// `error: ...`.
struct Client {
    conn: BufReader<TcpStream>,
}

impl Client {
    fn connect(address: &str) -> Result<Client, String> {
        let address = address.trim();
        if address.is_empty() {
            return Err("no address".into());
        }
        // A bare IPv6 address has colons too; it is written [addr]:port.
        let with_port = if address
            .rsplit_once(':')
            .is_some_and(|(_, p)| p.parse::<u16>().is_ok())
        {
            address.to_string()
        } else {
            format!("{address}:{DEFAULT_PORT}")
        };
        let mut last = format!("{with_port}: no such host");
        for a in with_port
            .to_socket_addrs()
            .map_err(|e| format!("{with_port}: {e}"))?
        {
            match TcpStream::connect_timeout(&a, Duration::from_secs(5)) {
                Ok(conn) => {
                    // A scan may take a minute; nothing takes longer.
                    let _ = conn.set_read_timeout(Some(Duration::from_secs(90)));
                    let _ = conn.set_nodelay(true);
                    return Ok(Client {
                        conn: BufReader::new(conn),
                    });
                }
                Err(e) => last = format!("{with_port}: {e}"),
            }
        }
        Err(last)
    }

    /// The data lines of the answer; `Err` with the service's own message,
    /// or with `connection: ...` when the session is gone.
    fn ask(&mut self, line: &str) -> Result<Vec<String>, String> {
        let lost = |e: std::io::Error| format!("connection: {e}");
        self.conn
            .get_mut()
            .write_all(format!("{line}\n").as_bytes())
            .map_err(lost)?;
        let mut data = Vec::new();
        loop {
            let mut answer = String::new();
            if self.conn.read_line(&mut answer).map_err(lost)? == 0 {
                return Err("connection: closed by the service".into());
            }
            let answer = answer.trim_end();
            if answer == "ok" {
                return Ok(data);
            }
            if let Some(e) = answer.strip_prefix("error: ") {
                return Err(e.to_string());
            }
            data.push(answer.to_string());
        }
    }

    fn list(&mut self) -> Result<Vec<Plug>, String> {
        Ok(self
            .ask("list")?
            .iter()
            .filter_map(|l| {
                let f: Vec<&str> = l.split_whitespace().collect();
                (f.len() == 4).then(|| Plug {
                    name: f[0].into(),
                    id: f[1].parse().unwrap_or(0),
                    device: f[2].into(),
                    state: f[3].into(),
                })
            })
            .collect())
    }
}

/// What the threads tell the window.
enum Update {
    Connected(bool),
    Message(String),
    Plugs(Vec<Plug>),
    Scanning(bool),
    Found(Vec<(String, i32)>),
    /// A switching is over, well or not.
    Switched(String),
}

thread_local! {
    /// The plugs being switched and what was asked of each. The window's
    /// thread alone uses it.
    static SWITCHING: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
    /// The list as the service last gave it.
    static LISTED: RefCell<Vec<Plug>> = const { RefCell::new(Vec::new()) };
}

/// Shows the list with what is being switched laid over it. The rows are
/// replaced only when they differ, and then all of them: see the Switch in
/// app.slint.
fn show_plugs(ui: &AppWindow) {
    let rows: Vec<PlugRow> = LISTED.with_borrow(|listed| {
        SWITCHING.with_borrow(|switching| {
            listed
                .iter()
                .map(|p| PlugRow {
                    name: p.name.as_str().into(),
                    id: p.id,
                    device: p.device.as_str().into(),
                    state: p.state.as_str().into(),
                    on: switching.get(&p.name).copied().unwrap_or(p.state == "on"),
                    busy: switching.contains_key(&p.name),
                })
                .collect()
        })
    });
    if ui.get_plugs().iter().ne(rows.iter().cloned()) {
        ui.set_plugs(ModelRc::new(VecModel::from(rows)));
    }
}

fn apply(ui: &AppWindow, update: Update) {
    match update {
        Update::Connected(c) => ui.set_connected(c),
        Update::Message(m) => ui.set_message(m.into()),
        Update::Scanning(s) => ui.set_scanning(s),
        Update::Plugs(plugs) => {
            LISTED.set(plugs);
            show_plugs(ui);
        }
        Update::Switched(name) => {
            SWITCHING.with_borrow_mut(|s| s.remove(&name));
            show_plugs(ui);
        }
        Update::Found(found) => {
            let rows: Vec<FoundRow> = found
                .into_iter()
                .map(|(device, rssi)| FoundRow {
                    device: device.into(),
                    rssi,
                })
                .collect();
            ui.set_found(ModelRc::new(VecModel::from(rows)));
        }
    }
}

/// Switches one plug in a session of its own.
fn switch(address: &str, name: String, on: bool, ui: slint::Weak<AppWindow>) {
    let result = Client::connect(address).and_then(|mut c| {
        c.ask(&format!("{} {name}", if on { "on" } else { "off" }))?;
        c.list()
    });
    let _ = ui.upgrade_in_event_loop(move |ui| {
        match result {
            Ok(plugs) => apply(&ui, Update::Plugs(plugs)),
            Err(e) => apply(&ui, Update::Message(e)),
        }
        apply(&ui, Update::Switched(name));
    });
}

fn worker(jobs: mpsc::Receiver<Job>, ui: slint::Weak<AppWindow>, connected_to: Arc<Mutex<String>>) {
    let tell = |update: Update| {
        let _ = ui.upgrade_in_event_loop(move |ui| apply(&ui, update));
    };
    let mut client: Option<Client> = None;
    for job in jobs {
        if let Job::Connect(address) = &job {
            client = None;
            tell(Update::Found(Vec::new()));
            match Client::connect(address) {
                Ok(c) => {
                    client = Some(c);
                    *connected_to.lock().unwrap() = address.clone();
                    tell(Update::Message(String::new()));
                }
                Err(e) => tell(Update::Message(e)),
            }
        }
        let Some(c) = client.as_mut() else {
            tell(Update::Connected(false));
            tell(Update::Plugs(Vec::new()));
            continue;
        };
        let result = match &job {
            Job::Connect(_) | Job::Refresh => Ok(()),
            Job::Rename(name, new) => c.ask(&format!("rename {name} {new}")).map(|_| ()),
            Job::Forget(name) => c.ask(&format!("forget {name}")).map(|_| ()),
            Job::Pair(device, name) => c
                .ask(&format!("pair {device} {name}"))
                .map(|_| tell(Update::Found(Vec::new()))),
            Job::Scan => {
                tell(Update::Scanning(true));
                let found = c.ask("scan 5").map(|lines| {
                    // `device product xxxx rssi n`
                    lines
                        .iter()
                        .filter_map(|l| {
                            let f: Vec<&str> = l.split_whitespace().collect();
                            Some((f.first()?.to_string(), f.get(4)?.parse().ok()?))
                        })
                        .collect::<Vec<_>>()
                });
                tell(Update::Scanning(false));
                found.map(|found| {
                    if found.is_empty() {
                        tell(Update::Message(
                            "No new plug answered. One that has a key already does not show; reset it first.".into(),
                        ));
                    }
                    tell(Update::Found(found));
                })
            }
        };
        // The list is read again after everything: it has the states.
        let listed = c.list();
        let lost = |e: &String| e.starts_with("connection: ");
        if result.as_ref().is_err_and(lost) || listed.as_ref().is_err_and(lost) {
            client = None;
            tell(Update::Connected(false));
        } else {
            tell(Update::Connected(true));
        }
        match result {
            Err(e) => tell(Update::Message(e)),
            Ok(()) if !matches!(job, Job::Refresh | Job::Scan) => {
                tell(Update::Message(String::new()))
            }
            Ok(()) => {}
        }
        match listed {
            Ok(plugs) => tell(Update::Plugs(plugs)),
            Err(e) if client.is_none() => {
                tell(Update::Message(e));
                tell(Update::Plugs(Vec::new()));
            }
            Err(_) => {}
        }
    }
}

fn main() -> Result<(), slint::PlatformError> {
    let address = std::env::args()
        .nth(1)
        .or_else(|| std::env::var("EPLUG_ADDRESS").ok())
        .unwrap_or_else(|| format!("127.0.0.1:{DEFAULT_PORT}"));
    let ui = AppWindow::new()?;
    ui.set_address(address.as_str().into());

    let (jobs, queue) = mpsc::channel();
    let connected_to = Arc::new(Mutex::new(String::new()));
    let (weak, to) = (ui.as_weak(), connected_to.clone());
    std::thread::spawn(move || worker(queue, weak, to));

    let send = jobs.clone();
    ui.on_connect(move |address: SharedString| {
        let _ = send.send(Job::Connect(address.into()));
    });
    let weak = ui.as_weak();
    ui.on_toggle(move |name: SharedString, on| {
        let name = name.to_string();
        SWITCHING.with_borrow_mut(|s| s.insert(name.clone(), on));
        if let Some(ui) = weak.upgrade() {
            ui.set_message("".into());
            show_plugs(&ui);
        }
        let (address, weak) = (connected_to.lock().unwrap().clone(), weak.clone());
        std::thread::spawn(move || switch(&address, name, on, weak));
    });
    let send = jobs.clone();
    ui.on_scan(move || {
        let _ = send.send(Job::Scan);
    });
    let send = jobs.clone();
    ui.on_pair(move |device: SharedString, name: SharedString| {
        let _ = send.send(Job::Pair(device.into(), name.trim().into()));
    });
    let send = jobs.clone();
    ui.on_rename(move |name: SharedString, new: SharedString| {
        let _ = send.send(Job::Rename(name.into(), new.trim().into()));
    });
    let send = jobs.clone();
    ui.on_forget(move |name: SharedString| {
        let _ = send.send(Job::Forget(name.into()));
    });

    // The states change at the plugs' own buttons too.
    let (send, weak) = (jobs.clone(), ui.as_weak());
    let refresh = slint::Timer::default();
    refresh.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(3),
        move || {
            let busy = weak.upgrade().is_none_or(|ui| {
                use slint::Model;
                ui.get_scanning() || !ui.get_connected() || ui.get_plugs().iter().any(|p| p.busy)
            });
            if !busy {
                let _ = send.send(Job::Refresh);
            }
        },
    );

    let _ = jobs.send(Job::Connect(address));
    ui.run()
}
