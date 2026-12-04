use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    fmt,
    io::{self, BufRead, Read, Write},
    process::{Command, Stdio},
    sync::{OnceLock, mpsc},
    time::Duration,
};

const ERROR_PREFIX: &str = "PLAVNO_STREAM_ERROR=";

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    MissingFfmpeg,
    Http(u16),
    RateLimited(u64),
    Timeout,
    Connection,
    Tls,
    InvalidAudio,
    Failed,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingFfmpeg => f.write_str("ffmpeg not found; install it or set PLAVNO_FFMPEG"),
            Self::Http(status) => write!(f, "Audio CDN returned HTTP {status}"),
            Self::RateLimited(wait) => {
                write!(f, "Audio CDN rate limit (HTTP 429); retry in {wait}s")
            }
            Self::Timeout => f.write_str("Audio download timed out"),
            Self::Connection => f.write_str("Audio CDN connection failed"),
            Self::Tls => f.write_str("Audio download failed: TLS connection error"),
            Self::InvalidAudio => f.write_str("ffmpeg could not recognize the audio stream"),
            Self::Failed => {
                f.write_str("Audio conversion failed; check stream access and ffmpeg support")
            }
        }
    }
}

impl std::error::Error for Failure {}

fn read_diagnostics(mut reader: impl Read) -> String {
    const LIMIT: usize = 64 * 1024;
    let mut tail = Vec::new();
    let mut chunk = [0u8; 8 * 1024];
    while let Ok(count) = reader.read(&mut chunk) {
        if count == 0 {
            break;
        }
        if count >= LIMIT {
            tail.clear();
            tail.extend_from_slice(&chunk[count - LIMIT..count]);
        } else {
            let overflow = (tail.len() + count).saturating_sub(LIMIT);
            if overflow > 0 {
                tail.drain(..overflow);
            }
            tail.extend_from_slice(&chunk[..count]);
        }
    }
    String::from_utf8_lossy(&tail).into_owned()
}

pub fn read_failure(reader: impl Read) -> Option<Failure> {
    read_diagnostics(reader).lines().find_map(|line| {
        let failure: Failure = serde_json::from_str(line.strip_prefix(ERROR_PREFIX)?).ok()?;
        match failure {
            Failure::Http(status) if !(400..600).contains(&status) => None,
            Failure::RateLimited(wait) if wait > 86_400 => None,
            _ => Some(failure),
        }
    })
}

fn conversion_failure(stderr: &str) -> Failure {
    static STATUS: OnceLock<regex_lite::Regex> = OnceLock::new();
    let status = STATUS.get_or_init(|| {
        regex_lite::Regex::new(r"(?i)(?:HTTP error |server returned )([45][0-9]{2})").unwrap()
    });
    if let Some(code) = status.captures(stderr).and_then(|c| c[1].parse().ok()) {
        return Failure::Http(code);
    }
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("timed out") {
        Failure::Timeout
    } else if [
        "connection refused",
        "network is unreachable",
        "no route to host",
        "failed to resolve hostname",
        "name or service not known",
        "temporary failure in name resolution",
    ]
    .iter()
    .any(|message| lower.contains(message))
    {
        Failure::Connection
    } else if lower.contains("[tls ")
        || lower.contains("tls handshake")
        || lower.contains("certificate")
    {
        Failure::Tls
    } else if lower.contains("invalid data found") || lower.contains("could not find codec") {
        Failure::InvalidAudio
    } else {
        Failure::Failed
    }
}

fn playlist(url: &str) -> Result<String> {
    let parsed = url::Url::parse(url).context("Invalid stream URL")?;
    ensure!(
        parsed.scheme() == "https"
            || parsed.scheme() == "http"
                && parsed
                    .host_str()
                    .is_some_and(|host| matches!(host, "127.0.0.1" | "localhost" | "[::1]")),
        "Insecure stream URL"
    );
    ensure!(!url.contains(['\n', '\r', '\0']), "Invalid stream URL");
    let escaped = parsed.as_str().replace('\'', "'\\''");
    Ok(format!(
        "ffconcat version 1.0\nfile '{escaped}'\noption rw_timeout 10000000\noption user_agent '{}'\n",
        crate::backend::web::USER_AGENT
    ))
}

pub fn run() -> Result<()> {
    let result = convert();
    if let Err(error) = &result {
        let failure = error
            .downcast_ref::<Failure>()
            .copied()
            .unwrap_or(Failure::Failed);
        eprintln!("{ERROR_PREFIX}{}", serde_json::to_string(&failure)?);
    }
    result
}

