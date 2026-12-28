//! Printers installed in the operating system, printed to in raw mode (the bytes reach the printer
//! untouched by the driver), and printers the user adds in NanoPrint: over the network
//! ([`network`]) or Bluetooth ([`bluetooth`]).

pub mod bluetooth;
#[cfg(not(windows))]
mod cups;
pub mod network;
pub mod status;
#[cfg(windows)]
mod windows;

#[cfg(not(windows))]
pub use cups::{POLL_IDLE, POLL_WITH_JOBS, Waker, Watch, cancel, list, print_raw, waiting_jobs};
#[cfg(windows)]
pub use windows::{POLL_IDLE, POLL_WITH_JOBS, Waker, Watch, cancel, list, print_raw, waiting_jobs};

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

use serde::Serialize;
use tokio::sync::{Notify, OwnedMutexGuard};

use crate::server::Printer;

/// Longest name of a printer the user adds, in characters.
const MAX_NAME: usize = 64;

/// Windows ports of printers that save a file or send a fax instead of printing.
const VIRTUAL_PORTS: [&str; 5] = ["PORTPROMPT:", "FILE:", "NUL:", "SHRFAX:", "XPSPort:"];
/// Words in the name or driver of such printers, on any system: `Microsoft Print to PDF`,
/// `Microsoft XPS Document Writer`, `Fax`, `OneNote`, `MS Publisher Color Printer`, CUPS-PDF…
const VIRTUAL_WORDS: [&str; 6] = [
    "pdf",
    "xps",
    "fax",
    "onenote",
    "ms publisher",
    "document writer",
];

/// Why raw ESC/POS bytes cannot reach a printer's paper. Such printers are not offered to web
/// pages unless the user offers them, and get no test page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Limitation {
    /// It makes files or sends faxes: a PDF writer saves the bytes as a broken file.
    Virtual,
    /// A printer redirected by Remote Desktop through Easy Print, which turns every job into an
    /// XPS document and drops raw data by design (Microsoft KB 2827141).
    EasyPrint,
}

/// What keeps `printer` from printing raw tickets, if anything.
pub fn limitation(printer: &Printer) -> Option<Limitation> {
    let port = printer.connection.as_deref().unwrap_or_default();
    let driver = printer.driver.as_deref().unwrap_or_default().to_lowercase();
    let described = format!("{} {driver}", printer.name).to_lowercase();
    if driver.contains("easy print") {
        Some(Limitation::EasyPrint)
    } else if VIRTUAL_PORTS
        .iter()
        .any(|virtual_port| port.eq_ignore_ascii_case(virtual_port))
        || port.to_lowercase().starts_with("microsoft.office.onenote")
        || VIRTUAL_WORDS.iter().any(|word| described.contains(word))
    {
        Some(Limitation::Virtual)
    } else {
        None
    }
}

/// The name for a printer the user adds, trimmed, or `None` if it cannot be used.
fn check_name(name: &str) -> Option<String> {
    let name = name.trim();
    let valid =
        !name.is_empty() && name.chars().count() <= MAX_NAME && !name.chars().any(char::is_control);
    valid.then(|| name.to_owned())
}

/// One connection at a time per printer the user added: most take a single one, and two jobs at
/// once would mix on paper or fail. Jobs to different printers do not wait for each other.
#[derive(Default)]
pub struct Links(Mutex<HashMap<String, Arc<Link>>>);

#[derive(Default)]
struct Link {
    turn: Arc<tokio::sync::Mutex<()>>,
    removed: Notify,
}

/// A job's turn to use a printer. The next job waits until it is dropped.
pub type Turn = OwnedMutexGuard<()>;

impl Links {
    /// Runs `job` after the jobs already going to the printer at `address`. Stops it, and returns
    /// `None`, when `stopped` ends or the user removes the printer.
    pub async fn run<F: Future>(
        &self,
        address: String,
        stopped: impl Future<Output = ()>,
        job: impl FnOnce(Turn) -> F,
    ) -> Option<F::Output> {
        let link = Arc::clone(
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(address)
                .or_default(),
        );
        tokio::select! {
            biased;
            () = link.removed.notified() => None,
            () = stopped => None,
            done = async { job(Arc::clone(&link.turn).lock_owned().await).await } => Some(done),
        }
    }

