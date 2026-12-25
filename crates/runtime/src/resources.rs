use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use sysinfo::{MemoryRefreshKind, System};
use tokio::sync::{Mutex, Notify};

// 初始估算，需用不同机器的实际转换峰值校准。
const CPUS_PER_CONVERSION: usize = 2;
const BYTES_PER_CONVERSION: u64 = 1024 * 1024 * 1024;

/// 只读取物理内存，Linux 容器还受所在 cgroup 限制。
fn memory() -> (u64, u64) {
    let Ok(mut system) = System::new() else {
        return (0, 0);
    };
    system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
    let total = system.total_memory();
    let available = system.available_memory();
    #[cfg(target_os = "linux")]
    {
        use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate};
        let pid = Pid::from_u32(std::process::id());
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            false,
            ProcessRefreshKind::nothing().without_tasks(),
        );
        // systemd 服务的子组限制可能低于根 cgroup。
        if let Some(group) = system
            .process(pid)
            .and_then(|p| p.cgroup_limits())
            .or_else(|| system.cgroup_limits())
        {
            return (
                total.min(group.total_memory),
                available.min(group.free_memory),
            );
        }
    }
    (total, available)
}

/// 最多使用一半可用内存，读数缺失或内存紧张时仍允许单个任务推进。
fn memory_slots(bytes: u64) -> usize {
    (bytes / 2 / BYTES_PER_CONVERSION).max(1) as usize
}

/// 单个 Agent 的资源上限。文件下载和系统提交与转换分别计数。
pub(crate) struct Resources {
    pub(crate) downloads: usize,
    pub(crate) submissions: usize,
    pub(crate) queue_bytes: usize,
    ceiling: usize,
    last_limit: AtomicUsize,
    admission: Mutex<()>,
    active: AtomicUsize,
    released: Notify,
    available: fn() -> u64,
}

/// 跟随实际转换工作，包括转交阻塞线程的图片转换。
pub(crate) struct ConversionPermit(Arc<Resources>);

impl Drop for ConversionPermit {
    /// 正常结束或异常退出都归还名额。
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Release);
        self.0.released.notify_one();
    }
}

impl Resources {
    /// 根据进程可用的 CPU 和内存计算启动预算。
    pub(crate) fn detect() -> Self {
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        let (total, available) = memory();
        let resources = Self::new(cpus, total, available, || memory().1);
        log::info!(
            "print resources: cpus={cpus}, total_bytes={total}, available_bytes={available}, downloads={}, submissions={}, conversions={}, conversion_ceiling={}, queue_bytes={}",
            resources.downloads, resources.submissions, resources.conversion_limit(), resources.ceiling, resources.queue_bytes
        );
        resources
    }

    /// 每个初始转换名额配一个下载位置，另留一个位置供直接 PDF 使用。
    pub(crate) fn new(cpus: usize, total: u64, available: u64, sample: fn() -> u64) -> Self {
        let ceiling = (cpus / CPUS_PER_CONVERSION).max(1).min(memory_slots(total));
        let initial = ceiling.min(memory_slots(available));
        // 为排队原文使用可用内存的 1/8，最多一份转换预算。读数缺失时按一份预算估算。
        let bytes = total.min(available);
        let queue_bytes = if bytes == 0 {
            BYTES_PER_CONVERSION / 8
        } else {
            (bytes / 8).min(BYTES_PER_CONVERSION)
        };
        Self {
            queue_bytes: queue_bytes as usize,
            downloads: initial + 1,
            // 每个初始名额对应一个文档和一个轻量提交的容量。
            submissions: initial * 2,
            ceiling,
            last_limit: AtomicUsize::new(initial),
            admission: Mutex::new(()),
            active: AtomicUsize::new(0),
            released: Notify::new(),
            available: sample,
        }
    }

    /// 预取只参考最近的转换预算，避免在 RAW/PDF 派发路径上查询系统内存。
    pub(crate) fn conversion_limit(&self) -> usize {
        self.last_limit.load(Ordering::Relaxed)
    }

    /// 在转换入口按实际可用内存重新计算预算。
    fn refresh_limit(&self) -> usize {
        let limit = self.ceiling.min(memory_slots((self.available)()));
        self.last_limit.store(limit, Ordering::Relaxed);
        limit
    }

