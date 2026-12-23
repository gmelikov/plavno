use anyhow::{Context, Result, ensure};
use librespot_core::{
    Session, SpotifyId, SpotifyUri, authentication::Credentials, cache::Cache,
    config::SessionConfig, http_client::HttpClientError,
};
use librespot_metadata::audio::{AudioItem, UniqueFields, file::AudioFileFormat, item::CoverImage};
use librespot_protocol::storage_resolve::StorageResolveResponse;
use protobuf::Message;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    cmp::Reverse,
    collections::HashSet,
    fs,
    io::{BufRead, Read, Write},
    path::Path,
    time::Duration,
};

struct Spotify {
    session: Session,
    seed: String,
}

fn is_rate_limit(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let http = cause.downcast_ref::<HttpClientError>().or_else(|| {
            cause
                .downcast_ref::<librespot_core::Error>()?
                .error
                .downcast_ref()
        });
        matches!(http, Some(HttpClientError::StatusCode(status)) if status.as_u16() == 429)
    })
}

fn cover_url(covers: &[CoverImage]) -> Option<(&str, u16)> {
    covers
        .iter()
        .filter_map(|cover| {
            let edge = cover.width.max(cover.height);
            (!cover.url.is_empty() && cover.width > 0 && cover.height > 0 && edge <= 500)
                .then_some((cover.url.as_str(), edge as u16))
        })
        .min_by_key(|(_, edge)| (edge.abs_diff(400), Reverse(*edge)))
}

fn private(path: &Path) -> Result<()> {
    ensure!(
        plavno_platform::private_file(path)?,
        "Spotify credentials must be regular files with permissions 0600"
    );
    Ok(())
}

