//! The radio on Linux: the kernel's Bluetooth management socket.
//!
//! Advertising goes through it because BlueZ's D-Bus API puts the Flags
//! field after the manufacturer data, and the plugs want it first: here the
//! advertising data is handed over as bytes. Receiving goes through it too
//! (discovery and its Device Found events), so nothing else is needed, but
//! the process must have CAP_NET_ADMIN.
//!
//! bluetoothd may run next to this: an advertising instance of our own is
//! used, and discovery is shared.

use eplug_node::{Radio, Received};
use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const BTPROTO_HCI: i32 = 1;
const HCI_DEV_NONE: u16 = 0xffff;
const HCI_CHANNEL_CONTROL: u16 = 3;

const OP_START_DISCOVERY: u16 = 0x0023;
const OP_REMOVE_ADVERTISING: u16 = 0x003f;
const OP_ADD_EXT_ADV_PARAMS: u16 = 0x0054;
const OP_ADD_EXT_ADV_DATA: u16 = 0x0055;
const EV_COMMAND_COMPLETE: u16 = 0x0001;
const EV_COMMAND_STATUS: u16 = 0x0002;
const EV_DEVICE_FOUND: u16 = 0x0012;
const EV_DISCOVERING: u16 = 0x0013;

/// LE public and LE random addresses.
const DISCOVER_LE: u8 = 0x06;
/// "The intervals are given" in Add Extended Advertising Parameters.
const PARAM_INTERVALS: u32 = 1 << 14;
/// Our advertising instance; bluetoothd counts its own up from 1.
const INSTANCE: u8 = 7;
/// Heard advertisements kept for a reader that is behind.
const QUEUE: usize = 64;

#[repr(C)]
struct SockaddrHci {
    family: u16,
    dev: u16,
    channel: u16,
}

#[derive(Default)]
struct Shared {
    /// The answer to the command in flight: its opcode and status.
    answer: Mutex<Option<(u16, u8)>>,
    answered: Condvar,
    heard: Mutex<VecDeque<Received>>,
    arrived: Condvar,
}

pub struct Mgmt {
    fd: Arc<OwnedFd>,
    index: u16,
    shared: Arc<Shared>,
    /// One command at a time.
    command: Mutex<()>,
    advertising: Mutex<bool>,
}

