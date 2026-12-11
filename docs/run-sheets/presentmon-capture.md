# Run sheet: PresentMon capture with anti-cheat active (T1)

## Purpose
Confirm PresentMon can capture frames from Fortnite (Easy Anti-Cheat) and Valorant (Vanguard) while the anti-cheat is running, with no warnings or kicks. Record which latency columns appear in the CSV header.

## Prerequisites
- PresentMon 2.6 console exe placed by you in `%LOCALAPPDATA%\p0und\tools\` (the app never downloads it).
- `p0und` built and on PATH. Dev mode disabled (set Dev mode disabled on the Dev mode page of the UI, or in `%APPDATA%\p0und\devmode.toml`).
- A fixed scene: Fortnite = a saved replay or a Creative/Playground fixed route; Valorant = the Practice range, same fixed 90 s route each time.

## Safety
- Launch each game only from its normal launcher (Epic launcher for Fortnite, Riot Client for Valorant).
- The app never touches the game. It only runs PresentMon as a separate process.
- PresentMon is a separate, Microsoft-signed tool. It reads ETW (Event Tracing for Windows) and may query the processes that present frames, which is its own behaviour. p0und's own code never opens a game process: it only lists process names from a snapshot. Whether the anti-cheat accepts PresentMon running next to it is exactly what this sheet checks, and that live check is still pending.
- If anything looks wrong (anti-cheat warning, kick, crash, ban message), stop and run `p0und revert --all`, then record it below.

## Steps
- [ ] Close other heavy apps. Note date and game build.
- [ ] Launch Fortnite from the Epic launcher. Load the scene. Wait 30 s as warm-up.
- [ ] Run: `p0und bench capture --game fortnite --seconds 90 --label pm-check-fortnite`
- [ ] Play the fixed route for the full 90 s. Exit the game normally.
- [ ] Note any Easy Anti-Cheat message at start, during, or after the capture.
- [ ] Launch Valorant from the Riot Client. Enter the Practice range. Wait 30 s as warm-up.
- [ ] Run: `p0und bench capture --game valorant --seconds 90 --label pm-check-valorant`
- [ ] Play the same fixed 90 s route. Exit normally.
- [ ] Note any Vanguard message.
- [ ] Open the CSV files in `%LOCALAPPDATA%\p0und\results\` and copy each header row below.
- [ ] Run `p0und status` and confirm nothing is left applied.

## Notes
PresentMon latency columns are a software proxy. True click-to-photon latency needs hardware (a Reflex Analyzer monitor or LDAT), which is not available here.

## Record result here
| Item | Fortnite | Valorant |
|---|---|---|
| Date / game build | | |
| Capture produced a CSV (yes/no) | | |
| Row count roughly matches 90 s x FPS (yes/no) | | |
| Anti-cheat warning or kick (none / describe) | | |
| Latency columns present in header (list) | | |
| Latency columns populated (not empty or zero) | | |
| Game behaved normally afterwards | | |

CSV header, Fortnite:

CSV header, Valorant:

Verdict (go / no-go / changed approach):
