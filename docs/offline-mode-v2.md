# Offline Mode v2

**Applies to:** Spofify Desktop and Mobile. Desktop, Mobile and Go upgrade in lockstep and use only the current protocols. The Go download routes are versioned `/api/me/offline/v1`; this label specifies the current download API, not a legacy client mode.

Offline Mode v2 replaces the previous client offline mode. Clients do not import v1 offline state or fall back to its behavior. The clients may use different storage and networking implementations.

## 1. Connectivity and mode

| State | Local behavior | Network behavior |
| --- | --- | --- |
| Online | Render saved data first; prefer valid downloaded audio. | Stream when needed. Refresh missing or stale data in the background. |
| Automatically offline | Browse saved data and play downloads. | Recover automatically when the service is reachable. Use bounded retries with backoff; screen navigation must not restart retry loops. |
| Manual Offline Mode | Browse saved data and play downloads, even when connected. | No application network traffic: no streaming, download transfers, artwork fetches, session validation, refresh, or sync. |

- Manual Offline Mode is an explicit user preference that survives app restarts. Read it before starting network work. Connectivity or service failures must never set it. Turning it off allows recovery; it does not imply that the service is reachable.
- Entering manual mode cancels in-flight network work, closes active server connections, and prevents cancelled results from publishing. Local playback is not interrupted. Incomplete downloads do not become available offline.
- Treat device connectivity as a hint. A connected device can still be unable to reach the service. A single failed track, missing resource, or endpoint error must not by itself mark the entire service offline. Local browsing must not depend on determining reachability first.
- On recovery, restart eligible online work and refresh stale data. Do not interrupt local playback, auto-resume a track paused by connection loss, or replay offline commands to a shared player.

## 2. Playlist and Recently Played caches

**Read from disk first. Refresh only when needed.** These caches exist for normal online use as well as offline browsing. Cached screens must not wait on session validation or a data fetch before rendering.

### Stored data

- **Playlists:** Persist the playlist list and successfully fetched playlist details, including track order, duplicate occurrences, and metadata needed to render rows. A successful account playlist snapshot is complete, including at the 100-playlist account quota. Remove omitted playlists and their saved browse details; cached data alone never authorizes edits. Persist enough metadata for any playlist with downloaded tracks to open offline, even when only some tracks are downloaded. This does not require prefetching the track list of every playlist.
- **Recent:** Persist the last known history. Overlay pending plays immediately, showing the latest occurrence of each of the 100 most recent distinct exact track IDs. Older local-only rows without measured progress are never uploaded. Unmatched legacy rows remain available offline but do not override the account’s online results. The display limit is not an upload limit.
- **Artwork:** Online and offline, prefer a track’s bundled cover. Browsing validates the scoped trailer without reading the audio; playback still verifies the recording and uses its exact descriptor. A release can use a downloaded member’s artwork only when the album ID matches. Never substitute a cover for an artist portrait.
- Cache validated HTTP images separately by origin, account, media kind and exact ID for up to 30 days under a shared 128 MiB budget. A cached album image takes precedence over a member cover. Cache eviction never removes downloads. Removing audio retires its embedded cover, not an independently cached catalog image. An offline miss uses the ordinary placeholder.
- Store caches durably and scope them to the active account. Missing artwork must not block a view. Cached metadata is not evidence that audio is available offline. A cached playlist name without saved details is **not saved on this device**, not an empty playlist.

### Play receipts

After **more than 30,000 milliseconds** of observed playback for one visit, freeze its qualification time and measured progress. Ignore seek offsets, restored positions, pauses, buffering and catalog durations. A private queue uses its occurrence UUID and `origin: "offline"`. A detached shared visit uses `origin: "online"` and the server event ID `v3:` plus lowercase SHA-256 of `sessionId`, one zero byte, and `occurrence` (UTF-8). Keep measured progress across detachment and reattachment of the same visit. Fully connected visits remain the server's responsibility.

