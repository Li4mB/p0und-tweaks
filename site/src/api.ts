// The site's small API: the review board and its admin side.
//
//   GET    /api/config                      what the review form needs
//   GET    /api/reviews?page=N              approved reviews, newest first
//   POST   /api/reviews                     a new review (waits for approval)
//   GET    /api/admin/reviews?status=...    reviews waiting, or shown   [key]
//   POST   /api/admin/reviews/:id/approve   show a waiting review       [key]
//   DELETE /api/admin/reviews/:id           remove a review             [key]
//
// Nothing about a visitor is stored. Their address is used for two things
// only, neither of which keeps it: the spam check and the per-minute limit.

import { bearer, keyMatches } from "./auth.ts";
import { LIMITS, parsePage, parseReview, publicReview, summary, type ReviewRow } from "./reviews.ts";
import { verifyTurnstile, type Check } from "./turnstile.ts";

/** The form the spam check is made for. */
const ACTION = "review";
/** The most a review request may weigh, in bytes. */
const MAX_BODY_BYTES = 8 * 1024;

export type Deps = { verify: (check: Check) => Promise<boolean> };

const COLUMNS = "id, name, rating, body, status, created_at, approved_at";

function json(data: unknown, status = 200, extra: Record<string, string> = {}): Response {
  return new Response(JSON.stringify(data), {
    status,
    headers: {
      "Content-Type": "application/json; charset=utf-8",
      "Cache-Control": "no-store",
      "X-Content-Type-Options": "nosniff",
      ...extra,
    },
  });
}

function refuse(status: number, error: string): Response {
  return json({ error }, status);
}

function hostnames(env: Env): string[] {
  return (env.TURNSTILE_HOSTNAMES ?? "")
    .split(",")
    .map((name) => name.trim())
    .filter(Boolean);
}

/** The request's JSON, or the response that says why it was not read. */
async function readJson(request: Request): Promise<{ value: unknown } | Response> {
  const type = request.headers.get("Content-Type") ?? "";
  if (!/^application\/json\b/i.test(type)) {
    return refuse(415, "Send the review as JSON.");
  }
  const declared = Number(request.headers.get("Content-Length") ?? "0");
  if (declared > MAX_BODY_BYTES) {
    return refuse(413, "That is too long.");
  }
  // The declared length can be missing or wrong: the bytes are counted too.
  const bytes = await request.arrayBuffer();
  if (bytes.byteLength > MAX_BODY_BYTES) {
    return refuse(413, "That is too long.");
  }
  try {
    return { value: JSON.parse(new TextDecoder().decode(bytes)) };
  } catch {
    return refuse(400, "That did not look like a review.");
  }
}

async function withinLimit(env: Env, what: string, request: Request): Promise<boolean> {
  const ip = request.headers.get("CF-Connecting-IP") ?? "unknown";
  const { success } = await env.REVIEW_LIMIT.limit({ key: `${what}:${ip}` });
  return success;
}

// ------------------------------------------------------------------ public

async function listReviews(url: URL, env: Env): Promise<Response> {
  const page = parsePage(url.searchParams.get("page"));
  const totals = await env.DB.prepare(
    "SELECT COUNT(*) AS count, SUM(rating) AS sum FROM reviews WHERE status = 'approved'",
  ).first<{ count: number; sum: number | null }>();
  const { count, average } = summary(totals?.count ?? 0, totals?.sum ?? null);
  const rows = await env.DB.prepare(
    `SELECT ${COLUMNS} FROM reviews WHERE status = 'approved' ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?`,
  )
    .bind(LIMITS.perPage, (page - 1) * LIMITS.perPage)
    .all<ReviewRow>();
  return json(
    {
      count,
      average,
      page,
      pages: Math.max(1, Math.ceil(count / LIMITS.perPage)),
      reviews: rows.results.map(publicReview),
    },
    200,
    { "Cache-Control": "public, max-age=60" },
  );
}

