//! Bluetooth on macOS: classic printers through IOBluetooth, and those with Low Energy through Core
//! Bluetooth ([`low_energy`]). IOBluetooth is not thread-safe: its objects are used on the main
//! thread only, where it also calls back.
#![allow(unsafe_code)]

mod low_energy;

use std::{cell::RefCell, ptr};

use dispatch2::{MainThreadBound, run_on_main};
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::{NSObject, NSObjectProtocol},
};
use objc2_foundation::NSString;
use objc2_io_bluetooth::{IOBluetoothDevice, IOBluetoothRFCOMMChannel, IOBluetoothSDPUUID};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};

use self::low_energy::Radio;
use super::{
    Address, BluetoothPrinter, CLOSE_DELAY, Device, Error, Kind, Turn, WRITE_TIMEOUT, is_printer,
    merge,
};

/// The Serial Port service.
const SERIAL_PORT: u16 = 0x1101;
/// How long to wait for the printer to accept the connection.
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

pub async fn devices() -> Result<Vec<Device>, Error> {
    // First, as it asks for the user's consent, which IOBluetooth needs too.
    let mut radio = Radio::open(None).await?;
    Ok(merge(paired(), radio.devices().await?))
}

pub async fn send(printer: &BluetoothPrinter, data: Vec<u8>, turn: Turn) -> Result<(), Error> {
    let _turn = turn;
    match printer.address {
        Address::Identifier(identifier) => {
            let radio = Radio::open(Some(identifier)).await?;
            low_energy::send(radio, identifier, &data).await
        }
        address @ Address::Device(_) => {
            // Bluetooth is on, and NanoPrint may use it.
            let _radio = Radio::open(None).await?;
            print(address, &data).await
        }
    }
}

/// The paired devices that offer a serial port, or have not said what they offer.
fn paired() -> Vec<Device> {
    run_on_main(|_| {
        // SAFETY: called on the main thread.
        let paired = unsafe { IOBluetoothDevice::pairedDevices() };
        paired
            .map(|paired| paired.to_vec())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|device| describe(&*device.downcast::<IOBluetoothDevice>().ok()?))
            .collect()
    })
}

fn describe(device: &IOBluetoothDevice) -> Option<Device> {
    // SAFETY: plain properties, read on the main thread.
    let (address, name, class, services) = unsafe {
        (
            device.addressString()?,
            // `name` is nil, which its binding does not expect, for a device without one.
            device.nameOrAddress()?,
            device.classOfDevice(),
            device.services(),
        )
    };
    let asked = services.is_some_and(|services| !services.is_empty());
    if asked && serial_port(device).is_none() {
        return None;
    }
    let address = parse(&address.to_string())?;
    let name = name.to_string();
    let printer = is_printer(class);
    Some(Device {
        name: if parse(&name) == Some(address) {
            String::new()
        } else {
            name.trim().to_owned()
        },
        address,
        kind: Kind::Classic,
        printer,
        likely: printer,
    })
}

/// An address as macOS writes it, `00-11-22-aa-bb-cc`.
fn parse(address: &str) -> Option<Address> {
    address.replace('-', ":").parse().ok()
}

/// The RFCOMM channel of the device's serial port, as macOS last heard.
fn serial_port(device: &IOBluetoothDevice) -> Option<u8> {
    let mut channel = 0;
    // SAFETY: called on the main thread, with a valid place for the channel.
    let status = unsafe {
        let service = IOBluetoothSDPUUID::uuid16(SERIAL_PORT)?;
        device
            .getServiceRecordForUUID(Some(&service))?
            .getRFCOMMChannelID(&raw mut channel)
    };
    (status == 0).then_some(channel)
}

/// Sends `data` over a new connection to the printer.
async fn print(address: Address, data: &[u8]) -> Result<(), Error> {
    let mut port = timeout(CONNECT_TIMEOUT, Port::open(address))
        .await
        .map_err(|_| Error::System("the printer did not answer".into()))??;
    timeout(WRITE_TIMEOUT, port.write(data))
        .await
        .map_err(|_| Error::System("the printer stopped taking data".into()))??;
    sleep(CLOSE_DELAY).await;
    Ok(())
}

/// How a call to macOS ended: zero, or an error.
type Status = i32;

fn check(status: Status) -> Result<(), Error> {
    if status == 0 {
        Ok(())
    } else {
        Err(Error::System(format!("macOS error {status:#010x}")))
    }
}

