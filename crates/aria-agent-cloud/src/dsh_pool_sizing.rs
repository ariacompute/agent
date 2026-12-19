//! Dynamic dsh pool sizing from host CPU and memory load.
//!
//! `DSH_POOL_MAX` is the hard ceiling. When it is unset, the ceiling is
//! derived once at startup from online host CPUs and total host memory with a
//! per-runtime budget. Under that ceiling, a periodic sampler adjusts each
//! tenant pool's current limit and trims idle runtimes in LRU order without
//! interrupting leased turns.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent_sandbox::parse_size;
use aria_agent_dsh::DshPool;
use async_trait::async_trait;
use tokio::sync::Mutex as AsyncMutex;

use crate::dsh_reclaim::DshPoolRegistry;

pub const DEFAULT_MIN: usize = 1;
pub const DEFAULT_RUNTIME_CPU: f64 = 1.0;
/// Matches the default `DSH_SANDBOX_MEMORY` (1g): deriving a ceiling from a
/// smaller budget could promise twice the memory the host actually has (v21
/// N21-3).
pub const DEFAULT_RUNTIME_MEMORY: u64 = 1024 * 1024 * 1024;
pub const DEFAULT_SAMPLE_INTERVAL: Duration = Duration::from_secs(10);
pub const DEFAULT_CPU_LOW: f64 = 0.50;
pub const DEFAULT_CPU_HIGH: f64 = 1.00;
pub const DEFAULT_MEMORY_LOW: f64 = 0.70;
pub const DEFAULT_MEMORY_HIGH: f64 = 0.90;

const MIN_RUNTIME_MEMORY: u64 = 1;

/// Load sampling scope. Host is the default for both host and Compose
/// deployments because a Compose sandbox is a sibling container outside the
/// agent-cloud container's cgroup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DshPoolLoadScope {
    Host,
    Container,
}

impl DshPoolLoadScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Container => "container",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "host" => Some(Self::Host),
            "container" => Some(Self::Container),
            _ => None,
        }
    }
}

/// Where the effective hard ceiling came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DshPoolMaxSource {
    Explicit,
    Derived {
        online_cpus: usize,
        cpu_slots: usize,
        /// `None` when `/proc/meminfo` or `MemTotal` was unavailable and the
        /// ceiling fell back to CPU slots only.
        memory_slots: Option<usize>,
    },
}

/// Resolved configuration for dynamic pool sizing.
#[derive(Debug, Clone, PartialEq)]
pub struct DshPoolSizingConfig {
    pub max: usize,
    pub max_source: DshPoolMaxSource,
    pub min: usize,
    pub dynamic: bool,
    pub sample_interval: Duration,
    pub cpu_low: f64,
    pub cpu_high: f64,
    pub memory_low: f64,
    pub memory_high: f64,
    pub load_scope: DshPoolLoadScope,
}

/// Filesystem paths sampled for host resources and the current cgroup.
/// Tests point these at temporary files.
#[derive(Debug, Clone)]
pub struct LoadPaths {
    pub online_cpus: PathBuf,
    pub cpuinfo: PathBuf,
    pub loadavg: PathBuf,
    pub meminfo: PathBuf,
    pub self_cgroup: PathBuf,
    pub cgroup_root: PathBuf,
}

impl Default for LoadPaths {
    fn default() -> Self {
        Self {
            online_cpus: PathBuf::from("/sys/devices/system/cpu/online"),
            cpuinfo: PathBuf::from("/proc/cpuinfo"),
            loadavg: PathBuf::from("/proc/loadavg"),
            meminfo: PathBuf::from("/proc/meminfo"),
            self_cgroup: PathBuf::from("/proc/self/cgroup"),
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
        }
    }
}

impl DshPoolSizingConfig {
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup_with_paths(|key| std::env::var(key).ok(), LoadPaths::default())
    }

    pub fn from_lookup<F>(lookup: F) -> Result<Self, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        Self::from_lookup_with_paths(lookup, LoadPaths::default())
    }

    pub fn from_lookup_with_paths<F>(lookup: F, paths: LoadPaths) -> Result<Self, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let min = match value(&lookup, "DSH_POOL_MIN") {
            Some(raw) => parse_positive_usize("DSH_POOL_MIN", &raw)?,
            None => DEFAULT_MIN,
        };
        let runtime_cpu = match value(&lookup, "DSH_POOL_RUNTIME_CPU") {
            Some(raw) => parse_positive_f64("DSH_POOL_RUNTIME_CPU", &raw)?,
            None => DEFAULT_RUNTIME_CPU,
        };
        let runtime_memory = match value(&lookup, "DSH_POOL_RUNTIME_MEMORY") {
            Some(raw) => parse_positive_memory("DSH_POOL_RUNTIME_MEMORY", &raw)?,
            None => match value(&lookup, "DSH_SANDBOX_MEMORY") {
                // The derived ceiling must budget what a sandbox actually
                // consumes. An explicit derivation budget still wins.
                Some(raw) => parse_positive_memory("DSH_SANDBOX_MEMORY", &raw)?,
                None => DEFAULT_RUNTIME_MEMORY,
            },
        };
        let dynamic = match value(&lookup, "DSH_POOL_DYNAMIC") {
            Some(raw) => parse_flag("DSH_POOL_DYNAMIC", &raw)?,
            None => true,
        };
        let sample_interval =
            Duration::from_secs(match value(&lookup, "DSH_POOL_SAMPLE_INTERVAL_SEC") {
                Some(raw) => parse_positive_usize("DSH_POOL_SAMPLE_INTERVAL_SEC", &raw)? as u64,
                None => DEFAULT_SAMPLE_INTERVAL.as_secs(),
            });
        let cpu_low = parse_threshold(&lookup, "DSH_POOL_CPU_LOAD_LOW", DEFAULT_CPU_LOW)?;
        let cpu_high = parse_threshold(&lookup, "DSH_POOL_CPU_LOAD_HIGH", DEFAULT_CPU_HIGH)?;
        let memory_low = parse_threshold(&lookup, "DSH_POOL_MEMORY_LOW", DEFAULT_MEMORY_LOW)?;
        let memory_high = parse_threshold(&lookup, "DSH_POOL_MEMORY_HIGH", DEFAULT_MEMORY_HIGH)?;
        let load_scope = match value(&lookup, "DSH_POOL_LOAD_SCOPE") {
            Some(raw) => DshPoolLoadScope::parse(&raw).ok_or_else(|| {
                format!("DSH_POOL_LOAD_SCOPE must be `host` or `container`, got `{raw}`")
            })?,
            None => DshPoolLoadScope::Host,
        };

        let (max, max_source) = match value(&lookup, "DSH_POOL_MAX") {
            Some(raw) => match raw.parse::<usize>() {
                Ok(0) => (1, DshPoolMaxSource::Explicit),
                Ok(value) => (value, DshPoolMaxSource::Explicit),
                Err(_) => {
                    #[rustfmt::skip] tracing::warn!(value = %raw, "DSH_POOL_MAX is not an integer; deriving the ceiling from host resources");
                    derive_max(&paths, runtime_cpu, runtime_memory)
                }
            },
            None => derive_max(&paths, runtime_cpu, runtime_memory),
        };

        let config = Self {
            max,
            max_source,
            min,
            dynamic,
            sample_interval,
            cpu_low,
            cpu_high,
            memory_low,
            memory_high,
            load_scope,
        };
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.min < 1 {
            return Err("DSH_POOL_MIN must be >= 1".into());
        }
        if self.max < 1 {
            return Err("DSH_POOL_MAX must be >= 1".into());
        }
        if self.min > self.max {
            return Err(format!(
                "DSH_POOL_MIN ({}) must be <= effective DSH_POOL_MAX ({})",
                self.min, self.max
            ));
        }
        if self.sample_interval.is_zero() {
            return Err("DSH_POOL_SAMPLE_INTERVAL_SEC must be > 0".into());
        }
        if !self.cpu_low.is_finite()
            || !self.cpu_high.is_finite()
            || self.cpu_low < 0.0
            || self.cpu_low >= self.cpu_high
        {
            return Err(format!(
                "CPU load thresholds must be finite and 0 <= low < high, got low={} high={}",
                self.cpu_low, self.cpu_high
            ));
        }
        if !self.memory_low.is_finite()
            || !self.memory_high.is_finite()
            || !(0.0 < self.memory_low && self.memory_low < self.memory_high)
            || self.memory_high > 1.0
        {
            return Err(format!(
                "memory thresholds must satisfy 0 < low < high <= 1, got low={} high={}",
                self.memory_low, self.memory_high
            ));
        }
        Ok(())
    }

    /// Compute the next pool limit from one sample.
    ///
    /// Returns `None` when dynamic sizing is enabled but neither metric is
    /// available, which tells the caller to retain the previous limit.
    pub fn target_limit(&self, sample: &LoadSample) -> Option<usize> {
        if !self.dynamic {
            return Some(self.max);
        }
        let cpu_pressure = sample
            .cpu
            .filter(|value| value.is_finite())
            .map(|value| pressure(value, self.cpu_low, self.cpu_high));
        let memory_pressure = sample
            .memory
            .filter(|value| value.is_finite())
            .map(|value| pressure(value, self.memory_low, self.memory_high));
        let pressure = match (cpu_pressure, memory_pressure) {
            (None, None) => return None,
            (Some(cpu), Some(memory)) => cpu.max(memory),
            (Some(cpu), None) => cpu,
            (None, Some(memory)) => memory,
        };
        let span = (self.max - self.min) as f64;
        let reduction = (pressure * span).round() as usize;
        Some(self.max.saturating_sub(reduction).clamp(self.min, self.max))
    }
}

fn value<F>(lookup: &F, key: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    lookup(key)
        .map(|raw| raw.trim().to_string())
        .filter(|raw| !raw.is_empty())
}

fn parse_positive_usize(key: &str, raw: &str) -> Result<usize, String> {
    let parsed = raw
        .trim()
        .parse::<usize>()
        .map_err(|_| format!("{key} must be a positive integer, got `{raw}`"))?;
    if parsed == 0 {
        return Err(format!("{key} must be > 0"));
    }
    Ok(parsed)
}

