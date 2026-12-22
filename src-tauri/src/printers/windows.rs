//! The Windows print spooler (winspool). This module holds the only `unsafe` FFI calls; each one
//! documents why it is sound.
#![allow(unsafe_code)]

use std::{io, ptr, slice, sync::Arc, time::Duration};

use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, HANDLE,
        INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    },
    Graphics::Printing::{
        AbortPrinter, ClosePrinter, DOC_INFO_1W, EndDocPrinter, EndPagePrinter, EnumPrintersW,
        FindClosePrinterChangeNotification, FindFirstPrinterChangeNotification,
        FindNextPrinterChangeNotification, GetDefaultPrinterW, GetJobW, GetPrinterW,
        JOB_CONTROL_DELETE, JOB_INFO_1W, OpenPrinterW, PRINTER_CHANGE_JOB,
        PRINTER_CHANGE_SET_PRINTER, PRINTER_ENUM_CONNECTIONS, PRINTER_ENUM_LOCAL, PRINTER_HANDLE,
        PRINTER_INFO_2W, SetJobW, StartDocPrinterW, StartPagePrinter, WritePrinter,
    },
    System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects},
};

use super::{
    Error,
    status::{self, Job, Snapshot},
};
use crate::server::Printer;

/// How often a watched printer is read again although the spooler reported no change: often while
/// jobs are being followed, rarely otherwise. Change notifications do the real work.
pub const POLL_WITH_JOBS: Duration = Duration::from_secs(2);
pub const POLL_IDLE: Duration = Duration::from_secs(30);

/// Local printers and connections to shared printers.
pub fn list() -> Result<Vec<Printer>, Error> {
    let flags = PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS;
    let default = default_printer();
    let mut needed: u32 = 0;
    let mut count: u32 = 0;
    // Retried because a printer can be added between the size query and the read.
    for _ in 0..3 {
        // PRINTER_INFO_2W structs followed by their strings; `u64` keeps the buffer aligned.
        let mut buffer = vec![0_u64; (needed as usize).div_ceil(8)];
        let size = u32::try_from(buffer.len() * 8).unwrap_or(u32::MAX);
        let target = if buffer.is_empty() {
            ptr::null_mut()
        } else {
            buffer.as_mut_ptr().cast::<u8>()
        };
        // SAFETY: `target` is null with a size of 0, or writable for `size` bytes; the out
        // pointers are valid for the duration of the call.
        let ok = unsafe {
            EnumPrintersW(
                flags,
                ptr::null(),
                2,
                target,
                size,
                &raw mut needed,
                &raw mut count,
            )
        };
        if ok != 0 {
            // SAFETY: on success the buffer starts with `count` initialized, aligned structs.
            let infos = unsafe {
                slice::from_raw_parts(buffer.as_ptr().cast::<PRINTER_INFO_2W>(), count as usize)
            };
            return Ok(infos
                .iter()
                .filter_map(|info| {
                    // SAFETY: the strings point into `buffer`, alive for this whole closure.
                    let (name, driver, port) = unsafe {
                        (
                            wide_to_string(info.pPrinterName),
                            wide_to_string(info.pDriverName),
                            wide_to_string(info.pPortName),
                        )
                    };
                    let name = name?;
                    Some(Printer {
                        default: default.as_deref() == Some(name.as_str()),
                        name,
                        driver,
                        connection: port,
                    })
                })
                .collect());
        }
        let error = io::Error::last_os_error();
        if error
            .raw_os_error()
            .and_then(|code| u32::try_from(code).ok())
            != Some(ERROR_INSUFFICIENT_BUFFER)
        {
            return Err(Error::Os {
                operation: "EnumPrinters",
                source: error,
            });
        }
    }
    Err(Error::Command("the printer list kept changing".into()))
}

