# Service setup

Connection profiles are saved with permissions 0600 in `~/.config/plavno`
(or `$XDG_CONFIG_HOME/plavno`). Paste credentials into the hidden login prompt;
keep cookie files private with `chmod 600 FILE`. Restart plavno after profile changes.
Service integrations use unofficial APIs and depend on account access.

## Service feedback

| Source | `l` | `d` and `u` | Playback events sent by plavno |
| --- | --- | --- | --- |
| Yandex Music | Like or unlike | Account dislike or undo | Reports listens to account history. My Vibe also receives radio start, track start, skip and finish. |
| VK | Add to or remove from My Music | Account dislike or undo | None |
| YouTube Music with sign-in | Like or unlike | Account dislike or undo | Adds listened tracks to YouTube history |
| Spotify | Save to or remove from Liked Songs | Local only | Passes recent listens to the next radio request |
| SoundCloud with user OAuth | Like or unlike | Local only | Uses the latest available listened track as the next station seed |
| Public SoundCloud | Unavailable | Local only | Uses the latest available listened track as the next station seed |
| Public YouTube and local files | Unavailable | Local only | None |

In `mixed`, each track uses its own service. Pressing `d` skips the track and
immediately blocks it locally, including in an already fetched queue. The player
submits the dislike before requesting more recommendations. If the service rejects
a change, the local action still applies and the player reports the sync failure.
Pressing `n` alone never sets an account dislike. My Vibe sends a skip for
Next and Dislike. Stopping, quitting, restarting the wave, going back and stream
errors do not send a skip.

For Yandex and YouTube history and Spotify and SoundCloud radio, plavno counts a listen
once per playback after 30 seconds of audio or half the track, whichever comes
first. Pausing, preloading, scrubbing and jumping ahead add no listening time.
Signed-in YouTube playback uses the player response and its playback tracking
endpoint to update history. This does not download the audio again.

In radio mode a confirmed like or dislike refreshes upcoming recommendations.
Plavno keeps the next track and its pending download. A dislike skips to that
track immediately. Rapid ratings are grouped per service, and an empty or
failed response leaves the old queue available. In mixed mode only tracks
from the rated service are replaced. Favorites and fixed playlists keep
their order.

Yandex and VK request another batch. YouTube Music reloads the personal mix
from Home, leaving explicit seeds and mood playlists alone. Spotify and
SoundCloud can use a liked track as the next radio seed before it qualifies
as a listen. Their local dislikes also trigger a new radio request.
Restarting the wave resets the radio seed. Update `plavno-spotify` together
with `plavno` to use the new radio behavior.

