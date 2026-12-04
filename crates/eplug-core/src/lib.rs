//! Platform-independent pieces of the firmware, kept apart so that they are
//! tested on the host: the list of plugs as it is stored, and the commands
//! of the TCP service.
#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use fastcon::DeviceId;

/// A plug that was given the mesh key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plug {
    /// Its address in the mesh, 1 to 250.
    pub light_id: u8,
    /// Its Bluetooth address, which is also what it is provisioned by.
    pub device: DeviceId,
    pub name: String,
}

/// The highest id given out: the ids above are the mesh's own (0xfd is a
/// temporary group, 0xff a device without an id).
pub const MAX_LIGHT_ID: u8 = 250;

/// The provisioned plugs. Stored as `id,device,name;id,device,name`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Registry {
    plugs: Vec<Plug>,
}

pub fn parse_device(s: &str) -> Option<DeviceId> {
    let hex: Vec<u8> = s.bytes().filter(|b| *b != b':' && *b != b'-').collect();
    if hex.len() != 12 {
        return None;
    }
    let mut id = [0u8; 6];
    for (i, b) in id.iter_mut().enumerate() {
        let s = core::str::from_utf8(&hex[i * 2..i * 2 + 2]).ok()?;
        *b = u8::from_str_radix(s, 16).ok()?;
    }
    Some(id)
}

/// A mesh key as 8 hex digits. A key with a zero byte is not used.
pub fn parse_key(s: &str) -> Option<fastcon::Key> {
    if s.len() != 8 {
        return None;
    }
    let key = u32::from_str_radix(s, 16).ok()?.to_be_bytes();
    (!key.contains(&0)).then_some(key)
}

pub fn format_device(d: &DeviceId) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

/// A name is what a command names a plug by: letters, digits, `-` and `_`,
/// and not a number, which would read as an id.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 24
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && !name.bytes().all(|b| b.is_ascii_digit())
}

impl Registry {
    /// Reads the stored form; entries that do not parse are left out.
    pub fn parse(s: &str) -> Registry {
        let plugs = s
            .split(';')
            .filter_map(|entry| {
                let mut f = entry.splitn(3, ',');
                let light_id = f.next()?.parse().ok()?;
                let device = parse_device(f.next()?)?;
                let name = f.next()?;
                valid_name(name).then(|| Plug {
                    light_id,
                    device,
                    name: name.to_string(),
                })
            })
            .collect();
        Registry { plugs }
    }

    pub fn format(&self) -> String {
        let entries: Vec<String> = self
            .plugs
            .iter()
            .map(|p| format!("{},{},{}", p.light_id, format_device(&p.device), p.name))
            .collect();
        entries.join(";")
    }

    pub fn plugs(&self) -> &[Plug] {
        &self.plugs
    }

    /// The plug a command names: by its name, or by its id as a number.
    pub fn find(&self, who: &str) -> Option<&Plug> {
        let id: Option<u8> = who.parse().ok();
        self.plugs
            .iter()
            .find(|p| p.name == who || Some(p.light_id) == id)
    }

    pub fn by_light_id(&self, light_id: u8) -> Option<&Plug> {
        self.plugs.iter().find(|p| p.light_id == light_id)
    }

    /// The entry a device would get: its own again if it is known (a plug
    /// that was reset is provisioned anew under the id it had), else the
    /// lowest free id.
    pub fn entry_for(&self, device: &DeviceId, name: &str) -> Result<Plug, String> {
        if !valid_name(name) {
            return Err("a name is 1 to 24 letters, digits, '-' or '_', and not a number".into());
        }
        if self
            .plugs
            .iter()
            .any(|p| p.name == name && p.device != *device)
        {
            return Err(format!("another plug is called {name}"));
        }
        let light_id = match self.plugs.iter().find(|p| p.device == *device) {
            Some(p) => p.light_id,
            None => (1..=MAX_LIGHT_ID)
                .find(|id| self.by_light_id(*id).is_none())
                .ok_or("no id left in the mesh")?,
        };
        Ok(Plug {
            light_id,
            device: *device,
            name: name.to_string(),
        })
    }

