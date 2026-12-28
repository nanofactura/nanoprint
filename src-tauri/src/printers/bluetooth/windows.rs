//! Classic Bluetooth through Winsock (`AF_BTH`), which needs no COM port.
#![allow(unsafe_code)]

use std::{
    io,
    mem::MaybeUninit,
    ptr,
    time::{Duration, Instant},
};

use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use windows_sys::{
    Win32::{
        Devices::Bluetooth::{
            AF_BTH, BTHNS_RESULT_DEVICE_AUTHENTICATED, BTHNS_RESULT_DEVICE_REMEMBERED,
            BTHPROTO_RFCOMM, NS_BTH, SOCKADDR_BTH,
        },
        Foundation::HANDLE,
        Networking::WinSock::{
            LUP_CONTAINERS, LUP_RETURN_ADDR, LUP_RETURN_NAME, LUP_RETURN_TYPE, WSA_E_NO_MORE,
            WSAEFAULT, WSAENOMORE, WSALookupServiceBeginW, WSALookupServiceEnd,
            WSALookupServiceNextW, WSAQUERYSETW, WSASERVICE_NOT_FOUND,
        },
    },
    core::GUID,
};

use super::{
    Address, BluetoothPrinter, CLOSE_DELAY, Device, Error, Kind, WRITE_TIMEOUT, is_printer,
    low_energy, merge,
};
use crate::printers::windows::wide_to_string;

/// The Serial Port service. Windows asks the printer which RFCOMM channel it is on.
const SERIAL_PORT: GUID = GUID::from_u128(0x0000_1101_0000_1000_8000_0080_5f9b_34fb);
/// The paired devices, with their names, classes and addresses. Without `LUP_FLUSHCACHE`, which
/// would search for devices nearby.
const LOOKUP: u32 = LUP_CONTAINERS | LUP_RETURN_NAME | LUP_RETURN_TYPE | LUP_RETURN_ADDR;
/// Room for one device of the list; grown when Windows asks for more.
const RESULT_SIZE: usize = 4096;
/// Bytes sent at a time, so the time limit is checked along a long job.
const CHUNK: usize = 1024;
/// How long closing the connection may wait for the last bytes to go out.
const LINGER: Duration = Duration::from_secs(10);

pub async fn devices() -> Result<Vec<Device>, Error> {
    // Without Bluetooth, this fails at once and nothing is searched.
    let classic = blocking(list).await??;
    Ok(match low_energy::devices().await {
        Ok(low_energy) => merge(classic, low_energy),
        // Older Bluetooth adapters only have the classic one.
        Err(error) => {
            log::warn!("could not look for Bluetooth Low Energy devices: {error}");
            classic
        }
    })
}

pub async fn send(printer: &BluetoothPrinter, data: Vec<u8>) -> Result<(), Error> {
    let address = printer.address;
    if printer.kind != Kind::Classic {
        return low_energy::send(address, printer.kind, &data).await;
    }
    blocking(move || print(address, &data))
        .await?
        .map_err(|error| Error::System(error.to_string()))
}

/// Winsock's Bluetooth calls block. Each is bounded: Windows gives up on a printer that is off
/// after some seconds, and sending has [`WRITE_TIMEOUT`].
async fn blocking<T: Send + 'static>(
    call: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Error> {
    tauri::async_runtime::spawn_blocking(call)
        .await
        .map_err(|error| Error::System(error.to_string()))
}

fn socket() -> io::Result<Socket> {
    Socket::new(
        Domain::from(i32::from(AF_BTH)),
        Type::STREAM,
        Some(Protocol::from(BTHPROTO_RFCOMM.cast_signed())),
    )
}

fn print(address: Address, data: &[u8]) -> io::Result<()> {
    let socket = socket()?;
    socket.connect(&serial_port(address)?)?;
    socket.set_linger(Some(LINGER))?;
    let deadline = Instant::now() + WRITE_TIMEOUT;
    let mut rest = data;
    while !rest.is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the printer stopped taking data",
            ));
        }
        socket.set_write_timeout(Some(left))?;
        let sent = socket.send(&rest[..rest.len().min(CHUNK)])?;
        rest = &rest[sent..];
    }
    drain(&socket);
    Ok(())
}

