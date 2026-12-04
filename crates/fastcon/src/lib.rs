//! BroadLink Fastcon (brMesh) BLE advertisement codec, with the commands of
//! the HomeLink ePlug BT.
//!
//! Everything travels as BLE manufacturer data with company id 0xfff0, in
//! one of these forms:
//!
//! - **rf**, 24 bytes: a 16-byte body wrapped with a preamble, an address
//!   and a CRC, then whitened. Controllers (a phone, this code) send it, and
//!   a device repeats what it hears with its own CRC.
//! - **body**, 16 bytes: header (4 bytes, XORed with the default key) and
//!   data (12 bytes, XORed with the mesh key). A device answers a
//!   provisioning command with a bare body.
//! - **status**, `a5 5a` followed by a body: a device's state report.
//! - **identity**, 16 bytes: what an unprovisioned device answers a scan
//!   with; it carries the device id in the clear.
//!
//! The advertisement itself must carry the Flags field before the
//! manufacturer data ([`advertisement`]); the plug ignores it otherwise.
#![cfg_attr(not(test), no_std)]

pub const COMPANY_ID: u16 = 0xfff0;
pub const DEFAULT_KEY: [u8; 4] = [0x5e, 0x36, 0x7b, 0xc4];
const RF_ADDRESS: [u8; 3] = [0xc1, 0xc2, 0xc3];
const RF_PREAMBLE: [u8; 3] = [0x71, 0x0f, 0x55];
/// Bytes of the whitening stream that precede the payload.
const RF_SKIP: usize = 0x0f;

pub const BODY_LEN: usize = 16;
pub const RF_LEN: usize = 24;
/// Flags (3 bytes) and the manufacturer data header (4) before the payload.
pub const ADVERTISEMENT_LEN: usize = 7 + RF_LEN;

pub const TYPE_SCAN: u8 = 0;
pub const TYPE_PROVISION: u8 = 2;
pub const TYPE_PROVISION_ACK: u8 = 3;
pub const TYPE_STATUS: u8 = 4;
pub const TYPE_CONTROL: u8 = 5;

pub type Key = [u8; 4];
pub type DeviceId = [u8; 6];

/// A decoded body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Body {
    pub kind: u8,
    pub subtype: u8,
    pub forward: bool,
    pub sequence: u8,
    pub safe_key: u8,
    pub data: [u8; 12],
    /// False when the key is not the one the sender used (or the bytes are
    /// not a body at all).
    pub checksum_ok: bool,
}

struct Whitening([u8; 7]);

impl Whitening {
    fn new(seed: u8) -> Self {
        let bit = |n: u8| (seed >> n) & 1;
        Whitening([1, bit(5), bit(4), bit(3), bit(2), bit(1), bit(0)])
    }

    fn next(&mut self) -> u8 {
        let c = self.0;
        let v8 = c[5] ^ c[2];
        let v4 = c[4] ^ c[1];
        let v = c[6] ^ c[3];
        let v0 = v ^ c[0];
        self.0 = [v8 ^ c[6], v0, v4, v8, v8 ^ c[3], v0 ^ c[4], v4 ^ c[5]];
        ((v8 ^ c[6]) << 7)
            | (v0 << 6)
            | (v4 << 5)
            | (v8 << 4)
            | (v << 3)
            | (c[4] << 2)
            | (c[5] << 1)
            | c[6]
    }

    /// The stream as it stands where the payload starts.
    fn at_payload() -> Self {
        let mut w = Whitening::new(0x25);
        for _ in 0..RF_SKIP {
            w.next();
        }
        w
    }
}

fn crc16(body: &[u8; BODY_LEN]) -> u16 {
    let mut crc = 0xffffu16;
    let mut feed = |b: u8| {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    };
    for b in RF_ADDRESS.iter().rev() {
        feed(*b);
    }
    for b in body {
        feed(b.reverse_bits());
    }
    !crc.reverse_bits()
}

/// The byte a body carries for its key: the key's last byte, or 0xff for a
/// key with a zero byte in it (and for no key).
fn safe_key(key: Option<&Key>) -> u8 {
    match key {
        Some(k) if k.iter().all(|b| *b != 0) => k[3],
        _ => 0xff,
    }
}

