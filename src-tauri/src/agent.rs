//! Connects the print server to the rest of the app: permissions, printers and history.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use futures_util::future::{self, BoxFuture};
use serde_json::Value;
use tauri::{AppHandle, Manager};
use tokio::sync::broadcast;

use crate::{
    identity::Identity,
    monitor::{Listened, Monitor, Subscription},
    onboarding,
    permissions::Permissions,
    printers::{
        self, Links,
        bluetooth::{self, BluetoothPrinter},
        network::{self, NetworkPrinter},
    },
    protocol::{PrintRequest, PrinterTarget},
    server::{Agent, Listener, Printer, PrinterDetails, Rejection},
    settings::{Settings, SettingsStore},
    store::{Decision, Event, EventKind, Store},
    updates::Updates,
};

/// Print jobs a single site may send per minute.
const JOBS_PER_MINUTE: usize = 30;
/// Refused connections recorded in the history per minute. Each origin and reason is recorded
/// once a minute at most, so a page retrying in a loop cannot flood the history.
const REJECTIONS_PER_MINUTE: usize = 20;
/// How long the system's printer list is reused (see [`PrinterCache`]).
const PRINTER_LIST_TTL: Duration = Duration::from_secs(30);
/// How long `printers.detail` waits for the system to count a printer's queue.
const QUEUE_COUNT_TIMEOUT: Duration = Duration::from_secs(2);
const MINUTE: Duration = Duration::from_secs(60);
/// What a page is told about a printer it may not use, or that does not exist.
const PRINTER_NOT_FOUND: &str = "Specified printer could not be found.";

pub struct AppAgent {
    store: Arc<Store>,
    permissions: Arc<Permissions>,
    printers: Arc<PrinterCache>,
    monitor: Arc<Monitor>,
    recent_jobs: Mutex<HashMap<String, RecentJobs>>,
    recent_rejections: Mutex<VecDeque<(Instant, Option<String>, Rejection)>>,
    app: AppHandle,
}

#[derive(Default)]
struct RecentJobs {
    sent: VecDeque<Instant>,
    /// When the history last recorded this site hitting the limit.
    reported_limit: Option<Instant>,
}

enum Admission {
    Allowed,
    /// Over the limit; `report` is true once a minute, so the history gets one entry per minute
    /// of refused jobs instead of one per job.
    Limited {
        report: bool,
    },
}

impl AppAgent {
    pub fn new(
        store: Arc<Store>,
        permissions: Arc<Permissions>,
        printers: Arc<PrinterCache>,
        app: AppHandle,
    ) -> Self {
        Self {
            store,
            permissions,
            printers,
            monitor: Arc::default(),
            recent_jobs: Mutex::default(),
            recent_rejections: Mutex::default(),
            app,
        }
    }

    /// The current preferences, which say the printers web pages may use (Printers tab).
    fn settings(&self) -> Settings {
        self.app.state::<SettingsStore>().get()
    }

    /// The printers web pages may use.
    fn offered(&self) -> BoxFuture<'static, Result<Vec<Destination>, String>> {
        let cache = Arc::clone(&self.printers);
        let settings = self.settings();
        Box::pin(async move {
            let mut printers = all_printers(&cache, &settings).await?;
            printers.retain(|printer| settings.shares(&printer.printer()));
            Ok(printers)
        })
    }

    /// Whether a refused connection should go into the history (see [`REJECTIONS_PER_MINUTE`]).
    fn should_record_rejection(&self, origin: Option<&str>, reason: Rejection) -> bool {
        let now = Instant::now();
        let mut recent = self
            .recent_rejections
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while recent
            .front()
            .is_some_and(|(at, ..)| now.duration_since(*at) > MINUTE)
        {
            recent.pop_front();
        }
        let repeated = recent
            .iter()
            .any(|(_, known, code)| known.as_deref() == origin && *code == reason);
        if repeated || recent.len() >= REJECTIONS_PER_MINUTE {
            return false;
        }
        recent.push_back((now, origin.map(str::to_owned), reason));
        true
    }

    /// Sliding one-minute window per origin.
    fn admit(&self, origin: &str) -> Admission {
        let now = Instant::now();
        let mut recent = self
            .recent_jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let jobs = recent.entry(origin.to_owned()).or_default();
        while jobs
            .sent
            .front()
            .is_some_and(|sent| now.duration_since(*sent) > MINUTE)
        {
            jobs.sent.pop_front();
        }
        if jobs.sent.len() < JOBS_PER_MINUTE {
            jobs.sent.push_back(now);
            return Admission::Allowed;
        }
        let report = jobs
            .reported_limit
            .is_none_or(|reported| now.duration_since(reported) > MINUTE);
        if report {
            jobs.reported_limit = Some(now);
        }
        Admission::Limited { report }
    }
}

