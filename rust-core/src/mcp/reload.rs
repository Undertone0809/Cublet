//! The host owns this stdio connection. Only its bundled worker is replaced.
use super::{
    error, read_request, send_response, valid_envelope, APP_VERSION, MAX_RESPONSE, WORKER_STATUS,
};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TrySendError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const CHECK_INTERVAL: Duration = Duration::from_secs(1);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_INTERVAL: Duration = Duration::from_secs(10);
const DRAIN_TIMEOUT: Duration = Duration::from_millis(2_500);

pub(super) fn bundled_executable() -> Option<PathBuf> {
    APP_VERSION?;
    let executable = std::env::current_exe().ok()?.canonicalize().ok()?;
    crate::skill::bundled_resources(&executable)?;
    Some(executable)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
}

impl FileIdentity {
    fn at(path: &Path) -> Option<Self> {
        let file = fs::symlink_metadata(path).ok()?;
        if !file.is_file() {
            return None;
        }
        Some(Self {
            device: file.dev(),
            inode: file.ino(),
            size: file.len(),
            modified: (file.mtime(), file.mtime_nsec()),
        })
    }
}

fn verify_bundle(executable: &Path) -> Result<(), String> {
    // Local debug fixtures exercise the native handoff with owned bundles.
    if cfg!(debug_assertions) {
        return Ok(());
    }
    let bundle = executable
        .ancestors()
        .nth(4)
        .ok_or("Missing Cublet bundle")?;
    let signing_requirement = "=anchor apple generic and certificate leaf[subject.OU] = QRP7F2GTGJ";
    let bundle_requirement = format!(
        "{signing_requirement} and identifier \"com.zeeland.codex-storage-manager.electron\""
    );
    for (path, requirement) in [
        (bundle, bundle_requirement.as_str()),
        (executable, signing_requirement),
    ] {
        let result = Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict", "-R", requirement])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| e.to_string())?;
        if !result.success() {
            return Err("Cublet MCP replacement signature could not be verified".into());
        }
    }
    Ok(())
}

// The host can close while its last request still occupies the one-slot queue.
// Start the deadline immediately, but only close the worker pipe once that
// request has been taken by the supervisor and sent to the worker.
#[derive(Default)]
struct HostEof {
    deadline: OnceLock<Instant>,
    queue_drained: AtomicBool,
}

enum ReplyWait<'a> {
    Control,
    Client(&'a HostEof),
}

struct Worker {
    process: Child,
    input: Option<ChildStdin>,
    replies: Receiver<Value>,
    drain_deadline: Option<Instant>,
}

impl Worker {
    fn launch(path: &Path, args: &[String]) -> Result<Self, String> {
        let process = Command::new(path)
            .arg("--mcp-worker")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let mut worker = Self::from_process(process);
        worker.status()?;
        Ok(worker)
    }

    fn from_process(mut process: Child) -> Self {
        let input = process.stdin.take().expect("configured pipe");
        let mut output = BufReader::new(process.stdout.take().expect("configured pipe"));
        let (send, replies) = mpsc::sync_channel(1);
        std::thread::spawn(move || loop {
            let mut line = Vec::new();
            if output
                .by_ref()
                .take((MAX_RESPONSE + 1) as u64)
                .read_until(b'\n', &mut line)
                .is_err()
                || line.last() != Some(&b'\n')
            {
                break;
            }
            let Ok(value) = serde_json::from_slice(&line) else {
                break;
            };
            if send.send(value).is_err() {
                break;
            }
        });
        Self {
            process,
            input: Some(input),
            replies,
            drain_deadline: None,
        }
    }

