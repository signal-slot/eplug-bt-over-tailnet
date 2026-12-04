//! eplug-bt-over-tailnet firmware: an ESP32 that joins a tailnet by itself
//! and switches HomeLink ePlug BT smart plugs over Bluetooth LE.
//!
//! Boot flow (the same as serial-over-tailnet, whose node and setup shell
//! this firmware uses):
//! - Setup Mode (BOOT held, or Wi-Fi/Tailscale not yet set up): the USB port
//!   is a serial device running the interactive setup shell.
//! - Normal Mode: Wi-Fi, the Tailscale node, Bluetooth and the plug service
//!   on a TCP port of the tailnet (`service`). The shell stays on the USB
//!   port, quiet until a key is pressed.
#![allow(unexpected_cfgs)]

mod ble;
mod board;
mod button;
mod console;
mod flash_mode;
mod nvs_store;
mod platform;
mod plugs;
mod service;
mod tls;
mod wifi;

use adapter_core::shell::{Platform, Shell, DEFAULT_TCP_PORT};
use anyhow::{Context, Result};
use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::peripherals::Peripherals;
use esp_idf_svc::log::EspLogger;
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use log::{info, warn};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

pub const FIRMWARE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The tailnet port of the MCP server (`service::run_mcp`).
const MCP_PORT: u16 = 80;

fn main() -> Result<()> {
    esp_idf_svc::sys::link_patches();
    EspLogger::initialize_default();
    info!("eplug-bt-over-tailnet firmware {FIRMWARE_VERSION} starting");
    let reset = platform::last_reset();
    if reset.is_fault() {
        warn!("last reset: {}", reset.describe());
    } else {
        info!("last reset: {}", reset.describe());
    }

    let peripherals = Peripherals::take()?;
    let sysloop = EspSystemEventLoop::take()?;
    flash_mode::match_bootloader();
    let nvs_part = EspDefaultNvsPartition::take()?;
    let store = Arc::new(nvs_store::NvsStore::open(nvs_part.clone(), "eplug")?);

    // BOOT: GPIO0 on the ESP32-S3, GPIO9 on the ESP32-C3.
    #[cfg(not(feature = "board-xiao-c3"))]
    let boot_pin = peripherals.pins.gpio0;
    #[cfg(feature = "board-xiao-c3")]
    let boot_pin = peripherals.pins.gpio9;
    let mut boot_button = button::Button::new(boot_pin)?;
    let setup_requested = boot_button.held_at_boot();

    let config = nvs_store::load_config(store.as_ref());
    let registered = nvs_store::is_registered(store.as_ref());
    let setup_mode = setup_requested || !nvs_store::has_wifi(&config) || !registered;
    info!(
        "boot mode: {}",
        if setup_requested {
            "setup (button)"
        } else if !nvs_store::has_wifi(&config) {
            "setup (no Wi-Fi configured)"
        } else if !registered {
            "setup (Tailscale login not completed)"
        } else {
            "normal"
        }
    );

    let wifi =
        wifi::WifiManager::new(peripherals.modem, sysloop.clone(), nvs_part).context("wifi")?;
    let _sntp = esp_idf_svc::sntp::EspSntp::new_default().ok();

    // USB D- and D+: GPIO19/20 on the ESP32-S3, GPIO18/19 on the ESP32-C3.
    #[cfg(not(feature = "board-xiao-c3"))]
    let (usb_dm, usb_dp) = (peripherals.pins.gpio19, peripherals.pins.gpio20);
    #[cfg(feature = "board-xiao-c3")]
    let (usb_dm, usb_dp) = (peripherals.pins.gpio18, peripherals.pins.gpio19);
    let cdc = match console::UsbSerialConsole::install(peripherals.usb_serial, usb_dm, usb_dp) {
        Ok(c) => Some(c),
        Err(e) => {
            warn!("USB serial console unavailable: {e:#}");
            None
        }
    };

    let platform = Arc::new(platform::EspPlatform {
        store: store.clone(),
        wifi: wifi.clone(),
        node: std::sync::Mutex::new(None),
        plugs: OnceLock::new(),
        setup_mode,
    });

    if let Some(cfg) = config.as_ref().filter(|c| !c.networks.is_empty()) {
        // Bring Wi-Fi up in the background; the shell can still reconfigure it.
        wifi.set_networks(cfg.networks.clone());
        let w = wifi.clone();
        platform::spawn_thread(
            "wifi-connect",
            6 * 1024,
            false,
            Box::new(move || {
                if let Err(e) = w.connect_best(Duration::from_secs(30)) {
                    warn!("wifi: {e}");
                }
            }),
        )?;
        if !setup_mode {
            platform
                .start_node()
                .map_err(|e| anyhow::anyhow!(e))
                .context("node")?;
        }
    }

    if !setup_mode {
        let cfg = config.as_ref().expect("normal mode has a configuration");
        let port = cfg.tcp_port.unwrap_or(DEFAULT_TCP_PORT);
        // Bluetooth after the Wi-Fi driver, which the two share the radio with.
        match plugs::start(store.clone()) {
            Ok(plugs) => {
                let _ = platform.plugs.set(plugs.clone());
                let node = platform.node().expect("node started in normal mode");
                // Its stack is internal RAM: pairing writes NVS, and flash
                // writes turn off the cache that PSRAM is read through.
                platform::spawn_thread(
                    "plug-service",
                    platform::small_ram(10 * 1024, 6 * 1024),
                    false,
                    Box::new({
                        let (node, plugs) = (node.clone(), plugs.clone());
                        move || service::run(node, plugs, port)
                    }),
                )
                .context("plug service")?;
                platform::spawn_thread(
                    "plug-mcp",
                    platform::small_ram(16 * 1024, 10 * 1024),
                    false,
                    Box::new(move || service::run_mcp(node, plugs, MCP_PORT)),
                )
                .context("plug MCP service")?;
            }
            Err(e) => warn!("plugs: Bluetooth not started: {e:#}"),
        }
    }

    // Shell on the USB port: in setup mode the wizard runs when a terminal
    // opens; otherwise it is quiet until a key is pressed.
    if let Some(mut cdc) = cdc {
        let p = platform.clone();
        platform::spawn_thread(
            "shell-usb",
            platform::small_ram(12 * 1024, 8 * 1024),
            false,
            Box::new(move || {
                while !cdc.terminal_open() {
                    std::thread::sleep(Duration::from_millis(100));
                }
                std::thread::sleep(Duration::from_millis(300));
                let mut sh = Shell::new(&mut cdc, p.as_ref());
                sh.run(setup_mode, !setup_mode);
            }),
        )?;
    }

    if setup_mode {
        info!("setup: open the USB serial port to configure");
    }
    supervise(platform, (!setup_mode).then_some(boot_button))
}

