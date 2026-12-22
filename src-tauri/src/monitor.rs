//! Printer and job events for pages that listen (`printers.startListening`).
//!
//! A page hears about the printers it listens to, and about its own jobs on them: the jobs its
//! origin sent while it listened. Each printer of the system that some page listens to is watched
//! by one thread ([`printers::Watch`]); while no page listens, nothing runs.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread,
    time::Duration,
};

use futures_util::future;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::printers::{
    self,
    status::{self, Code, Snapshot, Status},
};

/// Events waiting to go out on one connection. More are dropped: the page is not reading them.
const MAX_QUEUED_EVENTS: usize = 256;
/// Jobs followed at once, for every site together. One site may send 30 jobs a minute.
const MAX_FOLLOWED_JOBS: usize = 1024;
/// How long listening to every printer waits for the system to open each one. A shared printer
/// whose server is off can take much longer.
const WATCH_START_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct Monitor(Arc<Mutex<State>>);

/// A printer a page listens to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listened {
    pub name: String,
    /// Printed to through the system's queue, which can be watched; else a network printer.
    pub system: bool,
}

/// The events of one connection. They stop when it is dropped.
pub struct Subscription {
    state: Arc<Mutex<State>>,
    id: u64,
    events: mpsc::Receiver<Value>,
}

impl Monitor {
    /// Starts sending `origin` the events of `printers`. Returns once each printer of the system is
    /// watched, so a job printed next is followed. With `every` (the page listens to every printer
    /// offered to it), a printer that cannot be watched, or is slow to answer, does not hold up the
    /// others.
    pub async fn subscribe(
        &self,
        origin: &str,
        printers: Vec<Listened>,
        every: bool,
    ) -> Result<Subscription, String> {
        let (sender, events) = mpsc::channel(MAX_QUEUED_EVENTS);
        let id = {
            let mut state = lock(&self.0);
            let id = state.next_id();
            let subscriber = Subscriber {
                origin: origin.to_owned(),
                printers: printers
                    .iter()
                    .map(|printer| printer.name.clone())
                    .collect(),
                events: sender,
            };
            state.subscribers.insert(id, subscriber);
            id
        };
        // Dropped on an error below, which undoes the subscription.
        let subscription = Subscription {
            state: Arc::clone(&self.0),
            id,
            events,
        };
        let mut starting = Vec::new();
        for printer in printers.into_iter().filter(|printer| printer.system) {
            if lock(&self.0).watchers.contains_key(&printer.name) {
                continue;
            }
            let (ready, started) = oneshot::channel();
            let state = Arc::clone(&self.0);
            thread::Builder::new()
                .name("printer watch".into())
                .spawn(move || watch(&state, &printer.name, ready))
                .map_err(|error| error.to_string())?;
            starting.push(started);
        }
        let started = future::join_all(starting);
        let started = if every {
            // A watch that starts later joins in on its own.
            let Ok(started) = tokio::time::timeout(WATCH_START_TIMEOUT, started).await else {
                return Ok(subscription);
            };
            started
        } else {
            started.await
        };
        for result in started {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(_)) | Err(_) if every => {}
                Ok(Err(error)) => return Err(error),
                Err(_) => return Err("The printer could not be watched".into()),
            }
        }
        Ok(subscription)
    }

    /// Job `job` that `origin` sent to `printer`, a printer of the system. Followed when the site
    /// listens to that printer.
    pub fn printed(&self, origin: &str, printer: &str, job: u32, job_name: &str) {
        let mut state = lock(&self.0);
        if !state.listens(origin, printer) {
            return;
        }
        let Some(waker) = state
            .watchers
            .get(printer)
            .map(|watcher| watcher.waker.clone())
        else {
            return;
        };
        if state.jobs.len() >= MAX_FOLLOWED_JOBS {
            log::info!("not following job {job} on {printer}: too many jobs followed");
            return;
        }
        let followed = FollowedJob {
            origin: origin.to_owned(),
            name: job_name.to_owned(),
            canceled: false,
        };
        state.jobs.insert((printer.to_owned(), job), followed);
        waker.wake();
    }

    /// A job `origin` sent straight to a network printer, which took every byte.
    pub fn sent(&self, origin: &str, printer: &str, job_name: &str) {
        let event = job_event(printer, None, job_name, &status::sent_to_network_printer());
        lock(&self.0).send(printer, Some(origin), &[event]);
    }

    /// The followed jobs `origin` sent that have not finished: job `job` of `printer`, every job on
    /// `printer`, or every job. They are marked canceled until [`Self::canceled`] says otherwise.
    pub fn cancel(
        &self,
        origin: &str,
        printer: Option<&str>,
        job: Option<u32>,
    ) -> Vec<(String, u32)> {
        let mut state = lock(&self.0);
        let mut targets = Vec::new();
        for ((on, id), followed) in &mut state.jobs {
            if followed.origin == origin
                && printer.is_none_or(|printer| printer == on)
                && job.is_none_or(|job| job == *id)
            {
                followed.canceled = true;
                targets.push((on.clone(), *id));
            }
        }
        targets.sort();
        targets
    }

    /// Whether the system canceled job `job` of `printer`, after [`Self::cancel`].
    pub fn canceled(&self, printer: &str, job: u32, canceled: bool) {
        let mut state = lock(&self.0);
        if let Some(followed) = state.jobs.get_mut(&(printer.to_owned(), job)) {
            followed.canceled = canceled;
        }
        if let Some(watcher) = state.watchers.get(printer) {
            watcher.waker.wake();
        }
    }
}

