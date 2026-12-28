//! Printer and job statuses as pages see them: the status names and severities of qz-tray.js's
//! printer events (see `docs/protocol.md`), mapped from the Windows spooler's status bits and from
//! CUPS's state reasons. Pure functions, so every platform tests both mappings.

/// How serious a status is, as qz-tray.js clients expect it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warn,
    Error,
    Fatal,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
            Self::Fatal => "FATAL",
        }
    }
}

/// What the system reported, sent as `statusCode`: a Windows status bit or a CUPS keyword.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Code {
    Bit(u32),
    Keyword(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// `statusText`, such as `PAPER_OUT` or `COMPLETE`.
    pub text: &'static str,
    pub severity: Severity,
    pub code: Code,
}

/// A printer's state and its queue at one moment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// The printer's statuses; `OK` alone when it reports nothing wrong.
    pub printer: Vec<Status>,
    /// Jobs in the queue, and jobs asked for by id that left it, when the system says how they
    /// ended.
    pub jobs: Vec<Job>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: u32,
    /// Never empty: a job the system reports nothing about is `SCHEDULED`.
    pub statuses: Vec<Status>,
}

/// How a job ends: it printed, it will not print, or the system did not say.
pub const FINISHED: [&str; 4] = ["COMPLETE", "CANCELED", "ABORTED", "UNKNOWN"];

pub fn is_finished(text: &str) -> bool {
    FINISHED.contains(&text)
}

/// A job that is waiting its turn and reports nothing else.
pub fn scheduled(code: Code) -> Status {
    job_status("SCHEDULED", code)
}

/// A watched job that left the queue without the system saying how it ended, for example because
/// the spooler restarted. Unless it was being deleted or NanoPrint canceled it (`canceled`), it may
/// have printed or not: never tell a page that it did.
pub fn left_queue(last: &[Status], canceled: bool) -> Status {
    if canceled || last.iter().any(|status| status.text == "DELETING") {
        job_status("CANCELED", Code::Keyword("canceled".into()))
    } else {
        job_status("UNKNOWN", Code::Keyword("left-queue".into()))
    }
}

/// A job sent straight to a printer the user added, which took all of its bytes.
pub fn sent_to_added_printer() -> Status {
    job_status("COMPLETE", Code::Keyword("sent".into()))
}

pub fn job_status(text: &'static str, code: Code) -> Status {
    let severity = match text {
        "ABORTED" | "ERROR" | "OFFLINE" => Severity::Error,
        "CANCELED" | "PAPEROUT" | "RESTART" | "UNKNOWN" | "USER_INTERVENTION" => Severity::Warn,
        _ => Severity::Info,
    };
    Status {
        text,
        severity,
        code,
    }
}

pub fn printer_status(text: &'static str, code: Code) -> Status {
    let severity = match text {
        "ERROR" | "PAPER_JAM" | "OFFLINE" | "NOT_AVAILABLE" | "NO_TONER" | "PAGE_PUNT"
        | "OUT_OF_MEMORY" => Severity::Fatal,
        "PAUSED" | "PAPER_OUT" | "PAPER_PROBLEM" | "PENDING_DELETION" | "OUTPUT_BIN_FULL"
        | "TONER_LOW" | "USER_INTERVENTION" | "DOOR_OPEN" | "SERVER_UNKNOWN" => Severity::Warn,
        _ => Severity::Info,
    };
    Status {
        text,
        severity,
        code,
    }
}

/// Adds `status` unless one with the same text is there already.
fn push_once(statuses: &mut Vec<Status>, status: Status) {
    if statuses.iter().all(|known| known.text != status.text) {
        statuses.push(status);
    }
}

/// The Windows spooler: `JOB_INFO_1.Status` and `PRINTER_INFO_2.Status` bits (winspool.h). Tested
/// on every platform.
#[cfg_attr(not(windows), allow(dead_code))]
pub mod windows {
    use super::{Code, Status, is_finished, job_status, printer_status, push_once, scheduled};

    /// `PRINTER_ATTRIBUTE_WORK_OFFLINE`: the user chose "Use printer offline".
    pub const ATTRIBUTE_WORK_OFFLINE: u32 = 0x400;
    const PRINTER_OFFLINE: u32 = 0x80;

