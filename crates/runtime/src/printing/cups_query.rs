//! Query the same libcups scheduler as lp (client.conf, CUPS_SERVER, Unix sockets and TLS).
use libloading::Library;
use print_bridge_core::tracking::*;
use std::{
    ffi::{c_char, c_void, CStr, CString},
    ptr,
};

type Ptr = *mut c_void;
type Attr = unsafe extern "C" fn(Ptr, *const c_char, i32) -> Ptr;

struct Response {
    _library: Library,
    raw: Ptr,
    delete: unsafe extern "C" fn(Ptr),
    find: Attr,
    integer: unsafe extern "C" fn(Ptr, i32) -> i32,
    boolean: unsafe extern "C" fn(Ptr, i32) -> i8,
    count: unsafe extern "C" fn(Ptr) -> i32,
    string: unsafe extern "C" fn(Ptr, i32, *mut *const c_char) -> *const c_char,
}
impl Drop for Response {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { (self.delete)(self.raw) }
        }
    }
}
impl Response {
    /// Use CUPS_HTTP_DEFAULT; never fall back to the physical printer's IPP endpoint.
    fn fetch(uri: &str, job: bool) -> Result<Self, Probe> {
        let uri = CString::new(uri).map_err(|_| Probe::Unavailable)?;
        #[cfg(target_os = "macos")]
        let path = "/usr/lib/libcups.2.dylib";
        #[cfg(not(target_os = "macos"))]
        let path = "libcups.so.2";
        // Resolve all ABI symbols before allocating a request. cupsDoRequest takes ownership.
        unsafe {
            let lib = Library::new(path).map_err(|_| Probe::Unsupported)?;
            macro_rules! sym {
                ($n:literal) => {
                    *lib.get($n).map_err(|_| Probe::Unsupported)?
                };
            }
            let new: unsafe extern "C" fn(i32) -> Ptr = sym!(b"ippNewRequest");
            let add: unsafe extern "C" fn(
                Ptr,
                i32,
                i32,
                *const c_char,
                *const c_char,
                *const c_char,
            ) -> Ptr = sym!(b"ippAddString");
            let send: unsafe extern "C" fn(Ptr, Ptr, *const c_char) -> Ptr = sym!(b"cupsDoRequest");
            let status: unsafe extern "C" fn(Ptr) -> i32 = sym!(b"ippGetStatusCode");
            let mut r = Self {
                raw: ptr::null_mut(),
                find: sym!(b"ippFindAttribute"),
                integer: sym!(b"ippGetInteger"),
                boolean: sym!(b"ippGetBoolean"),
                count: sym!(b"ippGetCount"),
                string: sym!(b"ippGetString"),
                delete: sym!(b"ippDelete"),
                _library: lib,
            };
            let request = new(if job { 9 } else { 11 });
            if request.is_null() {
                return Err(Probe::Unavailable);
            }
            let key = if job { c"job-uri" } else { c"printer-uri" };
            if add(request, 1, 0x45, key.as_ptr(), ptr::null(), uri.as_ptr()).is_null() {
                (r.delete)(request);
                return Err(Probe::Unavailable);
            }
            r.raw = send(ptr::null_mut(), request, c"/".as_ptr());
            if r.raw.is_null() {
                return Err(Probe::Unavailable);
            }
            match status(r.raw) {
                0..=0xff => Ok(r),
                0x406 | 0x407 => Err(Probe::Missing),
                0x501 => Err(Probe::Unsupported),
                _ => Err(Probe::Unavailable),
            }
        }
    }
    /// Read a typed IPP integer or enum without inventing zero for missing data.
    fn num(&self, name: &CStr, tag: i32) -> Option<u32> {
        unsafe {
            let p = (self.find)(self.raw, name.as_ptr(), tag);
            if p.is_null() {
                return None;
            }
            u32::try_from((self.integer)(p, 0)).ok()
        }
    }
    /// Copy the bounded values before dropping the owning response.
    fn strings(&self, name: &CStr, tag: i32) -> Vec<String> {
        unsafe {
            let p = (self.find)(self.raw, name.as_ptr(), tag);
            if p.is_null() {
                return vec![];
            }
            (0..(self.count)(p).min(64))
                .filter_map(|i| {
                    let v = (self.string)(p, i, ptr::null_mut());
                    if v.is_null() {
                        None
                    } else {
                        CStr::from_ptr(v).to_str().ok().map(str::to_owned)
                    }
                })
                .collect()
        }
    }
}

/// An ID from lp includes its queue, which may itself contain hyphens.
pub(super) fn job(queue: &str, id: &str, attempt: &str) -> Probe {
    let Some((prefix, suffix)) = id.rsplit_once('-') else {
        return Probe::IdentityMismatch;
    };
    let Ok(number) = suffix.parse::<u32>() else {
        return Probe::IdentityMismatch;
    };
    if !queue.eq_ignore_ascii_case(prefix) || number == 0 {
        return Probe::IdentityMismatch;
    }
    let r = match Response::fetch(&format!("ipp://localhost/jobs/{number}"), true) {
        Ok(r) => r,
        Err(p) => return p,
    };
    let printer = r.strings(c"job-printer-uri", 0x45);
    if r.num(c"job-id", 0x21) != Some(number)
        || r.strings(c"job-name", 0x42) != [format!("PrintBridge-{attempt}")]
        || !printer
            .first()
            .and_then(|v| v.rsplit('/').next())
            .is_some_and(|v| v.eq_ignore_ascii_case(queue))
    {
        return Probe::IdentityMismatch;
    }
    let Some(state) = r.num(c"job-state", 0x23) else {
        return Probe::Unavailable;
    };
    let mut probe = interpret(state, &r.strings(c"job-state-reasons", 0x44));
    if let Probe::Observed(o) = &mut probe {
        o.total_pages = r.num(c"job-impressions", 0x21).filter(|n| *n > 0);
        o.printed_pages = r.num(c"job-impressions-completed", 0x21);
    }
    probe
}

