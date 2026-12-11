import { test } from "node:test";
import assert from "node:assert/strict";
import { handleApi } from "../src/api.ts";
import { LIMITS } from "../src/reviews.ts";
import { memoryDb } from "./d1.ts";

const KEY = "admin-key-".padEnd(40, "k");

function world(options: { passes?: boolean; limited?: boolean } = {}) {
  const db = memoryDb();
  const checks: unknown[] = [];
  const env = {
    DB: db,
    REVIEW_LIMIT: { limit: async () => ({ success: !options.limited }) },
    ASSETS: { fetch: async () => new Response("asset") },
    TURNSTILE_SECRET: "secret",
    TURNSTILE_SITEKEY: "sitekey-for-tests",
    TURNSTILE_HOSTNAMES: "p0undtweaks.dev, www.p0undtweaks.dev",
    ADMIN_KEY: KEY,
  };
  const deps = {
    verify: async (check: unknown) => {
      checks.push(check);
      return options.passes ?? true;
    },
  };
  const call = async (method: string, path: string, body?: unknown, headers: Record<string, string> = {}) => {
    const init: RequestInit = { method, headers: { "CF-Connecting-IP": "203.0.113.9", ...headers } };
    if (body !== undefined) {
      init.body = typeof body === "string" ? body : JSON.stringify(body);
      (init.headers as Record<string, string>)["Content-Type"] ??= "application/json";
    }
    // deno-lint-ignore no-explicit-any
    const response = await handleApi(new Request(`https://p0undtweaks.dev${path}`, init), env as any, deps as any);
    const text = await response.text();
    let json: any = null;
    try {
      json = JSON.parse(text);
    } catch {
      /* not JSON */
    }
    return { status: response.status, json, headers: response.headers };
  };
  const admin = (method: string, path: string) => call(method, path, undefined, { Authorization: `Bearer ${KEY}` });
  return { call, admin, checks, db };
}

const review = { name: "Sam", rating: 5, body: "Does what it says. One switch.", token: "tok" };

test("an empty board says so", async () => {
  const w = world();
  const r = await w.call("GET", "/api/reviews");
  assert.equal(r.status, 200);
  assert.deepEqual(r.json, { count: 0, average: null, page: 1, pages: 1, reviews: [] });
});

test("a review waits unseen until it is approved", async () => {
  const w = world();
  const sent = await w.call("POST", "/api/reviews", review);
  assert.equal(sent.status, 201);
  assert.deepEqual(sent.json, { ok: true });
  // The check was made for this form, this site, this visitor.
  assert.deepEqual(w.checks, [
    {
      token: "tok",
      secret: "secret",
      ip: "203.0.113.9",
      action: "review",
      hostnames: ["p0undtweaks.dev", "www.p0undtweaks.dev"],
    },
  ]);
  assert.equal((await w.call("GET", "/api/reviews")).json.count, 0);

  const waiting = await w.admin("GET", "/api/admin/reviews?status=pending");
  assert.equal(waiting.status, 200);
  assert.equal(waiting.json.reviews.length, 1);
  const { id } = waiting.json.reviews[0];
  assert.equal(waiting.json.reviews[0].body, review.body);

  assert.equal((await w.admin("POST", `/api/admin/reviews/${id}/approve`)).status, 200);
  const board = (await w.call("GET", "/api/reviews")).json;
  assert.equal(board.count, 1);
  assert.equal(board.average, 5);
  assert.deepEqual(Object.keys(board.reviews[0]).sort(), ["body", "date", "id", "name", "rating"]);
  assert.match(board.reviews[0].date, /^\d{4}-\d{2}-\d{2}$/);
  assert.equal((await w.admin("GET", "/api/admin/reviews?status=pending")).json.reviews.length, 0);
  assert.equal((await w.admin("GET", "/api/admin/reviews?status=approved")).json.reviews.length, 1);
  // Approving twice changes nothing and says so.
  assert.equal((await w.admin("POST", `/api/admin/reviews/${id}/approve`)).status, 404);

  assert.equal((await w.admin("DELETE", `/api/admin/reviews/${id}`)).status, 200);
  assert.equal((await w.call("GET", "/api/reviews")).json.count, 0);
  assert.equal((await w.admin("DELETE", `/api/admin/reviews/${id}`)).status, 404);
});

test("a visitor who fails the check stores nothing", async () => {
  const w = world({ passes: false });
  const r = await w.call("POST", "/api/reviews", review);
  assert.equal(r.status, 403);
  assert.ok(r.json.error);
  assert.equal(w.db.raw.prepare("SELECT COUNT(*) AS n FROM reviews").get()!.n, 0);
});

