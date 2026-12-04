//! What differs between the boards.

#[cfg(all(feature = "board-xiao-s3", feature = "board-xiao-c3"))]
compile_error!("board-xiao-s3 and board-xiao-c3 are different boards: enable one");

pub fn describe() -> &'static str {
    if cfg!(feature = "board-xiao-c3") {
        "XIAO ESP32C3"
    } else if cfg!(feature = "board-xiao-s3") {
        "XIAO ESP32S3"
    } else {
        "ESP32-S3"
    }
}

/// The Wi-Fi transmit power limit of the board, in quarter dBm, where the
/// chip's default (20 dBm) does not work. The XIAO ESP32S3 with its own
/// antenna did not get through authentication at 19.5 and 20 dBm (measured
/// for serial-over-tailnet, 2026-11-11); 15 dBm leaves 3 dB to the highest
/// level that worked.
#[cfg(feature = "board-xiao-s3")]
pub const WIFI_MAX_TX_QDBM: Option<i8> = Some(60);
#[cfg(not(feature = "board-xiao-s3"))]
pub const WIFI_MAX_TX_QDBM: Option<i8> = None;