    const JOB_BITS: [(u32, &str); 15] = [
        (0x1, "PAUSED"),
        (0x2, "ERROR"),
        (0x4, "DELETING"),
        (0x8, "SPOOLING"),
        (0x10, "PRINTING"),
        (0x20, "OFFLINE"),
        (0x40, "PAPEROUT"),
        // JOB_STATUS_PRINTED: the printer got the whole job.
        (0x80, "COMPLETE"),
        // JOB_STATUS_DELETED: on its way out. Whether it printed shows as it leaves the queue.
        (0x100, "DELETING"),
        // JOB_STATUS_BLOCKED_DEVQ: the driver cannot print the job.
        (0x200, "ERROR"),
        (0x400, "USER_INTERVENTION"),
        (0x800, "RESTART"),
        // JOB_STATUS_COMPLETE: sent to the printer.
        (0x1000, "COMPLETE"),
        (0x2000, "RETAINED"),
        (0x4000, "RENDERING_LOCALLY"),
    ];

    const PRINTER_BITS: [(u32, &str); 25] = [
        (0x1, "PAUSED"),
        (0x2, "ERROR"),
        (0x4, "PENDING_DELETION"),
        (0x8, "PAPER_JAM"),
        (0x10, "PAPER_OUT"),
        (0x20, "MANUAL_FEED"),
        (0x40, "PAPER_PROBLEM"),
        (PRINTER_OFFLINE, "OFFLINE"),
        (0x100, "IO_ACTIVE"),
        (0x200, "BUSY"),
        (0x400, "PRINTING"),
        (0x800, "OUTPUT_BIN_FULL"),
        (0x1000, "NOT_AVAILABLE"),
        (0x2000, "WAITING"),
        (0x4000, "PROCESSING"),
        (0x8000, "INITIALIZING"),
        (0x1_0000, "WARMING_UP"),
        (0x2_0000, "TONER_LOW"),
        (0x4_0000, "NO_TONER"),
        (0x8_0000, "PAGE_PUNT"),
        (0x10_0000, "USER_INTERVENTION"),
        (0x20_0000, "OUT_OF_MEMORY"),
        (0x40_0000, "DOOR_OPEN"),
        (0x80_0000, "SERVER_UNKNOWN"),
        (0x100_0000, "POWER_SAVE"),
    ];

    pub fn job(status: u32) -> Vec<Status> {
        let mut statuses = Vec::new();
        for (bit, text) in JOB_BITS {
            if status & bit != 0 {
                push_once(&mut statuses, job_status(text, Code::Bit(bit)));
            }
        }
        if statuses.is_empty() {
            statuses.push(scheduled(Code::Bit(0)));
        }
        statuses
    }

    /// A job that left the queue, from the last status the spooler reported of it: it printed if
    /// that says so, and was deleted before it could if it only says so. `None` when it says
    /// neither.
    pub fn ended_job(last: u32) -> Option<Vec<Status>> {
        let mut statuses = job(last);
        if statuses.iter().any(|status| is_finished(status.text)) {
            return Some(statuses);
        }
        let deleted = statuses.iter().find(|status| status.text == "DELETING")?;
        let canceled = job_status("CANCELED", deleted.code.clone());
        statuses.push(canceled);
        Some(statuses)
    }

    pub fn printer(status: u32, attributes: u32) -> Vec<Status> {
        let mut statuses = Vec::new();
        for (bit, text) in PRINTER_BITS {
            if status & bit != 0 {
                push_once(&mut statuses, printer_status(text, Code::Bit(bit)));
            }
        }
        if attributes & ATTRIBUTE_WORK_OFFLINE != 0 {
            push_once(
                &mut statuses,
                printer_status("OFFLINE", Code::Bit(PRINTER_OFFLINE)),
            );
        }
        if statuses.is_empty() {
            statuses.push(printer_status("OK", Code::Bit(0)));
        }
        statuses
    }
}

/// CUPS: `printer-state-reasons` and `job-state-reasons` keywords, as `lpstat -l` lists them.
/// Tested on every platform.
#[cfg_attr(windows, allow(dead_code))]
pub mod cups {
    use super::{Code, Status, is_finished, job_status, printer_status, push_once, scheduled};

