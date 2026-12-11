# Run sheet: Fortnite stretched and black-bar presets at 200 Hz (T3, T4)

## Purpose
For each seed preset, find out whether the mode exists at 200 Hz, whether Fortnite accepts it (stretched and black bars), whether Fortnite rewrites `GameUserSettings.ini` after exit and which keys change, whether the side monitors keep their positions, and whether native resolution returns on exit. This decides whether the app should use a read-only flag or re-apply the file after each exit.

## Prerequisites
- Primary monitor: Dell SE2725HG on DisplayPort, native 1920x1080 at 200 Hz. Two side monitors in their normal layout.
- Screenshot or note of the Windows display layout (Settings > System > Display) and of the current NVIDIA GPU scaling setting before starting.
- Config file: `%LOCALAPPDATA%\FortniteGame\Saved\Config\WindowsClient\GameUserSettings.ini`
- Make a manual copy of that file before the first test (for example `GameUserSettings.ini.bak-before-stretch`). Only edit it while Fortnite is fully closed (also check the Epic launcher is not running the game).
- Fixed scene: saved replay or Creative/Playground route (used only to confirm the picture; no frame capture needed here).

## Safety
- Launch Fortnite only from the Epic launcher. The app never touches the game.
- Only `GameUserSettings.ini` is edited, only while the game is closed, only keys the in-game menu also controls.
- Custom resolutions and GPU scaling you set by hand in NVIDIA Control Panel or Windows persist. `p0und revert --all` only undoes changes the app journaled, not these manual edits. Use the "Final cleanup" steps at the end of this sheet to undo them.
- If the screen is wrong, black or stuck, or the side monitors moved: stop, run `p0und revert --all` and `p0und status` (for anything the app changed), then do the manual "Final cleanup" steps and fix the layout in Windows display settings. Record it below.

## Presets to test
1280x960, 1440x1080, 1024x768, 1280x1024, 1680x1050, 1750x1080, 1650x1080. Each one twice: Stretched, then Black bars. Refresh rate 200 Hz throughout.

## Steps per preset and mode
- [ ] Check the mode exists at 200 Hz: Windows display settings > Advanced display, or NVIDIA Control Panel > Change resolution. If it is missing, create it with NVIDIA Control Panel > Customize > Create custom resolution at 200 Hz. Record "exists" or "created" or "failed".
- [ ] Set scaling for the mode: Stretched = GPU scaling, Full-screen. Black bars = GPU scaling, Preserve aspect ratio (or No scaling).
- [ ] Switch the primary monitor to the mode. Confirm the side monitors did not move.
- [ ] Copy `GameUserSettings.ini` aside as `before.ini`.
- [ ] With Fortnite closed, set the resolution keys and exclusive fullscreen mode in the file (or use the in-game menu and exit). Note which keys you changed.
- [ ] Launch Fortnite from the Epic launcher. Load the scene. Check the picture is stretched or has bars as intended, and the mode stays 200 Hz.
- [ ] Exit Fortnite. Wait 10 s. Diff the file against `before.ini` and list every key that changed (especially resolution keys, fullscreen mode, last confirmed values).
- [ ] Confirm native 1920x1080 at 200 Hz returned on exit and the side monitors kept their positions. If not, run `p0und revert --all` and `p0und status`, then restore native by hand (Windows display settings, set the Dell to 1920x1080 at 200 Hz).
- [ ] After all presets: repeat one preset 10 times (apply the mode and keys, launch, exit, then restore by hand: switch the Dell back to native 1920x1080 at 200 Hz and restore the config file from `before.ini`) and check the side monitor positions each time. Here "revert" means these manual restoration steps.
- [ ] Decide: read-only flag blocks other settings from saving, so prefer re-apply after each exit unless the game rewrites keys we cannot restore.

## Final cleanup (manual; `p0und revert --all` does not do this)
- [ ] NVIDIA Control Panel: restore GPU scaling to its original setting (noted before the first test).
- [ ] NVIDIA Control Panel > Change resolution > Customize: delete the test custom resolutions you created.
- [ ] Windows display settings: set the Dell SE2725HG to 1920x1080 at 200 Hz.
- [ ] Confirm the side monitors' positions match the layout you noted before starting.
- [ ] Restore `GameUserSettings.ini` with the app's own backup: with Fortnite fully closed, run `p0und restore-config fortnite` (it lists the keys that would change and writes nothing), then `p0und restore-config fortnite --yes`. It refuses while Fortnite is running, keeps the `.p0und.bak` file, and `p0und status` shows `game configs differing from their backup: 0` afterwards. (Or use your manual copy `GameUserSettings.ini.bak-before-stretch`.) Skip this if you want to keep a tested setting.
- [ ] Run `p0und status` and confirm nothing is applied.

## Record result here
| Preset | Mode | Mode exists at 200 Hz | Game accepts it | File rewritten after exit (keys) | Side monitors kept | Native returned on exit | Notes |
|---|---|---|---|---|---|---|---|
| 1280x960 | Stretched | | | | | | |
| 1280x960 | Black bars | | | | | | |
| 1440x1080 | Stretched | | | | | | |
| 1440x1080 | Black bars | | | | | | |
| 1024x768 | Stretched | | | | | | |
| 1024x768 | Black bars | | | | | | |
| 1280x1024 | Stretched | | | | | | |
| 1280x1024 | Black bars | | | | | | |
| 1680x1050 | Stretched | | | | | | |
| 1680x1050 | Black bars | | | | | | |
| 1750x1080 | Stretched | | | | | | |
| 1750x1080 | Black bars | | | | | | |
| 1650x1080 | Stretched | | | | | | |
| 1650x1080 | Black bars | | | | | | |

10-cycle side monitor check: result ______

Read-only flag versus re-apply after each exit (choice and reason):

Verdict (go / no-go / changed approach):
