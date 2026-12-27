<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

## Add and play a torrent {#getting-started}

Select **Add**, then paste a magnet link or choose a `.torrent` file.
Choose **Play** to open the first video and keep the torrent temporarily.
**Add to library** saves it so you can find it later. You can select a file
or episode once the file list is available. A magnet link may take time
to receive its file list from peers.

![Torrent preview with the file list, Play and Add to library buttons, and storage options.](add.webp){#help-shot-add}

To save a temporary torrent, open it from **Temporary torrents** on
**Home**. In the torrent's **Download** panel, select **Add to library**.
Saved torrents appear in the **Library**.

![Download panel with Add to library below the download status.](save.webp){#help-shot-save}

### Temporary-torrent grace period {#temporary-torrent-grace}

A temporary torrent with a file list and no errors goes **In grace** after
10 minutes without playback by default. The timer starts when you add
the torrent and restarts when playback stops or a preload starts.
When the timer expires, TorrPlay pauses the torrent and clears its cached
pieces. The same playback link stays usable for up to
another 30 minutes by default, and TorrPlay downloads pieces again as
needed. If the torrent stays in grace until the period ends, TorrPlay
removes it.

If you paused the torrent yourself, select **Resume** in its **Download**
panel before reopening the playback link.

To change these times, open **Settings → Playback and cache → Torrents
outside the library** and adjust **Idle timeout** and **Grace period**.
Set **Grace period** to zero to remove temporary torrents as soon as
their idle time runs out.

## Playback {#playback}

Use **Up next** on **Home** to resume a video or find the next episode.
Switch profiles to keep playback positions separate. When the built-in
player shows a countdown to the next episode, choose **Play now** to skip
the countdown.

In the built-in player, open **Audio** to choose another audio track or
**Subtitles** to choose a subtitle track. Select **Off** to turn subtitles
off. These controls appear when the video has tracks to choose from.

![Audio menu open above the player's Audio and Subtitles buttons.](audio.webp){#help-shot-audio}

### Playback preloading {#playback-preloading}

When you start or resume a video, **Preloading** shows the progress of
downloading the pieces needed to start playback. If the preload is queued,
you’ll see **Waiting for other preloads**. The player opens automatically
when preloading finishes. Choose **Play now** to open the player without
waiting for the preload. Playback may still buffer while it waits for data.

## Storage {#storage}

Choose **In memory** for streaming with a shared piece cache. TorrPlay
can download pieces again when it needs them. Choose **On disk** to keep
downloaded files between runs. You can change a saved torrent's storage
in its **Download** panel. Before deleting a disk torrent or moving it to
memory, copy out any downloaded files you want to keep.

Use **Settings → Playback and cache** to change how much memory TorrPlay
allows for pieces and to enable background downloads for disk torrents.
Playback pauses background downloads.

For saved torrents in memory, the idle timer starts when all preloads
have ended and TorrPlay has released the last reader. A reader kept open
between player requests still counts as active for this timer.

After 30 minutes of inactivity, TorrPlay disconnects from peers and frees
cached pieces. The torrent stays in your library and reconnects when you
play or preload it. Under **Torrents in the library**, set **Idle timeout**
in minutes (default 30). Enter 0 to disable automatic unloading. After a
restart, TorrPlay waits for playback or a preload if it has saved the file
list. If the file list is missing, TorrPlay resumes retrieving it unless
the torrent is paused.

## Watch on another device {#other-devices}

If your server runs on Android, connect it to Wi-Fi or Ethernet. In the
Android app, open **Settings → Network and DLNA**, turn on **Allow access
from other devices** and confirm the address. Keep the foreground service
on. For DLNA, choose a private IPv4 address.

To open TorrPlay in a browser on another device, use the server's network
address and port. An address such as `127.0.0.1` only works on the server
computer.

Android servers do not support Stremio, even in a browser.
On other servers, in **Settings → Stremio**, choose an address other devices can reach, if
offered. Copy the add-on link and paste it into Stremio's add-ons page.
If TorrPlay has a password, create a link and copy it when it appears.
You can revoke that link later in the same settings section.

![Stremio address selector above the add-on link and Copy button.](stremio.webp){#help-shot-stremio}

In **Settings → Network and DLNA**, turn on **Share with TVs over DLNA**,
confirm with **Enable DLNA**, then select **Save**. Open the TV's media
browser and select TorrPlay by its network name.

Anyone on the local network can browse and play media without a password,
see recently viewed files and resume positions, and update the shared device
history by playing files.

## Playback and connection problems {#common-problems}

- If a magnet link is still waiting for files, check whether its torrent has
  peers. If playback stalls, check the **Download** panel for incoming data.
- To add tracker URLs, open **Settings → Network and DLNA → Peers** and
  use **Additional trackers**. TorrPlay uses them once verified metadata
  identifies a torrent as public. Until a magnet has metadata, TorrPlay
  looks for peers through the trackers in the link and through DHT if enabled.
- If the video is silent, check player volume and try another track under
  **Audio**, if available.
- If a TV cannot find TorrPlay, check that the server is running, that DLNA
  is enabled, and that both devices are on the same local network. Check
  discovery status in **Network and DLNA**. If discovery failed, resolve
  the reported problem. On desktop, TorrPlay retries automatically.
  For a server running on Android, select **Try again**.
- To save your library, profiles, progress, and settings, use **Settings →
  Backup**. The archive excludes downloaded media and the password.
  Keep the archive private. Tracker URLs can contain passwords or access tokens.
  Restoring replaces the library. TorrPlay may delete downloaded files for
  torrents the restored library does not keep in disk storage.
