//! Bluetooth Low Energy printers, through BlueZ: it connects to the printer, and its services and
//! characteristics become objects on the bus, which NanoPrint writes to.

use std::{collections::HashMap, sync::Arc};

use futures_util::StreamExt;
use tokio::{
    runtime::Handle,
    time::{sleep, timeout},
};
use zbus::{
    Connection, MatchRule, Message, MessageStream, Proxy, message,
    names::MemberName,
    zvariant::{ObjectPath, OwnedObjectPath, Value},
};

use super::{
    ADAPTER, ANSWER_TIMEOUT, BLUEZ, DEVICE, Interfaces, Properties, adapters, address, flag, name,
    objects, properties, text, texts,
};
use crate::printers::{
    Turn,
    bluetooth::{
        Address, Device, Error, Kind,
        low_energy::{
            self, Characteristic, FIND_TIMEOUT, SCAN_TIME, Terms, choose, known, no_answer,
            not_found,
        },
        uuid,
    },
};

const GATT_SERVICE: &str = "org.bluez.GattService1";
const GATT_CHARACTERISTIC: &str = "org.bluez.GattCharacteristic1";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// What a BLE connection carries at a time when BlueZ does not say (before version 5.62).
const SMALLEST_MTU: u16 = 23;
/// What each write takes of it.
const WRITE_OVERHEAD: u16 = 3;

/// The BLE devices paired with this computer and those nearby that have a name or say they print.
pub async fn devices(bus: &Connection) -> Result<Vec<Device>, Error> {
    let search = Search::start(bus).await?;
    sleep(SCAN_TIME).await;
    // Before the search ends: until then, BlueZ says which devices it hears.
    let found = objects(bus).await;
    search.stop().await;
    let mut devices: Vec<Device> = Vec::new();
    for device in found?
        .iter()
        .filter_map(|(_, interfaces)| device(interfaces))
    {
        if devices.iter().all(|known| known.address != device.address) {
            devices.push(device);
        }
    }
    log::info!(
        "found {} Bluetooth Low Energy devices with a name or a print service",
        devices.len()
    );
    Ok(devices)
}

fn device(interfaces: &Interfaces) -> Option<Device> {
    let properties = properties(interfaces, DEVICE)?;
    // Only classic devices have a class. Some printers are both.
    let classic = properties.contains_key("Class");
    // The signal of a device that BlueZ hears.
    let nearby = properties.contains_key("RSSI");
    if !nearby && (classic || !flag(properties, "Paired")) {
        return None;
    }
    let address = address(properties)?;
    let mut device = Device {
        name: name(properties, address).trim().to_owned(),
        address,
        kind: match text(properties, "AddressType").as_deref() {
            Some("random") => Kind::LowEnergyRandom,
            _ => Kind::LowEnergy,
        },
        printer: false,
        likely: false,
    };
    for service in texts(properties, "UUIDs")
        .iter()
        .filter_map(|service| known(uuid::parse(service)?))
    {
        device.likely = true;
        device.printer |= service.of_printers;
    }
    // Another program may be looking for classic devices: those are paired first.
    let listed = device.likely || (!classic && !device.name.is_empty());
    listed.then_some(device)
}

/// A search for nearby devices. If it is dropped before it stops, it ends with the bus connection.
struct Search {
    bus: Connection,
    adapters: Vec<OwnedObjectPath>,
}

impl Search {
    async fn start(bus: &Connection) -> Result<Self, Error> {
        let adapters = adapters(&objects(bus).await?);
        if adapters.is_empty() {
            return Err(Error::Unavailable);
        }
        for path in &adapters {
            let adapter = Proxy::new(bus, BLUEZ, path, ADAPTER).await?;
            let filter = HashMap::from([("Transport", Value::from("le"))]);
            adapter
                .call_method("SetDiscoveryFilter", &(filter,))
                .await?;
            adapter.call_method("StartDiscovery", &()).await?;
        }
        Ok(Self {
            bus: bus.clone(),
            adapters,
        })
    }