    /// Stops the jobs going to the printer at `address`, which the user removed.
    pub fn stop(&self, address: &str) {
        let links = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(link) = links.get(address) {
            link.removed.notify_waiters();
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{operation} failed: {source}")]
    Os {
        operation: &'static str,
        source: std::io::Error,
    },
    #[error("{0}")]
    Command(String),
}

#[cfg(test)]
mod tests {
    use std::{future, pin::pin};

    use futures_util::poll;

    use super::*;

    fn printer(name: &str, driver: Option<&str>, port: Option<&str>) -> Printer {
        Printer {
            name: name.to_owned(),
            driver: driver.map(str::to_owned),
            connection: port.map(str::to_owned),
            default: false,
        }
    }

    #[test]
    fn checks_the_names_of_added_printers() {
        assert_eq!(check_name(" POS\n").as_deref(), Some("POS"));
        assert_eq!(check_name("  "), None);
        assert_eq!(check_name("PO\u{1b}S"), None);
        assert!(check_name(&"ñ".repeat(64)).is_some());
        assert_eq!(check_name(&"x".repeat(65)), None);
    }

    #[tokio::test]
    async fn sends_one_job_at_a_time_to_each_printer() {
        let links = Links::default();
        let job = |address: &str| {
            links.run(address.into(), future::pending(), |turn| {
                future::ready(turn)
            })
        };
        let first = job("a").await.unwrap();
        // Another printer does not wait.
        drop(job("b").await.unwrap());
        let mut second = pin!(job("a"));
        assert!(poll!(second.as_mut()).is_pending());
        drop(first);
        assert!(second.await.is_some());
    }

    #[tokio::test]
    async fn stops_the_jobs_of_a_revoked_site_or_a_removed_printer() {
        let links = Links::default();
        let endless = |_: Turn| future::pending::<()>();
        let mut printing = pin!(links.run("a".into(), future::pending(), endless));
        let mut waiting = pin!(links.run("a".into(), future::pending(), endless));
        let mut other = pin!(links.run("b".into(), future::pending(), endless));
        for job in [&mut printing, &mut waiting, &mut other] {
            assert!(poll!(job.as_mut()).is_pending());
        }
        links.stop("a");
        assert!(printing.await.is_none());
        assert!(waiting.await.is_none());
        assert!(poll!(other.as_mut()).is_pending());

        let revoked = links.run("c".into(), future::ready(()), endless);
        assert!(revoked.await.is_none());
    }

    #[test]
    fn recognizes_printers_that_do_not_print_on_paper() {
        let windows = [
            (
                "Microsoft Print to PDF",
                "Microsoft Print To PDF",
                "PORTPROMPT:",
            ),
            (
                "Microsoft XPS Document Writer",
                "Microsoft XPS Document Writer v4",
                "PORTPROMPT:",
            ),
            ("Fax", "Microsoft Shared Fax Driver", "SHRFAX:"),
            (
                "MS Publisher Color Printer",
                "MS Publisher Color Printer",
                "LPT1:",
            ),
            (
                "OneNote (Desktop)",
                "Send to Microsoft OneNote 16 Driver",
                "nul:",
            ),
            ("Generic / Text Only", "Generic / Text Only", "FILE:"),
        ];
        for (name, driver, port) in windows {
            assert_eq!(
                limitation(&printer(name, Some(driver), Some(port))),
                Some(Limitation::Virtual),
                "{name}"
            );
        }
        assert_eq!(
            limitation(&printer("Cups-PDF", None, None)),
            Some(Limitation::Virtual)
        );
    }

    #[test]
    fn recognizes_printers_redirected_through_easy_print() {
        let redirected = printer(
            "POS-58 (2 redireccionado)",
            Some("Remote Desktop Easy Print"),
            Some("TS00"),
        );
        assert_eq!(limitation(&redirected), Some(Limitation::EasyPrint));
    }

    #[test]
    fn keeps_printers_that_print_on_paper() {
        let physical = [
            printer("POS-58", Some("POS-58"), Some("USB002")),
            printer(
                "EPSON TM-T20II",
                Some("EPSON TM-T20II Receipt5"),
                Some("ESDPRT001"),
            ),
            printer(
                "XP-80C",
                Some("Generic / Text Only"),
                Some("IP_192.168.1.50"),
            ),
            printer(
                "Generic / Text Only",
                Some("Generic / Text Only"),
                Some("USB001"),
            ),
            printer("POS_80", None, None),
        ];
        for printer in physical {
            assert_eq!(limitation(&printer), None, "{}", printer.name);
        }
    }
}
