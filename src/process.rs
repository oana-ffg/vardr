use crate::model::{Outcome, SupervisedProcess};
use anyhow::{Context, Result};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{Read, Write},
    os::fd::AsRawFd,
    path::Path,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

pub static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}
pub fn handle_signals() {
    unsafe {
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::signal(signal, stop as *const () as libc::sighandler_t);
        }
    }
}
struct Log {
    file: Option<File>,
    captured: Vec<u8>,
    limit: u64,
    left: u64,
    truncated: bool,
    exit_code: Option<i32>,
    /// Supervised output keeps its newest bytes instead of its first ones.
    rotation: Option<Rotation>,
}
/// At the limit, `current` replaces `previous` and a new `current` starts, so a
/// long-lived process keeps at most two limits of its most recent output.
struct Rotation {
    current: std::path::PathBuf,
    previous: std::path::PathBuf,
}
impl Log {
    fn new(file: Option<File>, limit: u64) -> Self {
        Self {
            file,
            captured: Vec::new(),
            limit,
            left: limit,
            truncated: false,
            exit_code: None,
            rotation: None,
        }
    }
    fn write(&mut self, mut bytes: &[u8]) -> std::io::Result<()> {
        while !bytes.is_empty() {
            if self.left == 0
                && let Some(rotation) = &self.rotation
            {
                std::fs::rename(&rotation.current, &rotation.previous)?;
                self.file = Some(
                    OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .open(&rotation.current)?,
                );
                self.left = self.limit;
            }
            let n = bytes.len().min(self.left as usize);
            if let Some(file) = &mut self.file {
                file.write_all(&bytes[..n])?;
            } else {
                self.captured.extend_from_slice(&bytes[..n]);
            }
            self.left -= n as u64;
            bytes = &bytes[n..];
            if !bytes.is_empty() && self.rotation.is_none() {
                if !self.truncated
                    && let Some(file) = &mut self.file
                {
                    file.write_all(
                        b"\n[Vardr: output limit reached; remaining output discarded]\n",
                    )?;
                }
                self.truncated = true;
                return Ok(());
            }
        }
        Ok(())
    }
}
struct ChildGroup {
    child: Child,
    reaped: bool,
}
impl ChildGroup {
    fn finish(&mut self) -> Result<std::process::ExitStatus> {
        // Keep the leader unreaped until its group is killed, so its PID cannot
        // be reused for an unrelated process group during cleanup.
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        let status = self.child.wait()?;
        self.reaped = true;
        Ok(status)
    }
    /// Ask the whole group to exit; `finish` later kills whatever remains.
    fn terminate(&self) {
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGTERM);
        }
    }
    fn exited(&self) -> Result<bool> {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                self.child.id() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() == std::io::ErrorKind::Interrupted {
                return Ok(false);
            }
            return Err(e.into());
        }
        Ok(info.si_signo != 0)
    }
}
impl Drop for ChildGroup {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.finish();
        }
    }
}
fn nonblocking(pipe: &impl AsRawFd) -> Result<()> {
    let fd = pipe.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    anyhow::ensure!(flags >= 0, "cannot read pipe flags");
    anyhow::ensure!(
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } >= 0,
        "cannot set nonblocking pipe"
    );
    Ok(())
}
fn drain(reader: &mut Option<impl Read>, sink: &mut Log) -> Result<()> {
    let Some(pipe) = reader.as_mut() else {
        return Ok(());
    };
    let mut bytes = [0u8; 8192];
    // Bound each iteration, including output from a continuously noisy child.
    for _ in 0..16 {
        match pipe.read(&mut bytes) {
            Ok(0) => {
                *reader = None;
                return Ok(());
            }
            Ok(n) => sink.write(&bytes[..n])?,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// When a running process must end before it exits on its own.
struct Halt<'a> {
    /// Returns the outcome to record once the process must end.
    check: &'a mut dyn FnMut() -> Option<Outcome>,
    /// Time between SIGTERM and SIGKILL. Zero kills immediately.
    grace: Duration,
    /// Longest wait between checks while the process is quiet.
    tick: Duration,
}

/// A one-shot invocation ends at its timeout, or at scheduler shutdown, with SIGKILL.
fn one_shot(timeout: Duration) -> impl FnMut() -> Option<Outcome> {
    let deadline = Instant::now() + timeout;
    move || {
        let stopped = STOP.load(Ordering::Relaxed);
        (stopped || Instant::now() >= deadline).then(|| Outcome {
            status: if stopped { "interrupted" } else { "timed_out" }.into(),
            error: Some(
                if stopped {
                    "runner stopped"
                } else {
                    "timeout exceeded"
                }
                .into(),
            ),
            remote: None,
        })
    }
}
const ONE_SHOT_TICK: Duration = Duration::from_millis(10);
/// Supervised processes run for days; wake for output or a quarter-second check.
const SUPERVISED_TICK: Duration = Duration::from_millis(250);

/// Nonblocking pipe I/O avoids reader/writer threads that could outlive a task.
/// Escaped descendants cannot keep the runner waiting beyond the cleanup grace.
pub fn execute(
    argv: &[String],
    cwd: &Path,
    input: Option<&str>,
    log: &Path,
    limit: u64,
    timeout: Duration,
) -> Result<Outcome> {
    execute_with_env(argv, cwd, input, &BTreeMap::new(), log, limit, timeout)
}

struct EnvSpec<'a> {
    set: &'a BTreeMap<String, String>,
    remove_prefixes: &'a [&'a str],
}

