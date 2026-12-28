//! Bluetooth Low Energy (BLE) printers, through WinRT. BLE has no serial port: each printer has a
//! service with a characteristic that takes the bytes to print, a few at a time. The services are
//! not standard, but nearly every receipt printer uses one of a few ([`SERVICES`]). Most of these
//! printers cannot be paired, so NanoPrint looks for the ones nearby while the user adds one.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use tokio::{
    sync::Notify,
    time::{sleep, timeout},
};
use windows::{
    Devices::{
        Bluetooth::{
            Advertisement::{
                BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
                BluetoothLEAdvertisementWatcherStatus, BluetoothLEScanningMode,
            },
            BluetoothAddressType, BluetoothCacheMode, BluetoothLEDevice,
            GenericAttributeProfile::{
                GattCharacteristic, GattCharacteristicProperties, GattCommunicationStatus,
                GattDeviceService, GattWriteOption,
            },
        },
        Enumeration::DeviceInformation,
    },
    Foundation::TypedEventHandler,
    Storage::Streams::DataWriter,
    core::{GUID, HSTRING, Ref},
};

use super::{Address, CLOSE_DELAY, Device, Error, Kind, merge};

/// The services that take ESC/POS bytes, each with its usual characteristic, in order of
/// preference: a printer often has several. NanoPrint writes to no other service, as it cannot know
/// what that would do to the device.
const SERVICES: [(GUID, GUID); 8] = [
    // The one most receipt printers have.
    (short(0x18f0), short(0x2af1)),
    // The serial port of Microchip's (ISSC) modules, in Epson's portable printers among others.
    (
        GUID::from_u128(0x4953_5343_fe7d_4ae5_8fa9_9faf_d205_e455),
        GUID::from_u128(0x4953_5343_8841_43f4_a8d4_ecbe_3472_9bb3),
    ),
    (
        GUID::from_u128(0xe781_0a71_73ae_499d_8c15_faa9_aef0_c3f2),
        GUID::from_u128(0xbef8_d6c9_9c21_4c9e_b632_bd58_c100_9f9f),
    ),
    (short(0xff00), short(0xff02)),
    // Serial ports of generic modules.
    (short(0xfff0), short(0xfff2)),
    (short(0xffe0), short(0xffe1)),
    (short(0xffe5), short(0xffe9)),
    // Nordic's serial port.
    (
        GUID::from_u128(0x6e40_0001_b5a3_f393_e0a9_e50e_24dc_ca9e),
        GUID::from_u128(0x6e40_0002_b5a3_f393_e0a9_e50e_24dc_ca9e),
    ),
];

/// How long to look for devices when the user adds a printer. Printers announce themselves once or
/// twice a second.
const SCAN_TIME: Duration = Duration::from_secs(5);
/// How long to look for a printer the user added that does not answer.
const FIND_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for the printer to connect and say what services it has. Windows itself gives
/// up on one that is off after 7 seconds.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the printer may take to take in each piece of a job. BLE is slow (a few KB per second),
/// so a long job that advances is not cut short.
const PIECE_TIMEOUT: Duration = Duration::from_secs(10);
/// The most bytes sent at a time, when the printer takes that many: common printers are known to
/// work with it.
const PIECE: usize = 100;
/// What every BLE connection takes at a time: 23 bytes, less 3 of the protocol's own.
const SMALLEST_PIECE: usize = 20;
/// The most bytes per second for printers that do not confirm each piece, which lose what arrives
/// faster than they take it. A common 58 mm printer (`POS58-B`) takes about 3 KB per second.
const UNCONFIRMED_RATE: u32 = 3_000;

/// A UUID of the short form the Bluetooth specification assigns.
const fn short(uuid: u16) -> GUID {
    GUID::from_u128(((uuid as u128) << 96) | 0x0000_0000_0000_1000_8000_0080_5f9b_34fb)
}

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
                name: name_or(&device.Name()?, address),
                address,
                kind: kind_of(device.BluetoothAddressType().ok()),
                printer: false,
            });
        }
    }
    Ok(devices)
}

/// What a device said of itself, over one or more announcements.
struct Seen {
    name: HSTRING,
    kind: Kind,
    prints: bool,
}

