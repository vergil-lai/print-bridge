//! Windows 打印子进程的有界管道和回收逻辑。测试可在不安装驱动的机器上运行。
use super::{PrintError, PrintResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

pub(super) const MAX_FRAME: u64 = 64 * 1024;
const EXIT_GRACE: Duration = Duration::from_secs(1);

#[derive(Serialize, Deserialize)]
pub(super) enum Event {
    Trace(String, Value),
    Submitting(i32),
    StartRejected(String),
    JobStarted(i32),
    Submitted(i32),
    MissingPaper(String),
    MissingPrinter(String),
    DuplexNotSupported,
    ColorModeNotSupported,
    Failed(String),
}

type Trace<'a> = dyn FnMut(&str, Value) + 'a;

/// 将管道及进程错误统一标注为工作进程失败。
pub(super) fn failure(error: impl std::fmt::Display) -> PrintError {
    PrintError::CommandFailed {
        command: "PDF print worker".into(),
        message: error.to_string(),
    }
}

/// 管道断开或提交后失败时保留已知的队列编号，避免引导用户直接重印。
fn uncertain(id: Option<i32>, reason: impl std::fmt::Display) -> PrintError {
    PrintError::Uncertain {
        system_job_id: id.map(|v| v.to_string()),
        stage: if id.is_some() {
            "end_doc"
        } else {
            "worker_receipt"
        },
        reason: reason.to_string(),
    }
}

/// 仅生命周期事件可以确认一次提交，诊断字段与提交判定相互独立。
fn receive_result(
    receive: mpsc::Receiver<Event>,
    deadline: Instant,
    trace: &mut Trace<'_>,
    on_started: &dyn Fn(String),
) -> PrintResult<i32> {
    let mut started = false;
    let mut id = None;
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| uncertain(id, "worker timed out"))?;
        let event = receive
            .recv_timeout(remaining)
            .map_err(|e| uncertain(id, e))?;
        match event {
            Event::Trace(stage, details) => trace(&stage, details),
            Event::Submitting(pages) if !started && pages > 0 => {
                started = true;
                trace("submitting", json!({"pages":pages}));
            }
            Event::StartRejected(message) if started && id.is_none() => {
                return Err(failure(message))
            }
            Event::JobStarted(job) if started && id.is_none() && job > 0 => {
                id = Some(job);
                on_started(job.to_string());
                trace("job_started", json!({"system_job_id":job}));
            }
            Event::Submitted(job) if id == Some(job) => return Ok(job),
            Event::MissingPaper(name) if !started => return Err(PrintError::PaperNotFound(name)),
            Event::DuplexNotSupported if !started => return Err(PrintError::DuplexNotSupported),
            Event::ColorModeNotSupported if !started => {
                return Err(PrintError::ColorModeNotSupported)
            }
            Event::MissingPrinter(name) if !started => {
                return Err(PrintError::PrinterNotFound(name))
            }
            Event::Failed(message) if !started => return Err(failure(message)),
            Event::Failed(message) => return Err(uncertain(id, message)),
            _ => return Err(uncertain(id, "invalid worker response")),
        }
    }
}

