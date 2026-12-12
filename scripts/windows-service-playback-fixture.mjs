// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { createHash, randomBytes } from "node:crypto";
import { once } from "node:events";
import { readFile } from "node:fs/promises";
import { createServer as httpServer } from "node:http";
import { createServer as peerServer } from "node:net";

const pieceLength = 16 * 1024;
const protocol = Buffer.from("\x13BitTorrent protocol");
const sha1 = (data) => createHash("sha1").update(data).digest();

function encode(value) {
  if (typeof value === "number") return Buffer.from(`i${value}e`);
  if (typeof value === "string") value = Buffer.from(value);
  if (Buffer.isBuffer(value)) return Buffer.concat([Buffer.from(`${value.length}:`), value]);
  return Buffer.concat([
    Buffer.from("d"),
    ...Object.keys(value).sort().flatMap((key) => [encode(key), encode(value[key])]),
    Buffer.from("e"),
  ]);
}

function message(type, payload = Buffer.alloc(0)) {
  const header = Buffer.alloc(5);
  header.writeUInt32BE(payload.length + 1);
  header.writeUInt8(type, 4);
  return Buffer.concat([header, payload]);
}

function seed(socket, media, hash, count) {
  let buffer = Buffer.alloc(0);
  let greeted = false;
  socket.setTimeout(30_000, () => socket.destroy());
  socket.on("error", () => socket.destroy());
  socket.on("data", (data) => {
    buffer = Buffer.concat([buffer, data]);
    if (!greeted) {
      if (buffer.length < 68) return;
      if (!buffer.subarray(0, 20).equals(protocol) || !buffer.subarray(28, 48).equals(hash)) {
        socket.destroy();
        return;
      }
      greeted = true;
      buffer = buffer.subarray(68);
      const bits = Buffer.alloc(Math.ceil(count / 8));
      for (let index = 0; index < count; index++) bits[index >> 3] |= 0x80 >> (index % 8);
      socket.write(Buffer.concat([
        protocol, Buffer.alloc(8), hash, randomBytes(20), message(5, bits), message(1),
      ]));
    }
    while (buffer.length >= 4) {
      const length = buffer.readUInt32BE();
      if (length > 64 * 1024) {
        socket.destroy();
        return;
      }
      if (buffer.length < 4 + length) return;
      if (length === 13 && buffer[4] === 6) {
        const piece = buffer.readUInt32BE(5);
        const offset = buffer.readUInt32BE(9);
        const size = buffer.readUInt32BE(13);
        const start = piece * pieceLength + offset;
        if (piece >= count || !size || offset + size > pieceLength || start + size > media.length) {
          socket.destroy();
          return;
        }
        socket.write(message(7, Buffer.concat([buffer.subarray(5, 13), media.subarray(start, start + size)])));
      }
      buffer = buffer.subarray(4 + length);
    }
  });
}

async function listen(server) {
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return server.address().port;
}

function close(server) {
  return server.listening ? new Promise((resolve) => server.close(resolve)) : Promise.resolve();
}

export async function withServiceTorrent(origin, fixture, play) {
  const media = await readFile(fixture);
  const pieces = [];
  for (let start = 0; start < media.length; start += pieceLength) {
    pieces.push(sha1(media.subarray(start, start + pieceLength)));
  }
  const info = {
    name: "Native Service Playback.webm", length: media.length,
    "piece length": pieceLength, pieces: Buffer.concat(pieces), private: 1,
  };
  const hash = sha1(encode(info));
  const peers = new Set();
  const seeder = peerServer((socket) => {
    peers.add(socket);
    socket.once("close", () => peers.delete(socket));
    seed(socket, media, hash, pieces.length);
  });
  const tracker = httpServer((_request, response) => {
    const peer = Buffer.from([127, 0, 0, 1, 0, 0]);
    peer.writeUInt16BE(seeder.address().port, 4);
    response.end(encode({ interval: 10, peers: peer }));
  });
  let torrent;
  let credential;
  let passwordSet = false;
  const password = `TorrPlay smoke ${randomBytes(16).toString("hex")}`;
  async function request(path, options = {}, acceptable = []) {
    const headers = new Headers(options.headers);
    if (credential) headers.set("Authorization", `Bearer ${credential}`);
    const response = await fetch(new URL(path, origin), { ...options, headers, signal: AbortSignal.timeout(5000) });
    if (!response.ok && !acceptable.includes(response.status)) {
      throw new Error(`${options.method ?? "GET"} ${path} returned ${response.status}`);
    }
    return response;
  }
  const json = (method, body) => ({ method, body: JSON.stringify(body), headers: { "Content-Type": "application/json" } });
  try {
    await listen(seeder);
    const trackerPort = await listen(tracker);
    const configured = await request("/api/v1/password", {}, [404]);
    if (configured.status !== 404) throw new Error("Expected a clean Service MSI test installation.");
    await request("/api/v1/password", json("PUT", { password }));
    passwordSet = true;
    const access = await request("/api/v1/access-tokens", json("POST", { password, name: "Service smoke", scope: "api" }));
    credential = (await access.json()).secret;

    const form = new FormData();
    const metadata = encode({ announce: `http://127.0.0.1:${trackerPort}/announce`, info });
    form.set("metainfo", new Blob([metadata], { type: "application/x-bittorrent" }), "service-smoke.torrent");
    // A direct Watch visit to a temporary torrent waits for the user's player choice.
    form.set("retention", "temporary");
    torrent = await (await request("/api/v1/torrents", { method: "POST", body: form })).json();
    const { items: [file] } = await (await request(torrent.links.files)).json();
    const { items } = await (await request("/api/v1/profiles")).json();
    const profile = items.find(({ kind }) => kind === "person");
    if (!file || !profile) throw new Error("Missing service smoke file or person profile.");
    const progress = `/api/v1/profiles/${profile.id}/torrents/${torrent.id}/progress/${file.id}`;
    await play({
      password,
      watch: `/watch/${torrent.id}/${file.id}`,
      async readProgress() {
        const response = await request(progress, {}, [404]);
        if (!response.ok) {
          await response.body?.cancel();
          return null;
        }
        const { position_seconds, viewed } = await response.json();
        return { position_seconds, viewed };
      },
    });
  } finally {
    try {
      if (torrent) await request(torrent.links.self, { method: "DELETE" }, [404]);
    } finally {
      try {
        if (passwordSet && credential) await request("/api/v1/password", { method: "DELETE" });
      } finally {
        for (const socket of peers) socket.destroy();
        tracker.closeAllConnections();
        await Promise.all([close(tracker), close(seeder)]);
      }
    }
  }
}