async fn nearby() -> Result<Vec<Device>, Error> {
    let seen = Arc::new(Mutex::new(HashMap::<u64, Seen>::new()));
    let scan = Scan::start({
        let seen = Arc::clone(&seen);
        move |announcement| {
            let name = announcement.Advertisement()?.LocalName()?;
            let services = announcement.Advertisement()?.ServiceUuids()?;
            let kind = kind_of(announcement.BluetoothAddressType().ok());
            let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
            let device = seen
                .entry(announcement.BluetoothAddress()?)
                .or_insert_with(|| Seen {
                    name: HSTRING::new(),
                    kind,
                    prints: false,
                });
            // The name and the services often come in separate announcements.
            if !name.is_empty() {
                device.name = name;
            }
            device.prints |= services.into_iter().any(|service| prints(&service));
            Ok(())
        }
    })?;
    sleep(SCAN_TIME).await;
    if scan.0.Status()? != BluetoothLEAdvertisementWatcherStatus::Started {
        log::warn!("Windows stopped looking for Bluetooth Low Energy devices");
    }
    drop(scan);
    let seen = std::mem::take(&mut *seen.lock().unwrap_or_else(PoisonError::into_inner));
    let all = seen.len();
    let devices: Vec<_> = seen
        .into_iter()
        .filter(|(_, device)| device.prints || !device.name.is_empty())
        .map(|(number, device)| {
            let address = address_of(number);
            Device {
                name: name_or(&device.name, address),
                address,
                kind: device.kind,
                printer: device.prints,
            }
        })
        .collect();
    log::info!(
        "found {all} Bluetooth Low Energy devices nearby, {} with a name or a print service",
        devices.len()
    );
    Ok(devices)
}

/// Listens to the announcements of nearby devices until dropped.
struct Scan(BluetoothLEAdvertisementWatcher);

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
        watcher.Start()?;
        Ok(Self(watcher))
    }
}

impl Drop for Scan {
    fn drop(&mut self) {
        if let Err(error) = self.0.Stop() {
            log::debug!("could not stop looking for Bluetooth devices: {error}");
        }
    }
}

/// Sends `data` over a new connection to the printer.
pub async fn send(address: Address, kind: Kind, data: &[u8]) -> Result<(), Error> {
    let printer = match timeout(CONNECT_TIMEOUT, Connection::open(address, kind)).await {
        Ok(Ok(printer)) => printer,
        // Windows forgets the devices that are not paired, and only opens those it saw lately. A
        // first try can also fail by itself.
        failed => {
            if let Ok(Err(error)) = failed {
                log::info!("looking for the Bluetooth printer at {address}: {error}");
            }
            find(address).await?;
            timeout(CONNECT_TIMEOUT, Connection::open(address, kind))
                .await
                .map_err(|_| no_answer())??
        }
    };
    printer.print(data).await?;
    sleep(CLOSE_DELAY).await;
    Ok(())
}

fn no_answer() -> Error {
    Error::System("the printer did not answer".into())
}

/// Waits until the device at `address` announces itself.
async fn find(address: Address) -> Result<(), Error> {
    let found = Arc::new(Notify::new());
    let _scan = Scan::start({
        let found = Arc::clone(&found);
        move |announcement| {
            if announcement.BluetoothAddress()? == address.number() {
                found.notify_one();
            }
            Ok(())
        }
    })?;
    timeout(FIND_TIMEOUT, found.notified()).await.map_err(|_| {
        Error::System("the printer is off, far away or connected to another device".into())
    })
}

/// A connection to a device, closed when dropped.
struct Connection {
    device: BluetoothLEDevice,
    services: Vec<GattDeviceService>,
}

