// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import { expect, it, vi } from "vitest";

import { ApiError, createHttp } from "./api/http";
import { dispositionName, httpBackend } from "./backend";
import { FormErrors } from "./form-errors.svelte";
import { deferredFailure, i18n } from "./i18n/index.svelte";

/** A backend whose requests all answer `response`. */
function answering(
  response: () => Response,
  onPromoted?: (id: string, hash: string) => Promise<void>,
) {
  const fetch = vi.fn<(request: Request) => Promise<Response>>(async () => response());
  const backend = httpBackend(
    createHttp({
      token: () => undefined,
      unauthorized: () => {},
      baseUrl: "http://torrplay.test",
      fetch: fetch as unknown as typeof globalThis.fetch,
    }),
    onPromoted,
  );
  return { backend, fetch };
}

function replying(replies: Response[], onPromoted?: (id: string, hash: string) => Promise<void>) {
  return answering(() => {
    const reply = replies.shift();
    if (!reply) throw new Error("Unexpected request after the configured replies");
    return reply;
  }, onPromoted);
}

const image = new File(["x"], "poster.png", { type: "image/png" });

it("bounds password and token writes that can block sign-out", async () => {
  const deadline = new AbortController();
  const timeout = vi.spyOn(AbortSignal, "timeout").mockReturnValue(deadline.signal);
  try {
    const { backend, fetch } = answering(() => new Response(null, { status: 204 }));
    const writes = [
      backend.setPassword({ password: "a new passphrase", revoke_access_tokens: true }),
      backend.deletePassword(),
      backend.deleteAccessToken("atk_first"),
    ];
    deadline.abort();
    await Promise.allSettled(writes);
    expect(fetch).toHaveBeenCalledTimes(3);
    for (const [request] of fetch.mock.calls) expect(request.signal.aborted).toBe(true);
  } finally {
    timeout.mockRestore();
  }
});

it("ignores the old token's delayed revocation failure after signing back in", async () => {
  let token = "old";
  const unauthorized = vi.fn();
  const backend = httpBackend(
    createHttp({
      baseUrl: "http://torrplay.test",
      token: () => token,
      unauthorized,
      fetch: async (request) => {
        expect((request as Request).headers.get("Authorization")).toBe("Bearer old");
        token = "new";
        return new Response(null, { status: 401 });
      },
    }),
  );
  await expect(backend.deleteAccessToken("atk_first")).rejects.toMatchObject({ status: 401 });
  expect(unauthorized).not.toHaveBeenCalled();
});

it("can bypass the Settings cache and still save with the response ETag", async () => {
  const tag = '"settings"';
  const { backend, fetch } = replying([
    Response.json({ torrent_peer_limit: 45 }, { headers: { ETag: '"old-settings"' } }),
    Response.json({ torrent_peer_limit: 50 }, { headers: { ETag: tag } }),
    Response.json({ torrent_peer_limit: 51 }, { headers: { ETag: '"updated-settings"' } }),
  ]);

  await backend.getSettings();
  const read = await backend.getSettings({ bypassCache: true });
  await backend.updateSettings({ torrent_peer_limit: 51 }, read.etag);

  expect(fetch.mock.calls.map(([request]) => [request.method, request.cache])).toEqual([
    ["GET", "default"],
    ["GET", "no-store"],
    ["PATCH", "default"],
  ]);
  expect(fetch.mock.lastCall?.[0].headers.get("If-Match")).toBe(tag);
});

function promotedTorrent() {
  return Response.json({ info_hashes: [{ algorithm: "sha1", value: "a".repeat(40) }] });
}

it("rereads configuration and keeps the torrent after metadata makes its ETag stale", async () => {
  const configuration = (tag: string) =>
    Response.json({ retention: "temporary" }, { headers: { ETag: tag } });
  const replies = [
    configuration('"old"'),
    promotedTorrent(),
    new Response(null, { status: 412 }),
    configuration('"with-metadata"'),
    Response.json({ retention: "persisted" }, { headers: { ETag: '"updated"' } }),
  ];
  const notify = vi.fn(async () => {});
  const { backend, fetch } = replying(replies, notify);

  await backend.keepTorrent("trr_a", "memory");
  expect(notify).toHaveBeenCalledExactlyOnceWith("trr_a", "a".repeat(40));

  expect(fetch.mock.calls.map(([request]) => request.method)).toEqual([
    "GET",
    "GET",
    "PATCH",
    "GET",
    "PATCH",
  ]);
  const retry = fetch.mock.lastCall?.[0];
  expect(retry?.headers.get("If-Match")).toBe('"with-metadata"');
  expect(await retry?.json()).toEqual({ retention: "persisted" });
});

