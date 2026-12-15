//! Linux host telemetry: CPU model/flags, scheduler affinity, cgroup v1/v2 CPU quota, loadavg, and uname.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CStr,
    fs,
    path::{Component, Path, PathBuf},
};

/// Snapshot of host hardware and scheduling constraints recorded alongside measurements.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostInfo {
    pub platform: String,
    pub hostname: String,
    pub arch: String,
    pub cpu: String,
    pub flags: Option<String>,
    pub affinity: Vec<usize>,
    pub affinity_count: usize,
    pub cpu_quota: Option<f64>,
    pub loadavg_start: [f64; 3],
}

pub fn collect_host_info() -> Result<HostInfo> {
    let [sysname, nodename, release, _version, machine] = uname_strings()?;
    let cpuinfo = first_cpuinfo_stanza().unwrap_or_default();
    let fields = parse_cpuinfo_fields(&cpuinfo);
    let cpu = fields
        .get("model name")
        .or_else(|| fields.get("CPU part"))
        .cloned()
        .unwrap_or_else(|| machine.clone());
    let flags = fields.get("flags").or_else(|| fields.get("Features")).cloned();
    let affinity = sched_affinity()?;
    let affinity_count = affinity.len();
    let cpu_quota = cpu_quota(Path::new("/proc/self"));
    let loadavg_start = loadavg()?;
    Ok(HostInfo {
        platform: format!("{sysname}-{release}-{machine}"),
        hostname: nodename,
        arch: machine,
        cpu,
        flags,
        affinity,
        affinity_count,
        cpu_quota,
        loadavg_start,
    })
}

pub fn first_cpuinfo_stanza() -> Result<String> {
    let text = fs::read_to_string("/proc/cpuinfo").context("failed to read /proc/cpuinfo")?;
    Ok(text.split("\n\n").next().unwrap_or_default().to_owned())
}

fn parse_cpuinfo_fields(stanza: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in stanza.lines() {
        if let Some((k, v)) = line.split_once(':') {
            map.insert(k.trim().to_owned(), v.trim().to_owned());
        }
    }
    map
}

pub fn smt_active() -> Result<String> {
    let text = fs::read_to_string("/sys/devices/system/cpu/smt/active")
        .context("failed to read /sys/devices/system/cpu/smt/active")?;
    Ok(text.trim().to_owned())
}

pub fn uname_strings() -> Result<[String; 5]> {
    #[cfg(unix)]
    {
        // SAFETY: `utsname` is a plain C struct initialized by `uname`.
        let mut uts = unsafe { std::mem::zeroed::<libc::utsname>() };
        // SAFETY: valid pointer to `uts`.
        let rc = unsafe { libc::uname(&mut uts) };
        ensure!(rc == 0, "uname failed: {}", std::io::Error::last_os_error());
        let to_str = |buf: &[libc::c_char]| -> String {
            // SAFETY: kernel NUL-terminates every utsname field.
            unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().into_owned()
        };
        Ok([
            to_str(&uts.sysname),
            to_str(&uts.nodename),
            to_str(&uts.release),
            to_str(&uts.version),
            to_str(&uts.machine),
        ])
    }
    #[cfg(not(unix))]
    {
        Ok([
            std::env::consts::OS.to_owned(),
            String::new(),
            String::new(),
            String::new(),
            std::env::consts::ARCH.to_owned(),
        ])
    }
}

pub fn sched_affinity() -> Result<Vec<usize>> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `cpu_set_t` is POD initialized by `CPU_ZERO`.
        let mut set = unsafe { std::mem::zeroed::<libc::cpu_set_t>() };
        // SAFETY: valid `cpu_set_t`.
        unsafe { libc::CPU_ZERO(&mut set) };
        // SAFETY: pid 0 queries the current thread's affinity mask.
        let rc = unsafe { libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) };
        ensure!(rc == 0, "sched_getaffinity failed: {}", std::io::Error::last_os_error());
        let mut cpus = Vec::new();
        for cpu in 0..libc::CPU_SETSIZE as usize {
            // SAFETY: `cpu < CPU_SETSIZE`.
            if unsafe { libc::CPU_ISSET(cpu, &set) } {
                cpus.push(cpu);
            }
        }
        Ok(cpus)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let n = std::thread::available_parallelism().map(usize::from).unwrap_or(1);
        Ok((0..n).collect())
    }
}