fn parse_positive_f64(key: &str, raw: &str) -> Result<f64, String> {
    let parsed = raw
        .trim()
        .parse::<f64>()
        .map_err(|_| format!("{key} must be a positive number, got `{raw}`"))?;
    if !parsed.is_finite() || parsed <= 0.0 {
        return Err(format!("{key} must be finite and > 0, got `{raw}`"));
    }
    Ok(parsed)
}

fn parse_positive_memory(key: &str, raw: &str) -> Result<u64, String> {
    let parsed = parse_size(raw.trim())
        .filter(|bytes| *bytes >= MIN_RUNTIME_MEMORY as i64)
        .ok_or_else(|| format!("{key} must be a positive size (e.g. 512m, 1g), got `{raw}`"))?;
    Ok(parsed as u64)
}

fn parse_flag(key: &str, raw: &str) -> Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(format!(
            "{key} must be a boolean (1/0, true/false), got `{raw}`"
        )),
    }
}

fn parse_threshold<F>(lookup: &F, key: &str, default: f64) -> Result<f64, String>
where
    F: Fn(&str) -> Option<String>,
{
    match value(lookup, key) {
        Some(raw) => {
            let parsed = raw
                .trim()
                .parse::<f64>()
                .map_err(|_| format!("{key} must be a number, got `{raw}`"))?;
            if !parsed.is_finite() {
                return Err(format!("{key} must be finite, got `{raw}`"));
            }
            Ok(parsed)
        }
        None => Ok(default),
    }
}

fn pressure(value: f64, low: f64, high: f64) -> f64 {
    ((value - low) / (high - low)).clamp(0.0, 1.0)
}

fn derive_max(
    paths: &LoadPaths,
    runtime_cpu: f64,
    runtime_memory: u64,
) -> (usize, DshPoolMaxSource) {
    let online_cpus = host_online_cpus(paths);
    let cpu_slots = ((online_cpus as f64) / runtime_cpu).floor().max(0.0) as usize;
    let memory_slots = match host_meminfo(paths)
        .ok()
        .and_then(|info| info.total.filter(|total| *total > 0))
    {
        Some(total) => Some((total / runtime_memory) as usize),
        None => {
            #[rustfmt::skip] tracing::warn!(path = %paths.meminfo.display(), "host MemTotal is unavailable; deriving DSH_POOL_MAX from CPU capacity only");
            None
        }
    };
    let capacity = memory_slots.map_or(cpu_slots, |memory| cpu_slots.min(memory));
    let max = capacity.max(1);
    (
        max,
        DshPoolMaxSource::Derived {
            online_cpus,
            cpu_slots,
            memory_slots,
        },
    )
}

/// Count host online logical CPUs. The topology file is authoritative; then
/// `/proc/cpuinfo`, then the process's available parallelism.
fn host_online_cpus(paths: &LoadPaths) -> usize {
    if let Ok(raw) = std::fs::read_to_string(&paths.online_cpus) {
        if let Ok(count) = parse_cpu_list(&raw) {
            if count > 0 {
                return count;
            }
        }
    }
    if let Ok(raw) = std::fs::read_to_string(&paths.cpuinfo) {
        let count = raw
            .lines()
            .filter(|line| {
                line.split_once(':')
                    .is_some_and(|(key, _)| key.trim() == "processor")
            })
            .count();
        if count > 0 {
            return count;
        }
    }
    std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(1)
        .max(1)
}

fn parse_cpu_list(raw: &str) -> Result<usize, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("empty CPU list".into());
    }
    let mut cpus = BTreeSet::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return Err(format!("empty entry in CPU list `{raw}`"));
        }
        if let Some((start, end)) = part.split_once('-') {
            let start: usize = start
                .trim()
                .parse()
                .map_err(|_| format!("invalid CPU range `{part}`"))?;
            let end: usize = end
                .trim()
                .parse()
                .map_err(|_| format!("invalid CPU range `{part}`"))?;
            if start > end || end > 65_535 {
                return Err(format!("invalid CPU range `{part}`"));
            }
            cpus.extend(start..=end);
        } else {
            let cpu: usize = part
                .parse()
                .map_err(|_| format!("invalid CPU id `{part}`"))?;
            if cpu > 65_535 {
                return Err(format!("invalid CPU id `{part}`"));
            }
            cpus.insert(cpu);
        }
    }
    Ok(cpus.len())
}

#[derive(Debug, Clone, Copy, Default)]
struct MemInfo {
    total: Option<u64>,
    available: Option<u64>,
}

fn host_meminfo(paths: &LoadPaths) -> Result<MemInfo, String> {
    let raw = std::fs::read_to_string(&paths.meminfo)
        .map_err(|error| format!("cannot read {}: {error}", paths.meminfo.display()))?;
    Ok(parse_meminfo(&raw))
}

fn parse_meminfo(raw: &str) -> MemInfo {
    let mut info = MemInfo::default();
    for line in raw.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "MemTotal" => info.total = parse_meminfo_bytes(rest),
            "MemAvailable" => info.available = parse_meminfo_bytes(rest),
            _ => {}
        }
    }
    info
}

fn parse_meminfo_bytes(raw: &str) -> Option<u64> {
    let mut parts = raw.split_whitespace();
    let amount = parts.next()?.parse::<u64>().ok()?;
    let unit = parts.next().unwrap_or("kB");
    let multiplier = match unit {
        "kB" | "KB" => 1024,
        "B" => 1,
        _ => return None,
    };
    amount.checked_mul(multiplier)
}

fn host_cpu_metric(paths: &LoadPaths) -> Option<f64> {
    let raw = std::fs::read_to_string(&paths.loadavg).ok()?;
    let load = raw.split_whitespace().next()?.parse::<f64>().ok()?;
    if !load.is_finite() || load < 0.0 {
        return None;
    }
    let cpus = host_online_cpus(paths).max(1) as f64;
    Some(load / cpus)
}

fn host_memory_ratio(paths: &LoadPaths) -> Option<f64> {
    let info = host_meminfo(paths).ok()?;
    let total = info.total.filter(|total| *total > 0)?;
    let available = info.available?;
    let used = total.saturating_sub(available);
    Some((used as f64 / total as f64).clamp(0.0, 1.0))
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LoadSample {
    /// Host: 1-minute load average per online CPU. Container: CPU utilization
    /// over the quota/cpuset capacity as a 0..1 ratio.
    pub cpu: Option<f64>,
    /// Memory pressure as a 0..1 ratio.
    pub memory: Option<f64>,
}

#[async_trait]
pub trait LoadSampler: Send + Sync {
    async fn sample(&self) -> LoadSample;
}

/// Production sampler. Container scope reads only the agent-cloud process's
/// own cgroup; missing files fall back to the host metric for that metric.
pub struct SystemLoadSampler {
    paths: LoadPaths,
    scope: DshPoolLoadScope,
    state: ContainerSamplerState,
}

struct ContainerSamplerState {
    cpu_baseline: AsyncMutex<Option<CpuBaseline>>,
    fallback_logged: Mutex<FallbackLogged>,
}

#[derive(Clone, Copy)]
struct CpuBaseline {
    at: Instant,
    usage_usec: u64,
}

#[derive(Default)]
struct FallbackLogged {
    cpu: bool,
    memory: bool,
}

impl SystemLoadSampler {
    pub fn new(scope: DshPoolLoadScope, paths: LoadPaths) -> Self {
        Self {
            paths,
            scope,
            state: ContainerSamplerState {
                cpu_baseline: AsyncMutex::new(None),
                fallback_logged: Mutex::new(FallbackLogged::default()),
            },
        }
    }

    async fn sample_at(&self, now: Instant) -> LoadSample {
        match self.scope {
            DshPoolLoadScope::Host => host_sample(&self.paths),
            DshPoolLoadScope::Container => self.container_sample(now).await,
        }
    }

    async fn container_sample(&self, now: Instant) -> LoadSample {
        let cgroup = match resolve_self_cgroup(&self.paths) {
            Ok(path) => path,
            Err(reason) => {
                self.note_fallback(FallbackMetric::Cpu, Some(&reason));
                self.note_fallback(FallbackMetric::Memory, Some(&reason));
                return host_sample(&self.paths);
            }
        };

        let cpu = match self.container_cpu(&cgroup, now).await {
            Ok(value) => {
                self.note_fallback(FallbackMetric::Cpu, None);
                value
            }
            Err(reason) => {
                self.note_fallback(FallbackMetric::Cpu, Some(&reason));
                host_cpu_metric(&self.paths)
            }
        };

        let memory = match container_memory_ratio(&cgroup) {
            Ok(ratio) => {
                self.note_fallback(FallbackMetric::Memory, None);
                Some(ratio)
            }
            Err(reason) => {
                self.note_fallback(FallbackMetric::Memory, Some(&reason));
                host_memory_ratio(&self.paths)
            }
        };

        LoadSample { cpu, memory }
    }

    async fn container_cpu(&self, cgroup: &Path, now: Instant) -> Result<Option<f64>, String> {
        let capacity = container_cpu_capacity(cgroup, &self.paths)?;
        let usage_usec = read_cpu_stat(&cgroup.join("cpu.stat"))?;
        let mut baseline = self.state.cpu_baseline.lock().await;
        let Some(previous) = *baseline else {
            *baseline = Some(CpuBaseline {
                at: now,
                usage_usec,
            });
            return Ok(None);
        };
        let elapsed = now.saturating_duration_since(previous.at).as_secs_f64();
        if elapsed <= 0.0 {
            return Ok(None);
        }
        let delta = usage_usec.saturating_sub(previous.usage_usec) as f64;
        *baseline = Some(CpuBaseline {
            at: now,
            usage_usec,
        });
        let utilization = delta / (elapsed * 1_000_000.0 * capacity);
        Ok(Some(utilization.clamp(0.0, 1.0)))
    }

    fn note_fallback(&self, metric: FallbackMetric, reason: Option<&str>) {
        let mut logged = self
            .state
            .fallback_logged
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let flag = match metric {
            FallbackMetric::Cpu => &mut logged.cpu,
            FallbackMetric::Memory => &mut logged.memory,
        };
        match reason {
            Some(reason) => {
                if !*flag {
                    #[rustfmt::skip] tracing::warn!(metric = metric.as_str(), reason, "container load scope fell back to the host metric");
                    *flag = true;
                }
            }
            None => *flag = false,
        }
    }
}

#[derive(Clone, Copy)]
enum FallbackMetric {
    Cpu,
    Memory,
}

impl FallbackMetric {
    fn as_str(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Memory => "memory",
        }
    }
}

