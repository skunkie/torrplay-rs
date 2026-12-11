<!--
SPDX-FileCopyrightText: 2026 TorrPlay

SPDX-License-Identifier: MIT
-->

To add an address to **Saved servers**, choose **New server**, enter the
address and an optional display name, then choose **Save server**. Select
a saved server to load its details. You can edit and save it or choose
**Remove saved server**.

When the dialog opens, TorrPlay fills in the address of the last server
you connected to. That server appears first in the list, as **Last
connected** if you haven't saved it. Click **Connect** to open it.

If the connection fails, choose **Retry** or **Close and edit address**.
The latter closes the failed window and opens **Connect to Server…**
without changing the last successful connection.

Anyone who can intercept HTTP traffic can read or modify it. If a link or
download is blocked in the remote window, choose **Open in browser** and
repeat the action there. The browser may ask you to sign in again.

If you use a reverse proxy for HTTPS, serve TorrPlay at the origin root
and add the hostname the proxy sends to `TORRPLAY_ALLOWED_HOSTS`. Set a
TorrPlay password before exposing a proxy that connects from the same
computer or a local network. TorrPlay sees the proxy's IP address for
every request it forwards.