pub(crate) fn execute_with_env(
    argv: &[String],
    cwd: &Path,
    input: Option<&str>,
    env: &BTreeMap<String, String>,
    log: &Path,
    limit: u64,
    timeout: Duration,
) -> Result<Outcome> {
    let mut sink = Log::new(
        Some(OpenOptions::new().create_new(true).write(true).open(log)?),
        limit,
    );
    execute_to(
        argv,
        cwd,
        input,
        EnvSpec {
            set: env,
            remove_prefixes: &[],
        },
        &mut sink,
        &mut |_| Ok(()),
        Halt {
            check: &mut one_shot(timeout),
            grace: Duration::ZERO,
            tick: ONE_SHOT_TICK,
        },
    )
}

/// How a caller follows one supervised process.
pub(crate) struct Supervision<'a> {
    /// Receives the PID, which is also the process group ID, as soon as the
    /// process starts. If it fails, the group is killed and its error returned.
    pub spawned: &'a mut dyn FnMut(u32) -> Result<()>,
    /// Returns the outcome to record once the process must end.
    pub check: &'a mut dyn FnMut() -> Option<Outcome>,
    /// Time between SIGTERM and SIGKILL.
    pub grace: Duration,
}

/// Run a supervised process until it exits or `check` returns the outcome that
/// ends it. Ending sends SIGTERM to its process group, then SIGKILL after
/// `grace`. Output keeps the newest bytes: at `limit`, `log` becomes `previous`.
pub(crate) fn supervise(
    argv: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    (log, previous): (&Path, &Path),
    limit: u64,
    Supervision {
        spawned,
        check,
        grace,
    }: Supervision,
) -> Result<Outcome> {
    let mut sink = Log::new(
        Some(OpenOptions::new().create_new(true).write(true).open(log)?),
        limit,
    );
    sink.rotation = Some(Rotation {
        current: log.to_owned(),
        previous: previous.to_owned(),
    });
    execute_to(
        argv,
        cwd,
        None,
        EnvSpec {
            set: env,
            remove_prefixes: &[],
        },
        &mut sink,
        spawned,
        Halt {
            check,
            grace,
            tick: SUPERVISED_TICK,
        },
    )
}

/// Bounded, in-memory stdout capture for credentials and executable version checks.
/// Stderr is discarded; failures never include captured values in error messages.
pub(crate) fn capture(
    argv: &[String],
    cwd: &Path,
    limit: u64,
    timeout: Duration,
) -> Result<Vec<u8>> {
    capture_input(argv, cwd, None, limit, timeout)
}

pub(crate) fn capture_input(
    argv: &[String],
    cwd: &Path,
    input: Option<&str>,
    limit: u64,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let result = capture_inner(argv, cwd, input, limit, timeout)?;
    anyhow::ensure!(
        result.outcome.status == "succeeded",
        "capture command {}",
        result.outcome.status
    );
    Ok(result.stdout)
}

