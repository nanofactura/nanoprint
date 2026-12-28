//! Bluetooth through BlueZ, the Linux Bluetooth service, over D-Bus: NanoPrint registers as a
//! client of the Serial Port Profile, asks BlueZ to connect it to the printer, and gets the
//! connection's socket.
// zbus's `interface` macro reads every argument, also those a method ignores.
#![allow(clippy::used_underscore_binding)]

use std::{collections::HashMap, io, os::unix::net, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::mpsc,
    time::timeout,
};
use zbus::{
    Connection, Proxy,
    fdo::{self, ObjectManagerProxy},
    names::OwnedInterfaceName,
    zvariant::{ObjectPath, OwnedFd, OwnedObjectPath, OwnedValue, Value},
};

use super::{
    Address, BluetoothPrinter, CLOSE_DELAY, Device, Error, Kind, WRITE_TIMEOUT, is_printer,
};

const BLUEZ: &str = "org.bluez";
const BLUEZ_PATH: &str = "/org/bluez";
const DEVICE: &str = "org.bluez.Device1";
const PROFILE_MANAGER: &str = "org.bluez.ProfileManager1";
/// The Serial Port service.
const SERIAL_PORT: &str = "00001101-0000-1000-8000-00805f9b34fb";
/// Where NanoPrint's side of the profile lives, on a bus connection of its own per job.
const PROFILE_PATH: &str = "/com/nanofactura/nanoprint/SerialPort";
/// How long to wait for BlueZ to answer about the devices it knows.
const LIST_TIMEOUT: Duration = Duration::from_secs(5);
/// How long to wait for the printer to accept the connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

impl From<zbus::Error> for Error {
    fn from(error: zbus::Error) -> Self {
        match fdo::Error::from(error) {
            // BlueZ is not installed or not running.
            fdo::Error::ServiceUnknown(_) | fdo::Error::NameHasNoOwner(_) => Self::Unavailable,
            fdo::Error::ZBus(error) => Self::System(error.to_string()),
            error => Self::System(error.to_string()),
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::System(error.to_string())
    }
}

pub async fn devices() -> Result<Vec<Device>, Error> {
    let devices = known_devices(&system_bus().await?).await?;
    Ok(devices.into_iter().map(|(_, device)| device).collect())
}

pub async fn send(printer: &BluetoothPrinter, data: Vec<u8>) -> Result<(), Error> {
    print(&system_bus().await?, printer.address, &data).await
}

async fn system_bus() -> Result<Connection, Error> {
    Connection::system().await.map_err(|error| {
        log::info!("Bluetooth is not available: no system bus: {error}");
        Error::Unavailable
    })
}

/// Sends `data` over a new connection to the printer. BlueZ forgets the profile when `bus` closes.
async fn print(bus: &Connection, address: Address, data: &[u8]) -> Result<(), Error> {
    let (path, _) = known_devices(bus)
        .await?
        .into_iter()
        .find(|(_, device)| device.address == address)
        .ok_or_else(|| Error::System("the printer is not paired with this computer".into()))?;
    let mut stream = timeout(CONNECT_TIMEOUT, connect(bus, &path))
        .await
        .map_err(|_| Error::System("the printer did not answer".into()))??;
    timeout(WRITE_TIMEOUT, stream.write_all(data))
        .await
        .map_err(|_| Error::System("the printer stopped taking data".into()))??;
    // Anything the printer answers (status bytes) is read and dropped until it closes.
    let mut sink = [0_u8; 256];
    let _ = timeout(CLOSE_DELAY, async {
        while stream.read(&mut sink).await? > 0 {}
        io::Result::Ok(())
    })
    .await;
    Ok(())
}

/// The paired devices that offer a serial port, and where BlueZ keeps them.
async fn known_devices(bus: &Connection) -> Result<Vec<(OwnedObjectPath, Device)>, Error> {
    let objects = timeout(LIST_TIMEOUT, async {
        ObjectManagerProxy::builder(bus)
            .destination(BLUEZ)?
            .path("/")?
            .build()
            .await?
            .get_managed_objects()
            .await
            .map_err(zbus::Error::from)
    })
    .await
    .map_err(|_| Error::System("the Bluetooth service did not answer".into()))??;
    Ok(objects
        .into_iter()
        .filter_map(|(path, interfaces)| Some((path, device(&interfaces)?)))
        .collect())
}

fn device(interfaces: &HashMap<OwnedInterfaceName, HashMap<String, OwnedValue>>) -> Option<Device> {
    let (_, properties) = interfaces
        .iter()
        .find(|(name, _)| name.as_str() == DEVICE)?;
    let text = |name| properties.get(name)?.downcast_ref::<String>().ok();
    if !properties.get("Paired")?.downcast_ref::<bool>().ok()? {
        return None;
    }
    // Missing until BlueZ asks the device for its services.
    let services = properties
        .get("UUIDs")
        .and_then(|services| Vec::<String>::try_from(services.try_clone().ok()?).ok())
        .unwrap_or_default();
    let serial = |service: &String| service.eq_ignore_ascii_case(SERIAL_PORT);
    if !services.is_empty() && !services.iter().any(serial) {
        return None;
    }
    let address: Address = text("Address")?.parse().ok()?;
    let class = properties
        .get("Class")
        .and_then(|class| class.downcast_ref::<u32>().ok())
        .unwrap_or_default();
    Some(Device {
        // The name the user gave it, or its own.
        name: text("Alias").unwrap_or_else(|| address.to_string()),
        address,
        kind: Kind::Classic,
        printer: is_printer(class),
    })
}

/// Has BlueZ connect to the serial port of the device at `path`.
async fn connect(bus: &Connection, path: &OwnedObjectPath) -> Result<UnixStream, Error> {
    let (connected, mut connections) = mpsc::channel(1);
    bus.object_server()
        .at(PROFILE_PATH, SerialPort { connected })
        .await?;
    let options = HashMap::from([
        ("Name", Value::from("NanoPrint")),
        ("Role", Value::from("client")),
        // Connect only when a job needs it, not whenever the printer is around.
        ("AutoConnect", Value::from(false)),
    ]);
    Proxy::new(bus, BLUEZ, BLUEZ_PATH, PROFILE_MANAGER)
        .await?
        .call_method(
            "RegisterProfile",
            &(
                ObjectPath::from_static_str_unchecked(PROFILE_PATH),
                SERIAL_PORT,
                options,
            ),
        )
        .await?;
    Proxy::new(bus, BLUEZ, path, DEVICE)
        .await?
        .call_method("ConnectProfile", &(SERIAL_PORT,))
        .await?;
    // BlueZ hands over the connection before it answers the call above.
    let socket: std::os::fd::OwnedFd = connections
        .recv()
        .await
        .ok_or_else(|| Error::System("the Bluetooth service gave no connection".into()))?
        .into();
    // An RFCOMM socket, not a Unix one: both are stream sockets, read and written alike.
    let socket = net::UnixStream::from(socket);
    socket.set_nonblocking(true)?;
    Ok(UnixStream::from_std(socket)?)
}

/// NanoPrint's side of the Serial Port Profile, which BlueZ calls.
struct SerialPort {
    connected: mpsc::Sender<OwnedFd>,
}

// The signatures are BlueZ's.
#[allow(clippy::needless_pass_by_value, clippy::unused_self)]
#[zbus::interface(name = "org.bluez.Profile1")]
impl SerialPort {
    fn new_connection(
        &self,
        _device: OwnedObjectPath,
        socket: OwnedFd,
        _properties: HashMap<String, OwnedValue>,
    ) -> fdo::Result<()> {
        self.connected
            .try_send(socket)
            .map_err(|_| fdo::Error::Failed("no job is waiting for a connection".into()))
    }

