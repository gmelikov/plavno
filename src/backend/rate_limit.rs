use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    cell::Cell,
    fmt,
    fs::File,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use time::{OffsetDateTime, format_description::well_known::Rfc2822};

#[derive(Clone, Debug)]
pub struct RateLimited {
    service: &'static str,
    started: Instant,
    wait: Duration,
}

impl RateLimited {
    pub fn new(wait: Duration) -> Self {
        Self::for_service("Yandex", wait)
    }
    pub fn for_service(service: &'static str, wait: Duration) -> Self {
        Self {
            service,
            started: Instant::now(),
            wait,
        }
    }
    pub fn active(&self) -> bool {
        self.started.elapsed() < self.wait
    }

    pub fn remaining_seconds(&self) -> u64 {
        let remaining = self.wait.saturating_sub(self.started.elapsed());
        remaining
            .as_secs()
            .saturating_add(u64::from(remaining.subsec_nanos() != 0))
    }
}

impl fmt::Display for RateLimited {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} rate limit (HTTP 429); retry in {}s",
            self.service,
            self.remaining_seconds()
        )
    }
}

impl std::error::Error for RateLimited {}

pub(super) fn retry_after(header: Option<&str>, now: u64) -> Option<u64> {
    let header = header?.trim();
    let seconds = header.parse::<u64>().ok().or_else(|| {
        OffsetDateTime::parse(header, &Rfc2822)
            .ok()
            .map(|date| (date.unix_timestamp().max(0) as u64).saturating_sub(now))
    })?;
    Some(seconds.clamp(1, 86_400))
}

pub(super) fn fallback_seconds(failures: u32) -> u64 {
    (60u64 << failures.min(4)).min(900)
}

pub(super) fn lock_file(path: &Path) -> std::io::Result<File> {
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("Missing cache directory"))?;
    plavno_platform::private_directory(parent)?;
    let lock = plavno_platform::private_options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    Ok(lock)
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
struct Backoff {
    until: u64,
    failures: u32,
}

#[derive(Deserialize, Serialize)]
struct SavedBackoff {
    account: String,
    backoff: Backoff,
}

pub(crate) struct HttpCooldown {
    service: &'static str,
    path: Option<PathBuf>,
    account: String,
    backoff: Cell<Backoff>,
}

impl HttpCooldown {
    pub fn new(service: &'static str) -> Self {
        Self {
            service,
            path: None,
            account: String::new(),
            backoff: Cell::default(),
        }
    }

    pub fn bind(&mut self, profile: &Path, account: &str) {
        if !profile.as_os_str().is_empty()
            && let Ok(path) = std::path::absolute(profile)
        {
            self.path = Some(path.with_extension("backoff.json"));
            self.account = format!("{:x}", Sha256::digest(account.as_bytes()));
        }
    }

    pub fn audio(url: &str) -> Self {
        let mut cooldown = Self::new("Audio CDN");
        if !cfg!(test)
            && let Ok(url) = url::Url::parse(url)
            && url.host_str().is_some()
            && let Ok(cache) = plavno_platform::cache_home()
        {
            let origin = url.origin().ascii_serialization();
            let slot = Sha256::digest(origin.as_bytes())[0] % 32;
            let path = cache
                .join("plavno")
                .join("audio-backoff")
                .join(format!("{slot:02}.json"));
            cooldown.bind(&path, &origin);
        }
        cooldown
    }

    fn read(&self) -> Backoff {
        let saved = self.path.as_ref().and_then(|path| {
            if std::fs::symlink_metadata(path).ok()?.len() > 4096 {
                return None;
            }
            serde_json::from_str::<SavedBackoff>(&super::web::private(path).ok()?).ok()
        });
        let local = self.backoff.get();
        match saved {
            Some(saved) if saved.account == self.account && saved.backoff.until > local.until => {
                saved.backoff
            }
            _ => local,
        }
    }

    pub fn guard(&self) -> Result<(), RateLimited> {
        let now = super::yandex_cache::now();
        let state = self.read();
        self.backoff.set(state);
        if state.until > now {
            return Err(self.limited(state.until - now));
        }
        Ok(())
    }

    fn limited(&self, seconds: u64) -> RateLimited {
        RateLimited::for_service(self.service, Duration::from_secs(seconds))
    }

    pub fn check(&self, response: &ureq::http::Response<ureq::Body>) -> Result<(), RateLimited> {
        if response.status().as_u16() != 429 {
            return Ok(());
        }
        let header = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok());
        Err(self.record(header))
    }

    pub fn record(&self, header: Option<&str>) -> RateLimited {
        let lock = self.path.as_deref().and_then(|path| lock_file(path).ok());
        let now = super::yandex_cache::now();
        let mut state = self.read();
        if now > state.until.saturating_add(900) {
            state.failures = 0;
        }
        let wait = retry_after(header, now).unwrap_or_else(|| fallback_seconds(state.failures));
        state.until = state.until.max(now.saturating_add(wait));
        state.failures = state.failures.saturating_add(1);
        self.backoff.set(state);
        if lock.is_some()
            && let Some(path) = &self.path
        {
            let saved = SavedBackoff {
                account: self.account.clone(),
                backoff: state,
            };
            if let Ok(bytes) = serde_json::to_vec(&saved) {
                let _ = crate::config::save_private(path, &bytes);
            }
        }
        self.limited(state.until - now)
    }
}

#[cfg(test)]
#[test]
fn retry_after_accepts_seconds_and_http_dates_and_bounds_backoff() {
    assert_eq!(retry_after(Some("120"), 0), Some(120));
    assert_eq!(retry_after(Some("99999999999"), 0), Some(86_400));
    assert_eq!(
        retry_after(Some("Thu, 01 Jan 1970 00:01:00 GMT"), 10),
        Some(50)
    );
    assert_eq!(retry_after(Some("invalid"), 0), None);
    assert_eq!(fallback_seconds(0), 60);
    assert_eq!(fallback_seconds(500), 900);
}