pub(crate) struct CaptureResult {
    pub outcome: Outcome,
    pub stdout: Vec<u8>,
    pub exit_code: Option<i32>,
}

pub(crate) fn capture_result(
    argv: &[String],
    cwd: &Path,
    limit: u64,
    timeout: Duration,
) -> Result<CaptureResult> {
    capture_inner(argv, cwd, None, limit, timeout)
}

pub(crate) fn capture_clean_env(
    argv: &[String],
    cwd: &Path,
    input: Option<&str>,
    remove_env_prefixes: &[&str],
    env: &BTreeMap<String, String>,
    limit: u64,
    timeout: Duration,
) -> Result<CaptureResult> {
    let mut sink = Log::new(None, limit);
    let result = execute_to(
        argv,
        cwd,
        input,
        EnvSpec {
            set: env,
            remove_prefixes: remove_env_prefixes,
        },
        &mut sink,
        &mut |_| Ok(()),
        Halt {
            check: &mut one_shot(timeout),
            grace: Duration::ZERO,
            tick: ONE_SHOT_TICK,
        },
    )?;
    anyhow::ensure!(!sink.truncated, "capture command output exceeded its limit");
    Ok(CaptureResult {
        outcome: result,
        stdout: sink.captured,
        exit_code: sink.exit_code,
    })
}

fn capture_inner(
    argv: &[String],
    cwd: &Path,
    input: Option<&str>,
    limit: u64,
    timeout: Duration,
) -> Result<CaptureResult> {
    capture_clean_env(argv, cwd, input, &[], &BTreeMap::new(), limit, timeout)
}

/// Sleep until a pipe has output, stdin can take more input, or `tick` passes.
fn wait_for_io(
    pipes: [Option<std::os::fd::RawFd>; 2],
    stdin: Option<std::os::fd::RawFd>,
    tick: Duration,
) -> Result<()> {
    let mut fds: Vec<libc::pollfd> = pipes
        .into_iter()
        .flatten()
        .map(|fd| (fd, libc::POLLIN))
        .chain(stdin.map(|fd| (fd, libc::POLLOUT)))
        .map(|(fd, events)| libc::pollfd {
            fd,
            events,
            revents: 0,
        })
        .collect();
    if fds.is_empty() {
        thread::sleep(tick);
        return Ok(());
    }
    let rc = unsafe {
        libc::poll(
            fds.as_mut_ptr(),
            fds.len() as libc::nfds_t,
            tick.as_millis() as libc::c_int,
        )
    };
    if rc < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error.into());
        }
    }
    Ok(())
}

