use super::*;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use likes::{ORIGIN, authorization};
use url::Url;

fn player_request(id: &str, now: u64) -> Value {
    // WEB_REMIX expects playback context even when we only need the history URL.
    // Use ytmusicapi's default timestamp without fetching the player script.
    let timestamp = (now / 86_400).saturating_sub(1);
    json!({
        "video_id": id,
        "playbackContext": {"contentPlaybackContext": {"signatureTimestamp": timestamp}}
    })
}

fn playback_url(player: &Value, id: &str) -> Result<Url> {
    match player["playabilityStatus"]["status"].as_str() {
        Some("OK") => {}
        Some("LOGIN_REQUIRED") => anyhow::bail!("YouTube history requires sign-in"),
        Some("UNPLAYABLE") => anyhow::bail!("YouTube history unavailable (UNPLAYABLE)"),
        Some(_) => anyhow::bail!("YouTube rejected the history player request"),
        None => anyhow::bail!("YouTube history response has no playback status"),
    }
    ensure!(
        player["videoDetails"]["videoId"] == id,
        "YouTube history response has a missing or mismatched track ID"
    );
    let mut url = player
        .pointer("/playbackTracking/videostatsPlaybackUrl/baseUrl")
        .and_then(Value::as_str)
        .and_then(|s| Url::parse(s).ok())
        .context("YouTube did not provide a history endpoint")?;
    // The following request carries account headers. Accept only the dedicated
    // YouTube playback endpoint, with no redirects or alternate authorities.
    ensure!(
        url.scheme() == "https"
            && matches!(
                url.host_str(),
                Some("s.youtube.com" | "music.youtube.com" | "www.youtube.com")
            )
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && url.fragment().is_none()
            && url.path() == "/api/stats/playback"
            && url.query_pairs().all(|(k, v)| k != "docid" || v == id),
        "Unexpected YouTube history endpoint"
    );
    let mut nonce = [0u8; 12];
    getrandom::fill(&mut nonce).map_err(|_| anyhow::anyhow!("Cannot create playback ID"))?;
    url.query_pairs_mut()
        .append_pair("ver", "2")
        .append_pair("c", "WEB_REMIX")
        .append_pair("cpn", &URL_SAFE_NO_PAD.encode(nonce));
    Ok(url)
}

impl YouTube {
    pub(super) fn add_history(&mut self, track: &Track) -> Result<()> {
        ensure!(valid_id(&track.id), "Invalid YouTube video ID");
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let player = self.api("player", player_request(&track.id, now))?;
        let url = playback_url(&player, &track.id)?;
        let session = self.session()?;
        let path = session
            .cookies
            .as_ref()
            .context("YouTube sign-in required")?;
        let cookie = web::Cookies::read(path)?.header(url.as_str())?;
        let auth_user = session.auth_user.clone();
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let auth = authorization(&cookie, now)?;
        #[cfg(test)]
        let url = self
            .api_base
            .as_deref()
            .map(|base| {
                Url::parse(base)
                    .unwrap()
                    .join(&url[url::Position::BeforePath..])
                    .unwrap()
            })
            .unwrap_or(url);
        self.api.cookie_jar_lock().clear();
        let response = self
            .api
            .get(url.as_str())
            .config()
            .timeout_global(Some(Duration::from_secs(4)))
            .build()
            .header("User-Agent", web::USER_AGENT)
            .header("Origin", ORIGIN)
            .header("X-Origin", ORIGIN)
            .header("Authorization", auth)
            .header("X-Goog-AuthUser", auth_user)
            .header("Cookie", cookie)
            .call()
            .map_err(|_| anyhow::anyhow!("YouTube history request failed"))?;
        let status = response.status().as_u16();
        if status == 429 {
            let header = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok());
            return Err(self.limit(crate::backend::rate_limit::retry_after(header, now))?);
        }
        ensure!(
            status == 204,
            "YouTube did not confirm playback history (HTTP {status})"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        likes::tests::{account, server, track},
        tests::Fixture,
    };
    use super::*;

    const ID: &str = "5LGUgChapj4";

    fn player(endpoint: &str) -> Value {
        json!({"videoDetails":{"videoId":ID},"playabilityStatus":{"status":"OK"},
            "playbackTracking":{"videostatsPlaybackUrl":{"baseUrl":endpoint}}})
    }

