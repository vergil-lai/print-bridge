use super::{buffer_read_result, open_installed_printer, printer_info, read_buffer};
use crate::printing::spool;
use print_bridge_core::tracking::*;
use std::{
    ptr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch, Semaphore};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::{
    Foundation::{
        GetLastError, ERROR_INVALID_PARAMETER, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    },
    Graphics::Printing::*,
    System::Threading::WaitForSingleObject,
};

/// Validate the embedded wide-string offset before reading driver output.
fn field(buf: &[u64], p: *const u16) -> Option<String> {
    let offset = (p as usize).checked_sub(buf.as_ptr() as usize)?;
    if !offset.is_multiple_of(2) {
        return None;
    }
    let words = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u16>(), buf.len() * 4) };
    let tail = words.get(offset / 2..)?;
    let end = tail.iter().position(|v| *v == 0)?;
    String::from_utf16(&tail[..end]).ok()
}

/// Never infer identity from the numerical job ID alone.
fn get(printer: PRINTER_HANDLE, id: u32, token: &str) -> Probe {
    let mut missing = false;
    let result = read_buffer("GetJobW", |b| {
        let mut needed = 0;
        let p = if b.is_empty() {
            ptr::null_mut()
        } else {
            b.as_mut_ptr().cast()
        };
        let ok = unsafe {
            GetJobW(
                printer,
                id,
                2,
                p,
                std::mem::size_of_val(b) as u32,
                &mut needed,
            )
        };
        missing = ok == 0 && unsafe { GetLastError() } == ERROR_INVALID_PARAMETER;
        buffer_read_result(ok, needed, 1)
    });
    let Ok((b, _)) = result else {
        return if missing {
            Probe::Missing
        } else {
            Probe::Unavailable
        };
    };
    if b.len() * 8 < std::mem::size_of::<JOB_INFO_2W>() {
        return Probe::Unavailable;
    }
    let info = unsafe { &*b.as_ptr().cast::<JOB_INFO_2W>() };
    if info.JobId != id || field(&b, info.pDocument).as_deref() != Some(token) {
        return Probe::IdentityMismatch;
    }
    spool::job(
        info.Status,
        info.TotalPages,
        info.PagesPrinted,
        field(&b, info.pStatus).as_deref(),
    )
}

/// Finite polling fallback and restart verification.
pub(crate) fn query(queue: &str, id: &str, attempt: &str) -> Probe {
    let Ok(id) = id.parse::<u32>() else {
        return Probe::IdentityMismatch;
    };
    let Ok((p, _)) = open_installed_printer(queue) else {
        return Probe::Unavailable;
    };
    get(p.0, id, &format!("PrintBridge {attempt}"))
}

/// Printer flags describe the queue, never all its jobs.
pub(crate) fn queue_snapshot(queue: &str) -> PrinterSnapshot {
    let mut snap = crate::devices::snapshot(queue, Source::WindowsSpooler);
    let Ok((p, _)) = open_installed_printer(queue) else {
        snap.error = Some("queue_unavailable".into());
        return snap;
    };
    let Ok(buf) = printer_info(p.0, 2) else {
        snap.error = Some("query_failed".into());
        return snap;
    };
    if buf.len() * 8 < std::mem::size_of::<PRINTER_INFO_2W>() {
        return snap;
    }
    let info = unsafe { &*buf.as_ptr().cast::<PRINTER_INFO_2W>() };
    snap.queued_jobs = Some(info.cJobs);
    for (flag, name) in [
        (PRINTER_STATUS_PAUSED, "paused"),
        (PRINTER_STATUS_PAPER_OUT, "paper_out"),
        (PRINTER_STATUS_PAPER_JAM, "paper_jam"),
        (PRINTER_STATUS_OFFLINE, "offline"),
        (PRINTER_STATUS_PAPER_PROBLEM, "media_needed"),
        (PRINTER_STATUS_DOOR_OPEN, "cover_open"),
        (PRINTER_STATUS_TONER_LOW, "toner_low"),
        (PRINTER_STATUS_NO_TONER, "toner_empty"),
        (PRINTER_STATUS_USER_INTERVENTION, "user_intervention"),
    ] {
        if info.Status & flag != 0 {
            snap.reasons.push(name.into());
        }
    }
    if info.Status & PRINTER_STATUS_PENDING_DELETION != 0 {
        snap.accepting_jobs = Some(false)
    }
    if info.Status & PRINTER_STATUS_PRINTING != 0 {
        snap.state = DeviceState::Processing;
    } else if info.Status & (PRINTER_STATUS_PAUSED | PRINTER_STATUS_OFFLINE) != 0 {
        snap.state = DeviceState::Stopped;
    }
    snap
}

struct Notification(HANDLE);
impl Drop for Notification {
    fn drop(&mut self) {
        unsafe { FindClosePrinterChangeNotification(self.0) };
    }
}