    /// The connection closes when the job ends, and with it NanoPrint's bus connection.
    fn request_disconnection(&self, _device: OwnedObjectPath) {}

    fn release(&self) {}
}

#[cfg(test)]
mod tests {
    #![allow(clippy::needless_pass_by_value)] // D-Bus methods take their arguments by value.

    use std::{
        io::Read,
        sync::{Arc, Mutex},
    };

    use zbus::message::Header;

    use super::*;
    use crate::test_bus::Bus;

    const PRINTER: &str = "/org/bluez/hci0/dev_00_11_22_AA_BB_CC";
    const PRINTER_ADDRESS: &str = "00:11:22:AA:BB:CC";

    /// Who registered a profile, and where it is: a bus name and an object path.
    type Registered = Arc<Mutex<Option<(String, OwnedObjectPath)>>>;

    struct ProfileManager(Registered);

    #[zbus::interface(name = "org.bluez.ProfileManager1")]
    impl ProfileManager {
        fn register_profile(
            &self,
            #[zbus(header)] header: Header<'_>,
            profile: OwnedObjectPath,
            uuid: &str,
            options: HashMap<String, OwnedValue>,
        ) {
            assert_eq!(uuid, SERIAL_PORT);
            assert_eq!(options["Role"], Value::from("client").try_into().unwrap());
            let sender = header.sender().unwrap().to_string();
            *self.0.lock().unwrap() = Some((sender, profile));
        }
    }

    struct FakeDevice {
        address: &'static str,
        alias: &'static str,
        class: u32,
        services: Vec<&'static str>,
        paired: bool,
        /// The connection to hand over, or `None` for a printer that is off.
        socket: Mutex<Option<net::UnixStream>>,
        registered: Registered,
    }

    #[zbus::interface(name = "org.bluez.Device1")]
    impl FakeDevice {
        #[zbus(property)]
        fn address(&self) -> &str {
            self.address
        }