impl Subscription {
    /// The next event for the page.
    pub async fn next(&mut self) -> Option<Value> {
        self.events.recv().await
    }

    /// Queues the latest status of each printer listened to, and of the site's followed jobs.
    pub fn send_status(&self) {
        lock(&self.state).send_status(self.id);
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        lock(&self.state).unsubscribe(self.id);
    }
}

#[derive(Default)]
struct State {
    next_id: u64,
    subscribers: HashMap<u64, Subscriber>,
    watchers: HashMap<String, Watcher>,
    /// Jobs followed for the site that sent them, by printer and job id.
    jobs: HashMap<(String, u32), FollowedJob>,
}

struct Subscriber {
    origin: String,
    printers: BTreeSet<String>,
    events: mpsc::Sender<Value>,
}

struct Watcher {
    /// Tells this watcher apart from a later one for the same printer.
    id: u64,
    waker: printers::Waker,
    tracker: Tracker,
}

struct FollowedJob {
    origin: String,
    name: String,
    /// NanoPrint asked the system to cancel it.
    canceled: bool,
}

impl State {
    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn listens(&self, origin: &str, printer: &str) -> bool {
        self.subscribers
            .values()
            .any(|subscriber| subscriber.origin == origin && subscriber.printers.contains(printer))
    }

    fn is_watcher(&self, printer: &str, id: u64) -> bool {
        self.watchers
            .get(printer)
            .is_some_and(|watcher| watcher.id == id)
    }

