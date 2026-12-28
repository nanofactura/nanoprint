//! Systems without direct Bluetooth printing. On macOS it needs IOBluetooth and the user's consent
//! to use Bluetooth; meanwhile, the Printers tab does not offer it there.

use std::future::{Ready, ready};

use super::{BluetoothPrinter, Device, Error, Turn};

pub fn devices() -> Ready<Result<Vec<Device>, Error>> {
    ready(Err(Error::Unavailable))
}

pub fn send(_printer: &BluetoothPrinter, _data: Vec<u8>, _turn: Turn) -> Ready<Result<(), Error>> {
    ready(Err(Error::Unavailable))
}
