use super::library::{Library, Provider};
use super::{
    Backend, Feedback, Input, RateLimited, Track, rate_limit::HttpCooldown,
    stream_cache::StreamCache, web,
};
use anyhow::{Context, Result, ensure};
use plavno_platform::process::Process;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    ffi::OsString,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{ChildStdin, ChildStdout, Command, Stdio},
    time::{Duration, Instant},
};

const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

fn helper_program(name: &str, explicit: Option<OsString>, player: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit.filter(|value| !value.is_empty()) {
        return path.into();
    }
    if let Some(directory) = player.and_then(Path::parent) {
        let adjacent = directory.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        if adjacent.is_file() {
            return adjacent;
        }
    }
    name.into()
}

struct Worker {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    _child: Process,
}

impl Worker {
    fn spawn(command: &mut Command) -> std::io::Result<Self> {
        let mut child = Process::spawn(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null()),
        )?;
        Ok(Self {
            stdin: child.stdin.take().unwrap(),
            stdout: BufReader::new(child.stdout.take().unwrap()),
            _child: child,
        })
    }

    fn read_line(&mut self, timeout: Duration) -> Result<String> {
        let deadline = Instant::now() + timeout;
        let mut line = Vec::new();
        loop {
            if self.stdout.buffer().is_empty() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                ensure!(
                    !remaining.is_zero()
                        && plavno_platform::wait_readable(self.stdout.get_ref(), remaining)?,
                    "The service adapter did not respond within {timeout:?}"
                );
            }
            let bytes = match self.stdout.fill_buf() {
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if bytes.is_empty() {
                ensure!(
                    !line.is_empty(),
                    "The service adapter stopped; check its dependencies and credentials"
                );
                break;
            }
            let end = bytes.iter().position(|&byte| byte == b'\n');
            let count = end.map_or(bytes.len(), |index| index + 1);
            ensure!(
                line.len() + count <= MAX_RESPONSE_BYTES,
                "Adapter response exceeded limit"
            );
            line.extend_from_slice(&bytes[..count]);
            self.stdout.consume(count);
            if end.is_some() {
                break;
            }
        }
        String::from_utf8(line).context("Invalid UTF-8 in adapter response")
    }
}

pub struct Bridge {
    key: &'static str,
    name: &'static str,
    profile: PathBuf,
    library: Library,
    seed: Option<String>,
    worker: Option<Worker>,
    played: VecDeque<String>,
    streams: StreamCache,
    cooldown: Option<HttpCooldown>,
}

impl Bridge {
    pub fn new(key: &'static str, name: &'static str, profile: PathBuf) -> Self {
        Self {
            key,
            name,
            library: Library::new(Provider::Spotify, &profile),
            profile,
            seed: None,
            worker: None,
            played: VecDeque::new(),
            streams: StreamCache::default(),
            cooldown: None,
        }
    }

    pub fn with_seed(mut self, seed: Option<&str>) -> Self {
        self.seed = seed.map(str::to_owned);
        self
    }

    fn recommendations(&mut self, history: &[String], liked: Option<&Track>) -> Result<Vec<Track>> {
        let mut tracks: Vec<Track> = serde_json::from_value(self.call("more", liked, history)?)
            .context("Invalid wave tracks")?;
        sanitize_covers(&mut tracks);
        self.library.spotify_batch(&tracks);
        Ok(tracks)
    }

    fn command(&self) -> (PathBuf, Vec<String>) {
        let (name, variable) = ("plavno-spotify", "PLAVNO_SPOTIFY_HELPER");
        (
            helper_program(
                name,
                std::env::var_os(variable),
                std::env::current_exe().ok().as_deref(),
            ),
            vec![],
        )
    }