/// Builds a body. `key` is the mesh key, or `None` for a command sent
/// without one (a scan); `data` is at most 12 bytes.
pub fn encode_body(
    kind: u8,
    subtype: u8,
    forward: bool,
    sequence: u8,
    key: Option<&Key>,
    data: &[u8],
) -> [u8; BODY_LEN] {
    assert!(data.len() <= 12);
    let mut body = [0u8; BODY_LEN];
    body[0] = (subtype & 0x0f) | ((kind & 7) << 4) | ((forward as u8) << 7);
    body[1] = sequence;
    body[2] = safe_key(key);
    body[4..4 + data.len()].copy_from_slice(data);
    body[3] = body.iter().fold(0u8, |sum, b| sum.wrapping_add(*b));
    let key = key.unwrap_or(&DEFAULT_KEY);
    for (i, b) in body.iter_mut().enumerate() {
        *b ^= if i < 4 { DEFAULT_KEY[i] } else { key[i & 3] };
    }
    body
}

pub fn decode_body(body: &[u8; BODY_LEN], key: Option<&Key>) -> Body {
    let key = key.unwrap_or(&DEFAULT_KEY);
    let mut plain = *body;
    for (i, b) in plain.iter_mut().enumerate() {
        *b ^= if i < 4 { DEFAULT_KEY[i] } else { key[i & 3] };
    }
    let sum = plain
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 3)
        .fold(0u8, |sum, (_, b)| sum.wrapping_add(*b));
    let mut data = [0u8; 12];
    data.copy_from_slice(&plain[4..]);
    Body {
        kind: (plain[0] >> 4) & 7,
        subtype: plain[0] & 0x0f,
        forward: plain[0] & 0x80 != 0,
        sequence: plain[1],
        safe_key: plain[2],
        data,
        checksum_ok: sum == plain[3],
    }
}

/// Wraps a body for the air.
pub fn encode_rf(body: &[u8; BODY_LEN]) -> [u8; RF_LEN] {
    let mut rf = [0u8; RF_LEN];
    for (i, b) in RF_PREAMBLE.iter().enumerate() {
        rf[i] = b.reverse_bits();
    }
    for (i, b) in RF_ADDRESS.iter().rev().enumerate() {
        rf[3 + i] = b.reverse_bits();
    }
    rf[6..22].copy_from_slice(body);
    rf[22..].copy_from_slice(&crc16(body).to_le_bytes());
    let mut w = Whitening::at_payload();
    for b in rf.iter_mut() {
        *b ^= w.next();
    }
    rf
}

/// The body inside an rf payload, or `None` if the bytes are not one. The
/// CRC is not checked: what a device repeats carries another one, and the
/// body has its own checksum.
pub fn decode_rf(rf: &[u8]) -> Option<[u8; BODY_LEN]> {
    if rf.len() != RF_LEN {
        return None;
    }
    let mut plain = [0u8; RF_LEN];
    let mut w = Whitening::at_payload();
    for (p, b) in plain.iter_mut().zip(rf) {
        *p = b ^ w.next();
    }
    if (0..3).any(|i| plain[i] != RF_PREAMBLE[i].reverse_bits()) {
        return None;
    }
    let mut body = [0u8; BODY_LEN];
    body.copy_from_slice(&plain[6..22]);
    Some(body)
}

/// The whole advertising data for an rf payload: Flags first, as a phone
/// sends it. With the Flags after the manufacturer data (what BlueZ's D-Bus
/// API produces) the plug does not react.
pub fn advertisement(rf: &[u8; RF_LEN]) -> [u8; ADVERTISEMENT_LEN] {
    let mut ad = [0u8; ADVERTISEMENT_LEN];
    ad[..7].copy_from_slice(&[0x02, 0x01, 0x02, 3 + RF_LEN as u8, 0xff, 0xf0, 0xff]);
    ad[7..].copy_from_slice(rf);
    ad
}

/// The manufacturer data of company 0xfff0 in advertising data, if any.
pub fn manufacturer_data(mut ad: &[u8]) -> Option<&[u8]> {
    while ad.len() >= 2 {
        let len = ad[0] as usize;
        if len == 0 || len >= ad.len() {
            return None;
        }
        let (field, rest) = ad[1..].split_at(len);
        if field.len() >= 3 && field[..3] == [0xff, 0xf0, 0xff] {
            return Some(&field[3..]);
        }
        ad = rest;
    }
    None
}

/// Asks unprovisioned devices to show themselves ([`Message::Identity`]).
pub fn scan(sequence: u8) -> [u8; RF_LEN] {
    encode_rf(&encode_body(TYPE_SCAN, 0, false, sequence, None, &[0; 12]))
}

