# PrintBridge Technical Documentation

[中文](./printbridge-technical.md)

## Tech Stack

| Layer             | Technology                                                                           |
| ----------------- | ------------------------------------------------------------------------------------ |
| Framework         | [Tauri 2](https://v2.tauri.app/)                                                     |
| Frontend          | [Vue 3](https://vuejs.org/) + [TypeScript](https://www.typescriptlang.org/)          |
| UI                | [shadcn-vue](https://www.shadcn-vue.com/) + [Tailwind CSS](https://tailwindcss.com/) |
| Build             | [Vite](https://vite.dev/)                                                            |
| Backend           | Rust + [Axum](https://docs.rs/axum/latest/axum/) + [Tokio](https://tokio.rs/)        |
| Storage           | JSON config file + [SQLite](https://www.sqlite.org/)                                 |
| Office conversion | `native`: office2pdf / `system`: Windows: Microsoft Office → WPS Office → LibreOffice; macOS/Linux: LibreOffice  |
| Platform printing | [PDFium](https://pdfium.googlesource.com/pdfium/) + GDI (Windows) / CUPS `lp` (macOS/Linux)   |

## Current Architecture

PrintBridge is a Cargo workspace that separates pure domain models, runtime capabilities, functional commands, and final products. The Vue frontend belongs to the complete desktop product, so it lives under `apps/desktop` instead of a Rust crate.

```text
PrintBridge/
├── Cargo.toml
├── crates/
│   ├── core/       # Pure models and rules
│   ├── cli/        # Shared functional commands, Clap parser, local IPC client
│   └── runtime/    # Agent state, workers, platform adapters, WebSocket, local IPC server
├── apps/
│   ├── desktop/
│   │   ├── src/            # Vue 3 frontend
│   │   └── src-tauri/      # Tauri product entry and thin IPC adapters
│   └── server/             # Linux headless product, systemd, deb/rpm packaging
├── scripts/
└── docs/
```

### Dependency Direction

```mermaid
flowchart TD
    core["crates/core<br/>Config, protocols, tasks, queue models"]
    cli["crates/cli<br/>CommandService, Clap, IPC client"]
    runtime["crates/runtime<br/>Agent, workers, print and conversion adapters"]
    desktop["apps/desktop<br/>Vue + Tauri"]
    server["apps/server<br/>Linux headless"]

    cli --> core
    runtime --> cli
    runtime --> core
    desktop --> runtime
    desktop --> cli
    server --> runtime
    server --> cli
```

`crates/core` has no dependency on Tauri, Axum, Clap, or SQLite. `apps/desktop` and `apps/server` only own product entrypoints, platform paths, lifecycle composition, and packaging. They do not duplicate queue, configuration, or printing logic.

### Crate Responsibilities

| Module | Owns | Does not own |
| --- | --- | --- |
| `crates/core` | `AgentConfig`, WebSocket/remote protocols, IP/Origin validation, print models, queue models, task-history DTOs | Product filesystem paths, SQLite, network listeners, Tauri |
| `crates/cli` | Typed `Command` / `CommandResult`, `CommandService`, Clap parser, config transfer, local IPC client | Agent startup, print workers, Tauri UI |
| `crates/runtime` | `AgentState`, `RuntimeBuilder`, `AgentRuntime`, queue and remote workers, SQLite stores, print/Office/HTML adapters, WebSocket and local IPC server | GUI, systemd package scripts, product argument dispatch |
| `apps/desktop` | Vue settings UI, Tauri commands, tray, autostart, desktop packaging | REST API, domain rules, headless `serve` |
| `apps/server` | `serve` entrypoint, fixed Linux paths, dependency preflight, signals/systemd readiness, deb/rpm | GUI, desktop tray, per-user service installation |

### Shared Functional Commands

Settings, printer and paper queries, logs, task history, config transfer, remote connection tests, and test printing are represented as `crates/cli::Command`. The GUI and Clap parser do not directly mutate config files, SQLite, or print backends. Both call the same `CommandService`.

```mermaid
flowchart LR
    vue["Vue settings UI"] --> tauri["Thin Tauri adapter"]
    clap["print-bridge CLI"] --> service["CommandService"]
    tauri --> service
    service --> inprocess["GUI online executor<br/>In-process AgentState"]
    service --> online["CLI online executor<br/>Local IPC"]
    service --> offline["Offline executor<br/>Local config and stores"]
    inprocess --> agent["Running AgentState"]
    online --> agent
    offline --> local["Local state assembled by RuntimeBuilder"]
```

Command policies are:

- `OnlineOnly`: must run inside the active Agent, including status, in-memory logs, remote connection tests, and test printing.
- `OnlinePreferred`: first use the active Agent; offline execution is allowed only after an explicit `NotRunning` result.
- `OfflineAllowed`: may execute directly through the offline executor, such as config-file validation.

Permission failures, IPC protocol failures, and runtime errors are never interpreted as “Agent not running,” so they cannot silently fall back and create split state.

### Local IPC

External CLI management of a running Agent does not use HTTP. Unix uses `agent.sock` inside the runtime directory with mode `0660`; Windows uses a stable named pipe. Requests and responses use JSON envelopes containing `protocol_version` and `request_id`. Each envelope is wrapped in a 4-byte big-endian length frame with an 8 MiB maximum. The GUI Tauri adapter runs in the Agent process and calls the same `CommandService` directly; it does not spawn a subprocess or parse CLI stdout.

Desktop stores its runtime directory under `run/` in the application config directory. Linux headless uses `/run/print-bridge/agent.sock`. The IPC server shares the same cancellation signal as WebSocket, the queue worker, and the remote worker, and `AgentHandle` waits for all of them during shutdown.

### Agent Lifecycle

`RuntimeBuilder` creates directories, reads `config.json`, opens `task_history.sqlite3` and `remote.sqlite3`, and injects the platform print backend and HTML renderer. `AgentRuntime::start()` binds the WebSocket and local IPC listeners, starts the queue and remote workers, and returns `AgentHandle`.

During shutdown, `AgentHandle::shutdown()` stops accepting new connections, cancels background workers, waits for active work to exit, and removes the Unix socket. Headless sends systemd `READY=1` only after every component starts successfully and sends `STOPPING=1` before shutdown.

### Two Products

The products use different package identities but each ships only a binary named `print-bridge`:

| Product | Package | No-argument behavior | `serve` |
| --- | --- | --- | --- |
| Desktop | `print-bridge-desktop` | Launch the GUI | Explicitly rejected |
| Linux headless | `print-bridge-server` | Show CLI help | `print-bridge serve` explicitly starts the Agent |

Linux desktop and headless packages conflict in both directions. They cannot be installed together and neither package automatically replaces the other. Headless installation creates the `printbridge` system user and enables a system-level systemd service.

### Network Boundary

The Axum router exposes only `GET /ws`. Configuration, printers, papers, logs, task history, and test printing have no REST API. WebSocket connections are checked against both the client IP allowlist and the browser Origin allowlist. Print jobs, query messages, ping/pong, and job-status events continue to use the existing WebSocket protocol.

## Product Boundaries

PrintBridge is a local print agent. It is not a printer driver and does not replace the system print queue.

- `service.host` remains a compatibility field with the value `127.0.0.1`; the service currently binds to `0.0.0.0:{port}`.
- Browser-side print tasks are primarily submitted through WebSocket `/ws`.
- The network security model combines a client IP allowlist with a WebSocket Origin allowlist.
- Each Agent processes jobs in arrival order per printer and in parallel across printers. It sizes resource budgets automatically without limiting the number of printers.
- At startup, the Agent estimates 2 logical CPUs and 1 GiB per conversion, budgeting half of available memory. The initial slot count N is the smaller CPU or memory allowance, rounded down with a minimum of 1. Missing memory readings also yield 1 slot. Linux checks the current process's cgroup first and falls back to the system cgroup.
- File downloads are limited to N + 1, with at most N downloads for conversion. System submissions are limited to 2 × N, with at most 2 × N − 1 for all PDF submissions combined so RAW always has a slot reserved. These limits stay fixed. RAW jobs in flight are bounded by submission capacity, and direct PDF jobs by download plus submission capacity.
- HTML, image, and Office conversions share a budget. Before starting a conversion the Agent recalculates capacity from available memory, bounded by CPU and total memory. A lower budget lets running jobs finish. When memory limits concurrency the first waiter checks again every second or when a conversion finishes.
- The Agent allows one additional conversion job in flight beyond the most recent budget for prefetch. Office conversions always run one at a time with at most one more Office job prefetched. Jobs waiting for conversion hold no download or submission slots.
- Pending and dispatched jobs share a budget of one eighth of available memory at startup, capped at 1 GiB. If memory readings are unavailable, the budget is 128 MiB. The estimate includes job structures, identifiers, and input strings such as Base64, inline HTML, and PDF data URLs. Actual process memory may exceed this estimate.
- WebSocket requests exceeding this budget receive `QUEUE_FULL`. The entire request is rejected and its IDs can be reused. Split oversized batches or switch large inline payloads to file URLs. Remote polling rolls back deduplication records for rejected jobs so the server can send them again.
- `get_print_queue` lists pending and dispatched jobs by `job_id`. Jobs leave the list on submission, failure, or uncertain submission.
- `submitted` / `success` means the job has been submitted to the system print queue. It does not mean that the printer has physically finished printing.
- Windows uses the bundled PDFium library and GDI.
- macOS and Linux use system CUPS command-line tools.

## Supported Inputs

The current version is designed for these input types:

- PDF
- PNG/JPEG images. Tasks may use `format: "image"`; the local service detects the actual file content.
- DOCX, XLSX and PPTX files are converted to a temporary PDF with the selected renderer before printing.
- Raw printer commands. Use `format: "raw"` and inline `data_base64`.

### Office Conversion

Office files are first identified from their OOXML container contents, then copied into a task-specific temporary directory with the correct extension.

**Compatibility change in 0.3.x** — `docx`, `xlsx` and `pptx` default to `renderer: "native"`. The built-in `office2pdf` converter shares the HTML renderer’s Chinese fonts and works without installed Office software. Complex layouts may differ. The Agent stops before printing if a formula lacks a cached result or the converter reports missing content. Set `renderer: "system"` per job for formula recalculation or the previous conversion path. The Agent never switches modes automatically.

Native mode disables Typst’s default fonts and loads Noto Sans SC Regular and Bold and Noto Serif SC Regular. Noto Sans SC is the last fallback. Native conversion checks for missing formula results and accepts cached empty strings. It does not recalculate formulas or verify the freshness of the cache. Font substitutions and partial layout changes produce warnings.

In `system` mode on macOS/Linux, LibreOffice runs headlessly with an isolated user profile, the highest macro-security level, and no trusted locations. Windows first uses Microsoft Word/Excel/PowerPoint COM, then WPS Writer/Spreadsheets/Presentation COM, and finally LibreOffice. Fallback occurs only when the executable or COM server is unavailable, ownership of a newly created process cannot be proven, or required automation security controls are unavailable. Document-open, password, conversion, timeout, and invalid-PDF failures do not fall back.

Windows COM conversion disables macro automation and external-link interaction. It closes only an instance proven to have been created by the current task through its PID, start time, and process name; an existing user process is neither reused nor closed. WPS is considered unavailable when independent ownership cannot be proven. A multi-component WPS installation can be tried when single-component mode continually reuses an existing process. Successful task logs identify the converter actually used.

Before releasing the Windows WPS capability, validate DOCX, XLSX, and PPTX on a real Windows system: conversion succeeds without a visible window, macros do not run, and an already-open user WPS session remains unaffected.

The Agent waits up to 120 seconds for conversion. Native jobs share a worker process and reuse its in-memory fonts. On timeout, the Agent terminates the worker and waits for it to exit. The next native job starts a new worker. PrintBridge verifies that the output exists, is non-empty, and begins with `%PDF-`, then removes temporary files. On Windows timeout, it confirms ownership using the process PID, start time, and process name, then terminates only the Office instance started for that task; existing user Office sessions remain untouched.

Raw mode can carry ESC/POS, TSPL, TSPL2, ZPL, EPL, PCL, PostScript, and similar device commands generated by the caller. PrintBridge only submits the bytes to the system print queue as-is. It does not parse these commands and does not generate labels, receipts, or RFID commands.

Raw tasks do not support `file_url`, `paper`, or `copies`. If the business workflow needs multiple raw outputs, generate multiple raw command payloads or send multiple jobs.

HTML mode supports `html` and `raw-html`: the local Agent downloads and renders the URL page for the former, and renders caller-provided HTML text for the latter. Both are converted to a temporary PDF before entering the normal PDF print flow.

## Development

Install dependencies:

```bash
pnpm install --frozen-lockfile
```

Start the Tauri development app:

```bash
pnpm --dir apps/desktop tauri dev
```

Tauri also starts the Vite development server:

```text
http://localhost:1420/
```

The local service listens on:

```text
0.0.0.0:17890
```

Web pages on the same machine usually connect through `127.0.0.1`. LAN devices can connect through the computer's LAN IP, such as `192.168.1.23`, when the IP allowlist permits it.

## Initial Configuration

After first launch, configure PrintBridge in the settings UI:

1. Select the default printer
2. Select or enter the default paper size
3. Add your business system Origin to the allowlist, for example `https://example.com`
4. If remote task polling is needed, enter the task URL in the Remote tab and enable it

The Origin must exactly match the browser WebSocket handshake `Origin`, including scheme, host, and port. Examples:

```text
http://localhost:5173
https://example.com
```

The allowlist validates the source page that opens the connection. It does not validate the domain of the file being printed.

## CLI Operations

PrintBridge provides a `print-bridge` CLI for inspecting and changing functional state without opening the GUI. Desktop and headless share the Clap parser in `crates/cli`. Commands that permit offline execution can run without an Agent; `OnlineOnly` operations such as status, in-memory logs, connection tests, and test printing require a running Agent.

```bash
print-bridge printer
print-bridge printer "Printer Name"
print-bridge printer set-default "Printer Name"

print-bridge paper
print-bridge paper set 60 40

print-bridge service
print-bridge service set-port 17521

print-bridge origin
print-bridge origin add "https://example.com"
print-bridge origin delete "https://example.com"
print-bridge ip
print-bridge ip add "192.168.1.0/24"
print-bridge ip delete "192.168.1.0/24"

print-bridge remote
print-bridge remote enable
print-bridge remote disable
print-bridge remote set-url "https://example.com/print-task"
print-bridge remote set-token "token"
print-bridge remote set-device-id "factory-pi-01"
print-bridge remote set-device-name "packing-station-01"
print-bridge remote set-interval 10
print-bridge remote set-max-retries 10
print-bridge remote generate-device-id

print-bridge task
print-bridge task "JOB-001"
print-bridge task clear
print-bridge status
print-bridge logs
print-bridge test-remote
print-bridge test-print
print-bridge doctor
print-bridge doctor --json

print-bridge config export ./printbridge-config.json --only service-port --only allowed-ips
print-bridge config import ./printbridge-config.json --preview
print-bridge config validate

# Desktop product only
print-bridge autostart enable
print-bridge app language en

# Available only in the Linux headless product
print-bridge serve
```

The CLI and GUI share the strongly typed `CommandService`; the GUI executes commands in process, while an external CLI calls a running Agent over local IPC. `serve` exists only in the Linux headless product.

`doctor` only checks local configuration, directory permissions, Agent/IPC state, the service port, printers, the browser, Office converters, remote configuration completeness, and the Headless systemd environment. It does not launch Office, contact the remote task server, submit prints, or change configuration. System Office checks are split into `office.docx`, `office.xlsx`, and `office.pptx`; each shows the candidate order and the first passively detected converter. Actual COM activation, process ownership, and conversion capability are verified when a task runs. FAIL exits with 1; WARN-only reports exit with 0. Other stable exits are invalid input 2, Agent not running 3, permission denied 4, and conflict 5.

## Headless Linux deployment

`print-bridge serve` exists only in `print-bridge-server`. Installing the deb/rpm creates the `printbridge` system user and enables `print-bridge.service`; the desktop product rejects `serve`. GUI and headless packages conflict in both directions, upgrades preserve data, and only purge removes `/etc/print-bridge` and `/var/lib/print-bridge`.

The service uses `Type=notify`; config, state, and runtime directories are `/etc/print-bridge`, `/var/lib/print-bridge`, and `/run/print-bridge`. Diagnose with `systemctl status print-bridge`, `journalctl -u print-bridge`, or `print-bridge status`.

## Configuration Export and Import

The settings UI can export selected configuration fields to an encrypted JSON file and import configuration from such a file. The default export file name is:

```text
printbridge-config.json
```

The export dialog can include these fields, all selected by default:

- Local port
- Origin allowlist
- IP allowlist
- Heartbeat settings and a separate token selection
- Remote task switch
- Remote task URL
- Remote task Authorization Token
- Poll interval
- Report retry count

The CLI exports every field by default. Repeat `--only` to select `service-port`, `allowed-origins`, `allowed-ips`, `remote-enabled`, `remote-url`, `remote-token`, `remote-interval`, or `remote-max-retries`. Interactive passwords are hidden; automation uses `--password-file`, and no `--password` argument is provided that could expose a secret in the process list. Import always creates a diff preview and overwrites only fields present in the file; non-interactive import requires `--password-file --yes`.

Export requires a password. The password may be empty; an empty password still uses the same encryption flow. If Authorization Token is selected and the password is empty, the UI requires an additional confirmation.

Import requires selecting a file and entering the password used during export. The UI shows a preview before applying the import. Only fields contained in the file are overwritten; fields not present in the file keep their current values.

Use `--only heartbeat` for settings and add `--only heartbeat-token` to include its credential. Import preserves local identity. Changing a URL clears the previous credential unless a replacement is provided. For an unchanged task URL, missing, null or blank task tokens keep the current token. For an unchanged separate heartbeat URL, omission preserves the token and explicit null or blank clears it.

The encrypted file is a JSON envelope. The internal config payload is encrypted with Argon2id v1.3 and AES-256-GCM:

```json
{
  "format": "printbridge-config-encrypted",
  "version": 1,
  "crypto": {
    "kdf": "argon2id13",
    "memory_kib": 19456,
    "iterations": 2,
    "parallelism": 1,
    "cipher": "aes-256-gcm",
    "tag_bytes": 16,
    "salt": "<base64>",
    "nonce": "<base64>"
  },
  "payload": "<base64(ciphertext || tag)>"
}
```

The decrypted payload has this format:

```json
{
  "format": "printbridge-config",
  "version": 1,
  "config": {
    "service": {
      "port": 17890
    }
  }
}
```

ERP systems or other tools that need to generate importable config files can refer to the PHP, Go, and Node implementations under `examples/config-transfer/`. The desktop project provides a shared verification command:

```bash
pnpm --dir apps/desktop verify:config-transfer-examples
```

## Local management and WebSocket

The network router exposes only `GET /ws`. Desktop settings, config transfer, logs, task history, and test printing all use `CommandService`: the GUI uses in-process Tauri adapters and external CLI clients use local IPC. No REST API is provided. Check runtime status with `print-bridge status`, systemd notify, or WebSocket ping/pong.

Configuration example:

```json
{
  "service": {
    "host": "127.0.0.1",
    "port": 17890
  },
  "security": {
    "allowed_origins": []
  },
  "printing": {
    "default_printer": null,
    "default_paper": null,
    "default_copies": 1
  },
  "limits": {
    "max_file_size_mb": 20,
    "max_batch_jobs": 20,
    "max_copies": 100,
    "download_timeout_seconds": 30
  },
  "app": {
    "autostart": false
  },
  "remote": {
    "enabled": false,
    "endpoint_url": null,
    "bearer_token": null,
    "device_id": null,
    "device_name": null,
    "poll_interval_seconds": 10,
    "max_report_retries": 10,
    "history_retention_days": 3
  }
}
```

`service.host` is a compatibility field and remains `127.0.0.1` when saved. The local service currently binds to all network interfaces.

## WebSocket API

Connection URL:

```text
ws://127.0.0.1:17890/ws
```

The local service validates `Origin` during the browser WebSocket handshake. Connections from non-allowlisted Origins are rejected.

### Heartbeat

Request:

```json
{
  "type": "ping",
  "time": 1780000000000
}
```

Response:

```json
{
  "type": "pong",
  "time": 1780000000000,
  "agent_status": "ready",
  "agent_version": "0.3.0"
}
```

`agent_version` identifies the running Agent. Older Agents may omit this field.

### Single Print Task

```json
{
  "type": "print",
  "request_id": "REQ-001",
  "job_id": "JOB-001",
  "format": "pdf",
  "printer_name": "Office Printer",
  "file_url": "https://example.com/label.pdf",
  "copies": 1,
  "paper": {
    "width_mm": 60,
    "height_mm": 40
  }
}
```

`printer_name` may be omitted. When omitted, PrintBridge uses the configured default printer. `paper` may also be omitted. When omitted, PrintBridge uses the configured default paper.

Office task:

```json
{
  "type": "print",
  "request_id": "REQ-OFFICE-001",
  "job_id": "JOB-OFFICE-001",
  "format": "docx",
  "renderer": "system",
  "file_url": "https://example.com/report.docx",
  "copies": 1,
  "paper": {
    "width_mm": 210,
    "height_mm": 297
  }
}
```

Office jobs accept an HTTP(S) `file_url` and an optional `renderer` (`native` by default or `system` as shown above). Data URLs and `wait_ms` are invalid. Conversion errors and timeouts set the job status to `failed`.

HTML URL task:

```json
{
  "type": "print",
  "request_id": "REQ-HTML-001",
  "job_id": "JOB-HTML-001",
  "format": "html",
  "file_url": "https://example.com/invoice/1",
  "renderer": "browser",
  "wait_ms": 1000,
  "copies": 1,
  "paper": {
    "width_mm": 210,
    "height_mm": 297
  }
}
```

Inline HTML task:

```json
{
  "type": "print",
  "request_id": "REQ-RAW-HTML-001",
  "job_id": "JOB-RAW-HTML-001",
  "format": "raw-html",
  "html": "<main><h1>Invoice</h1></main>",
  "copies": 1,
  "paper": {
    "width_mm": 210,
    "height_mm": 297
  }
}
```

`html` requires an HTTP(S) `file_url` and does not accept inline `html`. `raw-html` requires a non-empty `html` string without `file_url`. Both accept `paper` and `copies` and reject `data_base64`.

**Compatibility change in 0.3.x** — `html` (URL) and `raw-html` (inline) both default to `renderer: "native"`. Set `renderer: "browser"` on each job that needs JavaScript, external assets or Chromium layout. PDF, image and `raw` jobs reject `renderer`.

`native` uses turbo-html2pdf without browser fallback. For `html`, the Agent downloads the UTF-8 document subject to the download size and timeout limits. Use static HTML with inline CSS, PNG/JPEG/SVG data URLs or inline SVG graphics. Scripts and external resources are unsupported. CSS and pagination can differ from Chromium. The job paper takes precedence over `@page`, with zero page margins. Set `body { margin: 0 }` for edge-to-edge labels.

The native engine evaluates `print`, `screen` and `all` in `@media` and `<style media>` for print. Use `renderer: "browser"` for complex media conditions, SVG text or SVG images embedded inside other SVGs. Otherwise the job fails before submission. You can also convert SVG text to paths.

The native engine checks image sizes before decoding. It allows up to 16 million pixels per image and 32 million pixels per job. SVGs count at their rasterized dimensions. Repeated identical inline SVGs or identical image data URLs count once per job.

The Agent embeds Noto Sans SC Regular and Bold and Noto Serif SC Regular. Microsoft YaHei, SimHei, PingFang SC and sans-serif map to Noto Sans SC. SimSun and serif map to Noto Serif SC.

The SDK fields are `fileUrl`, `renderer` and `waitMs`. Both formats accept `wait_ms` from 0 to 30000 ms. `browser` waits after page load (default 1000 ms). `native` ignores the value.

### HTML Rendering Prerequisites and Timeout Boundary

Both engines check the document URL and each redirect. Only public addresses are allowed, except for an approved loopback URL such as `http://127.0.0.1:6688/label` with exactly the same scheme, host and port as the WebSocket Origin. Browser resource requests also pass through the filtering proxy.

| Platform | Browser renderer |
| --- | --- |
| Windows | Edge → Chrome → Chromium |
| macOS | Chrome → Chromium |
| Linux | Chrome → Chromium |

The desktop Agent and Linux headless server can start without a browser. Only `renderer: "browser"` jobs require an installed Chromium-family browser and fail with `RendererUnavailable` if none is available.

The proxy still safely blocks a rejected resource without `Referer` or `Origin`; however, it cannot reliably associate that request with the current HTML page. Task history may therefore omit `BlockedResource`, and the resulting PDF may omit that resource.

Browser rendering uses a single deadline. After timeout, the Agent skips subsequent browser stages and lets an in-progress synchronous call finish within its own time limit before cleanup. The browser process may take time to exit.

Raw task:

```json
{
  "type": "print",
  "request_id": "REQ-RAW-001",
  "job_id": "JOB-RAW-001",
  "format": "raw",
  "printer_name": "TSC TE244",
  "data_base64": "XlhB..."
}
```

Raw tasks do not support `file_url`, `paper`, or `copies`. Parameters such as paper size, gap, copies, text, barcode, and RFID for TSPL/TSPL2-style label commands must be encoded by the business system inside the raw command content.

### Batch Print Task

```json
{
  "type": "print_batch",
  "request_id": "REQ-002",
  "batch_id": "BATCH-001",
  "jobs": [
    {
      "job_id": "A-001",
      "format": "image",
      "file_url": "https://example.com/a.png",
      "copies": 1
    },
    {
      "job_id": "B-001",
      "format": "raw",
      "printer_name": "TSC TE244",
      "data_base64": "XlhB..."
    }
  ]
}
```

A batch can mix PDF, image, Office, and raw jobs. Batch and individual jobs follow the same scheduling rules. Jobs without an explicit printer use the default printer at dispatch time. Each printer handles one job at a time until submission or failure. Jobs for different printers can finish out of order. Match status events by `job_id`.

### Job Status

After a task is accepted, the local service returns or pushes `job_status`:

```json
{
  "type": "job_status",
  "request_id": "REQ-001",
  "job_id": "JOB-001",
  "status": "queued",
  "message": "queued"
}
```

Status values:

```text
queued
downloading
printing
submitted
completed
failed
unknown
cancelled
```

## Device Heartbeat

Enable **Remote → Device heartbeat** in Desktop. Upgrades leave it off. Verify that the recipient may receive workstation identity and internal device and queue names before enabling or testing. The Agent only POSTs to your configured HTTP(S) destination. Use HTTPS in production. No inbound listener, hosted service or command channel is added.

This fragment enables monitoring alone. To poll as well, set the task URL, optional task token and `remote.enabled: true`. The switches are independent. Disabling heartbeat preserves task GET, status, job_status and WebSocket ping/pong. A saved task endpoint can be inherited while polling is off.

```json
{
  "remote": {
    "enabled": false,
    "endpoint_url": null,
    "bearer_token": null,
    "device_id": "warehouse-01",
    "device_name": "packing-station-01",
    "heartbeat": {
      "enabled": true,
      "endpoint_url": "https://monitor.example.net/heartbeat",
      "bearer_token": "token-c",
      "interval_seconds": 30,
      "include_printers": true,
      "include_virtual_printers": false
    }
  }
}
```

| Heartbeat URL | Credential selection |
| --- | --- |
| Missing, null, empty or whitespace | Use the entire task URL including its query and the task token. Ignore leftover heartbeat credentials |
| Separate path such as `https://erp.example.com/print/heartbeat` | Only the heartbeat token, even when the explicit URL equals the task URL |
| Another service such as `https://monitor.example.net/heartbeat` | Only the heartbeat token. Omit Authorization entirely if blank |

**Use remote task endpoint** is checked by default. Uncheck it to enter a full URL. Changing destinations clears old credentials. Switching back revokes the separate token. Blank credentials on either channel omit authentication. If the task URL is missing, enter a separate heartbeat URL. Polling can stay disabled. Saving the first enabled configuration assigns a UUID to a blank ID. Custom IDs survive restarts and imports preserve local identity. A missing ID in a hand-edited file pauses heartbeat. Check with `doctor`.

### Headless commands

The first four commands configure and check monitoring. The remaining commands are independent alternatives. Retry only resumes a paused worker. Inheritance requires a saved task URL when monitoring is enabled.

```sh
print-bridge remote set-device-id warehouse-01
print-bridge heartbeat test --url https://monitor.example.net/heartbeat --token-file ./monitor.token
print-bridge heartbeat set --enabled true --interval 30 --printers true --virtual-printers false --url https://monitor.example.net/heartbeat --token-file ./monitor.token
print-bridge heartbeat status

print-bridge heartbeat retry
print-bridge heartbeat set --clear-token
print-bridge heartbeat set --inherit
print-bridge heartbeat set --enabled false
```

`set` saves the supplied fields together. Supplying `--url` without `--token-file` clears the separate token. Restrict access to credential and configuration files. `test` also accepts temporary overrides. It sends one POST with `X-PrintBridge-Test: true`, a separate session, sequence 0 and a temporary UUID if needed. It never saves, starts scheduling or updates production success time. Set an authorized device ID first if required. `test-remote` retains its task GET and POST.

### Wire format and inventory

Requests carry `Content-Type: application/json`, `X-PrintBridge-Device-Id`, optional `X-PrintBridge-Device-Name` (UTF-8 bytes) and optional `Authorization: Bearer …`. JSON preserves the optional Unicode name. Route shared POSTs by `event` and ignore unknown fields. The local test receiver captured this body. Simulated queue Label reports paper out, Slow timed out and neither has direct device evidence.

```json
{
  "device_id": "01a29820-0243-7783-9679-a7375a9269fe",
  "device_name": "仓库打印工作站",
  "event": "heartbeat",
  "event_id": "01a29820-0255-79a3-8ea2-1c9c205a6aed",
  "interval_seconds": 10,
  "occurred_at": "2026-12-21T10:22:45.820602Z",
  "printers": [
    {
      "device": {
        "observed_at": null,
        "reachability": "unknown",
        "reasons": [],
        "source": null,
        "stale": false,
        "state": "unknown"
      },
      "is_default": true,
      "is_virtual": null,
      "name": "Label",
      "printer_id": "6afcddc4-2b8f-c310-3ada-1af84cd112ad",
      "queue": {
        "accepting_jobs": true,
        "observed_at": "2026-12-21T10:22:44.319759Z",
        "queued_jobs": null,
        "reasons": [
          "paper_out"
        ],
        "source": "cups",
        "stale": false,
        "state": "unknown"
      }
    },
    {
      "device": {
        "observed_at": null,
        "reachability": "unknown",
        "reasons": [],
        "source": null,
        "stale": false,
        "state": "unknown"
      },
      "is_default": false,
      "is_virtual": null,
      "name": "Slow",
      "printer_id": "056d10c7-1b62-07b2-d6ed-4f83f32e2b45",
      "queue": {
        "accepting_jobs": null,
        "observed_at": null,
        "queued_jobs": null,
        "reasons": [],
        "source": null,
        "stale": false,
        "state": "unknown"
      }
    }
  ],
  "printers_included": true,
  "schema_version": 1,
  "seq": 1,
  "session_id": "01a29820-0255-79a3-8ea2-1c81fe239fcd",
  "snapshot_complete": true
}
```

- Missing settings default to disabled, null URL and token, a 30 second interval (10–3600), inventory included and known virtual queues filtered. With `printers_included: false`, omit `printers` and `snapshot_complete`. Preserve prior inventory.
- The Agent uses UUIDv7 for new device, event, session and attempt IDs. Existing IDs (including UUIDv4 and custom device IDs) stay intact. After automatic ID assignment, each task URL retains its own anonymous deduplication records and pending receipts. For example, switching from A to B, enabling heartbeats for the first time and returning to A still delivers A’s pending receipts. Manually changing the device ID selects a separate task history.
- If concurrent saves conflict, reload the configuration before editing again. An invalid heartbeat URL or interval in a manually edited file still allows disabling either channel and saving unrelated settings. Correct the settings before enabling, editing or testing heartbeats.
- Heartbeat `printer_id` uses the first 16 bytes of SHA-256 over the device ID, a zero byte and the local queue name (lowercase on Windows), formatted as a UUID. Reinstalling the same name keeps the ID. Renaming the queue or changing the device ID changes it. Detailed job events still use the queue name. Never merge across Agents by name or IP.
- `queue` describes the spooler. Unknown depth and acceptance are null. `device` uses only configured IPP / SNMP bindings. Reachability is reachable, unreachable or unknown. State is idle, processing, stopped or unknown. A reachable device can be stopped with paper_out. Enumeration cannot establish reachability. Reasons can include paper_jam, door_open, offline, paused and toner_low together. Evaluate each source using UTC `observed_at` and `stale`.
- Enumeration and observation each have a 1.5 second budget. The limit is 512 queues. Up to four short-lived processes query system queues in parallel. Cancellation or timeout stops unfinished queries. A slow device remains listed with unknown or null fields. Only successful full enumeration permits `snapshot_complete: true`, including an empty array. Merge only present entries on errors, stale inventory or truncation. Cached timestamps stay unchanged. Two consecutive complete omissions may mark a queue as no longer listed without implying power loss.

### Receiver rules

Store each printer sample’s expiry using the interval in effect when it arrived. A later Agent-only heartbeat with a longer interval cannot make a stale printer sample fresh again.

1. Authenticate the route, scope device_id to the credential and check the header. Return 204 for validated tests without updating activity or dispatching work. Deduplicate event_id and require increasing seq within session_id. Allow a reset on a new session and reject late events from retired sessions. Sharing an ID causes machines to overwrite each other. Avoid ordering by client time.
2. Start at unknown. Record last_seen_at using server receipt time for accepted new events. After `3 × clamp(interval_seconds, 10, 3600) + 10` seconds (100 by default), mark the Agent heartbeat timed out. Sleep, connectivity, authentication or exit can cause this. Retain history as stale and resume on a fresh event. Evaluate each printer source separately. Never infer fleet-wide device failure, conclude a job completed or reprint automatically from a snapshot.
3. Any 2xx acknowledges receipt. Prefer 204. The body is discarded. Requests time out after five seconds. Network errors and 5xx back off by 2, 4 and 8 intervals up to one hour. 429 respects bounded Retry-After. Redirects are blocked. 3xx, 401, 403 and 404 pause only heartbeat until correction or explicit retry. Only fresh snapshots are sent, without replay or fallback credentials.

[Two local ports and PHP SQLite presence example](../examples/remote-task/README.md)

## Remote Task Polling

Remote task polling is for deployments where the business server owns the print task queue, and PrintBridge only polls and prints from the user's local machine.

When enabled, PrintBridge uses the same `remote.endpoint_url` for two requests:

```text
GET  {endpoint_url}  fetch tasks
POST {endpoint_url}  report task status
```

If `bearer_token` is configured, requests include:

```text
Authorization: Bearer <bearer_token>
```

If device identity fields are configured, requests also include:

```text
X-PrintBridge-Device-Id: <device_id>
X-PrintBridge-Device-Name: <device_name>
```

`device_name` is optional. Saving with either worker enabled generates a missing `device_id`. Legacy task requests only include available identity fields.

### Fetching Tasks

The `GET` response may be empty, `null`, a single task object, or an array of task objects. Single task example:

```json
{
  "type": "print",
  "request_id": "REQ-001",
  "job_id": "JOB-001",
  "format": "pdf",
  "file_url": "https://example.com/label.pdf",
  "copies": 1
}
```

Raw task example:

```json
{
  "type": "print",
  "request_id": "REQ-RAW-001",
  "job_id": "JOB-RAW-001",
  "format": "raw",
  "printer_name": "TSC TE244",
  "data_base64": "XlhB..."
}
```

Batch task example:

```json
{
  "type": "print_batch",
  "request_id": "REQ-002",
  "batch_id": "BATCH-001",
  "jobs": [
    {
      "job_id": "A-001",
      "format": "image",
      "file_url": "https://example.com/a.png",
      "copies": 1
    },
    {
      "job_id": "B-001",
      "format": "image",
      "file_url": "https://example.com/b.jpg",
      "copies": 2
    }
  ]
}
```

Remote tasks use the same print fields as WebSocket tasks. The Agent deduplicates by API address, Agent ID and `job_id`. Different services may reuse an ID. Older jobs with an unknown destination remain protected against reprinting. Their pending reports stay on hold until the original destination can be verified.

### Status Reporting

PrintBridge reports only three statuses to the remote server:

```text
accepted
success
failed
```

Local queue statuses are mapped as follows:

```text
queued    -> accepted
submitted -> success
failed    -> failed
cancelled -> failed
```

`downloading`, `printing`, `completed`, and `unknown` remain local-only statuses for logs, task history, and WebSocket status events. They are not reported to the remote server.

Status report body example:

```json
{
  "event": "status",
  "event_id": "019f36de-d100-74c1-9e8e-1f0a60f5c813",
  "request_id": "REQ-001",
  "job_id": "JOB-001",
  "status": "success",
  "message": "submitted to system print queue",
  "occurred_at": "2026-07-06T10:00:00Z",
  "device_id": "f77160d2-fa59-4ddb-93d9-205cd2dec3ac",
  "device_name": "packing-station-01"
}
```

`event_id` is generated locally by PrintBridge as UUID v7 and persisted in SQLite. Remote servers can use it as an idempotency key.

PrintBridge treats only HTTP `2xx` responses as successful reports. Network errors or non-`2xx` responses are retried according to `max_report_retries`, defaulting to 10 retries. `401`, `403`, and `404` are treated as configuration errors. Remote polling and status reporting are paused until the user updates the configuration.

When saving remote config or clicking "test connection", PrintBridge tests both `GET` and `POST` against the same URL. Test requests include:

```text
X-PrintBridge-Test: true
```

## Verification

Frontend checks:

```bash
pnpm --dir apps/desktop typecheck
pnpm --dir apps/desktop lint
pnpm --dir apps/desktop build
```

Rust checks:

```bash
cargo fmt --all -- --check
cargo check --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Some Rust tests bind local TCP ports. If a sandbox or security tool blocks local networking, rerun the test from a normal terminal before treating it as a code failure.

## Platform Notes

On Windows, the desktop Agent starts a worker that loads the bundled `pdfium.dll`, configures paper, orientation and copies for each job, and submits it through GDI. The worker rejects unsupported orientations before submission. The installer includes `pdfium-licenses.zip`. See [third-party notices](../THIRD_PARTY_NOTICES.md) for the build and checksums.

On Windows, PDFium draws directly to the printer device context (HDC) by default. If a printer produces garbled text, missing content or blank pages, open **Settings → Print compatibility mode**, select the printer, check **Print PDF as image** and save. The setting is stored by Windows print queue name and leaves the default printer unchanged. PDF jobs, converted documents and calibration pages use the setting for their target printer. Image mode renders in bands at printer resolution and may take longer and use more memory. Clear the checkbox and save to restore HDC. RAW printing is unaffected.

macOS and Linux printing depends on system CUPS command-line tools: `lpstat`, `lpoptions`, and `lp`. PrintBridge does not install CUPS or printer drivers automatically. If these commands are missing, the CLI and Agent return a clear error telling the user to install or enable CUPS first.

## Job tracking and device status

Store submission receipts separately from completion evidence. Paper outages, timeouts, lost receipts, restarts and failed callbacks never cause an automatic reprint. After reloading paper, follow the same `attempt_id`. Check the queue and physical output before manually resubmitting.

### Setup

System job tracking is on by default (`printing.track_jobs`). Detailed remote reports are off by default (`printing.report_job_status`). Save these switches in the desktop printer and remote settings. Select a task in history for its system ID, evidence source, timestamps and reported progress. Counts can be unknown. Page counts and copies cannot establish physical sheet counts.

Under **Printer status and direct connection**, choose an installed queue, enter the endpoint, test and save. Local bindings take effect immediately. Refresh queries only the system queue until you bind a device. Direct probes run on demand, even without an active job. Headless uses local IPC for the same operations. Start the Agent before issuing device commands.

```sh
print-bridge monitor tracking --enabled true --report false
print-bridge monitor inspect "Label-A"
print-bridge monitor bind "Label-A" ipps://printer.local:631/ipp/print --test
print-bridge monitor bind "Label-A" ipps://printer.local:631/ipp/print
print-bridge monitor status "Label-A"
print-bridge monitor events 01a29781-d8d8-7f67-bcfa-055dc4ef1e87
print-bridge monitor disable "Label-A"
```

- Use `ipp://host:631/ipp/print` or the device's actual IPP path. IPPS validates certificates. Basic authentication requires IPPS and accepts `--username USER --secret-file /private/password`.
- For SNMP v2c use `print-bridge monitor bind "Label-A" snmp://printer.local:161 --secret-file /private/community`. Supply an explicit read-only community. SNMP v2c transmits it in clear text, so use a trusted network. Queries read HR Printer status, error bits and Printer-MIB alerts. No SET operation is issued. The warning `alerts_incomplete:warning` indicates that a query limit was reached or alert fields were missing.
- Bindings and credentials stay in the private local file `printer-links.json` beside the configuration. Protect the directory and service account. This file contains plaintext credentials and is excluded from config transfers. Disable removes the queue binding. Test does not persist it. Web clients and remote jobs cannot configure probes. No probing bytes are written to RAW, USB or port 9100.
- `system` and `device` are separate snapshots. Agent availability, queue acceptance, device reachability and physical state are independent. Timeouts mean unreachable for that sample. Authentication and TLS errors cannot establish power state. Equal endpoints and credentials share a short cache, normally five seconds on success and fifteen seconds after errors. Stale values retain the original timestamp. Device alerts such as `paper_out:error` or `media_low:warning` do not change job state.

### Evidence and limits

| Source | Evidence | Limits |
| --- | --- | --- |
| Windows PDFium HDC, Bitmap and RAW | Change notifications and GetJobW with a matching spool token. PRINTED can confirm spooler completion | COMPLETE means data was sent. Deletion, error and an idle queue cannot prove completion |
| macOS and Linux CUPS | lp queue and ID, IPP job attributes from the scheduler selected by libcups | An abnormal exit after `lp` starts without a reliable receipt means `uncertain`. Stop attribution if history or identity is unavailable. queued-in-device means downstream handoff |
| Direct IPP, IPPS or SNMP v2c | Device state only | Current drivers expose no trustworthy mapping to device jobs. `device_job_confirmation=false`. Never infer from matching numbers, titles, times or counts |

`submission` is pending, submitted, rejected or uncertain. A successful Windows end receipt or successful lp exit confirms submission. If a receipt is lost, observation can continue with a trustworthy ID. `tracking` is active, unsupported or stopped. Normal polling runs every two seconds for up to 30 minutes. Repeated loss or timeout produces unknown while preserving the receipt. Recovery verifies the queue, system ID and random submission token and never resubmits a document. Missing legacy fields remain unknown. `submitted_at`, `tracking_ended_at` and `completed_at` represent distinct times.

### Integration

Send `{"type":"subscribe_job_tracking","request_id":"sub-1","enabled":true}` and wait for `job_tracking_subscription` before printing over WebSocket. Only jobs accepted on that connection generate `type=job_tracking`. Replace the callback's `event` field with that type and expect a null local `device_id`. Send false to unsubscribe. Legacy `job_status`, ping/pong and submission semantics remain unchanged. The separate JS SDK can add opt-in subscription, typed events and sequence deduplication later.

Remote GET polling and legacy POST `event=status` retain accepted, success and failed. Success means submitted. An uncertain receipt leaves the last known legacy status in place. Reconcile by job ID against local history and the queue before any manual reprint. Enable `print-bridge monitor tracking --report true` for additional authenticated POSTs to the configured API. Only remotely fetched jobs qualify. Local jobs, calibration pages and printer samples are excluded.

```json
{
  "event": "job_status",
  "schema_version": 1,
  "event_id": "01a29781-dcc0-7de3-820d-b2249ab86103",
  "device_id": "agent-01",
  "printer_id": "Label-A",
  "request_id": "req-15",
  "batch_id": null,
  "job_id": "order-1024",
  "attempt_id": "882abb11-da7d-4f67-bcfa-055dc4ef1e87",
  "seq": 6,
  "system_job_id": "72",
  "backend": "windows-pdfium",
  "submission": "submitted",
  "status": "blocked",
  "confirmation": "spooler",
  "source": "windows_spooler",
  "tracking": "active",
  "stale": false,
  "reasons": [
    "paper_out"
  ],
  "total_pages": 3,
  "printed_pages": null,
  "outcome": null,
  "observed_at": "2026-12-21T07:30:00Z",
  "occurred_at": "2026-12-21T07:30:00Z",
  "submitted_at": "2026-12-21T07:29:58Z",
  "tracking_ended_at": null,
  "completed_at": null
}
```

- A normal sequence is queued → preparing → submitted → printing → completed. A system ID may trigger another preparing event. Fast jobs may skip intermediate states.
- Paper recovery can follow printing → blocked (paper_out) → printing → blocked → printing → completed. Each block requires job-level evidence.
- A lost receipt can produce preparing → unknown (uncertain). Later spooler evidence can change status to completed while submission remains uncertain. An outcome of warnings or errors can indicate partial output. Completion cannot guarantee correct physical output.

`device_id` identifies the Agent. `printer_id` is the local queue name. Each batch child gets its own attempt ID. Store each event_id once and update the current state only for a higher seq within the same attempt_id. Return 2xx for duplicate or older events. The independent persistent delivery queue reuses IDs until the configured retry limit. Pending records stay bound to their original API address and Agent ID. Clearing history hides active jobs and removes local observations. Tracking, WebSocket updates and pending deliveries continue. Temporary checkpoints are removed when tracking ends. See the [remote task examples](../examples/remote-task/README.md).