pub fn loadavg() -> Result<[f64; 3]> {
    #[cfg(unix)]
    {
        let mut avg = [0.0f64; 3];
        // SAFETY: writes up to 3 f64 entries.
        let rc = unsafe { libc::getloadavg(avg.as_mut_ptr(), 3) };
        ensure!(rc == 3, "getloadavg failed");
        Ok(avg)
    }
    #[cfg(not(unix))]
    {
        Ok([0.0, 0.0, 0.0])
    }
}

/// Parse a Linux CPU list (e.g. `"0-3,8"`) and verify every CPU is in our current affinity mask.
pub fn parse_cpu_list(raw: &str) -> Result<Vec<usize>> {
    let allowed: BTreeSet<usize> = sched_affinity()?.into_iter().collect();
    parse_cpu_list_against(raw, &allowed)
}

pub(crate) fn parse_cpu_list_against(raw: &str, allowed: &BTreeSet<usize>) -> Result<Vec<usize>> {
    let mut result = BTreeSet::new();
    for item in raw.split(',') {
        ensure!(!item.is_empty(), "bad affinity: {raw}");
        let (lo_s, hi_s) = match item.split_once('-') {
            Some((lo, hi)) => (lo, hi),
            None => (item, item),
        };
        let lo: usize = lo_s.parse().with_context(|| format!("bad affinity: {raw}"))?;
        let hi: usize = hi_s.parse().with_context(|| format!("bad affinity: {raw}"))?;
        ensure!(lo <= hi, "bad affinity: {raw}");
        for cpu in lo..=hi {
            result.insert(cpu);
        }
    }
    ensure!(
        !result.is_empty() && result.is_subset(allowed),
        "bad affinity: {raw} (not a subset of allowed CPUs {allowed:?})"
    );
    Ok(result.into_iter().collect())
}

/// Smallest finite CPU bandwidth limit (in CPU equivalents) among visible cgroup v1/v2 ancestors.
pub fn cpu_quota(proc_self: &Path) -> Option<f64> {
    let cgroup_text = fs::read_to_string(proc_self.join("cgroup")).ok()?;
    let mountinfo_text = fs::read_to_string(proc_self.join("mountinfo")).ok()?;

    let mut groups: BTreeMap<&str, PathBuf> = BTreeMap::new();
    for line in cgroup_text.lines() {
        let mut parts = line.splitn(3, ':');
        let Some(_id) = parts.next() else { continue };
        let Some(controllers) = parts.next() else { continue };
        let Some(path) = parts.next() else { continue };
        if controllers.is_empty() {
            groups.insert("cgroup2", PathBuf::from(path));
        } else if controllers.split(',').any(|c| c == "cpu") {
            groups.insert("cgroup", PathBuf::from(path));
        }
    }

    let mut quotas = Vec::new();
    for mount in mountinfo_text.lines() {
        let Some((pre, post)) = mount.split_once(" - ") else {
            continue;
        };
        let mut post_parts = post.splitn(3, ' ');
        let Some(kind) = post_parts.next() else { continue };
        let _source = post_parts.next();
        let options = post_parts.next().unwrap_or_default();
        let Some(group) = groups.get(kind) else { continue };
        if kind == "cgroup" && !options.split(',').any(|o| o == "cpu") {
            continue;
        }
        let pre_fields: Vec<&str> = pre.split_whitespace().collect();
        if pre_fields.len() < 5 {
            continue;
        }
        let root = unescape_mount_path(pre_fields[3]);
        let base = unescape_mount_path(pre_fields[4]);
        if group.components().any(|c| matches!(c, Component::ParentDir)) {
            continue;
        }
        let Ok(rel) = group.strip_prefix(&root) else {
            continue;
        };
        let leaf = base.join(rel);
        for path in leaf.ancestors() {
            if let Some(limit) = read_cgroup_limit(kind, path) {
                quotas.push(limit);
            }
            if path == base {
                break;
            }
        }
    }

    quotas.into_iter().min_by(f64::total_cmp)
}

fn read_cgroup_limit(kind: &str, path: &Path) -> Option<f64> {
    if kind == "cgroup2" {
        let text = fs::read_to_string(path.join("cpu.max")).ok()?;
        let mut parts = text.split_whitespace();
        let quota_str = parts.next()?;
        let period_str = parts.next()?;
        if quota_str == "max" {
            return None;
        }
        let quota: i64 = quota_str.parse().ok()?;
        let period: i64 = period_str.parse().ok()?;
        (quota > 0 && period > 0).then_some(quota as f64 / period as f64)
    } else {
        let quota: i64 = fs::read_to_string(path.join("cpu.cfs_quota_us"))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let period: i64 = fs::read_to_string(path.join("cpu.cfs_period_us"))
            .ok()?
            .trim()
            .parse()
            .ok()?;
        (quota > 0 && period > 0).then_some(quota as f64 / period as f64)
    }
}

