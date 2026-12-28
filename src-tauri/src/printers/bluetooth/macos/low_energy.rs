//! Bluetooth Low Energy printers, through Core Bluetooth. Its objects are used on the main thread
//! only, where it also calls back: each call returns at once, and what comes of it arrives later as
//! an [`Event`].
#![allow(unsafe_code)]

use std::{cell::RefCell, collections::HashMap, sync::Arc, time::Duration};

use dispatch2::{MainThreadBound, run_on_main};
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject},
};
use objc2_core_bluetooth::{
    CBAdvertisementDataLocalNameKey, CBAdvertisementDataServiceUUIDsKey, CBCentralManager,
    CBCentralManagerDelegate, CBCentralManagerScanOptionAllowDuplicatesKey, CBCharacteristic,
    CBCharacteristicProperties, CBCharacteristicWriteType, CBManager, CBManagerAuthorization,
    CBManagerState, CBPeripheral, CBPeripheralDelegate, CBService, CBUUID,
};
use objc2_foundation::{NSArray, NSData, NSDictionary, NSError, NSNumber, NSString, NSUUID};
use tokio::{
    sync::{Mutex, OwnedMutexGuard, mpsc},
    time::timeout,
};

use crate::printers::bluetooth::{
    Address, Device, Error, Kind,
    low_energy::{
        self, Characteristic, FIND_TIMEOUT, SCAN_TIME, Terms, choose, known, not_found, short,
    },
};

/// How long the user may take to answer whether NanoPrint may use Bluetooth. macOS asks once.
const CONSENT_TIMEOUT: Duration = Duration::from_mins(2);

/// What Core Bluetooth says. `Err` carries its reason.
enum Event {
    State(CBManagerState),
    Heard(Announcement),
    Connected,
    /// It could not connect.
    Refused(String),
    /// The connection ended.
    Closed(String),
    Services(Result<(), String>),
    /// Of one service, which a device may refuse to describe.
    Characteristics,
    Written(Result<(), String>),
    /// There is room for more bytes that the printer does not confirm.
    Ready,
}

struct Announcement {
    identifier: u128,
    name: String,
    services: Vec<u128>,
}

struct Ivars {
    tell: mpsc::UnboundedSender<Event>,
    /// The printer the job goes to, if any.
    wanted: Option<u128>,
    /// That printer. Core Bluetooth forgets the devices that nobody keeps.
    printer: RefCell<Option<Retained<CBPeripheral>>>,
}

define_class!(
    // SAFETY: NSObject has no requirements for its subclasses, and Delegate does not implement
    // Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    struct Delegate;

    // SAFETY: NSObjectProtocol has no requirements.
    unsafe impl NSObjectProtocol for Delegate {}

    // SAFETY: the signatures are those of the protocol.
    unsafe impl CBCentralManagerDelegate for Delegate {
        #[unsafe(method(centralManagerDidUpdateState:))]
        fn state_changed(&self, central: &CBCentralManager) {
            // SAFETY: a plain property.
            self.tell(Event::State(unsafe { central.state() }));
        }

        #[unsafe(method(centralManager:didDiscoverPeripheral:advertisementData:RSSI:))]
        fn heard(
            &self,
            _central: &CBCentralManager,
            device: &CBPeripheral,
            said: &NSDictionary<NSString, AnyObject>,
            _strength: &NSNumber,
        ) {
            let announcement = announcement(device, said);
            if self.ivars().wanted == Some(announcement.identifier) {
                let printer = Retained::from(device);
                self.ivars().printer.replace(Some(printer));
            }
            self.tell(Event::Heard(announcement));
        }

        #[unsafe(method(centralManager:didConnectPeripheral:))]
        fn connected(&self, _central: &CBCentralManager, _device: &CBPeripheral) {
            self.tell(Event::Connected);
        }

        #[unsafe(method(centralManager:didFailToConnectPeripheral:error:))]
        fn refused(
            &self,
            _central: &CBCentralManager,
            _device: &CBPeripheral,
            error: Option<&NSError>,
        ) {
            self.tell(Event::Refused(reason(error)));
        }

        #[unsafe(method(centralManager:didDisconnectPeripheral:error:))]
        fn closed(
            &self,
            _central: &CBCentralManager,
            _device: &CBPeripheral,
            error: Option<&NSError>,
        ) {
            self.tell(Event::Closed(reason(error)));
        }
    }

    // SAFETY: the signatures are those of the protocol.
    unsafe impl CBPeripheralDelegate for Delegate {
        #[unsafe(method(peripheral:didDiscoverServices:))]
        fn services_found(&self, _device: &CBPeripheral, error: Option<&NSError>) {
            self.tell(Event::Services(outcome(error)));
        }

        #[unsafe(method(peripheral:didDiscoverCharacteristicsForService:error:))]
        fn characteristics_found(
            &self,
            _device: &CBPeripheral,
            _service: &CBService,
            _error: Option<&NSError>,
        ) {
            self.tell(Event::Characteristics);
        }

        #[unsafe(method(peripheral:didWriteValueForCharacteristic:error:))]
        fn written(
            &self,
            _device: &CBPeripheral,
            _characteristic: &CBCharacteristic,
            error: Option<&NSError>,
        ) {
            self.tell(Event::Written(outcome(error)));
        }

        #[unsafe(method(peripheralIsReadyToSendWriteWithoutResponse:))]
        fn ready(&self, _device: &CBPeripheral) {
            self.tell(Event::Ready);
        }
    }
);

