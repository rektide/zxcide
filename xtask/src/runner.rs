//! Managed child processes, per-child `wait4` rusage timing, and streaming exact decode verification.

use crate::util::{IO_CHUNK, format_argv, sha256_reader};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Instant,
};

/// Wall time, exit/signal status, and kernel `rusage` captured via `wait4` for one child.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChildTiming {
    pub status: i32,
    pub wall_ns: u64,
    pub user_us: u64,
    pub system_us: u64,
    pub maxrss_kib: i64,
}

/// Options for spawning a managed child process.
pub struct SpawnOptions<'a> {
    pub cwd: Option<&'a Path>,
    pub env: Option<&'a BTreeMap<String, String>>,
    pub clear_env: bool,
    pub stdin: Stdio,
    pub stdout: Stdio,
    pub stderr: Stdio,
    pub cpu_pin: Option<&'a [usize]>,
    pub new_session: bool,
}

impl Default for SpawnOptions<'_> {
    fn default() -> Self {
        Self {
            cwd: None,
            env: None,
            clear_env: false,
            stdin: Stdio::null(),
            stdout: Stdio::null(),
            stderr: Stdio::inherit(),
            cpu_pin: None,
            new_session: false,
        }
    }
}

/// Child process reaped via `wait4` (for exact per-child CPU rusage) with SIGKILL Drop cleanup.
pub struct ManagedChild {
    child: Child,
    pid: u32,
    start: Instant,
    argv: Vec<String>,
    new_session: bool,
    timing: Option<ChildTiming>,
}