/// Sends `data` as one RAW document, bypassing the driver's rendering. Returns the job's id in the
/// spooler's queue.
pub fn print_raw(printer: &str, job_name: &str, data: &[u8]) -> Result<Option<u32>, Error> {
    let printer = OpenPrinter::open(printer)?;

    let mut doc_name = to_wide(job_name);
    let mut datatype = to_wide("RAW");
    let info = DOC_INFO_1W {
        pDocName: doc_name.as_mut_ptr(),
        pOutputFile: ptr::null_mut(),
        pDatatype: datatype.as_mut_ptr(),
    };
    // SAFETY: `printer` is open; `info` and the strings it points to outlive the call.
    let job = unsafe { StartDocPrinterW(printer.0, 1, &raw const info) };
    if job == 0 {
        return Err(os_error("StartDocPrinter"));
    }
    if let Err(error) = write_page(printer.0, data) {
        // Cancel the document: ending it would queue the part already written, and a cut-off
        // ESC/POS stream prints a broken receipt (the page retries anyway).
        // SAFETY: a document was started on this open handle.
        unsafe { AbortPrinter(printer.0) };
        return Err(error);
    }
    // SAFETY: a document was started on this open handle.
    if unsafe { EndDocPrinter(printer.0) } == 0 {
        return Err(os_error("EndDocPrinter"));
    }
    Ok(Some(job))
}

/// The printer's status, and that of each job of `jobs` still in its queue.
pub fn snapshot(printer: &str, jobs: &[u32]) -> Result<Snapshot, Error> {
    let printer = OpenPrinter::open(printer)?;
    let info = printer.info()?;
    let mut snapshot = Snapshot {
        printer: status::windows::printer(info.status, info.attributes),
        jobs: Vec::new(),
    };
    for &id in jobs {
        if let Some(job_status) = printer.job_status(id)? {
            snapshot.jobs.push(Job {
                id,
                statuses: status::windows::job(job_status),
            });
        }
    }
    Ok(snapshot)
}

/// Jobs in the printer's queue, from every program.
pub fn waiting_jobs(printer: &str) -> Result<usize, Error> {
    Ok(OpenPrinter::open(printer)?.info()?.jobs as usize)
}

/// Deletes job `job` from the printer's queue. A job that is no longer there needs nothing.
pub fn cancel(printer: &str, job: u32) -> Result<(), Error> {
    let printer = OpenPrinter::open(printer)?;
    // SAFETY: `printer` is open; JOB_CONTROL_DELETE takes no job information (level 0, null).
    if unsafe { SetJobW(printer.0, job, 0, ptr::null(), JOB_CONTROL_DELETE) } == 0 {
        let error = os_error("SetJob");
        return if is_error(&error, ERROR_INVALID_PARAMETER) {
            Ok(())
        } else {
            Err(error)
        };
    }
    Ok(())
}

/// Waits for changes to a printer and its queue, reported by the spooler.
pub struct Watch {
    /// `None` once the spooler stopped reporting changes; the watch then polls.
    changes: Option<ChangeNotification>,
    wake: Arc<Event>,
    /// The handle `changes` belongs to. Fields drop in order, so it closes last.
    _printer: OpenPrinter,
}

/// Ends a [`Watch::wait`] early, from any thread.
#[derive(Clone)]
pub struct Waker(Arc<Event>);

impl Watch {
    pub fn open(printer: &str) -> Result<Self, Error> {
        let printer = OpenPrinter::open(printer)?;
        // SAFETY: `printer` is open; no notification options are passed.
        let changes = unsafe {
            FindFirstPrinterChangeNotification(
                printer.0,
                PRINTER_CHANGE_JOB | PRINTER_CHANGE_SET_PRINTER,
                0,
                ptr::null(),
            )
        };
        if changes == INVALID_HANDLE_VALUE {
            return Err(os_error("FindFirstPrinterChangeNotification"));
        }
        let changes = ChangeNotification(changes);
        Ok(Self {
            changes: Some(changes),
            wake: Arc::new(Event::new()?),
            _printer: printer,
        })
    }

    pub fn waker(&self) -> Waker {
        Waker(Arc::clone(&self.wake))
    }

