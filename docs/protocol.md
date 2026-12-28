# Protocol

NanoPrint speaks the subset of the qz-tray.js wire protocol that raw printing needs. This document
describes it in our own words, from the public qz-tray.js API and from black-box traces of the
real client (qz-tray.js 2.3.0) talking to a test server. `src-tauri/src/server/tests.rs` runs that
client against NanoPrint on every build.

> QZ Tray and qz-tray.js are products of QZ Industries, LLC; QZ Tray is its trademark. NanoPrint is an independent project, not affiliated with or endorsed by QZ Industries, and mentions them only to describe compatibility.

## Transport

- WebSocket on loopback only: `127.0.0.1` and `::1`.
- Insecure ports tried in order: `8182, 8283, 8384, 8485` (the first free one is used). Secure
  (`wss://`) ports `8181, 8282, 8383, 8484` come with local TLS, version 1.3 only.
- The upgrade request must carry `Host: localhost|127.0.0.1|[::1]:<port>` and an `Origin` that is
  a plain `http(s)` origin. Anything else gets HTTP 403 and is recorded in the history (once a
  minute per origin and reason, at most 20 a minute).
- Text frames only, at most 2 MiB each. Binary frames close the connection.
- At most 16 open connections per origin (256 in total); extra ones are closed after the
  handshake. A connection must start asking for permission within 30 seconds, and an allowed one
  that sends nothing (not even `"ping"`) for 3 minutes is closed.
- On the secure ports, a client that does not trust the local certificate ends the TLS handshake
  with an alert (`certificate_unknown` from Chromium browsers, `bad_certificate` from Firefox,
  `unknown_ca` from OpenSSL and rustls). NanoPrint takes it as the cue to offer installing the
  certificate, once per run.

## Messages

Requests are JSON objects with a short `uid` that the reply echoes:

```json
{
  "call": "printers.find",
  "params": { "query": "pos" },
  "uid": "s4h1js",
  "timestamp": 1,
  "position": {},
  "signature": "",
  "signAlgorithm": "SHA1"
}
```

Replies are `{ "uid": "…", "result": … }` or `{ "uid": "…", "error": "message" }`. `timestamp`,
`position`, `signature` and `signAlgorithm` are accepted and ignored. The text frames `"ping"`
(keep-alive) and `"getProgramName"` get no reply.

## Connection sequence

1. `getVersion` → `"2.3.0"`. This is the protocol level whose request format NanoPrint
   implements; older levels make qz-tray.js rewrite requests into legacy shapes.
   `getVersion` with `{"details": true}` returns NanoPrint's own name, version and URL.