// Keep the lock through Session::connect, which writes reusable credentials.
// A missing binding (including caches from older helpers) requires a fresh login.
fn bind_cache(directory: &Path, fingerprint: &str) -> Result<fs::File> {
    let path = directory.join("profile.sha256");
    let mut binding = plavno_platform::private_options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    private(&path)?;
    binding.lock()?;
    let mut old = Vec::new();
    (&mut binding).take(65).read_to_end(&mut old)?;
    let credentials = directory.join("credentials.json");
    match fs::symlink_metadata(&credentials) {
        Ok(_) => {
            private(&credentials)?;
            if old != fingerprint.as_bytes() {
                fs::remove_file(credentials)?;
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    if old != fingerprint.as_bytes() {
        use std::io::Seek;
        binding.rewind()?;
        binding.set_len(0)?;
        binding.write_all(fingerprint.as_bytes())?;
        binding.sync_all()?;
    }
    Ok(binding)
}

impl Spotify {
    async fn connect(path: &str, seed: Option<&str>, expected: Option<&str>) -> Result<Self> {
        let path = Path::new(path);
        private(path)?;
        let profile: Value = serde_json::from_slice(&fs::read(path)?)?;
        let seed = seed_uri(&profile, seed)?;
        let directory = path
            .parent()
            .context("Missing profile directory")?
            .join("spotify-session");
        if directory.exists() {
            ensure!(
                fs::symlink_metadata(&directory)?.file_type().is_dir(),
                "Invalid Spotify session directory"
            );
        }
        fs::create_dir_all(&directory)?;
        plavno_platform::private_directory(&directory)?;
        let token = profile["token"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .context("Spotify needs an access token with the streaming scope")?;
        let fingerprint = format!("{:x}", Sha256::digest(token.as_bytes()));
        ensure!(
            expected.is_none_or(|value| value == fingerprint),
            "Spotify profile changed"
        );
        let binding = bind_cache(&directory, &fingerprint)?;
        let cache = Cache::new(Some(&directory), None, None, None)?;
        let credentials = cache
            .credentials()
            .unwrap_or_else(|| Credentials::with_access_token(token));
        let mut config = SessionConfig::default();
        if let Some(client) = profile["client_id"].as_str() {
            config.client_id = client.into();
        }
        let session = Session::new(config, Some(cache));
        session.connect(credentials, true).await?;
        drop(binding);
        ensure!(
            session
                .user_data()
                .attributes
                .get("type")
                .is_none_or(|kind| kind == "premium"),
            "Spotify streaming requires Premium"
        );
        Ok(Self { session, seed })
    }

    async fn wave(
        &self,
        history: &[String],
        played: &[&str],
        liked: Option<&str>,
    ) -> Result<Value> {
        let previous: Vec<_> = played
            .iter()
            .filter_map(|s| SpotifyUri::from_uri(s).ok())
            .filter_map(|uri| {
                if let SpotifyUri::Track { id } = uri {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();
        let data = self
            .session
            .spclient()
            .get_apollo_station(
                "tracks",
                radio_seed(&self.seed, played, liked),
                Some(20),
                previous,
                true,
            )
            .await?;
        let value: Value = serde_json::from_slice(&data)?;
        let mut ids = Vec::new();
        collect_tracks(&value, &mut ids);
        let mut seen: HashSet<String> = history.iter().cloned().collect();
        let mut results = Vec::new();
        for uri in ids
            .into_iter()
            .filter(|uri| seen.insert(uri.clone()))
            .take(20)
        {
            let item = match AudioItem::get_file(&self.session, SpotifyUri::from_uri(&uri)?).await {
                Ok(item) => item,
                Err(error) => {
                    let error = anyhow::Error::from(error);
                    if is_rate_limit(&error) {
                        return Err(error);
                    }
                    continue;
                }
            };
            if item.availability.is_err() {
                continue;
            }
            let artist = match &item.unique_fields {
                UniqueFields::Track { artists, .. } => artists
                    .iter()
                    .map(|a| a.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                _ => String::new(),
            };
            let (cover_url, cover_edge) = cover_url(&item.covers).unzip();
            results.push(json!({"id":item.uri,"title":item.name,"artist":artist,"duration":f64::from(item.duration_ms)/1000.,"cover_url":cover_url,"cover_edge":cover_edge}));
        }
        ensure!(
            !results.is_empty(),
            "Spotify returned no playable radio tracks; try another seed"
        );
        Ok(Value::Array(results))
    }

    async fn resolve(&self, uri: &str) -> Result<Value> {
        let uri = SpotifyUri::from_uri(uri)?;
        let SpotifyUri::Track { id } = uri else {
            anyhow::bail!("Only Spotify music tracks are supported");
        };
        let item = AudioItem::get_file(&self.session, uri).await?;
        ensure!(
            item.availability.is_ok(),
            "This Spotify track is unavailable for this account"
        );
        let (format, file) = [
            AudioFileFormat::FLAC_FLAC_24BIT,
            AudioFileFormat::FLAC_FLAC,
            AudioFileFormat::OGG_VORBIS_320,
            AudioFileFormat::MP3_320,
            AudioFileFormat::OGG_VORBIS_160,
            AudioFileFormat::MP3_160,
            AudioFileFormat::OGG_VORBIS_96,
        ]
        .into_iter()
        .find_map(|format| item.files.get(&format).map(|file| (format, *file)))
        .context("No supported full audio format is available")?;
        let key = self.session.audio_key().request(id, file).await?;
        let storage = self.session.spclient().get_audio_storage(&file).await?;
        let storage = StorageResolveResponse::parse_from_bytes(&storage)?;
        let url = storage
            .cdnurl
            .first()
            .context("Spotify did not provide an audio CDN URL")?;
        let (hint, skip, quality) = match format {
            AudioFileFormat::FLAC_FLAC_24BIT => ("flac", 0, "Spotify FLAC 24-bit"),
            AudioFileFormat::FLAC_FLAC => ("flac", 0, "Spotify FLAC"),
            AudioFileFormat::OGG_VORBIS_320 => ("ogg", 167, "Spotify Vorbis 320 kbps"),
            AudioFileFormat::OGG_VORBIS_160 => ("ogg", 167, "Spotify Vorbis 160 kbps"),
            AudioFileFormat::OGG_VORBIS_96 => ("ogg", 167, "Spotify Vorbis 96 kbps"),
            AudioFileFormat::MP3_320 => ("mp3", 0, "Spotify MP3 320 kbps"),
            _ => ("mp3", 0, "Spotify MP3 160 kbps"),
        };
        Ok(json!({"url":url,"key":key.0,"hint":hint,"skip":skip,"quality":quality}))
    }
}

fn radio_seed<'a>(initial: &'a str, played: &[&'a str], liked: Option<&'a str>) -> &'a str {
    liked
        .into_iter()
        .chain(played.iter().rev().copied())
        .find(|uri| matches!(SpotifyUri::from_uri(uri), Ok(SpotifyUri::Track { .. })))
        .unwrap_or(initial)
}

fn seed_uri(profile: &Value, seed: Option<&str>) -> Result<String> {
    let seed = seed
        .or_else(|| profile["seed"].as_str())
        .context("Spotify needs --seed spotify:track:ID or a seed in the connection profile")?;
    ensure!(
        matches!(SpotifyUri::from_uri(seed)?, SpotifyUri::Track { .. }),
        "Spotify seed must be a spotify:track: URI"
    );
    Ok(seed.to_owned())
}

fn collect_tracks(value: &Value, ids: &mut Vec<String>) {
    match value {
        Value::String(uri) if uri.starts_with("spotify:track:") => ids.push(uri.clone()),
        Value::Array(values) => {
            for value in values {
                collect_tracks(value, ids);
            }
        }
        Value::Object(values) => {
            if let Some(id) = values
                .get("gid")
                .and_then(Value::as_str)
                .and_then(|id| SpotifyId::from_base16(id).ok())
                && let Ok(id) = id.to_base62()
            {
                ids.push(format!("spotify:track:{id}"));
            }
            for value in values.values() {
                collect_tracks(value, ids);
            }
        }
        _ => {}
    }
}

async fn handle(adapter: &mut Option<Spotify>, request: &Value) -> Result<Value> {
    if adapter.is_none() {
        *adapter = Some(
            Spotify::connect(
                request["profile"]
                    .as_str()
                    .context("Missing profile path")?,
                request["seed"].as_str(),
                request["profile_sha256"].as_str(),
            )
            .await?,
        );
    }
    let spotify = adapter.as_mut().unwrap();
    match request["method"].as_str() {
        Some("start" | "more") => {
            let history: Vec<String> = request["history"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|id| id.as_str().map(str::to_owned))
                .collect();
            // History includes unplayed queue entries and is only for deduplication.
            let played: Vec<_> = request["played"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            spotify
                .wave(&history, &played, request["track"]["id"].as_str())
                .await
        }
        Some("resolve") => {
            spotify
                .resolve(
                    request["track"]["id"]
                        .as_str()
                        .context("Missing track ID")?,
                )
                .await
        }
        _ => anyhow::bail!("Unknown Spotify operation"),
    }
}

fn main() {
    #[cfg(unix)]
    unsafe {
        libc::umask(0o077);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("Spotify runtime");
    let mut adapter = None;
    let mut stdout = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let response = (|| -> Result<Value> {
            let request: Value = serde_json::from_str(&line?)?;
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(60), handle(&mut adapter, &request))
                    .await
                    .context("Spotify request timed out")?
            })
        })();
        let response = match response {
            Ok(result) => json!({"result":result}),
            Err(error) if is_rate_limit(&error) => json!({"http_status": 429}),
            // SDK errors can contain credentials and signed CDN URLs.
            Err(_) => {
                json!({"error":"Spotify request failed; check Premium, credentials with streaming scope, seed URI and network access"})
            }
        };
        if serde_json::to_writer(&mut stdout, &response).is_err()
            || stdout.write_all(b"\n").is_err()
            || stdout.flush().is_err()
        {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reusable_credentials_only_survive_for_the_same_token() {
        let directory = std::env::temp_dir().join(format!(
            "plavno-spotify-binding-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        plavno_platform::private_directory(&directory).unwrap();
        let path = directory.join("credentials.json");
        let save = || {
            plavno_platform::private_options()
                .write(true)
                .create_new(true)
                .open(&path)
                .unwrap()
                .write_all(b"fixture")
                .unwrap()
        };
        save();
        drop(bind_cache(&directory, "a").unwrap());
        assert!(!path.exists());
        save();
        drop(bind_cache(&directory, "a").unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"fixture");
        drop(bind_cache(&directory, "b").unwrap());
        assert!(!path.exists());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn spotify_prefers_400_and_caps_both_cover_dimensions() {
        let cover = |url: &str, width, height| CoverImage {
            url: url.into(),
            width,
            height,
            size: Default::default(),
        };
        let covers = [
            cover("large", 640, 640),
            cover("unknown", 0, 0),
            cover("tall", 400, 501),
            cover("small", 64, 64),
            cover("preferred", 400, 400),
        ];
        assert_eq!(cover_url(&covers), Some(("preferred", 400)));
        assert_eq!(cover_url(&covers[..4]), Some(("small", 64)));
        assert_eq!(cover_url(&covers[..3]), None);
    }

    #[test]
    fn spotify_http_rate_limit_is_detected_without_using_error_text() {
        let response = |status: u16| {
            let inner = HttpClientError::StatusCode(status.try_into().unwrap());
            anyhow::Error::from(librespot_core::Error::from(inner)).context("request failed")
        };
        assert!(is_rate_limit(&response(429)));
        assert!(!is_rate_limit(&response(403)));
    }
    #[test]
    fn radio_uses_the_most_recent_played_track_or_the_initial_seed() {
        let initial = "spotify:track:0000000000000000000001";
        let last = "spotify:track:0000000000000000000002";
        assert_eq!(radio_seed(initial, &[], None), initial);
        assert_eq!(radio_seed(initial, &[last], Some(initial)), initial);
        assert_eq!(
            radio_seed(
                initial,
                &[initial, last, "spotify:album:0000000000000000000003"],
                None
            ),
            last
        );
    }

    #[test]
    fn session_seed_overrides_the_profile_and_auth_profiles_do_not_need_a_seed() {
        let saved = "spotify:track:0000000000000000000001";
        let replacement = "spotify:track:0000000000000000000002";
        let profile = json!({"seed":saved,"token":"fixture-token"});
        assert_eq!(seed_uri(&profile, None).unwrap(), saved);
        assert_eq!(seed_uri(&profile, Some(replacement)).unwrap(), replacement);
        assert_eq!(profile["seed"], saved);
        assert_eq!(
            seed_uri(&json!({"token":"fixture-token"}), Some(replacement)).unwrap(),
            replacement
        );
        assert!(seed_uri(&json!({}), None).is_err());
        assert!(seed_uri(&profile, Some("spotify:album:0000000000000000000001")).is_err());
    }

    #[test]
    fn radio_track_ids_are_extracted_from_both_wire_formats() {
        let mut ids = vec![];
        collect_tracks(
            &json!({"tracks":[{"uri":"spotify:track:abc"},{"gid":"00000000000000000000000000000001"}],"label":"other"}),
            &mut ids,
        );
        assert!(ids.contains(&"spotify:track:abc".into()));
        assert!(ids.iter().any(|id| id.ends_with("0000000000000000000001")));
    }
}