Desktop stores one immutable, account- and origin-scoped file per qualifying play under `spofify-personal-v2`, independently of the projection cache. On startup, reconnect and new plays, an online grant drains the outbox oldest first. Send only `eventId`, `trackId`, `origin`, `occurredAtMs`, `elapsedMs` and `progressedMs` to `POST /api/me/offline/v1/play-receipts` with the session cookie and CSRF token. Both durations use measured playback milliseconds. Transient failures use bounded backoff; a lost response retries the same payload. Never retimestamp a clock rejection or change an ID after conflict. Manual offline mode cancels uploads, and a retired grant cannot acknowledge another account's plays.

A matching HTTP 200 ACK (`eventId`, `receivedAtMs`, `duplicate`) retires the pending play and its overlay even if the server window does not contain it. An exact socket or REST match durably marks the pending file as confirmed. It still needs an ACK, but must not reappear after a clear or an offline restart. Every ACK and every accepted `change.recent`, including `{}`, invalidates the account history readers. An empty edit is not a clear. Go counts repeats in rankings and weekly totals; clients never add pending counts on top of those results.

### Refresh and writes

- Read saved data at startup. When network access is available, check freshness on startup, foregrounding, reconnection, and relevant screen entry. Refresh missing or stale data in the background. Start with a **five-minute freshness window**, measured from the last successful refresh of each resource. Keep the window configurable and testable.
- Reopening a screen within that window does not refetch it. Share concurrent requests for the same account and resource. An existing explicit refresh gesture can bypass freshness, but cannot bypass offline mode. Do not add retry controls for transient failures.
- Apply confirmed online changes to the corresponding cache immediately. A complete successful refresh may replace its snapshot. A failed, cancelled, incomplete, or superseded refresh must not erase a valid snapshot or roll back a newer confirmed edit. Do not advance the freshness timestamp on failure.
- Retain stale snapshots for offline use. Disable server-only edits offline; do not claim success or silently queue mutations. Local download removal and local playback remain available.

## 3. Downloads and playback

- A track is **Downloaded** only once its audio has been fully written, verified against the download contract, and durably recorded as playable by the client. Publish completion only after the file can be opened for playback. Partial transfers and temporary streaming buffers do not count. Downloads survive normal restarts and ordinary metadata or streaming-cache eviction.
- Prefer a valid download whenever playback belongs to the local client, even online. If the file is missing or unreadable, correct the recorded availability. A saved index entry alone does not make a track playable.
- When streaming stops because the service is lost or manual mode is enabled, continue at the current position from a valid local copy if possible. Otherwise, drain the existing buffer of that occurrence without fetching more audio. Readmit the source for each new occurrence, including Repeat One. Pause with a brief reason if the track cannot continue.
- When the user explicitly selects an unavailable track, show why it cannot play. Do not substitute a different track. During automatic queue advance, skip unavailable entries in queue order and stop if none can play. Repeat must not spin through an unavailable queue indefinitely.
- Keep Downloads easy to reach. Indicate unavailable tracks in saved views without obscuring their metadata.

### Desktop track extras

`GET /api/library/tracks/{id}/lyrics` returns `offlineTransferAllowed: true` for usable `plain` or `timed` lyrics and `false` for every other state. Desktop validates this flag but does not cache the GET response. Only lyrics included in a verified download bundle with explicit transfer permission are saved.

New explicit track, album, artist and playlist saves request the pinned v1 track bundle. A missing route or incompatible representation can fall back to the existing media descriptor; a typed `MEDIA_UNAVAILABLE` denial cannot. Missing, invalid or oversized optional details do not decide whether verified audio is playable. The dock uses retained art and waveform for the verified local decoder run. Now Playing also shows plain or timed lyrics only when the server granted transfer for that recording. Timed highlighting and waveform use decoder duration, not catalog fallback timing. Offline lyrics are read-only; ordinary transport and shared lyric seek authority are unchanged. Browse art is unchanged.

When a collection reuses verified audio, Desktop can refresh artist and album links in a separate, optional metadata file. The file is scoped to the account, track and recording digest. Missing or invalid updates fall back to the original header. These links never authorize playback or change audio, artwork, waveform or lyrics.

