# Reporting a security problem

p0undUI runs a helper with administrator rights, so problems in it matter.
If you find one, please report it privately first:

- Use **Report a vulnerability** on this repository's Security tab
  (<https://github.com/Li4mB/p0und-tweaks/security/advisories/new>).

Please say which version you used and what you did. You will get an answer
there. Ordinary bugs and questions go to the
[issue tracker](https://github.com/Li4mB/p0und-tweaks/issues).

## What the project holds itself to

- The helper only takes requests from the Windows account it runs for.
- It never opens, injects into or reads the memory of a game or anti-cheat
  process, and installs no kernel driver.
- It never touches Secure Boot, the TPM, virtualisation-based security,
  Windows Defender or firmware.
- Every change is written to a journal before it is made, and put back when
  the switch goes off, on uninstall, and after a crash.
- The only game files it edits are Fortnite's and Valorant's own
  `GameUserSettings.ini`, only while the game is closed, after a backup.
- It makes no network connections on its own. The optional connection test
  in the expert tools is the one exception, and it asks first.

A report that shows one of these being broken is exactly what this file is
for.