/// Periodic status log, subscribed to the Task Watchdog: building the status
/// takes the node's locks, so a deadlock stops this loop and the watchdog
/// (60 s) reboots the device. In normal mode it also watches the BOOT
/// button: held for a second, the device restarts into setup mode.
fn supervise(platform: Arc<platform::EspPlatform>, boot_button: Option<button::Button>) -> ! {
    unsafe {
        esp_idf_svc::sys::esp_task_wdt_add(core::ptr::null_mut());
    }
    let mut tick = 0u32;
    loop {
        let mut held = 0;
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(100));
            held = match &boot_button {
                Some(b) if b.is_pressed() => held + 1,
                _ => 0,
            };
            if held >= 10 {
                info!("BOOT held: restarting into setup mode");
                std::thread::sleep(Duration::from_millis(100));
                unsafe { esp_idf_svc::sys::esp_restart() }
            }
        }
        let s = platform.status();
        unsafe {
            esp_idf_svc::sys::esp_task_wdt_reset();
        }
        tick += 1;
        if tick % 6 == 0 {
            info!(
                "status: wifi={} node={:?} derp={} peers={} plugs={} (advertisements dropped: {}) heap={}",
                s.wifi,
                s.node,
                s.derp,
                s.peers,
                s.usb,
                ble::dropped(),
                s.heap
            );
        }
    }
}
