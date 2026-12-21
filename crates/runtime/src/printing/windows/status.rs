use print_bridge_core::{
    printing::{PrintError, PrintResult},
    tracking::*,
};

/// Decode the JOB_STATUS_* bitmask without equating delivery to completion.
pub(super) fn job(bits: u32, total: u32, printed: u32, driver: Option<&str>) -> Probe {
    // Never forward free-form pStatus or accept it as proof of completion.
    let bits = bits
        | match driver
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "paused" | "已暂停" | "暂停" => 1,
            "error" | "错误" => 2,
            "printing" | "正在打印" => 16,
            "offline" | "脱机" => 32,
            "paper out" | "out of paper" | "缺纸" => 64,
            "user intervention" | "需要用户干预" => 1024,
            _ => 0,
        };
    let mut o = Observation::new(Progress::Queued, Source::WindowsSpooler);
    for (flag, name) in [
        (1, "paused"),
        (2, "error"),
        (4, "deleting"),
        (32, "offline"),
        (64, "paper_out"),
        (256, "deleted"),
        (512, "blocked_queue"),
        (1024, "user_intervention"),
        (4096, "sent_to_device"),
    ] {
        if bits & flag != 0 {
            o.reasons.push(name.into());
        }
    }
    o.status = if bits & 128 != 0 {
        o.outcome = Some(
            if bits & 2 != 0 {
                "errors"
            } else if bits & (1 | 32 | 64 | 512 | 1024) != 0 {
                "warnings"
            } else {
                "success"
            }
            .into(),
        );
        Progress::Completed
    } else if bits & (4 | 256) != 0 {
        return Probe::Missing;
    } else if bits & (1 | 32 | 64 | 512 | 1024) != 0 {
        Progress::Blocked
    } else if bits & 2 != 0 {
        Progress::Unknown
    } else if bits & 16 != 0 {
        Progress::Printing
    } else if bits & 4096 != 0 {
        Progress::Submitted
    } else if bits & (8 | 16384) != 0 {
        Progress::Queued
    } else {
        return Probe::Unavailable;
    };
    o.total_pages = (total > 0).then_some(total);
    o.printed_pages = (printed > 0).then_some(printed);
    Probe::Observed(o)
}

/// Once StartDocPrinter succeeds even an aborted RAW write can have produced output.
pub(super) fn raw_receipt(
    id: u32,
    size: u32,
    page: bool,
    wrote: bool,
    written: u32,
    ended: bool,
    done: bool,
) -> PrintResult<()> {
    let stage = if !page {
        "start_page"
    } else if !wrote || written != size {
        "write"
    } else if !ended {
        "end_page"
    } else if !done {
        "end_doc"
    } else {
        return Ok(());
    };
    Err(PrintError::Uncertain {
        system_job_id: Some(id.to_string()),
        stage,
        reason: format!("RAW {written}/{size} bytes, possible partial output"),
    })
}

/// Start the short polling window only after the worker has returned its receipt.
#[derive(Default)]
pub(super) struct ReceiptWindow {
    pub pending: std::collections::VecDeque<(u32, Observation)>,
    start: Option<std::time::Instant>,
    last_poll: Option<std::time::Instant>,
}
impl ReceiptWindow {
    pub(super) fn collect(&mut self, id: u32, event: Observation) {
        if self
            .pending
            .back()
            .is_some_and(|(last_id, last)| *last_id == id && (last == &event || last.terminal()))
        {
            return;
        }
        // Reserve room for a terminal notification even during a burst of page changes.
        if self.pending.len() == 16 {
            self.pending.pop_front();
        }
        self.pending.push_back((id, event));
    }

    pub(super) fn received(
        &mut self,
        rx: &tokio::sync::watch::Receiver<Option<String>>,
        now: std::time::Instant,
    ) -> Option<u32> {
        if rx.has_changed().is_ok() {
            return None;
        }
        let id = rx.borrow().as_ref()?.parse().ok()?;
        self.start.get_or_insert(now);
        Some(id)
    }

    pub(super) fn expired(&self, now: std::time::Instant) -> bool {
        self.start
            .is_some_and(|start| now.duration_since(start) >= std::time::Duration::from_secs(5))
    }

    pub(super) fn poll_due(&mut self, now: std::time::Instant) -> bool {
        if self
            .last_poll
            .is_some_and(|last| now.duration_since(last) < std::time::Duration::from_secs(1))
        {
            return false;
        }
        self.last_poll = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn notifications_cannot_consume_the_post_receipt_window() {
        use std::time::{Duration, Instant};
        let mut window = ReceiptWindow::default();
        let (sender, rx) = tokio::sync::watch::channel(Some("72".into()));
        let started = Instant::now();
        for i in 0..60 {
            let tick = started + Duration::from_secs(i);
            assert_eq!(window.received(&rx, tick), None);
            assert!(!window.expired(tick));
            let Probe::Observed(event) = job(16, 60, i as u32, None) else {
                unreachable!()
            };
            window.collect(72, event);
        }
        let Probe::Observed(done) = job(128, 60, 60, None) else {
            unreachable!()
        };
        window.collect(72, done);
        assert_eq!(window.pending.len(), 16);
        assert!(window.pending.back().unwrap().1.terminal());
        drop(sender);
        let receipt = started + Duration::from_secs(60);
        assert_eq!(window.received(&rx, receipt), Some(72));
        assert!(!window.expired(receipt));
        assert!(window.poll_due(receipt));
        for ms in 1..=500 {
            let tick = receipt + Duration::from_millis(ms);
            assert!(!window.expired(tick));
            assert!(!window.poll_due(tick));
        }
        assert!(window.poll_due(receipt + Duration::from_secs(1)));
        assert!(!window.expired(receipt + Duration::from_millis(4999)));
        assert!(window.expired(receipt + Duration::from_secs(5)));
    }
    #[test]
    fn combined_flags_and_counters_do_not_prove_completion() {
        assert!(
            matches!(job(64|16|2,3,3,None),Probe::Observed(o) if o.status==Progress::Blocked && o.reasons.contains(&"paper_out".into()))
        );
        for flag in [0, 2, 4, 256, 4096, 16] {
            assert!(!matches!(job(flag,3,3,None),Probe::Observed(o) if o.terminal()));
        }
        assert!(
            matches!(job(128|2,0,0,None),Probe::Observed(o) if o.status==Progress::Completed && o.outcome.as_deref()==Some("errors"))
        );
    }
    #[test]
    fn driver_text_is_allowlisted_and_never_proves_success() {
        for value in ["Paper Out", "缺纸"] {
            assert!(matches!(job(16, 0, 0, Some(value)), Probe::Observed(o)
                if o.status == Progress::Blocked && o.reasons == ["paper_out"]));
        }
        for value in ["Printed", "order-15.pdf", ""] {
            assert!(matches!(job(0, 0, 0, Some(value)), Probe::Unavailable));
        }
    }
    #[test]
    fn short_or_unfinished_raw_is_uncertain() {
        for (written, end, done) in [(2, true, true), (3, false, true), (3, true, false)] {
            assert!(
                matches!(raw_receipt(72,3,true,true,written,end,done),Err(PrintError::Uncertain{system_job_id:Some(id),..}) if id=="72")
            );
        }
        assert!(raw_receipt(72, 3, true, true, 3, true, true).is_ok());
    }
}