    fn exchange(&mut self, request: &Value, wait: ReplyWait<'_>) -> Result<Value, String> {
        if let ReplyWait::Client(eof) = wait {
            if let Some(&deadline) = eof.deadline.get() {
                self.drain_deadline = Some(deadline);
                if Instant::now() >= deadline {
                    return Err("Cublet MCP worker drain deadline expired".into());
                }
            }
        }
        let input = self.input.as_mut().ok_or("Cublet MCP worker is retiring")?;
        send_response(input, request).map_err(|e| e.to_string())?;
        if valid_envelope(request) && request.get("id").is_none() {
            return Ok(Value::Null);
        }
        let reply = match wait {
            ReplyWait::Control => self.replies.recv_timeout(STARTUP_TIMEOUT).ok(),
            // Client operations have no deadline while their host is live.
            // After EOF, give the final reply and process exit one shared grace period.
            ReplyWait::Client(eof) => loop {
                let mut poll = Duration::from_millis(100);
                if let Some(&deadline) = eof.deadline.get() {
                    self.drain_deadline = Some(deadline);
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if eof.queue_drained.load(Ordering::Acquire) {
                        drop(self.input.take());
                        break self.replies.recv_timeout(remaining).ok();
                    }
                    if remaining.is_zero() {
                        break None;
                    }
                    poll = poll.min(remaining);
                }
                match self.replies.recv_timeout(poll) {
                    Ok(value) => break Some(value),
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break None,
                }
            },
        }
        .ok_or("Cublet MCP worker did not respond")?;
        if reply["jsonrpc"] != "2.0" || reply["id"] != request["id"] {
            return Err("Unexpected Cublet MCP worker response".into());
        }
        Ok(reply)
    }

    fn status(&mut self) -> Result<bool, String> {
        let reply = self.exchange(
            &json!({
                "jsonrpc":"2.0", "id":"cublet-worker-status", "method":WORKER_STATUS
            }),
            ReplyWait::Control,
        )?;
        reply["result"]["busy"]
            .as_bool()
            .ok_or_else(|| "Incompatible Cublet MCP worker".into())
    }

    fn close_input(&mut self, timeout: Duration) -> Instant {
        drop(self.input.take());
        *self
            .drain_deadline
            .get_or_insert_with(|| Instant::now() + timeout)
    }

    fn shutdown(&mut self, timeout: Duration) {
        // The worker joins deferred cache publication when its input reaches
        // EOF. Keep the reply reader alive until it exits.
        let deadline = self.close_input(timeout);
        loop {
            match self.process.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(
                        Duration::from_millis(10)
                            .min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
                _ => break,
            }
        }
        eprintln!("Cublet MCP worker did not exit after EOF; forcing termination");
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Host EOF, hot replacement and broken host pipes all retire through
        // the same bounded path. Never kill a worker that has already exited.
        self.shutdown(DRAIN_TIMEOUT);
    }
}

#[derive(Default)]
struct Connection {
    negotiated: Option<Value>,
    ready: bool,
}

impl Connection {
    fn record(&mut self, request: &Value, reply: &Value) {
        if request["method"] == "initialize" && reply["result"].is_object() {
            self.negotiated = Some(reply["result"].clone());
        } else if request["method"] == "notifications/initialized"
            && valid_envelope(request)
            && request.get("id").is_none()
            && self.negotiated.is_some()
        {
            self.ready = true;
        }
    }

    fn restore(&self, worker: &mut Worker) -> Result<(), String> {
        if let Some(previous) = &self.negotiated {
            // The supervisor is the new worker's client. Keep the startup
            // frame bounded independently of the host's initialize payload.
            let request = json!({
                "jsonrpc":"2.0", "id":"cublet-worker-initialize", "method":"initialize",
                "params":{"protocolVersion":previous["protocolVersion"], "capabilities":{},
                    "clientInfo":{"name":"Cublet MCP supervisor","version":super::server_version()}}
            });
            let next = worker.exchange(&request, ReplyWait::Control)?;
            if next["result"]["protocolVersion"] != previous["protocolVersion"]
                || next["result"]["capabilities"] != previous["capabilities"]
                || next["result"]["serverInfo"]["name"] != previous["serverInfo"]["name"]
            {
                return Err("Cublet MCP worker changed the negotiated protocol".into());
            }
        }
        if self.ready {
            worker.exchange(
                &json!({"jsonrpc":"2.0", "method":"notifications/initialized"}),
                ReplyWait::Control,
            )?;
        }
        Ok(())
    }
}

type Frame = io::Result<Option<Result<Value, Value>>>;

// A pipe or socket reports hangup even with unread bytes. Wait only for
// hangup, since ordinary readable data could otherwise cause a busy loop.
fn host_hung_up(host: BorrowedFd<'_>) -> bool {
    let mut descriptor = libc::pollfd {
        fd: host.as_raw_fd(),
        events: libc::POLLHUP,
        revents: 0,
    };
    // SAFETY: descriptor is writable for one pollfd and host stays borrowed.
    let result = unsafe { libc::poll(&mut descriptor, 1, 10) };
    if result < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
        std::thread::sleep(Duration::from_millis(10));
    }
    result > 0 && descriptor.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