fn execute_to(
    argv: &[String],
    cwd: &Path,
    input: Option<&str>,
    env: EnvSpec<'_>,
    sink: &mut Log,
    spawned: &mut dyn FnMut(u32) -> Result<()>,
    halt: Halt,
) -> Result<Outcome> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    if !env.remove_prefixes.is_empty() {
        for (key, _) in std::env::vars_os() {
            if let Some(name) = key.to_str()
                && env.remove_prefixes.iter().any(|p| name.starts_with(p))
            {
                cmd.env_remove(&key);
            }
        }
    }
    cmd.envs(env.set)
        .current_dir(cwd)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(if sink.file.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
    let child = cmd
        .spawn()
        .map_err(|error| explain_start(&argv[0], cwd, error))?;
    let mut group = ChildGroup {
        child,
        reaped: false,
    };
    spawned(group.child.id())?;
    let mut stdout = group.child.stdout.take();
    let mut stderr = group.child.stderr.take();
    let mut stdin = group.child.stdin.take();
    nonblocking(stdout.as_ref().unwrap())?;
    if let Some(pipe) = &stderr {
        nonblocking(pipe)?;
    }
    if let Some(pipe) = &stdin {
        nonblocking(pipe)?;
    }
    let input = input.unwrap_or("").as_bytes();
    let mut written = 0;
    // After SIGTERM: when the grace ends, and the outcome to record.
    let mut ending: Option<(Instant, Outcome)> = None;
    let mut completed: Option<(Instant, Outcome)> = None;
    loop {
        drain(&mut stdout, sink)?;
        drain(&mut stderr, sink)?;
        if let Some(pipe) = stdin.as_mut() {
            if written == input.len() {
                stdin = None;
            } else {
                match pipe.write(&input[written..input.len().min(written + 131072)]) {
                    Ok(n) => written += n,
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => stdin = None,
                    Err(e) => return Err(e.into()),
                }
            }
        }
        if completed.is_none() && ending.is_none() {
            if let Some(outcome) = (halt.check)() {
                if halt.grace.is_zero() {
                    group.finish()?;
                    stdin = None;
                    completed = Some((Instant::now(), outcome));
                } else {
                    group.terminate();
                    ending = Some((Instant::now() + halt.grace, outcome));
                }
            } else if group.exited()? {
                let status = group.finish()?;
                sink.exit_code = status.code();
                stdin = None;
                completed = Some((
                    Instant::now(),
                    if status.success() {
                        Outcome::success()
                    } else {
                        Outcome::failed(format!("process exited with {status}"))
                    },
                ));
            }
        }
        if let Some((grace_end, _)) = &ending
            && (Instant::now() >= *grace_end || group.exited()?)
        {
            // Kills descendants that outlived the leader, as well as a leader
            // that ignored SIGTERM.
            group.finish()?;
            stdin = None;
            completed = Some((Instant::now(), ending.take().unwrap().1));
        }
        if let Some((finished, _)) = &completed
            && ((stdout.is_none() && stderr.is_none())
                || finished.elapsed() >= Duration::from_millis(250))
        {
            return Ok(completed.unwrap().1);
        }
        wait_for_io(
            [
                stdout.as_ref().map(AsRawFd::as_raw_fd),
                stderr.as_ref().map(AsRawFd::as_raw_fd),
            ],
            stdin
                .as_ref()
                .filter(|_| written < input.len())
                .map(AsRawFd::as_raw_fd),
            halt.tick,
        )?;
    }
}

/// `spawn` reports a missing working directory as a missing executable.
/// Name the directory when that is what failed, and leave other launch
/// errors attached to the executable.
fn explain_start(argv0: &str, cwd: &Path, error: std::io::Error) -> anyhow::Error {
    let problem = match std::fs::metadata(cwd) {
        Ok(meta) if meta.is_dir() => None,
        Ok(_) => Some("is not a directory"),
        Err(io) if io.kind() == std::io::ErrorKind::NotFound => Some("does not exist"),
        Err(_) => None,
    };
    if let Some(problem) = problem
        && matches!(
            error.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        )
    {
        return anyhow::Error::new(error).context(format!(
            "could not start {argv0}: working directory {} {problem}",
            cwd.display()
        ));
    }
    anyhow::Error::new(error).context(format!("could not start {argv0}"))
}

/// SIGTERM to SIGKILL for a continuous job's process group. Shorter than launchd's
/// 20-second exit timeout for the scheduler.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(10);
const ORPHAN_POLL: Duration = Duration::from_millis(50);

/// Stop a process group that a scheduler killed without cleanup left running,
/// but only while its leader still matches `saved`: a reused PID or a later boot
/// is never signalled. SIGTERM, then SIGKILL after `grace` to whatever remains of
/// the group. Returns whether the group was signalled.
pub(crate) fn stop_orphan(saved: &SupervisedProcess, grace: Duration) -> Result<bool> {
    if identity(saved.pid)?.as_ref() != Some(saved) {
        return Ok(false);
    }
    signal_group(saved.pid, libc::SIGTERM)?;
    let deadline = Instant::now() + grace;
    let mut live = identity(saved.pid)?;
    while Instant::now() < deadline && live.as_ref() == Some(saved) {
        thread::sleep(ORPHAN_POLL);
        live = identity(saved.pid)?;
    }
    // Descendants that outlived the leader keep the group ID in use, so no
    // unrelated process can have taken it; they get SIGKILL too. Skip SIGKILL
    // if another group leader has already reused this PID.
    if live.is_none() || live.as_ref() == Some(saved) {
        signal_group(saved.pid, libc::SIGKILL)?;
    }
    Ok(true)
}

