mod bridge;
mod library;
mod local;
mod multi;
pub(crate) mod rate_limit;
mod soundcloud;
mod stream_cache;
mod vk;
pub(crate) mod web;
mod yandex;
mod yandex_cache;
mod youtube;

pub use bridge::Bridge;
pub use local::{Local, LocalDirectory};
pub use multi::Multi;
pub use rate_limit::RateLimited;
pub use soundcloud::SoundCloud;
pub use vk::Vk;
pub use yandex::Yandex;
pub(crate) use yandex::http_agent;
pub use yandex::network_error_at;
pub use youtube::YouTube;

use anyhow::Result;
use std::{cmp::Reverse, path::PathBuf};

const PREFERRED_COVER_EDGE: u16 = 400;
const MAX_COVER_EDGE: u16 = 500;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Track {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    pub id: String,
    pub title: String,
    pub artist: String,
    pub duration: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_edge: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(skip)]
    pub batch: String,
}

impl Track {
    pub fn remote_cover(&self) -> Option<&str> {
        self.cover_edge
            .filter(|edge| (1..=MAX_COVER_EDGE).contains(edge))?;
        self.cover_url.as_deref()
    }

    pub fn cache_key(&self) -> String {
        if self.source.is_empty() {
            self.id.clone()
        } else {
            format!("{}:{}", self.source, self.id)
        }
    }
}

fn cover_edge(width: u64, height: u64) -> Option<u16> {
    let edge = width.max(height);
    (width > 0 && height > 0 && edge <= u64::from(MAX_COVER_EDGE)).then_some(edge as u16)
}

fn cover_priority(edge: u16) -> (u16, Reverse<u16>) {
    (edge.abs_diff(PREFERRED_COVER_EDGE), Reverse(edge))
}

fn cover_dimensions(size: &str) -> Option<(u64, u64)> {
    let (width, height) = size.split_once('x')?;
    Some((width.parse().ok()?, height.parse().ok()?))
}

pub(crate) fn resize_legacy_cover(source: &str, url: &str) -> Option<(String, u16)> {
    match source {
        "yandex" => yandex::sized_cover_url(url),
        "soundcloud" => soundcloud::cover_url(url),
        "vk" => vk::sized_cover_url(url),
        _ => None,
    }
}

pub(crate) fn remote_cover_url(url: &str) -> Option<String> {
    let url = url.trim();
    let parsed = url::Url::parse(url).ok()?;
    (matches!(parsed.scheme(), "https" | "http") && parsed.host_str().is_some())
        .then(|| url.to_owned())
}

#[derive(Clone)]
pub struct Service {
    pub key: &'static str,
    pub name: &'static str,
    pub status: String,
    pub available: bool,
    pub favorites: bool,
    pub favorites_shuffle: bool,
    pub wave_styles: bool,
    pub allow_repeats: bool,
}

#[derive(Clone)]
pub enum Input {
    Http {
        url: String,
        headers: Vec<(String, String)>,
        aes128_key: Option<[u8; 16]>,
        hint: &'static str,
        quality: String,
    },
    Stream {
        url: String,
        key: Option<[u8; 16]>,
        iv: [u8; 16],
        skip: u64,
        hint: &'static str,
        quality: String,
    },
    Pipe {
        program: PathBuf,
        args: Vec<String>,
        request: serde_json::Value,
        quality: String,
    },
    Deferred {
        input: Box<Self>,
        ready: std::time::Instant,
    },
    File(PathBuf),
}

impl Input {
    fn stream_url(&self) -> Option<&str> {
        match self {
            Self::Http { url, .. } | Self::Stream { url, .. } => Some(url),
            Self::Pipe { request, .. } => request["url"].as_str(),
            Self::Deferred { input, .. } => input.stream_url(),
            Self::File(_) => None,
        }
    }
}