    fn call(&mut self, method: &str, track: Option<&Track>, history: &[String]) -> Result<Value> {
        self.cooldown
            .get_or_insert_with(|| {
                let mut cooldown = HttpCooldown::new(self.name);
                let profile = web::profile(&self.profile).unwrap_or_default();
                cooldown.bind(&self.profile, profile["token"].as_str().unwrap_or_default());
                cooldown
            })
            .guard()?;
        if self.worker.is_none() {
            let (program, args) = self.command();
            let worker = Worker::spawn(Command::new(program).args(args)).map_err(|error| {
                anyhow::anyhow!(
                    "Cannot start {} adapter: {error}; put the helper next to plavno or on PATH",
                    self.name,
                )
            })?;
            self.worker = Some(worker);
        }
        let mut request = json!({"source":self.key,"profile":self.profile,"seed":self.seed,"method":method,"track":track,"history":history});
        if let Some(fingerprint) = self.library.token_fingerprint() {
            request["profile_sha256"] = json!(fingerprint);
        }
        if method == "more" {
            request["played"] = json!(self.played);
        }
        let result = (|| {
            let worker = self.worker.as_mut().unwrap();
            let cooldown = self.cooldown.as_ref().unwrap();
            serde_json::to_writer(&mut worker.stdin, &request)?;
            worker.stdin.write_all(b"\n")?;
            worker.stdin.flush()?;
            let line = worker.read_line(Duration::from_secs(65))?;
            let response: Value =
                serde_json::from_str(&line).context("Invalid adapter response")?;
            if response["http_status"].as_u64() == Some(429) {
                return Err(cooldown.record(None).into());
            }
            if let Some(error) = response["error"].as_str() {
                anyhow::bail!("{error}");
            }
            Ok(response["result"].clone())
        })();
        if result
            .as_ref()
            .is_err_and(|error: &anyhow::Error| !error.is::<RateLimited>())
        {
            self.worker = None;
        }
        result
    }
}

impl Backend for Bridge {
    fn suspend(&mut self) {
        self.worker = None;
    }
    fn key(&self) -> &'static str {
        self.key
    }
    fn name(&self) -> &'static str {
        self.name
    }
    fn start(&mut self) -> Result<Vec<Track>> {
        self.worker = None;
        self.played.clear();
        let mut tracks: Vec<Track> = serde_json::from_value(self.call("start", None, &[])?)
            .context("Invalid wave tracks")?;
        sanitize_covers(&mut tracks);
        self.library.spotify_batch(&tracks);
        Ok(tracks)
    }
    fn more(&mut self, history: &[String]) -> Result<Vec<Track>> {
        self.recommendations(history, None)
    }
    fn refresh_wave(
        &mut self,
        track: &Track,
        liked: bool,
        history: &[String],
        _: usize,
    ) -> Result<Vec<Track>> {
        self.recommendations(history, liked.then_some(track))
    }
    fn resolve(&mut self, track: &Track) -> Result<Input> {
        if let Some(input) = self.streams.get(&track.id) {
            return Ok(input);
        }
        let value = self.call("resolve", Some(track), &[])?;
        let url = value["url"]
            .as_str()
            .context("The service did not provide a full audio stream")?
            .to_owned();
        ensure!(url.starts_with("https://"), "Insecure service stream URL");
        let bytes = value["key"]
            .as_array()
            .context("Missing Spotify audio key")?;
        let key: Vec<u8> = bytes
            .iter()
            .map(|b| {
                b.as_u64()
                    .filter(|b| *b < 256)
                    .map(|b| b as u8)
                    .context("Invalid audio key")
            })
            .collect::<Result<_>>()?;
        let key: [u8; 16] = key
            .try_into()
            .map_err(|_| anyhow::anyhow!("Invalid audio key length"))?;
        let hint = match value["hint"].as_str() {
            Some("flac") => "flac",
            Some("mp3") => "mp3",
            _ => "ogg",
        };
        let input = Input::Stream {
            url,
            key: Some(key),
            iv: [
                0x72, 0xe0, 0x67, 0xfb, 0xdd, 0xcb, 0xcf, 0x77, 0xeb, 0xe8, 0xbc, 0x64, 0x3f, 0x63,
                0x0d, 0x93,
            ],
            skip: value["skip"].as_u64().unwrap_or(0),
            hint,
            quality: value["quality"].as_str().unwrap_or("Spotify audio").into(),
        };
        self.streams.insert(&track.id, &input);
        Ok(input)
    }

    fn invalidate_stream(&mut self, track: &Track) {
        self.streams.remove(&track.id);
    }

    fn feedback(&mut self, track: &Track, kind: Feedback, _: f64) -> Result<()> {
        if matches!(kind, Feedback::Listened) {
            self.played.retain(|id| id != &track.id);
            self.played.push_back(track.id.clone());
            if self.played.len() > 100 {
                self.played.pop_front();
            }
        }
        Ok(())
    }

    fn supports_favorites(&self) -> bool {
        self.library.available()
    }

    fn favorite_state(&mut self, track: &Track) -> Result<Option<bool>> {
        self.library.state(&track.id)
    }

    fn toggle_favorite(&mut self, track: &Track) -> Result<bool> {
        self.library.toggle(&track.id)
    }

    fn set_dislike(&mut self, track: &Track, disliked: bool) -> Result<bool> {
        if disliked {
            self.played.retain(|id| id != &track.id);
        }
        Ok(false)
    }
}