/// Preserve downstream hand-off and warning/error outcomes independently of the IPP state.
fn interpret(state: u32, reasons: &[String]) -> Probe {
    let has = |name: &str| reasons.iter().any(|r| r == name);
    let mut o = Observation::new(
        match state {
            3..=6 | 9 if has("queued-in-device") => Progress::Submitted,
            3 => Progress::Queued,
            4 | 6 => Progress::Blocked,
            5 => Progress::Printing,
            7 => Progress::Cancelled,
            8 => Progress::Failed,
            9 => Progress::Completed,
            _ => return Probe::Unavailable,
        },
        Source::Cups,
    );
    for r in reasons {
        if r == "none" || r.len() > 96 || !r.bytes().all(|b| b.is_ascii_lowercase() || b == b'-') {
            continue;
        }
        o.reasons.push(match r.as_str() {
            "media-empty" => "paper_out".into(),
            "media-jam" => "paper_jam".into(),
            "job-hold-until-specified" | "job-held-for-review" => "paused".into(),
            _ => r.replace('-', "_"),
        });
    }
    if state == 9 && o.status == Progress::Completed {
        o.outcome = Some(
            if has("job-completed-with-errors") {
                "errors"
            } else if has("job-completed-with-warnings") {
                "warnings"
            } else {
                "success"
            }
            .into(),
        );
    }
    Probe::Observed(o)
}

/// Query the scheduler independently of the optional device link.
pub(crate) fn queue_snapshot(queue: &str) -> PrinterSnapshot {
    let mut s = crate::devices::snapshot(queue, Source::Cups);
    let mut uri = url::Url::parse("ipp://localhost/printers/").unwrap();
    uri.path_segments_mut().unwrap().pop_if_empty().push(queue);
    let Ok(r) = Response::fetch(uri.as_str(), false) else {
        s.error = Some("queue_unavailable".into());
        return s;
    };
    s.queued_jobs = r.num(c"queued-job-count", 0x21);
    s.state = crate::devices::ipp_state(r.num(c"printer-state", 0x23));
    s.reasons = crate::devices::ipp_reasons(r.strings(c"printer-state-reasons", 0x44));
    unsafe {
        let p = (r.find)(r.raw, c"printer-is-accepting-jobs".as_ptr(), 0x22);
        if !p.is_null() {
            s.accepting_jobs = Some((r.boolean)(p, 0) != 0);
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cups_never_promotes_handoff_or_deleted_history() {
        for (n, reason, status) in [
            (3, "none", Progress::Queued),
            (4, "none", Progress::Blocked),
            (5, "none", Progress::Printing),
            (6, "media-empty", Progress::Blocked),
            (7, "none", Progress::Cancelled),
            (8, "none", Progress::Failed),
            (9, "none", Progress::Completed),
            (9, "queued-in-device", Progress::Submitted),
        ] {
            assert!(matches!(interpret(n,&[reason.into()]),Probe::Observed(o) if o.status==status));
        }
        for outcome in ["warnings", "errors"] {
            assert!(
                matches!(interpret(9,&[format!("job-completed-with-{outcome}")]),Probe::Observed(o) if o.outcome.as_deref()==Some(outcome))
            );
        }
        assert!(matches!(
            job("label-a", "label-b-42", "x"),
            Probe::IdentityMismatch
        ));
    }

    /// Use an isolated process because libcups caches settings and reads CUPS_SERVER.
    #[tokio::test]
    #[ignore = "requires installed libcups, uses a loopback-only fake scheduler"]
    async fn scheduler_honors_server_and_random_token() {
        const TEST_CHILD: &str = "PRINTBRIDGE_MOCK_SCHEDULER_CHILD";
        if std::env::var_os(TEST_CHILD).is_some() {
            assert!(
                matches!(job("label-a","label-a-72","test-attempt"),Probe::Observed(o) if o.status==Progress::Completed)
            );
            assert!(matches!(
                job("label-a", "label-a-72", "other-attempt"),
                Probe::IdentityMismatch
            ));
            return;
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().fallback(axum::routing::post(
            |body: axum::body::Bytes| async move {
                assert_eq!(&body[2..4], &[0, 9]);
                let mut data = vec![1, 1, 0, 0];
                data.extend_from_slice(&body[4..8]);
                data.push(1);
                for (tag, key, value) in [
                    (0x47, "attributes-charset", &b"utf-8"[..]),
                    (0x48, "attributes-natural-language", b"en"),
                    (0x21, "job-id", &[0, 0, 0, 72]),
                    (0x45, "job-printer-uri", b"ipp://localhost/printers/label-a"),
                    (0x42, "job-name", b"PrintBridge-test-attempt"),
                    (0x23, "job-state", &[0, 0, 0, 9]),
                ] {
                    if key == "job-id" {
                        data.push(2);
                    }
                    data.push(tag);
                    for field in [key.as_bytes(), value] {
                        data.extend_from_slice(&(field.len() as u16).to_be_bytes());
                        data.extend_from_slice(field);
                    }
                }
                data.push(3);
                ([("Content-Type", "application/ipp")], data)
            },
        ));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(12),
            tokio::process::Command::new(std::env::current_exe().unwrap())
                .kill_on_drop(true)
                .env("CUPS_SERVER", addr.to_string())
                .env(TEST_CHILD, "1")
                .args(["--ignored", "scheduler_honors_server_and_random_token"])
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        task.abort();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
}
