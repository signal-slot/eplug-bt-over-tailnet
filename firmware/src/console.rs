//! The setup shell's `Console` on the chip's USB Serial/JTAG port.

use adapter_core::shell::Console;
use anyhow::Result;
use esp_idf_svc::hal::delay::TickType;
use esp_idf_svc::hal::usb_serial::{
    config::Config, UsbDMinGpio, UsbDPlusGpio, UsbSerialDriver, USB_SERIAL,
};
use log::info;
use std::time::Duration;

/// The chip's built-in USB Serial/JTAG CDC device on the native USB port.
/// No TinyUSB involved; the PHY belongs to it until USB host mode is started.
pub struct UsbSerialConsole {
    drv: UsbSerialDriver<'static>,
}

impl UsbSerialConsole {
    pub fn install(
        usb_serial: USB_SERIAL<'static>,
        d_minus: UsbDMinGpio<'static>,
        d_plus: UsbDPlusGpio<'static>,
    ) -> Result<Self> {
        let mut drv = UsbSerialDriver::new(
            usb_serial,
            d_minus,
            d_plus,
            &Config::new()
                .rx_buffer_size(crate::platform::small_ram(1024, 512))
                .tx_buffer_size(crate::platform::small_ram(2048, 1024)),
        )?;
        // Discard anything left in the receive path from the ROM bootloader.
        let mut junk = [0u8; 64];
        while matches!(drv.read(&mut junk, TickType::from(Duration::from_millis(50)).ticks()), Ok(n) if n > 0)
        {
        }
        info!("usb: USB Serial/JTAG setup console installed");
        Ok(UsbSerialConsole { drv })
    }

    /// True while a host has the port open.
    pub fn terminal_open(&self) -> bool {
        self.drv.is_connected()
    }
}

impl Console for UsbSerialConsole {
    fn read_byte(&mut self, timeout: Duration) -> Option<u8> {
        let mut b = [0u8; 1];
        match self.drv.read(&mut b, TickType::from(timeout).ticks()) {
            Ok(1) => Some(b[0]),
            _ => None,
        }
    }

    fn write(&mut self, s: &str) {
        if !self.terminal_open() {
            return;
        }
        let mut rest = s.as_bytes();
        while !rest.is_empty() {
            match self
                .drv
                .write(rest, TickType::from(Duration::from_millis(200)).ticks())
            {
                Ok(n) if n > 0 => rest = &rest[n..],
                _ => break,
            }
        }
    }
}