fn convert() -> Result<()> {
    let mut line = String::new();
    io::stdin().lock().take(1024 * 1024).read_line(&mut line)?;
    let request: Value =
        serde_json::from_str(&line).map_err(|_| anyhow::anyhow!("Invalid stream request"))?;
    let url = request["url"].as_str().context("Missing stream URL")?;
    let list = playlist(url)?;
    let direct = request["direct"].as_bool() == Some(true);
    let cooldown = crate::backend::rate_limit::HttpCooldown::audio(url);
    if !direct {
        cooldown
            .guard()
            .map_err(|limit| Failure::RateLimited(limit.remaining_seconds()))?;
    }
    let headers: Vec<(String, String)> = if request["headers"].is_null() {
        Vec::new()
    } else {
        serde_json::from_value(request["headers"].clone()).context("Invalid stream headers")?
    };
    let program = std::env::var_os("PLAVNO_FFMPEG").unwrap_or_else(|| "ffmpeg".into());
    let mut command = Command::new(program);
    command.args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
    if direct {
        command.args(["-protocol_whitelist", "pipe"]);
    } else {
        command.args([
            "-protocol_whitelist",
            "pipe,http,https,tcp,tls,crypto,data",
            "-f",
            "concat",
            "-safe",
            "0",
        ]);
    }
    let mut child = command
        .args([
            "-i",
            "pipe:0",
            "-vn",
            "-c:a",
            "flac",
            "-flush_packets",
            "1",
            "-f",
            "flac",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                Failure::MissingFfmpeg
            } else {
                Failure::Failed
            }
        })?;
    let stderr = child.stderr.take().unwrap();
    let diagnostics = std::thread::spawn(move || conversion_failure(&read_diagnostics(stderr)));
    let mut stdin = child.stdin.take().unwrap();
    let download = if direct {
        let url = url.to_owned();
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let result = io::copy(&mut crate::audio::http_stream(url, headers), &mut stdin);
            let _ = tx.send(result);
        });
        Some(rx)
    } else {
        if let Err(error) = stdin.write_all(list.as_bytes()) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = diagnostics.join();
            return Err(error).context("Cannot start audio conversion");
        }
        drop(stdin);
        None
    };
    let status = child.wait()?;
    let mut failure = diagnostics.join().unwrap_or(Failure::Failed);
    if !direct && !status.success() && matches!(failure, Failure::Http(429)) {
        failure = Failure::RateLimited(cooldown.record(None).remaining_seconds());
    }
    if let Some(download) = download {
        let result = if status.success() {
            download
                .recv()
                .unwrap_or_else(|_| Err(io::Error::other("Audio downloader stopped")))
        } else {
            match download.recv_timeout(Duration::from_millis(200)) {
                Ok(result) => result,
                Err(_) => return Err(failure.into()),
            }
        };
        if let Err(error) = result
            && error.kind() != io::ErrorKind::BrokenPipe
        {
            return Err(error
                .get_ref()
                .and_then(|e| e.downcast_ref::<Failure>())
                .copied()
                .unwrap_or(Failure::Failed)
                .into());
        }
    }
    if !status.success() {
        return Err(failure.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversion_errors_keep_the_cause_and_never_forward_signed_urls() {
        for (raw, expected) in [
            (
                "[https] HTTP error 403 Forbidden https://cdn.example/?secret=token",
                "Audio CDN returned HTTP 403",
            ),
            (
                "Server returned 429 Too Many Requests",
                "Audio CDN returned HTTP 429",
            ),
            (
                "Error opening input: Connection timed out",
                "Audio download timed out",
            ),
            (
                "[tls @ 0x123] Error in the pull function",
                "Audio download failed: TLS connection error",
            ),
            (
                "Invalid data found when processing input",
                "ffmpeg could not recognize the audio stream",
            ),
        ] {
            let failure = conversion_failure(raw);
            assert_eq!(failure.to_string(), expected);
            let encoded = format!(
                "{ERROR_PREFIX}{}\n",
                serde_json::to_string(&failure).unwrap()
            );
            assert_eq!(
                read_failure(encoded.as_bytes()).unwrap().to_string(),
                expected
            );
            assert!(!encoded.contains("secret"));
        }
        assert!(
            read_failure(b"raw private error https://cdn.example/?secret=token".as_slice())
                .is_none()
        );
        assert!(read_failure(b"PLAVNO_STREAM_ERROR={\"http\":200}".as_slice()).is_none());
        assert!(read_failure(b"PLAVNO_STREAM_ERROR=\"secret-token\"".as_slice()).is_none());

        let mut noisy = vec![b'w'; 80 * 1024];
        noisy.extend_from_slice(b"\nPLAVNO_STREAM_ERROR={\"http\":429}\n");
        assert_eq!(
            read_failure(noisy.as_slice()).unwrap().to_string(),
            "Audio CDN returned HTTP 429"
        );
    }

    #[test]
    fn signed_urls_are_passed_in_stdin_without_playlist_injection_or_local_file_access() {
        let value = playlist("https://cdn.example/audio?token=secret&name=O'Reilly").unwrap();
        assert!(value.contains("O%27Reilly"));
        assert_eq!(value.lines().count(), 4);
        assert!(playlist("https://cdn.example/audio\nfile '/private/file'").is_err());
        assert!(playlist("file:///private/file").is_err());
        assert!(playlist("http://cdn.example/audio").is_err());
        assert!(playlist("http://127.0.0.1:1234/audio.mp3").is_ok());
    }
}
