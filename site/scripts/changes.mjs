// Writes public/changes.html: every line of the app's CHOOSE TWEAKS screen
// with the exact settings behind it. The data comes from the app's own
// catalogue (data/tweaks.json, made by `cargo run -p p0und-ui --example
// dump_tweaks`), so the page says what the program does, not what someone
// remembered it doing.
//
//   node scripts/changes.mjs            use data/tweaks.json as it is
//   node scripts/changes.mjs --refresh  ask the app's code again first

import { execFileSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const site = join(dirname(fileURLToPath(import.meta.url)), "..");
const repo = join(site, "..");
const dataFile = join(site, "data", "tweaks.json");

if (process.argv.includes("--refresh")) {
  const json = execFileSync("cargo", ["run", "-q", "-p", "p0und-ui", "--example", "dump_tweaks"], {
    cwd: repo,
    encoding: "utf8",
    maxBuffer: 16 * 1024 * 1024,
  });
  JSON.parse(json);
  writeFileSync(dataFile, json.replace(/\r\n/g, "\n"));
}

const data = JSON.parse(readFileSync(dataFile, "utf8"));
const SOURCE = "https://github.com/Li4mB/p0und-tweaks";

const esc = (text) =>
  String(text).replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");

const GAME = { fortnite: "Fortnite", valorant: "Valorant" };

/** A stored value as a person would read it. */
function shownValue(value) {
  const typed = /^(dword|qword|sz|expand_sz):(.*)$/s.exec(value);
  if (!typed) return value;
  return typed[1] === "sz" || typed[1] === "expand_sz" ? `"${typed[2]}"` : typed[2];
}

/** One changed setting as [where it lives, which setting, what it is set to]. */
function row({ key, value }) {
  const adapter = (text) => text.replaceAll(data.adapter, "<your network adapter>");
  switch (key.t) {
    case "Registry": {
      const hive = { Hkcu: "HKEY_CURRENT_USER", Hklm: "HKEY_LOCAL_MACHINE" }[key.hive] ?? key.hive;
      return ["Windows registry", `${hive}\\${adapter(key.path)} : ${key.name}`, shownValue(value)];
    }
    case "ServiceRunning":
      return ["Windows service", key.name, value === "stop" ? "stopped while a game is open, started again after" : value];
    case "ActivePowerScheme":
      return ["Power plan", "the plan in use", `plan ${value} (Windows' own High performance plan)`];
    case "PowerSetting": {
      const plan = key.scheme === data.plan ? "your current plan" : `plan ${key.scheme}`;
      const supply = key.ac ? "on mains power" : "on battery";
      return ["Power plan setting", `${plan}, ${supply}: ${key.subgroup} / ${key.setting}`, value];
    }
    case "NvDrs": {
      const game = GAME[key.profile.replace(/^p0und-/, "")] ?? key.profile;
      if (key.setting === 0) {
        return ["NVIDIA driver profile", `${game}: a profile of its own`, "made only if the game has none, removed again after"];
      }
      const id = `0x${Number(key.setting).toString(16).toUpperCase().padStart(8, "0")}`;
      return ["NVIDIA driver profile", `${game}: driver setting ${id}`, value];
    }
    case "Shell": {
      const dscp = /^qos\.dscp\.(\w+)$/.exec(key.id);
      if (dscp) {
        return ["Windows QoS policy", `for the ${GAME[dscp[1]] ?? dscp[1]} program`, `DSCP ${value}`];
      }
      const nic = /^nic\.(\w+)$/.exec(key.id);
      if (nic) {
        return ["Network adapter property", nic[1].replaceAll("_", " "), value === "0" ? "off" : value];
      }
      return ["Windows setting", key.id, value];
    }
    default:
      return [key.t, JSON.stringify(key), value];
  }
}

function needs(requirement) {
  const build = /^WindowsBuildAtLeast\((\d+)\)$/.exec(requirement);
  if (build) return `Windows build ${build[1]} or newer`;
  return (
    {
      NvidiaGpu: "an NVIDIA graphics card",
      NvidiaDisplay: "a screen plugged into an NVIDIA card",
      RealtekNic: "a Realtek wired network adapter",
    }[requirement] ?? requirement
  );
}

function facts(tweak) {
  const list = [];
  list.push(tweak.when === "PerSession" ? "Only while a game is open" : "Stays on while the switch is on");
  if (tweak.needs_restart) list.push("Needs a restart to take effect");
  if (tweak.requires.length > 0) list.push(`Needs ${tweak.requires.map(needs).join(" and ")}`);
  if (tweak.risk === "Medium") list.push("Handle with care");
  return list;
}

function tweakHtml(tweak) {
  const rows = tweak.sets.map(row);
  const table =
    rows.length === 0
      ? `<p class="dim">This one changes no fixed setting. It acts on the apps on your own list while a game is open.</p>`
      : `<div class="table-wrap"><table>
            <thead><tr><th scope="col">WHERE</th><th scope="col">WHAT</th><th scope="col">SET TO</th></tr></thead>
            <tbody>
${rows.map((r) => `              <tr>${r.map((cell) => `<td>${esc(cell)}</td>`).join("")}</tr>`).join("\n")}
            </tbody>
          </table></div>`;
  return `        <div class="tweak">
          <p>${esc(tweak.description)}</p>
          <p class="tags">${facts(tweak).map((fact) => `<span>${esc(fact)}</span>`).join("")}</p>
          ${table}
          <p class="hint">In the source as <code>${esc(tweak.id)}</code></p>
        </div>`;
}

function lineHtml(line) {
  return `      <article class="change" id="${esc(line.key)}">
        <h3>${esc(line.name.toUpperCase())}</h3>
${line.tweaks.map(tweakHtml).join("\n")}
      </article>`;
}

const simple = data.lines.filter((line) => !line.expert);
const expert = data.lines.filter((line) => line.expert);
const count = data.lines.reduce((n, line) => n + line.tweaks.reduce((m, t) => m + t.sets.length, 0), 0);

const html = `<!doctype html>
<!-- Made by scripts/changes.mjs from data/tweaks.json. Do not edit by hand. -->
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Every setting p0undUI can change</title>
  <meta name="description" content="The full list of Windows, driver and network settings p0undUI can change, with the exact keys and values, made from the app's own source code.">
  <meta name="theme-color" content="#050705">
  <link rel="canonical" href="https://p0undtweaks.dev/changes">
  <link rel="icon" href="/favicon.ico" sizes="any">
  <link rel="icon" type="image/png" sizes="32x32" href="/img/icon-32.png">
  <link rel="stylesheet" href="/css/site.css">
</head>
<body>
  <a class="skip" href="#main">Skip to the page</a>
  <header class="top">
    <div class="wrap">
      <a class="brand" href="/"><img class="pixels" src="/img/wordmark.png" width="110" height="16" alt="p0undUI"></a>
      <nav class="nav" aria-label="Site">
        <a href="/#download">DOWNLOAD</a>
        <a href="/#how">HOW IT WORKS</a>
        <a href="/changes" aria-current="page">WHAT IT CHANGES</a>
        <a href="/reviews">REVIEWS</a>
        <a href="${SOURCE}">SOURCE</a>
      </nav>
    </div>
  </header>

  <main id="main">
    <section>
      <div class="wrap">
        <h1>EVERY SETTING IT CAN CHANGE</h1>
        <p class="lead">This is the whole list: ${data.lines.length} lines on the CHOOSE TWEAKS screen, ${count} settings behind them. Nothing is changed unless its line is ticked and the switch is on, and each change is written down first so it can be put back.</p>
        <p class="dim">The list is made from the app's own <a href="${SOURCE}/tree/main/crates/core/src/catalogue">source code</a>, not typed up by hand. Where it says &lt;your network adapter&gt; or "your current plan", the app fills in the one on your PC.</p>
      </div>
    </section>

    <section>
      <div class="wrap">
        <h2>THE EVERYDAY ONES</h2>
        <p class="dim">These are what the switch turns on the first time, on a PC that can use them.</p>
${simple.map(lineHtml).join("\n")}
      </div>
    </section>

    <section>
      <div class="wrap">
        <h2>THE EXPERT ONES</h2>
        <p class="dim">Off until you tick them yourself. Some need a restart, and some help on one PC and not on another.</p>
${expert.map(lineHtml).join("\n")}
      </div>
    </section>

    <section>
      <div class="wrap">
        <h2>WHAT A GAME'S SETUP CAN CHANGE</h2>
        <div class="cards">
          <div class="card">
            <h3>SCREEN</h3>
            <p>Stretched and black bars switch the screen's resolution, and the graphics driver's scaling on NVIDIA cards, when you press PLAY. Both are put back when the game closes.</p>
            <p class="dim">For Fortnite and Valorant it also writes that size into the game's own settings file (GameUserSettings.ini), only while the game is closed, after saving a copy. That is the one game file p0undUI ever edits.</p>
          </div>
          <div class="card">
            <h3>COLOURS</h3>
            <p>Sets NVIDIA's digital vibrance for the screen while that game is in front, and puts your desktop level back when it is not.</p>
          </div>
          <div class="card">
            <h3>QUIET MODE</h3>
            <p>Holds coding apps (editors, build tools) to a lower priority and fewer processor cores while a game is open, and restores them after. It never touches a game, a launcher or an anti-cheat program.</p>
          </div>
        </div>
      </div>
    </section>

    <section>
      <div class="wrap">
        <h2>WHAT IT NEVER CHANGES</h2>
        <ul class="plain no">
          <li>A game's program files or its memory.</li>
          <li>Anti-cheat software, Secure Boot, the TPM, or Windows Defender and its protections.</li>
          <li>Your firmware (BIOS) or any driver files. No kernel driver is installed.</li>
          <li>Anything on the network side beyond the settings listed above. The app does not phone home; its one use of the network is the optional connection test in the expert tools, which asks first.</li>
        </ul>
        <p><a class="link" href="/#download">BACK TO THE DOWNLOAD</a></p>
      </div>
    </section>
  </main>

  <footer>
    <div class="wrap">
      <p>p0undUI is open source under the MIT licence: <a href="${SOURCE}">${SOURCE.replace("https://", "")}</a>. It is an independent project, not affiliated with Epic Games, Riot Games, NVIDIA or Microsoft.</p>
    </div>
  </footer>
</body>
</html>
`;

writeFileSync(join(site, "public", "changes.html"), html);
console.log(`changes.html: ${data.lines.length} lines, ${count} settings`);
