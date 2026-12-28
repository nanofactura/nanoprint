//! Bluetooth Low Energy printers, through WinRT.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

use tokio::{
    sync::{Notify, mpsc},
    time::sleep,
};
use windows::{
    Devices::{
        Bluetooth::{
            Advertisement::{
                BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
                BluetoothLEAdvertisementWatcherStoppedEventArgs, BluetoothLEScanningMode,
            },
            BluetoothAddressType, BluetoothCacheMode, BluetoothError, BluetoothLEDevice,
            GenericAttributeProfile::{
                GattCharacteristic, GattCharacteristicProperties, GattCommunicationStatus,
                GattDeviceService, GattWriteOption,
            },
        },
        Enumeration::DeviceInformation,
    },
    Foundation::TypedEventHandler,
    Storage::Streams::DataWriter,
    core::{HSTRING, Ref},
};

use crate::printers::bluetooth::{
    Address, Device, Error, Kind,
    low_energy::{
        self, Characteristic, FIND_TIMEOUT, SCAN_TIME, Terms, choose, known, no_answer, not_found,
    },
    merge,
};

impl From<windows::core::Error> for Error {
    fn from(error: windows::core::Error) -> Self {
        Self::System(error.to_string())
    }
}

/// The BLE devices paired with this computer and those nearby that have a name or say they print.
pub async fn devices() -> Result<Vec<Device>, Error> {
    let (paired, nearby) = tokio::join!(paired(), nearby());
    Ok(merge(paired?, nearby?))
}

async fn paired() -> Result<Vec<Device>, Error> {
    let selector = BluetoothLEDevice::GetDeviceSelectorFromPairingState(true)?;
    let found = DeviceInformation::FindAllAsyncAqsFilter(&selector)?.await?;
    let ids: Vec<HSTRING> = found
        .into_iter()
        .filter_map(|info| info.Id().ok())
        .collect();
    let mut devices = Vec::new();
    for id in ids {
        // One that Windows cannot open is left out. This does not connect to it.
        if let Ok(device) = BluetoothLEDevice::FromIdAsync(&id)?.await {
            let address = address_of(device.BluetoothAddress()?);
            devices.push(Device {
                name: device.Name()?.to_string_lossy().trim().to_owned(),
                address,
                kind: kind_of(device.BluetoothAddressType().ok()),
                printer: false,
                likely: false,
            });
        }
    }
    Ok(devices)
}

/// What a device said of itself, over one or more announcements.
struct Seen {
    name: String,
    kind: Kind,
    printer: bool,
    likely: bool,
}

async fn nearby() -> Result<Vec<Device>, Error> {
    let seen = Arc::new(Mutex::new(HashMap::<u64, Seen>::new()));
    let mut scan = Scan::start({
        let seen = Arc::clone(&seen);
        move |announcement| {
            let name = announcement.Advertisement()?.LocalName()?.to_string_lossy();
            let services = announcement.Advertisement()?.ServiceUuids()?;
            let kind = kind_of(announcement.BluetoothAddressType().ok());
            let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
            let device = seen
                .entry(announcement.BluetoothAddress()?)
                .or_insert_with(|| Seen {
                    name: String::new(),
                    kind,
                    printer: false,
                    likely: false,
                });
            // The name and the services often come in separate announcements.
            if !name.trim().is_empty() {
                name.trim().clone_into(&mut device.name);
            }
            for service in services
                .into_iter()
                .filter_map(|service| known(service.to_u128()))
            {
                device.likely = true;
                device.printer |= service.of_printers;
            }
            Ok(())
        }
    })?;
    tokio::select! {
        () = sleep(SCAN_TIME) => {}
        error = scan.interrupted() => return Err(error),
    }
    drop(scan);
    let seen = std::mem::take(&mut *seen.lock().unwrap_or_else(PoisonError::into_inner));
    let all = seen.len();
    let devices: Vec<_> = seen
        .into_iter()
        .filter(|(_, device)| device.likely || !device.name.is_empty())
        .map(|(number, device)| Device {
            name: device.name,
            address: address_of(number),
            kind: device.kind,
            printer: device.printer,
            likely: device.likely,
        })
        .collect();
    log::info!(
        "found {all} Bluetooth Low Energy devices nearby, {} with a name or a print service",
        devices.len()
    );
    Ok(devices)
}