fn send(fd: &OwnedFd, index: u16, opcode: u16, params: &[u8]) -> io::Result<()> {
    let mut packet = Vec::with_capacity(6 + params.len());
    packet.extend_from_slice(&opcode.to_le_bytes());
    packet.extend_from_slice(&index.to_le_bytes());
    packet.extend_from_slice(&(params.len() as u16).to_le_bytes());
    packet.extend_from_slice(params);
    let n = unsafe { libc::write(fd.as_raw_fd(), packet.as_ptr().cast(), packet.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Mgmt {
    /// Opens the management socket for adapter `index` (0 is hci0) and
    /// starts discovery.
    pub fn open(index: u16) -> io::Result<Mgmt> {
        let fd = unsafe {
            libc::socket(
                libc::AF_BLUETOOTH,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                BTPROTO_HCI,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = Arc::new(unsafe { OwnedFd::from_raw_fd(fd) });
        let addr = SockaddrHci {
            family: libc::AF_BLUETOOTH as u16,
            dev: HCI_DEV_NONE,
            channel: HCI_CHANNEL_CONTROL,
        };
        let size = std::mem::size_of::<SockaddrHci>() as libc::socklen_t;
        if unsafe { libc::bind(fd.as_raw_fd(), (&addr as *const SockaddrHci).cast(), size) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let shared = Arc::new(Shared::default());
        let (reader_fd, reader_shared) = (fd.clone(), shared.clone());
        std::thread::Builder::new()
            .name("mgmt".into())
            .spawn(move || read_events(&reader_fd, index, &reader_shared))?;
        let mgmt = Mgmt {
            fd,
            index,
            shared,
            command: Mutex::new(()),
            advertising: Mutex::new(false),
        };
        mgmt.run(OP_START_DISCOVERY, &[DISCOVER_LE]).map_err(|e| {
            io::Error::other(format!(
                "start discovery: {e} (is the adapter powered, and are we root?)"
            ))
        })?;
        Ok(mgmt)
    }

    /// Sends a command and waits for its status.
    fn run(&self, opcode: u16, params: &[u8]) -> Result<(), String> {
        let _one = self.command.lock().unwrap();
        *self.shared.answer.lock().unwrap() = None;
        send(&self.fd, self.index, opcode, params).map_err(|e| e.to_string())?;
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut answer = self.shared.answer.lock().unwrap();
        loop {
            match *answer {
                Some((op, 0)) if op == opcode => return Ok(()),
                // 0x0a: busy, which Start Discovery answers while discovery runs.
                Some((op, 0x0a)) if op == opcode && opcode == OP_START_DISCOVERY => return Ok(()),
                Some((op, status)) if op == opcode => {
                    return Err(format!(
                        "management command {opcode:#06x}: status {status:#04x}"
                    ))
                }
                _ => {}
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!("management command {opcode:#06x}: no answer"));
            }
            answer = self.shared.answered.wait_timeout(answer, left).unwrap().0;
        }
    }
}

/// Runs on its own thread: sorts what the kernel sends into answers and
/// advertisements, and starts discovery again whenever it ends (the kernel
/// ends an LE discovery after about ten seconds).
fn read_events(fd: &OwnedFd, index: u16, shared: &Shared) {
    let mut buf = [0u8; 1024];
    loop {
        let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
        if n < 6 {
            if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            eprintln!("eplugd: management socket closed");
            std::process::exit(1);
        }
        let packet = &buf[..n as usize];
        let event = u16::from_le_bytes([packet[0], packet[1]]);
        if u16::from_le_bytes([packet[2], packet[3]]) != index {
            continue;
        }
        let params = &packet[6..];
        match event {
            EV_COMMAND_COMPLETE | EV_COMMAND_STATUS if params.len() >= 3 => {
                let opcode = u16::from_le_bytes([params[0], params[1]]);
                *shared.answer.lock().unwrap() = Some((opcode, params[2]));
                shared.answered.notify_all();
            }
            // address[6], address type, rssi, flags[4], length[2], data
            EV_DEVICE_FOUND if params.len() >= 14 => {
                let len = u16::from_le_bytes([params[12], params[13]]) as usize;
                if let Some(data) = params.get(14..14 + len) {
                    let mut heard = shared.heard.lock().unwrap();
                    if heard.len() == QUEUE {
                        heard.pop_front();
                    }
                    heard.push_back(Received {
                        rssi: params[7] as i8,
                        data: data.to_vec(),
                    });
                    shared.arrived.notify_one();
                }
            }
            // address types, discovering
            EV_DISCOVERING if params.len() >= 2 && params[1] == 0 => {
                // The answer is read here later and matches no waiter.
                let _ = send(fd, index, OP_START_DISCOVERY, &[DISCOVER_LE]);
            }
            _ => {}
        }
    }
}

impl Radio for Mgmt {
    fn advertise(&self, data: &[u8]) -> Result<(), String> {
        assert!(data.len() <= 31);
        self.stop_advertising();
        // instance, flags (not connectable; nothing added by the kernel),
        // duration, timeout, interval 20 to 30 ms in 0.625 ms, tx power
        let mut params = vec![INSTANCE];
        params.extend_from_slice(&PARAM_INTERVALS.to_le_bytes());
        params.extend_from_slice(&[0, 0, 0, 0]);
        params.extend_from_slice(&0x20u32.to_le_bytes());
        params.extend_from_slice(&0x30u32.to_le_bytes());
        params.push(0);
        self.run(OP_ADD_EXT_ADV_PARAMS, &params)?;
        // instance, advertising data length, scan response length, data
        let mut params = vec![INSTANCE, data.len() as u8, 0];
        params.extend_from_slice(data);
        self.run(OP_ADD_EXT_ADV_DATA, &params)?;
        *self.advertising.lock().unwrap() = true;
        Ok(())
    }

    fn stop_advertising(&self) {
        let mut advertising = self.advertising.lock().unwrap();
        if *advertising {
            *advertising = false;
            let _ = self.run(OP_REMOVE_ADVERTISING, &[INSTANCE]);
        }
    }

    fn receive(&self, timeout: Duration) -> Option<Received> {
        let mut heard = self.shared.heard.lock().unwrap();
        if heard.is_empty() {
            heard = self.shared.arrived.wait_timeout(heard, timeout).unwrap().0;
        }
        heard.pop_front()
    }
}

impl Drop for Mgmt {
    fn drop(&mut self) {
        self.stop_advertising();
    }
}