Spotify and SoundCloud expose [recent Spotify plays](https://developer.spotify.com/documentation/web-api/reference/get-recently-played)
and [recent SoundCloud plays](https://developers.soundcloud.com/docs/api/explorer/api.json)
for reading. Plavno uses listening time to tune radio requests. It does not submit
history entries or account dislikes to those services. Pressing `d` leaves
an existing account like intact.

For both services, `l` uses the user OAuth token in the connection profile.
The player checks the current state before toggling and caches up to 100 ratings
in RAM for five minutes. A rejected change leaves the last confirmed state intact.
After an authorization error, reconnect and restart plavno. The radio remains
available as long as playback credentials work.

## Yandex Music

Run `plavno login yandex` (`plavno login` is an alias) and paste an OAuth token
from the [token guide](https://ym.marshal.dev/token). `YANDEX_MUSIC_TOKEN` overrides
`yandex.token`. Full tracks require appropriate account access / Yandex Plus.
The player requests lossless and falls back to the best available supported
format; the TUI shows the actual quality.

Use `plavno --source yandex` for My Vibe or `plavno --source yandex --favorites`
for library shuffle. Use `Shift+F` or `--favorites-newest` to play favorites in
order, starting with the most recently added track. Yandex Music is also
available in the Sources menu and Wave Shuffle.

Plavno sends one `/play-audio` report for each qualifying Yandex listen,
including favorites, Wave Shuffle and replays from local history. This is
separate from My Vibe feedback. Check new plays in
[Yandex Music history](https://music.yandex.ru/music-history).
Plavno does not upload previous local history entries.

For connection errors, run `plavno diagnose yandex`. It checks account access,
favorites, stream resolution and a 1 KiB audio CDN download without playing
or changing your library. The report omits credentials and signed audio URLs.

Yandex stream metadata is cached for 5 minutes (up to 64 tracks per token and
quality policy) in `$XDG_CACHE_HOME/plavno/yandex-streams`, or
`~/.cache/plavno/yandex-streams`. Files use permissions 0600; they contain signed
URLs and stream keys, so keep them private. A 1-byte CDN probe checks cached links
before reuse; expired links are resolved again once. Audio buffers remain in RAM.
HTTP 429 pauses Yandex API requests according to `Retry-After`; without that
header, backoff grows from 60 seconds to 15 minutes. The pause survives restart
and concurrent player/diagnostic runs; valid cached CDN links remain usable.

## VK and SoundCloud

`plavno login vk` and `plavno login soundcloud` open installed Chrome/Chromium
with a temporary profile. Complete sign-in, including any 2FA or QR steps.
`PLAVNO_BROWSER=/absolute/path/to/browser` overrides detection. The temporary
profile is removed afterward; playback needs no running browser.
On macOS, Chrome/Chromium may be installed in `/Applications` or `~/Applications`;
`PLAVNO_BROWSER` can also point inside an app bundle, for example
`/Applications/Google Chrome.app/Contents/MacOS/Google Chrome`.
SoundCloud asks for a station seed if none was detected.

For manual setup, use your regular browser's DevTools → **Network**:

```sh
plavno login vk --manual
plavno login soundcloud --manual
```

### Manual VK session

Sign in at `vk.ru/audio` or `vk.com/audio`. Copy **Cookie** and **User-Agent**
from a request to that site. In DevTools **Console**, run
`Number(window.vk?.id || window.vk?.user_id || 0)` for your numeric user ID.
Paste this profile, using the domain you signed into:

```json
{"cookie":"COPIED_COOKIE_VALUE","user_id":123456,"site":"https://vk.ru","user_agent":"COPIED_USER_AGENT"}
```

A Netscape cookie export can replace `cookie` with
`"cookies":"/absolute/path/vk-cookies.txt"`. Include cookies for the site and
its login host (`login.vk.ru` or `login.vk.com`) to support automatic renewal
of short-lived audio tokens. Check access with `plavno diagnose vk`.

If library access fails, open **My Music**, find a `/method/audio.*` request,
copy `access_token` from its payload, and add `"token":"COPIED_ACCESS_TOKEN"`
to the profile. A copied token needs valid session cookies to renew;
otherwise repeat manual setup when it expires.

`Shift+F` (or `--favorites-newest`) plays **My Music** from newest to oldest.
`f` shuffles tracks from **My Music**, including manually added tracks;
`l` adds or removes the current track. `w` starts a new recommendation wave.

### Manual SoundCloud session

Open a track and start playback. From an `api-v2.soundcloud.com` request, copy
`client_id` from the query and, if signed in, the token after `OAuth ` in
**Authorization**:

```json
{"seed":"https://soundcloud.com/ARTIST/TRACK","client_id":"COPIED_CLIENT_ID","token":"COPIED_TOKEN"}
```

For public tracks, `seed` alone is enough; `client_id` is discovered automatically.
Token or Netscape `cookies` may be needed for account access.
[SoundCloud likes](https://developers.soundcloud.com/docs/api/guide) require a
user `token` accepted by the public API. A cookie-only profile does not enable
`l`. When the single-track metadata already contains your like state, plavno
reuses it without a separate lookup.

## Spotify and YouTube Music

For Spotify Liked Songs, request `user-library-read` and `user-library-modify`
alongside `streaming` when authorizing the application. Plavno checks
[library membership](https://developer.spotify.com/documentation/web-api/reference/check-library-contains)
in batches of up to 40 tracks and uses the Web API to
[save](https://developer.spotify.com/documentation/web-api/reference/save-library-items)
or [remove](https://developer.spotify.com/documentation/web-api/reference/remove-library-items)
the selected track. The playback helper can keep working after the Web API
token expires. Run `plavno login spotify` again with a fresh token for the same
account and restart the player to restore library access. The helper reuses a
session only with the token that created it. On the first run after upgrading
from an older helper, sign in again if the saved token has expired.

Release archives include the Spotify helper. Keep `plavno-spotify` next to the
player, or put it on PATH. `PLAVNO_SPOTIFY_HELPER` overrides discovery; otherwise
the player searches its own directory first, then PATH.

For a source checkout or Cargo installation, build it separately:

```sh
cargo build --locked --release --manifest-path adapters/spotify/Cargo.toml --target-dir target/spotify
export PLAVNO_SPOTIFY_HELPER="$PWD/target/spotify/release/plavno-spotify"
```

YouTube uses an external [yt-dlp](https://github.com/yt-dlp/yt-dlp#installation),
installed by the user. On Debian/Ubuntu, run `sudo apt install yt-dlp`; on macOS,
run `brew install yt-dlp`. On Windows, put `yt-dlp.exe` on PATH. yt-dlp is optional
for other sources and is not included in release archives or installed by the
Homebrew formula. `PLAVNO_YT_DLP` overrides its executable path.

On Linux with [uv](https://docs.astral.sh/uv/), you can install or reinstall
`yt-dlp` and `yt-dlp-ejs` together in the same environment:

```sh
uv tool install --reinstall --python 3.14 yt-dlp --with yt-dlp-ejs
```

Run `command -v yt-dlp` to check which executable plavno will find. If another
installation takes precedence, set `export PLAVNO_YT_DLP="$(uv tool dir --bin)/yt-dlp"`.

For full YouTube support, install a supported JavaScript runtime: **Node.js 22+**
or **Deno 2.3+**, available on PATH. plavno passes `--js-runtimes node`, retaining
yt-dlp's default Deno support. Older yt-dlp versions that reject this optional flag
are retried locally without it; this happens before any service request, once per
backend instance. Challenge failures do not trigger repeated metadata requests.

You also need a matching **yt-dlp-ejs** installation. Official yt-dlp executables
bundle it; distribution packages may provide it separately. Follow the
[yt-dlp EJS instructions](https://github.com/yt-dlp/yt-dlp/wiki/EJS) for your
installation method. If JavaScript challenge solving fails, `--list-formats` can
still exit successfully while listing only images; that does not confirm that
audio is available. plavno reports the missing solver requirement explicitly.

For YouTube Music, run `plavno login ytmusic` and paste the full Netscape HTTP
Cookie File into the hidden prompt. Keep the tabs and line breaks. Press **Ctrl+D**
to save after pasting. **Enter** adds a line break and **Ctrl+C** cancels.
You can also redirect the export from a POSIX shell:

```sh
plavno login ytmusic < youtube-cookies.txt
```

Plavno checks the export locally and saves only YouTube cookies in a private file
beside `ytmusic.json`. Account access is checked during playback. A new import
replaces the profile and removes the previous Plavno-managed export. Files you
referenced by path remain untouched. Keep the original export private.

For Spotify or custom YouTube settings, run `plavno login spotify` or
`plavno login ytmusic` and paste a JSON profile:

| Service | Profile example | Requirements |
|---|---|---|
| Spotify | `{"token":"ACCESS_TOKEN","client_id":"OAUTH_CLIENT_ID"}` | Premium; OAuth token with `streaming` scope. Pass `--seed spotify:track:TRACK_ID` when starting playback, or add `seed` to the profile. Reusable credentials are saved privately. |
| YouTube Music | `{"cookies":"/absolute/path/youtube-cookies.txt"}` | Private Netscape cookies for personal mixes. Saved seeds (`{"seed":"VIDEO_ID_OR_URL"}`) and playlists (`{"playlist":"PLAYLIST_ID"}`) are also supported. Cookies are passed through a temporary private copy; the original file is preserved. Legacy `headers` profiles with a Cookie header remain supported. |

To start public YouTube Music radio without creating a connection profile:

```sh
plavno --source ytmusic --seed VIDEO_ID_OR_URL
```

`--seed` also works with `--source soundcloud` (a track URL) and `--source spotify`
(a `spotify:track:` URI). It takes priority over the saved seed or mix, reuses
saved authentication, and lasts for the current process, including wave restarts
and source switching. The connection profile is not changed. SoundCloud and
YouTube Music can use a public seed without login; Spotify requires saved
credentials and Premium. Select one of these sources explicitly; `--seed`
cannot be combined with `--source mixed`, `--favorites`, `--favorites-newest`, or `--file`.
Rebuild the Spotify helper when updating a source installation.

With cookies alone, plavno looks for Supermix on YouTube Music Home. When the
card is available, plavno requests its queue by playlist ID, keeps the first song
and follows YouTube Music's continuation tokens. Press `w` to request a fresh
queue. This does not guarantee different songs. Audio still requires yt-dlp.

If Home has no Supermix or the queue is empty, plavno uses the same Home response
to choose a starting song for the personal `RDMM` mix, preferring a music radio
endpoint. If needed, it checks one page of Liked Music. When a Supermix queue
runs out, `RDMM` starts from its last track. Queue state stays in RAM and never
changes the profile. Sign-in failures and rate limits stop the request.
An empty music account needs recommendations or liked songs on music.youtube.com,
or an explicit seed or playlist. A rejected session is reported as a sign-in
error rather than an empty recommendation feed.

With signed-in cookies and no `--seed` override, press `g` to select Flow just as
on Yandex Music: Calm uses YouTube Music's Chill category, Energetic uses Energize,
and Work uses Focus. These modes shuffle category playlists and read their tracks
in bounded batches, without requiring a starting song or switching to unfiltered
track radio. Focus does not guarantee instrumental music. Balanced restores the
usual personal mix or configured seed/playlist. Favorites playback is unaffected.
Category parameters are discovered from YouTube Music rather than hardcoded;
the catalog and selected categories' playlist IDs stay in RAM for up to 30 minutes,
scoped to the account. Restarts of a wave reuse that catalog; HTTP 429 cooldowns
still survive application restarts. Missing categories are reported explicitly.

Plavno uses yt-dlp to resolve audio URLs for playback and adjacent tracks.
For a Python entry point such as the Linux uv installation above, plavno
reuses a single Python process and yt-dlp instance within the YouTube session.
It stops after ten minutes of inactivity or when the session closes. Standalone
executables, wrappers and incompatible Python installations use the regular CLI.
Flat playlist requests still use the CLI. Plavno never retries a dispatched
worker request through the CLI. Signed audio URLs stay in RAM.

Press `n` while a YouTube track loads to skip it if another track is queued.
Plavno cancels the obsolete lookup. Press `p` to return to a cached previous
track while keeping the pending track as its adjacent preload.

To diagnose slow skips, run `PLAVNO_TIMINGS=1 plavno --source ytmusic`, press
`n`, then quit with `q`. The last 64 playback events appear on stderr after
exit. Times are milliseconds since the first event. Each load has a local
sequence number. A prefetch hit means the decoder was ready at the switch.
The output timestamp marks handoff to the player, before device latency.

Before downloading, plavno honors yt-dlp's `available_at` timestamp for the selected
audio format. Some YouTube streams reject early downloads with HTTP 403; waiting
does not require another metadata request or a CDN probe. A wait longer than two
minutes is reported as unavailable instead of keeping playback pending.
HTTP 429 pauses further metadata and rating requests, with a private account-scoped cooldown
that survives restarts. Update yt-dlp if YouTube changes break extraction.

With signed-in YouTube cookies, `l` reads and toggles the track's like in your
account, including while playing `mixed`. Pressing `d` replaces any like with a
dislike. Pressing `u` checks the current rating and clears a confirmed dislike.
It leaves a newer like intact and does not restore a previous like. If YouTube
returns an ambiguous rating, only the local block is removed. Public radio
without cookies has no account ratings. If the export lacks `SAPISID` or `__Secure-3PAPISID`, or YouTube rejects the
session, refresh the export. For multiple Google accounts, the optional profile
field `"auth_user":"1"` selects the account index; the default is `"0"`. Legacy
browser headers retain their `X-Goog-AuthUser` selection.

Press `Shift+F`, or run `plavno --source ytmusic --favorites-newest`, to play
Liked Music in its library order, newest additions first.
Press `f`, or run `plavno --source ytmusic --favorites`, to shuffle YouTube Music's
**Liked Music** (`LM`). This does not load YouTube's general Liked videos (`LL`).
Music videos in Liked Music are included; podcast episodes and unavailable entries
are skipped. The player loads paginated metadata into RAM, with a limit of
100,000 tracks. Shuffle mode randomizes the whole collection. Audio still loads
only for playback and adjacent preloading. Each new pass refreshes the collection; `f` restarts
shuffle, `Shift+F` restarts from the newest addition, and `w` returns to radio.
A single selected service is required for favorites playback. Like states are
cached in RAM, and changes appear only after YouTube accepts the request. No likes requests are retried automatically.

Plavno requests audio in bounded HTTP ranges and caches the original compressed
bytes in RAM. For mono and stereo Opus in WebM, Symphonia reads the container
and libopus decodes the audio directly to PCM. Playback starts without fetching
the seek index at the end of the file. Other formats that need conversion
use ffmpeg on PATH or the executable selected by `PLAVNO_FFMPEG`.
If a YouTube CDN connection fails before audio arrives, plavno tries up to two
backup hosts advertised in the same stream URL, without probes or extra metadata
requests. HTTP errors, including 403 and 429, do not trigger this fallback.

## Diagnostics

`plavno sources` lists the streaming services and local directory source
with their connection status. `plavno diagnose vk` checks response
structure and library authentication without printing session values.
For expired sessions, repeat browser login or manual import.

Optional read-only checks using your configured VK account:

```sh
cargo test live_session_restarts_without_repeating_the_previous_wave -- --ignored --nocapture
cargo test live_session_reads_my_music_shuffle -- --ignored --nocapture
```

For HTTP/HLS transport checks with ffmpeg: `cargo test --test native_stream -- --ignored`.
