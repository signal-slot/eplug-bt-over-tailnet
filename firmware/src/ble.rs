//! Bluetooth LE through the controller alone (see `components/eplug_bt`):
//! non-connectable advertising of one payload at a time, and a passive scan
//! that hands over the advertisements carrying Fastcon data.

use anyhow::{bail, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[repr(C)]
struct Report {
    /// The sender's address; a plug's is also in what it sends.
    _addr: [u8; 6],
    rssi: i8,
    len: u8,
    data: [u8; 31],
}

extern "C" {
    fn eplug_bt_start() -> i32;
    fn eplug_bt_command(opcode: u16, params: *const u8, len: u8) -> i32;
    fn eplug_bt_receive(out: *mut Report, timeout_ms: u32) -> i32;
    fn eplug_bt_dropped() -> u32;
}

const RESET: u16 = 0x0c03;
const SET_EVENT_MASK: u16 = 0x0c01;
const LE_SET_ADVERTISING_PARAMETERS: u16 = 0x2006;
const LE_SET_ADVERTISING_DATA: u16 = 0x2008;
const LE_SET_ADVERTISE_ENABLE: u16 = 0x200a;
const LE_SET_SCAN_PARAMETERS: u16 = 0x200b;
const LE_SET_SCAN_ENABLE: u16 = 0x200c;

fn command(opcode: u16, params: &[u8]) -> Result<()> {
    match unsafe { eplug_bt_command(opcode, params.as_ptr(), params.len() as u8) } {
        0 => Ok(()),
        -1 => bail!("HCI command {opcode:#06x}: no answer from the controller"),
        status => bail!("HCI command {opcode:#06x}: status {status:#04x}"),
    }
}

/// Starts the controller and the scan.
pub fn start() -> Result<()> {
    let e = unsafe { eplug_bt_start() };
    if e != 0 {
        bail!("Bluetooth controller: esp_err {e:#x}");
    }
    command(RESET, &[])?;
    // The default mask plus bit 61, LE Meta: the advertising reports.
    command(
        SET_EVENT_MASK,
        &[0xff, 0xff, 0xff, 0xff, 0xff, 0x1f, 0x00, 0x20],
    )?;
    // 20 to 30 ms, ADV_NONCONN_IND, public address, all three channels.
    command(
        LE_SET_ADVERTISING_PARAMETERS,
        &[
            0x20, 0x00, 0x30, 0x00, 0x03, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0x07, 0x00,
        ],
    )?;
    // Passive, 30 ms out of every 50: the rest of the time is the Wi-Fi's.
    command(
        LE_SET_SCAN_PARAMETERS,
        &[0x00, 0x50, 0x00, 0x30, 0x00, 0x00, 0x00],
    )?;
    // Duplicates are wanted: a plug sends the same report several times and
    // the same state after every command.
    command(LE_SET_SCAN_ENABLE, &[0x01, 0x00])
}

/// Whether the controller is advertising. It refuses to be told to start
/// twice ("command disallowed"), so a new payload while it advertises is a
/// change of the data alone.
static ADVERTISING: AtomicBool = AtomicBool::new(false);

/// Advertises `data` (whole advertising data, at most 31 bytes) until
/// [`stop_advertising`] or the next call.
pub fn advertise(data: &[u8]) -> Result<()> {
    assert!(data.len() <= 31);
    let mut params = [0u8; 32];
    params[0] = data.len() as u8;
    params[1..1 + data.len()].copy_from_slice(data);
    command(LE_SET_ADVERTISING_DATA, &params)?;
    if !ADVERTISING.load(Ordering::Relaxed) {
        command(LE_SET_ADVERTISE_ENABLE, &[0x01])?;
        ADVERTISING.store(true, Ordering::Relaxed);
    }
    Ok(())
}

pub fn stop_advertising() {
    if ADVERTISING.swap(false, Ordering::Relaxed) {
        let _ = command(LE_SET_ADVERTISE_ENABLE, &[0x00]);
    }
}

/// A received advertisement that carries Fastcon data.
pub struct Advertisement {
    pub rssi: i8,
    data: [u8; 31],
    len: usize,
}

impl Advertisement {
    pub fn data(&self) -> &[u8] {
        &self.data[..self.len]
    }
}

pub fn receive(timeout: Duration) -> Option<Advertisement> {
    let mut r = Report {
        _addr: [0; 6],
        rssi: 0,
        len: 0,
        data: [0; 31],
    };
    if unsafe { eplug_bt_receive(&mut r, timeout.as_millis() as u32) } == 0 {
        return None;
    }
    Some(Advertisement {
        rssi: r.rssi,
        data: r.data,
        len: r.len as usize,
    })
}

/// Advertisements lost because the receiver did not keep up.
pub fn dropped() -> u32 {
    unsafe { eplug_bt_dropped() }
}