impl Delegate {
    fn new(
        main: MainThreadMarker,
        tell: mpsc::UnboundedSender<Event>,
        wanted: Option<u128>,
    ) -> Retained<Self> {
        let this = Self::alloc(main).set_ivars(Ivars {
            tell,
            wanted,
            printer: RefCell::default(),
        });
        // SAFETY: NSObject's plain initializer.
        unsafe { msg_send![super(this), init] }
    }

    fn tell(&self, event: Event) {
        // Nobody listens any more once the job is over.
        let _ = self.ivars().tell.send(event);
    }
}

fn reason(error: Option<&NSError>) -> String {
    error.map_or_else(
        || "the printer disconnected".into(),
        |error| error.localizedDescription().to_string(),
    )
}

fn outcome(error: Option<&NSError>) -> Result<(), String> {
    error.map_or(Ok(()), |error| {
        Err(error.localizedDescription().to_string())
    })
}

fn announcement(device: &CBPeripheral, said: &NSDictionary<NSString, AnyObject>) -> Announcement {
    // SAFETY: constants of Core Bluetooth.
    let (name_key, services_key) = unsafe {
        (
            CBAdvertisementDataLocalNameKey,
            CBAdvertisementDataServiceUUIDsKey,
        )
    };
    let name = said
        .objectForKey(name_key)
        .and_then(|name| name.downcast::<NSString>().ok())
        // What macOS remembers of it.
        // SAFETY: a plain property.
        .or_else(|| unsafe { device.name() });
    let services = said
        .objectForKey(services_key)
        .and_then(|services| services.downcast::<NSArray>().ok())
        .map(|services| {
            services
                .to_vec()
                .into_iter()
                .filter_map(|service| number(&*service.downcast::<CBUUID>().ok()?))
                .collect()
        })
        .unwrap_or_default();
    Announcement {
        identifier: identifier(device),
        name: name.map(|name| name.to_string()).unwrap_or_default(),
        services,
    }
}

fn identifier(device: &CBPeripheral) -> u128 {
    // SAFETY: a plain property.
    u128::from_be_bytes(unsafe { device.identifier() }.as_bytes())
}

/// The whole UUID, also of one in the short form.
fn number(uuid: &CBUUID) -> Option<u128> {
    // SAFETY: a plain property.
    expand(&unsafe { uuid.data() }.to_vec())
}

fn expand(uuid: &[u8]) -> Option<u128> {
    match *uuid {
        [high, low] => Some(short(u16::from_be_bytes([high, low]))),
        // The rest of the 32 bits of the form in between, which none of our services has.
        [a, b, c, d] => Some(short(0) | u128::from(u32::from_be_bytes([a, b, c, d])) << 96),
        _ => Some(u128::from_be_bytes(uuid.try_into().ok()?)),
    }
}

/// Core Bluetooth's objects.
struct Objects {
    central: Retained<CBCentralManager>,
    /// The others only refer to it.
    delegate: Retained<Delegate>,
    /// Where the bytes go.
    characteristic: RefCell<Option<Retained<CBCharacteristic>>>,
}

impl Objects {
    fn scan(&self) {
        // SAFETY: a constant of Core Bluetooth.
        let duplicates = unsafe { CBCentralManagerScanOptionAllowDuplicatesKey };
        let yes = NSNumber::numberWithBool(true);
        // The name and the services often come in separate announcements.
        let options = NSDictionary::<NSString, AnyObject>::from_slices(&[duplicates], &[&*yes]);
        // SAFETY: the option is of the type its key takes.
        unsafe {
            self.central
                .scanForPeripheralsWithServices_options(None, Some(&options));
        }
    }