    /// The entry of a plug that already has an id.
    pub fn entry_with_id(
        &self,
        device: &DeviceId,
        name: &str,
        light_id: u8,
    ) -> Result<Plug, String> {
        let mut plug = self.entry_for(device, name)?;
        if self
            .plugs
            .iter()
            .any(|p| p.light_id == light_id && p.device != *device)
        {
            return Err(format!("id {light_id} is another plug's"));
        }
        plug.light_id = light_id;
        Ok(plug)
    }

    /// Adds a plug, in place of what was known of its device.
    pub fn insert(&mut self, plug: Plug) {
        self.plugs.retain(|p| p.device != plug.device);
        self.plugs.push(plug);
        self.plugs.sort_by_key(|p| p.light_id);
    }

    pub fn remove(&mut self, who: &str) -> Option<Plug> {
        let found = self.find(who)?.clone();
        self.plugs.retain(|p| p.light_id != found.light_id);
        Some(found)
    }

    pub fn rename(&mut self, who: &str, name: &str) -> Result<(), String> {
        let plug = self
            .find(who)
            .ok_or_else(|| format!("no plug {who}"))?
            .clone();
        let entry = self.entry_for(&plug.device, name)?;
        self.insert(entry);
        Ok(())
    }
}

/// A line of the TCP service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Help,
    List,
    /// Look for plugs without a key for so many seconds.
    Scan(u8),
    Pair {
        device: DeviceId,
        name: String,
    },
    /// Take over a plug another controller provisioned, with its key.
    Adopt {
        device: DeviceId,
        name: String,
        light_id: u8,
        key: fastcon::Key,
    },
    Status(String),
    Power {
        who: String,
        on: bool,
    },
    Rename {
        who: String,
        name: String,
    },
    Forget(String),
    Quit,
}

pub const HELP: &str = "\
list                   the plugs and their last reported state
on NAME, off NAME      switch a plug; answers with the state the plug reports
status NAME            ask a plug for its state
scan [SECONDS]         look for plugs that have no key yet (default 5 s)
pair DEVICE NAME       give the plug with this address the key, and a name
adopt DEVICE NAME ID KEY  take over a plug that already has an id and a key
                       (8 hex digits) from another controller; only while
                       the list is empty or the key is the same
rename NAME NEW        rename a plug
forget NAME            drop a plug from the list (the plug keeps its key)
quit
A plug is named by its name or by its id.";