async function addReview(request: Request, env: Env, deps: Deps): Promise<Response> {
  if (!(await withinLimit(env, "review", request))) {
    return refuse(429, "Too many tries. Wait a minute and try again.");
  }
  const read = await readJson(request);
  if (read instanceof Response) return read;
  const parsed = parseReview(read.value);
  if (!parsed.ok) return refuse(400, parsed.error);
  const token = (read.value as Record<string, unknown>).token;
  if (typeof token !== "string" || token.length === 0) {
    return refuse(400, "Tick the check under the form first.");
  }
  // Everything that can be refused without the check is refused before it:
  // a check can be used once, and the visitor should not have to redo it.
  const waiting = await env.DB.prepare("SELECT COUNT(*) AS count FROM reviews WHERE status = 'pending'").first<{
    count: number;
  }>();
  if ((waiting?.count ?? 0) >= LIMITS.maxPending) {
    return refuse(503, "Reviews are full for now. Try again later.");
  }
  const passed = await deps.verify({
    token,
    secret: env.TURNSTILE_SECRET,
    ip: request.headers.get("CF-Connecting-IP"),
    action: ACTION,
    hostnames: hostnames(env),
  });
  if (!passed) {
    return refuse(403, "The check did not pass. Reload the page and try again.");
  }
  const { name, rating, body } = parsed.review;
  await env.DB.prepare("INSERT INTO reviews (name, rating, body) VALUES (?, ?, ?)").bind(name, rating, body).run();
  return json({ ok: true }, 201);
}

// ------------------------------------------------------------------- admin

async function adminList(url: URL, env: Env): Promise<Response> {
  const status = url.searchParams.get("status") === "approved" ? "approved" : "pending";
  const page = parsePage(url.searchParams.get("page"));
  const perPage = 50;
  const rows = await env.DB.prepare(
    `SELECT ${COLUMNS} FROM reviews WHERE status = ? ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?`,
  )
    .bind(status, perPage, (page - 1) * perPage)
    .all<ReviewRow>();
  const total = await env.DB.prepare("SELECT COUNT(*) AS count FROM reviews WHERE status = ?")
    .bind(status)
    .first<{ count: number }>();
  return json({ status, page, count: total?.count ?? 0, reviews: rows.results });
}

async function adminApprove(id: number, env: Env): Promise<Response> {
  const done = await env.DB.prepare(
    "UPDATE reviews SET status = 'approved', approved_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now') WHERE id = ? AND status = 'pending'",
  )
    .bind(id)
    .run();
  return done.meta.changes > 0 ? json({ ok: true }) : refuse(404, "No waiting review has that number.");
}

async function adminDelete(id: number, env: Env): Promise<Response> {
  const done = await env.DB.prepare("DELETE FROM reviews WHERE id = ?").bind(id).run();
  return done.meta.changes > 0 ? json({ ok: true }) : refuse(404, "No review has that number.");
}

async function admin(request: Request, url: URL, env: Env): Promise<Response> {
  // Counted before the key is looked at, so guessing it is slow.
  if (!(await withinLimit(env, "admin", request))) {
    return refuse(429, "Too many tries. Wait a minute and try again.");
  }
  if (!(await keyMatches(bearer(request), env.ADMIN_KEY))) {
    return refuse(401, "The key is missing or wrong.");
  }
  const path = url.pathname;
  if (path === "/api/admin/reviews") {
    return request.method === "GET" ? adminList(url, env) : refuse(405, "That cannot be done here.");
  }
  const one = /^\/api\/admin\/reviews\/(\d{1,12})(\/approve)?$/.exec(path);
  if (!one) return refuse(404, "There is nothing at that address.");
  const id = Number(one[1]);
  if (one[2]) {
    return request.method === "POST" ? adminApprove(id, env) : refuse(405, "That cannot be done here.");
  }
  return request.method === "DELETE" ? adminDelete(id, env) : refuse(405, "That cannot be done here.");
}

// ------------------------------------------------------------------ router

export async function handleApi(
  request: Request,
  env: Env,
  deps: Deps = { verify: verifyTurnstile },
): Promise<Response> {
  const url = new URL(request.url);
  const path = url.pathname;
  if (path.startsWith("/api/admin/")) {
    return admin(request, url, env);
  }
  if (path === "/api/config") {
    if (request.method !== "GET") return refuse(405, "That cannot be done here.");
    return json({
      sitekey: env.TURNSTILE_SITEKEY,
      limits: { name: LIMITS.name, minBody: LIMITS.minBody, body: LIMITS.body },
    });
  }
  if (path === "/api/reviews") {
    if (request.method === "GET") return listReviews(url, env);
    if (request.method === "POST") return addReview(request, env, deps);
    return refuse(405, "That cannot be done here.");
  }
  return refuse(404, "There is nothing at that address.");
}
