// What a review may be, and what of it visitors get to see. No I/O here.

export const LIMITS = {
  /** Longest name, in characters. */
  name: 24,
  /** Shortest and longest review text, in characters. */
  minBody: 10,
  body: 600,
  /** Reviews on one page of the board. */
  perPage: 10,
  /** Reviews that may wait for approval at once. */
  maxPending: 200,
  /** Highest page number that is answered. */
  maxPage: 1000,
} as const;

export type NewReview = { name: string; rating: number; body: string };

export type Parsed = { ok: true; review: NewReview } | { ok: false; error: string };

export type ReviewRow = {
  id: number;
  name: string;
  rating: number;
  body: string;
  status: string;
  created_at: string;
  approved_at: string | null;
};

export type PublicReview = { id: number; name: string; rating: number; body: string; date: string };

// Control characters (but not the line break) and the invisible format
// characters that are used to hide text or flip its direction.
const UNSHOWABLE = /[\u0000-\u0009\u000B-\u001F\u007F-\u009F​-‏‪-‮⁠-⁤﻿]/g;
const LINK = /https?:\/\/|www\./i;

function length(text: string): number {
  return [...text].length;
}

/** One line: unshowable characters out, runs of blanks to one space. */
function oneLine(text: string): string {
  return text.replace(/\t/g, " ").replace(UNSHOWABLE, "").replace(/\s+/g, " ").trim();
}

/** Several lines: Windows line ends to plain ones, at most one empty line in a row. */
function lines(text: string): string {
  return text
    .replace(/\r\n?/g, "\n")
    .replace(/\t/g, " ")
    .replace(UNSHOWABLE, "")
    .replace(/[^\S\n]+/g, " ")
    .replace(/ ?\n ?/g, "\n")
    .replace(/\n{3,}/g, "\n\n")
    .trim();
}

/** Check and tidy a review as it arrives. The text is kept as plain text; nothing in it is ever markup. */
export function parseReview(input: unknown): Parsed {
  if (typeof input !== "object" || input === null || Array.isArray(input)) {
    return { ok: false, error: "That did not look like a review." };
  }
  const { name, rating, body } = input as Record<string, unknown>;
  if (typeof name !== "string" || typeof body !== "string") {
    return { ok: false, error: "A review needs a name and some words." };
  }
  if (typeof rating !== "number" || !Number.isInteger(rating) || rating < 1 || rating > 5) {
    return { ok: false, error: "Pick 1 to 5 stars." };
  }
  const cleanName = oneLine(name);
  const cleanBody = lines(body);
  if (cleanName.length === 0) {
    return { ok: false, error: "Add a name." };
  }
  if (length(cleanName) > LIMITS.name) {
    return { ok: false, error: `Keep the name to ${LIMITS.name} letters.` };
  }
  if (length(cleanBody) < LIMITS.minBody) {
    return { ok: false, error: "Say a little more about it." };
  }
  if (length(cleanBody) > LIMITS.body) {
    return { ok: false, error: `Keep the review to ${LIMITS.body} letters.` };
  }
  if (LINK.test(cleanName) || LINK.test(cleanBody)) {
    return { ok: false, error: "Reviews cannot hold links." };
  }
  return { ok: true, review: { name: cleanName, rating, body: cleanBody } };
}

/** The page asked for: a whole number from 1, at most `LIMITS.maxPage`. Anything else is page 1. */
export function parsePage(raw: string | null): number {
  if (raw === null || !/^\d{1,12}$/.test(raw)) return 1;
  const page = Number(raw);
  if (page < 1) return 1;
  return Math.min(page, LIMITS.maxPage);
}

/** What a visitor sees of a stored review: no status, no times beyond the day it was written. */
export function publicReview(row: ReviewRow): PublicReview {
  return { id: row.id, name: row.name, rating: row.rating, body: row.body, date: row.created_at.slice(0, 10) };
}

/** How many reviews are shown and their average, to one decimal. */
export function summary(count: number | null, sum: number | null): { count: number; average: number | null } {
  if (!count || sum === null) return { count: 0, average: null };
  return { count, average: Math.round((sum / count) * 10) / 10 };
}
