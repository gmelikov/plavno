use super::library::{Library, Provider};
use super::stream_cache::StreamCache;
use super::{
    Backend, Feedback, Input, RateLimited, Track, rate_limit::HttpCooldown, web, yandex::http_agent,
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
};

struct Station {
    endpoint: String,
    next_offset: Option<String>,
}

pub struct SoundCloud {
    profile: PathBuf,
    library: Library,
    config: Option<Value>,
    http: ureq::Agent,
    cooldown: HttpCooldown,
    streams: StreamCache,
    api: String,
    site: String,
    client: String,
    token: Option<String>,
    cookies: web::Cookies,
    links: VecDeque<(String, String)>,
    played_seed: Option<(String, String)>,
    station: Option<Station>,
    seed_override: Option<String>,
    user_agent: String,
}

impl SoundCloud {
    pub fn new(profile: PathBuf) -> Self {
        Self {
            library: Library::new(Provider::SoundCloud, &profile),
            profile,
            config: None,
            http: http_agent(false),
            cooldown: HttpCooldown::new("SoundCloud"),
            streams: StreamCache::default(),
            api: "https://api-v2.soundcloud.com/".into(),
            site: "https://soundcloud.com/".into(),
            client: String::new(),
            token: None,
            cookies: web::Cookies::default(),
            links: VecDeque::new(),
            played_seed: None,
            station: None,
            seed_override: None,
            user_agent: web::USER_AGENT.into(),
        }
    }

    pub fn with_seed(mut self, seed: Option<&str>) -> Self {
        self.seed_override = seed.map(str::to_owned);
        self
    }

    fn init(&mut self) -> Result<()> {
        if self.config.is_none() {
            let config = match std::fs::symlink_metadata(&self.profile) {
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && self.seed_override.is_some() =>
                {
                    serde_json::json!({})
                }
                _ => web::profile(&self.profile)?,
            };
            self.user_agent = web::user_agent(&config)?;
            self.client = config["client_id"].as_str().unwrap_or_default().into();
            self.token = config["token"].as_str().map(str::to_owned);
            if let Some(path) = config["cookies"].as_str() {
                self.cookies = web::Cookies::read(Path::new(path))?;
                self.cookies
                    .seed_agent_for(&self.http, &["soundcloud.com"])?;
                if self.token.is_none() {
                    self.token = self
                        .cookies
                        .header(&self.site)?
                        .split("; ")
                        .find_map(|part| part.strip_prefix("oauth_token=").map(str::to_owned));
                }
            }
            self.cooldown
                .bind(&self.profile, self.token.as_deref().unwrap_or("public"));
            self.config = Some(config);
        }
        if self.client.is_empty() {
            self.refresh_client()?;
        }
        Ok(())
    }

    fn page(&self, url: &str) -> Result<String> {
        self.cooldown.guard()?;
        let mut response = self
            .http
            .get(url)
            .header("User-Agent", &self.user_agent)
            .call()
            .map_err(|_| anyhow::anyhow!("SoundCloud page request failed"))?;
        self.cooldown.check(&response)?;
        ensure!(
            response.status().is_success(),
            "SoundCloud page request failed (HTTP {})",
            response.status().as_u16()
        );
        response
            .body_mut()
            .read_to_string()
            .map_err(|_| anyhow::anyhow!("Cannot read SoundCloud page"))
    }