    async fn stop(self) {
        for path in &self.adapters {
            let stopped = timeout(ANSWER_TIMEOUT, async {
                Proxy::new(&self.bus, BLUEZ, path, ADAPTER)
                    .await?
                    .call_method("StopDiscovery", &())
                    .await
            });
            if !matches!(stopped.await, Ok(Ok(_))) {
                log::debug!("could not stop looking for Bluetooth devices");
            }
        }
    }
}

/// Sends `data` over a new connection to the printer. `bus` is for this job alone.
pub async fn send(bus: Connection, address: Address, data: &[u8], turn: Turn) -> Result<(), Error> {
    let mut printer = Printer {
        bus,
        address,
        turn: Arc::new(turn),
    };
    low_energy::print(&mut printer, data).await
}

struct Printer {
    bus: Connection,
    address: Address,
    /// Kept until the connection closes, also when the job is stopped.
    turn: Arc<Turn>,
}

impl low_energy::Printer for Printer {
    type Outlet = Printing;

    async fn reach(&mut self) -> Result<Option<Printing>, Error> {
        let path = objects(&self.bus)
            .await?
            .into_iter()
            .find(|(_, interfaces)| {
                properties(interfaces, DEVICE).and_then(address) == Some(self.address)
            })
            .map(|(path, _)| path)
            .ok_or_else(|| {
                Error::System("the Bluetooth service does not know the device".into())
            })?;
        let link = Link {
            bus: self.bus.clone(),
            path,
            turn: Arc::clone(&self.turn),
        };
        link.connect().await?;
        link.printing().await
    }

    async fn find(&mut self) -> Result<(), Error> {
        timeout(FIND_TIMEOUT, async {
            let rule = MatchRule::builder()
                .msg_type(message::Type::Signal)
                .sender(BLUEZ)?
                .build();
            let mut signals = MessageStream::for_match_rule(rule, &self.bus, None).await?;
            let search = Search::start(&self.bus).await?;
            while let Some(signal) = signals.next().await {
                if announces(&signal?, self.address) {
                    // Many adapters cannot connect while they search.
                    search.stop().await;
                    return Ok(());
                }
            }
            Err(Error::Unavailable)
        })
        .await
        .map_err(|_| not_found())?
    }
}

/// Whether BlueZ says with `signal` that it hears the device at `address`: a new object, or a new
/// signal strength of one it had.
fn announces(signal: &Message, address: Address) -> bool {
    let header = signal.header();
    let of_device = |path: &ObjectPath<'_>| {
        let node = address.to_string().replace(':', "_");
        path.rsplit_once("/dev_").is_some_and(|(_, of)| of == node)
    };
    match header.member().map(MemberName::as_str) {
        Some("InterfacesAdded") => signal
            .body()
            .deserialize::<(ObjectPath<'_>, HashMap<&str, HashMap<&str, Value<'_>>>)>()
            .is_ok_and(|(path, interfaces)| of_device(&path) && interfaces.contains_key(DEVICE)),
        Some("PropertiesChanged") => {
            header.path().is_some_and(of_device)
                && signal
                    .body()
                    .deserialize::<(&str, HashMap<&str, Value<'_>>, Vec<&str>)>()
                    .is_ok_and(|(_, changed, _)| changed.contains_key("RSSI"))
        }
        _ => false,
    }
}

/// A connection to a device, or the attempt to open it, closed when dropped.
struct Link {
    bus: Connection,
    path: OwnedObjectPath,
    turn: Arc<Turn>,
}

impl Link {
    /// Connects, and waits until BlueZ knows the services of the device.
    async fn connect(&self) -> Result<(), Error> {
        let state = Proxy::new(&self.bus, BLUEZ, &self.path, PROPERTIES).await?;
        let mut changes = state.receive_signal("PropertiesChanged").await?;
        Proxy::new(&self.bus, BLUEZ, &self.path, DEVICE)
            .await?
            .call_method("Connect", &())
            .await?;
        loop {
            let device: Properties = state.call("GetAll", &(DEVICE,)).await?;
            if flag(&device, "ServicesResolved") {
                return Ok(());
            }
            if !flag(&device, "Connected") {
                return Err(no_answer());
            }
            changes.next().await.ok_or(Error::Unavailable)?;
        }
    }

