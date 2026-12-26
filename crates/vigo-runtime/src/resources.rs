//! Resident capacity respects Linux memory controllers. Swap is not RAM.
#[cfg(feature = "standalone")]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{
    fs,
    path::{Component, Path, PathBuf},
    sync::LazyLock,
};

fn ancestors(root: &Path, relative: &str) -> Vec<PathBuf> {
    let relative = Path::new(relative.trim_start_matches('/'));
    if relative
        .components()
        .any(|p| matches!(p, Component::ParentDir | Component::Prefix(_)))
    {
        return vec![];
    }
    let mut path = root.join(relative);
    let mut out = vec![];
    loop {
        out.push(path.clone());
        if path == root || !path.pop() {
            break;
        }
    }
    out
}
fn read(path: &Path) -> String {
    use std::io::Read;
    let mut value = String::new();
    if let Ok(file) = fs::File::open(path) {
        let _ = file.take(1 << 16).read_to_string(&mut value);
    }
    value
}
/// The memory controllers this process belongs to and their ancestors, each
/// with whether it is a legacy (version 1) one.
fn controllers(root: &Path, membership: &str) -> Vec<(PathBuf, bool)> {
    let mut paths = vec![(root.to_path_buf(), false), (root.join("memory"), true)];
    for line in membership.lines() {
        let fields: Vec<_> = line.splitn(3, ':').collect();
        if fields.len() != 3 {
            continue;
        }
        if fields[1].is_empty() {
            paths.extend(ancestors(root, fields[2]).into_iter().map(|p| (p, false)));
        } else if fields[1].split(',').any(|s| s == "memory") {
            paths.extend(
                ancestors(&root.join("memory"), fields[2])
                    .into_iter()
                    .map(|p| (p, true)),
            );
        }
    }
    paths
}
fn limit(controller: &Path, legacy: bool) -> Option<usize> {
    let names = if legacy {
        &["memory.limit_in_bytes"][..]
    } else {
        &["memory.max", "memory.high"][..]
    };
    names
        .iter()
        .filter_map(|name| read(&controller.join(name)).trim().parse().ok())
        .min()
}
/// The number after `name` in a file of one name and number per line.
fn entry(text: &str, name: &str) -> Option<usize> {
    text.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        (fields.next()? == name).then(|| fields.next()?.parse().ok())?
    })
}
fn capacity(root: &Path, membership: &str, meminfo: &str) -> Option<usize> {
    let machine = entry(meminfo, "MemTotal:").and_then(|kib| kib.checked_mul(1024));
    controllers(root, membership)
        .iter()
        .filter_map(|(path, legacy)| limit(path, *legacy))
        .chain(machine)
        .min()
}
/// What is unused under every limit, and what the kernel can take back from
/// its file cache.
#[cfg(any(feature = "standalone", test))]
fn available(root: &Path, membership: &str, meminfo: &str) -> Option<usize> {
    let machine = entry(meminfo, "MemAvailable:").and_then(|kib| kib.checked_mul(1024));
    controllers(root, membership)
        .iter()
        .filter_map(|(path, legacy)| {
            let limit = limit(path, *legacy)?;
            let (usage, prefix) = if *legacy {
                ("memory.usage_in_bytes", "total_")
            } else {
                ("memory.current", "")
            };
            let used: usize = read(&path.join(usage)).trim().parse().ok()?;
            let stat = read(&path.join("memory.stat"));
            let files = ["active_file", "inactive_file"]
                .iter()
                .filter_map(|name| entry(&stat, &format!("{prefix}{name}")))
                .sum();
            Some(limit.saturating_sub(used.saturating_sub(files)))
        })
        .chain(machine)
        .min()
}
/// How many threads are preparing data at the moment.
#[cfg(feature = "standalone")]
static PREPARING: AtomicUsize = AtomicUsize::new(0);
/// Whether large blocks are likely to serve only while data is prepared.
#[cfg(feature = "standalone")]
pub fn preparing() -> bool {
    PREPARING.load(Ordering::Relaxed) != 0
}
/// Marks the preparation of a timetable or a network until it is dropped.
#[cfg(feature = "standalone")]
pub(crate) struct Preparation(());
#[cfg(feature = "standalone")]
impl Preparation {
    pub(crate) fn begin() -> Self {
        PREPARING.fetch_add(1, Ordering::Relaxed);
        Self(())
    }
}
#[cfg(feature = "standalone")]
impl Drop for Preparation {
    fn drop(&mut self) {
        PREPARING.fetch_sub(1, Ordering::Relaxed);
    }
}
static MEMORY: LazyLock<Option<usize>> = LazyLock::new(|| {
    if cfg!(target_os = "linux") {
        capacity(
            Path::new("/sys/fs/cgroup"),
            &read(Path::new("/proc/self/cgroup")),
            &read(Path::new("/proc/meminfo")),
        )
    } else {
        None
    }
});
pub(crate) fn memory_capacity() -> Option<usize> {
    *MEMORY
}
/// The memory this process can still take, read now. `None` where the system
/// does not report it (macOS, Windows).
#[cfg(feature = "standalone")]
pub(crate) fn memory_available() -> Option<usize> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    available(
        Path::new("/sys/fs/cgroup"),
        &read(Path::new("/proc/self/cgroup")),
        &read(Path::new("/proc/meminfo")),
    )
}
/// How many workers like this one the service runs. Each loads its own City,
/// and the machine's memory is for all of them.
#[cfg(feature = "standalone")]
static WORKERS: AtomicUsize = AtomicUsize::new(1);
#[cfg(feature = "standalone")]
pub(crate) fn share_among(workers: usize) {
    WORKERS.store(workers.max(1), Ordering::Relaxed);
}
/// What this process may take for its own convenience, such as another cached
/// timetable, so that every worker can do the same.
#[cfg(feature = "standalone")]
pub(crate) fn memory_share() -> Option<usize> {
    memory_available().map(|left| left / WORKERS.load(Ordering::Relaxed))
}
#[cfg(feature = "standalone")]
pub(crate) fn cache_share(default: usize, divisor: usize) -> usize {
    cache_budget(default, divisor) / WORKERS.load(Ordering::Relaxed)
}
pub(crate) fn cache_budget(default: usize, divisor: usize) -> usize {
    memory_capacity().map_or(default, |bytes| default.min(bytes / divisor))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_controller_limits_ignore_swap_and_unlimited_leaf() {
        let root = std::env::temp_dir().join(format!("vigo-resource-test-{}", std::process::id()));
        fs::create_dir_all(root.join("parent/worker")).unwrap();
        fs::write(root.join("parent/worker/memory.max"), "max").unwrap();
        fs::write(root.join("parent/memory.max"), "2147483648").unwrap();
        fs::write(root.join("parent/memory.high"), "1073741824").unwrap();
        fs::write(root.join("parent/worker/memory.swap.max"), "68719476736").unwrap();
        assert_eq!(
            capacity(&root, "0::/parent/worker", "MemTotal: 67108864 kB"),
            Some(1073741824)
        );
        fs::write(root.join("parent/memory.high"), "0").unwrap();
        assert_eq!(
            capacity(&root, "0::/parent/worker", "MemTotal: 67108864 kB"),
            Some(0)
        );
        assert!(ancestors(&root, "/../../outside").is_empty());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn legacy_controller_limits_large_host() {
        let root = std::env::temp_dir().join(format!("vigo-resource-v1-{}", std::process::id()));
        fs::create_dir_all(root.join("memory/group")).unwrap();
        fs::write(root.join("memory/memory.limit_in_bytes"), "2147483648").unwrap();
        fs::write(
            root.join("memory/group/memory.limit_in_bytes"),
            "9223372036854771712",
        )
        .unwrap();
        assert_eq!(
            capacity(&root, "3:memory:/group", "MemTotal: 67108864 kB"),
            Some(2147483648)
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn available_memory_is_the_least_left_under_any_limit() {
        let root = std::env::temp_dir().join(format!("vigo-resource-left-{}", std::process::id()));
        fs::create_dir_all(root.join("parent/worker")).unwrap();
        let write = |name: &str, value: &str| fs::write(root.join(name), value).unwrap();
        // 300 MiB of 512 are used, 100 of them by files that can go.
        write("parent/memory.max", "536870912");
        write("parent/memory.current", "314572800");
        write(
            "parent/memory.stat",
            "anon 209715200\nfile 104857600\ninactive_file 73400320\nactive_file 31457280\n",
        );
        write("parent/worker/memory.max", "max");
        write("parent/worker/memory.current", "314572800");
        let left = |meminfo| available(&root, "0::/parent/worker", meminfo);
        assert_eq!(left("MemAvailable: 8388608 kB"), Some(312 << 20));
        assert_eq!(left("MemAvailable: 102400 kB"), Some(100 << 20));
        write("parent/memory.current", "734003200");
        assert_eq!(left("MemAvailable: 8388608 kB"), Some(0));
        fs::remove_dir_all(&root).unwrap();

        fs::create_dir_all(root.join("memory/group")).unwrap();
        write("memory/group/memory.limit_in_bytes", "536870912");
        write("memory/group/memory.usage_in_bytes", "314572800");
        write(
            "memory/group/memory.stat",
            "inactive_file 1\ntotal_inactive_file 104857600\ntotal_active_file 0\n",
        );
        assert_eq!(available(&root, "3:memory:/group", ""), Some(312 << 20));
        assert_eq!(available(&root, "3:cpu:/group", ""), None);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn unknown_capacity_preserves_defaults() {
        assert_eq!(
            capacity(Path::new("/nonexistent-vigo-cgroup"), "bad", "bad"),
            None
        );
    }
}