/// What IOBluetooth says.
enum Event {
    /// macOS asked the printer what it offers.
    Services(Status),
    Opened(Status),
    Written(Status),
    Closed,
}

struct Ivars {
    tell: mpsc::UnboundedSender<Event>,
    /// The bytes on their way, which IOBluetooth does not copy.
    piece: RefCell<Vec<u8>>,
    /// Itself, while IOBluetooth is to call it: it does not keep whom it calls, and it may do so
    /// after the job is over.
    this: RefCell<Option<Retained<Delegate>>>,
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

    /// The methods IOBluetooth looks for, with its signatures.
    impl Delegate {
        #[unsafe(method(sdpQueryComplete:status:))]
        fn services_known(&self, _device: Option<&IOBluetoothDevice>, status: Status) {
            let _this = self.release();
            self.tell(Event::Services(status));
        }

        #[unsafe(method(rfcommChannelOpenComplete:status:))]
        fn opened(&self, _channel: Option<&IOBluetoothRFCOMMChannel>, status: Status) {
            // One that did not open does not close either.
            let _this = (status != 0).then(|| self.release());
            self.tell(Event::Opened(status));
        }

        #[unsafe(method(rfcommChannelWriteComplete:refcon:status:))]
        fn written(
            &self,
            _channel: Option<&IOBluetoothRFCOMMChannel>,
            _context: *mut std::ffi::c_void,
            status: Status,
        ) {
            self.tell(Event::Written(status));
        }

        /// Status bytes, which nobody asked for. IOBluetooth wants somebody to take them.
        #[unsafe(method(rfcommChannelData:data:length:))]
        fn answered(
            &self,
            _channel: Option<&IOBluetoothRFCOMMChannel>,
            _data: *mut std::ffi::c_void,
            _length: usize,
        ) {
        }

        #[unsafe(method(rfcommChannelClosed:))]
        fn closed(&self, _channel: Option<&IOBluetoothRFCOMMChannel>) {
            let _this = self.release();
            self.tell(Event::Closed);
        }
    }
);

impl Delegate {
    fn new(main: MainThreadMarker, tell: mpsc::UnboundedSender<Event>) -> Retained<Self> {
        let this = Self::alloc(main).set_ivars(Ivars {
            tell,
            piece: RefCell::default(),
            this: RefCell::default(),
        });
        // SAFETY: NSObject's plain initializer.
        unsafe { msg_send![super(this), init] }
    }

    fn tell(&self, event: Event) {
        // Nobody listens any more once the job is over.
        let _ = self.ivars().tell.send(event);
    }

    /// Stays alive until IOBluetooth calls back. If it never does, it is a few bytes lost.
    fn keep(this: &Retained<Self>) {
        this.ivars().this.replace(Some(this.clone()));
    }

    /// Undoes [`Self::keep`], once the caller drops what this returns.
    fn release(&self) -> Option<Retained<Self>> {
        self.ivars().this.take()
    }
}

/// IOBluetooth's objects.
struct Objects {
    device: Retained<IOBluetoothDevice>,
    delegate: Retained<Delegate>,
    channel: RefCell<Option<Retained<IOBluetoothRFCOMMChannel>>>,
}

impl Objects {
    fn new(
        main: MainThreadMarker,
        address: Address,
        tell: mpsc::UnboundedSender<Event>,
    ) -> Option<Self> {
        let address = NSString::from_str(&address.to_string().replace(':', "-"));
        // SAFETY: called on the main thread.
        let device = unsafe { IOBluetoothDevice::deviceWithAddressString(Some(&address)) }?;
        Some(Self {
            device,
            delegate: Delegate::new(main, tell),
            channel: RefCell::default(),
        })
    }

    /// Has macOS connect to the printer and ask it which channel its serial port is on: it may have
    /// changed since they were paired.
    fn ask_services(&self) -> Status {
        Delegate::keep(&self.delegate);
        // SAFETY: called on the main thread, with a target that lives until it is called back.
        let status = unsafe { self.device.performSDPQuery(Some(&self.delegate)) };
        if status != 0 {
            self.delegate.release();
        }
        status
    }