    /// Where to write the bytes to print.
    async fn printing(self) -> Result<Option<Printing>, Error> {
        let objects = objects(&self.bus).await?;
        let services: HashMap<&str, u128> = objects
            .iter()
            .filter_map(|(path, interfaces)| {
                let service = properties(interfaces, GATT_SERVICE)?;
                Some((path.as_str(), uuid::parse(&text(service, "UUID")?)?))
            })
            .collect();
        let found: Vec<_> = objects
            .iter()
            .filter(|(path, _)| path.starts_with(&format!("{}/", self.path.as_str())))
            .filter_map(|(path, interfaces)| {
                let found = properties(interfaces, GATT_CHARACTERISTIC)?;
                let service = found
                    .get("Service")?
                    .downcast_ref::<ObjectPath<'_>>()
                    .ok()?;
                let ways = texts(found, "Flags");
                let takes = |way| ways.iter().any(|known| known == way);
                let mtu = found
                    .get("MTU")
                    .and_then(|mtu| mtu.downcast_ref::<u16>().ok());
                Some(Characteristic {
                    service: *services.get(service.as_str())?,
                    uuid: uuid::parse(&text(found, "UUID")?)?,
                    confirms: takes("write"),
                    writable: takes("write") || takes("write-without-response"),
                    handle: (path, mtu.unwrap_or(SMALLEST_MTU)),
                })
            })
            .collect();
        let Some(chosen) = choose(&found) else {
            return Ok(None);
        };
        let (path, mtu) = chosen.handle;
        let terms = chosen.terms(usize::from(mtu.saturating_sub(WRITE_OVERHEAD)));
        Ok(Some(Printing {
            characteristic: Proxy::new(&self.bus, BLUEZ, path.clone(), GATT_CHARACTERISTIC).await?,
            terms,
            _link: self,
        }))
    }
}

impl Drop for Link {
    /// Also when the job is stopped halfway, so this cannot wait for BlueZ.
    fn drop(&mut self) {
        let Ok(runtime) = Handle::try_current() else {
            return; // NanoPrint is closing.
        };
        let (bus, path, turn) = (self.bus.clone(), self.path.clone(), Arc::clone(&self.turn));
        runtime.spawn(async move {
            // BlueZ keeps the connection otherwise, and nobody else could print.
            let closed = timeout(ANSWER_TIMEOUT, async {
                Proxy::new(&bus, BLUEZ, path, DEVICE)
                    .await?
                    .call_method("Disconnect", &())
                    .await
            });
            if !matches!(closed.await, Ok(Ok(_))) {
                log::debug!("could not disconnect from the Bluetooth printer");
            }
            drop(turn);
        });
    }
}

/// How a printer takes the bytes to print.
struct Printing {
    terms: Terms,
    characteristic: Proxy<'static>,
    /// Open while it prints.
    _link: Link,
}

impl low_energy::Outlet for Printing {
    fn terms(&self) -> Terms {
        self.terms
    }

    async fn write(&mut self, piece: &[u8]) -> Result<(), Error> {
        let kind = if self.terms.confirms {
            "request"
        } else {
            "command"
        };
        let options = HashMap::from([("type", Value::from(kind))]);
        self.characteristic
            .call_method("WriteValue", &(piece, options))
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    // D-Bus methods take their arguments by value, and properties are methods too.
    #![allow(clippy::needless_pass_by_value, clippy::unused_self)]

    use std::{sync::Mutex, time::Duration};

    use zbus::{ObjectServer, fdo, object_server::SignalEmitter, zvariant::OwnedValue};

    use super::*;
    use crate::{printers::bluetooth::linux::list, test_bus::Bus};

    const ADAPTER_PATH: &str = "/org/bluez/hci0";
    const KITCHEN: &str = "/org/bluez/hci0/dev_00_11_22_AA_BB_CC";
    const KITCHEN_ADDRESS: &str = "00:11:22:AA:BB:CC";
    const PRINT_SERVICE: &str = "000018f0-0000-1000-8000-00805f9b34fb";
    const PRINT_CHARACTERISTIC: &str = "00002af1-0000-1000-8000-00805f9b34fb";
    /// What many devices have, and none prints with.
    const BATTERY: &str = "0000180f-0000-1000-8000-00805f9b34fb";
    const CONFIRMED: &[&str] = &["read", "write"];
    const UNCONFIRMED: &[&str] = &["write-without-response"];

    /// What the simulated printer went through.
    #[derive(Default)]
    struct Record {
        connected: usize,
        disconnected: usize,
        searching: bool,
        /// The pieces it got, and how: `request` or `command`.
        pieces: Vec<(String, Vec<u8>)>,
    }

    type Shared = Arc<Mutex<Record>>;

    #[derive(Clone)]
    struct FakeDevice {
        path: &'static str,
        address: &'static str,
        alias: &'static str,
        /// What it announces, and offers once connected.
        service: &'static str,
        flags: &'static [&'static str],
        /// Whether it accepts connections.
        on: bool,
        connected: bool,
        resolved: bool,
        record: Shared,
    }

