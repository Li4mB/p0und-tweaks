# Run sheet: final evening test (Phase 7 acceptance)

## Purpose
Show that the whole thing works the way you will really use it: agents working in VS Code, each game launched from its normal launcher, the profile applies, you play a match, you exit, everything goes back, and no anti-cheat complains at any point. `p0und report` then compares the starting state with the tuned state for both games.

Do the stages in order. Stages 1 to 6 clear every item still marked "pending live verification" in the report; stage 7 is the evening itself. A stage that fails stops the evening: fix or record it first.

## Prerequisites
- [ ] Windows 11, the Dell SE2725HG on DisplayPort at 1920x1080 200 Hz native, side monitors in their normal layout. Note the layout.
- [ ] `p0und` and `p0und-agent` built (`cargo build --release --workspace`). Put both exes in a folder under Program Files (an administrator-only folder). Install from a user-writable folder only with `--allow-user-writable-path`, which is not recommended.
- [ ] An elevated terminal (right-click, Run as administrator) for stage 1.
- [ ] Data folders: a release build ignores the `P0UND_DATA_DIR` environment variable on purpose (the elevated agent must not take its journal location from the environment). Only a debug build, or a build made with `--features dev-data-dir` (for example `cargo build --release -p p0und-agent -p p0und-cli --features dev-data-dir`), honours it, for throwaway runs such as `--smoke` in a temp folder. The sheets here use the real folders.
- [ ] PresentMon 2.x console exe placed by you in `%LOCALAPPDATA%\p0und\tools\` (the app never downloads it).
- [ ] Router: write down the model and whether SQM is on or off right now, and your game endpoints (host or IP).
- [ ] VS Code with the project you normally work in, and a coding agent you can start on a real task.
- [ ] Both games installed; launchers: Epic launcher (Fortnite), Riot Client (Valorant).

## Safety
- Launch each game only from its normal launcher. The app never touches the game, the launcher or the anti-cheat.
- If anything looks wrong at any point (a warning, a kick, a black screen, side monitors moved): stop, run `p0und revert --all`, then `p0und status`, then note it in the table below.
- Manual NVIDIA Control Panel or Windows display changes are not journaled. `p0und revert --all` does not undo them; use the "Final cleanup" steps in the stretch sheets.
- A stretched resolution written into a game's `GameUserSettings.ini` is undone with `p0und restore-config fortnite|valorant --yes` (game closed; the `.p0und.bak` backup is put back and kept). `p0und status` shows `game configs differing from their backup: N`.

## Stage 1: first-time install, ETW test, idle footprint
- [ ] Elevated terminal: `p0und install` (dry run, read the plan), then `p0und install --yes`. Log off and on, or run the task from Task Scheduler.
- [ ] `p0und status` shows `agent: running`.
- [ ] Elevated, from the repo: `P0UND_LIVE=1 cargo test -p p0und-win --test live_etw -- --ignored`. Note pass or fail.
- [ ] SHIP GATE. Elevated agent (so ETW is running; `p0und status` shows `idle mode: etw`), nothing heavy running: `scripts\measure-idle.ps1 -Minutes 8`. Pass is `RESULT: PASS` (agent under 10 MB private memory, under 1 s CPU per hour). This elevated ETW run must pass before you rely on the app; if it fails, do not use it during play. A run in the polling fallback (`idle mode: polling fallback ...` in `p0und status`, or the banner on the UI dashboard) does not count and may exceed the budget: start the elevated agent and measure again. The CSV lands in `%LOCALAPPDATA%\p0und\results\idle-*.csv` and `p0und report` reads it.
- [ ] `p0und hw` lists your CPU, GPU, RAM and network adapter and sensible advice.

## Stage 2: display and NVIDIA scaling, by eye
Run `fortnite-stretch.md` and `valorant-stretch.md`. The extra checks here are the ones a read-back cannot confirm:
- [ ] At a stretched mode with NVIDIA scaling set to GPU full-screen, the picture really fills the monitor. Look at it.
- [ ] After a reboot, the driver has not kept a stretched mode or scaling setting. Native 1920x1080 200 Hz is back.
- [ ] If you can, put a side monitor to the right of or below the primary and confirm shrinking the primary does not shift it.

## Stage 3: PresentMon and the baseline
Run `presentmon-capture.md` (anti-cheat check, CSV columns), then `baseline-ab.md` (condition A and the noise floor). Everything later is judged against that noise.

## Stage 4: network
Run `network-baseline.md`: `p0und bench net`, then `p0und bench net --bufferbloat` (it asks you to type yes), then again with router SQM on. This is the first real run against your game endpoints.

## Stage 5: dev mode
Run `dev-load-abc.md` (A, B, C with `p0und devload`, then a real agent session). Also confirm the limits lift within 1 s when the game exits.
- [ ] VS Code profile: run `p0und vscode-profile`. It writes `%APPDATA%\p0und\vscode\p0und-gaming.code-profile` (or the folder you give with `--out DIR`) and prints the import steps. It does not change VS Code. In VS Code run "Profiles: Import Profile...", choose "Select File", pick that file, and note whether it imports cleanly and which settings it brings in.
- [ ] Apply the `.wslconfig` change yourself and run `wsl --shutdown`; confirm WSL honours the memory and processor caps. The app never runs `wsl --shutdown`.
- [ ] With VS Code open during a game, `p0und status` prints `can: ... dev mode yes` (the capability only; it does not list the limits). Check the limits by eye as in `dev-load-abc.md`: devload runs slower in condition C than B, and the game's frame times hold. Ctrl+C on `p0und devload` ends it cleanly.

## Stage 6: driver and adapter write round trips
- [ ] NVIDIA driver profile: `P0UND_LIVE=1 P0UND_LIVE_WRITE=1 cargo test -p p0und-win --test live_nvdrs live_nvdrs_write_roundtrip -- --ignored --nocapture`. It only touches a throwaway `p0und-selftest` profile. Note pass or fail.
- [ ] Network adapter: with no game running, apply ONE `nic_*` tweak from the Tweaks page of the app (needs a Realtek adapter; the first standing apply also stores the starting snapshot). Run `p0und report`: the tweak shows "changed" with both values. Revert it in the app, run `p0und report` again: "unchanged". Then `p0und status` shows nothing pending.
- [ ] Confirm `%LOCALAPPDATA%\p0und\snapshot-start.json` exists and its date is from before your first standing change. It can contain local file paths (for example game config locations): it stays on this PC, do not share it.

## Stage 7: the evening test
Before you start: no game open, `p0und status` shows `pending journal entries: 0`, then run `p0und report` once and keep the file as the "before" copy (rename it, for example `report-before.md`).

For each game (Fortnite first, then Valorant):
- [ ] Start your coding agent in VS Code on a real task (builds, searches, tests). Leave it working.
- [ ] Launch the game from its normal launcher (Epic launcher, or Riot Client). Do not start anything else by hand.
- [ ] While it loads, watch for any anti-cheat message. Note the time of any you see.
- [ ] Once in the lobby or range, run `p0und status`. It prints the agent version, `active game: <game>`, `pending journal entries: N` (usually above 0 while the profile is applied), `elevated`, the adapter and power scheme, `test tweak applied`, `stretch armed for`, and a `can:` line. It does not list the individual changes, so check them by eye: the stretched mode is on (if enabled), vibrance is at your game level, and VS Code and the agent's tools run at reduced priority (Task Manager, Details). Note what you see.
- [ ] Play a full match (or at least 20 minutes). Optionally run `p0und bench capture --game <game> --seconds 90 --label E-<game>` mid-match.
- [ ] Exit the game normally through the game's own menu. Do not end it from Task Manager.
- [ ] Within a few seconds: display back to native 1920x1080 200 Hz, side monitors where they were, vibrance back to your normal level, VS Code and the agent's tools back to normal speed (dev processes restored).
- [ ] `p0und status` shows `active game: none` and `pending journal entries: 0`.

When both games are done:
- [ ] `p0und report`. Open `%LOCALAPPDATA%\p0und\results\report-<date>.md`. The result line must say PASS.
- [ ] Compare it with `report-before.md`: the starting snapshot and the current state agree for every tweak you did not apply on purpose.

## What to look for
- No anti-cheat warning, kick, "unsupported software" message or crash at any point: launcher, loading, match, exit.
- Display back to native, vibrance back, side monitors unmoved.
- Dev processes (VS Code, the agent's builds, WSL) back to their normal priority after the game closes.
- `p0und status` after exit: nothing pending. `p0und report` result: PASS.
- Any tweak the report shows as "changed" that you did not apply: note which, and run `p0und revert --all`.

## Pass / fail
| Check | Pass (yes / no) | Notes |
|---|---|---|
| Stage 1: install, ETW test, idle under budget | | |
| Stage 2: stretched mode fills the screen, native returns | | |
| Stage 3: PresentMon works with anti-cheat, baseline recorded | | |
| Stage 4: network baseline and bufferbloat recorded | | |
| Stage 5: dev mode confinement and restore | | |
| Stage 6: driver and adapter round trips revert cleanly | | |
| Fortnite: no anti-cheat warning at any point | | |
| Fortnite: profile applied, everything reverted on exit | | |
| Valorant: no anti-cheat warning at any point | | |
| Valorant: profile applied, everything reverted on exit | | |
| `p0und report`: result PASS | | |
| Report compared with the "before" report: no unexplained change | | |

Overall (go / no-go / changed approach):

## What to send back
- `%LOCALAPPDATA%\p0und\results\report-<date>.md` (and `report-before.md`). It holds no account details, only product names and tweak values. Do not send `snapshot-start.json`; it can contain local file paths.
- This sheet with the table filled in, plus the filled tables from the other sheets you ran.
- Any anti-cheat message, exactly as shown, with the time and which game.
- The last lines of `%LOCALAPPDATA%\p0und\agent.log` if anything failed.
- To clear the "pending live verification" list in the report, write the file names of the sheets you finished, one per line, in `%LOCALAPPDATA%\p0und\results\run-sheets-done.txt`.