    fn followed_ids(&self, printer: &str) -> Vec<u32> {
        let mut ids: Vec<u32> = self
            .jobs
            .keys()
            .filter(|(on, _)| on == printer)
            .map(|(_, id)| *id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Sends `events` to the connections listening to `printer`; only `origin`'s, when given.
    fn send(&self, printer: &str, origin: Option<&str>, events: &[Value]) {
        let listening = self.subscribers.values().filter(|subscriber| {
            subscriber.printers.contains(printer)
                && origin.is_none_or(|origin| origin == subscriber.origin)
        });
        for subscriber in listening {
            for event in events {
                if subscriber.events.try_send(event.clone()).is_err() {
                    log::debug!("dropped a printer event for {}", subscriber.origin);
                }
            }
        }
    }

    fn dispatch(&mut self, printer: &str, changes: Vec<Change>) {
        for change in changes {
            match change {
                Change::Printer(statuses) => {
                    let events: Vec<_> = statuses
                        .iter()
                        .map(|status| printer_event(printer, status))
                        .collect();
                    self.send(printer, None, &events);
                }
                Change::Job {
                    id,
                    statuses,
                    finished,
                } => {
                    let key = (printer.to_owned(), id);
                    let Some(job) = self.jobs.get(&key) else {
                        continue;
                    };
                    let events: Vec<_> = statuses
                        .iter()
                        .map(|status| job_event(printer, Some(id), &job.name, status))
                        .collect();
                    self.send(printer, Some(&job.origin), &events);
                    if finished {
                        self.jobs.remove(&key);
                    }
                }
            }
        }
    }

    fn send_status(&self, id: u64) {
        let Some(subscriber) = self.subscribers.get(&id) else {
            return;
        };
        let mut events = Vec::new();
        for printer in &subscriber.printers {
            let Some(watcher) = self.watchers.get(printer) else {
                continue;
            };
            if let Some(statuses) = &watcher.tracker.printer {
                events.extend(statuses.iter().map(|status| printer_event(printer, status)));
            }
            for job_id in self.followed_ids(printer) {
                let key = (printer.clone(), job_id);
                let (Some(job), Some(statuses)) =
                    (self.jobs.get(&key), watcher.tracker.jobs.get(&job_id))
                else {
                    continue;
                };
                if job.origin == subscriber.origin {
                    events.extend(
                        statuses
                            .iter()
                            .map(|status| job_event(printer, Some(job_id), &job.name, status)),
                    );
                }
            }
        }
        for event in events {
            if subscriber.events.try_send(event).is_err() {
                log::debug!("dropped a printer event for {}", subscriber.origin);
            }
        }
    }

    fn unsubscribe(&mut self, id: u64) {
        let Some(subscriber) = self.subscribers.remove(&id) else {
            return;
        };
        for printer in &subscriber.printers {
            // A site's jobs on a printer it no longer listens to are not followed anymore.
            if !self.listens(&subscriber.origin, printer) {
                self.jobs
                    .retain(|(on, _), job| on != printer || job.origin != subscriber.origin);
            }
            let listened = self
                .subscribers
                .values()
                .any(|other| other.printers.contains(printer));
            if !listened && let Some(watcher) = self.watchers.remove(printer) {
                watcher.waker.wake();
            }
        }
    }
}

/// Watches `printer` until no page listens to it. `ready` says whether watching started.
fn watch(state: &Mutex<State>, printer: &str, ready: oneshot::Sender<Result<(), String>>) {
    let opened = printers::Watch::open(printer)
        .and_then(|mut watch| watch.snapshot(&[]).map(|snapshot| (watch, snapshot)));
    let (mut watch, snapshot) = match opened {
        Ok(opened) => opened,
        Err(error) => {
            log::info!("could not watch printer {printer}: {error}");
            let _ = ready.send(Err(format!("{printer}: {error}")));
            return;
        }
    };
    let id = {
        let mut state = lock(state);
        let listened = state
            .subscribers
            .values()
            .any(|subscriber| subscriber.printers.contains(printer));
        // Another page started watching it meanwhile, or no page listens anymore.
        if state.watchers.contains_key(printer) || !listened {
            let _ = ready.send(Ok(()));
            return;
        }
        let id = state.next_id();
        let mut tracker = Tracker::default();
        tracker.update(snapshot, &[]);
        let watcher = Watcher {
            id,
            waker: watch.waker(),
            tracker,
        };
        state.watchers.insert(printer.to_owned(), watcher);
        id
    };
    let _ = ready.send(Ok(()));
    log::info!("watching printer {printer}");
    let mut following = false;
    loop {
        watch.wait(if following {
            printers::POLL_WITH_JOBS
        } else {
            printers::POLL_IDLE
        });
        let ids = {
            let state = lock(state);
            if !state.is_watcher(printer, id) {
                break;
            }
            state.followed_ids(printer)
        };
        // Read without holding the lock: the system can take a while to answer.
        let snapshot = watch.snapshot(&ids);
        let mut state = lock(state);
        if !state.is_watcher(printer, id) {
            break;
        }
        // Jobs canceled or no longer followed since `ids` was taken count as they are now.
        let followed: Vec<(u32, bool)> = ids
            .iter()
            .filter_map(|&job| {
                let followed = state.jobs.get(&(printer.to_owned(), job))?;
                Some((job, followed.canceled))
            })
            .collect();
        match snapshot {
            Ok(snapshot) => {
                let changes = state
                    .watchers
                    .get_mut(printer)
                    .map(|watcher| watcher.tracker.update(snapshot, &followed))
                    .unwrap_or_default();
                state.dispatch(printer, changes);
            }
            Err(error) => log::debug!("could not read printer {printer}: {error}"),
        }
        following = !state.followed_ids(printer).is_empty();
    }
    log::info!("stopped watching printer {printer}");
}

/// Turns successive snapshots of one printer into the changes pages hear about.
#[derive(Default)]
struct Tracker {
    /// The printer's statuses; `None` before the first snapshot.
    printer: Option<Vec<Status>>,
    /// The latest statuses of followed jobs seen in the queue.
    jobs: HashMap<u32, Vec<Status>>,
}

#[derive(Debug, PartialEq, Eq)]
enum Change {
    /// The printer's statuses changed: these are all of its statuses now.
    Printer(Vec<Status>),
    /// A followed job has these new statuses. A finished job is no longer followed.
    Job {
        id: u32,
        statuses: Vec<Status>,
        finished: bool,
    },
}

impl Tracker {
    /// The changes since the previous snapshot. `followed` lists the jobs followed on this printer,
    /// with whether NanoPrint canceled them; the snapshot must have looked for each of them.
    fn update(&mut self, snapshot: Snapshot, followed: &[(u32, bool)]) -> Vec<Change> {
        let mut changes = Vec::new();
        // The status a page finds when it starts listening is not a change.
        if self
            .printer
            .as_ref()
            .is_some_and(|last| texts(last) != texts(&snapshot.printer))
        {
            changes.push(Change::Printer(snapshot.printer.clone()));
        }
        self.printer = Some(snapshot.printer);
        self.jobs
            .retain(|id, _| followed.iter().any(|(job, _)| job == id));
        for &(id, canceled) in followed {
            let last = self.jobs.remove(&id);
            let Some(job) = snapshot.jobs.iter().find(|job| job.id == id) else {
                let last = last.unwrap_or_default();
                changes.push(Change::Job {
                    id,
                    statuses: vec![status::left_queue(&last, canceled)],
                    finished: true,
                });
                continue;
            };
            let statuses: Vec<Status> = job
                .statuses
                .iter()
                .filter(|status| {
                    last.as_ref()
                        .is_none_or(|last| last.iter().all(|known| known.text != status.text))
                })
                .cloned()
                .collect();
            let finished = job
                .statuses
                .iter()
                .any(|status| status::is_finished(status.text));
            if !finished {
                self.jobs.insert(id, job.statuses.clone());
            }
            if !statuses.is_empty() || finished {
                changes.push(Change::Job {
                    id,
                    statuses,
                    finished,
                });
            }
        }
        changes
    }
}

fn texts(statuses: &[Status]) -> Vec<&'static str> {
    statuses.iter().map(|status| status.text).collect()
}

fn printer_event(printer: &str, status: &Status) -> Value {
    json!({
        "printerName": printer,
        "eventType": "PRINTER",
        "statusText": status.text,
        "severity": status.severity.as_str(),
        "statusCode": code(&status.code),
        "message": format!("{printer}: {}", status.text),
    })
}

/// A job's event. Jobs sent to network printers have no id.
fn job_event(printer: &str, id: Option<u32>, job_name: &str, status: &Status) -> Value {
    let message = match id {
        Some(id) => format!("{printer}, job {id}: {}", status.text),
        None => format!("{printer}: {}", status.text),
    };
    let mut event = json!({
        "printerName": printer,
        "eventType": "JOB",
        "jobName": job_name,
        "statusText": status.text,
        "severity": status.severity.as_str(),
        "statusCode": code(&status.code),
        "message": message,
    });
    if let Some(id) = id {
        event["jobId"] = json!(id);
    }
    event
}

fn code(code: &Code) -> Value {
    match code {
        Code::Bit(bit) => json!(bit),
        Code::Keyword(keyword) => json!(keyword),
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::printers::status::{Job, windows};

    fn snapshot(printer: u32, jobs: &[(u32, u32)]) -> Snapshot {
        Snapshot {
            printer: windows::printer(printer, 0),
            jobs: jobs
                .iter()
                .map(|&(id, bits)| Job {
                    id,
                    statuses: windows::job(bits),
                })
                .collect(),
        }
    }

    fn job_texts(changes: &[Change]) -> Vec<(u32, Vec<&'static str>, bool)> {
        changes
            .iter()
            .filter_map(|change| match change {
                Change::Job {
                    id,
                    statuses,
                    finished,
                } => Some((*id, texts(statuses), *finished)),
                Change::Printer(_) => None,
            })
            .collect()
    }

    const PRINTING: u32 = 0x10;
    const DELETING: u32 = 0x4;
    const PRINTED: u32 = 0x80;
    const PAPER_OUT: u32 = 0x10;
    const OFFLINE: u32 = 0x80;

    #[test]
    fn reports_printer_changes_but_not_the_first_status() {
        let mut tracker = Tracker::default();
        assert_eq!(tracker.update(snapshot(OFFLINE, &[]), &[]), []);
        assert_eq!(tracker.update(snapshot(OFFLINE, &[]), &[]), []);
        let changes = tracker.update(snapshot(OFFLINE | PAPER_OUT, &[]), &[]);
        assert_eq!(
            changes,
            [Change::Printer(windows::printer(OFFLINE | PAPER_OUT, 0))]
        );
        let changes = tracker.update(snapshot(0, &[]), &[]);
        assert_eq!(changes, [Change::Printer(windows::printer(0, 0))]);
    }

    #[test]
    fn follows_a_job_until_it_leaves_the_queue() {
        let mut tracker = Tracker::default();
        tracker.update(snapshot(0, &[]), &[]);
        // Waiting for a printer that is off: no status bits.
        let changes = tracker.update(snapshot(0, &[(7, 0)]), &[(7, false)]);
        assert_eq!(job_texts(&changes), [(7, vec!["SCHEDULED"], false)]);
        assert_eq!(tracker.update(snapshot(0, &[(7, 0)]), &[(7, false)]), []);
        let changes = tracker.update(snapshot(0, &[(7, PRINTING)]), &[(7, false)]);
        assert_eq!(job_texts(&changes), [(7, vec!["PRINTING"], false)]);
        let changes = tracker.update(snapshot(0, &[(7, DELETING | PRINTED)]), &[(7, false)]);
        assert_eq!(
            job_texts(&changes),
            [(7, vec!["DELETING", "COMPLETE"], true)]
        );
        assert!(tracker.jobs.is_empty());
    }

    #[test]
    fn does_not_say_that_a_job_that_vanished_printed() {
        let mut tracker = Tracker::default();
        tracker.update(snapshot(0, &[]), &[]);
        let changes = tracker.update(snapshot(0, &[]), &[(3, false)]);
        assert_eq!(job_texts(&changes), [(3, vec!["UNKNOWN"], true)]);
    }

    #[test]
    fn finishes_a_job_that_says_it_printed() {
        let mut tracker = Tracker::default();
        let changes = tracker.update(snapshot(0, &[(4, PRINTED)]), &[(4, false)]);
        assert_eq!(job_texts(&changes), [(4, vec!["COMPLETE"], true)]);
        assert!(tracker.jobs.is_empty());
    }

    #[test]
    fn reports_canceled_jobs() {
        let mut tracker = Tracker::default();
        tracker.update(snapshot(0, &[(5, 0), (6, 0)]), &[(5, false), (6, false)]);
        tracker.update(
            snapshot(0, &[(5, DELETING), (6, 0)]),
            &[(5, false), (6, false)],
        );
        let changes = tracker.update(snapshot(0, &[]), &[(5, false), (6, true)]);
        assert_eq!(
            job_texts(&changes),
            [(5, vec!["CANCELED"], true), (6, vec!["CANCELED"], true)]
        );
    }

    #[test]
    fn forgets_jobs_no_longer_followed() {
        let mut tracker = Tracker::default();
        tracker.update(snapshot(0, &[(8, 0)]), &[(8, false)]);
        assert_eq!(tracker.update(snapshot(0, &[]), &[]), []);
        assert!(tracker.jobs.is_empty());
    }

    struct Page {
        id: u64,
        events: mpsc::Receiver<Value>,
    }

    impl Page {
        fn received(&mut self) -> Vec<Value> {
            std::iter::from_fn(|| self.events.try_recv().ok()).collect()
        }
    }

    fn subscribe(state: &mut State, origin: &str, printers: &[&str]) -> Page {
        let (sender, events) = mpsc::channel(MAX_QUEUED_EVENTS);
        let id = state.next_id();
        let subscriber = Subscriber {
            origin: origin.into(),
            printers: printers.iter().map(|&printer| printer.into()).collect(),
            events: sender,
        };
        state.subscribers.insert(id, subscriber);
        Page { id, events }
    }

    fn watched(state: &mut State, printer: &str) {
        let id = state.next_id();
        let watcher = Watcher {
            id,
            waker: printers::Waker::unattached(),
            tracker: Tracker::default(),
        };
        state.watchers.insert(printer.into(), watcher);
    }

    fn follow(state: &mut State, origin: &str, printer: &str, job: u32) {
        let followed = FollowedJob {
            origin: origin.into(),
            name: "Ticket".into(),
            canceled: false,
        };
        state.jobs.insert((printer.into(), job), followed);
    }

    fn texts_of(events: &[Value]) -> Vec<String> {
        events
            .iter()
            .map(|event| {
                format!(
                    "{} {} {}",
                    event["printerName"].as_str().unwrap(),
                    event["eventType"].as_str().unwrap(),
                    event["statusText"].as_str().unwrap()
                )
            })
            .collect()
    }

    #[test]
    fn sends_each_site_only_its_own_jobs() {
        let mut state = State::default();
        let mut shop = subscribe(&mut state, "https://shop.example", &["POS-58"]);
        let mut other = subscribe(&mut state, "https://other.example", &["POS-58", "Laser"]);
        watched(&mut state, "POS-58");
        follow(&mut state, "https://shop.example", "POS-58", 7);

        let job = Change::Job {
            id: 7,
            statuses: windows::job(0),
            finished: false,
        };
        let paper_out = Change::Printer(windows::printer(PAPER_OUT, 0));
        state.dispatch("POS-58", vec![job, paper_out]);
        let received = shop.received();
        assert_eq!(
            texts_of(&received),
            ["POS-58 JOB SCHEDULED", "POS-58 PRINTER PAPER_OUT"]
        );
        assert_eq!(received[0]["jobId"], 7);
        assert_eq!(received[0]["jobName"], "Ticket");
        assert_eq!(received[0]["severity"], "INFO");
        assert_eq!(received[1]["severity"], "WARN");
        assert_eq!(received[1]["statusCode"], PAPER_OUT);
        assert_eq!(texts_of(&other.received()), ["POS-58 PRINTER PAPER_OUT"]);

        state.dispatch("Laser", vec![Change::Printer(windows::printer(OFFLINE, 0))]);
        assert_eq!(shop.received(), Vec::<Value>::new());
        assert_eq!(texts_of(&other.received()), ["Laser PRINTER OFFLINE"]);
    }

    #[test]
    fn stops_following_finished_jobs() {
        let mut state = State::default();
        let mut shop = subscribe(&mut state, "https://shop.example", &["POS-58"]);
        watched(&mut state, "POS-58");
        follow(&mut state, "https://shop.example", "POS-58", 7);
        let done = Change::Job {
            id: 7,
            statuses: windows::job(PRINTED),
            finished: true,
        };
        state.dispatch("POS-58", vec![done]);
        assert_eq!(texts_of(&shop.received()), ["POS-58 JOB COMPLETE"]);
        assert!(state.jobs.is_empty());
    }

    #[test]
    fn sends_the_latest_status_on_request() {
        let mut state = State::default();
        let mut shop = subscribe(&mut state, "https://shop.example", &["POS-58"]);
        let mut other = subscribe(&mut state, "https://other.example", &["POS-58"]);
        watched(&mut state, "POS-58");
        follow(&mut state, "https://shop.example", "POS-58", 7);
        let tracker = &mut state.watchers.get_mut("POS-58").unwrap().tracker;
        tracker.update(snapshot(OFFLINE, &[(7, 0)]), &[(7, false)]);

        state.send_status(shop.id);
        assert_eq!(
            texts_of(&shop.received()),
            ["POS-58 PRINTER OFFLINE", "POS-58 JOB SCHEDULED"]
        );
        state.send_status(other.id);
        assert_eq!(texts_of(&other.received()), ["POS-58 PRINTER OFFLINE"]);
    }

    #[test]
    fn stops_watching_printers_no_page_listens_to() {
        let mut state = State::default();
        let shop = subscribe(&mut state, "https://shop.example", &["POS-58"]);
        let other = subscribe(&mut state, "https://other.example", &["POS-58"]);
        watched(&mut state, "POS-58");
        follow(&mut state, "https://shop.example", "POS-58", 7);
        follow(&mut state, "https://other.example", "POS-58", 8);

        state.unsubscribe(shop.id);
        assert!(state.watchers.contains_key("POS-58"));
        assert_eq!(state.followed_ids("POS-58"), [8]);
        state.unsubscribe(other.id);
        assert!(state.watchers.is_empty());
        assert!(state.jobs.is_empty());
    }

    #[test]
    fn sends_network_jobs_to_the_site_that_sent_them() {
        let monitor = Monitor::default();
        let (mut shop, mut other) = {
            let mut state = lock(&monitor.0);
            (
                subscribe(&mut state, "https://shop.example", &["Kitchen"]),
                subscribe(&mut state, "https://other.example", &["Kitchen"]),
            )
        };
        monitor.sent("https://shop.example", "Kitchen", "Ticket");
        let received = shop.received();
        assert_eq!(texts_of(&received), ["Kitchen JOB COMPLETE"]);
        assert!(received[0].get("jobId").is_none());
        assert_eq!(other.received(), Vec::<Value>::new());
    }

    #[test]
    fn cancels_only_the_sites_own_jobs() {
        let monitor = Monitor::default();
        {
            let mut state = lock(&monitor.0);
            follow(&mut state, "https://shop.example", "POS-58", 7);
            follow(&mut state, "https://shop.example", "Laser", 9);
            follow(&mut state, "https://other.example", "POS-58", 8);
        }
        assert_eq!(
            monitor.cancel("https://shop.example", Some("POS-58"), None),
            [("POS-58".to_owned(), 7)]
        );
        assert_eq!(
            monitor.cancel("https://shop.example", Some("POS-58"), Some(8)),
            []
        );
        assert_eq!(
            monitor.cancel("https://shop.example", None, None),
            [("Laser".to_owned(), 9), ("POS-58".to_owned(), 7)]
        );
        monitor.canceled("Laser", 9, false);
        let state = lock(&monitor.0);
        assert!(!state.jobs[&("Laser".to_owned(), 9)].canceled);
        assert!(state.jobs[&("POS-58".to_owned(), 7)].canceled);
        assert!(!state.jobs[&("POS-58".to_owned(), 8)].canceled);
    }

    #[test]
    fn follows_jobs_only_for_sites_listening_to_the_printer() {
        let monitor = Monitor::default();
        {
            let mut state = lock(&monitor.0);
            subscribe(&mut state, "https://shop.example", &["POS-58"]);
            watched(&mut state, "POS-58");
        }
        monitor.printed("https://other.example", "POS-58", 3, "Ticket");
        monitor.printed("https://shop.example", "Laser", 4, "Ticket");
        monitor.printed("https://shop.example", "POS-58", 5, "Ticket");
        assert_eq!(lock(&monitor.0).followed_ids("POS-58"), [5]);
        assert_eq!(lock(&monitor.0).jobs.len(), 1);
    }
}