    /// Returns when the printer or its queue changed, the [`Waker`] was used, or `timeout` passed.
    pub fn wait(&mut self, timeout: Duration) {
        // Below INFINITE (u32::MAX), which would never time out.
        let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
        let Some(changes) = &self.changes else {
            // SAFETY: the event handle is open for as long as `self.wake` lives.
            unsafe { WaitForMultipleObjects(1, &raw const self.wake.0, 0, millis) };
            return;
        };
        let handles = [changes.0, self.wake.0];
        // SAFETY: both handles are open and `handles` holds exactly the 2 the call reads.
        let signaled = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, millis) };
        if signaled != WAIT_OBJECT_0 {
            return;
        }
        let mut cause = 0;
        // Re-arms the notification; what changed is read afresh by the caller.
        // SAFETY: `changes` is an open notification handle; the optional pointers are null.
        let ok = unsafe {
            FindNextPrinterChangeNotification(
                changes.0,
                &raw mut cause,
                ptr::null(),
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            log::info!(
                "the spooler stopped reporting printer changes: {}",
                io::Error::last_os_error()
            );
            self.changes = None;
        }
    }
}

impl Waker {
    pub fn wake(&self) {
        // SAFETY: the event handle is open for as long as this `Arc` keeps it.
        unsafe { SetEvent(self.0.0) };
    }

    /// A waker of no watch.
    #[cfg(test)]
    pub fn unattached() -> Self {
        Self(Arc::new(Event::new().unwrap()))
    }
}

/// What `GetPrinter` reports at level 2, as far as the watch needs it.
struct PrinterInfo {
    status: u32,
    attributes: u32,
    jobs: u32,
}

fn write_page(printer: PRINTER_HANDLE, data: &[u8]) -> Result<(), Error> {
    // SAFETY: `printer` is open with a started document.
    if unsafe { StartPagePrinter(printer) } == 0 {
        return Err(os_error("StartPagePrinter"));
    }
    let mut offset = 0;
    while offset < data.len() {
        let chunk = &data[offset..];
        let size = u32::try_from(chunk.len()).unwrap_or(u32::MAX);
        let mut written: u32 = 0;
        // SAFETY: `chunk` is readable for `size` bytes and `written` is a valid out pointer.
        let ok = unsafe { WritePrinter(printer, chunk.as_ptr().cast(), size, &raw mut written) };
        if ok == 0 || written == 0 {
            return Err(os_error("WritePrinter"));
        }
        offset += written as usize;
    }
    // SAFETY: a page was started on this handle.
    if unsafe { EndPagePrinter(printer) } == 0 {
        return Err(os_error("EndPagePrinter"));
    }
    Ok(())
}

fn default_printer() -> Option<String> {
    let mut len: u32 = 0;
    // SAFETY: a null buffer only queries the required length.
    unsafe { GetDefaultPrinterW(ptr::null_mut(), &raw mut len) };
    if len == 0 {
        return None;
    }
    let mut buffer = vec![0_u16; len as usize];
    // SAFETY: `buffer` holds `len` UTF-16 units, as `len` tells the function.
    if unsafe { GetDefaultPrinterW(buffer.as_mut_ptr(), &raw mut len) } == 0 {
        return None;
    }
    // SAFETY: on success the buffer holds a NUL-terminated string.
    unsafe { wide_to_string(buffer.as_mut_ptr()) }
}

/// Closes the printer handle when dropped.
struct OpenPrinter(PRINTER_HANDLE);

impl OpenPrinter {
    fn open(printer: &str) -> Result<Self, Error> {
        let name = to_wide(printer);
        let mut handle = PRINTER_HANDLE::default();
        // SAFETY: `name` is NUL-terminated and `handle` is a valid out pointer; no defaults passed.
        if unsafe { OpenPrinterW(name.as_ptr(), &raw mut handle, ptr::null()) } == 0 {
            return Err(os_error("OpenPrinter"));
        }
        Ok(Self(handle))
    }

    fn info(&self) -> Result<PrinterInfo, Error> {
        let buffer = read_sized("GetPrinter", |target, size, needed| {
            // SAFETY: `target` is null with a size of 0, or writable for `size` bytes.
            unsafe { GetPrinterW(self.0, 2, target, size, needed) }
        })?
        .ok_or_else(|| os_error("GetPrinter"))?;
        // SAFETY: on success the buffer starts with an initialized, aligned PRINTER_INFO_2W.
        let info = unsafe { &*buffer.as_ptr().cast::<PRINTER_INFO_2W>() };
        Ok(PrinterInfo {
            status: info.Status,
            attributes: info.Attributes,
            jobs: info.cJobs,
        })
    }

