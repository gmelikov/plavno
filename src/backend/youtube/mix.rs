use super::*;
use likes::{duration, find, rating, text};

#[derive(Clone)]
pub(super) struct Continuation {
    playlist: String,
    token: String,
}

fn supermix(home: &Value) -> Option<&str> {
    match home {
        Value::Array(items) => items.iter().find_map(supermix),
        Value::Object(object) => {
            if let Some(card) = object.get("musicTwoRowItemRenderer") {
                // WEB_REMIX requests English. Ignore unrelated radios in the card menu.
                let title = text(&card["title"]).to_ascii_lowercase();
                if !matches!(title.trim(), "my supermix" | "your supermix" | "supermix") {
                    return None;
                }
                let play = find(&card["thumbnailOverlay"], "watchPlaylistEndpoint");
                return play
                    .and_then(|p| p["playlistId"].as_str())
                    .or_else(|| {
                        card.pointer("/navigationEndpoint/watchPlaylistEndpoint/playlistId")?
                            .as_str()
                    })
                    .or_else(|| {
                        card.pointer("/navigationEndpoint/browseEndpoint/browseId")?
                            .as_str()?
                            .strip_prefix("VL")
                    })
                    .filter(|id| {
                        !id.is_empty()
                            && id.len() <= 256
                            && id
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                    });
            }
            object.values().find_map(supermix)
        }
        _ => None,
    }
}

fn token(panel: &Value) -> Option<&str> {
    let entry = panel.pointer("/continuations/0")?;
    entry
        .pointer("/nextRadioContinuationData/continuation")
        .or_else(|| entry.pointer("/nextContinuationData/continuation"))?
        .as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 8192
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-%.=+/".contains(&b))
        })
}