/// Reads and drops what the printer answers (status bytes) for [`CLOSE_DELAY`], or until it closes.
fn drain(socket: &Socket) {
    let deadline = Instant::now() + CLOSE_DELAY;
    let mut sink = [MaybeUninit::uninit(); 256];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        // The job is already sent: an error here only means there is nothing more to read.
        if left.is_zero()
            || socket.set_read_timeout(Some(left)).is_err()
            || !matches!(socket.recv(&mut sink), Ok(1..))
        {
            return;
        }
    }
}

/// The Serial Port service of the device at `address`.
fn serial_port(address: Address) -> io::Result<SockAddr> {
    let remote = SOCKADDR_BTH {
        addressFamily: AF_BTH,
        btAddr: address.number(),
        serviceClassId: SERIAL_PORT,
        port: 0,
    };
    // SAFETY: the storage is larger than SOCKADDR_BTH, which is written whole along with its
    // length; its first field is the address family.
    let ((), address) = unsafe {
        SockAddr::try_init(|storage, length| {
            storage.cast::<SOCKADDR_BTH>().write_unaligned(remote);
            *length = size(size_of::<SOCKADDR_BTH>()).cast_signed();
            Ok(())
        })
    }?;
    Ok(address)
}

fn list() -> Result<Vec<Device>, Error> {
    // Fails on a computer without Bluetooth. It also starts Winsock, which the lookup needs.
    let _socket = socket().map_err(|error| {
        log::info!("Bluetooth is not available: {error}");
        Error::Unavailable
    })?;
    let query = WSAQUERYSETW {
        dwSize: size(size_of::<WSAQUERYSETW>()),
        dwNameSpace: NS_BTH,
        ..Default::default()
    };
    let mut handle = HANDLE::default();
    // SAFETY: `query` is valid for the call and `handle` is a valid out pointer.
    if unsafe { WSALookupServiceBeginW(&raw const query, LOOKUP, &raw mut handle) } != 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            // What Windows answers while Bluetooth is off.
            Some(WSASERVICE_NOT_FOUND) => Err(Error::Unavailable),
            Some(WSAENOMORE | WSA_E_NO_MORE) => Ok(Vec::new()),
            _ => Err(Error::System(error.to_string())),
        };
    }
    let lookup = Lookup(handle);
    let mut devices = Vec::new();
    while let Some(found) = lookup.next(&query)? {
        devices.extend(found.device());
    }
    Ok(devices)
}

/// A device lookup, ended when dropped.
struct Lookup(HANDLE);

impl Lookup {
    fn next(&self, query: &WSAQUERYSETW) -> Result<Option<Found>, Error> {
        let mut needed = size(RESULT_SIZE);
        // Asked again when the device does not fit.
        for _ in 0..3 {
            // `u64` keeps the structure at the start of the buffer aligned.
            let mut buffer = vec![0_u64; (needed as usize).div_ceil(8)];
            let mut length = size(buffer.len() * 8);
            let result = buffer.as_mut_ptr().cast::<WSAQUERYSETW>();
            // SAFETY: the buffer is aligned and has room for the structure, at least RESULT_SIZE.
            unsafe { result.write(*query) };
            // SAFETY: the lookup is open and `result` is writable for `length` bytes.
            let status = unsafe { WSALookupServiceNextW(self.0, LOOKUP, &raw mut length, result) };
            if status == 0 {
                return Ok(Some(Found(buffer)));
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(WSAENOMORE | WSA_E_NO_MORE) => return Ok(None),
                Some(WSAEFAULT) if length > needed => needed = length,
                _ => return Err(Error::System(error.to_string())),
            }
        }
        Err(Error::System("a device description kept growing".into()))
    }
}

impl Drop for Lookup {
    fn drop(&mut self) {
        // SAFETY: the handle came from WSALookupServiceBeginW and is closed exactly once.
        unsafe { WSALookupServiceEnd(self.0) };
    }
}

/// One result of a lookup: a buffer that starts with an initialized `WSAQUERYSETW`, whose pointers
/// are null or lead into the same buffer.
struct Found(Vec<u64>);

