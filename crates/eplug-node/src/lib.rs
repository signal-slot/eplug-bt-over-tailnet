//! What a controller of ePlug BT plugs does, whatever its radio: the ESP32
//! firmware and `eplugd` on Linux both run this over their own [`Radio`]
//! and [`Store`].
//!
//! There is one mesh key and a list of provisioned plugs, both stored.
//! Every operation is advertising a command for a while and waiting for
//! what the plug advertises back. [`Plugs::receive`] must run on a thread
//! of its own: it reads those advertisements all the time, so a state
//! changed at the plug's own button is known too.

use eplug_core::{format_device, parse_command, Command, Plug, Registry, HELP};
use fastcon::{DeviceId, Key, Message};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub mod mcp;

/// Bluetooth LE as the plugs need it: one non-connectable advertisement at
/// a time, and the advertisements of others.
pub trait Radio: Send + Sync {
    /// Advertises `data` (whole advertising data, at most 31 bytes) until
    /// [`Radio::stop_advertising`] or the next call.
    fn advertise(&self, data: &[u8]) -> Result<()>;
    fn stop_advertising(&self);
    /// The next advertisement heard, or `None` after `timeout`. Those
    /// without Fastcon data may be left out.
    fn receive(&self, timeout: Duration) -> Option<Received>;
}

pub struct Received {
    pub rssi: i8,
    /// The advertising data, as length-type-value fields.
    pub data: Vec<u8>,
}

/// Where the key and the list are kept.
pub trait Store: Send + Sync {
    fn get(&self, key: &str) -> Option<String>;
    fn set(&self, key: &str, value: &str) -> Result<()>;
}

/// How long a command to switch a plug is advertised. The plug was seen to
/// repeat a command within a tenth of a second.
const ADVERTISE: Duration = Duration::from_millis(1000);
/// How long a plug's report is waited for; it comes after about four seconds.
const REPORT_WAIT: Duration = Duration::from_secs(7);

const K_KEY: &str = "plug_key";
const K_PLUGS: &str = "plugs";

/// A plug without a key that answered a scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub device: DeviceId,
    pub product: u16,
    pub rssi: i8,
}

struct Inner {
    key: Key,
    registry: Registry,
    /// The last state each plug reported, by id.
    states: Vec<(u8, bool, Instant)>,
    /// Acknowledged provisioning commands, by id.
    acks: Vec<(u8, Instant)>,
    found: Vec<Found>,
    sequence: u8,
}

pub struct Plugs {
    radio: Box<dyn Radio>,
    store: Box<dyn Store>,
    inner: Mutex<Inner>,
    /// Held for a whole operation: the radio advertises one thing at a time.
    operation: Mutex<()>,
}

pub type Result<T> = std::result::Result<T, String>;

impl Plugs {
    /// `random` fills a buffer with random bytes (the key, the first
    /// sequence number).
    pub fn new(
        radio: Box<dyn Radio>,
        store: Box<dyn Store>,
        random: &dyn Fn(&mut [u8]),
    ) -> Result<Plugs> {
        let key = match store.get(K_KEY).as_deref().and_then(eplug_core::parse_key) {
            Some(k) => k,
            None => {
                // No zero byte: such a key is sent with another marker.
                let mut k = [0u8; 4];
                while k.contains(&0) {
                    random(&mut k);
                }
                store.set(K_KEY, &format!("{:08x}", u32::from_be_bytes(k)))?;
                k
            }
        };
        let registry = Registry::parse(&store.get(K_PLUGS).unwrap_or_default());
        let mut sequence = [0u8; 1];
        random(&mut sequence);
        Ok(Plugs {
            radio,
            store,
            inner: Mutex::new(Inner {
                key,
                registry,
                states: Vec::new(),
                acks: Vec::new(),
                found: Vec::new(),
                sequence: sequence[0],
            }),
            operation: Mutex::new(()),
        })
    }