fn track(item: &Value) -> Option<Track> {
    let id = item["videoId"].as_str().filter(|id| valid_id(id))?;
    let title = text(&item["title"]);
    if title.is_empty()
        || item.get("unplayableText").is_some()
        || item["isPlayable"] == false
        || find(&item["badges"], "liveBadgeRenderer").is_some()
    {
        return None;
    }
    let artist = item
        .pointer("/shortBylineText/runs/0/text")
        .or_else(|| item.pointer("/longBylineText/runs/0/text"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let (cover_url, cover_edge) = item["thumbnail"]["thumbnails"]
        .as_array()
        .and_then(|images| thumbnail_url(images))
        .unzip();
    Some(Track {
        source: "ytmusic".into(),
        id: id.into(),
        title,
        artist: artist.into(),
        duration: duration(&text(&item["lengthText"])),
        cover_url,
        cover_edge,
        genre: None,
        batch: String::new(),
    })
}

impl YouTube {
    pub(super) fn personal_batch(&mut self, history: &[String]) -> Result<Option<Vec<Track>>> {
        if let Some(next) = self.session()?.mix.clone() {
            return self.mix_page(&next.playlist, Some(&next.token), history);
        }
        if self.session()?.radio.is_none() {
            let home = self.api("browse", json!({"browseId":"FEmusic_home"}))?;
            if let Some(id) = supermix(&home)
                && let Some(batch) = self.mix_page(id, None, history)?
            {
                return Ok(Some(batch));
            }
            let anchor = self.personal_seed(&home)?;
            self.session.as_mut().unwrap().radio = Some(anchor);
        }
        Ok(None)
    }

    fn mix_page(
        &mut self,
        playlist: &str,
        previous: Option<&str>,
        history: &[String],
    ) -> Result<Option<Vec<Track>>> {
        let response = self.api_page(
            "next",
            json!({
                "playlistId":playlist, "isAudioOnly":true, "enablePersistentPlaylistPanel":true,
                "tunerSettingValue":"AUTOMIX_SETTING_NORMAL"
            }),
            previous,
        )?;
        let panel = if previous.is_some() {
            response.pointer("/continuationContents/playlistPanelContinuation")
        } else {
            find(&response, "playlistPanelRenderer")
        };
        // Keep the last track for RDMM only if the native queue runs out.
        self.session.as_mut().unwrap().mix = None;
        let Some(panel) = panel else { return Ok(None) };
        let mut seen: HashSet<_> = history.iter().cloned().collect();
        if let Some(id) = &self.session()?.radio {
            seen.insert(id.clone());
        }
        let mut batch = Vec::new();
        for row in panel["contents"].as_array().into_iter().flatten() {
            let row = row
                .pointer("/playlistPanelVideoWrapperRenderer/primaryRenderer")
                .unwrap_or(row);
            let item = &row["playlistPanelVideoRenderer"];
            if let Some(track) = track(item)
                && seen.insert(track.id.clone())
            {
                if let Some(liked) = rating(item) {
                    self.remember_rating(&track.id, liked == likes::Rating::Like);
                }
                batch.push(track);
            }
        }
        let Some(last) = batch.last() else {
            return Ok(None);
        };
        let session = self.session.as_mut().unwrap();
        session.radio = Some(last.id.clone());
        session.mix = token(panel)
            .filter(|t| Some(*t) != previous)
            .map(|t| Continuation {
                playlist: playlist.into(),
                token: t.into(),
            });
        Ok(Some(batch))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        likes::tests::{account, server},
        tests::Fixture,
    };
    use super::*;

    fn home() -> Value {
        json!({"contents":[
            {"watchEndpoint":{"videoId":"abcdefghijk","musicVideoType":"MUSIC_VIDEO_TYPE_ATV"}},
            {"musicTwoRowItemRenderer":{
                "title":{"runs":[{"text":"My Supermix"}]},
                "thumbnailOverlay":{"musicPlayButtonRenderer":{"playNavigationEndpoint":{"watchPlaylistEndpoint":{"playlistId":"RDTMAK_test"}}}}
            }}
        ]})
    }

    fn song(id: &str) -> Value {
        json!({"playlistPanelVideoRenderer":{
            "videoId":id,"title":{"runs":[{"text":"Song"}]},
            "shortBylineText":{"runs":[{"text":"Artist"}]},
            "lengthText":{"runs":[{"text":"3:02"}]},
            "likeButtonRenderer":{"likeStatus":"LIKE"}
        }})
    }

    fn first() -> Value {
        json!({"playlistPanelRenderer":{
            "contents":[song("abcdefghijk"),song("abcdefghijk"),song("5LGUgChapj4")],
            "continuations":[{"nextRadioContinuationData":{"continuation":"page%3D"}}]
        }})
    }

    #[test]
    fn native_mix_reuses_ratings_and_continues_without_a_video_id() {
        let fixture = Fixture::new();
        let mut youtube = account(&fixture).with_seed(None);
        let second = json!({"continuationContents":{"playlistPanelContinuation":{
            "contents":[song("abcdefghijk"),{"playlistPanelVideoWrapperRenderer":{"primaryRenderer":song("9EcDe6qS0Xc")}}],
            "continuations":[{"nextRadioContinuationData":{"continuation":"page%3D"}}]
        }}});
        let (base, worker) = server(vec![(200, home()), (200, first()), (200, second)]);
        youtube.api_base = Some(base);
        let tracks = youtube.start().unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].id, "abcdefghijk");
        assert_eq!(tracks[0].artist, "Artist");
        assert_eq!(tracks[0].duration, Some(182.0));
        assert_eq!(youtube.favorite_state(&tracks[0]).unwrap(), Some(true));
        let more = youtube.more(&["abcdefghijk".into()]).unwrap();
        assert_eq!(more.len(), 1);
        assert_eq!(more[0].id, "9EcDe6qS0Xc");
        assert!(fixture.calls().is_empty());
        let requests = worker.join().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(
            requests[2]
                .starts_with("POST /next?prettyPrint=false&ctoken=page%3D&continuation=page%3D ")
        );
        for request in &requests[1..] {
            let body: Value =
                serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(body["playlistId"], "RDTMAK_test");
            assert!(body.get("videoId").is_none());
        }
        // A repeated token must not loop over the same page.
        fixture.reply(1, json!({"entries":[{"id":"abcdefghijk"}]}));
        youtube.more(&[]).unwrap();
        assert_eq!(
            fixture.calls()[0].last().unwrap(),
            "https://www.youtube.com/watch?v=9EcDe6qS0Xc&list=RDMM"
        );
    }

    #[test]
    fn rating_refetches_home_and_failed_refresh_keeps_the_continuation() {
        let fixture = Fixture::new();
        let mut youtube = account(&fixture).with_seed(None);
        let (base, worker) = server(vec![
            (200, home()),
            (200, first()),
            (200, home()),
            (200, first()),
            (503, json!({})),
            (
                200,
                json!({"continuationContents":{"playlistPanelContinuation":{"contents":[song("9EcDe6qS0Xc")]}}}),
            ),
        ]);
        youtube.api_base = Some(base);
        let first = youtube.start().unwrap().remove(0);
        let batch = youtube
            .refresh_wave(&first, true, std::slice::from_ref(&first.id), 1)
            .unwrap();
        assert_eq!(batch.len(), 1);
        assert!(youtube.refresh_wave(&first, false, &[], 1).is_err());
        assert_eq!(youtube.more(&[]).unwrap()[0].id, "9EcDe6qS0Xc");
        let requests = worker.join().unwrap();
        assert_eq!(requests.len(), 6);
        assert!(requests[2].starts_with("POST /browse?"));
        assert!(requests[5].contains("continuation=page%3D"));
        assert!(fixture.calls().is_empty());
    }

    #[test]
    fn empty_mix_reuses_home_for_rdmm() {
        let fixture = Fixture::new();
        let mut youtube = account(&fixture).with_seed(None);
        let (base, worker) = server(vec![(200, home()), (200, json!({}))]);
        youtube.api_base = Some(base);
        fixture.reply(1, json!({"entries":[{"id":"5LGUgChapj4"}]}));
        assert_eq!(youtube.start().unwrap()[0].id, "5LGUgChapj4");
        assert_eq!(worker.join().unwrap().len(), 2);
        assert_eq!(
            fixture.calls()[0].last().unwrap(),
            "https://www.youtube.com/watch?v=abcdefghijk&list=RDMM"
        );
    }

    #[test]
    fn continuation_rate_limit_blocks_fallback_and_restart() {
        let fixture = Fixture::new();
        let mut youtube = account(&fixture).with_seed(None);
        let (base, worker) = server(vec![(200, home()), (200, first()), (429, json!({}))]);
        youtube.api_base = Some(base);
        youtube.start().unwrap();
        assert!(youtube.more(&[]).unwrap_err().is::<RateLimited>());
        assert!(youtube.start().unwrap_err().is::<RateLimited>());
        assert!(fixture.calls().is_empty());
        assert_eq!(worker.join().unwrap().len(), 3);
    }
}
