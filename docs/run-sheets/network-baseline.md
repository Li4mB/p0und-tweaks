# Run sheet: network baseline and bufferbloat (Phase 6)

## Purpose
Record round-trip latency to the gateway, 1.1.1.1, 8.8.8.8 and your chosen game endpoints, idle and under load. Run the bufferbloat test, then enable SQM on the router and test again.

## Prerequisites
- NBN FTTP/HFC connection, wired to the router if possible. Note Wi-Fi or wired.
- Router with SQM support (note model and current SQM state).
- Your chosen game endpoints written down (host or IP) and entered in the app: ______, ______
- Bufferbloat test needs an HTTPS speed-test endpoint you choose (configurable in the app). It is opt-in and sends traffic to that endpoint; no hardware or personal details are sent.
- No downloads, updates or streaming on other devices during the idle test. Games closed.

## Safety
- The only network use is ICMP probes and the opt-in bufferbloat test.
- If anything looks wrong, run `p0und revert --all` and `p0und status`. Router changes are made by you in the router, not by the app.

## Steps
- [ ] Idle baseline: `p0und bench net --seconds 30` with the connection quiet. Run it 3 times at different moments.
- [ ] Under load: start a large download or upload on this PC (or run the bufferbloat test), and run `p0und bench net --seconds 30` during it. Record the load you used.
- [ ] Bufferbloat test (opt-in): `p0und bench net --bufferbloat`. Record the idle versus loaded latency rise for download and upload.
- [ ] Enable SQM on the router (set shaping rates slightly below your measured line rates). Record the settings.
- [ ] Repeat the idle run, the under-load run and `p0und bench net --bufferbloat`.
- [ ] Review results in the Bench page of the UI or `p0und report`. Results are in `%LOCALAPPDATA%\p0und\results\`.

## Record result here
Date: ______  Wired/Wi-Fi: ______  Router: ______

Before SQM:

| Target | Condition | Median (ms) | p99 (ms) | Jitter (ms) | Loss (%) |
|---|---|---|---|---|---|
| Gateway | idle | | | | |
| Gateway | under load | | | | |
| 1.1.1.1 | idle | | | | |
| 1.1.1.1 | under load | | | | |
| 8.8.8.8 | idle | | | | |
| 8.8.8.8 | under load | | | | |
| Game endpoint 1 | idle | | | | |
| Game endpoint 1 | under load | | | | |
| Game endpoint 2 | idle | | | | |
| Game endpoint 2 | under load | | | | |

After SQM enabled:

| Target | Condition | Median (ms) | p99 (ms) | Jitter (ms) | Loss (%) |
|---|---|---|---|---|---|
| Gateway | idle | | | | |
| Gateway | under load | | | | |
| 1.1.1.1 | idle | | | | |
| 1.1.1.1 | under load | | | | |
| 8.8.8.8 | idle | | | | |
| 8.8.8.8 | under load | | | | |
| Game endpoint 1 | idle | | | | |
| Game endpoint 1 | under load | | | | |
| Game endpoint 2 | idle | | | | |
| Game endpoint 2 | under load | | | | |

Bufferbloat:

| Run | Download latency rise (ms) | Upload latency rise (ms) | Grade/notes |
|---|---|---|---|
| Before SQM | | | |
| After SQM | | | |

Verdict (go / no-go / changed approach):