    /// Reads what the plugs advertise; never returns.
    pub fn receive(&self) -> ! {
        loop {
            if let Some(r) = self.radio.receive(Duration::from_secs(1)) {
                self.heard(&r);
            }
        }
    }

    fn heard(&self, r: &Received) {
        let Some(data) = fastcon::manufacturer_data(&r.data) else {
            return;
        };
        let mut inner = self.inner.lock().unwrap();
        let key = inner.key;
        let now = Instant::now();
        match fastcon::parse(data, Some(&key)).or_else(|| fastcon::parse(data, None)) {
            Some(Message::Status { light_id, on }) => {
                inner.states.retain(|s| s.0 != light_id);
                inner.states.push((light_id, on, now));
            }
            Some(Message::ProvisionAck { light_id }) => {
                inner.acks.retain(|a| a.0 != light_id);
                inner.acks.push((light_id, now));
            }
            Some(Message::Identity { device, product }) => {
                inner.found.retain(|f| f.device != device);
                inner.found.push(Found {
                    device,
                    product,
                    rssi: r.rssi,
                });
            }
            Some(Message::Repeated(_)) | None => {}
        }
    }

    fn next_sequence(&self) -> u8 {
        let mut inner = self.inner.lock().unwrap();
        inner.sequence = inner.sequence.wrapping_add(1);
        inner.sequence
    }

    fn key(&self) -> Key {
        self.inner.lock().unwrap().key
    }

    /// The plugs and the state each last reported.
    pub fn list(&self) -> Vec<(Plug, Option<bool>)> {
        let inner = self.inner.lock().unwrap();
        inner
            .registry
            .plugs()
            .iter()
            .map(|p| {
                (
                    p.clone(),
                    inner.states.iter().find(|s| s.0 == p.light_id).map(|s| s.1),
                )
            })
            .collect()
    }

    /// One line for a status display.
    pub fn describe(&self) -> String {
        let list = self.list();
        if list.is_empty() {
            return "none provisioned".into();
        }
        let entries: Vec<String> = list
            .iter()
            .map(|(p, s)| format!("{} ({})", p.name, s.map_or("state unknown", state)))
            .collect();
        entries.join(", ")
    }

    /// Looks for plugs that have no key yet.
    pub fn scan(&self, duration: Duration) -> Result<Vec<Found>> {
        let _op = self.operation.lock().unwrap();
        self.inner.lock().unwrap().found.clear();
        let end = Instant::now() + duration;
        let r: Result<()> = (|| {
            while Instant::now() < end {
                self.radio
                    .advertise(&fastcon::advertisement(&fastcon::scan(
                        self.next_sequence(),
                    )))?;
                std::thread::sleep(Duration::from_millis(500));
            }
            Ok(())
        })();
        self.radio.stop_advertising();
        r.map(|()| self.inner.lock().unwrap().found.clone())
    }

    /// Gives a plug the key and an id, and puts it on the list once the plug
    /// has acknowledged.
    pub fn pair(&self, device: &DeviceId, name: &str) -> Result<Plug> {
        let _op = self.operation.lock().unwrap();
        let plug = self
            .inner
            .lock()
            .unwrap()
            .registry
            .entry_for(device, name)?;
        let key = self.key();
        let start = Instant::now();
        let r: Result<bool> = (|| {
            while start.elapsed() < Duration::from_secs(10) {
                let rf = fastcon::provision(device, plug.light_id, 1, &key, self.next_sequence());
                self.radio.advertise(&fastcon::advertisement(&rf))?;
                std::thread::sleep(Duration::from_millis(300));
                let inner = self.inner.lock().unwrap();
                if inner
                    .acks
                    .iter()
                    .any(|a| a.0 == plug.light_id && a.1 > start)
                {
                    return Ok(true);
                }
            }
            Ok(false)
        })();
        self.radio.stop_advertising();
        if !r? {
            return Err(
                "the plug did not answer; it must be near, powered and without a key \
                        (reset it if it was used with another controller)"
                    .into(),
            );
        }
        let stored = {
            let mut inner = self.inner.lock().unwrap();
            inner.registry.insert(plug.clone());
            inner.registry.format()
        };
        self.store.set(K_PLUGS, &stored)?;
        Ok(plug)
    }

