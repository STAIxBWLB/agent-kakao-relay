//! Bounded subprocess execution with a timeout and capped output tails.
//!
//! Both output pipes are drained continuously into fixed-size tail buffers so
//! a chatty child can never block on a full pipe or exhaust memory, and the
//! whole process group is killed when the deadline expires.

use std::io::{self, Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

const OUTPUT_CHANNEL_CAPACITY: usize = 32;
const MAX_DRAIN_EVENTS_PER_TICK: usize = 8;
const READER_SETTLE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy)]
pub struct OutputLimits {
    pub stdout_bytes: usize,
    pub stderr_bytes: usize,
}

impl OutputLimits {
    pub const fn new(stdout_bytes: usize, stderr_bytes: usize) -> Self {
        Self {
            stdout_bytes,
            stderr_bytes,
        }
    }
}

impl Default for OutputLimits {
    fn default() -> Self {
        Self::new(64 * 1024, 64 * 1024)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandTermination {
    Exited,
    TimedOut,
}

#[derive(Debug)]
pub struct BoundedOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub termination: CommandTermination,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

impl BoundedOutput {
    /// A printable tail of stderr+stdout for diagnostics, or `None` when the
    /// child produced no output. Control characters are normalized.
    pub fn diagnostic_tail(&self, max_bytes: usize) -> Option<String> {
        let detail = [&self.stderr, &self.stdout]
            .into_iter()
            .map(|bytes| String::from_utf8_lossy(bytes).trim().to_string())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if detail.is_empty() {
            return None;
        }
        let mut normalized: String = detail
            .chars()
            .map(|c| {
                if c == '\n' || c == '\t' || !c.is_control() {
                    c
                } else {
                    ' '
                }
            })
            .collect();
        let was_truncated =
            self.stdout_truncated || self.stderr_truncated || normalized.len() > max_bytes;
        if normalized.len() > max_bytes {
            let mut start = normalized.len() - max_bytes;
            while !normalized.is_char_boundary(start) {
                start += 1;
            }
            normalized = normalized[start..].to_string();
        }
        if was_truncated {
            normalized.insert_str(0, "[... output truncated ...]\n");
        }
        Some(normalized)
    }
}

#[derive(Clone, Copy, Debug)]
enum OutputStream {
    Stdout,
    Stderr,
}

enum OutputEvent {
    Data(OutputStream, Vec<u8>),
    Done(OutputStream, Option<io::Error>),
}

struct TailBuffer {
    bytes: Vec<u8>,
    truncated: bool,
    limit: usize,
}

impl TailBuffer {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            truncated: false,
            limit: limit.max(1),
        }
    }

    fn append(&mut self, chunk: &[u8]) {
        if chunk.len() >= self.limit {
            self.bytes.clear();
            self.bytes
                .extend_from_slice(&chunk[chunk.len() - self.limit..]);
            self.truncated = true;
            return;
        }
        let overflow = self
            .bytes
            .len()
            .saturating_add(chunk.len())
            .saturating_sub(self.limit);
        if overflow > 0 {
            self.bytes.drain(..overflow);
            self.truncated = true;
        }
        self.bytes.extend_from_slice(chunk);
    }
}

struct CapturedOutput {
    stdout: TailBuffer,
    stderr: TailBuffer,
    stdout_done: bool,
    stderr_done: bool,
    read_error: Option<io::Error>,
}

impl CapturedOutput {
    fn new(limits: OutputLimits) -> Self {
        Self {
            stdout: TailBuffer::new(limits.stdout_bytes),
            stderr: TailBuffer::new(limits.stderr_bytes),
            stdout_done: false,
            stderr_done: false,
            read_error: None,
        }
    }

    fn readers_done(&self) -> bool {
        self.stdout_done && self.stderr_done
    }
}

/// Run a child without exposing the parent stdin, continuously drain both
/// output pipes into bounded tail buffers, and kill the process group when
/// `timeout` expires.
pub fn run_bounded(
    command: &mut Command,
    timeout: Duration,
    limits: OutputLimits,
) -> io::Result<BoundedOutput> {
    run_bounded_with_input(command, None, timeout, limits)
}