it("confirms a lost promotion reply without repeating the write", async () => {
  let calls = 0;
  const notify = vi.fn(async () => {});
  const { backend, fetch } = answering(() => {
    calls++;
    if (calls === 2) return promotedTorrent();
    if (calls === 3) throw new TypeError("lost reply");
    return Response.json(
      { retention: calls === 1 ? "temporary" : "persisted" },
      { headers: { ETag: '"tag"' } },
    );
  }, notify);
  await backend.keepTorrent("trr_a", "memory");
  expect(notify).toHaveBeenCalledExactlyOnceWith("trr_a", "a".repeat(40));
  expect(fetch.mock.calls.map(([request]) => request.method)).toEqual([
    "GET",
    "GET",
    "PATCH",
    "GET",
  ]);
});

it.each(["temporary", "persisted"])(
  "checks %s retention after two stale tags without a third write",
  async (retention) => {
    const configuration = (value: string) =>
      Response.json({ retention: value }, { headers: { ETag: '"tag"' } });
    const notify = vi.fn(async () => {});
    const { backend, fetch } = replying(
      [
        configuration("temporary"),
        promotedTorrent(),
        new Response(null, { status: 412 }),
        configuration("temporary"),
        new Response(null, { status: 412 }),
        configuration(retention),
      ],
      notify,
    );
    const keeping = backend.keepTorrent("trr_a", "memory");
    if (retention === "persisted") {
      await keeping;
      expect(notify).toHaveBeenCalledExactlyOnceWith("trr_a", "a".repeat(40));
    } else {
      await expect(keeping).rejects.toMatchObject({ status: 412 });
      expect(notify).not.toHaveBeenCalled();
    }
    expect(fetch.mock.calls.map(([request]) => request.method)).toEqual([
      "GET",
      "GET",
      "PATCH",
      "GET",
      "PATCH",
      "GET",
    ]);
  },
);

it("leaves storage alone if another request kept the torrent during promotion", async () => {
  const replies = [
    Response.json({ retention: "temporary" }, { headers: { ETag: '"temporary"' } }),
    promotedTorrent(),
    new Response(null, { status: 412 }),
    Response.json({ retention: "persisted" }, { headers: { ETag: '"persisted"' } }),
  ];
  const notify = vi.fn(async () => {});
  const { backend, fetch } = replying(replies, notify);

  await backend.keepTorrent("trr_a", "disk");
  expect(notify).toHaveBeenCalledExactlyOnceWith("trr_a", "a".repeat(40));

  expect(fetch.mock.calls.map(([request]) => request.method)).toEqual([
    "GET",
    "GET",
    "PATCH",
    "GET",
  ]);
});

it.each([201, 204])("takes a poster stored with an empty %i", async (status) => {
  const { backend, fetch } = answering(() => new Response(null, { status }));

  await expect(backend.setPoster("trr_a", image)).resolves.toBeUndefined();

  const request = fetch.mock.calls[0]?.[0] as Request;
  expect(request.method).toBe("PUT");
  expect(request.headers.get("Content-Type")).toBe("image/png");
});

it("reports a poster the server refuses", async () => {
  const { backend } = answering(
    () =>
      new Response(JSON.stringify({ type: "x/validation-failed", title: "No", status: 422 }), {
        status: 422,
        headers: { "Content-Type": "application/problem+json" },
      }),
  );

  await expect(backend.setPoster("trr_a", image)).rejects.toBeInstanceOf(ApiError);
});

it.each([
  [200, true],
  [503, false],
])("reads readiness from a %i", async (status, ready) => {
  const { backend } = answering(() => new Response("{}", { status }));

  await expect(backend.getReadiness()).resolves.toBe(ready);
});

it("does not take a proxy's 502 for the application's own answer", async () => {
  const { backend } = answering(() => new Response(null, { status: 502 }));

  await expect(backend.getReadiness()).rejects.toBeInstanceOf(ApiError);
});

it("tells an open server from a password read that failed", async () => {
  const open = answering(() => new Response(null, { status: 404 }));
  await expect(open.backend.getPassword()).resolves.toBeUndefined();

  const failing = answering(() => new Response(null, { status: 500 }));
  await expect(failing.backend.getPassword()).rejects.toBeInstanceOf(ApiError);
});

it("reads every page of access tokens", async () => {
  const token = (id: string) => ({ id, name: id, scope: "api" });
  const pages = [
    { items: [token("atk_a")], links: { self: "/", next: "/api/v1/access-tokens?cursor=abc" } },
    { items: [token("atk_b")], links: { self: "/" } },
  ];
  const { backend, fetch } = answering(() => Response.json(pages.shift()));

  const tokens = await backend.listAccessTokens();

  expect(tokens.map((listed) => listed.id)).toEqual(["atk_a", "atk_b"]);
  expect(new URL(fetch.mock.lastCall?.[0].url ?? "").searchParams.get("cursor")).toBe("abc");
});

it("takes a bodyless revocation and removal", async () => {
  const { backend } = answering(() => new Response(null, { status: 204 }));

  await expect(backend.deleteAccessToken("atk_a")).resolves.toBeUndefined();
  await expect(backend.deletePassword()).resolves.toBeUndefined();
  await expect(backend.restoreBackup(new File(["PK"], "a.zip"))).resolves.toBeUndefined();
});