fn read_frames(
    mut input: impl BufRead,
    send: mpsc::SyncSender<Frame>,
    eof: &HostEof,
    host: Option<BorrowedFd<'_>>,
) {
    // Redirected regular files and in-memory input are finite, with no live
    // writer to wait for. Inspect metadata without reading any input bytes.
    let host = host.filter(|fd| {
        !fd.try_clone_to_owned()
            .and_then(|file| fs::File::from(file).metadata())
            .is_ok_and(|meta| meta.is_file())
    });
    'read: loop {
        let mut frame = read_request(&mut input);
        let done = !matches!(&frame, Ok(Some(_)));
        // A third request can fill the reader while the second occupies the
        // queue. Observe closure without consuming or dropping later frames.
        while !done && eof.deadline.get().is_none() {
            frame = match send.try_send(frame) {
                Ok(()) => continue 'read,
                Err(TrySendError::Disconnected(_)) => return,
                Err(TrySendError::Full(frame)) => frame,
            };
            if host.is_none_or(host_hung_up) {
                break;
            }
        }
        eof.deadline.get_or_init(|| Instant::now() + DRAIN_TIMEOUT);
        if send.send(frame).is_err() {
            break;
        }
        if done {
            // With one queue slot, enqueuing EOF proves the last client frame
            // has been taken by the supervisor. Never close stdin before that.
            eof.queue_drained.store(true, Ordering::Release);
            break;
        }
    }
}

