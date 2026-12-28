//! Bluetooth printers the user adds. The bytes go to the printer as they are, with no queue, driver
//! or COM port in between: over the Serial Port Profile (RFCOMM) to classic Bluetooth printers, or,
//! on Windows, to those with Bluetooth Low Energy ([`low_energy`]). Classic ones have to be paired
//! first, in the system's settings. Web pages only see the printer's name.

// Where Bluetooth is not supported, nothing makes a `Device` or waits for a printer.
#![cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod low_energy;
#[cfg(not(any(windows, target_os = "linux")))]
mod unsupported;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as system;
#[cfg(not(any(windows, target_os = "linux")))]
use unsupported as system;
#[cfg(windows)]
use windows as system;

use std::{fmt, str::FromStr, time::Duration};

use serde::{Deserialize, Serialize};

use super::check_name;
use crate::server::Printer;

/// How long a classic printer may take to take in a whole job (a slow printer with a small buffer reads
/// as it prints, and one without paper may stop reading).
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the connection stays open once the job is sent. The Bluetooth module of many printers
/// hands the data over to the printer as it goes, and drops what is left when the connection ends:
/// the end of the ticket and its cut would be lost.
const CLOSE_DELAY: Duration = Duration::from_secs(2);

/// The address that identifies a Bluetooth device, written `00:11:22:AA:BB:CC`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Address([u8; 6]);

#[cfg(windows)]
impl Address {
    /// As Windows takes it.
    fn number(self) -> u64 {
        self.0
            .iter()
            .fold(0, |number, byte| number << 8 | u64::from(*byte))
    }
}

/// How to connect to a device.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    #[default]
    Classic,
    /// Bluetooth Low Energy, with an address of its manufacturer.
    LowEnergy,
    /// Bluetooth Low Energy, with an address the device made up. Connecting needs to know which.
    LowEnergyRandom,
}

impl FromStr for Address {
    type Err = Invalid;

    fn from_str(text: &str) -> Result<Self, Invalid> {
        let mut bytes = [0; 6];
        // Checked first: `from_str_radix` also takes a sign.
        if text.len() != 17 || !text.bytes().all(|b| b.is_ascii_hexdigit() || b == b':') {
            return Err(Invalid::Address);
        }
        let mut parts = text.split(':');
        for byte in &mut bytes {
            *byte = parts
                .next()
                .filter(|part| part.len() == 2)
                .and_then(|part| u8::from_str_radix(part, 16).ok())
                .ok_or(Invalid::Address)?;
        }
        Ok(Self(bytes))
    }
}

impl TryFrom<String> for Address {
    type Error = Invalid;

    fn try_from(text: String) -> Result<Self, Invalid> {
        text.parse()
    }
}

impl From<Address> for String {
    fn from(address: Address) -> Self {
        address.to_string()
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, byte) in self.0.iter().enumerate() {
            let separator = if index == 0 { "" } else { ":" };
            write!(f, "{separator}{byte:02X}")?;
        }
        Ok(())
    }
}

/// A Bluetooth printer the user added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BluetoothPrinter {
    pub name: String,
    pub address: Address,
    #[serde(default)]
    pub kind: Kind,
}

impl BluetoothPrinter {
    /// As web pages see it: without its address, which would identify this computer's printer
    /// across sites.
    pub fn printer(&self) -> Printer {
        Printer {
            name: self.name.clone(),
            driver: None,
            connection: Some("Bluetooth".into()),
            default: false,
        }
    }
}

/// Why a printer cannot be added. Each is a `UiError` code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Invalid {
    #[error("invalid printer name")]
    Name,
    #[error("invalid Bluetooth address")]
    Address,
}

impl Invalid {
    pub fn code(self) -> &'static str {
        match self {
            Self::Name => "printer_name_invalid",
            Self::Address => "bluetooth_address_invalid",
        }
    }
}

/// The printer to add, with its name trimmed.
pub fn check(name: &str, address: &str, kind: Kind) -> Result<BluetoothPrinter, Invalid> {
    Ok(BluetoothPrinter {
        name: check_name(name).ok_or(Invalid::Name)?,
        address: address.parse()?,
        kind,
    })
}

/// A device paired with this computer or nearby, as the Printers tab lists it. Mirrors `BluetoothDevice` in
/// `src/lib/agent.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Device {
    pub name: String,
    pub address: Address,
    pub kind: Kind,
    /// Whether it says it is a printer. Some printers do not.
    pub printer: bool,
}

/// Whether a Class of Device is that of a printer: major class Imaging, with the Printer bit
/// (Bluetooth Assigned Numbers, section 2.8).
fn is_printer(class: u32) -> bool {
    const MAJOR_CLASS: u32 = 0x1f00;
    const IMAGING: u32 = 0x0600;
    const PRINTER: u32 = 0x0080;
    class & MAJOR_CLASS == IMAGING && class & PRINTER != 0
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The computer has no Bluetooth, it is off, or NanoPrint does not support it on this system.
    #[error("Bluetooth is not available")]
    Unavailable,
    #[error("{0}")]
    System(String),
}

