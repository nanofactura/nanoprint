//! What printing over Bluetooth Low Energy (BLE) has in common on every system. BLE has no serial
//! port: each printer has a service with a characteristic that takes the bytes to print, a few at a
//! time. The services are not standard, but nearly every receipt printer uses one of a few
//! ([`SERVICES`]). Most of these printers cannot be paired, so NanoPrint looks for the ones nearby
//! while the user adds one.

use std::time::Duration;

use tokio::time::{sleep, timeout};

use super::{CLOSE_DELAY, Error, uuid};

/// A service that takes ESC/POS bytes.
pub struct Service {
    uuid: u128,
    /// Where its bytes usually go.
    characteristic: u128,
    /// Whether it is meant for printers. The others are serial ports, which scales, lamps and
    /// sensors have too: a device that offers one of them may not be a printer.
    pub of_printers: bool,
}

/// The services NanoPrint prints through, in order of preference: a printer often has several. It
/// writes to no other, as it cannot know what that would do to the device.
const SERVICES: [Service; 8] = [
    // The one most receipt printers have.
    Service {
        uuid: short(0x18f0),
        characteristic: short(0x2af1),
        of_printers: true,
    },
    // The serial port of Microchip's (ISSC) modules, in Epson's portable printers among others.
    Service {
        uuid: 0x4953_5343_fe7d_4ae5_8fa9_9faf_d205_e455,
        characteristic: 0x4953_5343_8841_43f4_a8d4_ecbe_3472_9bb3,
        of_printers: false,
    },
    Service {
        uuid: 0xe781_0a71_73ae_499d_8c15_faa9_aef0_c3f2,
        characteristic: 0xbef8_d6c9_9c21_4c9e_b632_bd58_c100_9f9f,
        of_printers: true,
    },
    // Serial ports of generic modules.
    Service {
        uuid: short(0xff00),
        characteristic: short(0xff02),
        of_printers: false,
    },
    Service {
        uuid: short(0xfff0),
        characteristic: short(0xfff2),
        of_printers: false,
    },
    Service {
        uuid: short(0xffe0),
        characteristic: short(0xffe1),
        of_printers: false,
    },
    Service {
        uuid: short(0xffe5),
        characteristic: short(0xffe9),
        of_printers: false,
    },
    // Nordic's serial port.
    Service {
        uuid: 0x6e40_0001_b5a3_f393_e0a9_e50e_24dc_ca9e,
        characteristic: 0x6e40_0002_b5a3_f393_e0a9_e50e_24dc_ca9e,
        of_printers: false,
    },
];

/// How long to look for devices when the user adds a printer. Printers announce themselves once or
/// twice a second.
pub const SCAN_TIME: Duration = Duration::from_secs(5);
/// How long to look for a printer the user added that does not answer.
pub const FIND_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for the printer to connect and say what services it has. Windows itself gives
/// up on one that is off after 7 seconds; macOS never does.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long the printer may take to take in each piece of a job.
const PIECE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a whole job may take. BLE is slow (a few KB per second), but this is some 900 KB, much
/// more than any ticket: without a limit, one message could keep the printer busy for hours.
const JOB_TIMEOUT: Duration = Duration::from_mins(5);
/// The most bytes sent at a time, when the printer takes that many: common printers are known to
/// work with it.
const PIECE: usize = 100;
/// What every BLE connection takes at a time: 23 bytes, less 3 of the protocol's own.
const SMALLEST_PIECE: usize = 20;
/// The most bytes per second for printers that do not confirm each piece, which lose what arrives
/// faster than they take it. A common 58 mm printer (`POS58-B`) takes about 3 KB per second.
const UNCONFIRMED_RATE: u32 = 3_000;

/// A UUID of the short form the Bluetooth specification assigns.
pub const fn short(uuid: u16) -> u128 {
    ((uuid as u128) << 96) | 0x0000_0000_0000_1000_8000_0080_5f9b_34fb
}

/// The printer a job goes to, as each system reaches it.
pub trait Printer {
    type Outlet: Outlet + Send;

