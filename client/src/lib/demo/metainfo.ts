// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

const utf8 = new TextDecoder("utf-8", { fatal: true });
const keyDecoder = new TextDecoder("utf-8", { ignoreBOM: true });
const MAX_DEPTH = 64;

function decodeName(bytes: Uint8Array): string | undefined {
  try {
    return utf8.decode(bytes).trim() || undefined;
  } catch {
    return undefined;
  }
}

/** Reads the name from a bencoded info dictionary without decoding binary fields. */
export function metainfoName(bytes: Uint8Array): string | undefined {
  let offset = 0;

  function peek(): string {
    return String.fromCharCode(bytes[offset] ?? 0);
  }

  function digit(): boolean {
    const byte = bytes[offset] ?? 0;
    return byte >= 48 && byte <= 57;
  }

  function readString(): Uint8Array {
    if (!digit()) throw new SyntaxError("Expected a byte string");
    let length = 0;
    while (digit()) {
      length = length * 10 + Number(peek());
      offset++;
      if (length > bytes.length) throw new SyntaxError("Invalid byte string length");
    }
    if (peek() !== ":" || offset + 1 + length > bytes.length) {
      throw new SyntaxError("Incomplete byte string");
    }
    const start = ++offset;
    offset += length;
    return bytes.subarray(start, offset);
  }

  function skipValue(depth: number): void {
    if (depth > MAX_DEPTH) throw new SyntaxError("Metainfo is nested too deeply");
    const marker = peek();
    if (marker === "d" || marker === "l") {
      offset++;
      while (peek() !== "e") {
        if (marker === "d") readString();
        skipValue(depth + 1);
      }
      offset++;
    } else if (marker === "i") {
      offset++;
      if (peek() === "-") offset++;
      if (!digit()) throw new SyntaxError("Invalid integer");
      while (digit()) offset++;
      if (peek() !== "e") throw new SyntaxError("Incomplete integer");
      offset++;
    } else {
      readString();
    }
  }

  function findEntry(key: string): boolean {
    if (peek() !== "d") return false;
    offset++;
    while (peek() !== "e") {
      if (keyDecoder.decode(readString()) === key) return true;
      skipValue(0);
    }
    return false;
  }

  let name: string | undefined;
  try {
    if (!findEntry("info") || peek() !== "d") return undefined;
    offset++;
    while (peek() !== "e") {
      const key = keyDecoder.decode(readString());
      if ((key === "name" || key === "name.utf-8") && digit()) {
        const decoded = decodeName(readString());
        if (key === "name.utf-8" && decoded) return decoded;
        if (key === "name") name ??= decoded;
      } else {
        skipValue(0);
      }
    }
  } catch {
    // Keep a readable name if a later entry is malformed.
  }
  return name;
}
