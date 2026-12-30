<p align="center">
  <a href="https://agioah.com"><img src="assets/banner.png" alt="Agio Sync: the desktop app that keeps your Agio prices up to date"></a>
</p>

<h1 align="center">Agio Sync</h1>

<p align="center">
  <a href="https://github.com/Agioah/agio-sync/actions/workflows/ci.yml"><img src="https://github.com/Agioah/agio-sync/actions/workflows/ci.yml/badge.svg?branch=dev" alt="CI"></a>
  <img src="https://img.shields.io/badge/Windows-10%20%7C%2011-dca77f" alt="Windows 10 and 11">
  <a href="https://github.com/Agioah/agio-addon"><img src="https://img.shields.io/badge/addon-Agio-f16436" alt="The Agio addon"></a>
  <a href="../LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-dca77f" alt="GPL-3.0 license"></a>
</p>

The Windows app that keeps the auction prices of the [Agio addon](https://github.com/Agioah/agio-addon) up to date in World
of Warcraft: Forever, in ten languages: English, Spanish, German, French, Italian, Portuguese, Russian, Korean, Simplified
and Traditional Chinese. Agio works without it; with it, the prices arrive by themselves.

**[Download Agio Sync](https://agioah.com/download/agio-sync)** for Windows 10 and 11. The app updates itself.

<p align="center">
  <img src="assets/screenshot-main.png" width="260" alt="Agio Sync main window showing the active auction house, price age, next update, and account status">
  <img src="assets/screenshot-first-run.png" width="260" alt="Agio Sync first-run screen comparing guest and signed-in update limits with the scan-sharing switch">
  <img src="assets/screenshot-backups.png" width="260" alt="Agio Sync options on the Account tab with the list of data backups ready to restore">
</p>

## What it does

- **Finds your auction house** from the game's files: region, ruleset and faction. You can also choose it by hand and keep
  prices for up to four auction houses.
- **Downloads the prices** in the background and writes them into the addon's folder.
- **Adds what one player cannot see alone**: the price history and the prices of the other houses.
- **Keeps copies of your Agio data** and restores one when the game loses it.
- **Stays out of the way**: it lives in the tray and tells you when a `/reload` shows new prices.

The game reads new prices only when you log in or type `/reload`. It is a limit of World of Warcraft.

## What it reads and what it sends

- It reads Agio's saved data and the game's configuration. It writes only in Agio's folders, and in your Agio saved data when
  you restore a copy.
- It can share the prices of your scans, to improve them for everyone. The first run explains it, and a switch in the options
  turns it off. What it sends is linked to this device, to prevent abuse. It never sends your character, your account name or
  your gold.

## Report a problem

Use the forms in the [issues](https://github.com/Agioah/agio-sync/issues/new/choose). Security problems: see
[SECURITY.md](../.github/SECURITY.md).

## Contribute

Fixes, texts in Spanish or English and ideas are welcome: see [CONTRIBUTING.md](../.github/CONTRIBUTING.md). This repository
is part of [Agio on GitHub](https://github.com/Agioah). Only its owner approves and publishes changes.

## License

The code is open source under the [GPL-3.0 license](../LICENSE). The name "Agio", its logo and its pictures are not part of
it: see [trademarks.md](trademarks.md). The window uses the font [Inter](https://github.com/rsms/inter), under the SIL Open
Font License 1.1 (`ui/fonts/OFL.txt`).

Agio is not affiliated with or endorsed by Blizzard Entertainment. World of Warcraft and Blizzard are trademarks of
Blizzard Entertainment, Inc.