    fn stop_scan(&self) {
        // SAFETY: the central is on.
        unsafe { self.central.stopScan() };
    }

    fn printer(&self) -> Option<Retained<CBPeripheral>> {
        self.delegate.ivars().printer.borrow().clone()
    }

    /// Asks macOS to connect to the printer. Returns whether macOS knows it.
    fn connect(&self) -> bool {
        let ivars = self.delegate.ivars();
        if ivars.printer.borrow().is_none() {
            let Some(wanted) = ivars.wanted else {
                return false;
            };
            let identifiers =
                NSArray::from_retained_slice(&[NSUUID::from_bytes(wanted.to_be_bytes())]);
            // SAFETY: the central is on.
            let known = unsafe {
                self.central
                    .retrievePeripheralsWithIdentifiers(&identifiers)
            };
            ivars.printer.replace(known.firstObject());
        }
        let Some(printer) = self.printer() else {
            return false;
        };
        let delegate = ProtocolObject::from_ref(&*self.delegate);
        // SAFETY: the delegate lives as long as the central and the printer it keeps.
        unsafe {
            printer.setDelegate(Some(delegate));
            self.central.connectPeripheral_options(&printer, None);
        }
        true
    }

    fn disconnect(&self) {
        self.characteristic.replace(None);
        if let Some(printer) = self.printer() {
            // SAFETY: a device of this central. It also gives up on a connection in progress.
            unsafe { self.central.cancelPeripheralConnection(&printer) };
        }
    }

    fn find_services(&self) {
        if let Some(printer) = self.printer() {
            // SAFETY: the printer is connected.
            unsafe { printer.discoverServices(None) };
        }
    }

    fn services(&self) -> Vec<Retained<CBService>> {
        self.printer()
            // SAFETY: a plain property.
            .and_then(|printer| unsafe { printer.services() })
            .map(|services| services.to_vec())
            .unwrap_or_default()
    }

    /// Asks for the characteristics of each service, and returns how many answers will come.
    fn find_characteristics(&self) -> usize {
        let services = self.services();
        if let Some(printer) = self.printer() {
            for service in &services {
                // SAFETY: a service of this printer, which is connected.
                unsafe { printer.discoverCharacteristics_forService(None, service) };
            }
        }
        services.len()
    }

    /// The characteristics of the printer, each with its place in this list, and the most bytes a
    /// write can carry.
    fn characteristics(&self) -> (Vec<Characteristic<usize>>, usize) {
        let found = self
            .all_characteristics()
            .iter()
            .enumerate()
            .filter_map(|(place, (service, characteristic))| {
                // SAFETY: plain properties.
                let (service, uuid, ways) = unsafe {
                    (
                        service.UUID(),
                        characteristic.UUID(),
                        characteristic.properties(),
                    )
                };
                let confirms = ways.contains(CBCharacteristicProperties::Write);
                Some(Characteristic {
                    service: number(&service)?,
                    uuid: number(&uuid)?,
                    confirms,
                    writable: confirms
                        || ways.contains(CBCharacteristicProperties::WriteWithoutResponse),
                    handle: place,
                })
            })
            .collect();
        // For confirmed writes macOS gives the size of a long one, sent in parts, which printers
        // may not take: the other kind always goes in one.
        let most = self.printer().map_or(0, |printer| {
            // SAFETY: a plain query.
            unsafe {
                printer.maximumWriteValueLengthForType(CBCharacteristicWriteType::WithoutResponse)
            }
        });
        (found, most)
    }

    fn all_characteristics(&self) -> Vec<(Retained<CBService>, Retained<CBCharacteristic>)> {
        self.services()
            .into_iter()
            .flat_map(|service| {
                // SAFETY: a plain property.
                let characteristics = unsafe { service.characteristics() };
                characteristics
                    .map(|characteristics| characteristics.to_vec())
                    .unwrap_or_default()
                    .into_iter()
                    .map(move |characteristic| (service.clone(), characteristic))
            })
            .collect()
    }

    fn choose(&self, place: usize) {
        let chosen = self.all_characteristics().into_iter().nth(place);
        self.characteristic
            .replace(chosen.map(|(_, characteristic)| characteristic));
    }