    #[zbus::interface(name = "org.bluez.Device1")]
    impl FakeDevice {
        #[zbus(property)]
        fn address(&self) -> &str {
            self.address
        }

        #[zbus(property)]
        fn address_type(&self) -> &'static str {
            "random"
        }

        #[zbus(property)]
        fn alias(&self) -> &str {
            self.alias
        }

        #[zbus(property, name = "UUIDs")]
        fn uuids(&self) -> Vec<&str> {
            vec![self.service]
        }

        #[zbus(property)]
        fn paired(&self) -> bool {
            false
        }

        #[zbus(property, name = "RSSI")]
        fn rssi(&self) -> i16 {
            -60
        }

        #[zbus(property)]
        fn connected(&self) -> bool {
            self.connected
        }

        #[zbus(property)]
        fn services_resolved(&self) -> bool {
            self.resolved
        }

        /// Answers before the services are known, as BlueZ does.
        fn connect(&mut self, #[zbus(connection)] bus: &Connection) -> fdo::Result<()> {
            if !self.on {
                return Err(fdo::Error::Failed("le-connection-abort-by-local".into()));
            }
            let mut record = self.record.lock().unwrap();
            assert!(!record.searching, "connected while it searched");
            record.connected += 1;
            self.connected = true;
            let (bus, device) = (bus.clone(), self.clone());
            tokio::spawn(async move {
                sleep(Duration::from_millis(50)).await;
                device.resolve(&bus).await;
            });
            Ok(())
        }