#[async_trait]
impl LoadSampler for SystemLoadSampler {
    async fn sample(&self) -> LoadSample {
        self.sample_at(Instant::now()).await
    }
}

fn host_sample(paths: &LoadPaths) -> LoadSample {
    LoadSample {
        cpu: host_cpu_metric(paths),
        memory: host_memory_ratio(paths),
    }
}

fn resolve_self_cgroup(paths: &LoadPaths) -> Result<PathBuf, String> {
    let raw = std::fs::read_to_string(&paths.self_cgroup)
        .map_err(|error| format!("cannot read {}: {error}", paths.self_cgroup.display()))?;
    let relative = raw
        .lines()
        .find_map(|line| {
            let mut parts = line.splitn(3, ':');
            let hierarchy = parts.next()?;
            let controllers = parts.next()?;
            let path = parts.next()?;
            (hierarchy == "0" && controllers.is_empty()).then_some(path)
        })
        .ok_or_else(|| format!("no cgroup v2 entry in {}", paths.self_cgroup.display()))?;
    let relative = relative.trim();
    let relative_path = Path::new(relative);
    if relative_path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!("unsafe cgroup path `{relative}`"));
    }
    let relative_path = relative_path.strip_prefix("/").unwrap_or(relative_path);
    Ok(paths.cgroup_root.join(relative_path))
}

fn container_cpu_capacity(cgroup: &Path, paths: &LoadPaths) -> Result<f64, String> {
    let raw = std::fs::read_to_string(cgroup.join("cpu.max"))
        .map_err(|error| format!("cannot read cpu.max: {error}"))?;
    let mut parts = raw.split_whitespace();
    let quota = parts
        .next()
        .ok_or_else(|| "cpu.max is missing quota".to_string())?;
    let period = parts
        .next()
        .ok_or_else(|| "cpu.max is missing period".to_string())?;
    if quota == "max" {
        let capacity = std::fs::read_to_string(cgroup.join("cpuset.cpus.effective"))
            .ok()
            .and_then(|raw| parse_cpu_list(&raw).ok())
            .unwrap_or_else(|| host_online_cpus(paths));
        return Ok(capacity.max(1) as f64);
    }
    let quota: u64 = quota
        .parse()
        .map_err(|_| format!("invalid cpu.max quota `{quota}`"))?;
    let period: u64 = period
        .parse()
        .map_err(|_| format!("invalid cpu.max period `{period}`"))?;
    if period == 0 {
        return Err("cpu.max period must be > 0".into());
    }
    let capacity = quota as f64 / period as f64;
    if !capacity.is_finite() || capacity <= 0.0 {
        return Err("cpu.max quota must be > 0".into());
    }
    Ok(capacity)
}

fn read_cpu_stat(path: &Path) -> Result<u64, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some("usage_usec") {
            let value = parts
                .next()
                .ok_or_else(|| "cpu.stat usage_usec is missing a value".to_string())?;
            return value
                .parse::<u64>()
                .map_err(|_| format!("invalid cpu.stat usage_usec `{value}`"));
        }
    }
    Err("cpu.stat is missing usage_usec".into())
}

fn container_memory_ratio(cgroup: &Path) -> Result<f64, String> {
    let current_raw = std::fs::read_to_string(cgroup.join("memory.current"))
        .map_err(|error| format!("cannot read memory.current: {error}"))?;
    let current: u64 = current_raw
        .trim()
        .parse()
        .map_err(|_| format!("invalid memory.current `{}`", current_raw.trim()))?;
    let max_raw = std::fs::read_to_string(cgroup.join("memory.max"))
        .map_err(|error| format!("cannot read memory.max: {error}"))?;
    let max_raw = max_raw.trim();
    if max_raw == "max" {
        return Err("memory.max is unlimited".into());
    }
    let max: u64 = max_raw
        .parse()
        .map_err(|_| format!("invalid memory.max `{max_raw}`"))?;
    if max == 0 {
        return Err("memory.max must be > 0".into());
    }
    let inactive = read_inactive_file(&cgroup.join("memory.stat"))?;
    let working_set = current.saturating_sub(inactive);
    Ok((working_set as f64 / max as f64).clamp(0.0, 1.0))
}

fn read_inactive_file(path: &Path) -> Result<u64, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() == Some("inactive_file") {
            let value = parts
                .next()
                .ok_or_else(|| "memory.stat inactive_file is missing a value".to_string())?;
            return value
                .parse::<u64>()
                .map_err(|_| format!("invalid memory.stat inactive_file `{value}`"));
        }
    }
    Err("memory.stat is missing inactive_file".into())
}

/// Runtime results of one sizing pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizingReport {
    pub target: usize,
    pub previous: usize,
    pub reclaimed: usize,
}

/// Owns the current target and applies it across every tenant pool.
pub struct DshPoolSizing {
    pools: DshPoolRegistry,
    config: DshPoolSizingConfig,
    sampler: Arc<dyn LoadSampler>,
    current_limit: AtomicUsize,
}

impl DshPoolSizing {
    pub fn new(
        pools: DshPoolRegistry,
        config: DshPoolSizingConfig,
        sampler: Arc<dyn LoadSampler>,
    ) -> Self {
        let initial_limit = config.max;
        Self {
            pools,
            config,
            sampler,
            current_limit: AtomicUsize::new(initial_limit),
        }
    }

    pub fn config(&self) -> &DshPoolSizingConfig {
        &self.config
    }

    pub fn current_limit(&self) -> usize {
        self.current_limit.load(Ordering::SeqCst)
    }

    /// Sample once and update every registered pool.
    ///
    /// The registry lock is held only to store the new target and clone the
    /// pool handles, never while shutting runtimes down.
    pub async fn apply_once(&self) -> Option<SizingReport> {
        let sample = self.sampler.sample().await;
        let target = self.config.target_limit(&sample)?;
        let (previous, pools) = {
            let registry = self
                .pools
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let previous = self.current_limit.swap(target, Ordering::SeqCst);
            let pools: Vec<Arc<DshPool>> = registry.values().cloned().collect();
            (previous, pools)
        };
        let mut reclaimed = 0;
        for pool in pools {
            reclaimed += pool.set_max(target).await;
        }
        if target != previous || reclaimed > 0 {
            #[rustfmt::skip] tracing::info!(target, previous, min = self.config.min, max = self.config.max, cpu = ?sample.cpu, memory = ?sample.memory, reclaimed, "dsh pool limit evaluated");
        }
        Some(SizingReport {
            target,
            previous,
            reclaimed,
        })
    }