/// Gives a device its id in the mesh and the mesh key. The ePlug BT takes
/// it at any time while it has no key yet and answers with
/// [`Message::ProvisionAck`].
pub fn provision(
    device: &DeviceId,
    light_id: u8,
    group_id: u8,
    key: &Key,
    sequence: u8,
) -> [u8; RF_LEN] {
    let mut data = [0u8; 12];
    data[..6].copy_from_slice(device);
    data[6] = light_id;
    data[7] = group_id;
    data[8..].copy_from_slice(key);
    encode_rf(&encode_body(
        TYPE_PROVISION,
        0,
        false,
        sequence,
        Some(&DEFAULT_KEY),
        &data,
    ))
}

/// A command for one device: `payload` follows the length byte and the id.
fn control(light_id: u8, payload: &[u8], key: &Key, sequence: u8) -> [u8; RF_LEN] {
    let mut data = [0u8; 12];
    data[0] = 2 | ((payload.len() as u8 + 1) << 4);
    data[1] = light_id;
    data[2..2 + payload.len()].copy_from_slice(payload);
    encode_rf(&encode_body(
        TYPE_CONTROL,
        0,
        true,
        sequence,
        Some(key),
        &data[..2 + payload.len()],
    ))
}

/// Switches the relay of an ePlug BT: a mask and the state, bit 0 being its
/// one outlet. (The lamps' `22 id 80` and `22 id 00` do nothing to it.)
/// The plug reports its state about four seconds later.
pub fn power(light_id: u8, on: bool, key: &Key, sequence: u8) -> [u8; RF_LEN] {
    control(light_id, &[0x01, on as u8], key, sequence)
}

/// Asks an ePlug BT for its state: the relay command with an empty mask
/// switches nothing, and the plug reports its state as after any command.
/// (Tried on a plug that was on and one that was off, with every state bit
/// set and with none.)
pub fn query(light_id: u8, key: &Key, sequence: u8) -> [u8; RF_LEN] {
    control(light_id, &[0x00, 0x00], key, sequence)
}

/// What a device said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Message {
    /// An unprovisioned device: its id (its Bluetooth address) and its
    /// product type (0xb044 for the ePlug BT).
    Identity { device: DeviceId, product: u16 },
    /// The device took the provisioning command and the key.
    ProvisionAck { light_id: u8 },
    /// The state of a plug, sent at power-up and after a command.
    Status { light_id: u8, on: bool },
    /// A command, ours or another controller's, as a device repeated it.
    Repeated(Body),
}

