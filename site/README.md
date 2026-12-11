# p0undtweaks.dev

The site that hands out p0undUI: a home page with the download, a review
board, and a private page where reviews are approved before they show.

It is one Cloudflare Worker (`p0undtweaks-site`). The pages in `public/` are
plain files; the Worker in `src/` only answers `/api/*`. Reviews live in the
D1 database `p0undtweaks-reviews`.

## Approving reviews

Open <https://p0undtweaks.dev/admin> and paste the admin key. The key is in
`site/.admin-key` on the PC the site was set up from (that file is not in
git). The browser remembers it until you press FORGET KEY.

- **WAITING** lists new reviews. SHOW IT makes one public; DELETE removes it.
- **SHOWN** lists the public ones, in case one has to come down.

To change the key: put a new long random value in `.admin-key`, then
`npx wrangler secret put ADMIN_KEY < .admin-key`.

## Putting out a new version of the app

1. Build the setup file: `..\scripts\build-installer.ps1`
2. From this folder: `npm run deploy`

`deploy` first runs `scripts/prepare.mjs`, which copies the setup file into
`public/files/` and writes its version, size and SHA-256 into the home page,
so the page can never describe one file and serve another. Commit the
changed `public/index.html` afterwards.

## Working on it

```
npm install
npm test          # the review rules, the key check, the API against real SQL
npm run check     # types
npm run dev       # http://127.0.0.1:8787 with a local database
```

Before the first `npm run dev`: `npx wrangler d1 migrations apply
p0undtweaks-reviews --local`, and a `.dev.vars` file with `TURNSTILE_SECRET`,
`TURNSTILE_SITEKEY`, `TURNSTILE_HOSTNAMES` and `ADMIN_KEY` (Cloudflare
publishes test keys for the first two). With test keys the check never
passes for this site's rules, so posting a review only works on the real
site; everything else works locally.

## What is kept about visitors

Nothing. A review is stored as a name, a score and the words. The visitor's
address is used for the spam check and the per-minute limit and is not
stored. Request logs are switched off; only errors the Worker prints are
kept.

## Rules worth keeping

- Reviews are put on the page as text, never as markup (`public/js/stars.js`).
- The spam check is verified on the server, for the `review` form and for
  this site's hostnames only (`src/turnstile.ts`). Any doubt is a no.
- No made-up reviews, download counts or speed claims on the pages.