    #[test]
    fn only_listens_with_an_account_reach_history() {
        let fixture = Fixture::new();
        let song = track(ID);
        fixture
            .backend()
            .feedback(&song, Feedback::Listened, 30.0)
            .unwrap();
        let mut youtube = account(&fixture);
        let (base, worker) = server(vec![
            (
                200,
                player("https://s.youtube.com/api/stats/playback?docid=5LGUgChapj4"),
            ),
            (204, Value::Null),
        ]);
        youtube.api_base = Some(base);
        for kind in [
            Feedback::Started,
            Feedback::Skipped,
            Feedback::Interrupted,
            Feedback::Finished,
            Feedback::Listened,
        ] {
            youtube.feedback(&song, kind, 30.0).unwrap();
        }
        let requests = worker.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].starts_with("POST /player?"));
        let body: Value =
            serde_json::from_str(requests[0].split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["video_id"], ID);
        assert!(body["playbackContext"]["contentPlaybackContext"]["signatureTimestamp"].is_u64());
        assert!(
            requests[1]
                .starts_with("GET /api/stats/playback?docid=5LGUgChapj4&ver=2&c=WEB_REMIX&cpn=")
        );
        assert!(requests[1].to_lowercase().contains("x-goog-authuser: 1"));
        assert!(fixture.calls().is_empty());
    }

    #[test]
    fn history_player_timestamp_uses_the_previous_utc_day() {
        let request = player_request(ID, 20_000 * 86_400 + 86_399);
        assert_eq!(
            request["playbackContext"]["contentPlaybackContext"]["signatureTimestamp"],
            19_999
        );
    }

    #[test]
    fn unavailable_player_never_submits_history_or_prints_server_details() {
        let fixture = Fixture::new();
        let mut youtube = account(&fixture);
        let (base, worker) = server(vec![(
            200,
            json!({
                "videoDetails":{"videoId":ID},
                "playabilityStatus":{"status":"UNPLAYABLE", "reason":"private fixture detail"}
            }),
        )]);
        youtube.api_base = Some(base);
        let error = youtube.add_history(&track(ID)).unwrap_err().to_string();
        assert!(error.contains("UNPLAYABLE") && !error.contains("private"));
        assert_eq!(worker.join().unwrap().len(), 1);
    }

    #[test]
    #[ignore = "Public player metadata only, without cookies or a history submission"]
    fn public_player_provides_a_history_url() {
        let youtube = YouTube::new(PathBuf::from("unused-public-probe"));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut body = player_request(ID, now);
        body["context"] = likes::client_context();
        let mut response = youtube
            .api
            .post(format!("{ORIGIN}/youtubei/v1/player?prettyPrint=false"))
            .header("Origin", ORIGIN)
            .header("X-Origin", ORIGIN)
            .header("X-Youtube-Client-Name", "67")
            .header("User-Agent", web::USER_AGENT)
            .send_json(body)
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        let player: Value = response
            .body_mut()
            .with_config()
            .limit(8 * 1024 * 1024)
            .read_json()
            .unwrap();
        playback_url(&player, ID).unwrap();
    }

    #[test]
    fn history_rejects_foreign_or_mismatched_targets() {
        for endpoint in [
            "https://s.youtube.com.invalid/api/stats/playback",
            "http://s.youtube.com/api/stats/playback",
            "https://s.youtube.com/api/other",
            "https://s.youtube.com/api/stats/playback?docid=abcdefghijk",
        ] {
            let error = playback_url(&player(endpoint), ID).unwrap_err();
            assert!(!error.to_string().contains(endpoint));
        }
    }

    #[test]
    fn history_throttle_stops_further_account_requests() {
        let fixture = Fixture::new();
        let mut youtube = account(&fixture);
        let (base, worker) = server(vec![
            (
                200,
                player("https://s.youtube.com/api/stats/playback?docid=5LGUgChapj4"),
            ),
            (429, json!({})),
        ]);
        youtube.api_base = Some(base);
        for _ in 0..2 {
            assert!(
                youtube
                    .add_history(&track(ID))
                    .unwrap_err()
                    .is::<RateLimited>()
            );
        }
        assert_eq!(worker.join().unwrap().len(), 2);
    }
}
