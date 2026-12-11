# Run sheet: baseline and noise floor (T8)

## Purpose
Measure condition A (game alone) in each game, and the noise floor: two identical back-to-back sets of runs. A later tweak is only "kept" if its improvement exceeds this noise. Record avg FPS, 1% low, 0.1% low, p99 frame time and the noise bound.

## Prerequisites
- PresentMon placed in `%LOCALAPPDATA%\p0und\tools\`, and the check in `presentmon-capture.md` done.
- Dev mode disabled. No `p0und devload` running. Same monitor mode (1080p, 200 Hz, native) and same in-game settings for every run.
- Scene: Fortnite = saved replay or Creative/Playground fixed route; Valorant = Practice range, same fixed 90 s route.

## Safety
- Launch each game only from its normal launcher (Epic launcher; Riot Client).
- The app never touches the game.
- If anything looks wrong, stop and run `p0und revert --all`.

## Procedure per game (set 1, then set 2)
Each set is 3 recorded runs of 90 s in the same scene. The first capture after a 30 s warm-up is discarded, so do 4 captures per set and keep the last 3. Results land in `%LOCALAPPDATA%\p0und\results\`.
- [ ] Launch the game from its launcher, load the scene, wait 30 s.
- [ ] Discarded run: `p0und bench capture --game fortnite --seconds 90 --label A-set1-warm` (use `--game valorant` for Valorant)
- [ ] Run 1: `p0und bench capture --game fortnite --seconds 90 --label A-set1-r1`
- [ ] Run 2: `p0und bench capture --game fortnite --seconds 90 --label A-set1-r2`
- [ ] Run 3: `p0und bench capture --game fortnite --seconds 90 --label A-set1-r3`
- [ ] Change nothing. Repeat for set 2 with labels `A-set2-warm`, `A-set2-r1`, `A-set2-r2`, `A-set2-r3`. A game restart between sets is optional; note whether you did one.
- [ ] Open the Bench page of the UI (or run `p0und report`) to read avg FPS, 1% low, 0.1% low and p99 frame time per run.
- [ ] Noise bound = max minus min across the 6 kept runs, per metric. Also note the difference between the two set means.

## Record result here (copy this table for each game)
Game: ______  Date: ______  Build: ______

| Run | Avg FPS | 1% low | 0.1% low | p99 frame time (ms) |
|---|---|---|---|---|
| Set 1 r1 | | | | |
| Set 1 r2 | | | | |
| Set 1 r3 | | | | |
| Set 1 mean | | | | |
| Set 2 r1 | | | | |
| Set 2 r2 | | | | |
| Set 2 r3 | | | | |
| Set 2 mean | | | | |
| Noise bound (range across 6 runs) | | | | |
| Set 1 vs set 2 mean difference | | | | |

Decision rule reminder: a tweak is kept only if the ranges of its 3 runs and the baseline 3 runs do not overlap. Otherwise it is marked "no measurable effect on this PC".

Verdict (go / no-go / changed approach):
