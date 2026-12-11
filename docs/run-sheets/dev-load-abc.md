# Run sheet: dev-load conditions A, B, C (Phase 3 proof, T6)

## Purpose
Show whether dev mode confinement keeps frame times intact while dev work runs.
- A: game alone
- B: game plus `p0und devload`, dev mode disabled (unconfined)
- C: game plus `p0und devload`, dev mode enabled (confined)

Then a second pass with a real VS Code agent session in place of the synthetic load.

## Prerequisites
- Baseline and noise floor recorded (`baseline-ab.md`). PresentMon in `%LOCALAPPDATA%\p0und\tools\`.
- VS Code open with the project you normally work in, so confinement has a real process tree to hold.
- Scene: Fortnite = saved replay or Creative/Playground fixed route; Valorant = Practice range, same fixed 90 s route.

## Safety
- Launch each game only from its normal launcher. The app never touches the game.
- Dev mode only limits VS Code and its child processes, never the game.
- If anything looks wrong, stop and run `p0und revert --all`, then `p0und status` to confirm.
- To switch dev mode between conditions: set Dev mode enabled/disabled on the Dev mode page of the UI (or in `%APPDATA%\p0und\devmode.toml`).

## Procedure per game
Each condition is 4 captures of 90 s in the same scene; the first (after a 30 s warm-up) is discarded and 3 are kept. Results land in `%LOCALAPPDATA%\p0und\results\`.
- [ ] Launch the game, load the scene, wait 30 s.
- [ ] Condition A (dev mode disabled): `p0und bench capture --game fortnite --seconds 90 --label A-warm`, then `A-r1`, `A-r2`, `A-r3` (use `--game valorant` for Valorant).
- [ ] Condition B (dev mode disabled): open a VS Code INTEGRATED terminal (Terminal > New Terminal inside VS Code) and run `p0und devload --minutes 12` there. Do not use a separate Windows Terminal or PowerShell window: the load must be a child of `Code.exe` so it sits inside the VS Code process tree that condition C confines. Wait 30 s, then capture `B-warm`, `B-r1`, `B-r2`, `B-r3` the same way. The 12 minutes cover the 30 s wait plus four 90 s captures with gaps; the load loops until time is up.
- [ ] Set Dev mode enabled. Run `p0und status` and confirm confinement is active once the game is detected.
- [ ] Condition C: in the VS Code integrated terminal run the same `p0und devload --minutes 12`, wait 30 s, capture `C-warm`, `C-r1`, `C-r2`, `C-r3`.
- [ ] When each devload finishes, record the iterations completed in the 12 minutes and the mean iteration time that it prints, under B and under C. The drop from B to C is the slowdown caused by confinement.
- Notes on devload: each iteration builds a generated crate with `cargo` (offline, in a temp folder that is deleted afterwards), searches files, and hashes data with `node`; add `--repo PATH` (a folder containing `.git`, for example the project open in VS Code) to also search that repo and run `git status` in it. Use the same flags for B and C. A tool that is not on PATH is skipped and printed as a `note:` line; if one appears, write it in the result. devload starts these steps as its own child processes and sets no priorities itself, so only dev mode changes how fast it runs.
- [ ] Exit the game. Confirm limits lift within 1 s (`p0und status` shows nothing applied).
- [ ] Second pass: repeat B and C, but instead of `p0und devload` run a real VS Code agent session doing normal work (builds, searches, tests). Labels `B-agent-r1..r3`, `C-agent-r1..r3`. Describe the work the agent did.
- [ ] Compare in the Bench page of the UI, or run `p0und report`.

## Pass rule
C's 1% low is within 5% of A's. Or B's 1% low is already within 5% of A's; then confinement is unnecessary for that load, and the result says so. Also: C's p99 frame time is no worse than A's beyond the noise bound from `baseline-ab.md`.

## Record result here (one table per game; synthetic load)
Game: ______  Date: ______

| Condition | Avg FPS | 1% low | 0.1% low | p99 frame time (ms) | devload iterations in 12 min / mean iteration time |
|---|---|---|---|---|---|
| A (mean of 3) | | | | | n/a |
| B (mean of 3) | | | | | |
| C (mean of 3) | | | | | |
| B vs A, 1% low (%) | | | | | |
| C vs A, 1% low (%) | | | | | |
| Noise bound (from baseline) | | | | | |

Second pass (real agent session):

| Condition | Avg FPS | 1% low | 0.1% low | p99 frame time (ms) | Agent work description |
|---|---|---|---|---|---|
| B-agent (mean of 3) | | | | | |
| C-agent (mean of 3) | | | | | |
| C-agent vs A, 1% low (%) | | | | | |

Pass (C within 5% of A / B already within 5% so confinement unnecessary / fail):

Verdict (go / no-go / changed approach):
