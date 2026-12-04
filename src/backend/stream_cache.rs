use super::Input;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const MAX_STREAMS: usize = 64;
const TTL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct StreamCache(VecDeque<(String, Input, Instant)>);

impl StreamCache {
    pub fn get(&mut self, id: &str) -> Option<Input> {
        let now = Instant::now();
        self.0.retain(|(_, _, expires)| *expires > now);
        let index = self.0.iter().position(|(key, _, _)| key == id)?;
        let entry = self.0.remove(index)?;
        let input = entry.1.clone();
        self.0.push_back(entry);
        Some(input)
    }

    pub fn insert(&mut self, id: &str, input: &Input) {
        let url = match input {
            Input::Http { url, .. } | Input::Stream { url, .. } => url.as_str(),
            Input::Pipe { request, .. } => request["url"].as_str().unwrap_or_default(),
            Input::File(_) => return,
        };
        self.remove(id);
        let ttl = signed_url_ttl(url);
        if !ttl.is_zero() {
            self.0
                .push_back((id.to_owned(), input.clone(), Instant::now() + ttl));
            if self.0.len() > MAX_STREAMS {
                self.0.pop_front();
            }
        }
    }

    pub fn remove(&mut self, id: &str) {
        self.0.retain(|(key, _, _)| key != id);
    }
}

pub(super) fn signed_url_ttl(url: &str) -> Duration {
    let Ok(url) = url::Url::parse(url) else {
        return Duration::ZERO;
    };
    let now = super::yandex_cache::now();
    url.query_pairs()
        .filter(|(key, _)| matches!(key.as_ref(), "expire" | "expires" | "Expires"))
        .filter_map(|(_, value)| value.parse::<u64>().ok())
        .map(|until| Duration::from_secs(until.saturating_sub(now).saturating_sub(2)))
        .fold(TTL, Duration::min)
}

#[cfg(test)]
#[test]
fn stream_cache_is_bounded_and_does_not_reuse_an_expired_url() {
    let mut cache = StreamCache::default();
    let make_input = |url: &str| Input::Http {
        url: url.into(),
        headers: Vec::new(),
        aes128_key: None,
        hint: "m4a",
        quality: String::new(),
    };
    let input = make_input("https://cdn.test/audio?expire=1");
    cache.insert("expired", &input);
    assert!(cache.get("expired").is_none());
    let input = make_input("https://cdn.test/audio");
    for i in 0..=MAX_STREAMS {
        cache.insert(&i.to_string(), &input);
    }
    assert!(cache.get("0").is_none());
    assert!(cache.get("1").is_some());
    cache.remove("1");
    assert!(cache.get("1").is_none());
}