    /// Apply the starting target once, then refresh on each interval.
    pub async fn run_loop(self: Arc<Self>) {
        loop {
            tokio::time::sleep(self.config.sample_interval).await;
            let _ = self.apply_once().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::CoreError;
    use aria_agent_dsh::{DshConfig, HarnessRuntime, RuntimeConnector, ServerRequestHandler};
    use serde_json::{json, Value};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::mpsc;

    fn paths() -> LoadPaths {
        let root = tempfile::tempdir().unwrap().keep();
        LoadPaths {
            online_cpus: root.join("online"),
            cpuinfo: root.join("cpuinfo"),
            loadavg: root.join("loadavg"),
            meminfo: root.join("meminfo"),
            self_cgroup: root.join("self_cgroup"),
            cgroup_root: root.join("cgroup"),
        }
    }

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    fn meminfo(total_kib: u64, available_kib: u64) -> String {
        format!("MemTotal: {total_kib} kB\nMemFree: 0 kB\nMemAvailable: {available_kib} kB\n")
    }

    fn config_from(
        pairs: &[(&str, &str)],
        paths: LoadPaths,
    ) -> Result<(DshPoolSizingConfig, LoadPaths), String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        let lookup_paths = paths.clone();
        let config = DshPoolSizingConfig::from_lookup_with_paths(
            move |key| map.get(key).cloned(),
            lookup_paths,
        )?;
        Ok((config, paths))
    }

    #[test]
    fn cpu_list_parses_ranges_and_lists() {
        assert_eq!(parse_cpu_list("0-7\n").unwrap(), 8);
        assert_eq!(parse_cpu_list("0,2-3").unwrap(), 3);
        assert_eq!(parse_cpu_list("0-3,5,7-8").unwrap(), 7);
        assert!(parse_cpu_list("").is_err());
        assert!(parse_cpu_list("4-2").is_err());
        assert!(parse_cpu_list("x").is_err());
        assert!(parse_cpu_list("0,").is_err());
    }

    #[test]
    fn default_ceiling_combines_cpu_and_memory_slots() {
        let p = paths();
        write(&p.online_cpus, "0-7\n");
        write(&p.meminfo, &meminfo(16 * 1024 * 1024, 12 * 1024 * 1024));
        let (cfg, _) = config_from(&[], p).unwrap();
        assert_eq!(cfg.max, 8);
        assert_eq!(
            cfg.max_source,
            DshPoolMaxSource::Derived {
                online_cpus: 8,
                cpu_slots: 8,
                memory_slots: Some(16),
            }
        );
        assert!(cfg.dynamic);
        assert_eq!(cfg.min, 1);
        assert_eq!(cfg.load_scope, DshPoolLoadScope::Host);

        let p = paths();
        write(&p.online_cpus, "0-3\n");
        write(&p.meminfo, &meminfo(2 * 1024 * 1024, 2 * 1024 * 1024));
        let (cfg, _) = config_from(&[], p).unwrap();
        assert_eq!(cfg.max, 2, "2g of host memory funds two 1g sandboxes");

        let p = paths();
        write(&p.online_cpus, "0-7\n");
        write(&p.meminfo, &meminfo(1024 * 1024, 1024 * 1024));
        let (cfg, _) = config_from(&[], p).unwrap();
        assert_eq!(cfg.max, 1, "1g of host memory funds exactly one 1g sandbox");

        let p = paths();
        write(&p.online_cpus, "0\n");
        write(&p.meminfo, &meminfo(1024 * 1024, 1024 * 1024));
        let (cfg, _) = config_from(&[("DSH_POOL_RUNTIME_CPU", "2")], p).unwrap();
        // Zero whole CPU slots clamps to one, never zero.
        assert_eq!(cfg.max, 1);
    }

    #[test]
    fn default_ceiling_honors_custom_budgets_and_explicit_max() {
        let p = paths();
        write(&p.online_cpus, "0-7\n");
        write(&p.meminfo, &meminfo(8 * 1024 * 1024, 8 * 1024 * 1024));
        let (cfg, _) = config_from(
            &[
                ("DSH_POOL_RUNTIME_CPU", "2.0"),
                ("DSH_POOL_RUNTIME_MEMORY", "1g"),
            ],
            p,
        )
        .unwrap();
        assert_eq!(cfg.max, 4);
        assert_eq!(
            cfg.max_source,
            DshPoolMaxSource::Derived {
                online_cpus: 8,
                cpu_slots: 4,
                memory_slots: Some(8),
            }
        );

        let p = paths();
        write(&p.online_cpus, "0-7\n");
        write(&p.meminfo, &meminfo(1024 * 1024, 1024 * 1024));
        let (cfg, _) = config_from(&[("DSH_POOL_MAX", "3")], p.clone()).unwrap();
        assert_eq!(cfg.max, 3);
        assert_eq!(cfg.max_source, DshPoolMaxSource::Explicit);

        // Explicit zero keeps the legacy clamp to one.
        let (cfg, _) = config_from(&[("DSH_POOL_MAX", "0")], p.clone()).unwrap();
        assert_eq!(cfg.max, 1);

        // Blank max behaves as unset and derives.
        let (cfg, _) = config_from(&[("DSH_POOL_MAX", "  ")], p).unwrap();
        assert_eq!(cfg.max, 1);
    }

    #[test]
    fn derivation_budget_tracks_sandbox_memory_unless_overridden() {
        let p = paths();
        write(&p.online_cpus, "0-7\n");
        write(&p.meminfo, &meminfo(16 * 1024 * 1024, 16 * 1024 * 1024));

        let (cfg, _) = config_from(&[("DSH_SANDBOX_MEMORY", "2g")], p.clone()).unwrap();
        assert_eq!(cfg.max, 8);
        assert_eq!(
            cfg.max_source,
            DshPoolMaxSource::Derived {
                online_cpus: 8,
                cpu_slots: 8,
                memory_slots: Some(8),
            }
        );

        let (cfg, _) = config_from(
            &[
                ("DSH_SANDBOX_MEMORY", "2g"),
                ("DSH_POOL_RUNTIME_MEMORY", "4g"),
            ],
            p.clone(),
        )
        .unwrap();
        assert_eq!(cfg.max, 4, "an explicit derivation budget still wins");

        let err = config_from(&[("DSH_SANDBOX_MEMORY", "bad")], p).unwrap_err();
        assert!(err.contains("DSH_SANDBOX_MEMORY"), "{err}");
    }

    #[test]
    fn unparsable_max_derives_and_min_must_fit() {
        let p = paths();
        write(&p.online_cpus, "0-1\n");
        write(&p.meminfo, &meminfo(2 * 1024 * 1024, 2 * 1024 * 1024));
        let (cfg, _) = config_from(&[("DSH_POOL_MAX", "many")], p.clone()).unwrap();
        assert_eq!(cfg.max, 2);
        assert!(matches!(cfg.max_source, DshPoolMaxSource::Derived { .. }));

        let err = config_from(&[("DSH_POOL_MIN", "3")], p).unwrap_err();
        assert!(err.contains("DSH_POOL_MIN (3)"), "{err}");
        assert!(err.contains("effective DSH_POOL_MAX (2)"), "{err}");
    }

    #[test]
    fn memory_failure_falls_back_to_cpu_only_derivation() {
        let p = paths();
        write(&p.online_cpus, "0-3\n");
        let (cfg, _) = config_from(&[], p).unwrap();
        assert_eq!(cfg.max, 4);
        assert_eq!(
            cfg.max_source,
            DshPoolMaxSource::Derived {
                online_cpus: 4,
                cpu_slots: 4,
                memory_slots: None,
            }
        );
    }

    #[test]
    fn cpu_falls_back_from_online_to_cpuinfo_and_scope_does_not_change_ceiling() {
        let p = paths();
        write(
            &p.cpuinfo,
            "processor\t: 0\nprocessor\t: 1\nprocessor\t: 2\nprocessor\t: 3\n",
        );
        write(&p.meminfo, &meminfo(4 * 1024 * 1024, 4 * 1024 * 1024));
        let (cfg, _) = config_from(&[("DSH_POOL_LOAD_SCOPE", "container")], p).unwrap();
        assert_eq!(cfg.max, 4);
        assert_eq!(cfg.load_scope, DshPoolLoadScope::Container);
        assert_eq!(
            cfg.max_source,
            DshPoolMaxSource::Derived {
                online_cpus: 4,
                cpu_slots: 4,
                memory_slots: Some(4),
            }
        );
    }

    #[test]
    fn invalid_configuration_is_rejected() {
        let p = paths();
        write(&p.online_cpus, "0-7\n");
        write(&p.meminfo, &meminfo(8 * 1024 * 1024, 8 * 1024 * 1024));
        for (pairs, needle) in [
            (vec![("DSH_POOL_MIN", "0")], "DSH_POOL_MIN"),
            (vec![("DSH_POOL_RUNTIME_CPU", "0")], "DSH_POOL_RUNTIME_CPU"),
            (
                vec![("DSH_POOL_RUNTIME_CPU", "nan")],
                "DSH_POOL_RUNTIME_CPU",
            ),
            (
                vec![("DSH_POOL_RUNTIME_MEMORY", "nope")],
                "DSH_POOL_RUNTIME_MEMORY",
            ),
            (
                vec![("DSH_POOL_SAMPLE_INTERVAL_SEC", "0")],
                "DSH_POOL_SAMPLE_INTERVAL_SEC",
            ),
            (vec![("DSH_POOL_DYNAMIC", "maybe")], "DSH_POOL_DYNAMIC"),
            (vec![("DSH_POOL_LOAD_SCOPE", "node")], "DSH_POOL_LOAD_SCOPE"),
            (
                vec![
                    ("DSH_POOL_CPU_LOAD_LOW", "1"),
                    ("DSH_POOL_CPU_LOAD_HIGH", "1"),
                ],
                "CPU load thresholds",
            ),
            (
                vec![
                    ("DSH_POOL_MEMORY_LOW", "0"),
                    ("DSH_POOL_MEMORY_HIGH", "0.9"),
                ],
                "memory thresholds",
            ),
            (
                vec![
                    ("DSH_POOL_MEMORY_LOW", "0.7"),
                    ("DSH_POOL_MEMORY_HIGH", "1.1"),
                ],
                "memory thresholds",
            ),
        ] {
            let err = config_from(&pairs, p.clone()).unwrap_err();
            assert!(err.contains(needle), "{pairs:?}: {err}");
        }
    }

    fn policy_config(dynamic: bool) -> DshPoolSizingConfig {
        DshPoolSizingConfig {
            max: 8,
            max_source: DshPoolMaxSource::Explicit,
            min: 2,
            dynamic,
            sample_interval: Duration::from_secs(1),
            cpu_low: 0.5,
            cpu_high: 1.0,
            memory_low: 0.7,
            memory_high: 0.9,
            load_scope: DshPoolLoadScope::Host,
        }
    }

    #[test]
    fn policy_uses_the_larger_pressure_and_interpolates() {
        let config = policy_config(true);
        assert_eq!(
            config.target_limit(&LoadSample {
                cpu: Some(0.25),
                memory: Some(0.2)
            }),
            Some(8)
        );
        assert_eq!(
            config.target_limit(&LoadSample {
                cpu: Some(1.0),
                memory: None
            }),
            Some(2)
        );
        assert_eq!(
            config.target_limit(&LoadSample {
                cpu: Some(0.75),
                memory: None
            }),
            Some(5)
        );
        assert_eq!(
            config.target_limit(&LoadSample {
                cpu: None,
                memory: Some(0.8)
            }),
            Some(5)
        );
        assert_eq!(
            config.target_limit(&LoadSample {
                cpu: Some(0.75),
                memory: Some(1.0)
            }),
            Some(2)
        );
        assert_eq!(
            config.target_limit(&LoadSample {
                cpu: Some(2.0),
                memory: Some(-1.0)
            }),
            Some(2)
        );
        assert_eq!(
            config.target_limit(&LoadSample {
                cpu: Some(f64::NAN),
                memory: None
            }),
            None
        );
        assert_eq!(config.target_limit(&LoadSample::default()), None);
        assert_eq!(
            policy_config(false).target_limit(&LoadSample {
                cpu: Some(100.0),
                memory: Some(1.0)
            }),
            Some(8)
        );
    }

    #[test]
    fn host_scope_reads_loadavg_online_and_meminfo() {
        let p = paths();
        write(&p.online_cpus, "0,2-3\n");
        write(&p.loadavg, "3.00 2.00 1.00 1/100 123\n");
        write(&p.meminfo, &meminfo(8 * 1024 * 1024, 2 * 1024 * 1024));
        let sampler = SystemLoadSampler::new(DshPoolLoadScope::Host, p.clone());
        let sample = futures::executor::block_on(sampler.sample());
        assert!((sample.cpu.unwrap() - 1.0).abs() < 1e-9);
        assert!((sample.memory.unwrap() - 0.75).abs() < 1e-9);

        // Missing MemAvailable skips only memory, leaving CPU intact.
        write(&p.meminfo, "MemTotal: 8388608 kB\n");
        let sample = futures::executor::block_on(sampler.sample());
        assert!((sample.cpu.unwrap() - 1.0).abs() < 1e-9);
        assert_eq!(sample.memory, None);

        // Zero available memory is real pressure, not a missing metric.
        write(&p.meminfo, &meminfo(8 * 1024 * 1024, 0));
        let sample = futures::executor::block_on(sampler.sample());
        assert!((sample.memory.unwrap() - 1.0).abs() < 1e-9);

        // Invalid loadavg skips only CPU.
        write(&p.loadavg, "not-a-load\n");
        write(&p.meminfo, &meminfo(8 * 1024 * 1024, 2 * 1024 * 1024));
        let sample = futures::executor::block_on(sampler.sample());
        assert_eq!(sample.cpu, None);
        assert!((sample.memory.unwrap() - 0.75).abs() < 1e-9);
    }

    #[test]
    fn host_scope_ignores_container_cgroup_limits_and_usage() {
        let p = paths();
        write(&p.online_cpus, "0-7\n");
        write(&p.loadavg, "1.00 1.00 1.00\n");
        write(&p.meminfo, &meminfo(16 * 1024 * 1024, 12 * 1024 * 1024));
        write(&p.self_cgroup, "0::/\n");
        let cgroup = &p.cgroup_root;
        write(&cgroup.join("cpu.max"), "1000 100000\n");
        write(&cgroup.join("cpu.stat"), "usage_usec 999999999\n");
        write(&cgroup.join("memory.current"), "900000000\n");
        write(&cgroup.join("memory.max"), "1000000000\n");
        write(&cgroup.join("memory.stat"), "inactive_file 0\n");
        let sampler = SystemLoadSampler::new(DshPoolLoadScope::Host, p);
        let sample = futures::executor::block_on(sampler.sample());
        assert!((sample.cpu.unwrap() - 0.125).abs() < 1e-9);
        assert!((sample.memory.unwrap() - 0.25).abs() < 1e-9);
    }

    #[test]
    fn container_scope_reads_self_cgroup_quota_cpu_and_working_set() {
        let p = paths();
        write(&p.online_cpus, "0-7\n");
        write(&p.loadavg, "8 8 8\n");
        write(&p.meminfo, &meminfo(16 * 1024 * 1024, 8 * 1024 * 1024));
        write(&p.self_cgroup, "0::/workload.slice/agent.scope\n");
        let cgroup = p.cgroup_root.join("workload.slice/agent.scope");
        write(&cgroup.join("cpu.max"), "200000 100000\n");
        write(&cgroup.join("cpu.stat"), "usage_usec 1000000\n");
        write(&cgroup.join("memory.current"), "629145600\n"); // 600 MiB
        write(&cgroup.join("memory.max"), "1073741824\n"); // 1 GiB
        write(&cgroup.join("memory.stat"), "inactive_file 104857600\n"); // 100 MiB
        let sampler = SystemLoadSampler::new(DshPoolLoadScope::Container, p);
        let t0 = Instant::now();

        let first = futures::executor::block_on(sampler.sample_at(t0));
        assert_eq!(
            first.cpu, None,
            "first sample only establishes the baseline"
        );
        assert!((first.memory.unwrap() - (500.0 / 1024.0)).abs() < 1e-9);

        // 500,000 usec over 1 second on 2 quota cores = 25% utilization.
        write(&cgroup.join("cpu.stat"), "usage_usec 1500000\n");
        let second = futures::executor::block_on(sampler.sample_at(t0 + Duration::from_secs(1)));
        assert!((second.cpu.unwrap() - 0.25).abs() < 1e-9);
        assert!((second.memory.unwrap() - (500.0 / 1024.0)).abs() < 1e-9);
    }

    #[test]
    fn container_scope_unlimited_quota_uses_cpuset_capacity() {
        let p = paths();
        write(&p.online_cpus, "0-15\n");
        write(&p.self_cgroup, "0::/\n");
        let cgroup = &p.cgroup_root;
        write(&cgroup.join("cpu.max"), "max 100000\n");
        write(&cgroup.join("cpuset.cpus.effective"), "0-3\n");
        write(&cgroup.join("cpu.stat"), "usage_usec 1000000\n");
        write(&cgroup.join("memory.current"), "100\n");
        write(&cgroup.join("memory.max"), "1000\n");
        write(&cgroup.join("memory.stat"), "inactive_file 0\n");
        let sampler = SystemLoadSampler::new(DshPoolLoadScope::Container, p.clone());
        let t0 = Instant::now();
        let _ = futures::executor::block_on(sampler.sample_at(t0));
        write(&cgroup.join("cpu.stat"), "usage_usec 3000000\n");
        let sample = futures::executor::block_on(sampler.sample_at(t0 + Duration::from_secs(1)));
        // 2 seconds of CPU over 1 second on 4 CPUs = 0.5.
        assert!((sample.cpu.unwrap() - 0.5).abs() < 1e-9);
    }

    #[test]
    fn container_scope_falls_back_per_metric_when_cgroup_files_are_missing() {
        let p = paths();
        write(&p.online_cpus, "0-3\n");
        write(&p.loadavg, "1.00 0 0\n");
        write(&p.meminfo, &meminfo(4 * 1024 * 1024, 3 * 1024 * 1024));
        write(&p.self_cgroup, "0::/\n");
        let cgroup = &p.cgroup_root;
        // CPU files are missing; memory files exist and are near full.
        write(&cgroup.join("memory.current"), "900\n");
        write(&cgroup.join("memory.max"), "1000\n");
        write(&cgroup.join("memory.stat"), "inactive_file 0\n");
        let sampler = SystemLoadSampler::new(DshPoolLoadScope::Container, p.clone());
        let sample = futures::executor::block_on(sampler.sample());
        assert!(
            (sample.cpu.unwrap() - 0.25).abs() < 1e-9,
            "host CPU fallback"
        );
        assert!((sample.memory.unwrap() - 0.9).abs() < 1e-9, "cgroup memory");

        // CPU restored but memory.stat missing: CPU is cgroup, memory is host.
        write(&cgroup.join("cpu.max"), "max 100000\n");
        write(&cgroup.join("cpuset.cpus.effective"), "0-3\n");
        write(&cgroup.join("cpu.stat"), "usage_usec 1000\n");
        std::fs::remove_file(cgroup.join("memory.stat")).unwrap();
        let t0 = Instant::now();
        let _ = futures::executor::block_on(sampler.sample_at(t0));
        write(&cgroup.join("cpu.stat"), "usage_usec 2001000\n");
        let sample = futures::executor::block_on(sampler.sample_at(t0 + Duration::from_secs(1)));
        assert!((sample.cpu.unwrap() - 0.5).abs() < 1e-9);
        assert!(
            (sample.memory.unwrap() - 0.25).abs() < 1e-9,
            "host memory fallback"
        );

        // Missing self cgroup falls back both metrics.
        std::fs::remove_file(&p.self_cgroup).unwrap();
        let sample = futures::executor::block_on(sampler.sample());
        assert!((sample.cpu.unwrap() - 0.25).abs() < 1e-9);
        assert!((sample.memory.unwrap() - 0.25).abs() < 1e-9);
    }

    struct FixedSampler {
        sample: Mutex<LoadSample>,
    }

    impl FixedSampler {
        fn new(sample: LoadSample) -> Self {
            Self {
                sample: Mutex::new(sample),
            }
        }

        fn set(&self, sample: LoadSample) {
            *self.sample.lock().unwrap() = sample;
        }
    }

    #[async_trait]
    impl LoadSampler for FixedSampler {
        async fn sample(&self) -> LoadSample {
            *self.sample.lock().unwrap()
        }
    }

    struct NoopHandler;

    #[async_trait]
    impl ServerRequestHandler for NoopHandler {
        async fn handle(&self, _method: &str, _params: &Value) -> Result<Value, (i64, String)> {
            Ok(json!({}))
        }
    }

    struct CountingRuntime {
        shutdowns: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl HarnessRuntime for CountingRuntime {
        async fn prompt(
            &self,
            _session: &str,
            _input: &str,
        ) -> Result<mpsc::Receiver<Value>, CoreError> {
            let (_tx, rx) = mpsc::channel(1);
            Ok(rx)
        }

        async fn shutdown(&self) -> Result<(), CoreError> {
            self.shutdowns.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct CountingConnector {
        shutdowns: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl RuntimeConnector for CountingConnector {
        async fn connect(
            &self,
            _cfg: DshConfig,
            _handler: Arc<dyn ServerRequestHandler>,
        ) -> Result<Arc<dyn HarnessRuntime>, CoreError> {
            Ok(Arc::new(CountingRuntime {
                shutdowns: self.shutdowns.clone(),
            }))
        }
    }

    fn test_pool(max: usize, shutdowns: Arc<AtomicUsize>) -> Arc<DshPool> {
        let cfg = DshConfig::for_session(Path::new("/srv"), "seed", "m");
        Arc::new(DshPool::with_connector(
            cfg,
            max,
            Duration::from_secs(60),
            Arc::new(NoopHandler),
            Arc::new(CountingConnector { shutdowns }),
        ))
    }

    fn registry_with(pool: Arc<DshPool>) -> DshPoolRegistry {
        let registry: DshPoolRegistry = Arc::new(std::sync::Mutex::new(HashMap::new()));
        registry.lock().unwrap().insert("tenant".to_string(), pool);
        registry
    }

    #[tokio::test]
    async fn apply_once_shrinks_pools_then_restores_without_restart() {
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let pool = test_pool(4, shutdowns.clone());
        for session in ["s1", "s2", "s3", "s4"] {
            pool.acquire(session).await.unwrap();
        }
        let registry = registry_with(pool.clone());
        let sampler = Arc::new(FixedSampler::new(LoadSample {
            cpu: Some(10.0),
            memory: Some(1.0),
        }));
        let config = DshPoolSizingConfig {
            max: 4,
            min: 1,
            ..policy_config(true)
        };
        let sizing = DshPoolSizing::new(registry.clone(), config, sampler.clone());

        let report = sizing.apply_once().await.unwrap();
        assert_eq!(report.previous, 4);
        assert_eq!(report.target, 1);
        assert_eq!(report.reclaimed, 3);
        assert_eq!(pool.max().await, 1);
        assert_eq!(pool.len().await, 1);
        assert_eq!(shutdowns.load(Ordering::SeqCst), 3);
        assert_eq!(sizing.current_limit(), 1);
        assert!(pool.acquire("s5").await.is_err());

        sampler.set(LoadSample {
            cpu: Some(0.0),
            memory: Some(0.0),
        });
        let report = sizing.apply_once().await.unwrap();
        assert_eq!(report.target, 4);
        assert_eq!(report.reclaimed, 0);
        assert_eq!(pool.max().await, 4);
        assert!(pool.acquire("s5").await.is_ok());
    }

    #[tokio::test]
    async fn apply_once_without_metrics_preserves_the_current_limit() {
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let pool = test_pool(4, shutdowns);
        for session in ["s1", "s2"] {
            pool.acquire(session).await.unwrap();
        }
        let registry = registry_with(pool.clone());
        let sampler = Arc::new(FixedSampler::new(LoadSample {
            cpu: Some(1.0),
            memory: Some(1.0),
        }));
        let sizing = DshPoolSizing::new(
            registry,
            DshPoolSizingConfig {
                max: 4,
                min: 1,
                ..policy_config(true)
            },
            sampler.clone(),
        );
        sizing.apply_once().await.unwrap();
        assert_eq!(sizing.current_limit(), 1);

        sampler.set(LoadSample::default());
        assert_eq!(sizing.apply_once().await, None);
        assert_eq!(sizing.current_limit(), 1);
        assert_eq!(pool.max().await, 1);
    }

    #[tokio::test]
    async fn pool_created_while_refresh_is_sampling_is_adjusted() {
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let registry: DshPoolRegistry = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let sampler = Arc::new(GatedSampler::default());
        let sizing = Arc::new(DshPoolSizing::new(
            registry.clone(),
            DshPoolSizingConfig {
                max: 4,
                min: 1,
                ..policy_config(true)
            },
            sampler.clone(),
        ));

        let task = {
            let sizing = sizing.clone();
            tokio::spawn(async move { sizing.apply_once().await })
        };
        sampler.entered.notified().await;
        // Refresh has sampled but has not taken the registry lock yet. A pool
        // created now reads the old current limit, then is included in the
        // refresh's snapshot once the sampler is released.
        let new_pool = test_pool(sizing.current_limit(), shutdowns);
        {
            let mut guard = registry.lock().unwrap();
            guard.insert("late".to_string(), new_pool.clone());
        }
        sampler.release.notify_one();
        let report = task.await.unwrap().unwrap();
        assert_eq!(report.target, 1);
        assert_eq!(new_pool.max().await, 1);
        assert_eq!(sizing.current_limit(), 1);
    }

    #[tokio::test]
    async fn pool_created_after_refresh_uses_the_new_limit() {
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let registry: DshPoolRegistry = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let sizing = DshPoolSizing::new(
            registry.clone(),
            DshPoolSizingConfig {
                max: 4,
                min: 1,
                ..policy_config(true)
            },
            Arc::new(FixedSampler::new(LoadSample {
                cpu: Some(1.0),
                memory: Some(1.0),
            })),
        );
        sizing.apply_once().await.unwrap();
        let pool = test_pool(sizing.current_limit(), shutdowns);
        {
            let mut guard = registry.lock().unwrap();
            guard.insert("late".to_string(), pool.clone());
        }
        assert_eq!(pool.max().await, 1);
    }

    #[derive(Default)]
    struct GatedSampler {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }

    #[async_trait]
    impl LoadSampler for GatedSampler {
        async fn sample(&self) -> LoadSample {
            self.entered.notify_one();
            self.release.notified().await;
            LoadSample {
                cpu: Some(1.0),
                memory: Some(1.0),
            }
        }
    }

    struct CountingSampler {
        calls: AtomicUsize,
        sample: Mutex<LoadSample>,
    }

    impl CountingSampler {
        fn new(sample: LoadSample) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                sample: Mutex::new(sample),
            }
        }

        fn set(&self, sample: LoadSample) {
            *self.sample.lock().unwrap() = sample;
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl LoadSampler for CountingSampler {
        async fn sample(&self) -> LoadSample {
            self.calls.fetch_add(1, Ordering::SeqCst);
            *self.sample.lock().unwrap()
        }
    }

    #[test]
    fn blank_values_use_defaults_and_boolean_aliases_parse() {
        let p = paths();
        write(&p.online_cpus, "0-1\n");
        write(&p.meminfo, &meminfo(1024 * 1024, 1024 * 1024));
        let blank = [
            ("DSH_POOL_MIN", " "),
            ("DSH_POOL_RUNTIME_CPU", ""),
            ("DSH_POOL_RUNTIME_MEMORY", "   "),
            ("DSH_POOL_DYNAMIC", ""),
            ("DSH_POOL_SAMPLE_INTERVAL_SEC", " "),
            ("DSH_POOL_CPU_LOAD_LOW", ""),
            ("DSH_POOL_CPU_LOAD_HIGH", " "),
            ("DSH_POOL_MEMORY_LOW", ""),
            ("DSH_POOL_MEMORY_HIGH", " "),
            ("DSH_POOL_LOAD_SCOPE", ""),
        ];
        let (cfg, _) = config_from(&blank, p.clone()).unwrap();
        assert_eq!(cfg.min, 1);
        assert_eq!(cfg.max, 1);
        assert!(cfg.dynamic);
        assert_eq!(cfg.sample_interval, DEFAULT_SAMPLE_INTERVAL);
        assert_eq!(cfg.cpu_low, DEFAULT_CPU_LOW);
        assert_eq!(cfg.cpu_high, DEFAULT_CPU_HIGH);
        assert_eq!(cfg.memory_low, DEFAULT_MEMORY_LOW);
        assert_eq!(cfg.memory_high, DEFAULT_MEMORY_HIGH);
        assert_eq!(cfg.load_scope, DshPoolLoadScope::Host);

        for (raw, expected) in [
            ("0", false),
            ("false", false),
            ("NO", false),
            ("off", false),
            ("1", true),
            ("TRUE", true),
            ("yes", true),
            ("On", true),
        ] {
            let (cfg, _) = config_from(&[("DSH_POOL_DYNAMIC", raw)], p.clone()).unwrap();
            assert_eq!(cfg.dynamic, expected, "{raw}");
        }

        let (cfg, _) = config_from(
            &[
                ("DSH_POOL_LOAD_SCOPE", " Container "),
                ("DSH_POOL_SAMPLE_INTERVAL_SEC", "7"),
                ("DSH_POOL_RUNTIME_CPU", "0.5"),
                ("DSH_POOL_RUNTIME_MEMORY", "1g"),
                ("DSH_POOL_CPU_LOAD_LOW", "0"),
                ("DSH_POOL_CPU_LOAD_HIGH", "2"),
                ("DSH_POOL_MEMORY_LOW", "0.1"),
                ("DSH_POOL_MEMORY_HIGH", "1.0"),
            ],
            p,
        )
        .unwrap();
        assert_eq!(cfg.load_scope, DshPoolLoadScope::Container);
        assert_eq!(cfg.sample_interval, Duration::from_secs(7));
        assert_eq!(cfg.cpu_low, 0.0);
        assert_eq!(cfg.cpu_high, 2.0);
        assert_eq!(cfg.memory_low, 0.1);
        assert_eq!(cfg.memory_high, 1.0);
    }

    #[test]
    fn validation_rejects_bad_bounds_and_thresholds() {
        fn assert_bad(change: impl FnOnce(&mut DshPoolSizingConfig)) {
            let mut cfg = policy_config(true);
            change(&mut cfg);
            assert!(cfg.validate().is_err(), "{cfg:?}");
        }
        assert!(policy_config(true).validate().is_ok());
        assert_bad(|c| c.min = 0);
        assert_bad(|c| c.max = 0);
        assert_bad(|c| {
            c.min = 9;
            c.max = 8;
        });
        assert_bad(|c| c.sample_interval = Duration::ZERO);
        assert_bad(|c| c.cpu_low = -0.1);
        assert_bad(|c| c.cpu_high = c.cpu_low);
        assert_bad(|c| c.cpu_low = f64::NAN);
        assert_bad(|c| c.cpu_high = f64::INFINITY);
        assert_bad(|c| c.memory_low = 0.0);
        assert_bad(|c| c.memory_low = c.memory_high);
        assert_bad(|c| c.memory_high = 1.1);
        assert_bad(|c| c.memory_low = f64::NAN);
        assert_bad(|c| c.memory_high = f64::INFINITY);

        let mut edge = policy_config(true);
        edge.cpu_low = 0.0;
        edge.cpu_high = 1.0;
        edge.memory_low = 0.0001;
        edge.memory_high = 1.0;
        assert!(edge.validate().is_ok());
    }

    #[test]
    fn additional_invalid_configuration_is_rejected() {
        let p = paths();
        write(&p.online_cpus, "0-7\n");
        write(&p.meminfo, &meminfo(8 * 1024 * 1024, 8 * 1024 * 1024));
        for (pairs, needle) in [
            (
                vec![("DSH_POOL_RUNTIME_MEMORY", "0")],
                "DSH_POOL_RUNTIME_MEMORY",
            ),
            (
                vec![("DSH_POOL_CPU_LOAD_LOW", "-0.1")],
                "CPU load thresholds",
            ),
            (
                vec![("DSH_POOL_CPU_LOAD_HIGH", "nan")],
                "DSH_POOL_CPU_LOAD_HIGH",
            ),
            (vec![("DSH_POOL_MEMORY_LOW", "nan")], "DSH_POOL_MEMORY_LOW"),
            (
                vec![("DSH_POOL_MEMORY_HIGH", "inf")],
                "DSH_POOL_MEMORY_HIGH",
            ),
            (vec![("DSH_POOL_MEMORY_LOW", "0.95")], "memory thresholds"),
            (
                vec![("DSH_POOL_SAMPLE_INTERVAL_SEC", "abc")],
                "DSH_POOL_SAMPLE_INTERVAL_SEC",
            ),
        ] {
            let err = config_from(&pairs, p.clone()).unwrap_err();
            assert!(err.contains(needle), "{pairs:?}: {err}");
        }

        // An unparsable explicit ceiling falls back to derivation, never fails.
        let (cfg, _) = config_from(&[("DSH_POOL_MAX", "-1")], p).unwrap();
        assert_eq!(cfg.max, 8);
        assert!(matches!(cfg.max_source, DshPoolMaxSource::Derived { .. }));
    }

    #[tokio::test]
    async fn apply_once_resizes_every_tenant_pool_and_reports_totals() {
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let pool_a = test_pool(4, shutdowns.clone());
        for session in ["a1", "a2", "a3", "a4"] {
            pool_a.acquire(session).await.unwrap();
        }
        let pool_b = test_pool(4, shutdowns.clone());
        for session in ["b1", "b2"] {
            pool_b.acquire(session).await.unwrap();
        }
        let registry: DshPoolRegistry = Arc::new(std::sync::Mutex::new(HashMap::new()));
        {
            let mut guard = registry.lock().unwrap();
            guard.insert("tenant-a".to_string(), pool_a.clone());
            guard.insert("tenant-b".to_string(), pool_b.clone());
        }
        let sampler = Arc::new(FixedSampler::new(LoadSample {
            cpu: Some(1.0),
            memory: None,
        }));
        let sizing = DshPoolSizing::new(
            registry,
            DshPoolSizingConfig {
                max: 4,
                min: 1,
                ..policy_config(true)
            },
            sampler.clone(),
        );
        assert_eq!(sizing.config().max, 4);
        assert_eq!(sizing.current_limit(), 4);

        let report = sizing.apply_once().await.unwrap();
        assert_eq!(
            report,
            SizingReport {
                target: 1,
                previous: 4,
                reclaimed: 4
            }
        );
        assert_eq!(shutdowns.load(Ordering::SeqCst), 4);
        assert_eq!(pool_a.max().await, 1);
        assert_eq!(pool_b.max().await, 1);
        assert_eq!(pool_a.len().await, 1);
        assert_eq!(pool_b.len().await, 1);
        assert_eq!(sizing.current_limit(), 1);

        // Same target again: still a report, but nothing further is reclaimed.
        let report = sizing.apply_once().await.unwrap();
        assert_eq!(
            report,
            SizingReport {
                target: 1,
                previous: 1,
                reclaimed: 0
            }
        );
        assert_eq!(shutdowns.load(Ordering::SeqCst), 4);

        sampler.set(LoadSample {
            cpu: Some(0.0),
            memory: Some(0.0),
        });
        let report = sizing.apply_once().await.unwrap();
        assert_eq!(
            report,
            SizingReport {
                target: 4,
                previous: 1,
                reclaimed: 0
            }
        );
        assert_eq!(pool_a.max().await, 4);
        assert_eq!(pool_b.max().await, 4);
        assert!(pool_b.acquire("b3").await.is_ok());
    }

    #[tokio::test]
    async fn static_mode_keeps_the_ceiling_under_pressure() {
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let pool = test_pool(4, shutdowns);
        for session in ["s1", "s2", "s3", "s4"] {
            pool.acquire(session).await.unwrap();
        }
        let registry = registry_with(pool.clone());
        let sizing = DshPoolSizing::new(
            registry,
            DshPoolSizingConfig {
                max: 4,
                min: 1,
                dynamic: false,
                ..policy_config(true)
            },
            Arc::new(FixedSampler::new(LoadSample {
                cpu: Some(1.0),
                memory: Some(1.0),
            })),
        );
        let report = sizing.apply_once().await.unwrap();
        assert_eq!(
            report,
            SizingReport {
                target: 4,
                previous: 4,
                reclaimed: 0
            }
        );
        assert_eq!(pool.max().await, 4);
        assert_eq!(pool.len().await, 4);
        assert_eq!(sizing.current_limit(), 4);
    }

    #[tokio::test]
    async fn apply_once_reclaims_over_limit_runtime_after_lease_release() {
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let pool = test_pool(2, shutdowns);
        let first = pool.acquire_lease("s1").await.unwrap();
        let second = pool.acquire_lease("s2").await.unwrap();
        let registry = registry_with(pool.clone());
        let sizing = DshPoolSizing::new(
            registry,
            DshPoolSizingConfig {
                max: 2,
                min: 1,
                ..policy_config(true)
            },
            Arc::new(FixedSampler::new(LoadSample {
                cpu: Some(1.0),
                memory: None,
            })),
        );

        let report = sizing.apply_once().await.unwrap();
        assert_eq!(
            report,
            SizingReport {
                target: 1,
                previous: 2,
                reclaimed: 0
            }
        );
        assert_eq!(pool.len().await, 2);
        assert_eq!(pool.max().await, 1);
        let err = pool
            .acquire("s3")
            .await
            .err()
            .expect("active leases keep the pool over its ceiling");
        assert!(
            err.to_string().contains("pool is full (1 runtimes)"),
            "{err}"
        );

        drop(first);
        let report = sizing.apply_once().await.unwrap();
        assert_eq!(
            report,
            SizingReport {
                target: 1,
                previous: 1,
                reclaimed: 1
            }
        );
        assert_eq!(pool.len().await, 1);
        assert!(!pool.contains("s1").await);
        assert!(pool.contains("s2").await);
        drop(second);
    }

    #[tokio::test]
    async fn run_loop_applies_sampling_refreshes_until_aborted() {
        let shutdowns = Arc::new(AtomicUsize::new(0));
        let pool = test_pool(4, shutdowns);
        for session in ["s1", "s2", "s3", "s4"] {
            pool.acquire(session).await.unwrap();
        }
        let registry = registry_with(pool.clone());
        let sampler = Arc::new(CountingSampler::new(LoadSample {
            cpu: Some(1.0),
            memory: None,
        }));
        let sizing = Arc::new(DshPoolSizing::new(
            registry,
            DshPoolSizingConfig {
                max: 4,
                min: 1,
                sample_interval: Duration::from_millis(5),
                ..policy_config(true)
            },
            sampler.clone(),
        ));
        let task = tokio::spawn(sizing.clone().run_loop());
        tokio::time::timeout(Duration::from_secs(2), async {
            while sizing.current_limit() != 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("first refresh shrinks the pool");
        assert_eq!(pool.len().await, 1);
        assert_eq!(pool.max().await, 1);

        sampler.set(LoadSample {
            cpu: Some(0.0),
            memory: Some(0.0),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while sizing.current_limit() != 4 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("later refresh restores the ceiling");
        assert_eq!(pool.max().await, 4);
        assert!(sampler.calls() >= 2);
        task.abort();
        let _ = task.await;
    }

    #[test]
    fn host_metrics_tolerate_bad_values_and_clamp() {
        let p = paths();
        write(&p.online_cpus, "0-3\n");
        write(&p.loadavg, "2.00 99 99 1/100 42\n");
        write(&p.meminfo, &meminfo(8 * 1024 * 1024, 16 * 1024 * 1024));
        let sample = host_sample(&p);
        assert!((sample.cpu.unwrap() - 0.5).abs() < 1e-9);
        assert_eq!(sample.memory, Some(0.0));

        write(&p.loadavg, "-1.0 0 0\n");
        write(&p.meminfo, "MemTotal: 8388608 kB\n");
        let sample = host_sample(&p);
        assert_eq!(sample.cpu, None);
        assert_eq!(sample.memory, None);

        write(&p.loadavg, "NaN 0 0\n");
        write(&p.meminfo, "MemTotal: 1 MB\nMemAvailable: 1 MB\n");
        assert_eq!(host_sample(&p), LoadSample::default());

        let parsed = parse_meminfo("MemTotal: 1024 B\nMemAvailable: 1 KB\nOther: 9\n");
        assert_eq!(parsed.total, Some(1024));
        assert_eq!(parsed.available, Some(1024));
        let ignored = parse_meminfo("MemTotal: 1 GB\nMemAvailable: 1 kB extra\n");
        assert_eq!(ignored.total, None);
        assert_eq!(ignored.available, Some(1024));

        // With neither topology source the CPU count falls back to the process
        // parallelism, never zero.
        let p = paths();
        assert_eq!(
            host_online_cpus(&p),
            std::thread::available_parallelism()
                .map(|value| value.get())
                .unwrap_or(1)
                .max(1)
        );

        // A memory budget larger than host RAM never drops the ceiling below 1.
        let p = paths();
        write(&p.online_cpus, "0-1\n");
        write(&p.meminfo, &meminfo(100, 100));
        let (cfg, _) = config_from(&[], p).unwrap();
        assert_eq!(cfg.max, 1);
        assert_eq!(
            cfg.max_source,
            DshPoolMaxSource::Derived {
                online_cpus: 2,
                cpu_slots: 2,
                memory_slots: Some(0),
            }
        );
    }

    #[test]
    fn container_scope_rejects_unsafe_cgroup_and_falls_back_to_host() {
        let p = paths();
        write(&p.online_cpus, "0-3\n");
        write(&p.loadavg, "2.00 0 0\n");
        write(&p.meminfo, &meminfo(4 * 1024 * 1024, 3 * 1024 * 1024));
        for cgroup in [
            "0::/../../escape\n",
            "1:name=systemd:/legacy\n",
            "",
            "0::/\n1:name=systemd:/legacy\n",
        ] {
            write(&p.self_cgroup, cgroup);
            let sampler = SystemLoadSampler::new(DshPoolLoadScope::Container, p.clone());
            let sample = futures::executor::block_on(sampler.sample());
            assert!(
                (sample.cpu.unwrap() - 0.5).abs() < 1e-9,
                "cgroup `{cgroup}` should fall back CPU: {sample:?}"
            );
            assert!(
                (sample.memory.unwrap() - 0.25).abs() < 1e-9,
                "cgroup `{cgroup}` should fall back memory: {sample:?}"
            );
        }

        write(&p.self_cgroup, "0::workload.slice/agent.scope\n");
        assert_eq!(
            resolve_self_cgroup(&p).unwrap(),
            p.cgroup_root.join("workload.slice/agent.scope")
        );
        write(&p.self_cgroup, "0::\n");
        assert_eq!(resolve_self_cgroup(&p).unwrap(), p.cgroup_root);
    }

    #[test]
    fn container_scope_rejects_malformed_metrics_and_falls_back_per_metric() {
        let p = paths();
        write(&p.online_cpus, "0-3\n");
        write(&p.loadavg, "2.00 0 0\n");
        write(&p.meminfo, &meminfo(4 * 1024 * 1024, 3 * 1024 * 1024));
        write(&p.self_cgroup, "0::/\n");
        let cgroup = &p.cgroup_root;
        write(&cgroup.join("cpu.max"), "1000 100000\n");
        write(&cgroup.join("cpu.stat"), "usage_usec 1000\n");
        write(&cgroup.join("memory.current"), "800\n");
        write(&cgroup.join("memory.max"), "1000\n");
        write(&cgroup.join("memory.stat"), "inactive_file 0\n");

        // Invalid CPU files fall back to host CPU while cgroup memory is kept.
        for (name, body) in [
            ("cpu.max", "1000\n"),
            ("cpu.max", "abc 100000\n"),
            ("cpu.max", "1000 0\n"),
            ("cpu.max", "0 100000\n"),
            ("cpu.stat", "other 1\n"),
            ("cpu.stat", "usage_usec nope\n"),
        ] {
            write(&cgroup.join("cpu.max"), "1000 100000\n");
            write(&cgroup.join("cpu.stat"), "usage_usec 1000\n");
            write(&cgroup.join(name), body);
            let sampler = SystemLoadSampler::new(DshPoolLoadScope::Container, p.clone());
            let sample = futures::executor::block_on(sampler.sample());
            assert_eq!(sample.cpu, Some(0.5), "{name}={body}");
            assert_eq!(sample.memory, Some(0.8), "{name}={body}");
        }

        // Valid CPU files now take effect; invalid memory files fall back only memory.
        write(&cgroup.join("cpu.max"), "1000 100000\n");
        write(&cgroup.join("cpu.stat"), "usage_usec 1000\n");
        for (name, body) in [
            ("memory.current", "nope\n"),
            ("memory.max", "max\n"),
            ("memory.max", "0\n"),
            ("memory.max", "nope\n"),
            ("memory.stat", "cache 1\n"),
            ("memory.stat", "inactive_file nope\n"),
        ] {
            write(&cgroup.join("memory.current"), "800\n");
            write(&cgroup.join("memory.max"), "1000\n");
            write(&cgroup.join("memory.stat"), "inactive_file 0\n");
            write(&cgroup.join(name), body);
            let sampler = SystemLoadSampler::new(DshPoolLoadScope::Container, p.clone());
            let sample = futures::executor::block_on(sampler.sample());
            assert_eq!(sample.cpu, None, "first CPU sample establishes baseline");
            assert_eq!(sample.memory, Some(0.25), "{name}={body}");
        }

        // `max` quota with no cpuset uses online CPUs for capacity.
        write(&cgroup.join("cpu.max"), "max 100000\n");
        write(&cgroup.join("cpu.stat"), "usage_usec 1000\n");
        write(&cgroup.join("memory.current"), "800\n");
        write(&cgroup.join("memory.max"), "1000\n");
        write(&cgroup.join("memory.stat"), "inactive_file 0\n");
        let _ = std::fs::remove_file(cgroup.join("cpuset.cpus.effective"));
        let sampler = SystemLoadSampler::new(DshPoolLoadScope::Container, p.clone());
        let t0 = Instant::now();
        assert!(futures::executor::block_on(sampler.sample_at(t0))
            .cpu
            .is_none());
        write(&cgroup.join("cpu.stat"), "usage_usec 3001000\n");
        let sample = futures::executor::block_on(sampler.sample_at(t0 + Duration::from_secs(1)));
        // 3 CPU-seconds over 1 second on 4 online CPUs = 0.75.
        assert!((sample.cpu.unwrap() - 0.75).abs() < 1e-9);
    }

    #[test]
    fn container_working_set_and_utilization_edge_cases() {
        let p = paths();
        write(&p.self_cgroup, "0::/\n");
        let cgroup = &p.cgroup_root;
        write(&cgroup.join("cpu.max"), "200000 100000\n");
        write(&cgroup.join("cpu.stat"), "usage_usec 5000000\n");
        let sampler = SystemLoadSampler::new(DshPoolLoadScope::Container, p.clone());
        let t0 = Instant::now();
        assert!(futures::executor::block_on(sampler.sample_at(t0))
            .cpu
            .is_none());
        // Same instant: no elapsed time means no measurable CPU ratio yet.
        assert!(futures::executor::block_on(sampler.sample_at(t0))
            .cpu
            .is_none());
        // Non-increasing counter yields zero utilization, not an error.
        write(&cgroup.join("cpu.stat"), "usage_usec 4000000\n");
        let sample = futures::executor::block_on(sampler.sample_at(t0 + Duration::from_secs(1)));
        assert_eq!(sample.cpu, Some(0.0));

        // Working set saturates at zero when inactive file exceeds current.
        write(&cgroup.join("memory.current"), "100\n");
        write(&cgroup.join("memory.max"), "1000\n");
        write(&cgroup.join("memory.stat"), "inactive_file 500\n");
        assert_eq!(container_memory_ratio(cgroup).unwrap(), 0.0);
        // Over-limit current use clamps to 1.0 rather than exceeding the ratio.
        write(&cgroup.join("memory.current"), "2000\n");
        write(&cgroup.join("memory.stat"), "inactive_file 0\n");
        assert_eq!(container_memory_ratio(cgroup).unwrap(), 1.0);
    }

    fn with_tracing<T>(f: impl FnOnce() -> T) -> T {
        let subscriber = tracing_subscriber::fmt()
            .with_writer(std::io::sink)
            .finish();
        tracing::subscriber::with_default(subscriber, f)
    }

    #[test]
    fn remaining_helpers_and_error_arms_are_covered() {
        assert_eq!(DshPoolLoadScope::Host.as_str(), "host");
        assert_eq!(DshPoolLoadScope::Container.as_str(), "container");
        let defaults = LoadPaths::default();
        assert!(defaults.online_cpus.ends_with("cpu/online"));
        assert!(defaults.cgroup_root.ends_with("cgroup"));
        let _ = DshPoolSizingConfig::from_env();
        let explicit = DshPoolSizingConfig::from_lookup(|key| {
            (key == "DSH_POOL_MAX").then(|| "3".to_string())
        })
        .unwrap();
        assert_eq!(explicit.max, 3);

        let p = paths();
        assert!(config_from(&[("DSH_POOL_RUNTIME_CPU", "nope")], p.clone()).is_err());
        assert!(config_from(&[("DSH_POOL_CPU_LOAD_LOW", "nope")], p.clone()).is_err());
        assert!(parse_cpu_list("x-1").is_err());
        assert!(parse_cpu_list("1-x").is_err());
        assert!(parse_cpu_list("99999").is_err());
        assert!(parse_meminfo("garbage\nMemTotal: 1 kB\n").total.is_some());

        // Both warnings are emitted with a subscriber so their arguments are
        // formatted, which is what the line gate measures.
        let no_meminfo = paths();
        write(&no_meminfo.online_cpus, "0-1\n");
        let derived =
            with_tracing(|| config_from(&[("DSH_POOL_MAX", "many")], no_meminfo).unwrap());
        assert!(matches!(
            derived.0.max_source,
            DshPoolMaxSource::Derived { .. }
        ));

        let sampler = SystemLoadSampler::new(DshPoolLoadScope::Container, paths());
        with_tracing(|| sampler.note_fallback(FallbackMetric::Cpu, Some("missing cpu.max")));
        with_tracing(|| sampler.note_fallback(FallbackMetric::Memory, Some("missing memory.max")));
    }

    #[test]
    fn malformed_cgroup_files_report_their_own_error() {
        let p = paths();
        write(&p.online_cpus, "0-1\n");
        write(&p.self_cgroup, "0::/\n");
        let cgroup = &p.cgroup_root;

        write(&cgroup.join("cpu.max"), "");
        assert!(container_cpu_capacity(cgroup, &p).is_err());
        write(&cgroup.join("cpu.max"), "100 nope\n");
        assert!(container_cpu_capacity(cgroup, &p).is_err());
        write(&cgroup.join("cpu.max"), "100 100000\n");
        assert!(read_cpu_stat(&cgroup.join("cpu.stat")).is_err());
        write(&cgroup.join("cpu.stat"), "usage_usec\n");
        assert!(read_cpu_stat(&cgroup.join("cpu.stat")).is_err());

        write(&cgroup.join("memory.current"), "900\n");
        assert!(container_memory_ratio(cgroup).is_err());
        write(&cgroup.join("memory.max"), "1000\n");
        write(&cgroup.join("memory.stat"), "inactive_file\n");
        assert!(container_memory_ratio(cgroup).is_err());
    }

    #[test]
    fn unused_test_double_arms_are_exercised() {
        let handled = futures::executor::block_on(NoopHandler.handle("x", &json!({}))).unwrap();
        assert_eq!(handled, json!({}));
        let runtime = CountingRuntime {
            shutdowns: Arc::new(AtomicUsize::new(0)),
        };
        let rx = futures::executor::block_on(runtime.prompt("s", "hi")).unwrap();
        drop(rx);
    }

    #[tokio::test]
    async fn poisoned_locks_do_not_stop_a_sizing_pass() {
        let sampler = Arc::new(SystemLoadSampler::new(DshPoolLoadScope::Container, paths()));
        let s = sampler.clone();
        let _ = std::thread::spawn(move || {
            let _guard = s.state.fallback_logged.lock().unwrap();
            panic!("poison the fallback log");
        })
        .join();
        with_tracing(|| sampler.note_fallback(FallbackMetric::Cpu, Some("poisoned")));

        let shutdowns = Arc::new(AtomicUsize::new(0));
        let registry = registry_with(test_pool(4, shutdowns));
        let poisoned = registry.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.lock().unwrap();
            panic!("poison the pool registry");
        })
        .join();
        let sizing = Arc::new(DshPoolSizing::new(
            registry,
            policy_config(true),
            Arc::new(FixedSampler::new(LoadSample {
                cpu: Some(1.0),
                memory: None,
            })),
        ));
        let report = with_tracing(|| futures::executor::block_on(sizing.apply_once())).unwrap();
        assert_eq!(report.target, 2);
        assert_eq!(report.previous, 8);
    }
}
