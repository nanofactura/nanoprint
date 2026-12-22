//! CUPS (macOS and Linux) through its command-line tools. Arguments are passed as an argument
//! vector, never through a shell, and printer names come from `lpstat` itself.

use std::{
    io::Write,
    process::{Command, Stdio},
    sync::{Arc, Condvar, Mutex, PoisonError},
    time::Duration,
};

use super::{
    Error,
    status::{self, Job, Snapshot},
};
use crate::server::Printer;

/// CUPS has no change notifications for its command-line tools, so a watched printer is read again
/// on a timer: often while jobs are being followed, less often otherwise.
pub const POLL_WITH_JOBS: Duration = Duration::from_secs(1);
pub const POLL_IDLE: Duration = Duration::from_secs(10);

pub fn list() -> Result<Vec<Printer>, Error> {
    let names = match lpstat(&["-e"]) {
        Ok(names) => names,
        // `lpstat` exits with an error when no printer is configured.
        Err(Error::Command(_)) => String::new(),
        Err(error) => return Err(error),
    };
    let default = lpstat(&["-d"]).ok().and_then(|output| {
        output
            .split_once(": ")
            .map(|(_, name)| name.trim().to_owned())
    });
    Ok(names
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| Printer {
            default: default.as_deref() == Some(name),
            name: name.to_owned(),
            driver: None,
            connection: None,
        })
        .collect())
}

/// Returns the job's id in the CUPS queue, when `lp` reports it.
pub fn print_raw(printer: &str, job_name: &str, data: &[u8]) -> Result<Option<u32>, Error> {
    let mut child = Command::new("lp")
        .args(["-d", printer, "-o", "raw", "-t", job_name])
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| Error::Os {
            operation: "lp",
            source,
        })?;
    // Dropping stdin after the write closes the pipe, so `lp` sees the end of the job.
    let written = child
        .stdin
        .take()
        .map_or(Ok(()), |mut stdin| stdin.write_all(data));
    // Always wait: `lp` may have stopped reading because it refused the job, and its own message
    // explains why better than the broken pipe; waiting also reaps the process.
    let output = child.wait_with_output().map_err(|source| Error::Os {
        operation: "lp",
        source,
    })?;
    if !output.status.success() {
        return Err(Error::Command(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    written.map_err(|source| Error::Os {
        operation: "lp",
        source,
    })?;
    Ok(request_id(
        &String::from_utf8_lossy(&output.stdout),
        printer,
    ))
}

/// The printer's state, and that of each job of `jobs` CUPS still knows about, finished or not.
fn snapshot(printer: &str, jobs: &[u32]) -> Result<Snapshot, Error> {
    let state = lpstat(&["-l", "-p", printer])?;
    let (disabled, reasons) = printer_state(&state);
    let mut snapshot = Snapshot {
        printer: status::cups::printer(&reasons, disabled),
        jobs: Vec::new(),
    };
    if jobs.is_empty() {
        return Ok(snapshot);
    }
    for (id, reasons) in queued_jobs(&lpstat(&["-l", "-o", printer])?, printer) {
        if jobs.contains(&id) {
            snapshot.jobs.push(Job {
                id,
                statuses: status::cups::job(&reasons),
            });
        }
    }
    // A job that left the queue is among the finished ones, unless CUPS keeps no history.
    if snapshot.jobs.len() < jobs.len() {
        let finished = lpstat(&["-W", "completed", "-l", "-o", printer])?;
        for (id, reasons) in queued_jobs(&finished, printer) {
            if jobs.contains(&id) && snapshot.jobs.iter().all(|job| job.id != id) {
                snapshot.jobs.push(Job {
                    id,
                    statuses: status::cups::finished_job(&reasons),
                });
            }
        }
    }
    Ok(snapshot)
}

/// Jobs in the printer's queue, from every program.
pub fn waiting_jobs(printer: &str) -> Result<usize, Error> {
    Ok(queued_jobs(&lpstat(&["-o", printer])?, printer).len())
}

pub fn cancel(printer: &str, job: u32) -> Result<(), Error> {
    let output = Command::new("cancel")
        .arg(format!("{printer}-{job}"))
        .env("LC_ALL", "C")
        .output()
        .map_err(|source| Error::Os {
            operation: "cancel",
            source,
        })?;
    if output.status.success() {
        Ok(())
    } else {
        Err(Error::Command(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ))
    }
}

/// Reads a printer and its queue. CUPS's tools report no changes, so it only paces the reads.
pub struct Watch {
    printer: String,
    signal: Arc<Signal>,
}

/// Ends a [`Watch::wait`] early, from any thread.
#[derive(Clone)]
pub struct Waker(Arc<Signal>);

#[derive(Default)]
struct Signal {
    woken: Mutex<bool>,
    condvar: Condvar,
}

impl Watch {
    #[allow(clippy::unnecessary_wraps)] // Opening can fail on Windows.
    pub fn open(printer: &str) -> Result<Self, Error> {
        Ok(Self {
            printer: printer.to_owned(),
            signal: Arc::default(),
        })
    }

    pub fn waker(&self) -> Waker {
        Waker(Arc::clone(&self.signal))
    }

    /// The printer's state, and that of each job of `jobs` CUPS still knows about.
    pub fn snapshot(&mut self, jobs: &[u32]) -> Result<Snapshot, Error> {
        snapshot(&self.printer, jobs)
    }

    /// Returns when the [`Waker`] was used or `timeout` passed.
    pub fn wait(&mut self, timeout: Duration) {
        let signal = &self.signal;
        let woken = signal.woken.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut woken, _) = signal
            .condvar
            .wait_timeout_while(woken, timeout, |woken| !*woken)
            .unwrap_or_else(PoisonError::into_inner);
        *woken = false;
    }
}

impl Waker {
    pub fn wake(&self) {
        *self.0.woken.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.0.condvar.notify_one();
    }

    /// A waker of no watch.
    #[cfg(test)]
    pub fn unattached() -> Self {
        Self(Arc::default())
    }
}

fn lpstat(args: &[&str]) -> Result<String, Error> {
    let output = Command::new("lpstat")
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .map_err(|source| Error::Os {
            operation: "lpstat",
            source,
        })?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(Error::Command(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ))
    }
}