    /// The `JOB_INFO_1.Status` bits of job `id`, or `None` when it is no longer queued.
    fn job_status(&self, id: u32) -> Result<Option<u32>, Error> {
        let buffer = read_sized("GetJob", |target, size, needed| {
            // SAFETY: `target` is null with a size of 0, or writable for `size` bytes.
            unsafe { GetJobW(self.0, id, 1, target, size, needed) }
        })?;
        Ok(buffer.map(|buffer| {
            // SAFETY: on success the buffer starts with an initialized, aligned JOB_INFO_1W.
            unsafe { &*buffer.as_ptr().cast::<JOB_INFO_1W>() }.Status
        }))
    }
}

/// Calls a spooler function that fills a buffer it sizes itself: first to learn the size, then to
/// read. `None` when the spooler reports an invalid parameter, which is how it says a job is gone.
fn read_sized(
    operation: &'static str,
    mut call: impl FnMut(*mut u8, u32, *mut u32) -> i32,
) -> Result<Option<Vec<u64>>, Error> {
    let mut needed: u32 = 0;
    // Retried because what is read can grow between the size query and the read.
    for _ in 0..3 {
        // `u64` keeps the structures at the start of the buffer aligned.
        let mut buffer = vec![0_u64; (needed as usize).div_ceil(8)];
        let size = u32::try_from(buffer.len() * 8).unwrap_or(u32::MAX);
        let target = if buffer.is_empty() {
            ptr::null_mut()
        } else {
            buffer.as_mut_ptr().cast::<u8>()
        };
        if call(target, size, &raw mut needed) != 0 && !buffer.is_empty() {
            return Ok(Some(buffer));
        }
        let error = os_error(operation);
        if is_error(&error, ERROR_INVALID_PARAMETER) {
            return Ok(None);
        }
        if !is_error(&error, ERROR_INSUFFICIENT_BUFFER) {
            return Err(error);
        }
    }
    Err(Error::Command(format!(
        "{operation}: the result kept growing"
    )))
}

fn is_error(error: &Error, code: u32) -> bool {
    matches!(error, Error::Os { source, .. }
        if source.raw_os_error().and_then(|raw| u32::try_from(raw).ok()) == Some(code))
}

/// A spooler change notification, closed when dropped.
struct ChangeNotification(HANDLE);

impl Drop for ChangeNotification {
    fn drop(&mut self) {
        // SAFETY: the handle came from FindFirstPrinterChangeNotification and is closed once.
        unsafe { FindClosePrinterChangeNotification(self.0) };
    }
}

/// A kernel event, closed when dropped.
struct Event(HANDLE);

impl Event {
    /// An auto-reset event, not signaled, without a name or security attributes.
    fn new() -> Result<Self, Error> {
        // SAFETY: every pointer argument may be null.
        let event = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
        if event.is_null() {
            return Err(os_error("CreateEvent"));
        }
        Ok(Self(event))
    }
}

// SAFETY: an event is a kernel object; its handle may be waited on, signaled and closed from any
// thread. It is closed only once, when the last `Arc` holding it is dropped.
unsafe impl Send for Event {}
// SAFETY: as above; `SetEvent` and waits on the same handle may run at the same time.
unsafe impl Sync for Event {}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful CreateEventW and is closed exactly once.
        unsafe { CloseHandle(self.0) };
    }
}

impl Drop for OpenPrinter {
    fn drop(&mut self) {
        // SAFETY: the handle came from a successful OpenPrinterW and is closed exactly once.
        unsafe { ClosePrinter(self.0) };
    }
}

fn to_wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

/// # Safety
///
/// `text` must be null or point to a NUL-terminated UTF-16 string.
unsafe fn wide_to_string(text: *mut u16) -> Option<String> {
    if text.is_null() {
        return None;
    }
    let mut len = 0;
    // SAFETY: the caller guarantees a terminating NUL, so every unit up to it is readable.
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: the `len` units before the NUL were just read.
    let units = unsafe { slice::from_raw_parts(text, len) };
    Some(String::from_utf16_lossy(units))
}

fn os_error(operation: &'static str) -> Error {
    Error::Os {
        operation,
        source: io::Error::last_os_error(),
    }
}
