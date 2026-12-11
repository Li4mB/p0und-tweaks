import { test } from "node:test";
import assert from "node:assert/strict";
import { LIMITS, parsePage, parseReview, publicReview, summary } from "../src/reviews.ts";

const good = { name: "Sam", rating: 5, body: "Does what it says. One switch." };

test("a plain review is accepted and tidied", () => {
  const r = parseReview({ name: "  Sam   the  Fox ", rating: 4, body: "  Works well.\r\n\r\n\r\n\r\nNo fuss.  " });
  assert.deepEqual(r, { ok: true, review: { name: "Sam the Fox", rating: 4, body: "Works well.\n\nNo fuss." } });
});

test("a rating must be a whole number from 1 to 5", () => {
  for (const rating of [0, 6, 2.5, "5", null, undefined, NaN, -1]) {
    const r = parseReview({ ...good, rating });
    assert.equal(r.ok, false, `rating ${String(rating)}`);
  }
  for (const rating of [1, 2, 3, 4, 5]) {
    assert.equal(parseReview({ ...good, rating }).ok, true);
  }
});

test("a name is needed and kept short", () => {
  assert.equal(parseReview({ ...good, name: "" }).ok, false);
  assert.equal(parseReview({ ...good, name: "   " }).ok, false);
  assert.equal(parseReview({ ...good, name: 7 }).ok, false);
  assert.equal(parseReview({ ...good, name: "x".repeat(LIMITS.name) }).ok, true);
  assert.equal(parseReview({ ...good, name: "x".repeat(LIMITS.name + 1) }).ok, false);
});

test("the text has a least and a most", () => {
  assert.equal(parseReview({ ...good, body: "ok" }).ok, false);
  assert.equal(parseReview({ ...good, body: "x".repeat(LIMITS.minBody) }).ok, true);
  assert.equal(parseReview({ ...good, body: "x".repeat(LIMITS.body) }).ok, true);
  assert.equal(parseReview({ ...good, body: "x".repeat(LIMITS.body + 1) }).ok, false);
});

test("letters that cannot be shown are taken out, not stored", () => {
  const r = parseReview({ name: "Sa\u0000m\u0007", rating: 5, body: "Good\u0000 stuff​ here\ttoo." });
  assert.deepEqual(r, { ok: true, review: { name: "Sam", rating: 5, body: "Good stuff here too." } });
});

test("links are not taken", () => {
  for (const body of [
    "Great, see http://spam.example for more",
    "Great, see HTTPS://spam.example for more",
    "Great, see www.spam.example for more",
  ]) {
    const r = parseReview({ ...good, body });
    assert.equal(r.ok, false, body);
    if (!r.ok) assert.match(r.error, /link/i);
  }
  assert.equal(parseReview({ ...good, name: "www.spam.example" }).ok, false);
});

test("markup is kept as plain text, never trusted", () => {
  const r = parseReview({ ...good, body: "<script>alert(1)</script> nice app" });
  assert.equal(r.ok, true);
  if (r.ok) assert.equal(r.review.body, "<script>alert(1)</script> nice app");
});

test("anything that is not a review is refused with a reason", () => {
  for (const input of [null, undefined, "text", 5, [], { name: "Sam" }]) {
    const r = parseReview(input);
    assert.equal(r.ok, false);
    if (!r.ok) assert.ok(r.error.length > 0 && r.error.length <= 80);
  }
});

test("page numbers are whole, from 1, and bounded", () => {
  assert.equal(parsePage(null), 1);
  assert.equal(parsePage(""), 1);
  assert.equal(parsePage("3"), 3);
  assert.equal(parsePage("0"), 1);
  assert.equal(parsePage("-4"), 1);
  assert.equal(parsePage("2.7"), 1);
  assert.equal(parsePage("abc"), 1);
  assert.equal(parsePage("999999999"), 1000);
});

test("what visitors get holds only what they may see", () => {
  const shown = publicReview({
    id: 7,
    name: "Sam",
    rating: 4,
    body: "Works.",
    status: "approved",
    created_at: "2026-12-11T10:04:12Z",
    approved_at: "2026-12-12T08:00:00Z",
  });
  assert.deepEqual(shown, { id: 7, name: "Sam", rating: 4, body: "Works.", date: "2026-12-11" });
});

test("the average is to one decimal, and there is none without reviews", () => {
  assert.deepEqual(summary(0, 0), { count: 0, average: null });
  assert.deepEqual(summary(3, 13), { count: 3, average: 4.3 });
  assert.deepEqual(summary(2, 10), { count: 2, average: 5 });
  assert.deepEqual(summary(null, null), { count: 0, average: null });
});