#[derive(Clone, Copy)]
pub enum Feedback {
    Started,
    /// Once per playback, based on audio consumed, independent of seek position.
    Listened,
    Interrupted,
    Finished,
    Skipped,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlaybackMode {
    #[default]
    MyVibe,
    FavoritesShuffle,
    FavoritesNewest,
}

impl PlaybackMode {
    pub fn is_favorites(self) -> bool {
        matches!(self, Self::FavoritesShuffle | Self::FavoritesNewest)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::MyVibe => "My Vibe",
            Self::FavoritesShuffle => "Favorites Shuffle",
            Self::FavoritesNewest => "Favorites · Newest first",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::MyVibe => "w",
            Self::FavoritesShuffle => "f",
            Self::FavoritesNewest => "Shift+F",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaveStyle {
    Calm,
    #[default]
    Balanced,
    Energetic,
    Work,
}

impl WaveStyle {
    pub const ALL: [Self; 4] = [Self::Calm, Self::Balanced, Self::Energetic, Self::Work];

    pub fn label(self) -> &'static str {
        match self {
            Self::Calm => "Calm",
            Self::Balanced => "Balanced",
            Self::Energetic => "Energetic",
            Self::Work => "Work",
        }
    }

    pub fn description(self, source: &str) -> &'static str {
        match self {
            Self::Calm => "Relaxed tracks",
            Self::Balanced => "Personal recommendations without mood filters",
            Self::Energetic => "Active tracks",
            Self::Work if source == "yandex" => "Calm ambient without vocals",
            Self::Work if source == "ytmusic" => "Focus playlists from YouTube Music",
            Self::Work => "Calm instrumental tracks",
        }
    }
}

pub trait Backend: Send {
    fn suspend(&mut self) {}
    fn services(&self) -> Vec<Service> {
        vec![Service {
            key: self.key(),
            name: self.name(),
            status: "Ready".into(),
            available: true,
            favorites: self.supports_favorites(),
            favorites_shuffle: self.supports_favorites_shuffle(),
            wave_styles: self.supports_wave_styles(),
            allow_repeats: self.allows_repeats(),
        }]
    }
    fn start_source(&mut self, source: &str, mode: PlaybackMode) -> Result<Vec<Track>> {
        anyhow::ensure!(source == self.key(), "Unknown source");
        self.start_mode(mode)
    }
    fn key(&self) -> &'static str {
        self.name()
    }
    fn name(&self) -> &'static str;
    fn supports_wave_styles(&self) -> bool {
        false
    }
    fn allows_repeats(&self) -> bool {
        false
    }
    fn set_wave_style(&mut self, style: WaveStyle) -> Result<()> {
        anyhow::ensure!(
            style == WaveStyle::Balanced,
            "This source does not support wave styles"
        );
        Ok(())
    }
    fn start_with_style(
        &mut self,
        source: &str,
        mode: PlaybackMode,
        style: WaveStyle,
    ) -> Result<Vec<Track>> {
        if self.supports_wave_styles() {
            self.set_wave_style(style)?;
        }
        self.start_source(source, mode)
    }
    fn start(&mut self) -> Result<Vec<Track>>;
    fn start_mode(&mut self, mode: PlaybackMode) -> Result<Vec<Track>> {
        anyhow::ensure!(
            mode == PlaybackMode::MyVibe,
            "This source does not support favorites playback"
        );
        self.start()
    }
    fn more(&mut self, history: &[String]) -> Result<Vec<Track>>;
    /// Fetch recommendations after a rating without restarting playback or its session.
    /// In mixed mode only the requested number of slots go to the player.
    fn refresh_wave(
        &mut self,
        _track: &Track,
        _liked: bool,
        history: &[String],
        _slots: usize,
    ) -> Result<Vec<Track>> {
        self.more(history)
    }
    fn resolve(&mut self, track: &Track) -> Result<Input>;
    fn resolve_cancellable(
        &mut self,
        track: &Track,
        _cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Input> {
        self.resolve(track)
    }
    fn invalidate_stream(&mut self, _track: &Track) {}
    fn feedback(&mut self, track: &Track, kind: Feedback, seconds: f64) -> Result<()>;
    /// True if a new radio seed can revive an exhausted queue.
    fn record_listen(&mut self, track: &Track, seconds: f64) -> Result<bool> {
        self.feedback(track, Feedback::Listened, seconds)?;
        Ok(false)
    }
    fn supports_favorites(&self) -> bool {
        false
    }
    fn supports_favorites_shuffle(&self) -> bool {
        false
    }
    fn favorite_state(&mut self, _track: &Track) -> Result<Option<bool>> {
        Ok(None)
    }
    fn toggle_favorite(&mut self, _track: &Track) -> Result<bool> {
        anyhow::bail!("This source does not support favorites")
    }
    fn set_dislike(&mut self, _track: &Track, _disliked: bool) -> Result<bool> {
        Ok(false)
    }
}
