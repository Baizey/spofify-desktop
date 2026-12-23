# Spofify Desktop

Spofify Desktop plays music from a running, self-hosted Spofify Server. Ask whoever hosts it for a server address this computer can reach and a Spofify account, not a Spotify login.

## Install

The prebuilt release is for **Linux x86-64**. The installer is built and smoke-tested on Ubuntu 24.04 (glibc 2.39 baseline). Use a Wayland or X11 desktop with ALSA, fontconfig, and working audio.

1. Download `spofify-desktop-VERSION-linux-x86_64.tar.gz` from [GitHub Releases](https://github.com/Baizey/spofify-desktop/releases). The asset named `spofify-desktop-linux-x86_64` is the bare executable used by the updater, not the installer.
2. Extract the archive and run `bash install.sh` inside the extracted folder. It installs for your user; no root access or Rust is needed.
3. Open **Spofify** from your app menu.

While online, release installs check for updates even before sign-in. The app checks the new executable against GitHub's SHA-256 checksum and installs it in the background. When an update is ready, quit and reopen Spofify. To update manually, close the app and run the installer from a newer release. See [Desktop releases](docs/desktop-release.md) for what the updater trusts.

## Sign in

Enter the **Server address**, such as `https://music.example.com`, and sign in with your Spofify username and password. Include the scheme and any non-default port, but no path. Prefer HTTPS with a publicly trusted certificate; HTTP sends credentials unencrypted.

Online playback and search require a working [playback sync v3](docs/shared-state.md) connection. If you use a reverse proxy, it must preserve the configured Host and pass WebSocket upgrades. Online search also needs a configured Typesense index on the server.

**Keep me signed in** stores a session in an unlocked Linux keyring that supports Secret Service, not your password. Enable it while online if you want to reopen the app offline later.

## Listen

- Use **Search** to browse the top result or filter by Tracks, Albums or Artists. On an artist page, **Your plays** shows personal play counts and **Discography** opens individual releases.
- Pick up from **History** or create and edit manual and rule-based playlists.
- In a playlist, **Find in playlist** filters its songs. **Add songs** opens Search with the playlist selected. Use **Playlist actions** to edit the playlist or change its order.
- Reorder the queue, control playback on another connected device signed in to the same account, or transfer playback with **Playback devices**. Desktop supports Linux media keys and optional crossfade for local playback.
- Select the mini-player's artwork or player icon to open **Now playing** for waveforms and lyrics, including synced lyrics where available.

[See the album and queue view](docs/images/native-album.png).

## Listen offline

Click the weekly graph to open recent plays, or click **History** to switch between the graph and **Recent**, **Top**, **Year** and **Month**. The graph counts every play on your account, including repeats, for today and the previous six days in your time zone. **Recent** shows the latest play of each of the 100 most recently played tracks. A dash means no count is available.

Click a sidebar playlist to open it. Double-click to play it. Use **+** to create a manual playlist, rules playlist or folder. Right-click a name or press **Shift+F10** for actions.

Use **Saved**, **Rules** or the magnifier to filter playlists. As in Search, select the active filter again to clear it. Sort by **Name**, **Recently played** or **Custom order**. This computer remembers the sort and expanded folders for each account. Folders and custom order sync across devices. Offline you can still browse, filter and sort.

While connected, choose **Custom order** and clear all filters to rearrange. Drag a row between others, onto a folder, or onto **Playlists** to return to the top level. With the keyboard, press **Space**, choose a position with **↑** or **↓**, then press **Enter** to place or **Esc** to cancel. **+ → Undo sidebar change** reverses the last confirmed edit. Dissolving a folder keeps its contents.

While connected, choose **Save offline** on tracks, albums, artists, or playlists. Downloads continue while you browse. For albums, artists and playlists, the save button stays selected while you want a copy. A check means a copy is saved; a clock, percentage or alert shows a waiting, active or interrupted download. Temporary interruptions resume automatically while online. Open **Settings → Saved offline** to see saved music and pending downloads. Removing a collection leaves it playable for 10 minutes. Choose **Undo** to keep it, even offline. Streaming alone doesn't save a track.

Choose **Settings → Saved offline → Work offline** to search and play downloaded music without connecting to the server. To reopen offline later, make sure **Keep me signed in** succeeds while online, finish your downloads, and switch to **Work offline** before quitting. The keyring must be unlocked when you reopen Spofify. Downloads stay on this computer and are tied to your account and server address. Lyrics are available offline only when included in the download. When you reconnect, listens with more than 30 seconds of playback sync to your account history. Each repeat counts, on the day you listened.

If the connection drops, Spofify keeps trying to reconnect in the background. **Work offline** stops those attempts. Choose **Go online** to leave manual offline mode and allow automatic reconnection again.

## MCP tokens

Open **Settings → Account → MCP tokens** to create a token. Choose its permissions and lifetime. **Copy configuration** copies an MCP JSON entry with the server’s `/mcp` URL and the actual bearer token. Treat the configuration as a password. For clients with separate fields, use **Copy endpoint** and **Copy token**.

After you leave the creation screen, **Copy template** uses `<token>` instead. Expand a token to check when it was created or last used, or to revoke it. Signing out does not revoke tokens.

## Build and test

On Linux, use stable Rust with `rustfmt` (see the minimum version in [`Cargo.toml`](Cargo.toml)), a native toolchain, `pkg-config`, and ALSA and fontconfig development headers. On Ubuntu or Debian, install `build-essential`, `pkg-config`, `libasound2-dev`, and `libfontconfig1-dev`.

From the checkout:

```sh
cargo fmt --all -- --check
cargo test --locked
cargo run --locked
```

To add a launcher from source, run `make build` and `make install PREFIX="$HOME/.local"`. Keep `$HOME/.local/bin` on your desktop session's `PATH`. This install doesn't use the release updater.

See the [desktop implementation and test notes](docs/native-listener.md) and the [HTTP and desktop UI checks](scripts/acceptance/README.md).

The bundled [JetBrains Mono font](assets/JetBrainsMono-OFL.txt) is distributed under the SIL Open Font License.