fn sanitize_covers(tracks: &mut [Track]) {
    for track in tracks {
        track.cover_url = track.remote_cover().and_then(super::remote_cover_url);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spotify_library_does_not_start_the_playback_helper() {
        let dir = std::env::temp_dir().join(format!("plavno-sp-liked-{}", std::process::id()));
        let path = dir.join("spotify.json");
        crate::config::save_private(&path, br#"{"token":"test-token"}"#).unwrap();
        let mut backend = Bridge::new("spotify", "Spotify", path);
        assert!(backend.supports_favorites());
        assert!(!backend.supports_favorites_shuffle());
        let (base, server) = web::fixture_server(|_| vec!["[true]".into(), String::new()]);
        backend.library.use_fixture(&base);
        let track: Track = serde_json::from_value(
            json!({"id":"spotify:track:0000000000000000000001","artist":"Artist","title":"Track"}),
        )
        .unwrap();
        assert_eq!(backend.favorite_state(&track).unwrap(), Some(true));
        assert!(!backend.toggle_favorite(&track).unwrap());
        assert_eq!(backend.favorite_state(&track).unwrap(), Some(false));
        assert!(backend.worker.is_none());
        assert_eq!(server.join().unwrap().len(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn spotify_only_forwards_listened_tracks_on_the_next_batch() {
        let mut backend = Bridge::new("spotify", "Spotify", PathBuf::from("unused"));
        backend.worker = Some(
            Worker::spawn(Command::new("sh").args([
                "-c",
                r#"IFS= read -r line; printf '{"result":%s}\n' "$line""#,
            ]))
            .unwrap(),
        );
        let mut song: Track =
            serde_json::from_value(json!({"id":"first","title":"Test","artist":"Test"})).unwrap();
        backend.feedback(&song, Feedback::Listened, 30.0).unwrap();
        song.id = "skipped".into();
        backend.feedback(&song, Feedback::Started, 0.0).unwrap();
        backend.feedback(&song, Feedback::Skipped, 1.0).unwrap();
        song.id = "blocked".into();
        backend.feedback(&song, Feedback::Listened, 30.0).unwrap();
        backend.set_dislike(&song, true).unwrap();
        let request = backend
            .call("more", None, &["first".into(), "unplayed".into()])
            .unwrap();
        assert_eq!(request["played"], json!(["first"]));
        assert_eq!(request["history"], json!(["first", "unplayed"]));
    }

    #[cfg(unix)]
    #[test]
    fn adapter_reads_buffered_responses_and_times_out_on_partial_lines() {
        let mut worker = Worker::spawn(
            Command::new("sh").args(["-c", r"printf 'one\ntwo\npartial'; read -r line"]),
        )
        .unwrap();
        assert_eq!(worker.read_line(Duration::from_secs(2)).unwrap(), "one\n");
        assert_eq!(worker.read_line(Duration::from_secs(2)).unwrap(), "two\n");
        let error = worker.read_line(Duration::from_millis(100)).unwrap_err();
        assert!(error.to_string().contains("did not respond"));
    }

    #[test]
    fn helpers_are_found_beside_the_player_with_explicit_overrides_and_path_fallback() {
        let directory = std::env::temp_dir().join(format!(
            "plavno-adjacent-helpers-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&directory).unwrap();
        let player = directory.join(format!("plavno{}", std::env::consts::EXE_SUFFIX));
        let name = "plavno-spotify";
        assert_eq!(
            helper_program(name, None, Some(&player)),
            PathBuf::from(name)
        );
        let helper = directory.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&helper, b"fixture").unwrap();
        assert_eq!(helper_program(name, None, Some(&player)), helper);
        let explicit = directory.join("explicit-helper");
        assert_eq!(
            helper_program(name, Some(explicit.clone().into_os_string()), Some(&player)),
            explicit
        );
        assert_eq!(helper_program(name, None, None), PathBuf::from(name));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn bridge_sanitizes_non_http_cover_urls() {
        let mut tracks = vec![
            Track {
                source: String::new(),
                id: "1".into(),
                title: "One".into(),
                artist: "Artist".into(),
                duration: None,
                cover_url: Some("embedded:file:///etc/passwd".into()),
                cover_edge: None,
                genre: None,
                batch: String::new(),
            },
            Track {
                source: String::new(),
                id: "2".into(),
                title: "Two".into(),
                artist: "Artist".into(),
                duration: None,
                cover_url: Some("https://cdn.example/cover.jpg".into()),
                cover_edge: Some(400),
                genre: None,
                batch: String::new(),
            },
        ];
        sanitize_covers(&mut tracks);
        assert_eq!(tracks[0].cover_url, None);
        assert_eq!(
            tracks[1].cover_url.as_deref(),
            Some("https://cdn.example/cover.jpg")
        );
    }
}
