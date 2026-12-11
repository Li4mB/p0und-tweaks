import { test } from "node:test";
import assert from "node:assert/strict";
import { bearer, keyMatches } from "../src/auth.ts";

const KEY = "k".repeat(40);

test("only the exact key opens the admin side", async () => {
  assert.equal(await keyMatches(KEY, KEY), true);
  assert.equal(await keyMatches(KEY + "x", KEY), false);
  assert.equal(await keyMatches(KEY.slice(1), KEY), false);
  assert.equal(await keyMatches("", KEY), false);
  assert.equal(await keyMatches(null, KEY), false);
});

test("with no key set, or a weak one, nothing opens it", async () => {
  assert.equal(await keyMatches("", ""), false);
  assert.equal(await keyMatches("", undefined), false);
  assert.equal(await keyMatches("short", "short"), false);
  assert.equal(await keyMatches(undefined as unknown as string, undefined), false);
});

test("the key is read from the Authorization header", () => {
  const req = (h?: string) => new Request("https://x.test/", { headers: h ? { Authorization: h } : {} });
  assert.equal(bearer(req(`Bearer ${KEY}`)), KEY);
  assert.equal(bearer(req(`bearer ${KEY}`)), KEY);
  assert.equal(bearer(req(KEY)), null);
  assert.equal(bearer(req("Basic abc")), null);
  assert.equal(bearer(req()), null);
});