    fn refresh_client(&mut self) -> Result<()> {
        let html = self.page(&self.site)?;
        let scripts = regex_lite::Regex::new(r#"<script[^>]+src="([^"]+)""#).unwrap();
        let client = regex_lite::Regex::new(r#"client_id\s*:\s*"([a-zA-Z0-9]{32})""#).unwrap();
        for script in scripts
            .captures_iter(&html)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .take(8)
        {
            let url = url::Url::parse(&self.site)?.join(&script[1])?;
            let host = url.host_str().unwrap_or_default();
            if !(host.ends_with(".sndcdn.com") || host == "sndcdn.com" || host == "soundcloud.com")
            {
                continue;
            }
            let body = match self.page(url.as_str()) {
                Ok(body) => body,
                Err(error) if error.is::<RateLimited>() => return Err(error),
                Err(_) => continue,
            };
            if let Some(value) = client.captures(&body) {
                self.client = value[1].into();
                return Ok(());
            }
        }
        anyhow::bail!(
            "Cannot discover SoundCloud client ID; configure client_id in the connection profile"
        )
    }

    fn get(&mut self, address: &str, query: &[(&str, String)]) -> Result<Value> {
        self.init()?;
        for attempt in 0..2 {
            self.cooldown.guard()?;
            let mut url = url::Url::parse(address).context("Invalid SoundCloud API URL")?;
            let api = url::Url::parse(&self.api).context("Invalid SoundCloud API origin")?;
            let trusted = url.origin() == api.origin()
                || (url.scheme() == "https"
                    && url.port().is_none()
                    && url.host_str() == Some("api.soundcloud.com"));
            ensure!(
                trusted && (url.scheme() == "https" || cfg!(test)),
                "Unexpected SoundCloud API origin"
            );
            url.query_pairs_mut()
                .append_pair("client_id", &self.client)
                .extend_pairs(query.iter().map(|(k, v)| (*k, v)));
            let mut request = self
                .http
                .get(url.as_str())
                .header("User-Agent", &self.user_agent);
            if let Some(token) = &self.token {
                request = request.header("Authorization", format!("OAuth {token}"));
            }
            let mut response = request
                .call()
                .map_err(|_| anyhow::anyhow!("SoundCloud connection failed"))?;
            self.cooldown.check(&response)?;
            match response.status().as_u16() {
                200..=299 => {
                    return response
                        .body_mut()
                        .read_json()
                        .map_err(|_| anyhow::anyhow!("Invalid SoundCloud API response"));
                }
                401 | 403
                    if attempt == 0
                        && self
                            .config
                            .as_ref()
                            .is_some_and(|v| v["client_id"].as_str().is_none()) =>
                {
                    self.refresh_client()?
                }
                status => anyhow::bail!(
                    "SoundCloud request failed (HTTP {status}); check session and client ID"
                ),
            }
        }
        unreachable!()
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.api)
    }

    fn station_endpoint(&mut self) -> Result<String> {
        self.init()?;
        let seed = self
            .played_seed
            .as_ref()
            .map(|(_, url)| url.as_str())
            .or(self.seed_override.as_deref())
            .or_else(|| self.config.as_ref().unwrap()["seed"].as_str())
            .unwrap_or_default();
        ensure!(
            seed.starts_with("https://soundcloud.com/")
                || seed.starts_with("https://www.soundcloud.com/"),
            "Configure a SoundCloud seed track URL"
        );
        let mut station = seed.replace("https://www.soundcloud.com/", "https://soundcloud.com/");
        if !station.contains("/stations/track/") {
            station = station.replacen("soundcloud.com/", "soundcloud.com/stations/track/", 1);
        }
        let resolved = self.get(&self.endpoint("resolve"), &[("url", station)])?;
        let station = resolved["id"]
            .as_str()
            .filter(|id| {
                id.strip_prefix("soundcloud:track-stations:")
                    .is_some_and(|suffix| {
                        !suffix.is_empty()
                            && suffix
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
                    })
            })
            .context("SoundCloud did not return a track station")?;
        Ok(self.endpoint(&format!("stations/{station}/tracks")))
    }

    fn wave(&mut self, history: &[String]) -> Result<Vec<Track>> {
        // A new station can start with a page of recently played songs.
        for _ in 0..3 {
            let tracks = self.station_page(history)?;
            if !tracks.is_empty()
                || self
                    .station
                    .as_ref()
                    .is_none_or(|s| s.next_offset.is_none())
            {
                return Ok(tracks);
            }
        }
        Ok(Vec::new())
    }

    fn station_page(&mut self, history: &[String]) -> Result<Vec<Track>> {
        let mut query = vec![("limit", "20".into()), ("linked_partitioning", "1".into())];
        let endpoint = if let Some(station) = &self.station {
            let Some(offset) = &station.next_offset else {
                return Ok(Vec::new());
            };
            query.push(("offset", offset.clone()));
            station.endpoint.clone()
        } else {
            self.station_endpoint()?
        };
        let data = self.get(&endpoint, &query)?;
        // Keep only the pagination cursor. Always use our own endpoint and client ID.
        let next_offset = data["next_href"]
            .as_str()
            .and_then(|href| url::Url::parse(href).ok())
            .and_then(|url| {
                url.query_pairs()
                    .find(|(k, _)| k == "offset")
                    .map(|(_, v)| v.into_owned())
            })
            .filter(|offset| {
                !offset.is_empty()
                    && offset.len() <= 2048
                    && self.station.as_ref().and_then(|s| s.next_offset.as_ref()) != Some(offset)
            });
        let items = data["collection"]
            .as_array()
            .context("Missing SoundCloud station tracks")?;
        let mut tracks = Vec::new();
        for item in items {
            let item = item.get("track").unwrap_or(item);
            if let Some(track) = metadata(item)
                && !history.contains(&track.id)
            {
                if let Some(link) = item["permalink_url"].as_str()
                    && (link.starts_with("https://soundcloud.com/")
                        || link.starts_with("https://www.soundcloud.com/"))
                {
                    self.links.retain(|(id, _)| id != &track.id);
                    self.links.push_back((track.id.clone(), link.into()));
                    if self.links.len() > 100 {
                        self.links.pop_front();
                    }
                }
                tracks.push(track);
                if tracks.len() == 20 {
                    break;
                }
            }
        }
        self.station = Some(Station {
            endpoint,
            next_offset,
        });
        Ok(tracks)
    }
}

fn metadata(item: &Value) -> Option<Track> {
    if matches!(item["policy"].as_str(), Some("BLOCK" | "SNIP"))
        || item["access"].as_str() == Some("preview")
    {
        return None;
    }
    let (cover_url, cover_edge) = item["artwork_url"].as_str().and_then(cover_url).unzip();
    Some(Track {
        source: String::new(),
        id: item["id"].as_u64()?.to_string(),
        title: web::text(item["title"].as_str()?),
        artist: item["publisher_metadata"]["artist"]
            .as_str()
            .or_else(|| item["user"]["username"].as_str())
            .unwrap_or_default()
            .into(),
        duration: item["duration"].as_f64().map(|ms| ms / 1000.0),
        cover_url,
        cover_edge,
        genre: item["genre"]
            .as_str()
            .filter(|genre| !genre.trim().is_empty())
            .map(str::to_owned),
        batch: String::new(),
    })
}

pub(super) fn cover_url(address: &str) -> Option<(String, u16)> {
    let address = address.trim();
    let mut url = url::Url::parse(address).ok()?;
    let host = url.host_str()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if !host.ends_with(".sndcdn.com") {
        return None;
    }
    let (path, variant) = url.path().strip_suffix(".jpg")?.rsplit_once('-')?;
    let dimensions = variant.strip_prefix('t').and_then(super::cover_dimensions);
    let advertised = dimensions.and_then(|(width, height)| super::cover_edge(width, height));
    if url.query().is_none() && (dimensions.is_some() || matches!(variant, "large" | "original")) {
        if let Some(edge) = advertised
            && super::cover_priority(edge) <= super::cover_priority(500)
        {
            return Some((address.to_owned(), edge));
        }
        // SoundCloud serves t500x500 but has no t400x400 rendition.
        let sized_path = format!("{path}-t500x500.jpg");
        url.set_path(&sized_path);
        return Some((url.into(), 500));
    }
    Some((address.to_owned(), advertised?))
}

fn format_rank(format: &Value) -> Option<(bool, u32)> {
    let protocol = format["format"]["protocol"].as_str().unwrap_or_default();
    let preset = format["preset"].as_str().unwrap_or_default();
    if format["snipped"].as_bool() == Some(true)
        || preset.contains("preview")
        || preset.starts_with("abr_")
        || !matches!(protocol, "progressive" | "http" | "hls" | "encrypted-hls")
    {
        return None;
    }
    let premium = format["quality"].as_str() == Some("hq");
    let rate = regex_lite::Regex::new(r"(\d+)k")
        .unwrap()
        .captures(preset)
        .and_then(|m| m[1].parse().ok())
        .unwrap_or(if premium { 256 } else { 128 });
    Some((premium, rate))
}

impl Backend for SoundCloud {
    fn key(&self) -> &'static str {
        "soundcloud"
    }
    fn name(&self) -> &'static str {
        "SoundCloud"
    }
    fn start(&mut self) -> Result<Vec<Track>> {
        self.links.clear();
        self.played_seed = None;
        self.station = None;
        let tracks = self.wave(&[])?;
        ensure!(
            !tracks.is_empty(),
            "No playable tracks in the SoundCloud station"
        );
        Ok(tracks)
    }
    fn more(&mut self, history: &[String]) -> Result<Vec<Track>> {
        self.wave(history)
    }
    fn refresh_wave(
        &mut self,
        track: &Track,
        liked: bool,
        history: &[String],
        _: usize,
    ) -> Result<Vec<Track>> {
        let previous = (self.played_seed.clone(), self.station.take());
        if liked && let Some(link) = self.links.iter().find(|(id, _)| id == &track.id) {
            self.played_seed = Some(link.clone());
        }
        let result = self.wave(history);
        if !matches!(&result, Ok(batch) if !batch.is_empty()) {
            (self.played_seed, self.station) = previous;
        }
        result
    }
    fn resolve(&mut self, track: &Track) -> Result<Input> {
        if let Some(input) = self.streams.get(&track.id) {
            return Ok(input);
        }
        let input = self.resolve_uncached(track)?;
        self.streams.insert(&track.id, &input);
        Ok(input)
    }

    fn invalidate_stream(&mut self, track: &Track) {
        self.streams.remove(&track.id);
    }

    fn record_listen(&mut self, track: &Track, _: f64) -> Result<bool> {
        if let Some(link) = self.links.iter().find(|(id, _)| id == &track.id)
            && self.played_seed.as_ref() != Some(link)
        {
            self.played_seed = Some(link.clone());
            self.station = None;
            return Ok(true);
        }
        Ok(false)
    }

    fn feedback(&mut self, _: &Track, _: Feedback, _: f64) -> Result<()> {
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
        if disliked
            && self
                .played_seed
                .as_ref()
                .is_some_and(|(id, _)| id == &track.id)
        {
            self.played_seed = None;
            self.station = None;
        }
        Ok(false)
    }
}

