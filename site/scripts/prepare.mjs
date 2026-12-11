// Puts the current setup file where the site serves it from, and writes its
// version, size and SHA-256 into the pages, so the site can never offer one
// file and describe another.
//
//   node scripts/prepare.mjs
//
// The setup file is built by ..\scripts\build-installer.ps1 and is not kept
// in git; it is copied into public/files/ here.

import { createHash } from "node:crypto";
import { copyFileSync, mkdirSync, readFileSync, readdirSync, rmSync, statSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const site = join(dirname(fileURLToPath(import.meta.url)), "..");
const repo = join(site, "..");

const cargo = readFileSync(join(repo, "Cargo.toml"), "utf8");
const version = /^version\s*=\s*"([^"]+)"/m.exec(cargo)?.[1];
if (!version) throw new Error("could not read the version from Cargo.toml");

const file = `p0undUI-setup-${version}.exe`;
const built = join(repo, "target", "installer", file);
let bytes;
try {
  bytes = readFileSync(built);
} catch {
  throw new Error(`${built} is missing. Build it first: scripts\\build-installer.ps1`);
}

const sha256 = createHash("sha256").update(bytes).digest("hex").toUpperCase();
const megabytes = (statSync(built).size / (1024 * 1024)).toFixed(1);

const files = join(site, "public", "files");
mkdirSync(files, { recursive: true });
for (const old of readdirSync(files)) {
  if (old.endsWith(".exe") && old !== file) rmSync(join(files, old));
}
copyFileSync(built, join(files, file));

const values = { version, size: `${megabytes} MB`, sha256, file };
for (const page of ["index.html"]) {
  const path = join(site, "public", page);
  let html = readFileSync(path, "utf8");
  for (const [name, value] of Object.entries(values)) {
    // <tag ... data-release="name" ...>old text</tag>
    html = html.replace(
      new RegExp(`(<[^>]*\\bdata-release="${name}"[^>]*>)[^<]*(<)`, "g"),
      (_all, open, close) => `${open}${value}${close}`,
    );
  }
  html = html.replace(/(<a\b[^>]*\bdata-release-link\b[^>]*\bhref=")[^"]*(")/g, `$1/files/${file}$2`);
  writeFileSync(path, html);
}

console.log(`release ${version}: ${file}, ${megabytes} MB, SHA-256 ${sha256}`);

// The page that lists every setting is made from the app's own catalogue.
await import("./changes.mjs");
