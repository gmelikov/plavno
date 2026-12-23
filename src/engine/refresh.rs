use super::*;

enum State {
    AwaitingDislike,
    Scheduled(Instant),
    Fetching(HashSet<String>),
}

pub(super) struct Refresh {
    track: Track,
    liked: bool,
    state: State,
}

impl Engine {
    pub(super) fn defer_prefetch(&self, track: &Track) -> bool {
        self.refreshes
            .get(self.track_source(track))
            .is_some_and(|r| !r.liked)
    }

    pub(super) fn schedule_refresh(&mut self, track: &Track, liked: bool) {
        let source = self.track_source(track);
        if self.mode != PlaybackMode::MyVibe
            || (self.source != "mixed" && self.source != source)
            || !(self.track_favorites(track) || matches!(source, "spotify" | "soundcloud"))
        {
            return;
        }
        // An earlier like can be acknowledged after the user already pressed d.
        if liked
            && self
                .refreshes
                .get(source)
                .is_some_and(|r| matches!(r.state, State::AwaitingDislike))
        {
            return;
        }
        let state = if liked {
            State::Scheduled(Instant::now())
        } else {
            State::AwaitingDislike
        };
        self.refreshes.insert(
            source.into(),
            Refresh {
                track: track.clone(),
                liked,
                state,
            },
        );
    }

    pub(super) fn confirm_dislike(&mut self, track: &Track, synced: &Result<bool>) {
        let source = self.track_source(track);
        let Some(refresh) = self.refreshes.get_mut(source) else {
            return;
        };
        if refresh.track.id != track.id || !matches!(refresh.state, State::AwaitingDislike) {
            return;
        }
        if matches!(synced, Ok(true))
            || (synced.is_ok() && matches!(source, "spotify" | "soundcloud"))
        {
            refresh.state = State::Scheduled(Instant::now());
        } else {
            self.refreshes.remove(source);
            self.prefetch_next();
        }
    }

    pub(super) fn cancel_refresh(&mut self, track: &Track) {
        let source = self.track_source(track);
        if self
            .refreshes
            .get(source)
            .is_some_and(|r| r.track.id == track.id)
        {
            self.refreshes.remove(source);
            self.prefetch_next();
        }
    }

    pub(super) fn refresh_due(&mut self, now: Instant) {
        if self.batch_pending || self.like_pending || self.preparing || self.stopped {
            return;
        }
        let Some((source, refresh)) = self.refreshes.iter().find(|(_, r)| {
            matches!(r.state, State::Scheduled(at) if now.saturating_duration_since(at) >= Duration::from_millis(400))
        }) else { return };
        // A dislike already advanced to the prefetched track. A like leaves it queued.
        let protected = usize::from(refresh.liked || self.prefetch.is_some());
        let replace: HashSet<_> = self
            .queue
            .upcoming
            .iter()
            .skip(protected)
            .filter(|t| self.track_source(t) == source)
            .map(Track::cache_key)
            .collect();
        let mut history: Vec<_> = self
            .seen
            .iter()
            .filter(|id| !replace.contains(*id))
            .cloned()
            .collect();
        if let Some(key) = self.media_track().map(Track::cache_key)
            && !history.contains(&key)
        {
            history.push(key);
        }
        let request = Request::Refresh(
            self.epoch,
            refresh.track.clone(),
            refresh.liked,
            history,
            replace.len(),
        );
        let key = source.clone();
        self.refreshes.get_mut(&key).unwrap().state = State::Fetching(replace);
        self.batch_pending = true;
        self.request(request);
    }

    pub(super) fn refreshed(&mut self, track: &Track, result: Result<Vec<Track>>) {
        self.batch_pending = false;
        let source = self.track_source(track);
        if self
            .refreshes
            .get(source)
            .is_some_and(|r| matches!(r.state, State::Fetching(_)))
        {
            let refresh = self.refreshes.remove(source).unwrap();
            if let State::Fetching(replace) = refresh.state {
                match result {
                    Ok(batch) => self.replace_tail(replace, batch),
                    Err(error) => {
                        self.message = format!("Could not refresh recommendations: {error}")
                    }
                }
            }
        }
        if self.current.is_none() && !self.preparing && !self.stopped && self.loading {
            self.loading = false;
            self.play_next();
        }
        self.prefetch_next();
    }

    fn replace_tail(&mut self, mut replace: HashSet<String>, mut batch: Vec<Track>) {
        // Navigation can consume part of the old tail during the request.
        let queued: HashSet<_> = self.queue.upcoming.iter().map(Track::cache_key).collect();
        replace.retain(|id| queued.contains(id));
        if let Some(p) = &self.prefetch {
            replace.remove(&p.track.cache_key());
        }
        let mut seen: HashSet<_> = self.seen.iter().cloned().chain(queued).collect();
        seen.retain(|key| !replace.contains(key));
        seen.extend(self.media_track().map(Track::cache_key));
        batch.retain(|t| !self.dislikes.contains(self.source, t) && seen.insert(t.cache_key()));
        if batch.is_empty() {
            return;
        }
        self.seen.retain(|key| !replace.contains(key));
        self.seen.extend(batch.iter().map(Track::cache_key));
        while self.seen.len() > 100 {
            self.seen.pop_front();
        }
        let mut fresh = batch.into_iter();
        self.queue.upcoming.retain_mut(|t| {
            if !replace.contains(&t.cache_key()) {
                return true;
            }
            if let Some(next) = fresh.next() {
                *t = next;
                true
            } else {
                false
            }
        });
        self.queue.upcoming.extend(fresh);
        self.exhausted = false;
        self.filtered_batches = 0;
    }
}
