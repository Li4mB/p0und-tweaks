# p0undUI

One switch that sets up a Windows 11 PC for games, and a PLAY button that
starts a game the way you like it. Turn the switch off and everything goes
back to how it was.

![The p0undUI window: a big switch that says ON, and a card with a PLAY button for each game.](site/public/img/app-home-full.png)

- **Download and reviews:** <https://p0undtweaks.dev>
- **Every setting it can change, with exact keys and values:** <https://p0undtweaks.dev/changes>
- **Licence:** MIT. Free, with no warranty.

p0undUI is an independent project. It is not affiliated with, approved by or
connected to Epic Games, Riot Games, NVIDIA or Microsoft.

## What it does and does not do

- It changes Windows, graphics-driver and network settings, the kind you
  could change by hand, and writes each change to a journal first so it can
  be put back, also after a crash.
- It does not open, inject into or read the memory of any game or
  anti-cheat process, and it installs no kernel driver.
- It does not touch Secure Boot, the TPM, virtualisation-based security,
  Windows Defender or firmware.
- The only game files it edits are Fortnite's and Valorant's own
  `GameUserSettings.ini` (for a stretched resolution), only while the game
  is closed, after a backup.
- It does not phone home: no account, no tracking, no update checks. Its one
  use of the network is the optional connection test in the expert tools,
  which asks first.
- A small helper starts when you sign in and sits by the clock. It runs with
  administrator rights, because most of these settings belong to the whole
  PC, and it takes requests from your own Windows account only.

It does not promise more frames. How much a tweak helps depends on the PC,
and some will change nothing you can feel. Whether a game's rules allow a
given setting is for that game's maker to say; you use this at your own risk.

## Install

1. Close your games.
2. Sign in to Windows as the person who plays on this PC. That account must
   be an administrator.
3. Download the setup file from <https://p0undtweaks.dev> or from this
   repository's [releases](https://github.com/Li4mB/p0und-tweaks/releases),
   and check its SHA-256 against the one printed there:
   `Get-FileHash .\p0undUI-setup-<version>.exe`
4. Run it. Windows shows a blue "Windows protected your PC" box, because the
   file is not signed with a paid certificate. If the hash matched, choose
   **More info**, then **Run anyway**. If it did not, do not run it.
5. Say yes when Windows asks to let it make changes.

If step 5 asks for *another* person's password, stop: the switch only works
when the account that plays is the one that installs.

p0undUI is now in the Start menu. Installing a newer version over an older
one keeps your choices.

## Use

- **TWEAKS** switch: on makes the changes, off puts them all back. The first
  time you turn it on it uses the recommended set.
- **CHOOSE TWEAKS**: tick what the switch turns on.
- **PLAY**: starts the game. **SETUP** under a game picks its screen shape
  (normal, stretched, black bars), colours and quiet mode.
- **MORE**: **UNDO EVERYTHING** puts every setting back in one go.
- **ADD A GAME**: pick any other game's program (it ends in `.exe`) and name
  it. It gets a card, PLAY, the in-game tweaks and its own SETUP. The NVIDIA
  and network-priority tweaks stay with Fortnite and Valorant.

A few tweaks need a restart before they count; the app says so when they do.
Tweaks your PC cannot use are left out.

## Remove

Windows Settings, Apps, Installed apps, p0undUI, Uninstall. This puts every
setting back first, and tells you if something could not be put back. Your
choices stay in `%APPDATA%\p0und` in case you install again; delete that
folder and `%LOCALAPPDATA%\p0und` to remove them too.

## Build it yourself

You need Windows 11, the [Rust toolchain](https://rustup.rs) and, for the
setup file, Inno Setup 6.

```powershell
winget install JRSoftware.InnoSetup --scope user
cargo test --workspace
scripts\build-installer.ps1
```

The setup file lands in `target\installer`, and the script prints its
SHA-256. To build only the programs: `cargo build --release`.

Tests never touch the machine: they run against fakes. The few tests that
need a real PC are marked `#[ignore]` and only run with `P0UND_LIVE=1`.

## How it is put together

| Folder | What it is |
|---|---|
| `crates/core` | The rules, with no Windows calls: the catalogue of tweaks, the journal, the guard list of processes that are never touched, game sessions. |
| `crates/win` | Everything that talks to Windows: registry, services, power plans, display modes, the NVIDIA driver, the named pipe. |
| `crates/agent` | The helper (`p0und-agent.exe`). Runs with administrator rights, applies and reverts changes, watches for games by process name. |
| `crates/ui` | The window (`p0und-ui.exe`). Not elevated; asks the helper over a pipe that only your account can open. |
| `crates/cli` | The command-line tool (`p0und.exe`): status, undo, install and uninstall of the helper's sign-in task, benchmarks. |
| `crates/icon` | The icon and the Windows manifest shared by the three programs. |
| `installer` | The Inno Setup script. |
| `site` | The website at p0undtweaks.dev (a Cloudflare Worker). |

The list of settings on the website is generated from `crates/core`'s
catalogue (`cargo run -p p0und-ui --example dump_tweaks`), so it cannot say
one thing while the program does another.

## Problems, ideas, security

- Bugs and questions: the [issue tracker](https://github.com/Li4mB/p0und-tweaks/issues).
- Security problems: please report them privately, see [SECURITY.md](SECURITY.md).

## Credits

Fonts: [Press Start 2P](https://fonts.google.com/specimen/Press+Start+2P)
and [Departure Mono](https://departuremono.com), both under the SIL Open
Font License (the licence texts are next to the font files).
