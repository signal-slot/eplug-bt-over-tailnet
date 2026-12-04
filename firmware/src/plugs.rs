//! The plugs on this board: `eplug_node::Plugs` over the Bluetooth
//! controller and NVS.

use crate::ble;
use anyhow::{anyhow, Result};
use eplug_node::{Plugs, Radio, Received};
use std::sync::Arc;
use std::time::Duration;
use tsnode::node::Store;

struct Ble;

impl Radio for Ble {
    fn advertise(&self, data: &[u8]) -> std::result::Result<(), String> {
        ble::advertise(data).map_err(|e| e.to_string())
    }

    fn stop_advertising(&self) {
        ble::stop_advertising()
    }

    fn receive(&self, timeout: Duration) -> Option<Received> {
        ble::receive(timeout).map(|ad| Received {
            rssi: ad.rssi,
            data: ad.data().to_vec(),
        })
    }
}

struct Nvs(Arc<dyn Store>);

impl eplug_node::Store for Nvs {
    fn get(&self, key: &str) -> Option<String> {
        self.0.get(key)
    }

    fn set(&self, key: &str, value: &str) -> std::result::Result<(), String> {
        self.0.set(key, value).map_err(|e| e.to_string())
    }
}

fn random(buf: &mut [u8]) {
    unsafe { esp_idf_svc::sys::esp_fill_random(buf.as_mut_ptr().cast(), buf.len()) }
}

/// Starts Bluetooth and the thread that reads what the plugs advertise.
pub fn start(store: Arc<dyn Store>) -> Result<Arc<Plugs>> {
    ble::start()?;
    let plugs =
        Arc::new(Plugs::new(Box::new(Ble), Box::new(Nvs(store)), &random).map_err(|e| anyhow!(e))?);
    let p = plugs.clone();
    crate::platform::spawn_thread(
        "ble-rx",
        crate::platform::small_ram(6 * 1024, 4 * 1024),
        true,
        Box::new(move || p.receive()),
    )?;
    Ok(plugs)
}