impl Agent for AppAgent {
    fn authorize(&self, origin: &str, certificate: Option<String>) -> BoxFuture<'static, bool> {
        let permissions = Arc::clone(&self.permissions);
        let origin = origin.to_owned();
        Box::pin(async move {
            // The site's name and logo are only read when they will be shown: never for a blocked
            // site.
            match permissions.decision_when_ready(&origin).await {
                Some(Decision::Block) => false,
                Some(Decision::Allow) => {
                    if let Some(identity) = identity(certificate).await {
                        permissions.update_identity(&origin, identity);
                    }
                    true
                }
                None => {
                    let identity = identity(certificate).await;
                    permissions.authorize(origin, identity).await
                }
            }
        })
    }

    fn revocations(&self) -> broadcast::Receiver<String> {
        self.permissions.subscribe()
    }

    /// The printers web pages may see: those the system reports or the user added, and the user
    /// offers them.
    fn printers(&self) -> BoxFuture<'static, Result<Vec<Printer>, String>> {
        let offered = self.offered();
        Box::pin(async move { Ok(offered.await?.iter().map(Destination::printer).collect()) })
    }

    fn print(&self, origin: &str, request: PrintRequest) -> BoxFuture<'static, Result<(), String>> {
        // An update waits until printing has been quiet for a while.
        let printing = self.app.state::<Updates>().printing();
        let store = Arc::clone(&self.store);
        let cache = Arc::clone(&self.printers);
        let monitor = Arc::clone(&self.monitor);
        let links = Arc::clone(&self.app.state::<Arc<Links>>());
        let settings = self.settings();
        let origin = origin.to_owned();
        let admission = self.admit(&origin);
        let mut revocations = self.permissions.subscribe();
        Box::pin(async move {
            let _printing = printing;
            if let Admission::Limited { report } = admission {
                if report {
                    let event = Event {
                        origin: Some(&origin),
                        ..Event::default()
                    };
                    record(&store, EventKind::RateLimited, &event);
                }
                return Err("Too many print jobs; try again in a minute".into());
            }
            let job_name = request
                .job_name
                .clone()
                .unwrap_or_else(|| "NanoPrint".into());
            let target = match &request.printer {
                PrinterTarget::Name(name) => name.clone(),
                PrinterTarget::Host { host, port } => format!("{host}:{port}"),
            };
            let bytes = request.data.len() * usize::try_from(request.copies).unwrap_or(1);
            let started = Instant::now();
            let revoked = async {
                // As in the server, missed revocations may have this site's among them.
                while revocations.recv().await.is_ok_and(|other| other != origin) {}
            };
            let result = deliver(&cache, &links, &settings, request, &job_name, revoked).await;
            let event = Event {
                origin: Some(&origin),
                printer: Some(&target),
                job_name: Some(&job_name),
                bytes: Some(bytes),
                duration: Some(started.elapsed()),
                error: result
                    .as_ref()
                    .err()
                    .map(|failure| failure.history.as_str()),
            };
            match &result {
                Ok(delivered) => {
                    record(&store, EventKind::JobPrinted, &event);
                    if let Err(error) = store.touch(&origin) {
                        log::warn!("could not update usage for {origin}: {error}");
                    }
                    match delivered {
                        (Destination::System(printer), Some(job)) => {
                            monitor.printed(&origin, &printer.name, *job, &job_name);
                        }
                        (Destination::System(_), None) => {}
                        (added, _) => {
                            monitor.sent(&origin, &added.printer().name, &job_name);
                        }
                    }
                }
                Err(_) => record(&store, EventKind::JobFailed, &event),
            }
            result.map(drop).map_err(|failure| failure.message)
        })
    }

    fn details(&self) -> BoxFuture<'static, Result<Vec<PrinterDetails>, String>> {
        let offered = self.offered();
        Box::pin(async move {
            let offered = offered.await?;
            let counts = offered.iter().map(|destination| async move {
                let Destination::System(printer) = destination else {
                    return None;
                };
                let name = printer.name.clone();
                let counted =
                    tauri::async_runtime::spawn_blocking(move || printers::waiting_jobs(&name));
                match tokio::time::timeout(QUEUE_COUNT_TIMEOUT, counted).await {
                    Ok(Ok(Ok(count))) => Some(count),
                    Ok(Ok(Err(error))) => {
                        log::debug!("could not count the jobs of {}: {error}", printer.name);
                        None
                    }
                    Ok(Err(_)) | Err(_) => None,
                }
            });
            let counts = future::join_all(counts).await;
            Ok(offered
                .iter()
                .zip(counts)
                .map(|(destination, jobs)| PrinterDetails {
                    printer: destination.printer(),
                    jobs,
                })
                .collect())
        })
    }

    fn listen(
        &self,
        origin: &str,
        printers: Option<Vec<String>>,
    ) -> BoxFuture<'static, Result<Box<dyn Listener>, String>> {
        let offered = self.offered();
        let monitor = Arc::clone(&self.monitor);
        let app = self.app.clone();
        let origin = origin.to_owned();
        Box::pin(async move {
            let offered = offered.await?;
            let listened = |destination: &Destination| Listened {
                name: destination.printer().name,
                system: matches!(destination, Destination::System(_)),
            };
            let every = printers.is_none();
            let listened = match printers {
                None => offered.iter().map(listened).collect(),
                Some(names) => names
                    .iter()
                    .map(|name| {
                        offered
                            .iter()
                            .find(|destination| destination.printer().name == *name)
                            .map(listened)
                            .ok_or_else(|| PRINTER_NOT_FOUND.to_owned())
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            };
            let names: Vec<_> = listened
                .iter()
                .map(|printer| printer.name.clone())
                .collect();
            let subscription = monitor.subscribe(&origin, listened, every).await?;
            log::info!("{origin} listens to the status of {}", names.join(", "));
            Ok(Box::new(AppListener { subscription, app }) as Box<dyn Listener>)
        })
    }

    fn clear_queue(
        &self,
        origin: &str,
        printer: Option<String>,
        job: Option<u32>,
    ) -> BoxFuture<'static, Result<(), String>> {
        let offered = self.offered();
        let monitor = Arc::clone(&self.monitor);
        let origin = origin.to_owned();
        Box::pin(async move {
            if let Some(name) = &printer {
                let offered = offered.await?;
                if offered.iter().all(|known| known.printer().name != *name) {
                    return Err(PRINTER_NOT_FOUND.into());
                }
            }
            let jobs = monitor.cancel(&origin, printer.as_deref(), job);
            if job.is_some() && jobs.is_empty() {
                return Err("Specified job could not be found.".into());
            }
            let mut failure = None;
            for (printer, job) in jobs {
                let name = printer.clone();
                let canceled =
                    tauri::async_runtime::spawn_blocking(move || printers::cancel(&name, job))
                        .await
                        .map_err(|error| error.to_string())
                        .and_then(|canceled| canceled.map_err(|error| error.to_string()));
                monitor.canceled(&printer, job, canceled.is_ok());
                match canceled {
                    Ok(()) => log::info!("{origin} canceled job {job} on {printer}"),
                    Err(error) => {
                        log::info!("could not cancel job {job} on {printer}: {error}");
                        failure.get_or_insert(error);
                    }
                }
            }
            failure.map_or(Ok(()), Err)
        })
    }

    fn rejected(&self, origin: Option<&str>, reason: Rejection) {
        if !self.should_record_rejection(origin, reason) {
            log::debug!("refused a connection from {origin:?}: {}", reason.code());
            return;
        }
        log::info!("refused a connection from {origin:?}: {}", reason.code());
        record(
            &self.store,
            EventKind::ConnectionRejected,
            &Event {
                origin,
                error: Some(reason.code()),
                ..Event::default()
            },
        );
    }

    fn certificate_refused(&self) {
        onboarding::certificate_refused(&self.app);
    }
}