it("sends a backup as a zip archive whatever the file calls itself", async () => {
  const { backend, fetch } = answering(() => new Response(null, { status: 204 }));
  const archive = new File(["PK"], "a.zip", { type: "application/x-zip-compressed" });

  await backend.restoreBackup(archive);

  const request = fetch.mock.lastCall?.[0];
  expect(request?.headers.get("Content-Type")).toBe("application/zip");
  expect(await request?.text()).toBe("PK");
});

it("preserves the Android server's selected ZIP limit", async () => {
  const { backend } = answering(() =>
    Response.json({}, { status: 413, headers: { "TorrPlay-Backup-Limit-Bytes": "25165824" } }),
  );
  await expect(backend.restoreBackup(new File(["PK"], "library.zip"))).rejects.toMatchObject({
    status: 413,
    backupLimitBytes: 25165824,
  });
});

it("refuses redirects before a restore can be sent to another URL", async () => {
  const { backend, fetch } = answering(() => new Response(null, { status: 204 }));
  await backend.restoreBackup(new File(["PK"], "library.zip"));
  expect(fetch.mock.lastCall?.[0].redirect).toBe("error");
});

it.each([200, 202])("does not confirm a restore from an unexpected %i", async (status) => {
  const { backend, fetch } = answering(() => Response.json({}, { status }));
  const result = backend.restoreBackup(new File(["PK"], "library.zip"));
  await expect(result).rejects.toThrow();
  await expect(result).rejects.not.toBeInstanceOf(ApiError);
  expect(fetch).toHaveBeenCalledOnce();
});

it("names a downloaded backup as the server does", async () => {
  const { backend } = answering(
    () =>
      new Response("PK", {
        headers: { "Content-Disposition": 'attachment; filename="torrplay-backup-1.zip"' },
      }),
  );

  const { archive, name } = await backend.getBackup();

  expect(name).toBe("torrplay-backup-1.zip");
  expect(await archive.text()).toBe("PK");
});

it("gives a backup a name when the server gives none", () => {
  expect(dispositionName(null)).toBe("torrplay-backup.zip");
});

it("reports a refused backup download as a problem", async () => {
  const { backend } = answering(() =>
    Response.json(
      { type: "x/insufficient-storage", title: "Full", detail: "Full", status: 507 },
      { status: 507, headers: { "Content-Type": "application/problem+json" } },
    ),
  );

  await expect(backend.getBackup()).rejects.toMatchObject({ type: "insufficient-storage" });
});

it.each([
  { type: null },
  { type: "" },
  { title: 4 },
  { status: "502" },
  { status: 422 },
  { detail: {} },
  { instance: 42 },
  { request_id: [] },
  { torrent: 42 },
  { errors: {} },
  { errors: [null] },
  { errors: [{ detail: 4 }] },
  { errors: [{ pointer: 12, detail: "Wrong." }] },
  { errors: [{ parameter: false, detail: "Wrong." }] },
])("uses localized HTTP fallbacks for malformed proxy problems %j", async (invalid) => {
  const { backend } = answering(() =>
    Response.json(
      {
        type: "tag:skunkie.github.io,2026:torrplay/problems/validation-failed",
        status: 502,
        title: "Invalid",
        detail: "Proxy detail.",
        ...invalid,
      },
      { status: 502 },
    ),
  );
  const previous = i18n.locale;
  try {
    for (const request of [
      () => backend.getSystem(),
      () => backend.deleteAccessToken("atk_example"),
    ]) {
      const refusal = await request().catch((error: unknown) => error);
      expect(refusal).toBeInstanceOf(ApiError);
      const message = deferredFailure(refusal);
      const form = new FormErrors(() => ({ title: { label: "Title" } }));
      form.report(refusal);
      i18n.locale = "en-US";
      expect(message()).toBe("The request failed with status 502.");
      expect(form.general).toBe(message());
      i18n.locale = "ru";
      expect(message()).toBe("Запрос не выполнен, код ответа 502.");
      expect(form.general).toBe(message());
      expect(form.fields).toEqual({});
    }
  } finally {
    i18n.locale = previous;
  }
});

it("preserves valid structured field errors from the server", async () => {
  const errors = [
    { pointer: "/title", detail: "Check title." },
    { parameter: "limit", detail: "Check limit." },
  ];
  const { backend } = answering(() =>
    Response.json(
      { type: "x/validation-failed", status: 422, title: "Invalid", errors },
      { status: 422 },
    ),
  );
  await expect(backend.getSystem()).rejects.toMatchObject({
    type: "validation-failed",
    problem: { errors },
  });
});

it("returns the configuration and ETag from the same successful patch", async () => {
  const data = { title: "Updated" };
  const { backend, fetch } = answering(() => Response.json(data, { headers: { ETag: '"saved"' } }));
  await expect(backend.updateConfiguration("trr_a", data, '"old"')).resolves.toEqual({
    data,
    etag: '"saved"',
  });
  expect(fetch).toHaveBeenCalledOnce();
});