/// Listens to the announcements of nearby devices until dropped.
struct Scan {
    watcher: BluetoothLEAdvertisementWatcher,
    /// Why Windows stopped listening, when it did so by itself.
    stopped: mpsc::UnboundedReceiver<BluetoothError>,
}

impl Scan {
    fn start(
        heard: impl Fn(&BluetoothLEAdvertisementReceivedEventArgs) -> windows::core::Result<()>
        + Send
        + 'static,
    ) -> Result<Self, Error> {
        let watcher = BluetoothLEAdvertisementWatcher::new()?;
        // Asks each device for the rest of its announcement, where many carry their name.
        watcher.SetScanningMode(BluetoothLEScanningMode::Active)?;
        watcher.Received(&TypedEventHandler::new(
            move |_, announcement: Ref<'_, BluetoothLEAdvertisementReceivedEventArgs>| {
                match announcement.as_ref() {
                    Some(announcement) => heard(announcement),
                    None => Ok(()),
                }
            },
        ))?;
        let (tell, stopped) = mpsc::unbounded_channel();
        watcher.Stopped(&TypedEventHandler::new(
            move |_, event: Ref<'_, BluetoothLEAdvertisementWatcherStoppedEventArgs>| {
                if let Some(event) = event.as_ref() {
                    // Nobody waits for it once the scan ends.
                    let _ = tell.send(event.Error()?);
                }
                Ok(())
            },
        ))?;
        watcher.Start()?;
        Ok(Self { watcher, stopped })
    }

    /// Waits until Windows stops listening by itself, which it does at once without Bluetooth.
    async fn interrupted(&mut self) -> Error {
        match self.stopped.recv().await {
            Some(BluetoothError::RadioNotAvailable) | None => Error::Unavailable,
            Some(error) => Error::System(format!("Windows stopped the search: {error:?}")),
        }
    }
}

impl Drop for Scan {
    fn drop(&mut self) {
        if let Err(error) = self.watcher.Stop() {
            log::debug!("could not stop looking for Bluetooth devices: {error}");
        }
    }
}

/// Sends `data` over a new connection to the printer.
pub async fn send(address: Address, kind: Kind, data: &[u8]) -> Result<(), Error> {
    low_energy::print(&mut Printer { address, kind }, data).await
}

struct Printer {
    address: Address,
    kind: Kind,
}

impl low_energy::Printer for Printer {
    type Outlet = Printing;

    async fn reach(&mut self) -> Result<Option<Printing>, Error> {
        Connection::open(self.address, self.kind)
            .await?
            .printing()
            .await
    }

    async fn find(&mut self) -> Result<(), Error> {
        let address = self.address.number();
        let found = Arc::new(Notify::new());
        let mut scan = Scan::start({
            let found = Arc::clone(&found);
            move |announcement| {
                if announcement.BluetoothAddress()? == address {
                    found.notify_one();
                }
                Ok(())
            }
        })?;
        tokio::select! {
            () = found.notified() => Ok(()),
            error = scan.interrupted() => Err(error),
            () = sleep(FIND_TIMEOUT) => Err(not_found()),
        }
    }
}

/// A connection to a device, closed when dropped.
struct Connection {
    device: BluetoothLEDevice,
    services: Vec<GattDeviceService>,
}

impl Connection {
    async fn open(address: Address, kind: Kind) -> Result<Self, Error> {
        let address = address.number();
        let of_type = |address_type| {
            BluetoothLEDevice::FromBluetoothAddressWithBluetoothAddressTypeAsync(
                address,
                address_type,
            )
        };
        let device = match kind {
            Kind::LowEnergyRandom => of_type(BluetoothAddressType::Random),
            // Windows goes by the devices it saw.
            Kind::LowEnergyUnknown => BluetoothLEDevice::FromBluetoothAddressAsync(address),
            Kind::Classic | Kind::LowEnergy => of_type(BluetoothAddressType::Public),
        }?
        .await
        .map_err(|_| Error::System("Windows does not know the device".into()))?;
        let mut connection = Self {
            device,
            services: Vec::new(),
        };
        // Asking the device itself, not what Windows remembers of it, makes Windows connect.
        let result = connection
            .device
            .GetGattServicesWithCacheModeAsync(BluetoothCacheMode::Uncached)?
            .await?;
        check(result.Status()?)?;
        connection.services = result.Services()?.into_iter().collect();
        Ok(connection)
    }

