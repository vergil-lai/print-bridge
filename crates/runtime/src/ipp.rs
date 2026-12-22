//! Minimal bounded IPP Get-Printer-Attributes. No print or job operations on the device.
use crate::devices::{ipp_reasons, ipp_state, snapshot};
use print_bridge_core::tracking::{Link, PrinterSnapshot, Reachability, Source};
use std::time::Duration;
const LIMIT: usize = 256 * 1024;
type Result<T> = std::result::Result<T, &'static str>;

/// Encode a single length-prefixed IPP field.
fn field(b: &mut Vec<u8>, v: &[u8]) {
    b.extend_from_slice(&(v.len() as u16).to_be_bytes());
    b.extend_from_slice(v);
}
/// Restrict requested values to non-document printer attributes.
fn request(uri: &str, id: u32) -> Vec<u8> {
    let mut b = vec![1, 1, 0, 11];
    b.extend_from_slice(&id.to_be_bytes());
    b.push(1);
    for (tag, key, value) in [
        (0x47, "attributes-charset", "utf-8"),
        (0x48, "attributes-natural-language", "en"),
        (0x45, "printer-uri", uri),
        (0x44, "requested-attributes", "printer-state"),
        (0x44, "", "printer-state-reasons"),
        (0x44, "", "printer-is-accepting-jobs"),
        (0x44, "", "queued-job-count"),
    ] {
        b.push(tag);
        field(&mut b, key.as_bytes());
        field(&mut b, value.as_bytes());
    }
    b.push(3);
    b
}
/// Reject truncated or overlong attributes before decoding.
fn take<'a>(data: &mut &'a [u8]) -> Result<&'a [u8]> {
    let n = u16::from_be_bytes(data.first_chunk().copied().ok_or("invalid_ipp")?) as usize;
    let (part, rest) = data[2..].split_at_checked(n).ok_or("invalid_ipp")?;
    *data = rest;
    Ok(part)
}
/// Only printer-group values are device evidence.
fn parse(bytes: &[u8], id: u32) -> Result<PrinterSnapshot> {
    if bytes.len() < 9
        || bytes.len() > LIMIT
        || !matches!(bytes[0], 1 | 2)
        || bytes[4..8] != id.to_be_bytes()
    {
        return Err("invalid_ipp");
    }
    match u16::from_be_bytes([bytes[2], bytes[3]]) {
        0..=255 => {}
        0x401..=0x403 => return Err("authentication"),
        _ => return Err("unsupported"),
    }
    let mut data = &bytes[8..];
    let mut s = snapshot("", Source::Ipp);
    let mut group = 0;
    let mut key: &[u8] = &[];
    let mut reasons = vec![];
    let mut seen = false;
    while let Some((&tag, tail)) = data.split_first() {
        data = tail;
        if tag == 3 && seen {
            s.reachability = Reachability::Reachable;
            s.reasons = ipp_reasons(reasons);
            return Ok(s);
        }
        if tag < 16 {
            group = tag;
            key = &[];
            continue;
        }
        let name = take(&mut data)?;
        if !name.is_empty() {
            key = name;
        }
        let value = take(&mut data)?;
        if group != 4 {
            continue;
        }
        let number = || {
            value
                .try_into()
                .ok()
                .map(u32::from_be_bytes)
                .filter(|n| *n <= i32::MAX as u32)
                .ok_or("invalid_ipp")
        };
        match (key, tag) {
            (b"printer-state", 0x23) => s.state = ipp_state(Some(number()?)),
            (b"queued-job-count", 0x21) => s.queued_jobs = Some(number()?),
            (b"printer-is-accepting-jobs", 0x22) if matches!(value, [0] | [1]) => {
                s.accepting_jobs = Some(value[0] == 1)
            }
            (b"printer-state-reasons", 0x44) if reasons.len() < 64 && value.len() <= 128 => reasons
                .push(
                    std::str::from_utf8(value)
                        .map_err(|_| "invalid_ipp")?
                        .to_string(),
                ),
            _ => continue,
        }
        seen = true;
    }
    Err("invalid_ipp")
}

/// Dedicated client, system trust store, no proxy, redirects, retries or shared API headers.
pub(crate) async fn probe(link: &Link) -> Result<PrinterSnapshot> {
    let (scheme, rest) = link.endpoint.split_once("://").ok_or("invalid_endpoint")?;
    let mut url = url::Url::parse(&format!(
        "{}://{rest}",
        if scheme == "ipps" { "https" } else { "http" }
    ))
    .map_err(|_| "invalid_endpoint")?;
    if url.port().is_none()
        && !rest
            .split('/')
            .next()
            .unwrap_or("")
            .ends_with(if scheme == "ipps" { ":443" } else { ":80" })
    {
        url.set_port(Some(631)).map_err(|_| "invalid_endpoint")?
    }
    let id = (uuid::Uuid::now_v7().as_u128() as u32 & 0x7fffffff).max(1);
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(4))
        .build()
        .map_err(|_| "transport")?;
    let mut req = client
        .post(url)
        .header("Content-Type", "application/ipp")
        .body(request(&link.endpoint, id));
    if !link.username.is_empty() {
        req = req.basic_auth(&link.username, Some(&link.secret));
    }
    let mut response = req.send().await.map_err(|e| {
        if e.is_timeout() {
            "timeout"
        } else {
            "transport"
        }
    })?;
    match response.status().as_u16() {
        200 => {}
        401 | 403 => return Err("authentication"),
        _ => return Err("unsupported"),
    }
    let mut data = Vec::new();
    while let Some(c) = response.chunk().await.map_err(|_| "transport")? {
        if c.len() + data.len() > LIMIT {
            return Err("response_too_large");
        }
        data.extend_from_slice(&c);
    }
    parse(&data, id)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_ipp_and_multivalue_reasons() {
        let mut data = vec![1, 1, 0, 0, 0, 0, 0, 5, 4];
        for (tag, key, value) in [
            (0x23, "printer-state", &[0, 0, 0, 5][..]),
            (0x44, "printer-state-reasons", b"media-empty-error"),
            (0x44, "", b"media-low-warning"),
            (0x22, "printer-is-accepting-jobs", &[0]),
            (0x21, "queued-job-count", &[0, 0, 0, 2]),
        ] {
            data.push(tag);
            field(&mut data, key.as_bytes());
            field(&mut data, value);
        }
        data.push(3);
        let s = parse(&data, 5).unwrap();
        assert_eq!(s.queued_jobs, Some(2));
        assert_eq!(s.accepting_jobs, Some(false));
        assert_eq!(s.reasons, ["paper_out:error", "media_low:warning"]);
        for end in 0..data.len() {
            assert!(parse(&data[..end], 5).is_err());
        }
        assert!(parse(&data, 6).is_err());
        assert_eq!(&request("ipp://localhost", 1)[2..4], &[0, 11]);
    }
}
