# Run sheet: Valorant stretched resolution (T5)

## Purpose
Part 1 verifies the supported method. Part 2 lists the true-stretch candidates as tests to run, judged by measuring on-screen target width in screenshots.

**True stretch is not implemented until you approve a result from Part 2.**

## Prerequisites
- Dell SE2725HG on DisplayPort at 1920x1080 200 Hz native; two side monitors in their normal layout. Note the layout and the current NVIDIA GPU scaling setting before starting.
- Live config file: `%LOCALAPPDATA%\VALORANT\Saved\Config\<account>-ap\WindowsClient\GameUserSettings.ini` (pick the newest `WindowsClient` file when several account folders exist). Ignore stale copies under `\Windows\`.
- Copy the live file aside before any edit. Edit only while Valorant and the Riot Client are fully closed.
- Fixed scene: Practice range, same bot at the same fixed distance every time.

## Safety
- Launch Valorant only from the Riot Client. The app never touches the game or Vanguard.
- Custom resolutions and GPU scaling you set by hand in NVIDIA Control Panel or Windows persist. `p0und revert --all` only undoes changes the app journaled, not these manual edits. Use the "Final cleanup" steps at the end of this sheet to undo them.
- If the screen is wrong or the side monitors moved: stop, run `p0und revert --all` and `p0und status` (for anything the app changed), then do the manual "Final cleanup" steps.
- Do not disable monitors in Device Manager or run any third-party tool as part of this sheet.

## Facts to keep in mind
- Riot's patch 9.09 removed a windowed 4:3 stretched-FOV exploit.
- No official Riot statement on stretched resolution was found.
- Community tools exist that hide monitor devices from the game. This is unsupported and may be patched. It is listed below only as a candidate that needs your explicit approval; it is not part of this sheet's steps.

## Part 1: supported method (all presets)
Presets: 1280x960, 1440x1080, 1024x768, 1280x1024, 1680x1050, 1750x1080, 1650x1080.
- [ ] Create the mode at 200 Hz if missing (NVIDIA Control Panel > Customize > Create custom resolution). Set scaling to Full-screen (GPU).
- [ ] Switch the desktop to the preset mode BEFORE launching Valorant. Confirm the side monitors did not move.
- [ ] Launch Valorant from the Riot Client. In Settings > Video > General set Resolution to the preset, Display Mode Fullscreen, and Aspect Ratio Method "Fill".
- [ ] Enter the Practice range. Confirm the picture is stretched to the full screen. Note that player models keep their normal width by design.
- [ ] Exit. Open the live config file and list the keys that changed, by family:
  - letterbox: `bShouldLetterbox`, `bLastConfirmedShouldLetterbox`
  - resolution: `ResolutionSizeX`, `ResolutionSizeY`, `LastUserConfirmedResolutionSizeX`, `LastUserConfirmedResolutionSizeY`
  - fullscreen mode: `FullscreenMode`, `PreferredFullscreenMode`, `LastConfirmedFullscreenMode` (UE values: 0 = Fullscreen, 1 = Windowed Fullscreen, 2 = Windowed)
- [ ] Switch the desktop back to native 1920x1080 at 200 Hz and confirm the side monitors kept their positions. Run `p0und status`.
- [ ] Do the "Final cleanup" section after the last preset.

## Part 2: true-stretch candidates (tests to run)
Do these only after Part 1, one candidate at a time. Each is judged by the width measurement below; "looks wider" is not a result.

Candidate A: letterbox keys in the config file with windowed mode.
- [ ] Close Valorant and the Riot Client fully. Copy the live config file aside (for example `GameUserSettings.ini.bak-before-candidate-a`).
- [ ] Edit these keys in the live file, together:
  - `bShouldLetterbox` and `bLastConfirmedShouldLetterbox`: set both to the same value. Your file currently has `bShouldLetterbox=True`; test `False` first, then `True` as a second sub-test. Record which value each sub-test used.
  - `ResolutionSizeX` / `ResolutionSizeY` and `LastUserConfirmedResolutionSizeX` / `LastUserConfirmedResolutionSizeY`: set all four to the tested stretched preset (for example 1440 and 1080).
  - `FullscreenMode`, `PreferredFullscreenMode`, `LastConfirmedFullscreenMode`: set all three to `2` (Windowed). Your file currently has `FullscreenMode=1` (Windowed Fullscreen). Optionally repeat with all three at `1` and record it as a separate row.
- [ ] Launch from the Riot Client, enter the Practice range, run the width test below. Exit and re-open the file: list which of the keys above Valorant rewrote.
- [ ] Restore the file from the backup when finished.

Candidate B: hide-monitor-info method. Requires explicit approval, not part of this sheet's steps. Record only whether you approve running it as a separate, later test.

### Screenshot width-measurement procedure
- [ ] Use the Practice range with one bot standing at a fixed distance (mark the spot, same agent and map every time). Face it square-on, same crouch/stand state, same weapon held.
- [ ] Take a screenshot at the reference setup: native 1920x1080 16:9. Name it `ref-16x9.png`.
- [ ] Take a screenshot at the same spot and view angle for each tested setup. Name it `<setup>.png`.
- [ ] In an image viewer or editor, measure the bot's body width in pixels (shoulder to shoulder) and its height in pixels. Measure 3 times and average.
- [ ] Normalize by screen width: width_ratio = bot_width_px / screenshot_width_px. Compare against the 16:9 reference.
- [ ] Interpretation: a width_ratio clearly above the 16:9 reference, with height_ratio roughly unchanged, means true stretch (models wider). A ratio equal to 16:9 means the picture is only scaled and models are not wider.

## Final cleanup (manual; `p0und revert --all` does not do this)
- [ ] NVIDIA Control Panel: restore GPU scaling to its original setting (noted before the first test).
- [ ] NVIDIA Control Panel > Change resolution > Customize: delete the test custom resolutions you created.
- [ ] Windows display settings: set the Dell SE2725HG to 1920x1080 at 200 Hz.
- [ ] Confirm the side monitors' positions match the layout you noted before starting.
- [ ] Restore the Valorant config with the app's own backup: with Valorant and the Riot Client fully closed, run `p0und restore-config valorant` (it lists the keys that would change and writes nothing), then `p0und restore-config valorant --yes`. It refuses while Valorant is running and keeps the `.p0und.bak` file. (Or use the manual copy you made, or confirm in-game settings are back to your normal ones.)
- [ ] Run `p0und status` and confirm nothing is applied.

## Record result here
Part 1:

| Preset | Mode exists at 200 Hz | Valorant accepts it | Picture stretched | Config keys changed (letterbox / resolution / fullscreen-mode families) | Side monitors kept | Native returned |
|---|---|---|---|---|---|---|
| 1280x960 | | | | | | |
| 1440x1080 | | | | | | |
| 1024x768 | | | | | | |
| 1280x1024 | | | | | | |
| 1680x1050 | | | | | | |
| 1750x1080 | | | | | | |
| 1650x1080 | | | | | | |

Part 2:

| Setup | Bot width (px, avg of 3) | Screenshot width (px) | width_ratio | Bot height ratio | Wider than 16:9? | Any Vanguard message |
|---|---|---|---|---|---|---|
| Reference 16:9 native | | 1920 | | | n/a | |
| Supported method (Fill) | | | | | | |
| Candidate A | | | | | | |
| Candidate B (only if approved) | | | | | | |

Your approval for true stretch (none / candidate and date):

Verdict (go / no-go / changed approach):
