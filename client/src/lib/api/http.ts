// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

import createClient, { type Middleware } from "openapi-fetch";

import { android, androidFetch } from "../android";
import type { components, paths } from "./schema";

export type Schemas = components["schemas"];

/** An RFC 9457 Problem Details body, as the API answers every error. */
export type Problem = Schemas["ValidationProblem"] & Schemas["CreationConflictProblem"];

/** A response the API refused: its status and its Problem Details body,
 * when it sent one. */
export class ApiError extends Error {
  readonly status: number;
  readonly problem: Problem | undefined;

  readonly backupLimitBytes: number | undefined;

  constructor(status: number, problem: Problem | undefined, backupLimitBytes?: number) {
    super(problem?.detail ?? `The request failed with status ${status}.`);
    this.name = "ApiError";
    this.status = status;
    this.problem = problem;
    this.backupLimitBytes = backupLimitBytes;
  }

  /** Only a matching TorrPlay response can settle an uncertain write. */
  confirms(status: number, name: string): boolean {
    return (
      this.status === status &&
      this.problem?.status === status &&
      this.problem.type === `tag:skunkie.github.io,2026:torrplay/problems/${name}`
    );
  }

  /** The problem type's name, such as `not-found`. */
  get type(): string | undefined {
    return this.problem?.type.split("/").pop();
  }
}

/** A conditional read: the representation and its ETag, or `unchanged`
 * when the one the client holds is current. */
export type Conditional<T> =
  { unchanged: true } | { unchanged: false; data: T; etag: string | undefined };

export interface HttpOptions {
  /** The access token's secret, or `undefined` without one. */
  token: () => string | undefined;
  /** Told when the API refuses the request's credential. */
  unauthorized: () => void;
  /** Where requests go, the page's own origin by default. */
  baseUrl?: string;
  fetch?: typeof globalThis.fetch;
}

/** The typed client of the API's contract, sending the access token and
 * reporting a refused credential. */
export function createHttp(options: HttpOptions) {
  const client = createClient<paths>({
    baseUrl: options.baseUrl ?? (android ? window.location.origin : ""),
    ...(android ? { fetch: androidFetch } : {}),
    ...(options.fetch ? { fetch: options.fetch } : {}),
  });
  const credentials: Middleware = {
    onRequest({ request }) {
      const token = options.token();
      if (token !== undefined) {
        request.headers.set("Authorization", `Bearer ${token}`);
      }
      return request;
    },
    onResponse({ request, response }) {
      if (response.status === 401) {
        // A timed-out sign-out can finish after another account has signed in.
        const current = options.token();
        if (
          request.headers.get("Authorization") ===
          (current === undefined ? null : `Bearer ${current}`)
        )
          options.unauthorized();
      }
      return response;
    },
  };
  client.use(credentials);
  return client;
}

export type Http = ReturnType<typeof createHttp>;

/** The data of a successful response, or an `ApiError` for any other. */
export function unwrap<T>(result: { data?: T; error?: unknown; response: Response }): T {
  if (result.data !== undefined && result.response.ok) {
    return result.data;
  }
  throw new ApiError(result.response.status, problem(result.error, result.response.status));
}

/** Throws an `ApiError` unless a response that carries no data succeeded. */
export function succeeded(result: { error?: unknown; response: Response }): void {
  if (!result.response.ok) {
    const limit = Number(result.response.headers.get("TorrPlay-Backup-Limit-Bytes"));
    throw new ApiError(
      result.response.status,
      problem(result.error, result.response.status),
      Number.isSafeInteger(limit) && limit > 0 ? limit : undefined,
    );
  }
}

/** A conditional read's result: `unchanged` for `304`, the data and its
 * ETag for a success, and an `ApiError` otherwise. */
export function conditional<T>(result: {
  data?: T;
  error?: unknown;
  response: Response;
}): Conditional<T> {
  if (result.response.status === 304) {
    return { unchanged: true };
  }
  const data = unwrap(result);
  return { unchanged: false, data, etag: result.response.headers.get("ETag") ?? undefined };
}

function record(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function optionalString(value: unknown): boolean {
  return value === undefined || typeof value === "string";
}

function validationError(value: unknown): value is Schemas["ValidationError"] {
  return (
    record(value) &&
    typeof value.detail === "string" &&
    optionalString(value.pointer) &&
    optionalString(value.parameter)
  );
}

// A proxy can supply arbitrary JSON, even for a typed API operation.
// Reject malformed extensions before a view can treat them as field errors.
function isProblem(body: unknown, status: number): body is Problem {
  return (
    record(body) &&
    typeof body.type === "string" &&
    body.type.trim().length > 0 &&
    typeof body.title === "string" &&
    body.status === status &&
    optionalString(body.detail) &&
    optionalString(body.instance) &&
    optionalString(body.request_id) &&
    optionalString(body.torrent) &&
    (body.errors === undefined ||
      (Array.isArray(body.errors) && body.errors.every(validationError)))
  );
}

function problem(body: unknown, status: number): Problem | undefined {
  return isProblem(body, status) ? body : undefined;
}
