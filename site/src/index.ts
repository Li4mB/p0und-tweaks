// p0undtweaks.dev. The pages are static files; this Worker only answers
// /api/* (the review board). See wrangler.jsonc: `run_worker_first`.

import { handleApi } from "./api.ts";

export default {
  async fetch(request, env): Promise<Response> {
    const url = new URL(request.url);
    if (!url.pathname.startsWith("/api/")) {
      // Not expected to arrive here, but if it does it is a page.
      return env.ASSETS.fetch(request);
    }
    try {
      return await handleApi(request, env);
    } catch (error) {
      console.error(
        JSON.stringify({
          message: "api request failed",
          path: url.pathname,
          method: request.method,
          error: error instanceof Error ? error.message : String(error),
        }),
      );
      return new Response(JSON.stringify({ error: "Something went wrong. Try again." }), {
        status: 500,
        headers: {
          "Content-Type": "application/json; charset=utf-8",
          "Cache-Control": "no-store",
          "X-Content-Type-Options": "nosniff",
        },
      });
    }
  },
} satisfies ExportedHandler<Env>;