2. The setup message `{"certificate": <string or null>, "uid": "…"}`. NanoPrint decides on the
   page's `Origin`, not on a certificate: a stored decision, or the user's answer to the permission
   prompt. Allowed → `{"uid", "result": null}`. Blocked →
   `{"uid", "error": "Connection blocked by client"}` and the connection closes.

   NanoPrint extension: when `certificate` is the JSON text
   `{"nanoprint": {"name": "…", "icon": "data:…"}}`, the name and logo are shown next to the
   origin. Any other value (`null`, a PEM certificate) is ignored. Rules and examples are in
   [integration.md](integration.md#site-name-and-logo).

3. Any later call also needs permission, so clients that skip step 2 are asked too.

## Calls

| Call                      | Params                     | Result                                                                                                                                 |
| ------------------------- | -------------------------- | -------------------------------------------------------------------------------------------------------------------------------------- |
| `getVersion`              | `{details?}`               | Protocol level, or NanoPrint's details                                                                                                 |
| `printers.find`           | `{}`                       | Array of printer names                                                                                                                 |
| `printers.find`           | `{query}`                  | Name of the first printer matching case-insensitively (exact match first, then partial); error `Specified printer could not be found.` |
| `printers.getDefault`     | none                       | Default printer name or `null`                                                                                                         |
| `printers.detail`         | none                       | Array of `{name, driver, connection, default, jobs}`                                                                                   |
| `print`                   | `{printer, options, data}` | `null` once the job is in the printer queue                                                                                            |
| `printers.startListening` | `{printerNames, jobData?}` | `null`; printer and job events follow (see [Printer status](#printer-status))                                                          |
| `printers.getStatus`      | none                       | `null`; the latest statuses follow as events                                                                                           |
| `printers.stopListening`  | none                       | `null`; no more events                                                                                                                 |
| `printers.clearQueue`     | `{printerName?, jobId?}`   | `null` once the site's unfinished jobs are canceled                                                                                    |

Every other call (files, serial, USB, HID, sockets, networking, `websocket.stop`…) returns an error
naming the call. NanoPrint does not implement them.

Printers are those the operating system reports, followed by the network and Bluetooth printers the
user added in the Printers tab (their `driver` is `null`, their `connection` is `host:port` or
`Bluetooth`, and they are never the default). A Bluetooth printer's address is not told to pages.
Sites only get the printers offered to them: by default every printer except those that cannot
print raw data, namely virtual ones (PDF and XPS writers, fax, OneNote) and printers redirected by
Remote Desktop through Easy Print, which drops raw data by design (Microsoft KB 2827141). The user
changes this per printer in the Printers tab. A printer not offered is left out of every list above, as if it were not installed,
and a `print` to it fails with `Specified printer could not be found.` On many Windows computers
the default printer is `Microsoft Print to PDF`: `printers.getDefault` then returns `null`.

`jobs` in `printers.detail` is the number of jobs in the printer's queue, sent by any program. It
is `null` for printers added in NanoPrint, and when the system does not answer within two
seconds.

### `print`

- `printer`: `{name}` of a printer the operating system reports or the user added in NanoPrint.
  `{host, port}` (`port` defaults to 9100) must match the address of a network printer the user
  added (an IP address compares in its canonical form, a host name ignoring case); any other address
  fails with `Network printers must be added in NanoPrint first`.
- `options`: `jobName` (shown in the queue), `copies` (1–10), `encoding` for plain text: a name,
  or `{from, to}`, of which only `to` (the printer's encoding) matters because JSON text is already
  Unicode. An `encoding` of any other shape, or an object without `to`, refuses the job instead of
  printing in the wrong encoding. Other options are ignored.
- `data`: an array of elements, concatenated in order. A string is plain text. An object must be
  `{type: "raw", format: "command", flavor, data}` with `flavor`:
  - `plain`: text encoded with `options.encoding`: `UTF-8` (default), `ISO-8859-1`,
    `windows-1252`, `CP437`, `CP850`, `CP858`, with their Java aliases (`Cp850`, `IBM850`…).
    Characters the code page lacks become `?`.
  - `base64`, `hex`: bytes.
  - Other flavors (`file`, `xml`) and types (`pixel`, `html`, `pdf`, raw `image`) are refused.
- Each site may send 30 jobs per minute.

### Printer status

A page that listens hears about the printers it names and about its own jobs on them, so it can
tell whether a ticket left the queue or got stuck, and why when the system knows.

- `printers.startListening`: `printerNames` is an array of printer names, compared exactly. `[null]`
  (what `qz.printers.startListening()` sends), `[]` or no names mean every printer offered to the
  site. A name that is not offered fails with `Specified printer could not be found.` Up to 64
  names. Listening again adds printers to those already listened to. `jobData: true` (the raw
  contents of spooled jobs) fails with `Job data is not supported by NanoPrint`; `maxJobData` and
  `flavor` are ignored.
- Events are frames without a `uid`: `{"type": "PRINTER", "event": "<event>"}`, where `event` is
  the event object as JSON text. qz-tray.js parses it and calls the page's
  `qz.printers.setPrinterCallbacks` with the object.
- `printers.getStatus` sends, as events, the latest status of each printer listened to and of the
  site's jobs on them.
- `printers.stopListening` stops the events. Closing the connection does too.
- `printers.clearQueue` cancels the site's own jobs that have not finished: job `jobId` of
  `printerName`, every such job on `printerName`, or every such job. A string instead of the object
  names a printer. `jobId` needs `printerName`; a job the site cannot cancel fails with
  `Specified job could not be found.` Jobs of other sites and programs are never touched.

Event objects:

| Field         | Value                                                                                                                                                     |
| ------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `printerName` | The printer                                                                                                                                               |
| `eventType`   | `PRINTER` or `JOB`                                                                                                                                        |
| `statusText`  | One status, from the tables below                                                                                                                         |
| `severity`    | `INFO`, `WARN`, `ERROR` or `FATAL`                                                                                                                        |
| `statusCode`  | What the system reported: a status bit (number) on Windows, a CUPS keyword elsewhere; `left-queue`, `canceled` or `sent` when NanoPrint infers the status |
| `message`     | Printer, job id and status, such as `POS-58, job 12: COMPLETE`                                                                                            |
| `jobId`       | `JOB` only: the job's id in the system's queue. Absent for printers added in NanoPrint                                                                    |
| `jobName`     | `JOB` only: the `jobName` of the `print` call (`NanoPrint` when it had none)                                                                              |

`PRINTER` events come when a printer's status changes, with every status it now has: `OFFLINE`
and `PAPER_OUT` together, then `OK` once it recovers. Listening does not send the current status;
`printers.getStatus` does.

| Severity | Printer statuses                                                                                                                               |
| -------- | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| `INFO`   | `OK`, `MANUAL_FEED`, `IO_ACTIVE`, `BUSY`, `PRINTING`, `WAITING`, `PROCESSING`, `INITIALIZING`, `WARMING_UP`, `POWER_SAVE`                      |
| `WARN`   | `PAUSED`, `PAPER_OUT`, `PAPER_PROBLEM`, `PENDING_DELETION`, `OUTPUT_BIN_FULL`, `TONER_LOW`, `USER_INTERVENTION`, `DOOR_OPEN`, `SERVER_UNKNOWN` |
| `FATAL`  | `ERROR`, `PAPER_JAM`, `OFFLINE`, `NOT_AVAILABLE`, `NO_TONER`, `PAGE_PUNT`, `OUT_OF_MEMORY`                                                     |

`JOB` events follow the jobs a site sends to a printer while it listens to that printer, from any
of the site's connections, until they finish. Each event carries one status the job did not have
before.

| Severity | Job statuses                                                                                           |
| -------- | ------------------------------------------------------------------------------------------------------ |
| `INFO`   | `SCHEDULED`, `SPOOLING`, `PRINTING`, `PAUSED`, `RETAINED`, `RENDERING_LOCALLY`, `DELETING`, `COMPLETE` |
| `WARN`   | `PAPEROUT`, `USER_INTERVENTION`, `RESTART`, `CANCELED`, `UNKNOWN`                                      |
| `ERROR`  | `ERROR`, `OFFLINE`, `ABORTED`                                                                          |

A job finishes with one of these, and no event follows:

- `COMPLETE`: the printer took it. It received every byte, which does not mean that paper came out:
  a printer that accepts data while out of paper says nothing.
- `CANCELED` or `ABORTED`: it will not print. `CANCELED` also when the user or another program
  deleted it from the queue.
- `UNKNOWN`: it left the queue and the system did not say how, for example because the spooler
  restarted. It may have printed or not.

A job waiting for a printer that is off stays `SCHEDULED`, or reports `OFFLINE` or `ERROR` when the
system notices, and prints when the printer comes back unless it is canceled. Printers added
in NanoPrint (network and Bluetooth) send `COMPLETE` once they take every byte, and no `PRINTER` events.

Windows reports changes as they happen. CUPS (macOS and Linux) is read every second while the site
has jobs to follow, and every ten seconds otherwise. Nothing is watched while no page listens.