impl Found {
    /// The device, or `None` when it is not paired (Windows also lists the ones it saw lately).
    fn device(&self) -> Option<Device> {
        // SAFETY: see `Found`.
        let result = unsafe { &*self.0.as_ptr().cast::<WSAQUERYSETW>() };
        let paired = BTHNS_RESULT_DEVICE_AUTHENTICATED | BTHNS_RESULT_DEVICE_REMEMBERED;
        if result.dwOutputFlags & paired == 0 || result.dwNumberOfCsAddrs == 0 {
            return None;
        }
        // SAFETY: a non-null pointer to at least one address, as the count says.
        let remote = unsafe { result.lpcsaBuffer.as_ref() }?.RemoteAddr;
        if remote.lpSockaddr.is_null()
            || usize::try_from(remote.iSockaddrLength).ok()? < size_of::<SOCKADDR_BTH>()
        {
            return None;
        }
        // SAFETY: the address is not null and has the size of a SOCKADDR_BTH, which is packed.
        let remote = unsafe { ptr::read_unaligned(remote.lpSockaddr.cast::<SOCKADDR_BTH>()) };
        let [_, _, address @ ..] = remote.btAddr.to_be_bytes();
        let address = Address(address);
        // SAFETY: null or a pointer into the buffer. The class travels in the GUID's first field.
        let class = unsafe { result.lpServiceClassId.as_ref() }.map_or(0, |class| class.data1);
        // SAFETY: null or a NUL-terminated string in the buffer.
        let name = unsafe { wide_to_string(result.lpszServiceInstanceName) };
        Some(Device {
            name: name
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| address.to_string()),
            address,
            kind: Kind::Classic,
            printer: is_printer(class),
        })
    }
}

/// A structure size, as Windows takes it.
fn size(bytes: usize) -> u32 {
    u32::try_from(bytes).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::Networking::WinSock::{CSADDR_INFO, SOCKET_ADDRESS};

    use super::*;

    const ADDRESS: Address = Address([0x00, 0x11, 0x22, 0xaa, 0xbb, 0xcc]);

    /// What the lookup would say of a device at [`ADDRESS`].
    fn found(name: &str, class: u32, flags: u32) -> Option<Device> {
        let mut name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let mut class = GUID {
            data1: class,
            ..GUID::from_u128(0)
        };
        let mut remote = SOCKADDR_BTH {
            addressFamily: AF_BTH,
            btAddr: 0x0011_22aa_bbcc,
            ..Default::default()
        };
        let mut addresses = CSADDR_INFO {
            RemoteAddr: SOCKET_ADDRESS {
                lpSockaddr: (&raw mut remote).cast(),
                iSockaddrLength: size(size_of::<SOCKADDR_BTH>()).cast_signed(),
            },
            ..Default::default()
        };
        let result = WSAQUERYSETW {
            lpszServiceInstanceName: name.as_mut_ptr(),
            lpServiceClassId: &raw mut class,
            dwNumberOfCsAddrs: 1,
            lpcsaBuffer: &raw mut addresses,
            dwOutputFlags: flags,
            ..Default::default()
        };
        let mut buffer = vec![0_u64; size_of::<WSAQUERYSETW>().div_ceil(8)];
        // SAFETY: the buffer is aligned and has room for the structure.
        unsafe { buffer.as_mut_ptr().cast::<WSAQUERYSETW>().write(result) };
        // Its pointers lead to the variables above, alive until this returns.
        Found(buffer).device()
    }

    #[test]
    fn reads_paired_devices() {
        let printer = Device {
            name: "MPT-II".into(),
            address: ADDRESS,
            kind: Kind::Classic,
            printer: true,
        };
        let device = found("MPT-II", 0x04_0680, BTHNS_RESULT_DEVICE_AUTHENTICATED);
        assert_eq!(device, Some(printer));
        let unnamed = found("", 0x24_0404, BTHNS_RESULT_DEVICE_REMEMBERED).unwrap();
        assert_eq!(unnamed.name, "00:11:22:AA:BB:CC");
        assert!(!unnamed.printer);
    }

    #[test]
    fn leaves_out_devices_that_are_not_paired() {
        assert_eq!(found("Phone", 0x5a_020c, 0), None);
    }

    #[test]
    fn addresses_the_serial_port_service() {
        let address = serial_port(ADDRESS).unwrap();
        assert_eq!(address.family(), AF_BTH);
        assert_eq!(address.len(), 30);
        // SAFETY: `serial_port` wrote a whole SOCKADDR_BTH, which is packed.
        let remote = unsafe { ptr::read_unaligned(address.as_ptr().cast::<SOCKADDR_BTH>()) };
        let (number, channel) = (remote.btAddr, remote.port);
        assert_eq!(number, 0x0011_22aa_bbcc);
        assert_eq!(channel, 0);
    }

    /// With or without Bluetooth on this computer, listing answers instead of failing.
    #[test]
    fn asks_windows_for_the_paired_devices() {
        assert!(matches!(list(), Ok(_) | Err(Error::Unavailable)));
    }
}