/// The events of a page that listens. A printer the user keeps from sites after the page started
/// listening says nothing more.
struct AppListener {
    subscription: Subscription,
    app: AppHandle,
}

impl Listener for AppListener {
    fn next(&mut self) -> BoxFuture<'_, Option<Value>> {
        Box::pin(async move {
            loop {
                let event = self.subscription.next().await?;
                let settings = self.app.state::<SettingsStore>().get();
                let hidden = event["printerName"]
                    .as_str()
                    .is_some_and(|name| settings.shared_printers.get(name) == Some(&false));
                if !hidden {
                    return Some(event);
                }
            }
        })
    }

    fn send_status(&self) {
        self.subscription.send_status();
    }
}

/// Why a job did not print: the message for the page, and what the history keeps (a code the
/// panel translates, or the system's own message).
pub struct Failure {
    pub message: String,
    pub history: String,
}

impl Failure {
    fn coded(code: &str, message: &str) -> Self {
        Self {
            message: message.to_owned(),
            history: code.to_owned(),
        }
    }

    fn system(message: String) -> Self {
        Self {
            history: message.clone(),
            message,
        }
    }

    fn stopped() -> Self {
        Self::coded(
            "job_stopped",
            "The job was stopped: the site or the printer was removed from NanoPrint",
        )
    }
}