/// `lp` answers `request id is <printer>-<id> (1 file(s))`.
fn request_id(output: &str, printer: &str) -> Option<u32> {
    output
        .trim()
        .strip_prefix("request id is ")?
        .split_whitespace()
        .next()?
        .strip_prefix(printer)?
        .strip_prefix('-')?
        .parse()
        .ok()
}

/// From `lpstat -l -p <printer>`: whether the printer is disabled (stopped), and its
/// `printer-state-reasons`.
fn printer_state(output: &str) -> (bool, Vec<&str>) {
    let disabled = output
        .lines()
        .next()
        .is_some_and(|line| line.split_whitespace().nth(2) == Some("disabled"));
    (disabled, alerts(output.lines()).unwrap_or_default())
}

/// From `lpstat [-l] -o <printer>`: each job of `printer` with its `job-state-reasons`. A job's
/// line starts with `<printer>-<id>`; with `-l`, indented lines describing it follow.
fn queued_jobs<'a>(output: &'a str, printer: &str) -> Vec<(u32, Vec<&'a str>)> {
    let prefix = format!("{printer}-");
    let mut jobs = Vec::new();
    let mut lines = output.lines().peekable();
    while let Some(line) = lines.next() {
        let id = line
            .split_whitespace()
            .next()
            .filter(|_| !line.starts_with(char::is_whitespace))
            .and_then(|request| request.strip_prefix(&prefix))
            .and_then(|id| id.parse().ok());
        let mut details = Vec::new();
        while let Some(detail) = lines.next_if(|next| next.starts_with(char::is_whitespace)) {
            details.push(detail);
        }
        if let Some(id) = id {
            jobs.push((id, alerts(details.into_iter()).unwrap_or_default()));
        }
    }
    jobs
}

/// The reasons on an `Alerts:` line.
fn alerts<'a>(mut lines: impl Iterator<Item = &'a str>) -> Option<Vec<&'a str>> {
    lines
        .find_map(|line| line.trim_start().strip_prefix("Alerts:"))
        .map(|reasons| reasons.split_whitespace().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_job_id_lp_reports() {
        let output = "request id is POS-58-12 (1 file(s))\n";
        assert_eq!(request_id(output, "POS-58"), Some(12));
        assert_eq!(request_id(output, "POS"), None);
        assert_eq!(request_id("", "POS-58"), None);
    }

    #[test]
    fn reads_the_printer_state() {
        let idle = "printer POS-58 is idle.  enabled since Mon Dec 21 10:00:00 2026\n\
            \tForm mounted:\n\
            \tContent types: any\n\
            \tDescription: POS-58\n\
            \tAlerts: none\n\
            \tConnection: direct\n";
        assert_eq!(printer_state(idle), (false, vec!["none"]));
        let stopped = "printer POS-58 disabled since Mon Dec 21 10:00:00 2026 -\n\
            \tPaused\n\
            \tAlerts: paused media-empty-error\n";
        assert_eq!(
            printer_state(stopped),
            (true, vec!["paused", "media-empty-error"])
        );
    }

    #[test]
    fn reads_the_jobs_of_one_printer() {
        let output = "POS-58-12               maria          1024   Mon Dec 21 10:00:00 2026\n\
            \tAlerts: job-printing\n\
            \tqueued for POS-58\n\
            POS-58-13               maria          1024   Mon Dec 21 10:00:01 2026\n\
            \tqueued for POS-58\n\
            POS-58-X-14             maria          1024   Mon Dec 21 10:00:02 2026\n\
            \tAlerts: job-incoming\n";
        assert_eq!(
            queued_jobs(output, "POS-58"),
            [(12, vec!["job-printing"]), (13, vec![])]
        );
        assert_eq!(
            queued_jobs(output, "POS-58-X"),
            [(14, vec!["job-incoming"])]
        );
        assert_eq!(queued_jobs("", "POS-58"), []);
    }
}