The scoped audio file retains the recording and its original extras together. `SPOFDL02` uses the same bounded header followed by exactly the original audio extent and a bounded supplemental trailer. The decoder and digest are limited to the audio extent. The trailer is read on demand for the matching verified descriptor, and binds the scoped track and recording SHA-256. Missing, truncated, oversized or corrupt trailers behave as no extras; removing the audio also removes the trailer. The display watches the exact saved inode: removal or replacement clears the extras even if the decoder can finish playing the unlinked file. The client still reads original `SPOFDL01` records, which have no extras. Current and older Desktop binaries must not share a writable Downloads root: an older binary cannot read `SPOFDL02` and can fail a Downloads listing if the root contains one. Desktop does not rewrite these files. The server can allow a waveform for online display while omitting it from a new download. During shared online playback, Desktop can display it if the waveform stays stable across a media check and the signed-in account, track, recording SHA-256, byte length and decoder timing agree. Desktop keeps those [waveform levels](native-listener.md#seekbar-waveform) in memory for the same verified file, including pause and resume. Private queues and offline playback only use retained details. To obtain new details for offline use, remove and save the download again.

## 4. Account isolation

- A returning user with an eligible saved session can cold-start offline and access that account's local content without waiting for a network check. The manual offline preference alone does not establish an identity.
- Connection failure is not sign-out. Explicit sign-out, account switching, or confirmed session revocation must remove access to the previous session's local content. Late responses or workers from a retired session must not publish data, write it into the active account's cache, or grant playback access.

## 5. Acceptance tests

Run on both clients. Use an injectable clock, controlled responses, and network request counts where applicable. Cover the relaunch path on a running client as well as in automated tests.

For the Desktop track-content trajectory, build the trusted Go `./cmd/offline-fixture` with `-ldflags "-X main.sourceRevision=<full Go commit>"` and build Desktop with `cargo test --locked --bin spofify-desktop --no-run`. Run `python3 scripts/acceptance/offline_track_content.py --fixture-binary <Go binary> --fixture-revision <full Go commit> --desktop-test-binary <Cargo test executable>`. Run both processes in the same worker and set `TMPDIR` to a private fixture directory on tmpfs if the default filesystem does not support SQLite or atomic publication. The runner creates a private profile and disposable accounts, enables bundle lyrics for the synthetic fixture, and starts server and client on worker-local loopback. It compares the authenticated lyrics GET with the bundle for plain and timed tracks and checks `not_found` after replacing the recording.

| Scenario | Expected result |
| --- | --- |
| Download some tracks from a playlist, quit, disconnect, and relaunch | The saved playlist and Recently Played open without a network wait. Downloads play; the other tracks are marked unavailable. A cached playlist with no saved track list does not appear empty. |
| Open and reopen the saved screens online with delayed responses | Saved data renders immediately. Fresh resources are not fetched again; stale resources each get one background refresh. Overlapping consumers share it. A failed or partial refresh leaves the old data and timestamp intact. |
| Confirm a playlist edit while an older refresh is in flight | The confirmed edit appears immediately and the older response cannot undo it. |
| Enter manual Offline Mode while connected with network work in flight, then relaunch | Existing connections and transfers stop; no new network requests occur, including at startup. The setting persists. Turning it off permits recovery. |
| Leave the device connected, but make the service unreachable at startup and during use | Local browsing and playback work. The manual preference does not change. The client recovers without a restart when the service returns. |
| Lose connection mid-track; then advance through a mixed queue | A local copy or existing current-track buffer is used when available; otherwise playback pauses. Automatic advance skips unavailable tracks; direct selection does not substitute. An all-unavailable repeating queue stops. |
| Interrupt a download, or delete a completed audio file | A partial file never becomes Downloaded. A missing or unreadable file does not remain eligible for local playback. |
| Play a download twice offline, quit, then reconnect and refresh history | Both plays upload with their original times. Recent shows one track; weekly and ranked counts include both plays. A lost ACK and retry do not add another play. |
| Sign out or switch accounts with a refresh in flight | No cached views or downloads leak across accounts, even when an old request completes late. |