/// Buffer only notifications bearing this attempt's random spool token. GetJob refreshes lost changes.
pub(crate) fn early_watch(
    event: &JobEvent,
    limits: Arc<Semaphore>,
    stop: CancellationToken,
) -> Option<crate::tracking::Early> {
    let permit = limits.try_acquire_owned().ok()?;
    let queue = event.printer_id.clone();
    let token = format!("PrintBridge {}", event.attempt_id);
    let (send, recv) = mpsc::channel(16);
    let (started, rx) = watch::channel::<Option<String>>(None);
    std::thread::Builder::new()
        .spawn(move || {
            let _permit = permit;
            let Ok((p, _)) = open_installed_printer(&queue) else {
                return;
            };
            let mut fields = [
                JOB_NOTIFY_FIELD_DOCUMENT as u16,
                JOB_NOTIFY_FIELD_STATUS as u16,
            ];
            let mut ty = PRINTER_NOTIFY_OPTIONS_TYPE {
                Type: JOB_NOTIFY_TYPE as u16,
                Count: 2,
                pFields: fields.as_mut_ptr(),
                ..Default::default()
            };
            let mut opts = PRINTER_NOTIFY_OPTIONS {
                Version: 2,
                Flags: 0,
                Count: 1,
                pTypes: &mut ty,
            };
            let h = unsafe {
                FindFirstPrinterChangeNotification(
                    p.0,
                    PRINTER_CHANGE_JOB,
                    0,
                    ptr::from_ref(&opts).cast(),
                )
            };
            if h == INVALID_HANDLE_VALUE || h.is_null() {
                return;
            }
            let _notification = Notification(h);
            let deadline = Instant::now() + Duration::from_secs(305);
            let mut matched = None;
            let mut window = spool::ReceiptWindow::default();
            while !send.is_closed() && !stop.is_cancelled() && Instant::now() < deadline {
                let wait = unsafe { WaitForSingleObject(h, 250) };
                if wait == WAIT_OBJECT_0 {
                    for refresh in [false, true] {
                        opts.Flags = if refresh {
                            PRINTER_NOTIFY_OPTIONS_REFRESH
                        } else {
                            0
                        };
                        let mut info = ptr::null_mut();
                        let mut flags = 0;
                        let opt = if refresh {
                            ptr::from_ref(&opts).cast()
                        } else {
                            ptr::null()
                        };
                        if unsafe {
                            FindNextPrinterChangeNotification(h, &mut flags, opt, &mut info)
                        } == 0
                        {
                            return;
                        }
                        if info.is_null() {
                            break;
                        }
                        let info = info.cast::<PRINTER_NOTIFY_INFO>();
                        let lost = unsafe { (*info).Flags } & PRINTER_NOTIFY_INFO_DISCARDED != 0;
                        if lost {
                            matched = None;
                            window.pending.clear();
                        }
                        if !lost {
                            let rows = unsafe {
                                std::slice::from_raw_parts(
                                    ptr::addr_of!((*info).aData).cast::<PRINTER_NOTIFY_INFO_DATA>(),
                                    (*info).Count.min(4096) as usize,
                                )
                            };
                            // A refresh may put status before the document token for the same job.
                            for row in rows.iter().filter(|r| {
                                r.Type as u32 == JOB_NOTIFY_TYPE
                                    && r.Field as u32 == JOB_NOTIFY_FIELD_DOCUMENT
                            }) {
                                if matched == Some(row.Id) {
                                    matched = None;
                                }
                                let d = unsafe { row.NotifyData.Data };
                                if !d.pBuf.is_null()
                                    && d.pBuf.cast::<u16>().is_aligned()
                                    && d.cbBuf <= 512
                                    && d.cbBuf.is_multiple_of(2)
                                {
                                    let words = unsafe {
                                        std::slice::from_raw_parts(
                                            d.pBuf.cast::<u16>(),
                                            d.cbBuf as usize / 2,
                                        )
                                    };
                                    if words
                                        .strip_suffix(&[0])
                                        .unwrap_or(words)
                                        .iter()
                                        .copied()
                                        .eq(token.encode_utf16())
                                    {
                                        matched = Some(row.Id);
                                    }
                                }
                            }
                            for row in rows {
                                if row.Type as u32 == JOB_NOTIFY_TYPE
                                    && matched == Some(row.Id)
                                    && row.Field as u32 == JOB_NOTIFY_FIELD_STATUS
                                {
                                    if let Probe::Observed(o) =
                                        spool::job(unsafe { row.NotifyData.adwData[0] }, 0, 0, None)
                                    {
                                        window.collect(row.Id, o);
                                    }
                                }
                            }
                        }
                        unsafe { FreePrinterNotifyInfo(info) };
                        if !lost {
                            break;
                        }
                    }
                } else if wait != WAIT_TIMEOUT {
                    return;
                }
                let now = Instant::now();
                let Some(id) = window.received(&rx, now) else {
                    continue;
                };
                if window.expired(now) {
                    return;
                }
                while let Some((job, o)) = window.pending.pop_front() {
                    if job == id {
                        let done = o.terminal();
                        if send.try_send(Probe::Observed(o)).is_err() || done {
                            return;
                        }
                    }
                }
                if window.poll_due(now) {
                    let probe = get(p.0, id, &token);
                    let done = matches!(&probe,Probe::Observed(o) if o.terminal());
                    if send.try_send(probe).is_err() || done {
                        return;
                    }
                }
            }
        })
        .ok()?;
    Some((started, recv))
}