    /// Opens the serial port. `None` if the printer has none.
    fn open(&self) -> Option<Status> {
        let id = serial_port(&self.device)?;
        let mut channel = None;
        Delegate::keep(&self.delegate);
        // SAFETY: called on the main thread, with a delegate that lives until the channel closes.
        let status = unsafe {
            self.device.openRFCOMMChannelAsync_withChannelID_delegate(
                Some(&mut channel),
                id,
                Some(&self.delegate),
            )
        };
        if status != 0 {
            self.delegate.release();
        }
        self.channel.replace(channel);
        Some(status)
    }

    /// The most bytes a write can carry.
    fn most(&self) -> usize {
        self.channel
            .borrow()
            .as_ref()
            // SAFETY: called on the main thread.
            .map_or(0, |channel| usize::from(unsafe { channel.getMTU() }))
    }

    /// Sends a piece of at most [`Self::most`] bytes.
    fn write(&self, piece: Vec<u8>) -> Option<Status> {
        let channel = self.channel.borrow();
        let length = u16::try_from(piece.len()).ok()?;
        // The one before was sent already.
        self.delegate.ivars().piece.replace(piece);
        let data = self.delegate.ivars().piece.borrow_mut().as_mut_ptr();
        // SAFETY: called on the main thread. The delegate keeps the bytes until the next write,
        // which waits for this one to end. IOBluetooth only hands the last pointer back.
        Some(unsafe {
            channel
                .as_ref()?
                .writeAsync_length_refcon(data.cast(), length, ptr::null_mut())
        })
    }
}

impl Drop for Objects {
    fn drop(&mut self) {
        if let Some(channel) = self.channel.take() {
            // SAFETY: called on the main thread, where `MainThreadBound` drops this. The delegate
            // lives until the channel closes.
            let status = unsafe { channel.closeChannel() };
            if status != 0 {
                log::debug!("could not close the connection to the Bluetooth printer: {status:#x}");
            }
        }
    }
}

/// An open connection to a printer's serial port, closed when dropped.
struct Port {
    objects: MainThreadBound<Objects>,
    events: mpsc::UnboundedReceiver<Event>,
}

impl Port {
    async fn open(address: Address) -> Result<Self, Error> {
        let (tell, events) = mpsc::unbounded_channel();
        let objects = run_on_main(|main| {
            Objects::new(main, address, tell).map(|objects| MainThreadBound::new(objects, main))
        })
        .ok_or_else(|| Error::System("macOS does not know the device".into()))?;
        let mut port = Self { objects, events };
        check(port.objects.get_on_main(Objects::ask_services))?;
        check(
            port.wait(|event| match event {
                Event::Services(status) => Some(status),
                _ => None,
            })
            .await?,
        )?;
        check(port.objects.get_on_main(Objects::open).ok_or_else(|| {
            Error::System("the printer has no serial port over Bluetooth".into())
        })?)?;
        check(
            port.wait(|event| match event {
                Event::Opened(status) => Some(status),
                _ => None,
            })
            .await?,
        )?;
        Ok(port)
    }

    async fn write(&mut self, data: &[u8]) -> Result<(), Error> {
        let most = self.objects.get_on_main(Objects::most).max(1);
        for piece in data.chunks(most) {
            let piece = piece.to_vec();
            let status = self
                .objects
                .get_on_main(|objects| objects.write(piece))
                .ok_or_else(closed)?;
            check(status)?;
            // Once the last one was handed to the Bluetooth adapter, at the printer's pace.
            check(
                self.wait(|event| match event {
                    Event::Written(status) => Some(status),
                    _ => None,
                })
                .await?,
            )?;
        }
        Ok(())
    }

    /// Waits for the event that `expected` recognizes.
    async fn wait(&mut self, expected: impl Fn(Event) -> Option<Status>) -> Result<Status, Error> {
        loop {
            match self.events.recv().await {
                None | Some(Event::Closed) => return Err(closed()),
                Some(event) => {
                    if let Some(status) = expected(event) {
                        return Ok(status);
                    }
                }
            }
        }
    }
}

fn closed() -> Error {
    Error::System("the printer closed the connection".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_addresses_as_macos_writes_them() {
        let address = parse("00-11-22-aa-bb-cc").unwrap();
        assert_eq!(address.to_string(), "00:11:22:AA:BB:CC");
        assert_eq!(parse("MPT-II"), None);
    }

    #[test]
    fn reports_the_errors_of_macos() {
        assert!(check(0).is_ok());
        // kIOReturnNotOpen
        let error = check(0xe000_02cd_u32.cast_signed()).unwrap_err();
        assert_eq!(error.to_string(), "macOS error 0xe00002cd");
    }
}