impl Connection {
    async fn open(address: Address, kind: Kind) -> Result<Self, Error> {
        let address_type = if kind == Kind::LowEnergyRandom {
            BluetoothAddressType::Random
        } else {
            BluetoothAddressType::Public
        };
        let device = BluetoothLEDevice::FromBluetoothAddressWithBluetoothAddressTypeAsync(
            address.number(),
            address_type,
        )?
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

    async fn print(&self, data: &[u8]) -> Result<(), Error> {
        let mut printing = self.characteristic().await?;
        let (piece, confirms) = (printing.piece, printing.confirms);
        send_pieces(&mut printing, data, piece, confirms).await
    }

    /// Where to write the bytes to print.
    async fn characteristic(&self) -> Result<Printing, Error> {
        let mut found = Vec::new();
        for service in &self.services {
            let uuid = service.Uuid()?;
            let result = service
                .GetCharacteristicsWithCacheModeAsync(BluetoothCacheMode::Uncached)?
                .await?;
            // Windows keeps some services to itself.
            if check(result.Status()?).is_err() {
                continue;
            }
            let characteristics: Vec<_> = result.Characteristics()?.into_iter().collect();
            for characteristic in characteristics {
                let properties = characteristic.CharacteristicProperties()?;
                found.push(Characteristic {
                    service: uuid,
                    uuid: characteristic.Uuid()?,
                    confirms: properties.contains(GattCharacteristicProperties::Write),
                    writable: properties.contains(GattCharacteristicProperties::Write)
                        || properties.contains(GattCharacteristicProperties::WriteWithoutResponse),
                    handle: characteristic,
                });
            }
        }
        let Some(chosen) = choose(&found) else {
            // What is needed to support it.
            for known in &found {
                log::info!(
                    "Bluetooth service {:?}, characteristic {:?}, writable: {}",
                    known.service,
                    known.uuid,
                    known.writable
                );
            }
            return Err(Error::System(
                "it has no Bluetooth print service that NanoPrint knows".into(),
            ));
        };
        let most = chosen.handle.Service()?.Session()?.MaxPduSize()?;
        let piece = usize::from(most.saturating_sub(3)).clamp(SMALLEST_PIECE, PIECE);
        log::info!(
            "printing over Bluetooth service {:?}, characteristic {:?}, {piece} bytes at a time, \
             confirmed: {}",
            chosen.service,
            chosen.uuid,
            chosen.confirms
        );
        Ok(Printing {
            characteristic: chosen.handle.clone(),
            confirms: chosen.confirms,
            piece,
        })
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

/// What takes the bytes to print. Tests simulate it.
trait Outlet {
    /// Hands over one piece. Ends when the printer confirms it, if it does.
    fn write(&mut self, piece: &[u8]) -> impl Future<Output = Result<(), Error>> + Send;
}

/// Sends `data`, at most `size` bytes at a time. A printer that `confirms` each piece sets the pace;
/// for the others it is [`UNCONFIRMED_RATE`]. A failure ends the job: sending a piece again could
/// print it twice.
async fn send_pieces(
    outlet: &mut impl Outlet,
    data: &[u8],
    size: usize,
    confirms: bool,
) -> Result<(), Error> {
    let pause = Duration::from_secs(1) * u32::try_from(size).unwrap_or(u32::MAX) / UNCONFIRMED_RATE;
    for piece in data.chunks(size) {
        timeout(PIECE_TIMEOUT, outlet.write(piece))
            .await
            .map_err(|_| Error::System("the printer stopped taking data".into()))??;
        if !confirms {
            sleep(pause).await;
        }
    }
    Ok(())
}

/// How a printer takes the bytes to print.
struct Printing {
    characteristic: GattCharacteristic,
    /// Whether the printer confirms each piece, which also keeps the sender at its pace.
    confirms: bool,
    piece: usize,
}

impl Outlet for Printing {
    async fn write(&mut self, piece: &[u8]) -> Result<(), Error> {
        let option = if self.confirms {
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

/// A characteristic of a device. `H` is Windows's object, which tests do without.
struct Characteristic<H> {
    service: GUID,
    uuid: GUID,
    confirms: bool,
    writable: bool,
    handle: H,
}

/// The characteristic that prints: that of the first of [`SERVICES`] the device has. Some printers
/// use another characteristic in the same service.
fn choose<H>(found: &[Characteristic<H>]) -> Option<&Characteristic<H>> {
    SERVICES.iter().find_map(|(service, usual)| {
        let mut writable = found
            .iter()
            .filter(|known| known.service == *service && known.writable);
        let first = writable.clone().next();
        writable.find(|known| known.uuid == *usual).or(first)
    })
}

fn prints(service: &GUID) -> bool {
    SERVICES.iter().any(|(known, _)| known == service)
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
    Address(address)
}

/// Windows before version 2004 does not say the type of an announcement's address.
fn kind_of(address_type: Option<BluetoothAddressType>) -> Kind {
    if address_type == Some(BluetoothAddressType::Random) {
        Kind::LowEnergyRandom
    } else {
        Kind::LowEnergy
    }
}

fn name_or(name: &HSTRING, address: Address) -> String {
    let name = name.to_string_lossy();
    if name.trim().is_empty() {
        address.to_string()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::Instant;

    use super::*;

    fn characteristic(service: u16, uuid: u16, writable: bool) -> Characteristic<()> {
        Characteristic {
            service: short(service),
            uuid: short(uuid),
            confirms: false,
            writable,
            handle: (),
        }
    }

    #[test]
    fn expands_short_uuids() {
        let expected = GUID::from_u128(0x0000_18f0_0000_1000_8000_0080_5f9b_34fb);
        assert_eq!(short(0x18f0), expected);
    }

    #[test]
    fn chooses_the_usual_print_characteristic() {
        let found = [
            characteristic(0x1800, 0x2a00, true), // The device's name, which can be written.
            characteristic(0xff00, 0xff02, true),
            characteristic(0x18f0, 0x2af0, false),
            characteristic(0x18f0, 0x2af2, true),
            characteristic(0x18f0, 0x2af1, true),
        ];
        assert_eq!(choose(&found).unwrap().uuid, short(0x2af1));
    }

    #[test]
    fn takes_another_characteristic_of_a_known_service() {
        let found = [
            characteristic(0xff00, 0xff01, false),
            characteristic(0xff00, 0xff03, true),
        ];
        assert_eq!(choose(&found).unwrap().uuid, short(0xff03));
    }

    #[test]
    fn never_writes_to_a_service_it_does_not_know() {
        let found = [
            characteristic(0x1800, 0x2a00, true),
            // A "cat" printer, which does not understand ESC/POS.
            characteristic(0xae30, 0xae01, true),
        ];
        assert!(choose(&found).is_none());
        assert!(!prints(&short(0xae30)) && prints(&short(0x18f0)));
    }

    /// A job of about 9 KB, a long ticket, with no two pieces alike.
    fn long_ticket() -> Vec<u8> {
        (0..4_500_u16).flat_map(u16::to_le_bytes).collect()
    }

    /// A simulated printer: says how long it takes to take in a piece, and how that ends.
    struct Simulated<F>(F);

    impl<F: FnMut(&[u8]) -> (Duration, Result<(), Error>)> Outlet for Simulated<F> {
        fn write(&mut self, piece: &[u8]) -> impl Future<Output = Result<(), Error>> + Send {
            let (delay, result) = (self.0)(piece);
            async move {
                sleep(delay).await;
                result
            }
        }
    }

    /// The printer takes 3,000 bytes per second out of a small memory, and loses without a word the
    /// pieces that do not fit.
    #[tokio::test(start_paused = true)]
    async fn a_printer_that_does_not_confirm_loses_nothing() {
        const MEMORY: usize = 256;
        let ticket = long_ticket();
        for size in [SMALLEST_PIECE, 64, PIECE] {
            let (mut received, mut waiting, mut last) = (Vec::new(), 0_usize, Instant::now());
            let mut printer = Simulated(|piece: &[u8]| {
                let taken = usize::try_from(last.elapsed().as_millis()).unwrap() * 3;
                last = Instant::now();
                waiting = waiting.saturating_sub(taken);
                if waiting + piece.len() <= MEMORY {
                    waiting += piece.len();
                    received.extend_from_slice(piece);
                }
                (Duration::ZERO, Ok(()))
            });
            send_pieces(&mut printer, &ticket, size, false)
                .await
                .unwrap();
            assert!(received == ticket, "lost data in pieces of {size}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_printer_that_confirms_sets_the_pace() {
        let ticket = long_ticket();
        let start = Instant::now();
        let mut received = Vec::new();
        let mut printer = Simulated(|piece: &[u8]| {
            received.extend_from_slice(piece);
            (Duration::from_millis(5), Ok(()))
        });
        send_pieces(&mut printer, &ticket, PIECE, true)
            .await
            .unwrap();
        assert_eq!(received, ticket);
        assert_eq!(start.elapsed(), Duration::from_millis(5) * 90);
    }

    #[tokio::test(start_paused = true)]
    async fn sends_nothing_after_a_piece_fails() {
        let mut pieces = 0;
        let mut printer = Simulated(|_: &[u8]| {
            pieces += 1;
            let result = if pieces == 3 {
                Err(no_answer())
            } else {
                Ok(())
            };
            (Duration::ZERO, result)
        });
        let result = send_pieces(&mut printer, &long_ticket(), PIECE, true).await;
        assert!(result.is_err());
        assert_eq!(pieces, 3);
    }

    /// A printer without paper stops confirming; one that is only slow gets the whole job.
    #[tokio::test(start_paused = true)]
    async fn gives_up_on_a_printer_that_stops_but_not_on_a_slow_one() {
        let ticket = long_ticket();
        let mut slow = Simulated(|_: &[u8]| (PIECE_TIMEOUT / 2, Ok(())));
        send_pieces(&mut slow, &ticket, PIECE, true).await.unwrap();

        let start = Instant::now();
        let mut stopped = Simulated(|_: &[u8]| (PIECE_TIMEOUT * 2, Ok(())));
        let result = send_pieces(&mut stopped, &ticket, PIECE, true).await;
        assert!(result.is_err());
        assert_eq!(start.elapsed(), PIECE_TIMEOUT);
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