/// `run_bounded`, with `input` written to the child's stdin (then closed)
/// when given. The write runs on its own thread, so a child that never
/// reads its stdin still meets the timeout.
pub fn run_bounded_with_input(
    command: &mut Command,
    input: Option<&[u8]>,
    timeout: Duration,
    limits: OutputLimits,
) -> io::Result<BoundedOutput> {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_process_tree(command);

    let mut child = command.spawn()?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        let input = input.to_vec();
        thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    let process_group_id = child.id();
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let (tx, rx) = mpsc::sync_channel(OUTPUT_CHANNEL_CAPACITY);
    let stdout_reader = spawn_output_reader(stdout, OutputStream::Stdout, tx.clone());
    let stderr_reader = spawn_output_reader(stderr, OutputStream::Stderr, tx);

    let deadline = Instant::now() + timeout;
    let mut captured = CapturedOutput::new(limits);
    let mut child_status = None;
    let process_result = loop {
        drain_output(&rx, &mut captured);

        if let Some(err) = captured.read_error.take() {
            let _ = terminate_and_reap(&mut child, process_group_id, child_status);
            break Err(err);
        }
        if child_status.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => child_status = Some(status),
                Ok(None) => {}
                Err(err) => {
                    let _ = terminate_and_reap(&mut child, process_group_id, child_status);
                    break Err(err);
                }
            }
        }
        if let Some(status) = child_status.filter(|_| captured.readers_done()) {
            break Ok((status, CommandTermination::Exited));
        }
        if Instant::now() >= deadline {
            break terminate_and_reap(&mut child, process_group_id, child_status)
                .map(|status| (status, CommandTermination::TimedOut));
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(Duration::from_millis(10)));
    };

    // Let the reader threads settle so the tails include everything the child
    // wrote before exiting or being killed.
    let settle_deadline = Instant::now() + READER_SETTLE_TIMEOUT;
    while !captured.readers_done() && Instant::now() < settle_deadline {
        drain_output(&rx, &mut captured);
        if !captured.readers_done() {
            thread::sleep(Duration::from_millis(5));
        }
    }
    drain_output(&rx, &mut captured);
    drop(rx);
    join_finished_reader(stdout_reader, "stdout")?;
    join_finished_reader(stderr_reader, "stderr")?;

    let (status, termination) = process_result?;
    if let Some(err) = captured.read_error {
        return Err(err);
    }

    Ok(BoundedOutput {
        status,
        stdout: captured.stdout.bytes,
        stderr: captured.stderr.bytes,
        termination,
        stdout_truncated: captured.stdout.truncated,
        stderr_truncated: captured.stderr.truncated,
    })
}

fn spawn_output_reader<R>(
    mut reader: R,
    stream: OutputStream,
    tx: SyncSender<OutputEvent>,
) -> thread::JoinHandle<()>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        let read_error = loop {
            match reader.read(&mut buffer) {
                Ok(0) => break None,
                Ok(read) => {
                    if tx
                        .send(OutputEvent::Data(stream, buffer[..read].to_vec()))
                        .is_err()
                    {
                        return;
                    }
                }
                Err(err) => break Some(err),
            }
        };
        let _ = tx.send(OutputEvent::Done(stream, read_error));
    })
}

fn drain_output(rx: &Receiver<OutputEvent>, captured: &mut CapturedOutput) {
    for _ in 0..MAX_DRAIN_EVENTS_PER_TICK {
        let Ok(event) = rx.try_recv() else {
            break;
        };
        match event {
            OutputEvent::Data(OutputStream::Stdout, chunk) => captured.stdout.append(&chunk),
            OutputEvent::Data(OutputStream::Stderr, chunk) => captured.stderr.append(&chunk),
            OutputEvent::Done(OutputStream::Stdout, error) => {
                captured.stdout_done = true;
                if captured.read_error.is_none() {
                    captured.read_error = error;
                }
            }
            OutputEvent::Done(OutputStream::Stderr, error) => {
                captured.stderr_done = true;
                if captured.read_error.is_none() {
                    captured.read_error = error;
                }
            }
        }
    }
}