    /// IPP reasons may end in a severity suffix (`media-empty-error`).
    fn base(reason: &str) -> &str {
        ["-report", "-warning", "-error"]
            .iter()
            .find_map(|suffix| reason.strip_suffix(suffix))
            .unwrap_or(reason)
    }

    pub fn printer(reasons: &[&str], disabled: bool) -> Vec<Status> {
        let mut statuses = Vec::new();
        for reason in reasons {
            let text = match base(reason) {
                "media-empty" | "media-needed" => "PAPER_OUT",
                "media-jam" => "PAPER_JAM",
                "offline" | "timed-out" => "OFFLINE",
                "paused" | "moving-to-paused" => "PAUSED",
                "door-open" | "cover-open" | "interlock-open" => "DOOR_OPEN",
                "toner-low" | "marker-supply-low" => "TONER_LOW",
                "toner-empty" | "marker-supply-empty" => "NO_TONER",
                "output-area-full" => "OUTPUT_BIN_FULL",
                "shutdown" => "NOT_AVAILABLE",
                "connecting-to-device" => "WAITING",
                "spool-area-full" => "OUT_OF_MEMORY",
                _ => continue,
            };
            push_once(
                &mut statuses,
                printer_status(text, Code::Keyword((*reason).to_owned())),
            );
        }
        if disabled {
            push_once(
                &mut statuses,
                printer_status("PAUSED", Code::Keyword("printer-stopped".into())),
            );
        }
        if statuses.is_empty() {
            statuses.push(printer_status("OK", Code::Keyword("none".into())));
        }
        statuses
    }

    pub fn job(reasons: &[&str]) -> Vec<Status> {
        let mut statuses = Vec::new();
        for reason in reasons {
            let text = match *reason {
                "job-printing" | "job-transforming" | "job-outgoing" => "PRINTING",
                "job-incoming" | "job-data-insufficient" => "SPOOLING",
                "job-hold-until-specified"
                | "job-held-for-review"
                | "job-suspended"
                | "printer-stopped"
                | "printer-stopped-partly" => "PAUSED",
                "job-canceled-by-user" | "job-canceled-by-operator" | "job-canceled-at-device" => {
                    "CANCELED"
                }
                "aborted-by-system" | "job-aborted-by-system" => "ABORTED",
                "job-completed-successfully" | "job-completed-with-warnings" => "COMPLETE",
                "job-completed-with-errors"
                | "document-format-error"
                | "document-unprintable-error" => "ERROR",
                _ => continue,
            };
            push_once(
                &mut statuses,
                job_status(text, Code::Keyword((*reason).to_owned())),
            );
        }
        if statuses.is_empty() {
            let reason = reasons.first().copied().unwrap_or("none");
            statuses.push(scheduled(Code::Keyword(reason.to_owned())));
        }
        statuses
    }

    /// A job CUPS lists among the finished ones: completed, canceled or aborted.
    pub fn finished_job(reasons: &[&str]) -> Vec<Status> {
        let mut statuses = job(reasons);
        statuses.retain(|status| is_finished(status.text) || status.text == "ERROR");
        if !statuses.iter().any(|status| is_finished(status.text)) {
            let reason = reasons.first().copied().unwrap_or("none");
            statuses.push(job_status("COMPLETE", Code::Keyword(reason.to_owned())));
        }
        statuses
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(statuses: &[Status]) -> Vec<&'static str> {
        statuses.iter().map(|status| status.text).collect()
    }

    #[test]
    fn maps_windows_job_bits() {
        // A job waiting for a printer that is off reports no bits at all.
        assert_eq!(texts(&windows::job(0)), ["SCHEDULED"]);
        assert_eq!(texts(&windows::job(0x8 | 0x10)), ["SPOOLING", "PRINTING"]);
        // Printed and complete both mean the printer got it; reported once.
        let done = windows::job(0x80 | 0x1000);
        assert_eq!(texts(&done), ["COMPLETE"]);
        assert_eq!(done[0].code, Code::Bit(0x80));
        let paper_out = &windows::job(0x40)[0];
        assert_eq!(
            (paper_out.text, paper_out.severity),
            ("PAPEROUT", Severity::Warn)
        );
        assert_eq!(windows::job(0x20)[0].severity, Severity::Error);
        assert_eq!(texts(&windows::job(0x2 | 0x200)), ["ERROR"]);
        // Deleting and deleted: how the job ended shows once it leaves the queue.
        assert_eq!(texts(&windows::job(0x4 | 0x100)), ["DELETING"]);
    }

