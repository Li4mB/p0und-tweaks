// The spam check: Cloudflare Turnstile, verified here on the server.

const SITEVERIFY = "https://challenges.cloudflare.com/turnstile/v0/siteverify";

export type Check = {
  /** What the widget put in the form. Single use. */
  token: unknown;
  secret: string | undefined;
  ip: string | null;
  /** The form this check must have been made for. */
  action: string;
  /** The sites this check must have been made on. */
  hostnames: readonly string[];
  fetcher?: typeof fetch;
};

/**
 * Whether the visitor passed the check, for this form, on this site. Any
 * doubt is a no: a failed check, a check made for another form or on another
 * site, and a check that could not be verified at all.
 */
export async function verifyTurnstile(check: Check): Promise<boolean> {
  const { token, secret, ip, action, hostnames } = check;
  if (typeof token !== "string" || token.length === 0 || token.length > 2048) return false;
  if (typeof secret !== "string" || secret.length === 0 || hostnames.length === 0) return false;
  const body = new URLSearchParams({ secret, response: token });
  if (ip) body.set("remoteip", ip);
  let result: unknown;
  try {
    const response = await (check.fetcher ?? fetch)(SITEVERIFY, {
      method: "POST",
      headers: { "Content-Type": "application/x-www-form-urlencoded" },
      signal: AbortSignal.timeout(10_000),
      body,
    });
    if (!response.ok) return false;
    result = await response.json();
  } catch {
    return false;
  }
  if (typeof result !== "object" || result === null) return false;
  const { success, action: madeFor, hostname } = result as Record<string, unknown>;
  return success === true && madeFor === action && typeof hostname === "string" && hostnames.includes(hostname);
}