    /// Takes over a plug that another controller gave an id and a key. The
    /// mesh has one key, so this works while no other plug is listed, or
    /// for a plug with the same key.
    pub fn adopt(&self, device: &DeviceId, name: &str, light_id: u8, key: &Key) -> Result<Plug> {
        let _op = self.operation.lock().unwrap();
        let (plug, stored) = {
            let mut inner = self.inner.lock().unwrap();
            let others = inner.registry.plugs().iter().any(|p| p.device != *device);
            if others && inner.key != *key {
                return Err("the listed plugs have another key; a mesh has one".into());
            }
            let plug = inner.registry.entry_with_id(device, name, light_id)?;
            inner.key = *key;
            inner.registry.insert(plug.clone());
            (plug, inner.registry.format())
        };
        self.store
            .set(K_KEY, &format!("{:08x}", u32::from_be_bytes(*key)))?;
        self.store.set(K_PLUGS, &stored)?;
        Ok(plug)
    }

    /// Switches a plug and returns the state it then reports.
    ///
    /// The radio is taken only while the command is advertised: the wait
    /// for the plug's report, about four seconds, is not in the way of a
    /// command for another plug.
    pub fn set(&self, who: &str, on: bool) -> Result<(Plug, bool)> {
        self.command(who, Some(on), 2)
    }

    /// Asks a plug for its state, switching nothing.
    pub fn query(&self, who: &str) -> Result<(Plug, bool)> {
        self.command(who, None, 2)
    }

    /// Asks the plugs that have not reported since this controller started
    /// for their state, each once: a plug reports by itself only at
    /// power-up and after a command. One that does not answer stays unknown.
    pub fn refresh(&self) {
        for (plug, state) in self.list() {
            if state.is_none() {
                let _ = self.command(&plug.name, None, 1);
            }
        }
    }