impl ManagedChild {
    pub fn spawn(argv: &[String], opts: SpawnOptions<'_>) -> Result<Self> {
        ensure!(!argv.is_empty(), "cannot spawn empty command");
        let full_argv: Vec<String> = match opts.cpu_pin {
            Some(cpus) if !cpus.is_empty() => {
                let list = cpus.iter().map(usize::to_string).collect::<Vec<_>>().join(",");
                let mut v = vec!["taskset".to_owned(), "-c".to_owned(), list];
                v.extend_from_slice(argv);
                v
            }
            _ => argv.to_vec(),
        };
        let mut cmd = Command::new(&full_argv[0]);
        cmd.args(&full_argv[1..])
            .stdin(opts.stdin)
            .stdout(opts.stdout)
            .stderr(opts.stderr);
        if let Some(cwd) = opts.cwd {
            cmd.current_dir(cwd);
        }
        if opts.clear_env {
            cmd.env_clear();
        }
        if let Some(env) = opts.env {
            cmd.envs(env);
        }
        #[cfg(unix)]
        if opts.new_session {
            use std::os::unix::process::CommandExt;
            // SAFETY: `setsid` is async-signal-safe and called immediately before exec.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let start = Instant::now();
        let child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn {}", format_argv(&full_argv)))?;
        let pid = child.id();
        Ok(Self {
            child,
            pid,
            start,
            argv: full_argv,
            new_session: opts.new_session,
            timing: None,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn start(&self) -> Instant {
        self.start
    }

    pub fn argv(&self) -> &[String] {
        &self.argv
    }

    pub fn timing(&self) -> Option<&ChildTiming> {
        self.timing.as_ref()
    }

    /// Reap the child via `wait4`, returning `Some(timing)` once it has exited.
    pub fn reap(&mut self, block: bool) -> Result<Option<ChildTiming>> {
        if let Some(ref timing) = self.timing {
            return Ok(Some(timing.clone()));
        }
        #[cfg(unix)]
        {
            let mut status: libc::c_int = 0;
            // SAFETY: `rusage` is a plain C struct initialized by `wait4`.
            let mut usage = unsafe { std::mem::zeroed::<libc::rusage>() };
            let flags = if block { 0 } else { libc::WNOHANG };
            loop {
                // SAFETY: valid PID and output pointers.
                let rc = unsafe { libc::wait4(self.pid as libc::pid_t, &mut status, flags, &mut usage) };
                if rc == 0 {
                    return Ok(None);
                }
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err).context("wait4 failed");
                }
                let wall_ns = self.start.elapsed().as_nanos().min(u64::MAX as u128) as u64;
                let code = decode_wait_status(status);
                let timing = ChildTiming {
                    status: code,
                    wall_ns,
                    user_us: timeval_to_us(usage.ru_utime),
                    system_us: timeval_to_us(usage.ru_stime),
                    maxrss_kib: usage.ru_maxrss as i64,
                };
                self.timing = Some(timing.clone());
                return Ok(Some(timing));
            }
        }
        #[cfg(not(unix))]
        {
            let status = if block {
                Some(self.child.wait()?)
            } else {
                self.child.try_wait()?
            };
            if let Some(status) = status {
                let timing = ChildTiming {
                    status: status.code().unwrap_or(-1),
                    wall_ns: self.start.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                    user_us: 0,
                    system_us: 0,
                    maxrss_kib: 0,
                };
                self.timing = Some(timing.clone());
                return Ok(Some(timing));
            }
            Ok(None)
        }
    }

    pub fn kill_and_reap(&mut self) {
        if self.timing.is_some() {
            return;
        }
        if matches!(self.reap(false), Ok(Some(_))) {
            return;
        }
        #[cfg(unix)]
        {
            let target = if self.new_session {
                -(self.pid as libc::pid_t)
            } else {
                self.pid as libc::pid_t
            };
            // SAFETY: sending SIGKILL to our child or its dedicated process group.
            unsafe {
                libc::kill(target, libc::SIGKILL);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = self.child.kill();
        }
        let _ = self.reap(true);
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        self.kill_and_reap();
        // Ensure std::process::Child does not leak internal handles; wait4 already reaped on Unix.
        let _ = &mut self.child;
    }
}

#[cfg(unix)]
fn decode_wait_status(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        -libc::WTERMSIG(status)
    } else {
        -1
    }
}

#[cfg(unix)]
fn timeval_to_us(tv: libc::timeval) -> u64 {
    let sec = tv.tv_sec.max(0) as u64;
    let usec = tv.tv_usec.max(0) as u64;
    sec.saturating_mul(1_000_000).saturating_add(usec)
}

/// Run a command with stdout sent to `/dev/null`, capturing exact wall time and `wait4` child CPU rusage.
pub fn run_timed_null(argv: &[String], cwd: &Path, stderr: Stdio) -> Result<ChildTiming> {
    let mut child = ManagedChild::spawn(
        argv,
        SpawnOptions {
            cwd: Some(cwd),
            stdin: Stdio::null(),
            stdout: Stdio::null(),
            stderr,
            ..Default::default()
        },
    )?;
    let timing = child.reap(true)?.context("blocking wait4 returned None")?;
    ensure!(
        timing.status == 0,
        "command exited with non-zero exit status {}: {}",
        timing.status,
        format_argv(argv)
    );
    Ok(timing)
}

/// Run a command redirecting stdout directly into `output_path`.
pub fn run_to_file(argv: &[String], cwd: &Path, output_path: &Path, stderr: Stdio) -> Result<()> {
    let out = File::create(output_path).with_context(|| format!("failed to create {}", output_path.display()))?;
    let mut child = ManagedChild::spawn(
        argv,
        SpawnOptions {
            cwd: Some(cwd),
            stdin: Stdio::null(),
            stdout: Stdio::from(out),
            stderr,
            ..Default::default()
        },
    )?;
    let timing = child.reap(true)?.context("blocking wait4 returned None")?;
    ensure!(
        timing.status == 0,
        "command exited with non-zero exit status {}: {}",
        timing.status,
        format_argv(argv)
    );
    Ok(())
}

/// Stream-compare a decoder command's stdout byte-for-byte against `expected_files` through EOF.
pub fn exact_decode_stream(
    argv: &[String],
    cwd: &Path,
    expected_files: &[(String, PathBuf)],
    stderr: Stdio,
) -> Result<()> {
    let command = format_argv(argv);
    ensure!(!argv.is_empty(), "cannot spawn empty command");
    let mut proc = Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(stderr)
        .spawn()
        .with_context(|| format!("failed to spawn {command}"))?;

    let result = (|| -> Result<()> {
        let mut stream = proc.stdout.take().context("missing child stdout pipe")?;
        let mut expected_buf = vec![0u8; IO_CHUNK];
        let mut actual_buf = vec![0u8; IO_CHUNK];

        for (label, path) in expected_files {
            let mut original = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
            loop {
                let n = match original.read(&mut expected_buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e.into()),
                };
                let got = read_exact_or_eof(&mut stream, &mut actual_buf[..n])?;
                if got < n {
                    // Output ended early: report CLI rejection before a byte mismatch.
                    drop(stream);
                    let status = proc.wait()?;
                    if !status.success() {
                        bail!(
                            "command returned non-zero exit status {}: {command}",
                            format_exit_status(status)
                        );
                    }
                    bail!("decoded bytes mismatch at {label}: {command}");
                }
                if actual_buf[..n] != expected_buf[..n] {
                    bail!("decoded bytes mismatch at {label}: {command}");
                }
            }
        }
        let mut extra = [0u8; 1];
        if read_exact_or_eof(&mut stream, &mut extra)? != 0 {
            bail!("decoded bytes mismatch (trailing bytes): {command}");
        }
        drop(stream);
        let status = proc.wait()?;
        if !status.success() {
            bail!(
                "command returned non-zero exit status {}: {command}",
                format_exit_status(status)
            );
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = proc.kill();
        let _ = proc.wait();
    }
    result
}

/// Stream-hash a decoder command's stdout and require exit 0 + matching SHA-256 digest.
pub fn digest_decode_stream(argv: &[String], cwd: &Path, expected_sha256: &str) -> Result<()> {
    let command = format_argv(argv);
    ensure!(!argv.is_empty(), "cannot spawn empty command");
    let mut proc = Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn {command}"))?;
    let mut stdout = proc.stdout.take().context("missing child stdout pipe")?;
    let digest = sha256_reader(&mut stdout);
    drop(stdout);
    let status = proc.wait()?;
    let digest = digest?;
    ensure!(
        status.success() && digest == expected_sha256,
        "bad decode ({command}): status={status}, got={digest}, expected={expected_sha256}"
    );
    Ok(())
}

fn format_exit_status(status: std::process::ExitStatus) -> String {
    status.code().map_or_else(|| "signal".to_owned(), |c| c.to_string())
}

fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}