/// Signal a process group. A group that no longer exists needs nothing, and nor
/// does one whose members have all exited and await their parent, for which
/// macOS reports EPERM rather than ESRCH. EPERM only ever means that nothing left
/// in the group can be signalled by this user, so there is nothing more to do.
fn signal_group(pgid: u32, signal: libc::c_int) -> Result<()> {
    let group = i32::try_from(pgid).context("process group ID out of range")?;
    if unsafe { libc::kill(-group, signal) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if matches!(error.raw_os_error(), Some(libc::ESRCH | libc::EPERM)) {
        return Ok(());
    }
    Err(error).with_context(|| format!("could not signal process group {pgid}"))
}

/// The identity of `pid` if it is a live process group leader owned by this user,
/// as every process Vardr supervises is. A missing process, an exited one
/// awaiting its parent, and anyone else's process all give `None`.
#[cfg(target_os = "macos")]
pub(crate) fn identity(pid: u32) -> Result<Option<SupervisedProcess>> {
    // PID 0 is the kernel and 1 is launchd; neither is a command Vardr started.
    let Ok(raw) = libc::c_int::try_from(pid) else {
        return Ok(None);
    };
    if raw <= 1 {
        return Ok(None);
    }
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let filled =
        unsafe { libc::proc_pidinfo(raw, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    if filled <= 0 {
        let error = std::io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ESRCH | libc::EPERM) => Ok(None),
            _ => Err(error).with_context(|| format!("could not inspect process {pid}")),
        };
    }
    anyhow::ensure!(filled == size, "incomplete process information for {pid}");
    let ours = info.pbi_pgid == pid
        && info.pbi_uid == unsafe { libc::getuid() }
        && info.pbi_status != libc::SZOMB;
    Ok(ours.then(|| SupervisedProcess {
        pid,
        start_time: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        boot_id: None,
    }))
}

#[cfg(target_os = "linux")]
pub(crate) fn identity(pid: u32) -> Result<Option<SupervisedProcess>> {
    use std::os::unix::fs::MetadataExt;
    // PID 1 is init; it is never a command Vardr started.
    if pid <= 1 {
        return Ok(None);
    }
    let dir = std::path::PathBuf::from(format!("/proc/{pid}"));
    let read = || -> std::io::Result<(u32, String)> {
        Ok((
            std::fs::metadata(&dir)?.uid(),
            std::fs::read_to_string(dir.join("stat"))?,
        ))
    };
    let (owner, stat) = match read() {
        Ok(read) => read,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            return Ok(None);
        }
        Err(error) => {
            return Err(error).with_context(|| format!("could not inspect process {pid}"));
        }
    };
    let stat = parse_stat(&stat).with_context(|| format!("unexpected /proc/{pid}/stat"))?;
    let boot_id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .context("could not read the boot ID")?;
    let ours = stat.group == pid && owner == unsafe { libc::getuid() } && !stat.exited;
    Ok(ours.then(|| SupervisedProcess {
        pid,
        start_time: stat.start_time,
        boot_id: Some(boot_id.trim().to_owned()),
    }))
}

/// The fields of a Linux `/proc/<pid>/stat` line that identify a process.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, PartialEq)]
struct Stat {
    group: u32,
    /// Clock ticks after boot.
    start_time: u64,
    /// A zombie or dead process, awaiting its parent.
    exited: bool,
}