    /// Whether macOS has room for bytes that the printer does not confirm. It drops the others.
    fn ready(&self) -> bool {
        self.printer()
            // SAFETY: a plain property.
            .is_some_and(|printer| unsafe { printer.canSendWriteWithoutResponse() })
    }

    fn write(&self, piece: &[u8], confirms: bool) {
        let characteristic = self.characteristic.borrow();
        let (Some(printer), Some(characteristic)) = (self.printer(), &*characteristic) else {
            return;
        };
        let kind = if confirms {
            CBCharacteristicWriteType::WithResponse
        } else {
            CBCharacteristicWriteType::WithoutResponse
        };
        // SAFETY: a characteristic of this printer that takes this kind of write.
        unsafe {
            printer.writeValue_forCharacteristic_type(
                &NSData::with_bytes(piece),
                characteristic,
                kind,
            );
        }
    }
}

/// Bluetooth on this Mac, on and with the user's consent.
pub struct Radio {
    objects: MainThreadBound<Objects>,
    events: mpsc::UnboundedReceiver<Event>,
}

impl Radio {
    /// `wanted` is the printer to connect to, if any.
    pub async fn open(wanted: Option<u128>) -> Result<Self, Error> {
        let (tell, events) = mpsc::unbounded_channel();
        let objects = run_on_main(|main| {
            let delegate = Delegate::new(main, tell, wanted);
            let events = ProtocolObject::from_ref(&*delegate);
            // SAFETY: without a queue, it uses the main one. The delegate lives as long as it.
            let central = unsafe {
                CBCentralManager::initWithDelegate_queue(
                    CBCentralManager::alloc(),
                    Some(events),
                    None,
                )
            };
            let objects = Objects {
                central,
                delegate,
                characteristic: RefCell::default(),
            };
            MainThreadBound::new(objects, main)
        });
        let mut radio = Self { objects, events };
        timeout(CONSENT_TIMEOUT, radio.turned_on())
            .await
            .map_err(|_| Error::Denied)??;
        Ok(radio)
    }

    async fn turned_on(&mut self) -> Result<(), Error> {
        while let Some(event) = self.events.recv().await {
            let Event::State(state) = event else { continue };
            // SAFETY: a plain query.
            let asking = || {
                (unsafe { CBManager::authorization_class() })
                    == CBManagerAuthorization::NotDetermined
            };
            match state {
                CBManagerState::PoweredOn => return Ok(()),
                CBManagerState::PoweredOff | CBManagerState::Unsupported => break,
                CBManagerState::Unauthorized if !asking() => return Err(Error::Denied),
                // Not known yet, or macOS is asking the user.
                _ => {}
            }
        }
        Err(Error::Unavailable)
    }

    fn on_main<R: Send>(&self, call: impl FnOnce(&Objects) -> R + Send) -> R {
        self.objects.get_on_main(call)
    }

    async fn next(&mut self) -> Result<Event, Error> {
        match self.events.recv().await {
            None => Err(Error::Unavailable),
            Some(Event::State(state)) if state != CBManagerState::PoweredOn => {
                Err(Error::Unavailable)
            }
            Some(event) => Ok(event),
        }
    }

    /// Hands `heard` what the devices nearby say, until it returns true or `limit` is over.
    /// Returns whether it did.
    async fn listen(
        &mut self,
        limit: Duration,
        mut heard: impl FnMut(Announcement) -> bool,
    ) -> Result<bool, Error> {
        self.on_main(Objects::scan);
        let listening = async {
            loop {
                if let Event::Heard(announcement) = self.next().await?
                    && heard(announcement)
                {
                    return Ok(true);
                }
            }
        };
        let result = timeout(limit, listening).await.unwrap_or(Ok(false));
        self.on_main(Objects::stop_scan);
        result
    }

    /// The devices nearby that have a name or say they print.
    pub async fn devices(&mut self) -> Result<Vec<Device>, Error> {
        let mut seen = HashMap::<u128, Device>::new();
        self.listen(SCAN_TIME, |announcement| {
            let identifier = announcement.identifier;
            let device = seen.entry(identifier).or_insert_with(|| Device {
                name: String::new(),
                address: Address::Identifier(identifier),
                kind: Kind::LowEnergy,
                printer: false,
                likely: false,
            });
            if !announcement.name.trim().is_empty() {
                announcement.name.trim().clone_into(&mut device.name);
            }
            for service in announcement.services.into_iter().filter_map(known) {
                device.likely = true;
                device.printer |= service.of_printers;
            }
            false
        })
        .await?;
        let all = seen.len();
        let devices: Vec<_> = seen
            .into_values()
            .filter(|device| device.likely || !device.name.is_empty())
            .collect();
        log::info!(
            "found {all} Bluetooth Low Energy devices nearby, {} with a name or a print service",
            devices.len()
        );
        Ok(devices)
    }
}