        async fn disconnect(
            &mut self,
            #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
        ) -> fdo::Result<()> {
            self.record.lock().unwrap().disconnected += 1;
            (self.connected, self.resolved) = (false, false);
            self.connected_changed(&emitter).await?;
            Ok(())
        }
    }

    impl FakeDevice {
        async fn resolve(&self, bus: &Connection) {
            let server = bus.object_server();
            let service: &'static str = format!("{}/service0010", self.path).leak();
            let gatt = FakeService(self.service);
            server.at(service, gatt).await.unwrap();
            let characteristic = FakeCharacteristic {
                service,
                flags: self.flags,
                record: Arc::clone(&self.record),
            };
            let path = format!("{service}/char0011");
            server.at(path, characteristic).await.unwrap();
            let device = server.interface::<_, Self>(self.path).await.unwrap();
            let mut state = device.get_mut().await;
            state.resolved = true;
            state
                .services_resolved_changed(device.signal_emitter())
                .await
                .unwrap();
        }
    }

    struct FakeService(&'static str);

    #[zbus::interface(name = "org.bluez.GattService1")]
    impl FakeService {
        #[zbus(property, name = "UUID")]
        fn uuid(&self) -> &str {
            self.0
        }
    }

    struct FakeCharacteristic {
        service: &'static str,
        flags: &'static [&'static str],
        record: Shared,
    }

    #[zbus::interface(name = "org.bluez.GattCharacteristic1")]
    impl FakeCharacteristic {
        #[zbus(property, name = "UUID")]
        fn uuid(&self) -> &'static str {
            PRINT_CHARACTERISTIC
        }

        #[zbus(property)]
        fn service(&self) -> ObjectPath<'_> {
            ObjectPath::try_from(self.service).unwrap()
        }

        #[zbus(property)]
        fn flags(&self) -> Vec<&str> {
            self.flags.to_vec()
        }

        #[zbus(property, name = "MTU")]
        fn mtu(&self) -> u16 {
            67
        }

        fn write_value(&self, value: Vec<u8>, options: HashMap<String, OwnedValue>) {
            let kind = options["type"].downcast_ref::<String>().unwrap();
            self.record.lock().unwrap().pieces.push((kind, value));
        }
    }

    /// An adapter that finds `nearby` when it searches.
    struct FakeAdapter {
        powered: bool,
        nearby: Vec<FakeDevice>,
        filtered: bool,
        record: Shared,
    }

    #[zbus::interface(name = "org.bluez.Adapter1")]
    impl FakeAdapter {
        #[zbus(property)]
        fn powered(&self) -> bool {
            self.powered
        }

        fn set_discovery_filter(&mut self, filter: HashMap<String, OwnedValue>) {
            assert_eq!(filter["Transport"], Value::from("le").try_into().unwrap());
            self.filtered = true;
        }

        async fn start_discovery(&mut self, #[zbus(object_server)] server: &ObjectServer) {
            assert!(self.filtered);
            self.record.lock().unwrap().searching = true;
            for device in self.nearby.drain(..) {
                server.at(device.path, device).await.unwrap();
            }
        }

        fn stop_discovery(&self) {
            self.record.lock().unwrap().searching = false;
        }
    }

    /// A Bluetooth service on a bus of its own.
    struct FakeBluez {
        bus: Bus,
        service: Connection,
        record: Shared,
    }

    impl FakeBluez {
        async fn new() -> Self {
            let bus = Bus::new();
            let service = bus.connect().await;
            let manager = fdo::ObjectManager;
            service.object_server().at("/", manager).await.unwrap();
            service.request_name(BLUEZ).await.unwrap();
            Self {
                bus,
                service,
                record: Shared::default(),
            }
        }

        async fn adapter(&self, powered: bool, nearby: Vec<FakeDevice>) {
            let adapter = FakeAdapter {
                powered,
                nearby,
                filtered: false,
                record: Arc::clone(&self.record),
            };
            let server = self.service.object_server();
            server.at(ADAPTER_PATH, adapter).await.unwrap();
        }

        fn printer(&self, flags: &'static [&'static str]) -> FakeDevice {
            FakeDevice {
                path: KITCHEN,
                address: KITCHEN_ADDRESS,
                alias: "POS58-B",
                service: PRINT_SERVICE,
                flags,
                on: true,
                connected: false,
                resolved: false,
                record: Arc::clone(&self.record),
            }
        }

        async fn print(&self, lock: &Lock, data: &[u8]) -> Result<(), Error> {
            let turn = Arc::clone(lock).lock_owned().await;
            let address = KITCHEN_ADDRESS.parse().unwrap();
            send(self.bus.connect().await, address, data, turn).await
        }
    }

    type Lock = Arc<tokio::sync::Mutex<()>>;

    #[tokio::test]
    async fn lists_the_printers_nearby() {
        let bluez = FakeBluez::new().await;
        let other = |path, address, alias, service| FakeDevice {
            path,
            address,
            alias,
            service,
            ..bluez.printer(CONFIRMED)
        };
        let nearby = vec![
            bluez.printer(CONFIRMED),
            other(
                "/org/bluez/hci0/dev_1",
                "00:11:22:AA:BB:01",
                "Watch",
                BATTERY,
            ),
            // BlueZ names it after its address: it says neither what it is nor its name.
            other(
                "/org/bluez/hci0/dev_2",
                "00:11:22:AA:BB:02",
                "00-11-22-AA-BB-02",
                BATTERY,
            ),
        ];
        bluez.adapter(true, nearby).await;
        let device = |name: &str, address: &str, printer| Device {
            name: name.into(),
            address: address.parse().unwrap(),
            kind: Kind::LowEnergyRandom,
            printer,
            likely: printer,
        };
        let mut found = list(&bluez.bus.connect().await).await.unwrap();
        found.sort_by_key(|device| device.address.to_string());
        assert_eq!(
            found,
            [
                device("Watch", "00:11:22:AA:BB:01", false),
                device("POS58-B", KITCHEN_ADDRESS, true),
            ]
        );
        assert!(!bluez.record.lock().unwrap().searching);
    }

    #[tokio::test]
    async fn is_unavailable_while_bluetooth_is_off() {
        let bluez = FakeBluez::new().await;
        let bus = bluez.bus.connect().await;
        assert!(matches!(list(&bus).await, Err(Error::Unavailable)));
        bluez.adapter(false, Vec::new()).await;
        assert!(matches!(list(&bus).await, Err(Error::Unavailable)));
    }

    /// BlueZ forgets the devices that are not paired: NanoPrint looks for the printer, then prints.
    #[tokio::test]
    async fn finds_the_printer_and_prints_in_pieces() {
        for (flags, kind) in [(CONFIRMED, "request"), (UNCONFIRMED, "command")] {
            let bluez = FakeBluez::new().await;
            bluez.adapter(true, vec![bluez.printer(flags)]).await;
            let ticket: Vec<u8> = (0..150).collect();
            let lock = Lock::default();
            bluez.print(&lock, &ticket).await.unwrap();
            // The printer is free once it is disconnected.
            let _turn = lock.lock().await;
            let record = bluez.record.lock().unwrap();
            let sizes: Vec<_> = record.pieces.iter().map(|(_, piece)| piece.len()).collect();
            assert_eq!(sizes, [64, 64, 22]);
            assert!(record.pieces.iter().all(|(as_kind, _)| as_kind == kind));
            let received: Vec<_> = record.pieces.iter().flat_map(|(_, piece)| piece).collect();
            assert!(received.into_iter().eq(&ticket));
            assert_eq!((record.connected, record.disconnected), (1, 1));
        }
    }

    #[tokio::test]
    async fn disconnects_when_a_job_is_stopped_and_prints_the_next() {
        let bluez = FakeBluez::new().await;
        bluez.adapter(true, vec![bluez.printer(UNCONFIRMED)]).await;
        let lock = Lock::default();
        let endless = vec![0; 1 << 20];
        let job = bluez.print(&lock, &endless);
        assert!(timeout(Duration::from_secs(1), job).await.is_err());
        bluez.record.lock().unwrap().pieces.clear();
        bluez.print(&lock, b"next").await.unwrap();
        let _turn = lock.lock().await;
        let record = bluez.record.lock().unwrap();
        assert_eq!((record.connected, record.disconnected), (2, 2));
        assert_eq!(record.pieces, [("command".into(), b"next".to_vec())]);
    }

    #[tokio::test]
    async fn refuses_a_device_without_a_print_service() {
        let bluez = FakeBluez::new().await;
        let scale = FakeDevice {
            service: BATTERY,
            ..bluez.printer(CONFIRMED)
        };
        bluez.adapter(true, vec![scale]).await;
        let error = bluez.print(&Lock::default(), b"x").await.unwrap_err();
        assert!(
            error.to_string().contains("no Bluetooth print service"),
            "{error}"
        );
        assert_eq!(bluez.record.lock().unwrap().pieces, []);
    }

    #[tokio::test]
    async fn reports_a_printer_that_does_not_answer() {
        let bluez = FakeBluez::new().await;
        let off = FakeDevice {
            on: false,
            ..bluez.printer(CONFIRMED)
        };
        bluez.adapter(true, vec![off]).await;
        let error = bluez.print(&Lock::default(), b"x").await.unwrap_err();
        assert!(error.to_string().contains("abort-by-local"), "{error}");

        // Out of reach: never heard.
        let bluez = FakeBluez::new().await;
        bluez.adapter(true, Vec::new()).await;
        let error = bluez.print(&Lock::default(), b"x").await.unwrap_err();
        assert!(error.to_string().contains("far away"), "{error}");
    }
}
