//! Bluetooth through BlueZ, the Linux Bluetooth service, over D-Bus. For classic printers,
//! NanoPrint registers as a client of the Serial Port Profile while it has jobs, asks BlueZ to
//! connect it to the printer, and gets the connection's socket.
// zbus's `interface` macro reads every argument, also those a method ignores.
#![allow(clippy::used_underscore_binding)]

mod low_energy;

use std::{
    collections::{HashMap, HashSet},
    io,
    os::unix::net,
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::Duration,
};

use socket2::SockRef;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    runtime::Handle,
    sync::oneshot,
    time::timeout,
};
use zbus::{
    Connection, Proxy,
    fdo::{self, ObjectManagerProxy},
    names::OwnedInterfaceName,
    zvariant::{ObjectPath, OwnedFd, OwnedObjectPath, OwnedValue, Value},
};

use super::{
    Address, BluetoothPrinter, CLOSE_DELAY, Device, Error, Kind, SEND_BUFFER, Turn, WRITE_TIMEOUT,
    is_printer, merge,
};

const BLUEZ: &str = "org.bluez";
const BLUEZ_PATH: &str = "/org/bluez";
const DEVICE: &str = "org.bluez.Device1";
const ADAPTER: &str = "org.bluez.Adapter1";
const PROFILE_MANAGER: &str = "org.bluez.ProfileManager1";
/// The Serial Port service.
const SERIAL_PORT: &str = "00001101-0000-1000-8000-00805f9b34fb";
/// Where NanoPrint's side of the profile lives, on a bus connection of its own.
const PROFILE_PATH: &str = "/com/nanofactura/nanoprint/SerialPort";
/// How long to wait for BlueZ to answer what it does not have to ask a device.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
/// How long to wait for the printer to accept the connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