fn join_finished_reader(reader: thread::JoinHandle<()>, stream: &str) -> io::Result<()> {
    if !reader.is_finished() {
        return Ok(());
    }
    reader
        .join()
        .map_err(|_| io::Error::other(format!("{stream} reader thread panicked")))
}

#[cfg(unix)]
fn configure_process_tree(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

#[cfg(not(unix))]
fn configure_process_tree(_command: &mut Command) {}

fn terminate_and_reap(
    child: &mut std::process::Child,
    process_group_id: u32,
    known_status: Option<ExitStatus>,
) -> io::Result<ExitStatus> {
    #[cfg(unix)]
    let kill_error = terminate_unix_process_group(child, process_group_id).err();
    #[cfg(not(unix))]
    let kill_error = {
        let _ = process_group_id;
        child.kill().err()
    };

    if let Some(status) = known_status {
        return match kill_error {
            Some(err) if !kill_error_is_ignorable(&err) => Err(err),
            _ => Ok(status),
        };
    }
    let reap_deadline = Instant::now() + READER_SETTLE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < reap_deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            Ok(None) => {
                return Err(kill_error.unwrap_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out while reaping terminated child",
                    )
                }));
            }
            Err(wait_error) => return Err(kill_error.unwrap_or(wait_error)),
        }
    }
}

#[cfg(unix)]
fn terminate_unix_process_group(
    child: &mut std::process::Child,
    process_group_id: u32,
) -> io::Result<()> {
    const SIGKILL: i32 = 9;

    extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }

    let process_group = i32::try_from(process_group_id)
        .map_err(|_| io::Error::other("child process id exceeds i32"))?;
    let result = unsafe { kill(-process_group, SIGKILL) };
    if result == 0 {
        return Ok(());
    }
    let group_error = io::Error::last_os_error();
    if group_error.raw_os_error() == Some(3) {
        // ESRCH: the group is already gone.
        return match child.try_wait()? {
            Some(_) => Ok(()),
            None => child.kill(),
        };
    }
    let _ = child.kill();
    Err(group_error)
}

fn kill_error_is_ignorable(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(3)
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn captures_both_streams() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf stdout; printf stderr >&2"]);

        let output = run_bounded(
            &mut command,
            Duration::from_secs(5),
            OutputLimits::default(),
        )
        .unwrap();

        assert_eq!(output.termination, CommandTermination::Exited);
        assert!(output.status.success());
        assert_eq!(output.stdout, b"stdout");
        assert_eq!(output.stderr, b"stderr");
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_and_reaps_the_child() {
        let mut command = Command::new("sh");
        command.args(["-c", "printf '%s' \"$$\"; while :; do :; done"]);

        let output = run_bounded(
            &mut command,
            Duration::from_millis(100),
            OutputLimits::default(),
        )
        .unwrap();

        assert_eq!(output.termination, CommandTermination::TimedOut);
        let pid = String::from_utf8(output.stdout).unwrap();
        let status = Command::new("kill")
            .args(["-0", pid.trim()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success(), "timed-out child {pid} is still running");
    }

    #[cfg(unix)]
    #[test]
    fn chatty_process_stays_bounded() {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "while :; do printf '0123456789abcdef0123456789abcdef'; printf 'line\\n' >&2; done",
        ]);

        let output = run_bounded(
            &mut command,
            Duration::from_millis(100),
            OutputLimits::new(1024, 1024),
        )
        .unwrap();

        assert_eq!(output.termination, CommandTermination::TimedOut);
        assert!(output.stdout.len() <= 1024);
        assert!(output.stderr.len() <= 1024);
        assert!(output.stdout_truncated || output.stderr_truncated);
    }

    #[cfg(unix)]
    #[test]
    fn input_reaches_the_child_stdin() {
        let mut command = Command::new("sh");
        command.args(["-c", "cat"]);

        let output = run_bounded_with_input(
            &mut command,
            Some("first line\n둘째 줄".as_bytes()),
            Duration::from_secs(5),
            OutputLimits::default(),
        )
        .unwrap();

        assert!(output.status.success());
        assert_eq!(output.stdout, "first line\n둘째 줄".as_bytes());
    }
}