/// Sends the job to the printer queue, or straight to a printer the user added, unless the site is
/// `revoked` meanwhile. Returns where it went, and its id in the system's queue.
async fn deliver(
    cache: &PrinterCache,
    links: &Links,
    settings: &Settings,
    request: PrintRequest,
    job_name: &str,
    revoked: impl Future<Output = ()>,
) -> Result<(Destination, Option<u32>), Failure> {
    // Only printers the operating system reports or the user added can be used: the name never
    // reaches the spooler unless it matches one exactly, and a page's address must be one the
    // user added.
    let destination = match &request.printer {
        PrinterTarget::Name(name) => find_printer(cache, settings, name)
            .await
            .map_err(Failure::system)?
            .ok_or_else(|| Failure::coded("printer_not_found", PRINTER_NOT_FOUND))?,
        PrinterTarget::Host { host, port } => settings
            .network_printers
            .iter()
            .find(|printer| printer.is_at(host, *port))
            .cloned()
            .map(Destination::Network)
            .ok_or_else(|| {
                Failure::coded(
                    "network_printer",
                    "Network printers must be added in NanoPrint first",
                )
            })?,
    };
    // A printer kept from web pages does not exist as far as the page knows.
    if !settings.shares(&destination.printer()) {
        return Err(Failure::coded("printer_hidden", PRINTER_NOT_FOUND));
    }
    let data = request
        .data
        .repeat(usize::try_from(request.copies).unwrap_or(1));
    let job = send(
        links,
        destination.clone(),
        job_name.to_owned(),
        data,
        revoked,
    )
    .await?;
    Ok((destination, job))
}

/// A printer jobs can go to.
#[derive(Debug, Clone)]
pub enum Destination {
    /// Reported by the operating system: jobs go through its queue.
    System(Printer),
    /// Added by the user: jobs go over the network to its address.
    Network(NetworkPrinter),
    /// Added by the user: jobs go over Bluetooth to its address.
    Bluetooth(BluetoothPrinter),
}

impl Destination {
    pub fn printer(&self) -> Printer {
        match self {
            Self::System(printer) => printer.clone(),
            Self::Network(printer) => printer.printer(),
            Self::Bluetooth(printer) => printer.printer(),
        }
    }

    /// What tells apart the printers NanoPrint itself connects to (see [`Links`]).
    pub fn address(&self) -> Option<String> {
        match self {
            Self::System(_) => None,
            Self::Network(printer) => Some(printer.address()),
            Self::Bluetooth(printer) => Some(printer.address.to_string()),
        }
    }
}

/// The printers the user added in NanoPrint.
pub fn added_printers(settings: &Settings) -> impl Iterator<Item = Destination> {
    let network = settings.network_printers.iter().cloned();
    let bluetooth = settings.bluetooth_printers.iter().cloned();
    network
        .map(Destination::Network)
        .chain(bluetooth.map(Destination::Bluetooth))
}

/// The printers the system reports, then those the user added. A system printer with the name of
/// an added one is left out, so every name leads to one printer.
pub async fn all_printers(
    cache: &PrinterCache,
    settings: &Settings,
) -> Result<Vec<Destination>, String> {
    let mut printers = cache.list(false).await?;
    printers.retain(|printer| {
        added_printers(settings).all(|added| added.printer().name != printer.name)
    });
    Ok(printers
        .into_iter()
        .map(Destination::System)
        .chain(added_printers(settings))
        .collect())
}

/// The printer named exactly `name`: one the user added, or one the system reports.
pub async fn find_printer(
    cache: &PrinterCache,
    settings: &Settings,
    name: &str,
) -> Result<Option<Destination>, String> {
    if let Some(added) = added_printers(settings).find(|added| added.printer().name == name) {
        return Ok(Some(added));
    }
    Ok(cache.find(name).await?.map(Destination::System))
}

