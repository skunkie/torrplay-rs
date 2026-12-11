<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

<!-- include: getting-started.md -->

## Connect to a remote server {#remote-server}

In the local window, choose **File → Connect to Server…**. In the remote
window, open **File** to see the server address, reconnect, or open the
server in your browser. Choose **Help** on either menu bar to open the
offline guide. You can open a remote server while the service on this computer
is stopped. From the installed program directory, you can also connect
in PowerShell.

    .\torrplay-client.exe --server https://torrplay.example

Enter an HTTPS address such as `https://torrplay.example`. To connect over
HTTP, enter a private IP address, select **Allow unencrypted connection**
if prompted, then click **Connect**. You can also pass
`--allow-lan-http` with a private HTTP address in `--server`. TorrPlay
remembers approval for that address and port. Use **Forget HTTP approval**
in the dialog to revoke it.

If TorrPlayer is installed, open a video on the remote server, choose
**TorrPlayer** from **Choose player**, then select **Play** or **Resume**.
TorrPlayer uses the profile and sign-in already active in the remote
window. It resumes from that profile's saved position and saves progress
to the same server.

<!-- include: remote-server-safety.md -->

## Choose a player {#player-choice}

Select **TorrPlayer** under **TorrPlay Client** in Custom Setup to install
it for local and remote playback.

In the client connected to the service on this computer, go to **Settings →
Playback and cache** and select **Choose application**. Select the player's
`.exe` file. The player must be able to open M3U playlists. You can then
select it under **Default player**.

<!-- include: torrplayer-buffer.md -->

## Service administration {#service-administration}

The installer registers the `torrplay` service. Use an elevated PowerShell
session to check its status or restart it after a settings change:

    Get-Service torrplay
    Restart-Service torrplay

The service account is `NT SERVICE\torrplay`. The default data directory
is `%ProgramData%\TorrPlay`. The `logs` subdirectory holds JSON Lines log
files.
If setup cannot validate the download directory, check event 1001 from
TorrPlay in the Windows Application log for the path and reason.

## Startup settings {#startup-settings}

Edit `%ProgramData%\TorrPlay\torrplay.env` as an administrator. Write one
`NAME=value` per line. Quote values containing spaces. Lines beginning
with `#` are comments. For values absent from the file the service uses
its process environment. Startup options for the service take precedence
over individual settings. Each `--allowed-host` adds a name to the
selected list.

<!-- include: settings-allowed-hosts.md -->

<span id="download-directory">**TORRPLAY_DOWNLOAD_DIR**</span>
:   The directory for torrents in disk storage. The default is
    `downloads` under the service data directory. For a custom directory,
    grant `NT SERVICE\torrplay` **Modify** permission on the directory
    so that subdirectories and files inherit it. The service needs to create,
    rename, and delete files there.

<!-- include: download-directory.md -->

<!-- include: settings-listen.md -->

<span id="log-format">**TORRPLAY_LOG_FORMAT**</span>
:   The format for standard error, **text** or **json**. The service
    defaults to **json**. The files in `logs/` always use JSON Lines.

## CLI commands {#commands}

Run `.\torrplay.exe --help` from the installed program directory for the
complete CLI usage. Before changing the password or creating or restoring
a backup, stop the service from an elevated PowerShell session. Pass
`--data-dir` to each command so it uses the service's database. If the
service was configured with a custom `--data-dir`, assign that path to
`$data` instead.

    Stop-Service torrplay
    $data = Join-Path $env:ProgramData 'TorrPlay'

To set the password with a masked prompt in PowerShell 7.2 or later:

    Read-Host -MaskInput 'New TorrPlay password' |
      .\torrplay.exe password set --data-dir $data

To remove the password:

    .\torrplay.exe password remove --data-dir $data

To create a backup in your user profile, choose an unused file name.
TorrPlay refuses to overwrite an existing backup. Keep the archive
private. Tracker URLs in saved settings and torrent sources can contain
passwords or access tokens.

    $backup = Join-Path $env:USERPROFILE 'torrplay-backup.zip'
    .\torrplay.exe backup create --output $backup --data-dir $data

When the service starts after a restore, it deletes downloaded data for
torrents the restored library does not keep in disk storage. The backup
archive contains no downloaded media. To restore, substitute the archive's
path for `C:\Backups\torrplay.zip`:

    .\torrplay.exe backup restore 'C:\Backups\torrplay.zip' --data-dir $data

Restart the service after the operation succeeds:

    Start-Service torrplay

<!-- include: service-command-windows.md -->

<!-- include: cli-commands.md -->

<!-- include: cli-mcp-environment.md -->

## Command-line options {#options}

<!-- include: cli-options-portable.md -->

<!-- include: client-usage.md -->

## Troubleshoot the optional client {#troubleshooting}

Open **TorrPlay Service Help** from Start to use the viewer offline,
even while the service is stopped. If the viewer cannot start, open
`help\index.html` in the installation folder.

If the WebView2 Runtime is missing or damaged, use a computer with
internet access to download the **Evergreen Standalone Installer** from
Microsoft's WebView2 Runtime download page
(`developer.microsoft.com/en-us/microsoft-edge/webview2/`). Choose the
version for your Windows device (**x64** or **ARM64**), copy the installer
to that device, and run it as an administrator.

If you installed TorrPlay Client, open it from Start. Choose **Help** on the
menu bar to open this guide. In the local window, you can also press **F1**.
The client checks
that the listener at the selected address and port belongs to the running
TorrPlay service process. If it cannot connect, check the service status
and the address in `%ProgramData%\TorrPlay\torrplay.env` or the file
selected by `TORRPLAY_SETTINGS_FILE`. Run `sc.exe qc torrplay` and inspect
`BINARY_PATH_NAME` for a `--listen` override. Check the client log at
`%LOCALAPPDATA%\org.torrplay.client\logs\client.log` before relaunching
the client, which starts the log afresh.