    /// Connects to the printer and finds where to write to it: nowhere, if it has no service
    /// NanoPrint knows. Sends nothing, so it can be tried again. Dropping what it returns, or
    /// giving up on it halfway, closes the connection.
    fn reach(&mut self) -> impl Future<Output = Result<Option<Self::Outlet>, Error>> + Send;

    /// Waits until the printer announces itself, for [`FIND_TIMEOUT`] at most.
    fn find(&mut self) -> impl Future<Output = Result<(), Error>> + Send;
}

/// What takes the bytes to print, over an open connection. Tests simulate it.
pub trait Outlet {
    /// How it takes them.
    fn terms(&self) -> Terms;

    /// Hands over one piece. Ends when the printer confirms it, if it does.
    fn write(&mut self, piece: &[u8]) -> impl Future<Output = Result<(), Error>> + Send;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Terms {
    /// The most bytes at a time.
    pub piece: usize,
    /// Whether the printer confirms each piece, which also keeps the sender at its pace.
    pub confirms: bool,
}

/// Sends `data` over a new connection to `printer`.
pub async fn print(printer: &mut impl Printer, data: &[u8]) -> Result<(), Error> {
    let outlet = match reach(printer).await {
        Ok(outlet) => outlet,
        // Systems forget the devices that are not paired, and only open those they heard lately. A
        // first try can also fail by itself.
        Err(error) => {
            log::info!("looking for the Bluetooth printer: {error}");
            printer.find().await?;
            reach(printer).await?
        }
    };
    let mut outlet = outlet.ok_or_else(|| {
        Error::System("it has no Bluetooth print service that NanoPrint knows".into())
    })?;
    send_pieces(&mut outlet, data).await?;
    sleep(CLOSE_DELAY).await;
    Ok(())
}

async fn reach<P: Printer>(printer: &mut P) -> Result<Option<P::Outlet>, Error> {
    timeout(CONNECT_TIMEOUT, printer.reach())
        .await
        .map_err(|_| no_answer())?
}

pub fn no_answer() -> Error {
    Error::System("the printer did not answer".into())
}

pub fn not_found() -> Error {
    Error::System("the printer is off, far away or connected to another device".into())
}

/// Sends `data` in pieces. A printer that confirms each one sets the pace; for the others it is
/// [`UNCONFIRMED_RATE`]. A failure ends the job, as does [`JOB_TIMEOUT`]: sending a piece again
/// could print it twice.
async fn send_pieces(outlet: &mut impl Outlet, data: &[u8]) -> Result<(), Error> {
    let Terms { piece, confirms } = outlet.terms();
    let pause =
        Duration::from_secs(1) * u32::try_from(piece).unwrap_or(u32::MAX) / UNCONFIRMED_RATE;
    let pieces = async {
        for piece in data.chunks(piece) {
            timeout(PIECE_TIMEOUT, outlet.write(piece))
                .await
                .map_err(|_| Error::System("the printer stopped taking data".into()))??;
            if !confirms {
                sleep(pause).await;
            }
        }
        Ok(())
    };
    timeout(JOB_TIMEOUT, pieces).await.map_err(|_| {
        Error::System("the job is too long for a Bluetooth Low Energy printer".into())
    })?
}

/// A characteristic of a device. `H` is the system's own object, which tests do without.
pub struct Characteristic<H> {
    pub service: u128,
    pub uuid: u128,
    pub confirms: bool,
    pub writable: bool,
    pub handle: H,
}

impl<H> Characteristic<H> {
    /// How it takes the bytes, when a write can carry `most`.
    pub fn terms(&self, most: usize) -> Terms {
        let terms = Terms {
            piece: most.clamp(SMALLEST_PIECE, PIECE),
            confirms: self.confirms,
        };
        log::info!(
            "printing over Bluetooth service {}, characteristic {}, {} bytes at a time, \
             confirmed: {}",
            uuid::text(self.service),
            uuid::text(self.uuid),
            terms.piece,
            terms.confirms
        );
        terms
    }
}

/// The characteristic that prints: that of the first of [`SERVICES`] the device has. Some printers
/// use another characteristic in the same service.
pub fn choose<H>(found: &[Characteristic<H>]) -> Option<&Characteristic<H>> {
    let chosen = SERVICES.iter().find_map(|service| {
        let mut writable = found
            .iter()
            .filter(|found| found.service == service.uuid && found.writable);
        let first = writable.clone().next();
        writable
            .find(|found| found.uuid == service.characteristic)
            .or(first)
    });
    if chosen.is_none() {
        // What is needed to support it.
        for known in found {
            log::info!(
                "Bluetooth service {}, characteristic {}, writable: {}",
                uuid::text(known.service),
                uuid::text(known.uuid),
                known.writable
            );
        }
    }
    chosen
}

/// The service with this UUID, if it is one of those NanoPrint prints through.
pub fn known(service: u128) -> Option<&'static Service> {
    SERVICES.iter().find(|known| known.uuid == service)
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
        assert_eq!(short(0x18f0), 0x0000_18f0_0000_1000_8000_0080_5f9b_34fb);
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
        assert!(known(short(0xae30)).is_none());
    }

    #[test]
    fn a_serial_port_does_not_make_a_device_a_printer() {
        assert!(known(short(0x18f0)).unwrap().of_printers);
        // What a scale or a lamp may also offer.
        for service in [0xffe0, 0xffe5, 0xfff0] {
            assert!(!known(short(service)).unwrap().of_printers);
        }
    }

    #[test]
    fn sends_what_the_connection_carries_within_what_printers_are_known_to_take() {
        let printer = characteristic(0x18f0, 0x2af1, true);
        for (most, piece) in [(0, 20), (20, 20), (64, 64), (100, 100), (512, 100)] {
            assert_eq!(printer.terms(most).piece, piece);
        }
    }

    /// A job of about 9 KB, a long ticket, with no two pieces alike.
    fn long_ticket() -> Vec<u8> {
        (0..4_500_u16).flat_map(u16::to_le_bytes).collect()
    }

    const CONFIRMS: Terms = Terms {
        piece: PIECE,
        confirms: true,
    };

    /// A simulated printer: says how long it takes to take in a piece, and how that ends.
    struct Simulated<F>(Terms, F);

    impl<F: FnMut(&[u8]) -> (Duration, Result<(), Error>)> Outlet for Simulated<F> {
        fn terms(&self) -> Terms {
            self.0
        }

        fn write(&mut self, piece: &[u8]) -> impl Future<Output = Result<(), Error>> + Send {
            let (delay, result) = (self.1)(piece);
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
        for piece in [SMALLEST_PIECE, 64, PIECE] {
            let (mut received, mut waiting, mut last) = (Vec::new(), 0_usize, Instant::now());
            let terms = Terms {
                piece,
                confirms: false,
            };
            let mut printer = Simulated(terms, |piece: &[u8]| {
                let taken = usize::try_from(last.elapsed().as_millis()).unwrap() * 3;
                last = Instant::now();
                waiting = waiting.saturating_sub(taken);
                if waiting + piece.len() <= MEMORY {
                    waiting += piece.len();
                    received.extend_from_slice(piece);
                }
                (Duration::ZERO, Ok(()))
            });
            send_pieces(&mut printer, &ticket).await.unwrap();
            assert!(received == ticket, "lost data in pieces of {piece}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_printer_that_confirms_sets_the_pace() {
        let ticket = long_ticket();
        let start = Instant::now();
        let mut received = Vec::new();
        let mut printer = Simulated(CONFIRMS, |piece: &[u8]| {
            received.extend_from_slice(piece);
            (Duration::from_millis(5), Ok(()))
        });
        send_pieces(&mut printer, &ticket).await.unwrap();
        assert_eq!(received, ticket);
        assert_eq!(start.elapsed(), Duration::from_millis(5) * 90);
    }

    #[tokio::test(start_paused = true)]
    async fn sends_nothing_after_a_piece_fails() {
        let mut pieces = 0;
        let mut printer = Simulated(CONFIRMS, |_: &[u8]| {
            pieces += 1;
            let result = if pieces == 3 {
                Err(no_answer())
            } else {
                Ok(())
            };
            (Duration::ZERO, result)
        });
        let result = send_pieces(&mut printer, &long_ticket()).await;
        assert!(result.is_err());
        assert_eq!(pieces, 3);
    }

    /// A printer without paper stops confirming; one that is only slow gets the whole job.
    #[tokio::test(start_paused = true)]
    async fn gives_up_on_a_printer_that_stops_but_not_on_a_slow_one() {
        let ticket = long_ticket();
        let mut slow = Simulated(CONFIRMS, |_: &[u8]| (PIECE_TIMEOUT / 5, Ok(())));
        send_pieces(&mut slow, &ticket).await.unwrap();

        let start = Instant::now();
        let mut stopped = Simulated(CONFIRMS, |_: &[u8]| (PIECE_TIMEOUT * 2, Ok(())));
        let result = send_pieces(&mut stopped, &ticket).await;
        assert!(result.is_err());
        assert_eq!(start.elapsed(), PIECE_TIMEOUT);
    }

    /// A page may send 2 MiB and ask for ten copies.
    #[tokio::test(start_paused = true)]
    async fn ends_a_job_that_would_keep_the_printer_for_hours() {
        let start = Instant::now();
        let mut sent = 0;
        let terms = Terms {
            confirms: false,
            ..CONFIRMS
        };
        let mut printer = Simulated(terms, |piece: &[u8]| {
            sent += piece.len();
            (Duration::ZERO, Ok(()))
        });
        let result = send_pieces(&mut printer, &vec![0; 20 << 20]).await;
        assert!(result.unwrap_err().to_string().contains("too long"));
        assert_eq!(start.elapsed(), JOB_TIMEOUT);
        assert!((800_000..=900_000).contains(&sent), "{sent}");
    }

    /// What a simulated printer does each time NanoPrint tries to connect to it.
    #[derive(Clone, Copy)]
    enum Reply {
        Nothing,
        Refusal,
        NoService,
        Prints,
    }

    /// A printer that answers each try to connect with the next of its replies, and counts what
    /// NanoPrint does.
    struct Moody {
        replies: Vec<Reply>,
        tries: usize,
        searches: usize,
        nearby: bool,
    }

    impl Moody {
        fn new(replies: &[Reply]) -> Self {
            Self {
                replies: replies.to_vec(),
                tries: 0,
                searches: 0,
                nearby: true,
            }
        }
    }

    impl Printer for Moody {
        type Outlet = Simulated<fn(&[u8]) -> (Duration, Result<(), Error>)>;

        async fn reach(&mut self) -> Result<Option<Self::Outlet>, Error> {
            let reply = self.replies[self.tries];
            self.tries += 1;
            match reply {
                Reply::Nothing => std::future::pending().await,
                Reply::Refusal => Err(no_answer()),
                Reply::NoService => Ok(None),
                Reply::Prints => Ok(Some(Simulated(CONFIRMS, |_| (Duration::ZERO, Ok(()))))),
            }
        }

        fn find(&mut self) -> impl Future<Output = Result<(), Error>> + Send {
            self.searches += 1;
            std::future::ready(self.nearby.then_some(()).ok_or_else(not_found))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn looks_for_a_printer_that_does_not_connect_and_tries_once_more() {
        for first in [Reply::Nothing, Reply::Refusal] {
            let mut printer = Moody::new(&[first, Reply::Prints]);
            print(&mut printer, b"ticket").await.unwrap();
            assert_eq!((printer.tries, printer.searches), (2, 1));
        }

        let mut printer = Moody::new(&[Reply::Prints]);
        print(&mut printer, b"ticket").await.unwrap();
        assert_eq!((printer.tries, printer.searches), (1, 0));

        let mut away = Moody {
            nearby: false,
            ..Moody::new(&[Reply::Refusal])
        };
        assert!(print(&mut away, b"ticket").await.is_err());
        assert_eq!((away.tries, away.searches), (1, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_try_again_without_a_print_service() {
        let mut printer = Moody::new(&[Reply::NoService]);
        let error = print(&mut printer, b"ticket").await.unwrap_err();
        assert!(error.to_string().contains("no Bluetooth print service"));
        assert_eq!((printer.tries, printer.searches), (1, 0));
    }
}
