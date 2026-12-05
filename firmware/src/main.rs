//! eplug-bt-over-tailnet firmware: an ESP32 that joins a tailnet by itself
//! and switches HomeLink ePlug BT smart plugs over Bluetooth LE.
//!
//! Wi-Fi, the Tailscale node, the setup shell and the boot flow are
//! tailnet-rs's (`tailnet_esp`); this firmware adds Bluetooth (`ble`), the
//! plugs (`plugs`) and their two services on the tailnet (`service`).
//!
//! - Setup mode (BOOT held, or Wi-Fi or the Tailscale login missing): the
//!   USB port runs the setup shell.
//! - Normal mode: the node, Bluetooth and the services. The shell stays on
//!   the USB port, quiet until a key is pressed.

mod ble;
mod board;
mod plugs;
mod service;

use anyhow::{Context, Result};
use eplug_node::Plugs;
use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::peripherals::Peripherals;
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use log::{info, warn};
use std::sync::{Arc, OnceLock};
use tailnet::esp::nvs_store::{self, NvsStore};
use tailnet::esp::{boot, button, console, flash_mode, wifi, App, EspPlatform};

const PRODUCT: &str = "eplug-bt-over-tailnet";
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The tailnet port of the line service (`service::run`) when `port` in the
/// shell has not set another.
const DEFAULT_PORT: u16 = 35930;
/// The tailnet port of the MCP server (`service::run_mcp`).
const MCP_PORT: u16 = 80;
/// Where `port` is kept in the store.
const K_PORT: &str = "tcp_port";

/// This firmware's part of the setup shell.
struct Eplug {
    /// The plugs, set once Bluetooth is up (normal mode).
    plugs: OnceLock<Arc<Plugs>>,
}

fn port(store: &NvsStore) -> u16 {
    nvs_store::get_parsed(store, K_PORT).unwrap_or(DEFAULT_PORT)
}

impl App for Eplug {
    fn product(&self) -> &str {
        PRODUCT
    }

    fn version(&self) -> &str {
        VERSION
    }

    fn default_hostname(&self) -> &str {
        "eplug"
    }

    fn status(&self, _platform: &EspPlatform<Self>) -> Vec<(String, String)> {
        let plugs = match self.plugs.get() {
            Some(p) => format!(
                "{} (advertisements dropped: {})",
                p.describe(),
                ble::dropped()
            ),
            None => "Bluetooth not started".into(),
        };
        vec![
            ("Plugs".into(), plugs),
            ("Board".into(), board::describe().into()),
        ]
    }

    fn help(&self) -> &[&str] {
        &["port <n>           TCP port of the plug service (default 35930)"]
    }

    fn command(&self, platform: &EspPlatform<Self>, verb: &str, args: &[&str]) -> Option<String> {
        if verb != "port" {
            return None;
        }
        Some(match args.first().and_then(|p| p.parse::<u16>().ok()) {
            Some(p) if p != 0 && p != MCP_PORT => {
                match nvs_store::set_or_remove(
                    platform.store.as_ref(),
                    K_PORT,
                    Some(&p.to_string()),
                ) {
                    Ok(()) => "saved; takes effect after 'reboot'".into(),
                    Err(e) => format!("save failed: {e}"),
                }
            }
            _ => format!(
                "usage: port <1-65535>  (default {DEFAULT_PORT}; {MCP_PORT} is the MCP server's)"
            ),
        })
    }

    fn config(&self, platform: &EspPlatform<Self>) -> String {
        format!("port={}", port(&platform.store))
    }
}

fn main() -> Result<()> {
    boot::init(PRODUCT, VERSION);

    let peripherals = Peripherals::take()?;
    let sysloop = EspSystemEventLoop::take()?;
    flash_mode::match_bootloader();
    let nvs_part = EspDefaultNvsPartition::take()?;
    let store = Arc::new(NvsStore::open(nvs_part.clone(), "eplug")?);

    // BOOT: GPIO0 on the ESP32-S3, GPIO9 on the ESP32-C3.
    #[cfg(not(feature = "board-xiao-c3"))]
    let boot_pin = peripherals.pins.gpio0;
    #[cfg(feature = "board-xiao-c3")]
    let boot_pin = peripherals.pins.gpio9;
    let mut boot_button = button::Button::new(boot_pin)?;

    let config = nvs_store::load_config(store.as_ref());
    let setup_mode = boot::setup_mode(&store, &config, boot_button.held_at_boot());

    let wifi = wifi::WifiManager::new(
        peripherals.modem,
        sysloop.clone(),
        nvs_part,
        board::WIFI_MAX_TX_QDBM,
    )
    .context("wifi")?;
    let _sntp = esp_idf_svc::sntp::EspSntp::new_default().ok();

    // USB D- and D+: GPIO19/20 on the ESP32-S3, GPIO18/19 on the ESP32-C3.
    #[cfg(not(feature = "board-xiao-c3"))]
    let (usb_dm, usb_dp) = (peripherals.pins.gpio19, peripherals.pins.gpio20);
    #[cfg(feature = "board-xiao-c3")]
    let (usb_dm, usb_dp) = (peripherals.pins.gpio18, peripherals.pins.gpio19);
    let cdc = console::UsbSerialConsole::install(peripherals.usb_serial, usb_dm, usb_dp);

    let platform = Arc::new(EspPlatform::new(
        store.clone(),
        wifi,
        setup_mode,
        Eplug {
            plugs: OnceLock::new(),
        },
    ));
    boot::start_network(&platform, &config)?;

    if !setup_mode {
        // Bluetooth after the Wi-Fi driver, which the two share the radio with.
        match plugs::start(store.clone()) {
            Ok(plugs) => {
                let _ = platform.app.plugs.set(plugs.clone());
                let node = platform.node().expect("node started in normal mode");
                let port = port(&store);
                // Their stacks are internal RAM: pairing writes NVS, and
                // flash writes turn off the cache that PSRAM is read through.
                tailnet::esp::spawn_thread(
                    "plug-service",
                    tailnet::esp::small_ram(10 * 1024, 6 * 1024),
                    false,
                    Box::new({
                        let (node, plugs) = (node.clone(), plugs.clone());
                        move || service::run(node, plugs, port)
                    }),
                )
                .context("plug service")?;
                tailnet::esp::spawn_thread(
                    "plug-mcp",
                    tailnet::esp::small_ram(16 * 1024, 10 * 1024),
                    false,
                    Box::new(move || service::run_mcp(node, plugs, MCP_PORT)),
                )
                .context("plug MCP service")?;
            }
            Err(e) => warn!("plugs: Bluetooth not started: {e:#}"),
        }
    }

    match cdc {
        Ok(cdc) => boot::spawn_usb_shell(&platform, cdc)?,
        Err(e) => warn!("USB serial console unavailable: {e:#}"),
    }
    if setup_mode {
        info!("setup: open the USB serial port to configure");
    }
    boot::supervise(platform, (!setup_mode).then_some(boot_button))
}