impl From<zbus::Error> for Error {
    fn from(error: zbus::Error) -> Self {
        match fdo::Error::from(error) {
            // BlueZ is not installed or not running.
            fdo::Error::ServiceUnknown(_) | fdo::Error::NameHasNoOwner(_) => Self::Unavailable,
            // Bluetooth is off.
            fdo::Error::ZBus(zbus::Error::MethodError(name, ..))
                if name.as_str() == "org.bluez.Error.NotReady" =>
            {
                Self::Unavailable
            }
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
    list(&system_bus().await?).await
}

async fn list(bus: &Connection) -> Result<Vec<Device>, Error> {
    let paired: Vec<_> = known_devices(bus)
        .await?
        .into_iter()
        .map(|(_, device)| device)
        .collect();
    match low_energy::devices(bus).await {
        Ok(nearby) => Ok(merge(paired, nearby)),
        // BlueZ lists what is paired also while Bluetooth is off.
        Err(error) if paired.is_empty() => Err(error),
        Err(error) => {
            log::warn!("could not look for Bluetooth Low Energy devices: {error}");
            Ok(paired)
        }
    }
}

pub async fn send(printer: &BluetoothPrinter, data: Vec<u8>, turn: Turn) -> Result<(), Error> {
    /// The profile that the jobs in progress share.
    static PROFILE: LazyLock<Shared> = LazyLock::new(Shared::default);
    if printer.kind != Kind::Classic {
        return low_energy::send(system_bus().await?, printer.address, &data, turn).await;
    }
    let _turn = turn;
    let lease = timeout(CONNECT_TIMEOUT, Lease::take(&PROFILE, system_bus()))
        .await
        .map_err(|_| Error::System("the Bluetooth service did not answer".into()))??;
    print(&lease.profile, printer.address, &data).await
}

async fn system_bus() -> Result<Connection, Error> {
    Connection::system().await.map_err(|error| {
        log::info!("Bluetooth is not available: no system bus: {error}");
        Error::Unavailable
    })
}

/// Sends `data` over a new connection to the printer.
async fn print(profile: &Profile, address: Address, data: &[u8]) -> Result<(), Error> {
    let (path, _) = known_devices(&profile.bus)
        .await?
        .into_iter()
        .find(|(_, device)| device.address == address)
        .ok_or_else(|| Error::System("the printer is not paired with this computer".into()))?;
    let mut stream = timeout(CONNECT_TIMEOUT, profile.connect(&path))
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
    let mut devices: Vec<_> = objects(bus)
        .await?
        .into_iter()
        .filter_map(|(path, interfaces)| Some((path, device(&interfaces)?)))
        .collect();
    let mut seen = HashSet::new();
    devices.retain(|(_, device)| seen.insert(device.address));
    Ok(devices)
}

/// All that BlueZ knows. It keeps a device once per Bluetooth adapter that saw it: those of an
/// adapter that is on come first.
async fn objects(bus: &Connection) -> Result<Vec<(OwnedObjectPath, Interfaces)>, Error> {
    let objects = timeout(ANSWER_TIMEOUT, async {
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
    let mut objects: Vec<_> = objects.into_iter().collect();
    let on = adapters(&objects);
    objects.sort_by_cached_key(|(path, _)| {
        // An adapter's devices are under its path.
        let adapter = path
            .as_str()
            .rsplit_once('/')
            .map_or("", |(parent, _)| parent);
        let on = on.iter().any(|on| on.as_str() == adapter);
        (!on, path.as_str().to_owned())
    });
    Ok(objects)
}

/// The Bluetooth adapters that are on.
fn adapters(objects: &[(OwnedObjectPath, Interfaces)]) -> Vec<OwnedObjectPath> {
    objects
        .iter()
        .filter(|(_, interfaces)| {
            properties(interfaces, ADAPTER).is_some_and(|adapter| flag(adapter, "Powered"))
        })
        .map(|(path, _)| path.clone())
        .collect()
}

type Properties = HashMap<String, OwnedValue>;
type Interfaces = HashMap<OwnedInterfaceName, Properties>;

fn properties<'a>(interfaces: &'a Interfaces, interface: &str) -> Option<&'a Properties> {
    interfaces
        .iter()
        .find(|(name, _)| name.as_str() == interface)
        .map(|(_, properties)| properties)
}

fn text(properties: &Properties, name: &str) -> Option<String> {
    properties.get(name)?.downcast_ref::<String>().ok()
}

fn flag(properties: &Properties, name: &str) -> bool {
    properties
        .get(name)
        .and_then(|value| value.downcast_ref::<bool>().ok())
        .unwrap_or_default()
}

fn texts(properties: &Properties, name: &str) -> Vec<String> {
    properties
        .get(name)
        .and_then(|values| Vec::<String>::try_from(values.try_clone().ok()?).ok())
        .unwrap_or_default()
}

fn address(properties: &Properties) -> Option<Address> {
    text(properties, "Address")?.parse().ok()
}

/// The name the user gave the device, or its own. Empty if it has none: BlueZ then makes one up
/// from the address.
fn name(properties: &Properties, address: Address) -> String {
    let name = text(properties, "Alias").unwrap_or_default();
    let made_up = name.replace('-', ":").parse() == Ok(address);
    if made_up { String::new() } else { name }
}

/// A paired device that offers a serial port.
fn device(interfaces: &Interfaces) -> Option<Device> {
    let properties = properties(interfaces, DEVICE)?;
    // Only devices with Low Energy make up their address.
    let made_up = text(properties, "AddressType").is_some_and(|kind| kind == "random");
    if !flag(properties, "Paired") || made_up {
        return None;
    }
    // Missing until BlueZ asks the device for its services.
    let services = texts(properties, "UUIDs");
    let serial = |service: &String| service.eq_ignore_ascii_case(SERIAL_PORT);
    if !services.is_empty() && !services.iter().any(serial) {
        return None;
    }
    let address = address(properties)?;
    let class = properties
        .get("Class")
        .and_then(|class| class.downcast_ref::<u32>().ok())
        .unwrap_or_default();
    let printer = is_printer(class);
    Some(Device {
        name: name(properties, address),
        address,
        kind: Kind::Classic,
        printer,
        likely: printer,
    })
}

/// NanoPrint's registration as a client of the Serial Port Profile. BlueZ only heeds one per
/// profile, so the jobs in progress share it, whatever printers they go to.
struct Profile {
    bus: Connection,
    waiting: Waiting,
}

/// The jobs that wait for a connection, by where BlueZ keeps their printer.
type Waiting = Arc<Mutex<HashMap<OwnedObjectPath, oneshot::Sender<OwnedFd>>>>;

impl Profile {
    async fn register(bus: Connection) -> Result<Self, Error> {
        let waiting = Waiting::default();
        let port = SerialPort {
            waiting: Arc::clone(&waiting),
        };
        bus.object_server().at(PROFILE_PATH, port).await?;
        let options = HashMap::from([
            ("Name", Value::from("NanoPrint")),
            ("Role", Value::from("client")),
            // Connect only when a job needs it, not whenever the printer is around.
            ("AutoConnect", Value::from(false)),
        ]);
        let path = ObjectPath::from_static_str_unchecked(PROFILE_PATH);
        Proxy::new(&bus, BLUEZ, BLUEZ_PATH, PROFILE_MANAGER)
            .await?
            .call_method("RegisterProfile", &(path, SERIAL_PORT, options))
            .await?;
        Ok(Self { bus, waiting })
    }

    /// Has BlueZ connect to the serial port of the device at `path`.
    async fn connect(&self, path: &OwnedObjectPath) -> Result<UnixStream, Error> {
        let (connected, connection) = oneshot::channel();
        self.waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.clone(), connected);
        Proxy::new(&self.bus, BLUEZ, path, DEVICE)
            .await?
            .call_method("ConnectProfile", &(SERIAL_PORT,))
            .await?;
        // BlueZ hands over the connection before it answers the call above.
        let socket: std::os::fd::OwnedFd = connection
            .await
            .map_err(|_| Error::System("the Bluetooth service gave no connection".into()))?
            .into();
        // An RFCOMM socket, not a Unix one: both are stream sockets, read and written alike.
        let socket = net::UnixStream::from(socket);
        socket.set_nonblocking(true)?;
        // Without it the job is sent all the same; only its end is at more risk.
        if let Err(error) = SockRef::from(&socket).set_send_buffer_size(SEND_BUFFER) {
            log::debug!("could not limit what waits to be sent over Bluetooth: {error}");
        }
        Ok(UnixStream::from_std(socket)?)
    }

    async fn unregister(&self) {
        let path = ObjectPath::from_static_str_unchecked(PROFILE_PATH);
        let unregistered = timeout(ANSWER_TIMEOUT, async {
            Proxy::new(&self.bus, BLUEZ, BLUEZ_PATH, PROFILE_MANAGER)
                .await?
                .call_method("UnregisterProfile", &(path,))
                .await
        });
        // BlueZ also forgets the profile when the bus connection closes, a little later.
        if !matches!(unregistered.await, Ok(Ok(_))) {
            log::debug!("could not unregister the Serial Port Profile");
        }
    }
}

/// The profile while there are jobs, and how many. The lock is held to register and unregister it,
/// so one ends before the other starts.
type Shared = Arc<tokio::sync::Mutex<Jobs>>;

#[derive(Default)]
struct Jobs {
    profile: Option<Arc<Profile>>,
    count: usize,
}

/// A job's use of the shared profile, which is unregistered after the last one.
struct Lease {
    shared: Shared,
    profile: Arc<Profile>,
}

impl Lease {
    /// Registers the profile on `bus`, unless other jobs have it already.
    async fn take(
        shared: &Shared,
        bus: impl Future<Output = Result<Connection, Error>>,
    ) -> Result<Self, Error> {
        let mut jobs = shared.lock().await;
        let profile = if let Some(profile) = &jobs.profile {
            Arc::clone(profile)
        } else {
            let profile = Arc::new(Profile::register(bus.await?).await?);
            jobs.profile = Some(Arc::clone(&profile));
            profile
        };
        jobs.count += 1;
        Ok(Self {
            shared: Arc::clone(shared),
            profile,
        })
    }
}

impl Drop for Lease {
    /// Also when the job is stopped halfway, so this cannot wait for BlueZ.
    fn drop(&mut self) {
        let Ok(runtime) = Handle::try_current() else {
            return; // NanoPrint is closing, and its bus connection with it.
        };
        let shared = Arc::clone(&self.shared);
        runtime.spawn(async move {
            let mut jobs = shared.lock().await;
            jobs.count -= 1;
            if jobs.count == 0
                && let Some(profile) = jobs.profile.take()
            {
                profile.unregister().await;
            }
        });
    }
}

/// NanoPrint's side of the Serial Port Profile, which BlueZ calls.
struct SerialPort {
    waiting: Waiting,
}

// The signatures are BlueZ's.
#[allow(clippy::needless_pass_by_value, clippy::unused_self)]
#[zbus::interface(name = "org.bluez.Profile1")]
impl SerialPort {
    fn new_connection(
        &self,
        device: OwnedObjectPath,
        socket: OwnedFd,
        _properties: HashMap<String, OwnedValue>,
    ) -> fdo::Result<()> {
        self.waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&device)
            .and_then(|job| job.send(socket).ok())
            .ok_or_else(|| fdo::Error::Failed("no job is waiting for a connection".into()))
    }

