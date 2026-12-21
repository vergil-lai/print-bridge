//! Read-only SNMPv2c. Walk only the two printer MIB subtrees and bound wall time.
use crate::devices::snapshot;
use print_bridge_core::tracking::*;
use snmp2::{Oid, SyncSession, Value};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

/// hrPrinterDetectedErrorState uses most significant bit first (RFC 2790).
fn flags(bytes: &[u8]) -> Vec<String> {
    [
        "media_low:warning",
        "paper_out:error",
        "toner_low:warning",
        "toner_empty:error",
        "cover_open:error",
        "paper_jam:error",
        "offline:error",
        "service_requested:error",
        "tray_missing:error",
        "output_tray_missing:error",
        "supply_missing:error",
        "output_near_full:warning",
        "output_full:error",
        "input_tray_empty:error",
        "maintenance:warning",
    ]
    .iter()
    .enumerate()
    .filter(|(i, _)| bytes.get(i / 8).is_some_and(|v| v & (128 >> (i % 8)) != 0))
    .map(|(_, s)| s.to_string())
    .collect()
}
/// Keep the device index, alert ID and affected group index separate.
fn alert(row: &[i64; 4]) -> String {
    let [severity, group, index, code] = *row;
    let reason = match code {
        3 => "cover_open",
        5 => "interlock_open",
        8 => "paper_jam",
        807 => "media_low",
        808 => "paper_out",
        809 => "media_needed",
        _ => "printer_alert",
    };
    let level = match severity {
        3 => "error",
        4 | 5 => "warning",
        _ => "unknown",
    };
    if group == 0 || index == 0 {
        return format!("{reason}:{level}:code-{code}");
    }
    format!("{reason}:{level}:group-{group}-{index}:code-{code}")
}

/// No default community and no writes. Missing optional alert tables do not invent a healthy device.
pub(crate) fn probe(
    uri: &url::Url,
    community: &str,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<PrinterSnapshot, &'static str> {
    let addr = uri
        .socket_addrs(|| Some(161))
        .map_err(|_| "transport")?
        .into_iter()
        .next()
        .ok_or("transport")?;
    if addr.ip().is_multicast()
        || addr.ip().is_unspecified()
        || addr.ip() == std::net::Ipv4Addr::BROADCAST
    {
        return Err("invalid_endpoint");
    }
    let mut session = SyncSession::new_v2c(
        addr,
        community.as_bytes(),
        Some(Duration::from_millis(750)),
        uuid::Uuid::new_v4().as_u128() as i32,
    )
    .map_err(|_| "transport")?;
    let mut s = snapshot("", Source::Snmp);
    let mut alerts = BTreeMap::<(u64, u64), [i64; 4]>::new();
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut found = false;
    // GETNEXT traverses columns before rows. Spend the 48 alert probes on the four relevant columns.
    let mut incomplete = false;
    for column in [0, 7, 2, 4, 5] {
        if column != 0 && column != 7 && alerts.is_empty() {
            break;
        }
        let (base, limit) = if column == 0 {
            (vec![1, 3, 6, 1, 2, 1, 25, 3, 5, 1], 16)
        } else {
            (vec![1, 3, 6, 1, 2, 1, 43, 18, 1, 1, column], 12)
        };
        let mut key = base.clone();
        for step in 1..=limit {
            if cancel.is_cancelled() {
                return Err("disabled");
            }
            if Instant::now() >= deadline {
                return Err("timeout");
            }
            let oid = Oid::from(&key).map_err(|_| "invalid_snmp")?;
            let mut result = session.getnext(&oid).map_err(|e| {
                if matches!(e, snmp2::Error::Receive) {
                    "timeout"
                } else {
                    "invalid_snmp"
                }
            })?;
            if result.error_status != 0 {
                return Err("unsupported");
            }
            let Some((next, value)) = result.varbinds.next() else {
                break;
            };
            let next = next
                .iter()
                .ok_or("invalid_snmp")?
                .take(32)
                .collect::<Vec<_>>();
            if !next.starts_with(&base) || next <= key {
                break;
            }
            if column != 0 && step == limit {
                incomplete = true;
            }
            match (&next[base.len()..], value) {
                ([1, _], Value::Integer(state)) if column == 0 => {
                    found = true;
                    let mode = match state {
                        3 => DeviceState::Idle,
                        4 | 5 => DeviceState::Processing,
                        _ => DeviceState::Unknown,
                    };
                    if s.state != DeviceState::Processing {
                        s.state = mode;
                    }
                }
                ([2, _], Value::OctetString(bits)) if column == 0 => {
                    found = true;
                    s.reasons.extend(flags(bits));
                }
                ([device, id], Value::Integer(n)) if column == 7 => {
                    alerts.insert((*device, *id), [0, 0, 0, n]);
                }
                ([device, id], Value::Integer(n)) if column != 0 => {
                    if let Some(row) = alerts.get_mut(&(*device, *id)) {
                        row[match column {
                            2 => 0,
                            4 => 1,
                            _ => 2,
                        }] = n;
                    }
                }
                _ => {}
            }
            key = next;
        }
    }
    for row in alerts.values().filter(|r| r[3] > 0) {
        found = true;
        incomplete |= row[..3].contains(&0);
        s.reasons.push(alert(row));
    }
    if incomplete {
        s.reasons.push("alerts_incomplete:warning".into());
    }
    if !found {
        return Err("unsupported");
    }
    s.reachability = Reachability::Reachable;
    Ok(s)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovered_tray_has_no_job_semantics() {
        assert_eq!(flags(&[0x44]), ["paper_out:error", "paper_jam:error"]);
        assert!(flags(&[0, 0]).is_empty());
        assert_eq!(alert(&[3, 8, 5, 808]), "paper_out:error:group-8-5:code-808");
    }
}