/// Adds `more` to `devices`. A device that is in both stays as it was, unless only the new entry
/// says that it is a printer.
#[cfg(any(windows, test))]
fn merge(mut devices: Vec<Device>, more: Vec<Device>) -> Vec<Device> {
    for device in more {
        match devices
            .iter_mut()
            .find(|known| known.address == device.address)
        {
            None => devices.push(device),
            Some(known) if device.printer && !known.printer => {
                known.kind = device.kind;
                known.printer = true;
            }
            Some(_) => {}
        }
    }
    devices
}

/// The devices a printer can be added from, those that say they are printers first: the ones paired
/// with this computer and, on Windows, those with Bluetooth Low Energy nearby, which takes some
/// seconds.
pub async fn devices() -> Result<Vec<Device>, Error> {
    let mut devices = system::devices().await?;
    devices.sort_by_key(|device| (!device.printer, device.name.to_lowercase()));
    Ok(devices)
}

/// Sends `data` to `printer` as one job, over a connection of its own.
pub async fn send(printer: &BluetoothPrinter, data: Vec<u8>) -> Result<(), Error> {
    system::send(printer, data).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_writes_addresses() {
        let address: Address = "00:11:22:aa:Bb:CC".parse().unwrap();
        assert_eq!(address.to_string(), "00:11:22:AA:BB:CC");
        for text in [
            "",
            "00:11:22:AA:BB",
            "00:11:22:AA:BB:CC:DD",
            "00-11-22-AA-BB-CC",
            "0:011:22:AA:BB:CC",
            "+0:11:22:AA:BB:CC",
            "00:11:22:AA:BB:GG",
            " 00:11:22:AA:BB:CC",
        ] {
            assert_eq!(text.parse::<Address>(), Err(Invalid::Address), "{text}");
        }
    }

    #[test]
    fn checks_the_name_and_the_address() {
        let printer = check(" Delivery ", "00:11:22:AA:BB:CC", Kind::Classic).unwrap();
        assert_eq!(printer.name, "Delivery");
        assert_eq!(
            check(" ", "00:11:22:AA:BB:CC", Kind::Classic),
            Err(Invalid::Name)
        );
        assert_eq!(
            check("Delivery", "COM5", Kind::Classic),
            Err(Invalid::Address)
        );
    }

    #[test]
    fn is_stored_with_a_readable_address() {
        let printer = check("Delivery", "00:11:22:AA:BB:CC", Kind::LowEnergyRandom).unwrap();
        let json = serde_json::to_string(&printer).unwrap();
        assert_eq!(
            json,
            r#"{"name":"Delivery","address":"00:11:22:AA:BB:CC","kind":"lowEnergyRandom"}"#
        );
        assert_eq!(
            serde_json::from_str::<BluetoothPrinter>(&json).unwrap(),
            printer
        );
        assert!(
            serde_json::from_str::<BluetoothPrinter>(r#"{"name":"x","address":"COM5"}"#).is_err()
        );
    }

    #[test]
    fn keeps_the_address_from_web_pages() {
        let printer = check("Delivery", "00:11:22:AA:BB:CC", Kind::Classic)
            .unwrap()
            .printer();
        assert_eq!(printer.connection.as_deref(), Some("Bluetooth"));
    }

    #[test]
    fn lists_a_device_once() {
        let device = |name: &str, last: u8, kind, printer| Device {
            name: name.into(),
            address: Address([0, 0, 0, 0, 0, last]),
            kind,
            printer,
        };
        let merged = merge(
            vec![
                device("Classic printer", 1, Kind::Classic, true),
                device("Printer", 2, Kind::Classic, false),
                device("Headset", 3, Kind::Classic, false),
            ],
            vec![
                device("LE", 1, Kind::LowEnergy, true),
                device("LE", 2, Kind::LowEnergy, true),
                device("LE", 3, Kind::LowEnergy, false),
                device("New", 4, Kind::LowEnergy, false),
            ],
        );
        assert_eq!(
            merged,
            [
                device("Classic printer", 1, Kind::Classic, true),
                device("Printer", 2, Kind::LowEnergy, true),
                device("Headset", 3, Kind::Classic, false),
                device("New", 4, Kind::LowEnergy, false),
            ]
        );
    }

    #[test]
    fn tells_printers_by_their_class() {
        assert!(is_printer(0x04_0680)); // The usual class of receipt printers.
        assert!(!is_printer(0x04_0620)); // A camera.
        assert!(!is_printer(0x24_0404)); // A headset.
        assert!(!is_printer(0x00_0580)); // A mouse, which also has bit 7.
        assert!(!is_printer(0));
    }
}