    /// The connection closes when its job ends.
    fn request_disconnection(&self, _device: OwnedObjectPath) {}

    fn release(&self) {}
}

#[cfg(test)]
mod tests {
    #![allow(clippy::needless_pass_by_value)] // D-Bus methods take their arguments by value.

    use std::{
        io::{Read, Write},
        thread,
        time::Instant,
    };

    use tokio::task::JoinHandle;
    use zbus::message::Header;

    use super::*;
    use crate::test_bus::Bus;

    const KITCHEN: &str = "/org/bluez/hci0/dev_00_11_22_AA_BB_CC";
    const KITCHEN_ADDRESS: &str = "00:11:22:AA:BB:CC";
    const COUNTER: &str = "/org/bluez/hci0/dev_00_11_22_AA_BB_DD";
    const COUNTER_ADDRESS: &str = "00:11:22:AA:BB:DD";
    const PRINTER: u32 = 0x04_0680;
    const HEADSET: u32 = 0x24_0404;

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
        ) -> fdo::Result<()> {
            assert_eq!(uuid, SERIAL_PORT);
            assert_eq!(options["Role"], Value::from("client").try_into().unwrap());
            let mut registered = self.0.lock().unwrap();
            if registered.is_some() {
                return Err(fdo::Error::Failed("UUID already registered".into()));
            }
            *registered = Some((header.sender().unwrap().to_string(), profile));
            Ok(())
        }

        fn unregister_profile(&self, profile: OwnedObjectPath) {
            let registered = self.0.lock().unwrap().take();
            assert_eq!(registered.unwrap().1, profile);
        }
    }

    struct Adapter {
        powered: bool,
    }

    #[zbus::interface(name = "org.bluez.Adapter1")]
    impl Adapter {
        #[zbus(property)]
        fn powered(&self) -> bool {
            self.powered
        }
    }

    struct FakeDevice {
        path: &'static str,
        address: &'static str,
        alias: &'static str,
        class: u32,
        services: Vec<&'static str>,
        paired: bool,
        /// The connections to hand over, one per job. None for a printer that is off.
        sockets: Mutex<Vec<net::UnixStream>>,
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
                .sockets
                .lock()
                .unwrap()
                .pop()
                .ok_or_else(|| fdo::Error::Failed("br-connection-page-timeout".into()))?;
            let (client, profile) = self.registered.lock().unwrap().clone().unwrap();
            let socket = OwnedFd::from(std::os::fd::OwnedFd::from(socket));
            bus.call_method(
                Some(client.as_str()),
                &profile,
                Some("org.bluez.Profile1"),
                "NewConnection",
                &(
                    ObjectPath::from_static_str_unchecked(self.path),
                    socket,
                    HashMap::<String, OwnedValue>::new(),
                ),
            )
            .await?;
            Ok(())
        }
    }

    /// A Bluetooth service on a bus of its own. Like some versions of BlueZ, it refuses to register
    /// a profile twice.
    struct FakeBluez {
        bus: Bus,
        service: Connection,
        registered: Registered,
        shared: Shared,
    }

    impl FakeBluez {
        async fn new() -> Self {
            let bus = Bus::new();
            let service = bus.connect().await;
            let registered = Registered::default();
            let server = service.object_server();
            server.at("/", fdo::ObjectManager).await.unwrap();
            let manager = ProfileManager(Arc::clone(&registered));
            server.at(BLUEZ_PATH, manager).await.unwrap();
            service.request_name(BLUEZ).await.unwrap();
            Self {
                bus,
                service,
                registered,
                shared: Shared::default(),
            }
        }

        async fn adapter(&self, path: &str, powered: bool) {
            let server = self.service.object_server();
            server.at(path, Adapter { powered }).await.unwrap();
        }

        /// Adds a paired printer, unless `change` makes it something else.
        async fn device(
            &self,
            path: &'static str,
            address: &'static str,
            change: impl FnOnce(&mut FakeDevice),
        ) {
            let mut device = FakeDevice {
                path,
                address,
                alias: "MPT-II",
                class: PRINTER,
                services: vec![SERIAL_PORT],
                paired: true,
                sockets: Mutex::default(),
                registered: Arc::clone(&self.registered),
            };
            change(&mut device);
            self.service.object_server().at(path, device).await.unwrap();
        }

        /// Adds a printer that is on, and returns the other end of its connection.
        async fn printer(&self, path: &'static str, address: &'static str) -> net::UnixStream {
            let (ours, paper) = net::UnixStream::pair().unwrap();
            self.device(path, address, |device| device.sockets = vec![ours].into())
                .await;
            paper
        }

        async fn devices(&self) -> Vec<Device> {
            let devices = known_devices(&self.bus.connect().await).await.unwrap();
            devices.into_iter().map(|(_, device)| device).collect()
        }

        async fn print(&self, address: &str, data: &[u8]) -> Result<(), Error> {
            let bus = async { Ok(self.bus.connect().await) };
            let lease = Lease::take(&self.shared, bus).await?;
            print(&lease.profile, address.parse().unwrap(), data).await
        }
    }

    /// Reads all that comes out of a connection, until it closes.
    fn read(mut paper: net::UnixStream) -> JoinHandle<Vec<u8>> {
        tokio::task::spawn_blocking(move || {
            let mut data = Vec::new();
            paper.read_to_end(&mut data).unwrap();
            data
        })
    }

    #[tokio::test]
    async fn lists_paired_devices_with_a_serial_port() {
        let bluez = FakeBluez::new().await;
        bluez.device(KITCHEN, KITCHEN_ADDRESS, |_| {}).await;
        bluez
            .device("/org/bluez/hci0/dev_1", "00:11:22:AA:BB:01", |device| {
                device.class = HEADSET;
                device.services = vec!["0000110b-0000-1000-8000-00805f9b34fb"];
            })
            .await;
        bluez
            .device("/org/bluez/hci0/dev_2", "00:11:22:AA:BB:02", |device| {
                device.paired = false;
            })
            .await;
        assert_eq!(
            bluez.devices().await,
            [Device {
                name: "MPT-II".into(),
                address: KITCHEN_ADDRESS.parse().unwrap(),
                kind: Kind::Classic,
                printer: true,
                likely: true,
            }]
        );
    }

    #[tokio::test]
    async fn never_takes_the_address_for_a_name() {
        let bluez = FakeBluez::new().await;
        bluez
            .device(KITCHEN, KITCHEN_ADDRESS, |device| {
                device.alias = "00-11-22-AA-BB-CC";
            })
            .await;
        assert_eq!(bluez.devices().await[0].name, "");
    }

    #[tokio::test]
    async fn uses_the_adapter_that_is_on() {
        let bluez = FakeBluez::new().await;
        bluez.adapter("/org/bluez/hci0", false).await;
        bluez.adapter("/org/bluez/hci1", true).await;
        // Paired with both.
        bluez.device(KITCHEN, KITCHEN_ADDRESS, |_| {}).await;
        let paper = bluez
            .printer("/org/bluez/hci1/dev_00_11_22_AA_BB_CC", KITCHEN_ADDRESS)
            .await;
        assert_eq!(bluez.devices().await.len(), 1);
        let received = read(paper);
        bluez.print(KITCHEN_ADDRESS, b"ticket").await.unwrap();
        assert_eq!(received.await.unwrap(), b"ticket");
    }

    #[tokio::test]
    async fn prints_to_several_printers_at_once_and_again_later() {
        let bluez = FakeBluez::new().await;
        let kitchen = read(bluez.printer(KITCHEN, KITCHEN_ADDRESS).await);
        let counter = read(bluez.printer(COUNTER, COUNTER_ADDRESS).await);
        let (first, second) = tokio::join!(
            bluez.print(KITCHEN_ADDRESS, b"kitchen"),
            bluez.print(COUNTER_ADDRESS, b"counter"),
        );
        first.unwrap();
        second.unwrap();
        assert_eq!(kitchen.await.unwrap(), b"kitchen");
        assert_eq!(counter.await.unwrap(), b"counter");

        // The profile was given back: a later job registers it again.
        let bar = read(
            bluez
                .printer("/org/bluez/hci0/dev_3", "00:11:22:AA:BB:03")
                .await,
        );
        bluez.print("00:11:22:AA:BB:03", b"bar").await.unwrap();
        assert_eq!(bar.await.unwrap(), b"bar");
    }

    #[tokio::test]
    async fn gives_the_profile_back_when_a_job_is_stopped() {
        let bluez = FakeBluez::new().await;
        // It takes the connection and no data.
        let _paper = bluez.printer(KITCHEN, KITCHEN_ADDRESS).await;
        let endless = vec![0; 1 << 20];
        let job = bluez.print(KITCHEN_ADDRESS, &endless);
        assert!(timeout(Duration::from_millis(500), job).await.is_err());
        let counter = read(bluez.printer(COUNTER, COUNTER_ADDRESS).await);
        bluez.print(COUNTER_ADDRESS, b"counter").await.unwrap();
        assert_eq!(counter.await.unwrap(), b"counter");
        assert!(bluez.shared.lock().await.count <= 1);
    }

    /// The connection closes [`CLOSE_DELAY`] after the printer got the job, not after the system
    /// took it to send it later.
    #[tokio::test]
    async fn waits_for_a_slow_printer_to_get_the_whole_job() {
        let bluez = FakeBluez::new().await;
        let mut paper = bluez.printer(KITCHEN, KITCHEN_ADDRESS).await;
        let last_byte = tokio::task::spawn_blocking(move || {
            let (mut data, mut piece) = (0, [0; 1024]);
            let mut last = Instant::now();
            loop {
                let read = paper.read(&mut piece).unwrap();
                if read == 0 {
                    return (data, last);
                }
                data += read;
                last = Instant::now();
                paper.write_all(b"\x12").unwrap(); // A status byte, which nobody asked for.
                thread::sleep(Duration::from_millis(50));
            }
        });
        bluez
            .print(KITCHEN_ADDRESS, &vec![b'x'; 64 << 10])
            .await
            .unwrap();
        let closed = Instant::now();
        let (received, last) = last_byte.await.unwrap();
        assert_eq!(received, 64 << 10);
        let waited = closed.saturating_duration_since(last);
        assert!(waited > CLOSE_DELAY / 2, "closed after {waited:?}");
    }

    #[tokio::test]
    async fn reports_a_printer_that_is_off_or_not_paired() {
        let bluez = FakeBluez::new().await;
        bluez.device(KITCHEN, KITCHEN_ADDRESS, |_| {}).await;
        for (address, reason) in [
            (KITCHEN_ADDRESS, "br-connection-page-timeout"),
            (COUNTER_ADDRESS, "not paired"),
        ] {
            let error = bluez.print(address, b"x").await.unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
        }
    }

    #[tokio::test]
    async fn is_unavailable_without_a_bluetooth_service() {
        let bus = Bus::new();
        let devices = known_devices(&bus.connect().await).await;
        assert!(matches!(devices, Err(Error::Unavailable)));
        let connection = async { Ok(bus.connect().await) };
        let lease = Lease::take(&Shared::default(), connection).await;
        assert!(matches!(lease, Err(Error::Unavailable)));
    }
}
