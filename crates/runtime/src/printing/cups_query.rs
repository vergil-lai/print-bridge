//! Query the same libcups scheduler as lp (client.conf, CUPS_SERVER, Unix sockets and TLS).
use super::{Duplex, PaperInfo, PrintError, PrintResult};
use libloading::Library;
use print_bridge_core::tracking::*;
use std::{
    ffi::{c_char, c_void, CStr, CString},
    ptr,
};

type Ptr = *mut c_void;
type Attr = unsafe extern "C" fn(Ptr, *const c_char, i32) -> Ptr;

#[cfg(target_os = "macos")]
const LIBCUPS: &str = "/usr/lib/libcups.2.dylib";
#[cfg(not(target_os = "macos"))]
const LIBCUPS: &str = "libcups.so.2";

struct Response {
    library: Library,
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
        Self::request(uri, job, ptr::null_mut(), c"/", None)
    }

    /// Validate-Job 只校验参数，不传文档、不创建任务。
    fn request(
        uri: &str,
        job: bool,
        http: Ptr,
        resource: &CStr,
        validate: Option<(&CStr, &CStr)>,
    ) -> Result<Self, Probe> {
        let uri = CString::new(uri).map_err(|_| Probe::Unavailable)?;
        // Resolve all ABI symbols before allocating a request. cupsDoRequest takes ownership.
        unsafe {
            let lib = Library::new(LIBCUPS).map_err(|_| Probe::Unsupported)?;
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
            let boolean: unsafe extern "C" fn(Ptr, i32, *const c_char, i8) -> Ptr =
                sym!(b"ippAddBoolean");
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
                library: lib,
            };
            let send_once = || {
                let operation = match (job, validate) {
                    (_, Some(_)) => 4, // Validate-Job
                    (true, _) => 9,    // Get-Job-Attributes
                    (false, _) => 11,  // Get-Printer-Attributes
                };
                let request = new(operation);
                if request.is_null() {
                    return Err(Probe::Unavailable);
                }
                let text = |group, tag, key: &CStr, value: &CStr| {
                    !add(
                        request,
                        group,
                        tag,
                        key.as_ptr(),
                        ptr::null(),
                        value.as_ptr(),
                    )
                    .is_null()
                };
                let key = if job { c"job-uri" } else { c"printer-uri" };
                let valid = text(1, 0x45, key, &uri)
                    && validate.is_none_or(|(media, sides)| {
                        !boolean(request, 1, c"ipp-attribute-fidelity".as_ptr(), 1).is_null()
                            && text(2, 0x44, c"media", media)
                            && text(2, 0x44, c"sides", sides)
                    });
                if !valid {
                    (r.delete)(request);
                    return Err(Probe::Unavailable);
                }
                Ok(send(http, request, resource.as_ptr()))
            };
            r.raw = send_once()?;
            // 部分设备读完属性即关闭连接。只重试无响应的只读校验，不重试提交。
            if r.raw.is_null() && validate.is_some() && !http.is_null() {
                let reconnect: unsafe extern "C" fn(Ptr, i32, *mut i32) -> i32 = *r
                    .library
                    .get(b"httpReconnect2")
                    .map_err(|_| Probe::Unavailable)?;
                if reconnect(http, 1000, ptr::null_mut()) == 0 {
                    r.raw = send_once()?;
                }
            }
            if r.raw.is_null() {
                return Err(Probe::Unavailable);
            }
            match status(r.raw) {
                0 => Ok(r),
                1..=0xff if validate.is_none() => Ok(r),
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
    /// 保留 IPP 布尔属性缺失和明确为 false 的区别。
    fn flag(&self, name: &CStr) -> Option<bool> {
        unsafe {
            let attr = (self.find)(self.raw, name.as_ptr(), 0x22);
            (!attr.is_null()).then(|| (self.boolean)(attr, 0) != 0)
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

/// 用 libcups 的标准介质名同时校验和提交，避免把 A4 等纸张误当作自定义尺寸。
pub(super) fn media_keyword(paper: &PaperInfo) -> Option<String> {
    // pwg_media_t 的首个字段是以 NUL 结束的 PWG 关键字，归 libcups 所有。
    unsafe {
        let lib = Library::new(LIBCUPS).ok()?;
        let lookup: unsafe extern "C" fn(i32, i32) -> *const *const c_char =
            *lib.get(b"pwgMediaForSize").ok()?;
        let media = lookup(
            (paper.width_mm * 100.).round() as i32,
            (paper.height_mm * 100.).round() as i32,
        );
        if media.is_null() || (*media).is_null() {
            return None;
        }
        CStr::from_ptr(*media).to_str().ok().map(str::to_owned)
    }
}

/// 只接受队列和设备声明且未被 Validate-Job 替换的翻转方式。
fn confirmed_modes(
    response: &Response,
    uri: &str,
    http: Ptr,
    resource: &CStr,
    media: Option<&CStr>,
    legacy: bool,
) -> Option<Vec<Duplex>> {
    let supported = response.strings(c"sides-supported", 0x44);
    if supported.is_empty() && !legacy {
        return None;
    }
    let mut modes = Vec::new();
    let mut failed = false;
    for (mode, sides) in [
        (Duplex::LongEdge, c"two-sided-long-edge"),
        (Duplex::ShortEdge, c"two-sided-short-edge"),
    ] {
        if !supported.is_empty() && !supported.iter().any(|s| s.as_bytes() == sides.to_bytes()) {
            continue;
        }
        if let Some(media) = media {
            if Response::request(uri, false, http, resource, Some((media, sides))).is_err() {
                failed = true;
                continue;
            }
        }
        modes.push(mode);
    }
    (!failed || !modes.is_empty()).then_some(modes)
}

/// 仅向本机已配置的 CUPS 队列查询，不接受任务指定的设备地址。
fn queue_uri(queue: &str) -> url::Url {
    let mut uri = url::Url::parse("ipp://localhost/printers/").unwrap();
    uri.path_segments_mut().unwrap().pop_if_empty().push(queue);
    uri
}

/// 明确的单色设备不能靠队列生成的彩色默认值升级为彩色设备。
pub(super) fn color_modes(queue: &str) -> Vec<String> {
    let Ok(response) = Response::fetch(queue_uri(queue).as_str(), false) else {
        return Vec::new();
    };
    let mut modes = response.strings(c"print-color-mode-supported", 0x44);
    match response.flag(c"color-supported") {
        Some(false) => {
            modes.retain(|mode| mode != "color");
            if modes.is_empty() {
                modes.push("monochrome".into());
            }
        }
        Some(true) if modes.is_empty() => modes.push("color".into()),
        _ => {}
    }
    modes
}

/// 只向已安装队列的 IPP 设备查询。自动生成的 PPD 可能额外列出短边。
pub(super) fn duplex_modes(
    queue: &str,
    paper: Option<&PaperInfo>,
) -> PrintResult<Option<Vec<Duplex>>> {
    let uri = queue_uri(queue);
    let response = match Response::fetch(uri.as_str(), false) {
        Ok(r) => r,
        Err(Probe::Missing) => return Err(PrintError::PrinterNotFound(queue.into())),
        Err(_) => return Ok(None),
    };
    let devices = response.strings(c"device-uri", 0x45);
    let Some(device) = devices.first() else {
        return Ok(None);
    };
    let legacy = [
        "usb:",
        "socket:",
        "lpd:",
        "serial:",
        "parallel:",
        "smb:",
        "file:",
    ]
    .iter()
    .any(|prefix| device.starts_with(prefix));
    let media = paper
        .map(|p| CString::new(p.id.as_str()))
        .transpose()
        .map_err(|_| PrintError::DuplexNotSupported)?;
    let resource = CString::new(uri.path()).map_err(|_| PrintError::DuplexNotSupported)?;
    let Some(mut modes) = confirmed_modes(
        &response,
        uri.as_str(),
        ptr::null_mut(),
        &resource,
        media.as_deref(),
        legacy,
    ) else {
        return Ok(None);
    };
    if !legacy && !modes.is_empty() {
        let Some(actual) = device_modes(&response.library, queue, device, media.as_deref()) else {
            return Ok(None);
        };
        modes.retain(|mode| actual.contains(mode));
    }
    Ok(Some(modes))
}

/// cups_dest_t 的公开 C 布局，cupsConnectDest 可能会更新解析后的 device-uri。
#[repr(C)]
struct Destination {
    name: *mut c_char,
    instance: *mut c_char,
    is_default: i32,
    count: i32,
    options: Ptr,
}

/// 使用 libcups 解析已配置的 IPP / DNS-SD 目标，绝不使用任务传入的地址。
fn device_modes(
    lib: &Library,
    queue: &str,
    device: &str,
    media: Option<&CStr>,
) -> Option<Vec<Duplex>> {
    if !(device.starts_with("ipp://")
        || device.starts_with("ipps://")
        || (device.starts_with("dnssd://")
            && (device.contains("._ipp.") || device.contains("._ipps."))))
    {
        return None;
    }
    let queue = CString::new(queue).ok()?;
    unsafe {
        let get: unsafe extern "C" fn(Ptr, *const c_char, *const c_char) -> *mut Destination =
            *lib.get(b"cupsGetNamedDest").ok()?;
        let free: unsafe extern "C" fn(i32, *mut Destination) = *lib.get(b"cupsFreeDests").ok()?;
        let option: unsafe extern "C" fn(*const c_char, i32, Ptr) -> *const c_char =
            *lib.get(b"cupsGetOption").ok()?;
        let connect: unsafe extern "C" fn(
            *mut Destination,
            u32,
            i32,
            *mut i32,
            *mut c_char,
            usize,
            Ptr,
            Ptr,
        ) -> Ptr = *lib.get(b"cupsConnectDest").ok()?;
        let close: unsafe extern "C" fn(Ptr) = *lib.get(b"httpClose").ok()?;
        let dest = get(ptr::null_mut(), queue.as_ptr(), ptr::null());
        if dest.is_null() {
            return None;
        }
        let read_uri = || {
            let uri = option(c"device-uri".as_ptr(), (*dest).count, (*dest).options);
            if uri.is_null() {
                return None;
            }
            CStr::from_ptr(uri).to_str().ok().map(str::to_owned)
        };
        let mut path = [0; 1024];
        let http = if read_uri().as_deref() == Some(device) {
            // CUPS_DEST_FLAGS_DEVICE
            connect(
                dest,
                0x80,
                1000,
                ptr::null_mut(),
                path.as_mut_ptr(),
                path.len(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        } else {
            ptr::null_mut()
        };
        let uri = read_uri();
        free(1, dest);
        if http.is_null() {
            return None;
        }
        let result = uri.and_then(|uri| {
            let path = CStr::from_ptr(path.as_ptr());
            let r = Response::request(&uri, false, http, path, None).ok()?;
            confirmed_modes(&r, &uri, http, path, media, false)
        });
        close(http);
        result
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
    let Ok(r) = Response::fetch(queue_uri(queue).as_str(), false) else {
        s.error = Some("queue_unavailable".into());
        return s;
    };
    s.queued_jobs = r.num(c"queued-job-count", 0x21);
    s.state = crate::devices::ipp_state(r.num(c"printer-state", 0x23));
    s.reasons = crate::devices::ipp_reasons(r.strings(c"printer-state-reasons", 0x44));
    s.accepting_jobs = r.flag(c"printer-is-accepting-jobs");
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

    /// 本机模拟队列声明双向，设备仅支持长边且拒绝替换后的纸张。
    #[tokio::test]
    #[ignore = "requires installed libcups, uses loopback-only IPP endpoints"]
    async fn duplex_ipp_device_overrules_generated_ppd() {
        const CHILD: &str = "PRINTBRIDGE_DUPLEX_IPP_CHILD";
        if std::env::var_os(CHILD).is_some() {
            assert_eq!(color_modes("Office"), ["monochrome", "color"]);
            assert_eq!(color_modes("Label"), ["monochrome"]);
            assert_eq!(color_modes("Photo"), ["color"]);
            assert!(color_modes("Unknown").is_empty());
            let mut paper = PaperInfo {
                id: String::new(),
                name: "A4".into(),
                width_mm: 210.,
                height_mm: 297.,
            };
            paper.id = media_keyword(&paper).unwrap();
            assert_eq!(paper.id, "iso_a4_210x297mm");
            assert_eq!(
                duplex_modes("Office", None).unwrap(),
                Some(vec![Duplex::LongEdge])
            );
            assert_eq!(
                duplex_modes("Office", Some(&paper)).unwrap(),
                Some(vec![Duplex::LongEdge])
            );
            paper.id = "na_letter_8.5x11in".into();
            assert_eq!(duplex_modes("Office", Some(&paper)).unwrap(), None);
            return;
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = axum::Router::new().fallback(axum::routing::post(
            move |uri: axum::http::Uri, body: axum::body::Bytes| async move {
                let device = uri.path() == "/ipp/print";
                let validate = body[3] == 4;
                assert!(matches!(body[3], 4 | 11));
                let text = String::from_utf8_lossy(&body);
                let mut data = vec![1, 1, 0, 0];
                data.extend_from_slice(&body[4..8]);
                if validate {
                    assert!(text.contains("ipp-attribute-fidelity"));
                    assert!(text.contains("two-sided-"));
                    assert!(
                        text.contains("iso_a4_210x297mm") || text.contains("na_letter_8.5x11in")
                    );
                    if device {
                        assert!(!text.contains("two-sided-short-edge"));
                        if text.contains("na_letter") {
                            data[3] = 1;
                        }
                    }
                }
                let endpoint = format!("ipp://{addr}/ipp/print");
                let colors: &[(u8, &str, &str)] = if text.contains("/printers/Office") {
                    &[
                        (0x44, "print-color-mode-supported", "monochrome"),
                        (0x44, "", "color"),
                    ]
                } else if text.contains("/printers/Label") {
                    &[(0x22, "color-supported", "\x00")]
                } else if text.contains("/printers/Photo") {
                    &[(0x22, "color-supported", "\x01")]
                } else {
                    &[]
                };
                data.push(1);
                for (tag, key, value) in [
                    (0x47, "attributes-charset", "utf-8"),
                    (0x48, "attributes-natural-language", "en"),
                    (0x42, "printer-name", "Office"),
                    (
                        0x45,
                        "printer-uri-supported",
                        "ipp://localhost/printers/Office",
                    ),
                    (0x45, "device-uri", endpoint.as_str()),
                    (0x44, "sides-supported", "two-sided-long-edge"),
                    (0x44, "", "two-sided-short-edge"),
                ]
                .into_iter()
                .chain(colors.iter().copied())
                {
                    if key == "printer-name" {
                        if validate {
                            break;
                        }
                        data.push(4);
                    }
                    if device && key.is_empty() {
                        break;
                    }
                    data.push(tag);
                    for field in [key.as_bytes(), value.as_bytes()] {
                        data.extend_from_slice(&(field.len() as u16).to_be_bytes());
                        data.extend_from_slice(field);
                    }
                }
                data.push(3);
                (
                    [("Content-Type", "application/ipp"), ("Connection", "close")],
                    data,
                )
            },
        ));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(12),
            tokio::process::Command::new(std::env::current_exe().unwrap())
                .kill_on_drop(true)
                .env("CUPS_SERVER", addr.to_string())
                .env(CHILD, "1")
                .args(["--ignored", "duplex_ipp_device_overrules_generated_ppd"])
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        task.abort();
        assert!(
            result.status.success(),
            "{} {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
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
