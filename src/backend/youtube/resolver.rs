use super::*;
use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::ChildStdin,
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
};

const IDLE: Duration = Duration::from_secs(10 * 60);
const MAX_REPLY: u64 = 512 * 1024;

// Only use the environment of the selected yt-dlp entry point. Standalone
// executables, shell wrappers and unknown launchers keep their CLI semantics.
fn python(program: &Path) -> Option<PathBuf> {
    let path = if program.components().count() > 1 {
        program.to_owned()
    } else {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join(program))
            .find(|path| path.is_file())?
    };
    if !path.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if path.metadata().ok()?.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    let mut script = String::new();
    fs::File::open(path)
        .ok()?
        .take(4096)
        .read_to_string(&mut script)
        .ok()?;
    let interpreter = Path::new(script.lines().next()?.strip_prefix("#!")?);
    (interpreter.is_absolute()
        && interpreter.file_name()?.to_str()?.starts_with("python")
        && script.lines().any(|line| line == "from yt_dlp import main"))
    .then(|| interpreter.to_owned())
}

#[derive(Default)]
pub(super) struct Resolver {
    worker: Option<Worker>,
    cli_only: bool,
}

impl Resolver {
    pub(super) fn stop(&mut self) {
        self.worker = None;
    }

    pub(super) fn resolve(
        &mut self,
        command: &Command,
        id: &str,
        cancel: &AtomicBool,
    ) -> Result<Option<Value>> {
        ensure!(!cancel.load(Ordering::Relaxed), "Loading cancelled");
        if self.cli_only {
            return Ok(None);
        }
        if self
            .worker
            .as_ref()
            .is_some_and(|w| w.last.elapsed() >= IDLE)
        {
            self.stop();
        }
        if self.worker.is_none() {
            let Some(interpreter) = python(Path::new(command.get_program())) else {
                self.cli_only = true;
                return Ok(None);
            };
            let mut launch = Command::new(interpreter);
            #[cfg(test)]
            launch.envs(
                command
                    .get_envs()
                    .filter_map(|(name, value)| Some((name, value?))),
            );
            launch.args(["-I", "-u", "-c", include_str!("resolver.py")]);
            launch.args(
                command
                    .get_args()
                    .take_while(|arg| *arg != "--")
                    .filter(|arg| *arg != "--dump-single-json"),
            );
            match Worker::start(launch, cancel) {
                Ok(worker) => self.worker = Some(worker),
                Err(_) if !cancel.load(Ordering::Relaxed) => {
                    // No video ID has been sent yet. It is safe to use the CLI.
                    self.cli_only = true;
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
        }
        let worker = self.worker.as_mut().unwrap();
        let reply = worker.request(id, cancel);
        if reply.is_err() {
            self.stop();
            // Never replay an attempted request. Use the CLI on the next track
            // after a protocol failure, or restart Python after cancellation.
            self.cli_only = !cancel.load(Ordering::Relaxed);
        }
        reply.map(Some)
    }
}

struct Worker {
    input: ChildStdin,
    replies: Receiver<Value>,
    activity: Sender<bool>,
    reaper: Option<thread::JoinHandle<()>>,
    last: Instant,
}

impl Worker {
    fn start(mut launch: Command, cancel: &AtomicBool) -> Result<Self> {
        let mut child = Process::spawn(
            launch
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )?;
        let input = child.stdin.take().unwrap();
        let mut output = BufReader::new(child.stdout.take().unwrap());
        let (tx, replies) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("yt-dlp replies".into())
            .spawn(move || {
                loop {
                    let mut line = Vec::new();
                    let result = output.by_ref().take(MAX_REPLY).read_until(b'\n', &mut line);
                    if result.is_err() || !line.ends_with(b"\n") {
                        break;
                    }
                    let Ok(reply) = serde_json::from_slice(&line) else {
                        break;
                    };
                    if tx.send(reply).is_err() {
                        break;
                    }
                }
            })?;
        let (activity, idle) = mpsc::channel();
        // Own and reap the process even if no further playback command arrives.
        let reaper = thread::Builder::new()
            .name("yt-dlp lifetime".into())
            .spawn(move || {
                while let Ok(true) = idle.recv_timeout(IDLE) {}
                drop(child);
            })?;
        let worker = Self {
            input,
            replies,
            activity,
            reaper: Some(reaper),
            last: Instant::now(),
        };
        ensure!(
            worker.receive(cancel, Duration::from_secs(10))?["ready"] == true,
            "yt-dlp worker unavailable"
        );
        Ok(worker)
    }

    fn request(&mut self, id: &str, cancel: &AtomicBool) -> Result<Value> {
        ensure!(!cancel.load(Ordering::Relaxed), "Loading cancelled");
        self.last = Instant::now();
        self.activity.send(true)?;
        writeln!(self.input, "{id}")?;
        self.receive(cancel, Duration::from_secs(65))
    }

    fn receive(&self, cancel: &AtomicBool, timeout: Duration) -> Result<Value> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.replies.recv_timeout(Duration::from_millis(10)) {
                Ok(value) => return Ok(value),
                Err(RecvTimeoutError::Disconnected) => anyhow::bail!("yt-dlp worker stopped"),
                Err(RecvTimeoutError::Timeout) => {
                    ensure!(!cancel.load(Ordering::Relaxed), "Loading cancelled");
                    ensure!(Instant::now() < deadline, "yt-dlp worker timed out");
                }
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.activity.send(false);
        if let Some(reaper) = self.reaper.take() {
            let _ = reaper.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::Fixture;
    use super::*;

    fn worker_backend(fixture: &Fixture) -> YouTube {
        let mut youtube = fixture.backend();
        let executable = Path::new(&youtube.program);
        let script = fixture.0.join("yt-dlp");
        fs::write(
            &script,
            format!("#!{}\nfrom yt_dlp import main\n", executable.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        }
        youtube.program = script.into();
        youtube
    }

    fn track(id: &str) -> Track {
        serde_json::from_value(json!({"id":id,"title":"Track","artist":"","duration":null}))
            .unwrap()
    }

    #[test]
    fn one_worker_reuses_metadata_and_honors_rate_limit() {
        let fixture = Fixture::new();
        let mut youtube = worker_backend(&fixture);
        for id in ["abcdefghijk", "abcdefghijk", "5LGUgChapj4"] {
            youtube.resolve(&track(id)).unwrap();
        }
        let error = youtube.resolve(&track("limited0000")).err().unwrap();
        assert!(
            error
                .downcast_ref::<RateLimited>()
                .unwrap()
                .remaining_seconds()
                >= 119
        );
        assert!(
            youtube
                .resolve(&track("failure0000"))
                .err()
                .unwrap()
                .is::<RateLimited>()
        );
        let calls = fs::read_to_string(fixture.0.join("worker-calls")).unwrap();
        assert_eq!(calls.lines().count(), 3);
        assert_eq!(
            calls
                .lines()
                .map(|line| line.split_once(' ').unwrap().0)
                .collect::<HashSet<_>>()
                .len(),
            1
        );
        assert!(fixture.calls().is_empty());
    }

    #[test]
    fn worker_failure_does_not_repeat_a_dispatched_request() {
        let fixture = Fixture::new();
        let mut youtube = worker_backend(&fixture);
        let error = youtube.resolve(&track("failure0000")).err().unwrap();
        assert!(error.to_string().contains("worker stopped"), "{error:#}");
        assert_eq!(
            fs::read_to_string(fixture.0.join("worker-calls"))
                .unwrap()
                .lines()
                .count(),
            1
        );
        assert!(youtube.session.as_ref().unwrap().resolver.cli_only);
    }

    #[test]
    fn superseded_lookups_stop_both_worker_and_cli() {
        for worker in [false, true] {
            let fixture = Fixture::new();
            fs::write(fixture.0.join("block"), "").unwrap();
            let mut youtube = if worker {
                worker_backend(&fixture)
            } else {
                fixture.backend()
            };
            let cancel = std::sync::Arc::new(AtomicBool::new(false));
            let flag = cancel.clone();
            let job = thread::spawn(move || {
                let error = youtube
                    .resolve_cancellable(&track("blocked0000"), &flag)
                    .err()
                    .unwrap();
                assert!(error.to_string().contains("cancelled"));
                youtube
            });
            let calls = fixture
                .0
                .join(if worker { "worker-calls" } else { "calls" });
            let started = Instant::now();
            while !calls.exists() {
                assert!(started.elapsed() < Duration::from_secs(5));
                thread::sleep(Duration::from_millis(5));
            }
            let started = Instant::now();
            cancel.store(true, Ordering::Relaxed);
            let mut youtube = job.join().unwrap();
            assert!(started.elapsed() < Duration::from_secs(2));
            if worker {
                youtube.resolve(&track("abcdefghijk")).unwrap();
                assert_eq!(fs::read_to_string(calls).unwrap().lines().count(), 2);
            }
        }
    }
}