    /// Sends a plug the command for `on`, or the question for its state,
    /// up to `tries` times, and returns the state it reports.
    fn command(&self, who: &str, on: Option<bool>, tries: u32) -> Result<(Plug, bool)> {
        let plug = self
            .inner
            .lock()
            .unwrap()
            .registry
            .find(who)
            .cloned()
            .ok_or_else(|| format!("no plug {who}"))?;
        let key = self.key();
        let reported_since = |start: Instant| {
            let inner = self.inner.lock().unwrap();
            inner
                .states
                .iter()
                .find(|s| s.0 == plug.light_id && s.2 > start)
                .map(|s| s.1)
        };
        // A command the plug missed is sent again.
        for _ in 0..tries {
            let start = {
                let _op = self.operation.lock().unwrap();
                let start = Instant::now();
                let sequence = self.next_sequence();
                let rf = match on {
                    Some(on) => fastcon::power(plug.light_id, on, &key, sequence),
                    None => fastcon::query(plug.light_id, &key, sequence),
                };
                let sent = self.radio.advertise(&fastcon::advertisement(&rf));
                if sent.is_ok() {
                    std::thread::sleep(ADVERTISE);
                }
                self.radio.stop_advertising();
                sent?;
                start
            };
            while start.elapsed() < REPORT_WAIT {
                if let Some(state) = reported_since(start) {
                    return Ok((plug, state));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        Err(format!(
            "{} did not report its state; is it near and powered?",
            plug.name
        ))
    }

    pub fn rename(&self, who: &str, name: &str) -> Result<()> {
        self.change(|r| r.rename(who, name))
    }

    /// Drops a plug from the list. The plug keeps the key: it has to be
    /// reset by hand before it can be provisioned again.
    pub fn forget(&self, who: &str) -> Result<()> {
        self.change(|r| {
            r.remove(who)
                .map(|_| ())
                .ok_or_else(|| format!("no plug {who}"))
        })
    }

    fn change(&self, f: impl FnOnce(&mut Registry) -> Result<()>) -> Result<()> {
        let stored = {
            let mut inner = self.inner.lock().unwrap();
            f(&mut inner.registry)?;
            inner.registry.format()
        };
        self.store.set(K_PLUGS, &stored)
    }
}

fn state(on: bool) -> &'static str {
    if on {
        "on"
    } else {
        "off"
    }
}

/// The TCP service's answer to one line, with its line ends; `None` ends
/// the session.
///
/// An answer is zero or more lines of data and then one line that is `ok`
/// or starts with `error:`, so that a program knows where it ends. An empty
/// line gets no answer.
pub fn answer(line: &str, plugs: &Plugs) -> Option<String> {
    let command = match parse_command(line) {
        Ok(Some(c)) => c,
        Ok(None) => return Some(String::new()),
        Err(e) => return Some(format!("error: {e}\n")),
    };
    let lines = |v: Vec<String>| v.join("\n");
    let result = match command {
        Command::Quit => return None,
        Command::Help => Ok(HELP.to_string()),
        Command::List => Ok(lines(
            plugs
                .list()
                .iter()
                .map(|(p, s)| {
                    format!(
                        "{} {} {} {}",
                        p.name,
                        p.light_id,
                        format_device(&p.device),
                        s.map_or("unknown", state)
                    )
                })
                .collect(),
        )),
        Command::Scan(seconds) => plugs
            .scan(Duration::from_secs(seconds.into()))
            .map(|found| {
                lines(
                    found
                        .iter()
                        .map(|f| {
                            format!(
                                "{} product {:04x} rssi {}",
                                format_device(&f.device),
                                f.product,
                                f.rssi
                            )
                        })
                        .collect(),
                )
            }),
        Command::Pair { device, name } => plugs
            .pair(&device, &name)
            .map(|p| format!("{} {} {}", p.name, p.light_id, format_device(&p.device))),
        Command::Adopt {
            device,
            name,
            light_id,
            key,
        } => plugs
            .adopt(&device, &name, light_id, &key)
            .map(|p| format!("{} {} {}", p.name, p.light_id, format_device(&p.device))),
        Command::Status(who) => plugs
            .query(&who)
            .map(|(p, reported)| format!("{} {}", p.name, state(reported))),
        Command::Power { who, on } => match plugs.set(&who, on) {
            Ok((p, reported)) if reported == on => Ok(format!("{} {}", p.name, state(reported))),
            Ok((p, reported)) => Err(format!("{} stays {}", p.name, state(reported))),
            Err(e) => Err(e),
        },
        Command::Rename { who, name } => plugs.rename(&who, &name).map(|()| String::new()),
        Command::Forget(who) => plugs.forget(&who).map(|()| String::new()),
    };
    Some(match result {
        Ok(data) if data.is_empty() => "ok\n".into(),
        Ok(data) => format!("{data}\nok\n"),
        Err(e) => format!("error: {e}\n"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};
    use std::sync::Arc;

    /// A radio with one simulated plug in range, which behaves as the real
    /// one was seen to.
    #[derive(Default)]
    struct Air {
        heard: Mutex<VecDeque<(Instant, Vec<u8>)>>,
        plug: Mutex<SimPlug>,
        /// How long after a command the plug reports its state.
        report_delay: Mutex<Option<Duration>>,
    }

    #[derive(Default)]
    struct SimPlug {
        key: Option<Key>,
        light_id: u8,
        on: bool,
        last_sequence: Option<u8>,
        sequence: u8,
    }

    const DEVICE: DeviceId = [0xa8, 0xdd, 0xec, 0x18, 0x0e, 0xa3];

    fn field(mfg: &[u8]) -> Vec<u8> {
        let mut ad = vec![mfg.len() as u8 + 3, 0xff, 0xf0, 0xff];
        ad.extend_from_slice(mfg);
        ad
    }

    #[derive(Clone)]
    struct SimRadio(Arc<Air>);

    impl Radio for SimRadio {
        fn advertise(&self, data: &[u8]) -> Result<()> {
            // Flags first, or the plug does not listen.
            assert_eq!(data[..3], [0x02, 0x01, 0x02]);
            let rf = fastcon::manufacturer_data(data).unwrap();
            let body = fastcon::decode_rf(rf).unwrap();
            let mut plug = self.0.plug.lock().unwrap();
            let key = plug.key;
            let b = fastcon::decode_body(&body, key.as_ref());
            let mut heard = self.0.heard.lock().unwrap();
            match (b.kind, key) {
                (fastcon::TYPE_SCAN, None) => {
                    let mut id = vec![0x4e, 0, 0, 0];
                    id.extend_from_slice(&DEVICE);
                    id.extend_from_slice(&[0x44, 0xb0]);
                    id.extend_from_slice(&fastcon::DEFAULT_KEY);
                    heard.push_back((Instant::now(), field(&id)));
                }
                (fastcon::TYPE_PROVISION, None) if b.checksum_ok && b.data[..6] == DEVICE => {
                    let new: Key = b.data[8..12].try_into().unwrap();
                    plug.key = Some(new);
                    plug.light_id = b.data[6];
                    let ack = fastcon::encode_body(
                        fastcon::TYPE_PROVISION_ACK,
                        0,
                        false,
                        1,
                        Some(&new),
                        &[0xb4, plug.light_id, 0, 0, 1, 1, 0x0e, 0x18],
                    );
                    heard.push_back((Instant::now(), field(&ack)));
                }
                (fastcon::TYPE_CONTROL, Some(key))
                    if b.checksum_ok && b.data[0] == 0x32 && b.data[1] == plug.light_id =>
                {
                    if plug.last_sequence == Some(b.sequence) {
                        return Ok(());
                    }
                    plug.last_sequence = Some(b.sequence);
                    if b.data[2] & 1 != 0 {
                        plug.on = b.data[3] & 1 != 0;
                    }
                    plug.sequence += 1;
                    let status = fastcon::encode_body(
                        fastcon::TYPE_STATUS,
                        0,
                        true,
                        plug.sequence,
                        Some(&key),
                        &[plug.light_id, 0x00, 0x20, 0x01, plug.on as u8],
                    );
                    let mut mfg = vec![0xa5, 0x5a];
                    mfg.extend_from_slice(&status);
                    let delay = self.0.report_delay.lock().unwrap().unwrap_or_default();
                    heard.push_back((Instant::now() + delay, field(&mfg)));
                }
                _ => {}
            }
            Ok(())
        }

        fn stop_advertising(&self) {}

        fn receive(&self, timeout: Duration) -> Option<Received> {
            let data = {
                let mut heard = self.0.heard.lock().unwrap();
                let due = heard.iter().position(|(at, _)| *at <= Instant::now());
                due.and_then(|i| heard.remove(i)).map(|(_, data)| data)
            };
            if data.is_none() {
                std::thread::sleep(timeout.min(Duration::from_millis(10)));
            }
            data.map(|data| Received { rssi: -50, data })
        }
    }

    #[derive(Clone, Default)]
    struct Memory(Arc<Mutex<HashMap<String, String>>>);

    impl Store for Memory {
        fn get(&self, key: &str) -> Option<String> {
            self.0.lock().unwrap().get(key).cloned()
        }
        fn set(&self, key: &str, value: &str) -> Result<()> {
            self.0.lock().unwrap().insert(key.into(), value.into());
            Ok(())
        }
    }

    fn controller(air: &Arc<Air>, memory: &Memory) -> Arc<Plugs> {
        let random = |b: &mut [u8]| {
            b.iter_mut()
                .enumerate()
                .for_each(|(i, b)| *b = 0x11 * (i as u8 + 1))
        };
        let plugs = Arc::new(
            Plugs::new(
                Box::new(SimRadio(air.clone())),
                Box::new(memory.clone()),
                &random,
            )
            .unwrap(),
        );
        let p = plugs.clone();
        std::thread::spawn(move || p.receive());
        plugs
    }

    #[test]
    fn the_plugs_as_an_mcp_server() {
        use serde_json::{json, Value};
        let (air, memory) = (Arc::new(Air::default()), Memory::default());
        *air.plug.lock().unwrap() = SimPlug {
            key: Some([0x11, 0x22, 0x33, 0x44]),
            light_id: 1,
            ..Default::default()
        };
        let plugs = controller(&air, &memory);
        answer("adopt a8ddec180ea3 desk 1 11223344", &plugs).unwrap();
        let ask = |path: &str, method: &str, params: Value| -> Value {
            let body = json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params});
            let (status, text) = mcp::respond("POST", path, body.to_string().as_bytes(), &plugs);
            assert_eq!(status, 200);
            let reply: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(reply["id"], 7);
            reply["result"].clone()
        };
        let call = |path: &str, name: &str, args: Value| -> (String, bool) {
            let r = ask(path, "tools/call", json!({"name": name, "arguments": args}));
            (
                r["content"][0]["text"].as_str().unwrap().to_string(),
                r["isError"].as_bool().unwrap(),
            )
        };
        let names = |path: &str| -> Vec<String> {
            ask(path, "tools/list", json!({}))["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect()
        };

        let hello = ask(
            "/mcp",
            "initialize",
            json!({"protocolVersion": "2025-06-18"}),
        );
        assert_eq!(hello["protocolVersion"], "2025-06-18");
        assert_eq!(names("/mcp")[0], "list_plugs");
        // One plug's address offers that plug alone, and takes no name.
        assert_eq!(
            names("/mcp/desk"),
            ["power_status", "power_on", "power_off", "power_cycle"]
        );
        // The state is asked for, not remembered: nothing was switched yet.
        assert_eq!(
            call("/mcp", "list_plugs", json!({})),
            ("desk unknown".into(), false)
        );
        assert_eq!(
            call("/mcp/desk", "power_status", json!({})),
            ("off".into(), false)
        );
        assert_eq!(
            call("/mcp/desk", "power_on", json!({})),
            ("on".into(), false)
        );
        assert!(air.plug.lock().unwrap().on);
        assert_eq!(
            call("/mcp", "list_plugs", json!({})),
            ("desk on".into(), false)
        );
        assert_eq!(
            call("/mcp", "power_off", json!({"plug": "desk"})),
            ("off".into(), false)
        );
        assert!(!air.plug.lock().unwrap().on);
        let (said, failed) = call("/mcp/desk", "power_cycle", json!({"off_ms": 10}));
        assert!(!failed, "{said}");
        assert!(air.plug.lock().unwrap().on);
        assert!(call("/mcp", "power_on", json!({})).1);
        assert!(call("/mcp/other", "power_on", json!({})).1);
        assert!(call("/mcp/desk", "list_plugs", json!({})).1);

        // A notification has no answer; other paths and methods are refused.
        let note = br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        assert_eq!(
            mcp::respond("POST", "/mcp", note, &plugs),
            (202, String::new())
        );
        assert_eq!(mcp::respond("GET", "/mcp", b"", &plugs).0, 405);
        assert_eq!(mcp::respond("POST", "/other", b"{}", &plugs).0, 404);

        // Over a connection: the request in pieces, the answer with its length.
        struct Pipe(Vec<u8>, usize, Vec<u8>);
        impl mcp::Conn for Pipe {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = buf.len().min(7).min(self.0.len() - self.1);
                buf[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
                self.1 += n;
                Ok(n)
            }
            fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
                self.2.extend_from_slice(data);
                Ok(())
            }
        }
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let request = format!(
            "POST /mcp HTTP/1.1\r\nHost: eplug\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut pipe = Pipe(request.into_bytes(), 0, Vec::new());
        mcp::serve(&mut pipe, &plugs);
        let said = String::from_utf8(pipe.2).unwrap();
        assert!(said.starts_with("HTTP/1.1 200 OK\r\n"), "{said}");
        assert!(
            said.ends_with(r#"{"id":1,"jsonrpc":"2.0","result":{}}"#),
            "{said}"
        );
    }

    #[test]
    fn a_session_from_scan_to_switching() {
        let (air, memory) = (Arc::new(Air::default()), Memory::default());
        let plugs = controller(&air, &memory);
        let say = |line: &str| answer(line, &plugs).unwrap();

        assert_eq!(say(""), "");
        assert_eq!(say("list"), "ok\n");
        assert_eq!(say("scan 1"), "a8ddec180ea3 product b044 rssi -50\nok\n");
        assert_eq!(say("on desk"), "error: no plug desk\n");
        assert_eq!(say("pair a8ddec180ea3 desk"), "desk 1 a8ddec180ea3\nok\n");
        assert_eq!(say("list"), "desk 1 a8ddec180ea3 unknown\nok\n");
        assert_eq!(say("on desk"), "desk on\nok\n");
        assert!(air.plug.lock().unwrap().on);
        assert_eq!(say("off 1"), "desk off\nok\n");
        assert!(!air.plug.lock().unwrap().on);
        assert_eq!(say("status desk"), "desk off\nok\n");
        assert!(!air.plug.lock().unwrap().on);
        assert_eq!(say("rename desk lamp"), "ok\n");
        assert_eq!(say("list"), "lamp 1 a8ddec180ea3 off\nok\n");
        assert!(say("bogus").starts_with("error: "));
        assert_eq!(answer("quit", &plugs), None);

        // The key and the list are stored: another controller on the same
        // store switches the plug without provisioning it again.
        assert_eq!(memory.get(K_KEY).as_deref(), Some("11223344"));
        let again = controller(&air, &memory);
        assert_eq!(answer("on lamp", &again).unwrap(), "lamp on\nok\n");
    }

    #[test]
    fn commands_for_two_plugs_wait_for_their_reports_together() {
        let (air, memory) = (Arc::new(Air::default()), Memory::default());
        air.report_delay
            .lock()
            .unwrap()
            .replace(Duration::from_secs(3));
        *air.plug.lock().unwrap() = SimPlug {
            key: Some([0x11, 0x22, 0x33, 0x44]),
            light_id: 1,
            ..Default::default()
        };
        let plugs = controller(&air, &memory);
        assert_eq!(
            answer("adopt a8ddec180ea3 desk 1 11223344", &plugs).unwrap(),
            "desk 1 a8ddec180ea3\nok\n"
        );
        let start = Instant::now();
        let other = plugs.clone();
        // No plug has id 2: this command waits for a report in vain, twice.
        let lost = std::thread::spawn(move || {
            other
                .adopt(&[2; 6], "gone", 2, &[0x11, 0x22, 0x33, 0x44])
                .unwrap();
            other.set("gone", true)
        });
        std::thread::sleep(Duration::from_millis(1200));
        assert!(plugs.set("desk", true).unwrap().1);
        // One second of advertising after the other's, then the report.
        assert!(
            start.elapsed() < Duration::from_secs(7),
            "took {:?}",
            start.elapsed()
        );
        assert!(lost.join().unwrap().is_err());
    }

    #[test]
    fn a_plug_with_a_key_does_not_show_in_a_scan_and_can_be_adopted() {
        let (air, memory) = (Arc::new(Air::default()), Memory::default());
        *air.plug.lock().unwrap() = SimPlug {
            key: Some([0x3a, 0x5c, 0x7e, 0x91]),
            light_id: 3,
            ..Default::default()
        };
        let plugs = controller(&air, &memory);
        let say = |line: &str| answer(line, &plugs).unwrap();
        assert_eq!(say("scan 1"), "ok\n");
        assert!(say("pair a8ddec180ea3 desk").starts_with("error: the plug did not answer"));
        assert_eq!(say("list"), "ok\n");
        assert_eq!(
            say("adopt a8ddec180ea3 desk 3 3a5c7e91"),
            "desk 3 a8ddec180ea3\nok\n"
        );
        assert_eq!(say("on desk"), "desk on\nok\n");
    }
}