pub(super) fn run(executable: PathBuf, args: &[String]) -> Result<(), String> {
    let mut identity = FileIdentity::at(&executable).ok_or("Bundled MCP executable is missing")?;
    let mut worker = Worker::launch(&executable, args)?;
    let mut connection = Connection::default();
    let mut failure = None;
    let (send, frames) = mpsc::sync_channel(1);
    let eof = Arc::new(HostEof::default());
    let reader_eof = eof.clone();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        read_frames(stdin.lock(), send, &reader_eof, Some(stdin.as_fd()));
    });
    let mut output = io::BufWriter::new(io::stdout().lock());
    loop {
        let frame = frames.recv_timeout(CHECK_INTERVAL);
        if let Some(&deadline) = eof.deadline.get() {
            worker.drain_deadline = Some(deadline);
        }
        if matches!(&frame, Ok(Ok(None)) | Err(RecvTimeoutError::Disconnected)) {
            break;
        }
        if let Some(next) = FileIdentity::at(&executable)
            .filter(|next| *next != identity && eof.deadline.get().is_none())
        {
            let backed_off = failure.is_some_and(|(failed, at): (FileIdentity, Instant)| {
                failed == next && at.elapsed() < RETRY_INTERVAL
            });
            if !backed_off && !worker.status()? {
                let candidate = (|| -> Result<Worker, String> {
                    verify_bundle(&executable)?;
                    if FileIdentity::at(&executable) != Some(next) {
                        return Err("Cublet bundle changed during signature verification".into());
                    }
                    let mut candidate = Worker::launch(&executable, args)?;
                    connection.restore(&mut candidate)?;
                    if FileIdentity::at(&executable) != Some(next) {
                        return Err("Cublet bundle changed again during MCP startup".into());
                    }
                    Ok(candidate)
                })();
                match candidate {
                    Ok(candidate) => {
                        worker = candidate;
                        identity = next;
                        failure = None;
                        if connection.ready {
                            send_response(
                                &mut output,
                                &json!({
                                    "jsonrpc":"2.0", "method":"notifications/tools/list_changed"
                                }),
                            )
                            .map_err(|e| e.to_string())?;
                        }
                    }
                    Err(e) => {
                        if failure.is_none_or(|(failed, _)| failed != next) {
                            eprintln!("Cublet MCP will retry switching workers: {e}");
                        }
                        failure = Some((next, Instant::now()));
                    }
                }
            }
        }
        let response = match frame {
            Err(RecvTimeoutError::Timeout) => continue,
            Ok(Err(e)) => return Err(e.to_string()),
            Ok(Ok(Some(Err(response)))) => response,
            Ok(Ok(Some(Ok(request)))) => {
                if request["method"] == WORKER_STATUS {
                    if request.get("id").is_none() {
                        continue;
                    }
                    error(request["id"].clone(), -32601, "Method not found")
                } else {
                    let response = worker.exchange(&request, ReplyWait::Client(&eof))?;
                    connection.record(&request, &response);
                    if response.is_null() {
                        continue;
                    }
                    response
                }
            }
            Ok(Ok(None)) | Err(RecvTimeoutError::Disconnected) => break,
        };
        send_response(&mut output, &response).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::ChildStdout;

    // A real pipe is important here: the marker can only be written if the
    // supervisor drops its own copy of stdin without killing the worker.
    fn fixture(script: &str) -> (Worker, ChildStdout) {
        let mut process = Command::new("/bin/sh")
            .args(["-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = process.stdin.take();
        let output = process.stdout.take().unwrap();
        let (_, replies) = mpsc::sync_channel(1);
        (
            Worker {
                process,
                input,
                replies,
                drain_deadline: None,
            },
            output,
        )
    }

    fn marker(mut output: ChildStdout) -> String {
        let mut bytes = String::new();
        output.read_to_string(&mut bytes).unwrap();
        bytes
    }

    fn hung_exchange_worker() -> Worker {
        // A finite sleep also bounds the tests if EOF is lost.
        Worker::from_process(
            Command::new("/bin/sh")
                .args(["-c", "read -r first && exec /bin/sleep 6"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }

    #[test]
    fn eof_preserves_the_queued_final_request_and_its_reply() {
        let process = Command::new("/bin/sh")
            .args([
                "-c",
                r#"
                read -r first || exit 1
                sleep 0.15
                printf '%s\n' "$first"
                read -r middle || exit 2
                printf '%s\n' "$middle"
                read -r last || exit 2
                if read -r extra; then exit 3; fi
                printf '%s\n' "$last"
            "#,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut worker = Worker::from_process(process);
        let requests = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"first"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"middle"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"last"}"#,
            "\n"
        );
        let eof = HostEof::default();
        std::thread::scope(|scope| {
            let (send, frames) = mpsc::sync_channel(1);
            let reader = scope.spawn(|| read_frames(requests.as_bytes(), send, &eof, None));
            let read = || frames.recv().unwrap().unwrap().unwrap().unwrap();
            let first = read();
            assert!(!eof.queue_drained.load(Ordering::Acquire));
            assert_eq!(
                worker.exchange(&first, ReplyWait::Client(&eof)).unwrap()["id"],
                1
            );
            let middle = read();
            assert_eq!(
                worker.exchange(&middle, ReplyWait::Client(&eof)).unwrap()["id"],
                2
            );
            let last = read();
            reader.join().unwrap();
            assert!(eof.queue_drained.load(Ordering::Acquire));
            assert_eq!(
                worker.exchange(&last, ReplyWait::Client(&eof)).unwrap()["id"],
                3
            );
        });
    }

    #[test]
    fn eof_bounds_a_hung_exchange_even_when_the_final_request_fills_the_queue() {
        let mut worker = hung_exchange_worker();
        let requests = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"hung"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"queued"}"#,
            "\n"
        );
        let (send, frames) = mpsc::sync_channel(1);
        let eof = Arc::new(HostEof::default());
        let reader_eof = eof.clone();
        let reader =
            std::thread::spawn(move || read_frames(requests.as_bytes(), send, &reader_eof, None));
        let first = frames.recv().unwrap().unwrap().unwrap().unwrap();
        let start = Instant::now();
        let reply = worker.exchange(&first, ReplyWait::Client(&eof));
        assert!(reply.is_err());
        assert!(!eof.queue_drained.load(Ordering::Acquire));
        let deadline = *eof.deadline.get().expect("EOF published before sentinel");
        assert_eq!(worker.drain_deadline, Some(deadline));
        assert!(Instant::now() >= deadline);
        assert!(
            worker.input.is_some(),
            "queued frame still needs the worker pipe"
        );
        let queued = frames.recv().unwrap().unwrap().unwrap().unwrap();
        reader.join().unwrap();
        assert_eq!(queued["id"], 2);
        assert!(worker.exchange(&queued, ReplyWait::Client(&eof)).is_err());
        worker.shutdown(DRAIN_TIMEOUT);
        assert!(start.elapsed() < DRAIN_TIMEOUT + Duration::from_secs(1));
        assert!(!worker.process.try_wait().unwrap().unwrap().success());
    }

    #[test]
    fn eof_bounds_a_hung_first_exchange_with_three_pipelined_requests() {
        let (input, mut host) = io::pipe().unwrap();
        let (send, frames) = mpsc::sync_channel(1);
        let eof = Arc::new(HostEof::default());
        let reader_eof = eof.clone();
        let reader = std::thread::spawn(move || {
            read_frames(
                BufReader::new(&input),
                send,
                &reader_eof,
                Some(input.as_fd()),
            );
        });
        for id in 1..=3 {
            writeln!(host, r#"{{"jsonrpc":"2.0","id":{id},"method":"ping"}}"#).unwrap();
        }
        let first = frames.recv().unwrap().unwrap().unwrap().unwrap();
        let mut worker = hung_exchange_worker();
        let waiting = eof.clone();
        let exchange = std::thread::spawn(move || {
            let reply = worker.exchange(&first, ReplyWait::Client(&waiting));
            (worker, reply)
        });
        // Request two occupies the queue and the reader holds request three.
        // Saturation alone must never start a timeout on a live client.
        std::thread::sleep(Duration::from_millis(100));
        assert!(eof.deadline.get().is_none());
        let closed = Instant::now();
        drop(host);
        let (mut worker, reply) = exchange.join().unwrap();
        assert!(reply.is_err());
        assert!(!eof.queue_drained.load(Ordering::Acquire));
        let deadline = *eof
            .deadline
            .get()
            .expect("closure observed under backpressure");
        assert_eq!(worker.drain_deadline, Some(deadline));
        assert!(Instant::now() >= deadline);
        worker.shutdown(DRAIN_TIMEOUT);
        assert!(closed.elapsed() < DRAIN_TIMEOUT + Duration::from_secs(1));
        assert!(!worker.process.try_wait().unwrap().unwrap().success());
        drop(frames);
        reader.join().unwrap();
    }

    #[test]
    fn eof_is_visible_with_unread_frames_still_in_the_pipe() {
        let (input, mut host) = io::pipe().unwrap();
        for id in 1..=16 {
            writeln!(host, r#"{{"jsonrpc":"2.0","id":{id},"method":"ping"}}"#).unwrap();
        }
        drop(host);
        let eof = HostEof::default();
        std::thread::scope(|scope| {
            let (send, frames) = mpsc::sync_channel(1);
            scope.spawn(|| {
                // Leave later frames in the kernel pipe, outside BufReader.
                read_frames(
                    BufReader::with_capacity(1, &input),
                    send,
                    &eof,
                    Some(input.as_fd()),
                );
            });
            let start = Instant::now();
            while eof.deadline.get().is_none() && start.elapsed() < Duration::from_secs(1) {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(eof.deadline.get().is_some());
            assert!(!eof.queue_drained.load(Ordering::Acquire));
            for id in 1..=16 {
                assert_eq!(frames.recv().unwrap().unwrap().unwrap().unwrap()["id"], id);
            }
            assert!(frames.recv().unwrap().unwrap().is_none());
        });
    }

    #[test]
    fn host_eof_waits_for_worker_publication() {
        let (worker, output) = fixture("read -r line || printf joined");
        drop(worker);
        assert_eq!(marker(output), "joined");
    }

    #[test]
    fn hot_reload_drains_old_worker_beyond_half_a_second() {
        let (mut worker, old) = fixture("read -r line || { sleep 0.65; printf flushed; }");
        let (candidate, next) = fixture("read -r line || printf replacement");
        let old_pid = worker.process.id();
        worker = candidate;
        assert_ne!(worker.process.id(), old_pid);
        assert_eq!(marker(old), "flushed");
        drop(worker);
        assert_eq!(marker(next), "replacement");
    }

    #[test]
    fn hung_worker_is_killed_and_reaped_after_grace_period() {
        let (mut worker, _) = fixture("exec /bin/sleep 30");
        let start = Instant::now();
        worker.shutdown(Duration::from_millis(50));
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(!worker.process.try_wait().unwrap().unwrap().success());
    }
}