impl SoundCloud {
    fn resolve_uncached(&mut self, track: &Track) -> Result<Input> {
        ensure!(
            track.id.bytes().all(|c| c.is_ascii_digit()) && !track.id.is_empty(),
            "Invalid SoundCloud track ID"
        );
        let info = self.get(&self.endpoint(&format!("tracks/{}", track.id)), &[])?;
        ensure!(
            metadata(&info).is_some(),
            "SoundCloud track is blocked or only available as a preview"
        );
        // Station listings may contain a placeholder false. Only use the single-track response.
        if self.library.available()
            && info["id"]
                .as_u64()
                .is_some_and(|id| id.to_string() == track.id)
            && let Some(liked) = info["user_favorite"].as_bool()
        {
            self.library.remember(&track.id, liked);
        }
        let original = if info["downloadable"].as_bool() == Some(true)
            && info["has_downloads_left"].as_bool() == Some(true)
        {
            match self.get(
                &self.endpoint(&format!("tracks/{}/download", track.id)),
                &[],
            ) {
                Ok(download) => Some(download),
                Err(error) if error.is::<RateLimited>() => return Err(error),
                Err(_) => None,
            }
        } else {
            None
        };
        if let Some(url) = original
            .as_ref()
            .and_then(|download| download["redirectUri"].as_str())
            && url.starts_with("https://")
            && let Ok(response) = http_agent(false).head(url).call()
        {
            self.cooldown.check(&response)?;
            if response.status().is_success() {
                let mime = response
                    .headers()
                    .get("content-type")
                    .and_then(|h| h.to_str().ok())
                    .unwrap_or_default()
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim();
                let hint = match mime {
                    "audio/flac" | "audio/x-flac" => Some("flac"),
                    "audio/mpeg" | "audio/mp3" => Some("mp3"),
                    "audio/mp4" => Some("m4a"),
                    _ => None,
                };
                if let Some(hint) = hint {
                    return Ok(Input::Http {
                        headers: Vec::new(),
                        url: url.into(),
                        aes128_key: None,
                        hint,
                        quality: "SoundCloud · original upload".into(),
                    });
                }
                return web::transcode(url.into(), "SoundCloud · original upload".into());
            }
        }
        let mut formats: Vec<_> = info["media"]["transcodings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| format_rank(f).map(|rank| (rank, f)))
            .collect();
        formats.sort_by_key(|(rank, _)| std::cmp::Reverse(*rank));
        for ((_, rate), format) in formats {
            let Some(endpoint) = format["url"].as_str() else {
                continue;
            };
            let resolved = match self.get(endpoint, &[]) {
                Ok(resolved) => resolved,
                Err(error) if error.is::<RateLimited>() => return Err(error),
                Err(_) => continue,
            };
            let Some(url) = resolved["url"]
                .as_str()
                .filter(|u| !u.contains("/preview/") && !u.contains("/0/30/"))
            else {
                continue;
            };
            ensure!(
                url.starts_with("https://"),
                "Insecure SoundCloud stream URL"
            );
            let mime = format["format"]["mime_type"].as_str().unwrap_or_default();
            let mime = mime.split(';').next().unwrap_or_default().trim();
            let protocol = format["format"]["protocol"].as_str().unwrap_or_default();
            let codec = if mime.contains("opus") || mime.contains("ogg") {
                "Opus"
            } else if mime.contains("mp4") || mime.contains("aac") {
                "AAC"
            } else {
                "MP3"
            };
            let quality = format!("SoundCloud · {codec} {rate} kbps");
            if matches!(protocol, "progressive" | "http")
                && matches!(mime, "audio/mpeg" | "audio/mp3" | "audio/mp4")
            {
                return Ok(Input::Http {
                    headers: Vec::new(),
                    url: url.into(),
                    aes128_key: None,
                    hint: if mime == "audio/mp4" { "m4a" } else { "mp3" },
                    quality,
                });
            }
            return web::transcode(url.into(), quality);
        }
        anyhow::bail!("No playable full SoundCloud audio stream")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rate_limited_transcoding_stops_formats_and_survives_restart() {
        let directory = std::env::temp_dir().join(format!(
            "plavno-soundcloud-backoff-{}-{}",
            std::process::id(),
            super::super::yandex_cache::now()
        ));
        let profile = directory.join("soundcloud.json");
        crate::config::save_private(&profile, br#"{"client_id":"fixture","token":"fixture"}"#)
            .unwrap();
        let (base, server) = web::fixture_http_server(|base| {
            let media = json!({"id":12,"title":"Track","duration":120000,"policy":"ALLOW","media":{"transcodings":[
                {"url":format!("{base}best"),"preset":"mp3_256k","quality":"hq","format":{"protocol":"progressive","mime_type":"audio/mpeg"}},
                {"url":format!("{base}fallback"),"preset":"mp3_128k","quality":"sq","format":{"protocol":"progressive","mime_type":"audio/mpeg"}}
            ]}});
            vec![
                (200, media.to_string(), ""),
                (429, String::new(), "Retry-After: 120\r\n"),
            ]
        });
        let track =
            metadata(&json!({"id":12,"title":"Track","duration":120000,"policy":"ALLOW"})).unwrap();
        for _ in 0..2 {
            let mut backend = SoundCloud::new(profile.clone());
            backend.api.clone_from(&base);
            let error = backend.resolve(&track).err().unwrap();
            assert!(error.is::<RateLimited>(), "{error:#}");
        }
        assert_eq!(server.join().unwrap().len(), 2);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn skipped_station_page_uses_only_the_next_offset() {
        let directory =
            std::env::temp_dir().join(format!("plavno-sc-pages-{}", std::process::id()));
        let path = directory.join("soundcloud.json");
        crate::config::save_private(
            &path,
            br#"{"client_id":"fixture","seed":"https://soundcloud.com/artist/song"}"#,
        )
        .unwrap();
        let (base, server) = web::fixture_server(|_| {
            vec![
                json!({"id":"soundcloud:track-stations:12"}).to_string(),
                json!({
                    "collection":[{"id":12,"title":"First"}],
                    "next_href":"https://example.invalid/page?client_id=other&offset=2%2B3"
                })
                .to_string(),
                json!({
                    "collection":[{"id":12,"title":"Repeated"}],
                    "next_href":"https://example.invalid/page?offset=40"
                })
                .to_string(),
                json!({"collection":[{"id":13,"title":"Next"}]}).to_string(),
            ]
        });
        let mut backend = SoundCloud::new(path);
        backend.api = base;
        assert_eq!(backend.start().unwrap()[0].id, "12");
        assert_eq!(backend.more(&["12".into()]).unwrap()[0].id, "13");
        assert!(
            backend
                .more(&["12".into(), "13".into()])
                .unwrap()
                .is_empty()
        );
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[3].contains("offset=40"));
        assert!(requests[2].starts_with("GET /stations/soundcloud:track-stations:12/tracks?"));
        assert!(requests[2].contains("offset=2%2B3") && !requests[2].contains("other"));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn early_like_changes_station_without_waiting_for_a_listen() {
        let directory =
            std::env::temp_dir().join(format!("plavno-sc-refresh-{}", std::process::id()));
        let path = directory.join("soundcloud.json");
        crate::config::save_private(
            &path,
            br#"{"client_id":"fixture","seed":"https://soundcloud.com/artist/song"}"#,
        )
        .unwrap();
        let (base, server) = web::fixture_server(|_| {
            vec![
                json!({"id":"soundcloud:track-stations:12"}).to_string(),
                json!({"collection":[{
                    "id":12,"title":"First","permalink_url":"https://soundcloud.com/artist/liked"
                }]})
                .to_string(),
                json!({"id":"soundcloud:track-stations:13"}).to_string(),
                json!({"collection":[{"id":13,"title":"Next"}]}).to_string(),
            ]
        });
        let mut backend = SoundCloud::new(path);
        backend.api = base;
        let liked = backend.start().unwrap().remove(0);
        let batch = backend
            .refresh_wave(&liked, true, &["12".into()], 1)
            .unwrap();
        assert_eq!(batch[0].id, "13");
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[2].contains("%2Fartist%2Fliked"));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn session_seed_overrides_the_saved_station_and_survives_restart_without_writes() {
        let directory = std::env::temp_dir().join(format!(
            "plavno-soundcloud-seed-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let profile = directory.join("soundcloud.json");
        let saved = br#"{"seed":"https://soundcloud.com/artist/saved","token":"fixture-token","client_id":"fixture-client"}"#;
        crate::config::save_private(&profile, saved).unwrap();
        let item = serde_json::json!({"id":12,"title":"Track","permalink_url":"https://soundcloud.com/artist/next"});
        let (base, server) = web::fixture_server(|_| {
            (0..4)
                .flat_map(|page| {
                    let collection = if page == 1 {
                        json!([{"id":14,"title":"Fresh"}])
                    } else {
                        json!([{"track":item},{"id":13,"title":"Tail","permalink_url":"https://soundcloud.com/artist/tail"}])
                    };
                    [
                        json!({"id":"soundcloud:track-stations:12"}).to_string(),
                        json!({"collection":collection}).to_string(),
                    ]
                })
                .collect()
        });
        let mut backend = SoundCloud::new(profile.clone())
            .with_seed(Some("https://soundcloud.com/artist/override"));
        backend.api = base;
        let tracks = backend.start().unwrap();
        backend
            .feedback(&tracks[1], Feedback::Started, 0.0)
            .unwrap();
        backend
            .feedback(&tracks[1], Feedback::Skipped, 1.0)
            .unwrap();
        let history: Vec<_> = tracks.iter().map(|t| t.id.clone()).collect();
        assert!(backend.more(&history).unwrap().is_empty());
        assert!(backend.record_listen(&tracks[0], 30.0).unwrap());
        assert_eq!(backend.more(&history).unwrap()[0].id, "14");
        backend.set_dislike(&tracks[0], true).unwrap();
        assert!(backend.more(&history).unwrap().is_empty());
        assert!(backend.record_listen(&tracks[0], 30.0).unwrap());
        backend.start().unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 8);
        for (index, seed) in [
            (0, "override"),
            (2, "next"),
            (4, "override"),
            (6, "override"),
        ] {
            assert!(requests[index].contains(&format!("%2Fartist%2F{seed}")));
        }
        assert!(requests.iter().all(|request| {
            request.contains("client_id=fixture-client")
                && request
                    .to_lowercase()
                    .contains("authorization: oauth fixture-token")
        }));
        assert_eq!(std::fs::read(profile).unwrap(), saved);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn native_station_and_resolution_choose_the_highest_full_stream() {
        let item = json!({"id":12,"title":"Full track","genre":"Deep House","duration":120000,"policy":"ALLOW","user":{"username":"Artist"},"permalink_url":"https://soundcloud.com/artist/track"});
        let (base, server) = web::fixture_server(|base| {
            let mut media = item.clone();
            media["user_favorite"] = json!(true);
            media["media"] = json!({"transcodings":[
                {"url":format!("{base}low"),"preset":"mp3_128k","quality":"sq","format":{"protocol":"progressive","mime_type":"audio/mpeg"}},
                {"url":format!("{base}high"),"preset":"aac_256k","quality":"hq","format":{"protocol":"progressive","mime_type":"audio/mp4"}},
                {"url":format!("{base}preview"),"preset":"aac_512k","snipped":true,"format":{"protocol":"hls","mime_type":"audio/mp4"}}
            ]});
            vec![
                json!({"id":"soundcloud:track-stations:12"}).to_string(),
                json!({"collection":[{"track":item.clone()}]}).to_string(),
                media.to_string(),
                json!({"url":"https://cdn.example/full.m4a"}).to_string(),
            ]
        });
        let dir = std::env::temp_dir().join(format!("plavno-sc-liked-{}", std::process::id()));
        let path = dir.join("soundcloud.json");
        crate::config::save_private(&path, br#"{"seed":"https://soundcloud.com/artist/track","client_id":"test-client","token":"test-token"}"#).unwrap();
        let mut backend = SoundCloud::new(path);
        assert!(backend.supports_favorites());
        assert!(!backend.supports_favorites_shuffle());
        backend.library.use_fixture(&base);
        backend.api = base;
        let tracks = backend.start().unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].id, "12");
        assert_eq!(tracks[0].genre.as_deref(), Some("Deep House"));
        match backend.resolve(&tracks[0]).unwrap() {
            Input::Http {
                url, hint, quality, ..
            } => {
                assert_eq!(url, "https://cdn.example/full.m4a");
                assert_eq!(hint, "m4a");
                assert!(quality.contains("256 kbps"));
            }
            _ => panic!("Highest supported stream did not use the native HTTP buffer"),
        }
        assert!(matches!(
            backend.resolve(&tracks[0]).unwrap(),
            Input::Http { .. }
        ));
        assert_eq!(backend.favorite_state(&tracks[0]).unwrap(), Some(true));
        let requests = server.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[0].contains("stations%2Ftrack"));
        assert!(requests.iter().all(|r| {
            r.to_ascii_lowercase()
                .contains("authorization: oauth test-token")
        }));
        assert!(requests[3].starts_with("GET /high?"));
    }

    #[test]
    fn full_tracks_and_best_formats_exclude_previews_and_drm() {
        assert!(metadata(&json!({"id":1,"title":"Preview","policy":"SNIP"})).is_none());
        assert!(format_rank(&json!({"preset":"aac_256k","quality":"hq","snipped":true,"format":{"protocol":"hls"}})).is_none());
        assert!(
            format_rank(&json!({"preset":"aac_256k","format":{"protocol":"cbc-hls"}})).is_none()
        );
        assert!(
            format_rank(&json!({"preset":"aac_256k","quality":"hq","format":{"protocol":"hls"}}))
                > format_rank(&json!({"preset":"mp3_128k","format":{"protocol":"progressive"}}))
        );
        let track = metadata(&json!({"id":12,"title":"A &amp; B","duration":120000,"user":{"username":"Artist"},"artwork_url":"https://i1.sndcdn.com/cover-large.jpg"})).unwrap();
        assert_eq!(track.title, "A & B");
        assert_eq!(track.duration, Some(120.0));
        assert_eq!(
            track.cover_url.as_deref(),
            Some("https://i1.sndcdn.com/cover-t500x500.jpg")
        );
        for invalid in ["embedded:file:///etc/passwd", "file:///etc/passwd"] {
            let track = metadata(&json!({
                "id": 13,
                "title": "Track",
                "duration": 120000,
                "user": {"username": "Artist"},
                "artwork_url": invalid
            }))
            .unwrap();
            assert_eq!(track.cover_url, None);
        }
    }

    #[test]
    fn cover_sizing_requests_supported_sizes_and_preserves_a_bounded_signed_url() {
        for address in [
            "https://example.test/cover-large.jpg",
            "https://i1.sndcdn.com/cover-t600x600.jpg?signature=test",
        ] {
            assert_eq!(cover_url(address), None);
        }
        let signed = "https://i1.sndcdn.com/cover-t400x400.jpg?signature=test";
        assert_eq!(cover_url(signed), Some((signed.into(), 400)));
        assert_eq!(
            cover_url("https://i1.sndcdn.com/cover-t1080x1080.jpg"),
            Some(("https://i1.sndcdn.com/cover-t500x500.jpg".into(), 500))
        );
    }
}
