// Who may use the admin side: whoever holds the key.

/** A key shorter than this is treated as no key at all. */
const MIN_KEY = 32;

async function digest(text: string): Promise<Uint8Array> {
  return new Uint8Array(await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text)));
}

/**
 * Whether `given` is the admin key. Both are hashed first, so the compare
 * always runs over the same number of bytes and takes the same time whatever
 * was sent. With no key configured (or a short one) nothing matches.
 */
export async function keyMatches(given: string | null | undefined, expected: string | undefined): Promise<boolean> {
  if (typeof expected !== "string" || expected.length < MIN_KEY) return false;
  if (typeof given !== "string" || given.length === 0) return false;
  const [a, b] = await Promise.all([digest(given), digest(expected)]);
  let difference = 0;
  for (let i = 0; i < a.length; i++) difference |= a[i] ^ b[i];
  return difference === 0;
}

/** The key in `Authorization: Bearer <key>`, if that is how it was sent. */
export function bearer(request: Request): string | null {
  const header = request.headers.get("Authorization");
  if (!header) return null;
  const match = /^Bearer\s+(\S+)$/i.exec(header.trim());
  return match ? match[1] : null;
}