pub fn parse_command(line: &str) -> Result<Option<Command>, String> {
    let words: Vec<&str> = line.split_whitespace().collect();
    Ok(Some(match words.as_slice() {
        [] => return Ok(None),
        ["help" | "?"] => Command::Help,
        ["list" | "status"] => Command::List,
        ["scan"] => Command::Scan(5),
        ["scan", s] => match s.parse() {
            Ok(n @ 1..=60) => Command::Scan(n),
            _ => return Err("scan takes 1 to 60 seconds".into()),
        },
        ["pair", device, name] => Command::Pair {
            device: parse_device(device).ok_or("a device is 12 hex digits, as scan prints it")?,
            name: name.to_string(),
        },
        ["adopt", device, name, id, key] => Command::Adopt {
            device: parse_device(device).ok_or("a device is 12 hex digits")?,
            name: name.to_string(),
            light_id: id
                .parse()
                .ok()
                .filter(|i| (1..=MAX_LIGHT_ID).contains(i))
                .ok_or("an id is 1 to 250")?,
            key: parse_key(key).ok_or("a key is 8 hex digits, none of its bytes 00")?,
        },
        ["status", who] => Command::Status(who.to_string()),
        [state @ ("on" | "off"), who] => Command::Power {
            who: who.to_string(),
            on: *state == "on",
        },
        ["rename", who, name] => Command::Rename {
            who: who.to_string(),
            name: name.to_string(),
        },
        ["forget", who] => Command::Forget(who.to_string()),
        ["quit" | "exit"] => Command::Quit,
        _ => return Err("unknown command or wrong arguments; try help".into()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: DeviceId = [0xa8, 0xdd, 0xec, 0x18, 0x0e, 0xa3];
    const B: DeviceId = [0xa8, 0xdd, 0xec, 0x18, 0x0e, 0xa4];

    fn two() -> Registry {
        let mut r = Registry::default();
        r.insert(r.entry_for(&A, "desk").unwrap());
        r.insert(r.entry_for(&B, "pi5").unwrap());
        r
    }

    #[test]
    fn stored_form_round_trips() {
        let r = two();
        assert_eq!(r.format(), "1,a8ddec180ea3,desk;2,a8ddec180ea4,pi5");
        assert_eq!(Registry::parse(&r.format()), r);
        assert_eq!(Registry::parse(""), Registry::default());
        assert_eq!(
            Registry::parse("x;1,a8ddec180ea3,desk;3,zz,bad")
                .plugs()
                .len(),
            1
        );
    }

    #[test]
    fn a_plug_is_named_by_name_or_id() {
        let r = two();
        assert_eq!(r.find("pi5").unwrap().light_id, 2);
        assert_eq!(r.find("1").unwrap().name, "desk");
        assert!(r.find("3").is_none());
    }

    #[test]
    fn ids_are_the_lowest_free_and_kept_by_a_known_device() {
        let mut r = two();
        r.remove("desk").unwrap();
        let c = [1, 2, 3, 4, 5, 6];
        assert_eq!(r.entry_for(&c, "lamp").unwrap().light_id, 1);
        // The same device again: its id, a new name.
        let again = r.entry_for(&B, "pi").unwrap();
        assert_eq!(again.light_id, 2);
        r.insert(again);
        assert_eq!(r.plugs().len(), 1);
        assert_eq!(r.find("2").unwrap().name, "pi");
    }

    #[test]
    fn names_are_checked() {
        let r = two();
        assert!(r.entry_for(&[0; 6], "desk").is_err());
        assert!(r.entry_for(&[0; 6], "12").is_err());
        assert!(r.entry_for(&[0; 6], "a b").is_err());
        assert!(r.entry_for(&[0; 6], "").is_err());
        assert!(r.entry_for(&A, "desk").is_ok());
    }

    #[test]
    fn rename_keeps_the_id() {
        let mut r = two();
        r.rename("pi5", "raspberry").unwrap();
        assert_eq!(r.find("raspberry").unwrap().light_id, 2);
        assert!(r.rename("raspberry", "desk").is_err());
        assert!(r.rename("nobody", "x").is_err());
    }

    #[test]
    fn commands() {
        assert_eq!(parse_command("  "), Ok(None));
        assert_eq!(
            parse_command("on desk"),
            Ok(Some(Command::Power {
                who: "desk".into(),
                on: true
            }))
        );
        assert_eq!(
            parse_command("off 2\r"),
            Ok(Some(Command::Power {
                who: "2".into(),
                on: false
            }))
        );
        assert_eq!(parse_command("scan"), Ok(Some(Command::Scan(5))));
        assert!(parse_command("scan 0").is_err());
        assert_eq!(
            parse_command("pair A8:DD:EC:18:0E:A3 desk"),
            Ok(Some(Command::Pair {
                device: A,
                name: "desk".into()
            }))
        );
        assert!(parse_command("pair a8ddec desk").is_err());
        assert!(parse_command("on").is_err());
        assert_eq!(
            parse_command("adopt a8ddec180ea3 desk 1 3a5c7e91"),
            Ok(Some(Command::Adopt {
                device: A,
                name: "desk".into(),
                light_id: 1,
                key: [0x3a, 0x5c, 0x7e, 0x91]
            }))
        );
        assert!(parse_command("adopt a8ddec180ea3 desk 1 c1bf8a00").is_err());
        assert!(parse_command("adopt a8ddec180ea3 desk 0 3a5c7e91").is_err());
    }

    #[test]
    fn an_adopted_plug_keeps_its_id() {
        let r = two();
        assert_eq!(r.entry_with_id(&[9; 6], "lamp", 7).unwrap().light_id, 7);
        assert!(r.entry_with_id(&[9; 6], "lamp", 2).is_err());
        assert_eq!(r.entry_with_id(&B, "pi5", 9).unwrap().light_id, 9);
    }
}