/// Sends `data` over a new connection to the printer that `radio` was opened for.
pub async fn send(radio: Radio, identifier: u128, data: &[u8]) -> Result<(), Error> {
    let mut printer = Printer {
        radio: Arc::new(Mutex::new(radio)),
        identifier,
    };
    low_energy::print(&mut printer, data).await
}

struct Printer {
    /// A connection keeps it while it lasts.
    radio: Arc<Mutex<Radio>>,
    identifier: u128,
}

impl low_energy::Printer for Printer {
    type Outlet = Printing;

    async fn reach(&mut self) -> Result<Option<Printing>, Error> {
        let mut link = Link(Arc::clone(&self.radio).lock_owned().await);
        link.connect().await?;
        Ok(link.printing())
    }

    async fn find(&mut self) -> Result<(), Error> {
        let identifier = self.identifier;
        let mut radio = self.radio.lock().await;
        let found = radio
            .listen(FIND_TIMEOUT, |heard| heard.identifier == identifier)
            .await?;
        found.then_some(()).ok_or_else(not_found)
    }
}

/// A connection to the printer, or the attempt to open it, closed when dropped.
struct Link(OwnedMutexGuard<Radio>);

impl Link {
    /// Connects, and finds out what the printer offers.
    async fn connect(&mut self) -> Result<(), Error> {
        if !self.0.on_main(Objects::connect) {
            return Err(Error::System("macOS does not know the device".into()));
        }
        loop {
            match self.0.next().await? {
                Event::Connected => break,
                Event::Refused(reason) => return Err(Error::System(reason)),
                // Also the end of an earlier connection.
                _ => {}
            }
        }
        self.0.on_main(Objects::find_services);
        loop {
            match self.next().await? {
                Event::Services(Ok(())) => break,
                Event::Services(Err(reason)) => return Err(Error::System(reason)),
                _ => {}
            }
        }
        let mut missing = self.0.on_main(Objects::find_characteristics);
        while missing > 0 {
            if let Event::Characteristics = self.next().await? {
                missing -= 1;
            }
        }
        Ok(())
    }

    /// The next event of an open connection.
    async fn next(&mut self) -> Result<Event, Error> {
        match self.0.next().await? {
            Event::Closed(reason) => Err(Error::System(reason)),
            event => Ok(event),
        }
    }

    /// Where to write the bytes to print, if anywhere.
    fn printing(self) -> Option<Printing> {
        let (found, most) = self.0.on_main(Objects::characteristics);
        let chosen = choose(&found)?;
        let place = chosen.handle;
        self.0.on_main(|objects| objects.choose(place));
        Some(Printing {
            terms: chosen.terms(most),
            started: false,
            link: self,
        })
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.0.on_main(Objects::disconnect);
    }
}

/// How a printer takes the bytes to print.
struct Printing {
    terms: Terms,
    /// Whether something was sent already.
    started: bool,
    link: Link,
}

impl low_energy::Outlet for Printing {
    fn terms(&self) -> Terms {
        self.terms
    }

    async fn write(&mut self, piece: &[u8]) -> Result<(), Error> {
        let confirms = self.terms.confirms;
        // macOS may say that there is no room until the first bytes are sent.
        if !confirms && self.started {
            while !self.link.0.on_main(Objects::ready) {
                self.link.next().await?;
            }
        }
        self.started = true;
        self.link
            .0
            .on_main(|objects| objects.write(piece, confirms));
        if !confirms {
            return Ok(());
        }
        loop {
            match self.link.next().await? {
                Event::Written(Ok(())) => return Ok(()),
                Event::Written(Err(reason)) => return Err(Error::System(reason)),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_three_forms_of_a_uuid() {
        const LONG: u128 = 0xe781_0a71_73ae_499d_8c15_faa9_aef0_c3f2;
        assert_eq!(expand(&[0x18, 0xf0]), Some(short(0x18f0)));
        assert_eq!(expand(&[0, 0, 0x18, 0xf0]), Some(short(0x18f0)));
        assert_eq!(expand(&LONG.to_be_bytes()), Some(LONG));
        assert_eq!(expand(&[1, 2, 3]), None);
    }
}