/// The command name in field 2 may contain spaces and parentheses, so the fields
/// after it start at the last `)`. Numbering follows proc(5).
#[cfg(any(target_os = "linux", test))]
fn parse_stat(line: &str) -> Result<Stat> {
    let (_, rest) = line
        .rsplit_once(')')
        .context("no command name in process status")?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let field = |number: usize| {
        fields
            .get(number - 3)
            .copied()
            .with_context(|| format!("process status lacks field {number}"))
    };
    Ok(Stat {
        exited: matches!(field(3)?, "Z" | "X" | "x"),
        group: field(5)?.parse()?,
        start_time: field(22)?.parse()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["/bin/sh".into(), "-c".into(), script.into()]
    }

    #[test]
    fn supervised_output_rotates_and_keeps_the_newest_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let (log, previous) = (temp.path().join("out.log"), temp.path().join("old.log"));
        let outcome = supervise(
            &sh("seq 1 5000"),
            temp.path(),
            &BTreeMap::new(),
            (&log, &previous),
            4096,
            Supervision {
                spawned: &mut |_| Ok(()),
                check: &mut || None,
                grace: Duration::from_secs(1),
            },
        )
        .unwrap();
        assert_eq!(outcome.status, "succeeded");
        let previous = std::fs::read_to_string(previous).unwrap();
        let current = std::fs::read_to_string(log).unwrap();
        assert_eq!(previous.len(), 4096);
        assert!(current.len() <= 4096);
        let expected: String = (1..=5000).map(|n| format!("{n}\n")).collect();
        assert!(expected.ends_with(&(previous + &current)));
    }

    #[test]
    fn a_process_ignoring_sigterm_is_killed_after_the_grace() {
        let temp = tempfile::tempdir().unwrap();
        let (log, previous) = (temp.path().join("out.log"), temp.path().join("old.log"));
        let started = Instant::now();
        let outcome = supervise(
            // Ignored dispositions survive exec, so `sleep` ignores SIGTERM too.
            &sh("trap '' TERM; echo ready; sleep 30"),
            temp.path(),
            &BTreeMap::new(),
            (&log, &previous),
            4096,
            Supervision {
                spawned: &mut |_| Ok(()),
                check: &mut || {
                    std::fs::read_to_string(&log)
                        .is_ok_and(|text| text.contains("ready"))
                        .then(|| Outcome::stopped("test"))
                },
                grace: Duration::from_secs(1),
            },
        )
        .unwrap();
        assert_eq!(outcome.status, "stopped");
        assert_eq!(outcome.error.as_deref(), Some("test"));
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_secs(1), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    }

    #[test]
    fn an_orphan_is_stopped_only_while_its_identity_matches() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let live = identity(child.id())
            .unwrap()
            .expect("a group leader we own");
        assert_eq!(live.pid, child.id());
        // The same PID with another start time is a reused PID: leave it alone.
        let reused = SupervisedProcess {
            start_time: live.start_time + 1,
            ..live.clone()
        };
        assert!(!stop_orphan(&reused, Duration::from_secs(1)).unwrap());
        let rebooted = SupervisedProcess {
            boot_id: Some("another boot".into()),
            ..live.clone()
        };
        assert!(!stop_orphan(&rebooted, Duration::from_secs(1)).unwrap());
        thread::sleep(Duration::from_millis(200));
        assert!(child.try_wait().unwrap().is_none(), "still running");

        assert!(stop_orphan(&live, Duration::from_secs(5)).unwrap());
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
        // An exited process is never signalled again.
        assert!(!stop_orphan(&live, Duration::from_secs(1)).unwrap());
    }

    #[test]
    fn only_live_group_leaders_have_an_identity() {
        use std::os::unix::process::CommandExt;
        // Not a group leader: it shares the test's process group.
        let mut member = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let member_identity = identity(member.id()).unwrap();
        member.kill().unwrap();
        member.wait().unwrap();
        assert_eq!(member_identity, None);
        // An exited leader awaiting its parent no longer counts.
        let mut leader = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .process_group(0)
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(300));
        assert_eq!(identity(leader.id()).unwrap(), None);
        leader.wait().unwrap();
        assert_eq!(identity(0).unwrap(), None);
        assert_eq!(identity(1).unwrap(), None);
    }

    #[test]
    fn process_status_survives_odd_command_names() {
        let line = "4242 (we) ird (name) S 1 4242 4242 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 987654 1000 200 18446744073709551615\n";
        assert_eq!(
            parse_stat(line).unwrap(),
            Stat {
                group: 4242,
                start_time: 987654,
                exited: false,
            }
        );
        let zombie = line.replace(") S ", ") Z ");
        assert!(parse_stat(&zombie).unwrap().exited);
        assert!(parse_stat("4242 (truncated) S 1").is_err());
    }
}