    #[test]
    fn maps_windows_printer_bits() {
        assert_eq!(texts(&windows::printer(0, 0)), ["OK"]);
        let out = windows::printer(0x10 | 0x80, 0);
        assert_eq!(texts(&out), ["PAPER_OUT", "OFFLINE"]);
        assert_eq!(out[0].severity, Severity::Warn);
        assert_eq!(out[1].severity, Severity::Fatal);
        // "Use printer offline" is an attribute, not a status bit.
        assert_eq!(
            texts(&windows::printer(0, windows::ATTRIBUTE_WORK_OFFLINE)),
            ["OFFLINE"]
        );
        assert_eq!(
            texts(&windows::printer(0x80, windows::ATTRIBUTE_WORK_OFFLINE)),
            ["OFFLINE"]
        );
    }

    #[test]
    fn maps_cups_reasons() {
        assert_eq!(texts(&cups::printer(&["none"], false)), ["OK"]);
        let reasons = [
            "media-empty-error",
            "offline-report",
            "cups-waiting-for-job",
        ];
        let statuses = cups::printer(&reasons, false);
        assert_eq!(texts(&statuses), ["PAPER_OUT", "OFFLINE"]);
        assert_eq!(statuses[0].code, Code::Keyword("media-empty-error".into()));
        assert_eq!(texts(&cups::printer(&["none"], true)), ["PAUSED"]);

        assert_eq!(texts(&cups::job(&["none"])), ["SCHEDULED"]);
        assert_eq!(texts(&cups::job(&["job-printing"])), ["PRINTING"]);
        assert_eq!(
            texts(&cups::job(&["job-completed-successfully"])),
            ["COMPLETE"]
        );
        let canceled = &cups::job(&["job-canceled-by-user"])[0];
        assert_eq!(
            (canceled.text, canceled.severity),
            ("CANCELED", Severity::Warn)
        );
        assert_eq!(
            cups::job(&["aborted-by-system"])[0].severity,
            Severity::Error
        );
    }

    #[test]
    fn reads_how_finished_cups_jobs_ended() {
        let printed = cups::finished_job(&["job-completed-successfully"]);
        assert_eq!(texts(&printed), ["COMPLETE"]);
        assert_eq!(texts(&cups::finished_job(&["none"])), ["COMPLETE"]);
        assert_eq!(
            texts(&cups::finished_job(&["job-canceled-by-user"])),
            ["CANCELED"]
        );
        assert_eq!(
            texts(&cups::finished_job(&["job-completed-with-errors"])),
            ["ERROR", "COMPLETE"]
        );
    }

    #[test]
    fn reads_how_windows_jobs_ended_from_their_last_status() {
        let ended = |last| windows::ended_job(last).map(|statuses| texts(&statuses));
        // As the spooler reports them on a real receipt printer: printed, then removed...
        assert_eq!(ended(0x184), Some(vec!["DELETING", "COMPLETE"]));
        // ...and deleted from the queue while paused, waiting, and printing.
        assert_eq!(ended(0x105), Some(vec!["PAUSED", "DELETING", "CANCELED"]));
        assert_eq!(ended(0x104), Some(vec!["DELETING", "CANCELED"]));
        assert_eq!(ended(0x114), Some(vec!["DELETING", "PRINTING", "CANCELED"]));
        assert_eq!(ended(0x10), None);
        assert_eq!(ended(0), None);
    }

    #[test]
    fn does_not_guess_that_a_job_that_left_the_queue_printed() {
        assert_eq!(left_queue(&windows::job(0x10), false).text, "UNKNOWN");
        let unknown = left_queue(&[], false);
        assert_eq!(
            (unknown.text, unknown.severity),
            ("UNKNOWN", Severity::Warn)
        );
        assert_eq!(left_queue(&windows::job(0x10), true).text, "CANCELED");
        let deleting = left_queue(&windows::job(0x4 | 0x10), false);
        assert_eq!(
            (deleting.text, deleting.severity),
            ("CANCELED", Severity::Warn)
        );
        assert!(FINISHED.iter().all(|text| is_finished(text)));
        assert!(!is_finished("PRINTING"));
    }
}