/// Reads manufacturer data received from a device. `key` is the mesh key.
pub fn parse(data: &[u8], key: Option<&Key>) -> Option<Message> {
    if let Some(body) = decode_rf(data) {
        let b = decode_body(&body, key);
        return b.checksum_ok.then_some(Message::Repeated(b));
    }
    if data.len() >= 2 + BODY_LEN && data[..2] == [0xa5, 0x5a] {
        let b = decode_body(data[2..2 + BODY_LEN].try_into().unwrap(), key);
        if b.checksum_ok && b.kind == TYPE_STATUS && b.data[1..4] == [0x00, 0x20, 0x01] {
            return Some(Message::Status {
                light_id: b.data[0],
                on: b.data[4] & 1 != 0,
            });
        }
        return None;
    }
    if data.len() != BODY_LEN {
        return None;
    }
    if data[12..] == DEFAULT_KEY && data[4..12] != [0x5e, 0x36, 0x7b, 0xc4, 0x5e, 0x36, 0x7b, 0xc4]
    {
        return Some(Message::Identity {
            device: data[4..10].try_into().unwrap(),
            product: u16::from_le_bytes([data[10], data[11]]),
        });
    }
    let b = decode_body(data.try_into().unwrap(), key);
    (b.checksum_ok && b.kind == TYPE_PROVISION_ACK).then_some(Message::ProvisionAck {
        light_id: b.data[1],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex<const N: usize>(s: &str) -> [u8; N] {
        let mut out = [0u8; N];
        assert_eq!(s.len(), N * 2);
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap();
        }
        out
    }

    // The app's own log lines (plain payload, body, rf payload), as
    // published with KDragon75/fastcon.
    #[test]
    fn scan_matches_the_app() {
        let body = encode_body(TYPE_SCAN, 0, false, 0x71, None, &[0; 12]);
        assert_eq!(body, hex("5e4784b45e367bc45e367bc45e367bc4"));
        assert_eq!(
            encode_rf(&body),
            hex("6db64368931d0d745c0ec63e5f0f65ca0a67aa63130bd3a4")
        );
        assert_eq!(scan(0x71), encode_rf(&body));
    }

    #[test]
    fn provision_matches_the_app() {
        let rf = provision(&hex("e87072889dd4"), 1, 1, b"2907", 0x82);
        assert_eq!(rf, hex("6db64368931d2d8767832e4e2d87f81e0b66985a233c6ff3"));
        assert_eq!(
            decode_rf(&rf),
            Some(hex("7eb4bf39b646094cc3e27ac56c0f4bf3"))
        );
    }

    // Everything below was received from an ePlug BT (2026-12-04), and then
    // encoded again under this key, which is not that of any plug.
    const KEY: Key = [0x3a, 0x5c, 0x7e, 0x91];

    #[test]
    fn identity_of_an_unprovisioned_plug() {
        assert_eq!(
            parse(&hex::<16>("4e7b8499a8ddec180ea344b05e367bc4"), None),
            Some(Message::Identity {
                device: hex("a8ddec180ea3"),
                product: 0xb044
            })
        );
    }

    #[test]
    fn provision_ack_is_readable_with_the_new_key_only() {
        let ack = hex::<16>("6e5feac38e5d7e913b5d70893a5c7e91");
        assert_eq!(
            parse(&ack, Some(&KEY)),
            Some(Message::ProvisionAck { light_id: 1 })
        );
        assert_eq!(parse(&ack, None), None);
    }

    #[test]
    fn status_reports() {
        // Before provisioning: id ff, default key.
        assert_eq!(
            parse(
                &hex::<24>("a55a9e7abf35a1365bc55f367bc45e367bc45e367bc45e36"),
                None
            ),
            Some(Message::Status {
                light_id: 0xff,
                on: true
            })
        );
        assert_eq!(
            parse(
                &hex::<24>("a55a9e03bf1da1365bc55e367bc45e367bc45e367bc45e36"),
                None
            ),
            Some(Message::Status {
                light_id: 0xff,
                on: false
            })
        );
        // After: id 1, the mesh key.
        let on = hex::<24>("a55a9e40ea2e3b5c5e903b5c7e913a5c7e913a5c7e913a5c");
        assert_eq!(
            parse(&on, Some(&KEY)),
            Some(Message::Status {
                light_id: 1,
                on: true
            })
        );
        assert_eq!(parse(&on, None), None);
    }

    #[test]
    fn power_is_what_switched_the_plug() {
        for (on, data) in [
            (false, "320101000000000000000000"),
            (true, "320101010000000000000000"),
        ] {
            let rf = power(1, on, &KEY, 0x40);
            let body = decode_body(&decode_rf(&rf).unwrap(), Some(&KEY));
            assert!(body.checksum_ok && body.forward);
            assert_eq!(
                (body.kind, body.sequence, body.safe_key),
                (TYPE_CONTROL, 0x40, 0x91)
            );
            assert_eq!(body.data, hex(data));
        }
    }

    #[test]
    fn a_repeated_command_has_another_crc() {
        // Our `22 01 00` (sequence 0x43) as the plug repeated it.
        let repeated = hex::<24>("6db64368931ddd4632b980555a5a01a00f32ce09165e02e2");
        let Some(Message::Repeated(body)) = parse(&repeated, Some(&KEY)) else {
            panic!("not a repeated command");
        };
        assert_eq!((body.kind, body.sequence), (TYPE_CONTROL, 0x43));
        assert_eq!(body.data, hex("220100000000000000000000"));
        assert_ne!(encode_rf(&decode_rf(&repeated).unwrap()), repeated);
    }

    #[test]
    fn advertisement_puts_flags_first() {
        let ad = advertisement(&scan(0x71));
        assert_eq!(ad[..7], [0x02, 0x01, 0x02, 0x1b, 0xff, 0xf0, 0xff]);
        assert_eq!(manufacturer_data(&ad), Some(&scan(0x71)[..]));
        assert_eq!(manufacturer_data(&[0x02, 0x01, 0x06]), None);
        assert_eq!(manufacturer_data(&[0x05, 0xff, 0xf0]), None);
    }
}
