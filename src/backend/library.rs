// Track likes use the services' public OAuth APIs, independently of audio playback.
use super::{Track, rate_limit::HttpCooldown, web};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::VecDeque,
    path::Path,
    time::{Duration, Instant},
};
use ureq::http::{Method, Request};

#[derive(Clone, Copy)]
pub(super) enum Provider {
    Spotify,
    SoundCloud,
}

pub(super) struct Library {
    provider: Provider,
    token: Option<String>,
    http: ureq::Agent,
    base: String,
    cooldown: HttpCooldown,
    auth_error: Option<&'static str>,
    states: VecDeque<(String, bool, Instant)>,
    batch: Vec<String>,
}

fn spotify_track(uri: &str) -> bool {
    uri.strip_prefix("spotify:track:")
        .is_some_and(|id| id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
}

impl Library {
    pub(super) fn new(provider: Provider, path: &Path) -> Self {
        let (service, base) = match provider {
            Provider::Spotify => ("Spotify library", "https://api.spotify.com/v1/me/"),
            Provider::SoundCloud => ("SoundCloud likes", "https://api.soundcloud.com/"),
        };
        let token = web::profile(path).ok().and_then(|profile| {
            profile["token"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
        });
        let mut cooldown = HttpCooldown::new(service);
        if let Some(token) = &token {
            cooldown.bind(&path.with_extension("library.json"), token);
        }
        let http = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .https_only(!cfg!(test))
            .timeout_global(Some(Duration::from_secs(4)))
            .build()
            .into();
        Self {
            provider,
            token,
            http,
            base: base.into(),
            cooldown,
            auth_error: None,
            states: VecDeque::new(),
            batch: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn use_fixture(&mut self, base: &str) {
        self.base = base.into();
    }

    pub(super) fn token_fingerprint(&self) -> Option<String> {
        use sha2::{Digest, Sha256};
        self.token
            .as_ref()
            .map(|token| format!("{:x}", Sha256::digest(token.as_bytes())))
    }

    pub(super) fn available(&self) -> bool {
        self.token.is_some()
    }

    pub(super) fn spotify_batch(&mut self, tracks: &[Track]) {
        self.batch = tracks
            .iter()
            .filter(|t| spotify_track(&t.id))
            .take(40)
            .map(|t| t.id.clone())
            .collect();
    }

    pub(super) fn remember(&mut self, id: &str, liked: bool) {
        self.states.retain(|(key, _, _)| key != id);
        self.states
            .push_back((id.to_owned(), liked, Instant::now()));
        if self.states.len() > 100 {
            self.states.pop_front();
        }
    }

    fn request(&mut self, method: Method, path: &str) -> Result<ureq::Body> {
        self.cooldown.guard()?;
        if let Some(message) = self.auth_error {
            anyhow::bail!(message);
        }
        let token = self
            .token
            .as_deref()
            .context("Sign in to change favorites")?;
        let scheme = match self.provider {
            Provider::Spotify => "Bearer",
            Provider::SoundCloud => "OAuth",
        };
        let mut request = Request::builder()
            .method(&method)
            .uri(format!("{}{path}", self.base))
            .header("Authorization", format!("{scheme} {token}"))
            .header("Accept", "application/json");
        if method == Method::PUT || method == Method::POST {
            request = request.header("Content-Length", "0");
        }
        let request = request
            .body(())
            .map_err(|_| anyhow::anyhow!("Invalid library request"))?;
        let response = self
            .http
            .run(request)
            .map_err(|_| anyhow::anyhow!("Library request failed"))?;
        self.cooldown.check(&response)?;
        match response.status().as_u16() {
            200 | 204 => Ok(response.into_body()),
            401 | 403 => {
                let message = match self.provider {
                    Provider::Spotify => {
                        "Spotify library access denied. Run plavno login spotify with a fresh token with user-library-read and user-library-modify"
                    }
                    Provider::SoundCloud => {
                        "SoundCloud likes require a valid user OAuth token. Check your SoundCloud profile"
                    }
                };
                self.auth_error = Some(message);
                anyhow::bail!(message)
            }
            status => anyhow::bail!("Library request failed (HTTP {status})"),
        }
    }

    pub(super) fn state(&mut self, id: &str) -> Result<Option<bool>> {
        if !self.available() {
            return Ok(None);
        }
        if let Some((_, liked, _)) = self
            .states
            .iter()
            .find(|(key, _, at)| key == id && at.elapsed() < Duration::from_secs(300))
        {
            return Ok(Some(*liked));
        }
        if self.auth_error.is_some() {
            return Ok(None);
        }
        match self.provider {
            Provider::Spotify => {
                ensure!(spotify_track(id), "Invalid Spotify track URI");
                // Ask once when a track actually starts, never during speculative resolution.
                let ids = if self.batch.iter().any(|key| key == id) {
                    self.batch.clone()
                } else {
                    vec![id.to_owned()]
                };
                let path = format!("library/contains?uris={}", spotify_query(&ids.join(",")));
                let values: Vec<bool> = self
                    .request(Method::GET, &path)?
                    .with_config()
                    .limit(4096)
                    .read_json()
                    .map_err(|_| anyhow::anyhow!("Invalid Spotify library response"))?;
                ensure!(
                    values.len() == ids.len(),
                    "Incomplete Spotify library response"
                );
                for (key, liked) in ids.iter().zip(values) {
                    self.remember(key, liked);
                }
                Ok(self
                    .states
                    .iter()
                    .find(|(key, _, _)| key == id)
                    .map(|(_, liked, _)| *liked))
            }
            Provider::SoundCloud => {
                let urn = soundcloud_urn(id)?;
                let item: Value = self
                    .request(Method::GET, &format!("tracks/{urn}"))?
                    .with_config()
                    .limit(1024 * 1024)
                    .read_json()
                    .map_err(|_| anyhow::anyhow!("Invalid SoundCloud track response"))?;
                ensure!(item["urn"] == urn, "SoundCloud returned a different track");
                let liked = item["user_favorite"]
                    .as_bool()
                    .context("SoundCloud did not return your like state")?;
                self.remember(id, liked);
                Ok(Some(liked))
            }
        }
    }

    pub(super) fn toggle(&mut self, id: &str) -> Result<bool> {
        let liked = !self
            .state(id)?
            .context(self.auth_error.unwrap_or("Sign in to change favorites"))?;
        let (method, path) = match self.provider {
            Provider::Spotify => (Method::PUT, format!("library?uris={}", spotify_query(id))),
            Provider::SoundCloud => (
                Method::POST,
                format!("likes/tracks/{}", soundcloud_urn(id)?),
            ),
        };
        self.request(if liked { method } else { Method::DELETE }, &path)?;
        self.remember(id, liked);
        Ok(liked)
    }
}

fn spotify_query(uris: &str) -> String {
    url::form_urlencoded::byte_serialize(uris.as_bytes()).collect()
}

fn soundcloud_urn(id: &str) -> Result<String> {
    ensure!(
        id.bytes().all(|b| b.is_ascii_digit()) && id.parse::<u64>().is_ok_and(|n| n > 0),
        "Invalid SoundCloud track ID"
    );
    Ok(format!("soundcloud:tracks:{id}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    const FIRST: &str = "spotify:track:0000000000000000000001";
    const SECOND: &str = "spotify:track:0000000000000000000002";

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!(
                    "plavno-library-{}-{}",
                    std::process::id(),
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos()
                ))
                .join("profile.json");
            crate::config::save_private(&path, br#"{"token":"test-access"}"#).unwrap();
            Self(path)
        }

        fn library(&self, provider: Provider, base: &str) -> Library {
            let mut library = Library::new(provider, &self.0);
            library.use_fixture(base);
            library
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
        }
    }

    fn track(id: &str) -> Track {
        serde_json::from_value(json!({"id":id,"artist":"Artist","title":"Track"})).unwrap()
    }

    #[test]
    fn spotify_batches_lookups_and_only_caches_confirmed_changes() {
        let fixture = Fixture::new();
        let (base, server) = web::fixture_http_server(|_| {
            vec![
                (200, "[false,true]".into(), ""),
                (200, String::new(), ""),
                (503, "private error".into(), ""),
                (204, String::new(), ""),
                (200, "[false,false]".into(), ""),
            ]
        });
        let mut library = fixture.library(Provider::Spotify, &base);
        library.spotify_batch(&[track(FIRST), track("invalid"), track(SECOND)]);
        assert_eq!(library.state(FIRST).unwrap(), Some(false));
        assert_eq!(library.state(SECOND).unwrap(), Some(true));
        assert!(library.toggle(FIRST).unwrap());
        let error = library.toggle(FIRST).unwrap_err().to_string();
        assert!(error.contains("503") && !error.contains("private"));
        assert_eq!(library.state(FIRST).unwrap(), Some(true));
        assert!(!library.toggle(FIRST).unwrap());
        library.states.front_mut().unwrap().2 -= Duration::from_secs(301);
        assert_eq!(library.state(SECOND).unwrap(), Some(false));
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 5);
        assert!(requests[0].starts_with("GET /library/contains?uris=spotify%3Atrack%3A0000000000000000000001%2Cspotify%3Atrack%3A0000000000000000000002 "));
        assert!(
            requests[1].starts_with("PUT /library?uris=spotify%3Atrack%3A0000000000000000000001 ")
        );
        assert!(
            requests[1]
                .to_ascii_lowercase()
                .contains("content-length: 0")
        );
        assert!(requests[2..4].iter().all(|r| {
            r.starts_with("DELETE /library?uris=spotify%3Atrack%3A0000000000000000000001 ")
        }));
        assert!(requests.iter().all(|r| {
            r.to_ascii_lowercase()
                .contains("authorization: bearer test-access")
        }));
    }

    #[test]
    fn soundcloud_uses_track_urn_and_rejects_unknown_state() {
        let fixture = Fixture::new();
        let (base, server) = web::fixture_server(|_| {
            vec![
                json!({"urn":"soundcloud:tracks:12","user_favorite":false}).to_string(),
                json!({"status":"200 - OK"}).to_string(),
                json!({"status":"200 - OK"}).to_string(),
                json!({"urn":"soundcloud:tracks:13"}).to_string(),
                json!({"urn":"soundcloud:tracks:99","user_favorite":true}).to_string(),
            ]
        });
        let mut library = fixture.library(Provider::SoundCloud, &base);
        assert!(library.toggle("12").unwrap());
        assert_eq!(library.state("12").unwrap(), Some(true));
        assert!(!library.toggle("12").unwrap());
        assert!(library.toggle("13").is_err());
        assert!(library.toggle("14").is_err());
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 5);
        assert!(requests[0].starts_with("GET /tracks/soundcloud:tracks:12 "));
        assert!(requests[1].starts_with("POST /likes/tracks/soundcloud:tracks:12 "));
        assert!(
            requests[1]
                .to_ascii_lowercase()
                .contains("content-length: 0")
        );
        assert!(requests[2].starts_with("DELETE /likes/tracks/soundcloud:tracks:12 "));
        assert!(requests.iter().all(|r| {
            r.to_ascii_lowercase()
                .contains("authorization: oauth test-access")
        }));
    }

    #[test]
    fn missing_permissions_do_not_retry_for_each_track_or_expose_errors() {
        let fixture = Fixture::new();
        let (base, server) = web::fixture_http_server(|_| vec![(403, "private error".into(), "")]);
        let mut library = fixture.library(Provider::Spotify, &base);
        let error = library.state(FIRST).unwrap_err().to_string();
        assert!(
            error.contains("user-library-read")
                && !error.contains("private")
                && !error.contains("test-access")
        );
        assert_eq!(library.state(SECOND).unwrap(), None);
        assert!(
            library
                .toggle(SECOND)
                .unwrap_err()
                .to_string()
                .contains("user-library-modify")
        );
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn library_cooldown_survives_restart_and_is_scoped_to_the_account() {
        let fixture = Fixture::new();
        let (base, server) = web::fixture_http_server(|_| {
            vec![
                (429, String::new(), "Retry-After: 120\r\n"),
                (200, "[false]".into(), ""),
            ]
        });
        for _ in 0..2 {
            let mut library = fixture.library(Provider::Spotify, &base);
            let error = library.toggle(FIRST).unwrap_err();
            assert!(
                error
                    .downcast_ref::<super::super::RateLimited>()
                    .unwrap()
                    .remaining_seconds()
                    > 90
            );
        }
        crate::config::save_private(&fixture.0, br#"{"token":"second-account"}"#).unwrap();
        assert_eq!(
            fixture
                .library(Provider::Spotify, &base)
                .state(FIRST)
                .unwrap(),
            Some(false)
        );
        assert_eq!(server.join().unwrap().len(), 2);
    }

    #[test]
    fn incomplete_spotify_batch_never_causes_a_write() {
        let fixture = Fixture::new();
        let (base, server) = web::fixture_server(|_| vec!["[true]".into()]);
        let mut library = fixture.library(Provider::Spotify, &base);
        library.spotify_batch(&[track(FIRST), track(SECOND)]);
        assert!(
            library
                .toggle(FIRST)
                .unwrap_err()
                .to_string()
                .contains("Incomplete")
        );
        assert!(library.states.is_empty());
        assert_eq!(server.join().unwrap().len(), 1);
    }

    #[test]
    fn public_playback_and_invalid_ids_never_make_library_requests() {
        let fixture = Fixture::new();
        for provider in [Provider::Spotify, Provider::SoundCloud] {
            let mut library = fixture.library(provider, "invalid");
            assert!(
                library
                    .toggle("../bad")
                    .unwrap_err()
                    .to_string()
                    .contains("Invalid")
            );
            let mut guest = Library::new(provider, &fixture.0.with_file_name("missing.json"));
            assert!(!guest.available());
            assert_eq!(guest.state(FIRST).unwrap(), None);
            assert!(guest.toggle(FIRST).is_err());
        }
    }
}