        #[zbus(property)]
        fn alias(&self) -> &str {
            self.alias
        }

        #[zbus(property)]
        fn class(&self) -> u32 {
            self.class
        }

        #[zbus(property, name = "UUIDs")]
        fn uuids(&self) -> Vec<&str> {
            self.services.clone()
        }

        #[zbus(property)]
        fn paired(&self) -> bool {
            self.paired
        }

        async fn connect_profile(
            &self,
            #[zbus(connection)] bus: &Connection,
            uuid: &str,
        ) -> fdo::Result<()> {
            assert_eq!(uuid, SERIAL_PORT);
            let socket = self
                .socket
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| fdo::Error::Failed("br-connection-page-timeout".into()))?;
            let (client, profile) = self.registered.lock().unwrap().clone().unwrap();
            let socket = OwnedFd::from(std::os::fd::OwnedFd::from(socket));
            bus.call_method(
                Some(client.as_str()),
                &profile,
                Some("org.bluez.Profile1"),
                "NewConnection",
                &(
                    ObjectPath::from_static_str_unchecked(PRINTER),
                    socket,
                    HashMap::<String, OwnedValue>::new(),
                ),
            )
            .await?;
            Ok(())
        }
    }

    /// A Bluetooth service that knows a printer, a headset, and a printer no longer paired. The
    /// printer hands over `socket` when asked to connect.
    async fn fake_bluez(bus: &Bus, socket: Option<net::UnixStream>) -> Connection {
        let service = bus.connect().await;
        let server = service.object_server();
        let registered = Registered::default();
        let device = |address, alias, class, services, paired, socket| FakeDevice {
            address,
            alias,
            class,
            services,
            paired,
            socket: Mutex::new(socket),
            registered: Arc::clone(&registered),
        };
        server.at("/", fdo::ObjectManager).await.unwrap();
        server
            .at(BLUEZ_PATH, ProfileManager(Arc::clone(&registered)))
            .await
            .unwrap();
        let serial = || vec![SERIAL_PORT];
        let headset = vec!["0000110b-0000-1000-8000-00805f9b34fb"];
        for (path, device) in [
            (
                PRINTER,
                device(PRINTER_ADDRESS, "MPT-II", 0x04_0680, serial(), true, socket),
            ),
            (
                "/org/bluez/hci0/dev_00_11_22_AA_BB_01",
                device(
                    "00:11:22:AA:BB:01",
                    "Headset",
                    0x24_0404,
                    headset,
                    true,
                    None,
                ),
            ),
            (
                "/org/bluez/hci0/dev_00_11_22_AA_BB_02",
                device("00:11:22:AA:BB:02", "Old", 0x04_0680, serial(), false, None),
            ),
        ] {
            server.at(path, device).await.unwrap();
        }
        service.request_name(BLUEZ).await.unwrap();
        service
    }

    #[tokio::test]
    async fn lists_paired_devices_with_a_serial_port() {
        let bus = Bus::new();
        let _bluez = fake_bluez(&bus, None).await;
        let devices = known_devices(&bus.connect().await).await.unwrap();
        let devices: Vec<_> = devices.into_iter().map(|(_, device)| device).collect();
        assert_eq!(
            devices,
            [Device {
                name: "MPT-II".into(),
                address: PRINTER_ADDRESS.parse().unwrap(),
                kind: Kind::Classic,
                printer: true,
            }]
        );
    }

    #[tokio::test]
    async fn delivers_the_bytes_over_the_connection_bluez_hands_over() {
        let bus = Bus::new();
        let (ours, mut paper) = net::UnixStream::pair().unwrap();
        let _bluez = fake_bluez(&bus, Some(ours)).await;
        let received = tokio::task::spawn_blocking(move || {
            let mut data = Vec::new();
            paper.read_to_end(&mut data).unwrap();
            data
        });
        let address = PRINTER_ADDRESS.parse().unwrap();
        print(&bus.connect().await, address, b"\x1b@ticket")
            .await
            .unwrap();
        assert_eq!(received.await.unwrap(), b"\x1b@ticket");
    }

    #[tokio::test]
    async fn reports_a_printer_that_is_off_or_not_paired() {
        let bus = Bus::new();
        let _bluez = fake_bluez(&bus, None).await;
        for (address, reason) in [
            (PRINTER_ADDRESS, "br-connection-page-timeout"),
            ("00:11:22:AA:BB:02", "not paired"),
        ] {
            let error = print(&bus.connect().await, address.parse().unwrap(), b"x")
                .await
                .unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
        }
    }

    #[tokio::test]
    async fn is_unavailable_without_a_bluetooth_service() {
        let bus = Bus::new();
        let devices = known_devices(&bus.connect().await).await;
        assert!(matches!(devices, Err(Error::Unavailable)));
    }
}