test("a review that is not acceptable is refused before the check is spent", async () => {
  const w = world();
  for (const bad of [
    { ...review, rating: 9 },
    { ...review, name: "" },
    { ...review, body: "see https://spam.example now" },
    { ...review, token: undefined },
    { ...review, token: "" },
  ]) {
    const r = await w.call("POST", "/api/reviews", bad);
    assert.equal(r.status, 400, JSON.stringify(bad));
    assert.ok(typeof r.json.error === "string" && r.json.error.length <= 80);
  }
  assert.equal(w.checks.length, 0);
  assert.equal(w.db.raw.prepare("SELECT COUNT(*) AS n FROM reviews").get()!.n, 0);
});

test("only JSON of a sane size is read", async () => {
  const w = world();
  assert.equal((await w.call("POST", "/api/reviews", "{not json")).status, 400);
  assert.equal((await w.call("POST", "/api/reviews", "name=Sam", { "Content-Type": "text/plain" })).status, 415);
  const huge = { ...review, body: "x".repeat(20_000) };
  assert.equal((await w.call("POST", "/api/reviews", huge)).status, 413);
  assert.equal(w.checks.length, 0);
});

test("too many tries in a row are turned away", async () => {
  const w = world({ limited: true });
  const r = await w.call("POST", "/api/reviews", review);
  assert.equal(r.status, 429);
  assert.equal(w.checks.length, 0);
  // Guessing the admin key is slowed the same way.
  assert.equal((await w.admin("GET", "/api/admin/reviews")).status, 429);
});

test("the waiting list has an end", async () => {
  const w = world();
  const insert = w.db.raw.prepare("INSERT INTO reviews (name, rating, body) VALUES ('n', 5, 'waiting review')");
  for (let i = 0; i < LIMITS.maxPending; i++) insert.run();
  const r = await w.call("POST", "/api/reviews", review);
  assert.equal(r.status, 503);
  assert.equal(w.checks.length, 0, "the visitor's check is not spent on a full list");
});

test("the admin side needs the key", async () => {
  const w = world();
  await w.call("POST", "/api/reviews", review);
  const routes: [string, string][] = [
    ["GET", "/api/admin/reviews"],
    ["POST", "/api/admin/reviews/1/approve"],
    ["DELETE", "/api/admin/reviews/1"],
  ];
  for (const [method, path] of routes) {
    assert.equal((await w.call(method, path)).status, 401, `${method} ${path} with no key`);
    const wrong = await w.call(method, path, undefined, { Authorization: "Bearer " + "x".repeat(40) });
    assert.equal(wrong.status, 401, `${method} ${path} with a wrong key`);
  }
  assert.equal(w.db.raw.prepare("SELECT COUNT(*) AS n FROM reviews WHERE status = 'pending'").get()!.n, 1);
});

test("the board is shown newest first, a page at a time", async () => {
  const w = world();
  const insert = w.db.raw.prepare(
    "INSERT INTO reviews (name, rating, body, status, created_at) VALUES (?, ?, 'a fine review', 'approved', ?)",
  );
  for (let i = 1; i <= LIMITS.perPage + 3; i++) {
    insert.run(`n${i}`, (i % 5) + 1, `2026-12-${String(i).padStart(2, "0")}T00:00:00Z`);
  }
  const first = (await w.call("GET", "/api/reviews")).json;
  assert.equal(first.count, LIMITS.perPage + 3);
  assert.equal(first.pages, 2);
  assert.equal(first.reviews.length, LIMITS.perPage);
  assert.equal(first.reviews[0].name, `n${LIMITS.perPage + 3}`);
  const second = (await w.call("GET", "/api/reviews?page=2")).json;
  assert.equal(second.reviews.length, 3);
  assert.equal(second.reviews[2].name, "n1");
  assert.equal((await w.call("GET", "/api/reviews?page=99")).json.reviews.length, 0);
});

test("the page is told what it needs to draw the form", async () => {
  const w = world();
  const r = await w.call("GET", "/api/config");
  assert.equal(r.status, 200);
  assert.deepEqual(r.json, {
    sitekey: "sitekey-for-tests",
    limits: { name: LIMITS.name, minBody: LIMITS.minBody, body: LIMITS.body },
  });
});

test("other addresses and methods get a plain no", async () => {
  const w = world();
  assert.equal((await w.call("GET", "/api/nothing")).status, 404);
  assert.equal((await w.call("PUT", "/api/reviews", review)).status, 405);
  // The admin side says nothing about what exists to someone without the key.
  assert.equal((await w.call("GET", "/api/admin/reviews/abc/approve")).status, 401);
  assert.equal((await w.admin("GET", "/api/admin/reviews/abc/approve")).status, 404);
  assert.equal((await w.admin("GET", "/api/admin/reviews/1/approve")).status, 405);
  const r = await w.call("GET", "/api/reviews");
  assert.equal(r.headers.get("X-Content-Type-Options"), "nosniff");
  assert.match(r.headers.get("Content-Type") ?? "", /application\/json/);
});
