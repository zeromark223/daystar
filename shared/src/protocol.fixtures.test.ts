/**
 * The server (Rust, server-rs/src/protocol.rs) owns the protocol and writes every
 * message it knows to shared/protocol.fixtures.json with its bytes. This codec
 * must decode each case to the same message and encode it back to the same bytes,
 * so a change on either side alone fails one of the two test suites.
 */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import {
  decodeClientMessage,
  decodeServerMessage,
  encodeClientMessage,
  encodeServerMessage,
  type ClientMessage,
  type ServerMessage,
} from "./protocol.ts";

interface Case {
  message: Record<string, unknown>;
  hex: string;
}

const fixtures = JSON.parse(readFileSync(new URL("../protocol.fixtures.json", import.meta.url), "utf8")) as {
  client: Case[];
  server: Case[];
  badClient: string[];
};

const hex = (b: Uint8Array) => Buffer.from(b).toString("hex");
const unhex = (s: string) => new Uint8Array(Buffer.from(s, "hex"));

/** JSON has arrays where messages hold Uint8Array (voice data). */
function toMessage(v: unknown, key = ""): unknown {
  if (Array.isArray(v)) return key === "data" ? new Uint8Array(v as number[]) : v.map((x) => toMessage(x));
  if (v && typeof v === "object") return Object.fromEntries(Object.entries(v).map(([k, x]) => [k, toMessage(x, k)]));
  return v;
}

test("client messages encode to the server's bytes and back", () => {
  assert.ok(fixtures.client.length > 10);
  for (const c of fixtures.client) {
    const message = toMessage(c.message) as ClientMessage;
    assert.equal(hex(encodeClientMessage(message)), c.hex, c.message.t as string);
    assert.deepEqual(decodeClientMessage(unhex(c.hex)), message, c.message.t as string);
  }
});

test("server messages decode from the server's bytes and back", () => {
  assert.ok(fixtures.server.length > 10);
  for (const c of fixtures.server) {
    const message = toMessage(c.message) as ServerMessage;
    assert.deepEqual(decodeServerMessage(unhex(c.hex)), message, c.message.t as string);
    assert.equal(hex(encodeServerMessage(message)), c.hex, c.message.t as string);
  }
});

test("frames the server rejects are rejected here too", () => {
  for (const bad of fixtures.badClient) assert.equal(decodeClientMessage(unhex(bad)), null, bad);
});