/// Prints `data` as one raw job. Returns the job's id in the system's queue, if it went through
/// one; those are canceled there. The others stop when `stopped` ends or the user removes the
/// printer.
pub async fn send(
    links: &Links,
    destination: Destination,
    job_name: String,
    data: Vec<u8>,
    stopped: impl Future<Output = ()>,
) -> Result<Option<u32>, Failure> {
    let sent = match &destination {
        Destination::Network(printer) => links
            .run(printer.address(), stopped, |turn| async move {
                let _turn = turn;
                network::send(printer, &data)
                    .await
                    .map_err(|error| format!("{}: {error}", printer.address()))
            })
            .await
            .ok_or_else(Failure::stopped)?
            .map(|()| None),
        Destination::Bluetooth(printer) => links
            .run(printer.address.to_string(), stopped, |turn| async move {
                bluetooth::send(printer, data, turn)
                    .await
                    .map_err(|error| error.to_string())
            })
            .await
            .ok_or_else(Failure::stopped)?
            .map(|()| None),
        Destination::System(printer) => {
            let name = printer.name.clone();
            tauri::async_runtime::spawn_blocking(move || {
                printers::print_raw(&name, &job_name, &data)
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|sent| sent.map_err(|error| error.to_string()))
        }
    };
    sent.map_err(Failure::system)
}

/// The system's printer list. Listing can take seconds (an offline network printer on Windows),
/// so it is reused for [`PRINTER_LIST_TTL`] and refreshed early only when a name is missing.
#[derive(Default)]
pub struct PrinterCache(tokio::sync::Mutex<Option<(Instant, Vec<Printer>)>>);

impl PrinterCache {
    pub async fn list(&self, refresh: bool) -> Result<Vec<Printer>, String> {
        let mut cached = self.0.lock().await;
        if !refresh
            && let Some((listed_at, printers)) = cached.as_ref()
            && listed_at.elapsed() < PRINTER_LIST_TTL
        {
            return Ok(printers.clone());
        }
        let printers = tauri::async_runtime::spawn_blocking(printers::list)
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        *cached = Some((Instant::now(), printers.clone()));
        Ok(printers)
    }

    /// The printer the system reports with exactly this `name`. A printer added or renamed since
    /// the last listing is found by listing again.
    pub async fn find(&self, name: &str) -> Result<Option<Printer>, String> {
        let named = |printers: Vec<Printer>| printers.into_iter().find(|known| known.name == name);
        match named(self.list(false).await?) {
            Some(printer) => Ok(Some(printer)),
            None => Ok(named(self.list(true).await?)),
        }
    }
}

/// How the site presents itself, from the setup message. Decoding a logo is CPU work, kept off the
/// network threads.
async fn identity(certificate: Option<String>) -> Option<Identity> {
    let certificate = certificate?;
    tauri::async_runtime::spawn_blocking(move || Identity::from_certificate(&certificate))
        .await
        .ok()
        .flatten()
}

pub fn record(store: &Store, kind: EventKind, event: &Event<'_>) {
    if let Err(error) = store.record(kind, event) {
        log::warn!("could not record history: {error}");
    }
}

#[cfg(test)]
mod tests {
    use tokio::{io::AsyncReadExt, net::TcpListener, task::JoinHandle};

    use super::*;

    /// A network printer on this computer that hands back the bytes of the first job it gets.
    async fn fake_printer() -> (u16, JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let job = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            socket.read_to_end(&mut data).await.unwrap();
            data
        });
        (port, job)
    }

    fn added(name: &str, port: u16) -> Settings {
        Settings {
            network_printers: vec![network::check(name, "127.0.0.1", port).unwrap()],
            ..Settings::default()
        }
    }

    fn job(printer: PrinterTarget, copies: u32) -> PrintRequest {
        PrintRequest {
            printer,
            job_name: None,
            copies,
            data: b"\x1b@ticket\n".to_vec(),
        }
    }

    async fn deliver_to(settings: &Settings, printer: PrinterTarget) -> Result<(), Failure> {
        // Network printers are found without listing the system's printers.
        let cache = PrinterCache::default();
        let (links, job) = (Links::default(), job(printer, 2));
        deliver(&cache, &links, settings, job, "Test", future::pending())
            .await
            .map(drop)
    }

    #[tokio::test]
    async fn stops_printing_when_the_site_is_revoked() {
        // A printer that takes the connection and no data.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let settings = added("Kitchen", listener.local_addr().unwrap().port());
        let mut endless = job(PrinterTarget::Name("Kitchen".into()), 10);
        endless.data = vec![0; 4 << 20];
        let (revoke, revoked) = tokio::sync::oneshot::channel::<()>();
        let (cache, links) = (PrinterCache::default(), Links::default());
        let revoked = async { drop(revoked.await) };
        let printing = deliver(&cache, &links, &settings, endless, "Test", revoked);
        let revoking = async {
            let printer = listener.accept().await.unwrap();
            revoke.send(()).unwrap();
            printer
        };
        let (printed, _printer) = tokio::join!(printing, revoking);
        assert_eq!(printed.err().unwrap().history, "job_stopped");
    }

    #[tokio::test]
    async fn prints_to_an_added_network_printer_by_name() {
        let (port, received) = fake_printer().await;
        let settings = added("Kitchen", port);
        let printed = deliver_to(&settings, PrinterTarget::Name("Kitchen".into())).await;
        assert!(printed.is_ok());
        assert_eq!(received.await.unwrap(), b"\x1b@ticket\n\x1b@ticket\n");
    }

    #[tokio::test]
    async fn prints_to_the_address_of_an_added_printer() {
        let (port, received) = fake_printer().await;
        let settings = added("Kitchen", port);
        let target = PrinterTarget::Host {
            host: "127.0.0.1".into(),
            port,
        };
        assert!(deliver_to(&settings, target).await.is_ok());
        assert_eq!(received.await.unwrap().len(), 2 * b"\x1b@ticket\n".len());
    }

    #[tokio::test]
    async fn refuses_an_address_the_user_did_not_add() {
        let (port, _received) = fake_printer().await;
        let settings = added("Kitchen", port);
        for (host, port) in [("127.0.0.1", port ^ 1), ("127.0.0.2", port)] {
            let target = PrinterTarget::Host {
                host: host.into(),
                port,
            };
            let failure = deliver_to(&settings, target).await.err().unwrap();
            assert_eq!(failure.history, "network_printer", "{host}:{port}");
        }
    }

    #[tokio::test]
    async fn refuses_a_network_printer_kept_from_sites() {
        let (port, _received) = fake_printer().await;
        let mut settings = added("Kitchen", port);
        settings.shared_printers.insert("Kitchen".into(), false);
        let target = PrinterTarget::Host {
            host: "127.0.0.1".into(),
            port,
        };
        let failure = deliver_to(&settings, target).await.err().unwrap();
        assert_eq!(failure.history, "printer_hidden");
    }

    #[tokio::test]
    async fn lists_added_printers_by_name() {
        let mut settings = added("Kitchen", 9100);
        let delivery =
            bluetooth::check("Delivery", "00:11:22:AA:BB:CC", bluetooth::Kind::Classic).unwrap();
        settings.bluetooth_printers.push(delivery);
        let names: Vec<_> = added_printers(&settings)
            .map(|added| added.printer().name)
            .collect();
        assert_eq!(names, ["Kitchen", "Delivery"]);
        let found = find_printer(&PrinterCache::default(), &settings, "Delivery").await;
        assert!(matches!(found, Ok(Some(Destination::Bluetooth(_)))));
    }

    #[tokio::test]
    async fn refuses_a_bluetooth_printer_kept_from_sites() {
        let mut settings = Settings::default();
        let delivery =
            bluetooth::check("Delivery", "00:11:22:AA:BB:CC", bluetooth::Kind::Classic).unwrap();
        settings.bluetooth_printers.push(delivery);
        settings.shared_printers.insert("Delivery".into(), false);
        let failure = deliver_to(&settings, PrinterTarget::Name("Delivery".into()))
            .await
            .err()
            .unwrap();
        assert_eq!(failure.history, "printer_hidden");
    }

    #[tokio::test]
    async fn reports_a_network_printer_that_does_not_answer() {
        let (port, received) = fake_printer().await;
        received.abort();
        let _ = received.await;
        let settings = added("Kitchen", port);
        let failure = deliver_to(&settings, PrinterTarget::Name("Kitchen".into()))
            .await
            .err()
            .unwrap();
        assert!(failure.history.starts_with(&format!("127.0.0.1:{port}: ")));
    }
}
