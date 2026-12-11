import { test } from "node:test";
import assert from "node:assert/strict";
import { verifyTurnstile } from "../src/turnstile.ts";

type Sent = { url: string; body: URLSearchParams };

function fake(result: unknown, status = 200) {
  const sent: Sent[] = [];
  const fetcher = async (url: string | URL | Request, init?: RequestInit) => {
    sent.push({ url: String(url), body: init?.body as URLSearchParams });
    return new Response(typeof result === "string" ? result : JSON.stringify(result), { status });
  };
  return { fetcher: fetcher as typeof fetch, sent };
}

const base = {
  token: "tok",
  secret: "sec",
  ip: "203.0.113.9",
  action: "review",
  hostnames: ["p0undtweaks.dev", "www.p0undtweaks.dev"],
};

test("a passed check for this form on this site is accepted", async () => {
  const f = fake({ success: true, action: "review", hostname: "p0undtweaks.dev" });
  assert.equal(await verifyTurnstile({ ...base, fetcher: f.fetcher }), true);
  assert.equal(f.sent.length, 1);
  assert.equal(f.sent[0].url, "https://challenges.cloudflare.com/turnstile/v0/siteverify");
  assert.equal(f.sent[0].body.get("secret"), "sec");
  assert.equal(f.sent[0].body.get("response"), "tok");
  assert.equal(f.sent[0].body.get("remoteip"), "203.0.113.9");
});

test("a failed check, another form's check or another site's check is refused", async () => {
  for (const result of [
    { success: false, "error-codes": ["timeout-or-duplicate"] },
    { success: true, action: "login", hostname: "p0undtweaks.dev" },
    { success: true, action: "review", hostname: "evil.example" },
    { success: true, action: "review" },
    { success: "true", action: "review", hostname: "p0undtweaks.dev" },
    {},
  ]) {
    const f = fake(result);
    assert.equal(await verifyTurnstile({ ...base, fetcher: f.fetcher }), false, JSON.stringify(result));
  }
});

test("when the check cannot be made at all, the answer is no", async () => {
  assert.equal(await verifyTurnstile({ ...base, fetcher: fake("oops", 500).fetcher }), false);
  assert.equal(await verifyTurnstile({ ...base, fetcher: fake("not json").fetcher }), false);
  const throwing = (async () => {
    throw new Error("network");
  }) as unknown as typeof fetch;
  assert.equal(await verifyTurnstile({ ...base, fetcher: throwing }), false);
});

test("without a token, a secret or a site list, nothing is even asked", async () => {
  for (const bad of [
    { token: "" },
    { token: "x".repeat(2049) },
    { token: 5 as unknown as string },
    { secret: "" },
    { secret: undefined as unknown as string },
    { hostnames: [] },
  ]) {
    const f = fake({ success: true, action: "review", hostname: "p0undtweaks.dev" });
    assert.equal(await verifyTurnstile({ ...base, ...bad, fetcher: f.fetcher }), false);
    assert.equal(f.sent.length, 0);
  }
});