    /// 仅队首等待者采样。内存限制并发时，即使没有任务结束也会重新判断。
    pub(crate) async fn acquire_conversion(self: &Arc<Self>) -> ConversionPermit {
        let _turn = self.admission.lock().await;
        loop {
            let limit = self.refresh_limit();
            let active = self.active.load(Ordering::Acquire);
            if active < limit {
                self.active.fetch_add(1, Ordering::Relaxed);
                return ConversionPermit(self.clone());
            }
            if active >= self.ceiling {
                self.released.notified().await;
            } else {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(1),
                    self.released.notified(),
                )
                .await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budgets_follow_cpu_total_and_available_memory() {
        for (cpu, total, available, expected) in [
            (1, 0, 0, 1),
            (2, 4, 2, 1),
            (4, 8, 4, 2),
            (8, 16, 10, 4),
            (16, 32, 24, 8),
            (16, 32, 2, 1),
            (16, 4, 8, 2),
        ] {
            let budget = Resources::new(cpu, total << 30, available << 30, || 0);
            assert_eq!(budget.conversion_limit(), expected);
            assert_eq!(budget.downloads, expected + 1);
            assert_eq!(budget.submissions, expected * 2);
        }
    }

    #[tokio::test]
    async fn recovery_wakes_waiters_before_the_long_job_finishes() {
        use std::sync::atomic::AtomicU64;
        static AVAILABLE: AtomicU64 = AtomicU64::new(8 << 30);
        tokio::time::pause();
        let budget = Arc::new(Resources::new(8, 16 << 30, 8 << 30, || {
            AVAILABLE.load(Ordering::Relaxed)
        }));
        let _long = budget.acquire_conversion().await;
        AVAILABLE.store(1 << 30, Ordering::Relaxed);
        let next = budget.acquire_conversion();
        tokio::pin!(next);
        assert!(futures_util::poll!(&mut next).is_pending());
        AVAILABLE.store(8 << 30, Ordering::Relaxed);
        let _next = tokio::time::timeout(std::time::Duration::from_secs(2), next)
            .await
            .unwrap();
        assert_eq!(budget.conversion_limit(), 4);
    }

    #[test]
    fn queue_budget_respects_memory_limit_and_missing_readings() {
        let bytes = |total, available| Resources::new(8, total, available, || 0).queue_bytes;
        assert_eq!(bytes(0, 0), 128 << 20);
        assert_eq!(bytes(2 << 30, 8 << 30), 256 << 20);
        assert_eq!(bytes(8 << 30, 512 << 20), 64 << 20);
        assert_eq!(bytes(32 << 30, 24 << 30), 1 << 30);
    }

    #[tokio::test]
    async fn pressure_drains_existing_work_and_recovers_without_restarting() {
        use std::sync::atomic::AtomicU64;
        static AVAILABLE: AtomicU64 = AtomicU64::new(8 << 30);
        let budget = Arc::new(Resources::new(8, 16 << 30, 8 << 30, || {
            AVAILABLE.load(Ordering::Relaxed)
        }));
        let first = budget.acquire_conversion().await;
        let second = budget.acquire_conversion().await;
        let third = budget.acquire_conversion().await;
        let fourth = budget.acquire_conversion().await;
        let next = budget.acquire_conversion();
        tokio::pin!(next);
        assert!(futures_util::poll!(&mut next).is_pending());
        // 等待期间内存下降，原本可复用的单个名额不再足够。
        AVAILABLE.store(512 << 20, Ordering::Relaxed);
        drop(first);
        assert!(futures_util::poll!(&mut next).is_pending());
        drop(third);
        drop(fourth);
        assert!(futures_util::poll!(&mut next).is_pending());
        drop(second);
        let _resumed = next.await;
        assert_eq!(budget.conversion_limit(), 1);
        AVAILABLE.store(8 << 30, Ordering::Relaxed);
        let _parallel = budget.acquire_conversion().await;
        assert_eq!(budget.conversion_limit(), 4);
        assert_eq!(budget.active.load(Ordering::Relaxed), 2);
    }
}