/// 轮询退出状态，避免在持有串行打印锁时无限等待。
fn exited(child: &mut Child, grace: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + grace;
    loop {
        if child.try_wait()?.is_some() {
            return Ok(true);
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(false);
        };
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

/// 退出超时后尝试终止并限时复查。清理失败不撤销已经收到的 EndDoc 确认。
fn reap(child: &mut Child, grace: Duration, trace: &mut Trace<'_>) {
    match exited(child, grace) {
        Ok(true) => return,
        Ok(false) => {}
        Err(error) => trace("worker_wait_failed", json!({"error":error.to_string()})),
    }
    if let Err(error) = child.kill() {
        trace("worker_kill_failed", json!({"error":error.to_string()}));
    }
    match exited(child, EXIT_GRACE) {
        Ok(true) => trace("worker_terminated", json!({"pid":child.id()})),
        Ok(false) => trace("worker_exit_timeout", json!({"pid":child.id()})),
        Err(error) => trace("worker_wait_failed", json!({"error":error.to_string()})),
    }
}

/// 让管道阻塞留在独立线程，父线程只按截止时间等待结构化结果。
pub(super) fn execute(
    command: &mut Command,
    request: Vec<u8>,
    timeout: Duration,
    trace: &mut Trace<'_>,
    on_started: &dyn Fn(String),
) -> PrintResult<i32> {
    let deadline = Instant::now() + timeout;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(failure)?;
    let mut input = child.stdin.take().expect("piped stdin");
    let output = child.stdout.take().expect("piped stdout");
    let (send, receive) = mpsc::sync_channel(8);
    let reader = std::thread::Builder::new().spawn(move || {
        if input.write_all(&request).is_err() {
            return;
        }
        drop(input);
        let mut reader = BufReader::new(output);
        loop {
            let mut line = Vec::new();
            if reader
                .by_ref()
                .take(MAX_FRAME)
                .read_until(b'\n', &mut line)
                .is_err()
                || line.last() != Some(&b'\n')
            {
                break;
            }
            let Ok(event) = serde_json::from_slice(&line) else {
                break;
            };
            if send.send(event).is_err() {
                break;
            }
        }
    });
    let result = match reader {
        Ok(_) => receive_result(receive, deadline, trace, on_started),
        Err(e) => Err(failure(e)),
    };
    reap(
        &mut child,
        deadline
            .saturating_duration_since(Instant::now())
            .min(EXIT_GRACE),
        trace,
    );
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    fn collect(events: Vec<Event>) -> PrintResult<i32> {
        let (send, receive) = mpsc::channel();
        for event in events {
            send.send(event).unwrap();
        }
        drop(send);
        receive_result(
            receive,
            Instant::now() + Duration::from_secs(1),
            &mut |_, _| {},
            &|_| {},
        )
    }

    #[test]
    fn only_validated_starts_reach_the_observer_on_broken_receipts() {
        let (tx, rx) = mpsc::channel();
        tx.send(Event::Trace(
            "job_started".into(),
            json!({"system_job_id":999}),
        ))
        .unwrap();
        tx.send(Event::Submitting(1)).unwrap();
        tx.send(Event::JobStarted(72)).unwrap();
        tx.send(Event::Submitted(74)).unwrap();
        drop(tx);
        let ids = std::cell::RefCell::new(vec![]);
        let result = receive_result(
            rx,
            Instant::now() + Duration::from_secs(1),
            &mut |_, _| {},
            &|id| ids.borrow_mut().push(id),
        );
        assert_eq!(*ids.borrow(), ["72"]);
        assert!(matches!(result,Err(PrintError::Uncertain{system_job_id:Some(id),..}) if id=="72"));
    }

    #[test]
    fn traces_cannot_forge_or_reset_submission_state() {
        let fake = || Event::Trace("job_started".into(), json!({"system_job_id":99}));
        assert!(collect(vec![
            Event::Trace("submitting".into(), json!({})),
            fake(),
            Event::Submitted(99)
        ])
        .is_err());
        assert_eq!(
            collect(vec![
                Event::Submitting(1),
                Event::JobStarted(12),
                fake(),
                Event::Submitted(12)
            ])
            .unwrap(),
            12
        );
    }

    #[test]
    fn only_confirms_matching_job_after_end_doc() {
        for events in [
            vec![Event::Submitting(1), Event::JobStarted(12)],
            vec![
                Event::Submitting(1),
                Event::JobStarted(12),
                Event::Submitted(14),
            ],
            vec![Event::Submitting(1), Event::Failed("lost".into())],
            vec![Event::Submitting(1), Event::DuplexNotSupported],
            vec![Event::Submitting(1), Event::ColorModeNotSupported],
            vec![Event::JobStarted(12), Event::Submitted(12)],
            vec![Event::Submitted(1)],
        ] {
            assert!(collect(events)
                .unwrap_err()
                .to_string()
                .contains("uncertain"));
        }
        assert!(matches!(
            collect(vec![Event::DuplexNotSupported]),
            Err(PrintError::DuplexNotSupported)
        ));
        assert!(matches!(
            collect(vec![Event::ColorModeNotSupported]),
            Err(PrintError::ColorModeNotSupported)
        ));
        assert!(matches!(
            collect(vec![Event::MissingPaper("A4".into())]),
            Err(PrintError::PaperNotFound(_))
        ));
        assert!(matches!(
            collect(vec![Event::MissingPrinter("USB".into())]),
            Err(PrintError::PrinterNotFound(_))
        ));
    }

    #[test]
    fn explicit_start_rejection_is_definite_only_while_starting() {
        let rejected = || Event::StartRejected("StartDocW failed".into());
        let message = collect(vec![Event::Submitting(1), rejected()])
            .unwrap_err()
            .to_string();
        assert!(
            message.contains("StartDocW failed") && !message.contains("uncertain"),
            "{message}"
        );
        for events in [
            vec![Event::Submitting(1)],
            vec![rejected()],
            vec![Event::Submitting(1), Event::JobStarted(12), rejected()],
        ] {
            assert!(collect(events)
                .unwrap_err()
                .to_string()
                .contains("uncertain"));
        }
    }

    #[test]
    fn timeout_includes_the_known_job_id() {
        let (send, receive) = mpsc::channel();
        send.send(Event::Submitting(1)).unwrap();
        send.send(Event::JobStarted(72)).unwrap();
        let error = receive_result(
            receive,
            Instant::now() + Duration::from_millis(100),
            &mut |_, _| {},
            &|_| {},
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("uncertain") && error.contains("72"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn worker_hangs_after_success_or_before_reply() {
        for acknowledged in [true, false] {
            let mut cmd = Command::new("sh");
            let response = if acknowledged {
                r#"printf '%s\n' '{"Submitting":1}' '{"JobStarted":17}' '{"Submitted":17}'; "#
            } else {
                ""
            };
            cmd.args(["-c", &format!("cat >/dev/null; {response}exec sleep 30")]);
            let mut events = Vec::new();
            let start = Instant::now();
            let result = execute(
                &mut cmd,
                vec![1],
                Duration::from_millis(500),
                &mut |stage, _| events.push(stage.to_owned()),
                &|_| {},
            );
            assert!(start.elapsed() < Duration::from_secs(5));
            assert!(
                events.iter().any(|s| s == "worker_terminated"),
                "{events:?}"
            );
            if acknowledged {
                assert_eq!(result.unwrap(), 17);
            } else {
                assert!(result.unwrap_err().to_string().contains("uncertain"));
            }
        }
    }

    #[test]
    fn child_with_no_exit_is_reaped_without_blocking() {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "printing::transport::tests::sleeping_child"])
            .env("PRINT_BRIDGE_TEST_SLEEP", "1")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut stages = Vec::new();
        reap(&mut child, Duration::from_millis(20), &mut |stage, _| {
            stages.push(stage.to_owned())
        });
        assert!(
            stages.iter().any(|s| s == "worker_terminated"),
            "{stages:?}"
        );
        assert!(child.try_wait().unwrap().is_some());
    }

    #[test]
    fn sleeping_child() {
        if std::env::var_os("PRINT_BRIDGE_TEST_SLEEP").is_some() {
            std::thread::sleep(Duration::from_secs(30));
        }
    }
}