fn unescape_mount_path(value: &str) -> PathBuf {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4].iter().all(|b| matches!(b, b'0'..=b'7'))
            && let Ok(code) = u8::from_str_radix(&value[i + 1..i + 4], 8)
        {
            out.push(code);
            i += 4;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    PathBuf::from(String::from_utf8_lossy(&out).into_owned())
}

/// Ensure the given host CPU budget fields are internally consistent.
pub fn validate_host_budget(host: &HostInfo) -> Result<()> {
    ensure!(!host.affinity.is_empty(), "invalid CPU budget: empty affinity");
    let mut dedup = host.affinity.clone();
    dedup.sort_unstable();
    dedup.dedup();
    ensure!(
        dedup == host.affinity && host.affinity_count == host.affinity.len(),
        "invalid CPU budget: unsorted or mismatched affinity"
    );
    if let Some(q) = host.cpu_quota
        && (!q.is_finite() || q <= 0.0)
    {
        bail!("invalid CPU budget: non-positive or non-finite quota {q}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{cpu_quota, parse_cpu_list_against};
    use std::{collections::BTreeSet, fs};

    #[test]
    fn cpu_quota_v1_and_v2_with_escaped_mount_point() {
        for version in [1, 2] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().join("mount point");
            let leaf = root.join("batch").join("worker");
            fs::create_dir_all(&leaf).unwrap();
            let proc = tmp.path();
            let cgroup = if version == 2 {
                "0::/slice/batch/worker\n"
            } else {
                "3:cpu,cpuacct:/slice/batch/worker\n"
            };
            fs::write(proc.join("cgroup"), cgroup).unwrap();
            let escaped = root.to_string_lossy().replace(' ', "\\040");
            let mountinfo = if version == 2 {
                format!("35 26 0:32 /slice {escaped} rw - cgroup2 cgroup2 rw\n")
            } else {
                format!("35 26 0:32 /slice {escaped} rw - cgroup cgroup rw,cpu,cpuacct\n")
            };
            fs::write(proc.join("mountinfo"), mountinfo).unwrap();

            assert_eq!(cpu_quota(proc), None);

            for (path, quota) in [
                (leaf.as_path(), 800_000i64),
                (leaf.parent().unwrap(), 150_000i64),
                (root.as_path(), -1i64),
            ] {
                if version == 2 {
                    let q = if quota > 0 { quota.to_string() } else { "max".to_owned() };
                    fs::write(path.join("cpu.max"), format!("{q} 100000\n")).unwrap();
                } else {
                    fs::write(path.join("cpu.cfs_quota_us"), quota.to_string()).unwrap();
                    fs::write(path.join("cpu.cfs_period_us"), "100000\n").unwrap();
                }
            }
            assert_eq!(cpu_quota(proc), Some(1.5));
        }
    }

    #[test]
    fn cpu_quota_skips_malformed_cgroup_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("cg2");
        let leaf = root.join("worker");
        fs::create_dir_all(&leaf).unwrap();
        let proc = tmp.path();
        fs::write(
            proc.join("cgroup"),
            "\nmalformed-without-colons\n1:only-two-parts\n0::/slice/worker\n",
        )
        .unwrap();
        fs::write(
            proc.join("mountinfo"),
            format!("35 26 0:32 /slice {} rw - cgroup2 cgroup2 rw\n", root.display()),
        )
        .unwrap();
        fs::write(leaf.join("cpu.max"), "250000 100000\n").unwrap();
        assert_eq!(cpu_quota(proc), Some(2.5));
    }

    #[test]
    fn parse_cpu_list_ranges() {
        let allowed: BTreeSet<usize> = [0, 1, 2, 3, 8, 9].into_iter().collect();
        assert_eq!(parse_cpu_list_against("0-2,8", &allowed).unwrap(), vec![0, 1, 2, 8]);
        assert!(parse_cpu_list_against("0-4", &allowed).is_err());
        assert!(parse_cpu_list_against("3-1", &allowed).is_err());
        assert!(parse_cpu_list_against("", &allowed).is_err());
    }
}