    /// Where to write the bytes to print.
    async fn printing(self) -> Result<Option<Printing>, Error> {
        let mut found = Vec::new();
        for service in &self.services {
            let uuid = service.Uuid()?.to_u128();
            let result = service
                .GetCharacteristicsWithCacheModeAsync(BluetoothCacheMode::Uncached)?
                .await?;
            match result.Status()? {
                GattCommunicationStatus::Success => {}
                // The printer is gone: the rest would not answer either.
                GattCommunicationStatus::Unreachable => return Err(no_answer()),
                // Windows keeps some services to itself, and a printer may refuse to describe
                // one that is not for printing.
                _ => continue,
            }
            let characteristics: Vec<_> = result.Characteristics()?.into_iter().collect();
            for characteristic in characteristics {
                let properties = characteristic.CharacteristicProperties()?;
                found.push(Characteristic {
                    service: uuid,
                    uuid: characteristic.Uuid()?.to_u128(),
                    confirms: properties.contains(GattCharacteristicProperties::Write),
                    writable: properties.contains(GattCharacteristicProperties::Write)
                        || properties.contains(GattCharacteristicProperties::WriteWithoutResponse),
                    handle: characteristic,
                });
            }
        }
        let Some(chosen) = choose(&found) else {
            return Ok(None);
        };
        let most = chosen.handle.Service()?.Session()?.MaxPduSize()?;
        Ok(Some(Printing {
            terms: chosen.terms(usize::from(most.saturating_sub(3))),
            characteristic: chosen.handle.clone(),
            _connection: self,
        }))
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // The device disconnects once everything that uses it is closed.
        for service in &self.services {
            let _ = service.Close();
        }
        let _ = self.device.Close();
    }
}

/// How a printer takes the bytes to print.
struct Printing {
    terms: Terms,
    characteristic: GattCharacteristic,
    /// Open while it prints.
    _connection: Connection,
}

impl low_energy::Outlet for Printing {
    fn terms(&self) -> Terms {
        self.terms
    }

    async fn write(&mut self, piece: &[u8]) -> Result<(), Error> {
        let option = if self.terms.confirms {
            GattWriteOption::WriteWithResponse
        } else {
            GattWriteOption::WriteWithoutResponse
        };
        let writer = DataWriter::new()?;
        writer.WriteBytes(piece)?;
        let written = self
            .characteristic
            .WriteValueWithOptionAsync(&writer.DetachBuffer()?, option)?;
        check(written.await?)
    }
}

fn check(status: GattCommunicationStatus) -> Result<(), Error> {
    match status {
        GattCommunicationStatus::Success => Ok(()),
        GattCommunicationStatus::Unreachable => Err(no_answer()),
        GattCommunicationStatus::AccessDenied => {
            Err(Error::System("Windows denied access to the printer".into()))
        }
        _ => Err(Error::System("the printer refused the data".into())),
    }
}

fn address_of(number: u64) -> Address {
    let [_, _, address @ ..] = number.to_be_bytes();
    Address::Device(address)
}

/// Windows before version 2004 does not say the type of an announcement's address.
fn kind_of(address_type: Option<BluetoothAddressType>) -> Kind {
    match address_type {
        Some(BluetoothAddressType::Public) => Kind::LowEnergy,
        Some(BluetoothAddressType::Random) => Kind::LowEnergyRandom,
        _ => Kind::LowEnergyUnknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_that_windows_did_not_say_the_type_of_an_address() {
        assert_eq!(kind_of(Some(BluetoothAddressType::Public)), Kind::LowEnergy);
        assert_eq!(
            kind_of(Some(BluetoothAddressType::Random)),
            Kind::LowEnergyRandom
        );
        assert_eq!(kind_of(None), Kind::LowEnergyUnknown);
    }

    #[test]
    fn converts_addresses_both_ways() {
        let address: Address = "00:11:22:AA:BB:CC".parse().unwrap();
        assert_eq!(address.number(), 0x0011_22aa_bbcc);
        assert_eq!(address_of(address.number()), address);
    }

    /// With or without Bluetooth on this computer, Windows answers from any thread.
    #[tokio::test]
    async fn asks_windows_for_the_paired_devices() {
        paired().await.unwrap();
    }
}
