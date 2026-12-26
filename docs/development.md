# Development

Agio Sync is the desktop side of Agio: it reads your World of Warcraft: Forever files, downloads the auction prices
from Agio Vault, and writes them into the Agio addon folder. It has two parts:

- `core/`: the Rust library `agio-sync-core` and the command-line tool `agio-sync-cli` (`houses`, `sync`, `history`).
- `app/`: the Tauri desktop app `agio-sync` (Windows). Its window is `ui/`: plain HTML, CSS and JavaScript.

Files written for the addon keep the `pricebook` name (`pricebook_*.lua`, `pricebook_*.json`): it is the data concept,
not a brand.

## Toolchain

Rust 1.95.0 and `tauri-cli` 2.13.0. The repository root `mise.toml` pins them.

## Environment variables

| Variable                                                                               | When            | Purpose                                                                                                                                                       |
| -------------------------------------------------------------------------------------- | --------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `AGIO_VAULT_URL`                                                                       | build time, app | Address of Agio Vault embedded in the app. Required for a release build (`build.rs` fails without it) and it must be `https://`. A debug build without it uses `http://127.0.0.1:8000`; plain `http://` is accepted in a debug build only for a loopback address. |
| `AGIO_SYNC_CHANNEL`                                                                    | build time, app | Release channel of the build: `prod` (default when unset) or `dev`. Any other value fails the build. See "Channels" below.                                    |
| `AGIO_SYNC_SERVER_URL`                                                                 | run time, CLI   | Agio Vault base URL (`--server-url`). No default.                                                                                                             |
| `AGIO_SYNC_API_TOKEN`                                                                  | run time, CLI   | Per-device bearer token. Wins over `--api-token` and the TOML file, which log a warning (visible).                                                            |
| `AGIO_SYNC_OUTPUT_DIR`                                                                 | run time, CLI   | Folder for JSON, Lua and `.etag-state.json` (`--output-dir`).                                                                                                 |
| `AGIO_SYNC_REGION`, `AGIO_SYNC_RULESET`, `AGIO_SYNC_FACTION`, `AGIO_SYNC_EXTERNAL_KEY` | run time, CLI   | Series selection (`--region`, `--ruleset`, `--faction`, `--external-key`).                                                                                    |
| `AGIO_SYNC_DATA_DIR`                                                                   | run time, app   | Moves all app data under one folder. Honoured only in debug and `e2e` builds (tests).                                                                         |
| `AGIO_SYNC_DEV_SERVER_URL`                                                             | run time, app   | Hidden developer override of the server address. Not in the UI or the settings file.                                                                          |

The CLI also reads a TOML file given with `--config <PATH>`. Secrets belong in environment variables or in that
untracked file, never in the repository.

## Build and test

```powershell
mise run test                          # core and app: one Cargo workspace, one Cargo.lock, one target/
$env:AGIO_VAULT_URL = "<vault-url>"    # a release build needs the Vault address
mise run build
```

Use `CARGO_TARGET_DIR` to keep build output outside the tree. The release executable is
`target/release/agio-sync.exe`; `cargo tauri build` produces the NSIS installer
`Agio Sync_<version>_x64-setup.exe` next to it. The app has no separate frontend build (`ui` is plain HTML, CSS and
JavaScript).

## Where the app keeps its files

Paths follow the Tauri identifier `app.agio.sync`:

- Settings: `%APPDATA%\app.agio.sync\agio-sync-settings.json`.
- Local data: `%LOCALAPPDATA%\app.agio.sync\` for the prod app, `%LOCALAPPDATA%\app.agio.sync.dev\` for the dev build
  (logs in `logs\`, backups in `backups\`, `history_cache.json`, `window-state.json`).
- Shared by both channels, in the prod folder `%LOCALAPPDATA%\app.agio.sync\`: `activation.json`, `activation.bin`,
  `device.bin` and `device.json`. They hold the machine id, the activation and the device identity. See "Shared
  activation and device" below.
- Secrets: Windows Credential Manager, service `app.agio.sync` for both channels (users `activation-token` and
  `device-signing-key`). If the credential store refuses a write, the token and
  the device seed are kept in plain files in the shared folder (see the spec, Known issues).
- Addon folder: `<WoW>\_forever_\Interface\AddOns\Agio\` (must contain `Agio.toc`).

## Channels: prod and dev

A build belongs to one channel, chosen at build time by `AGIO_SYNC_CHANNEL`:

| Channel                     | Build command                                                             | Identifier and product name                                            | Updates itself | Used for                       |
| --------------------------- | ------------------------------------------------------------------------- | ---------------------------------------------------------------------- | -------------- | ------------------------------ |
| `prod` (default when unset) | `mise run build`, or `mise run release` for a published release | `app.agio.sync`, "Agio Sync"                                           | Yes            | The app players install        |
| `dev`                       | `mise run build:dev`                                                 | `app.agio.sync.dev`, "Agio Sync Dev" (`app/tauri.dev.conf.json`) | Never          | Testing a build on your own PC |

- The two channels install side by side: each has its own settings, logs, caches, backups and window state, and the
  window title, the tray tooltip and the title bar show "Agio Sync Dev" in the dev build.
- Only one of them runs at a time (see "One app at a time").
- Activation and the device identity are shared (see below), so the dev build does not take a second device slot.
- The Vault receives the channel: every manifest request carries `X-Agio-Sync-Channel` next to `X-Agio-Sync-Version`.

## Auto-update (prod only)

The app never opens a dialog for an update. The main window shows one slim line with **Install**, the tray menu has an
item "Install update <version>", Windows shows one notification per new version, and the running version is at the bottom
of the settings view. A dev build never checks for updates. The announcement, the install flow, the failure handling and
the Worker's three-day gate (`426 update_required`) are described in
[spec.md](spec.md).

## One app at a time

The prod and dev builds install side by side but never run together: both take the named mutex
`Local\AgioSync.Running`. The notice, the sign-in exit and the isolated test builds are in the spec, section "Channels".

## Shared activation and device

Both channels read and write the activation, the machine id and the device identity in the prod app's folder
`%LOCALAPPDATA%\app.agio.sync\` (`paths::shared_dir`, tested against both Tauri configs). The dev build therefore uses the
same activation and the same device slot. The activation flow is in the spec, section "Activation".

## Publish a release

The release is the prod channel only. The runbook (version bump, promotion to `prod`, `mise run release`, the
checks afterwards and troubleshooting) is in [release.md](release.md).

Quick reference: from a clean `prod` checkout with `AGIO_VAULT_URL` set, run `mise run release`. To add release
notes, run `pwsh -NoProfile -File scripts/publish-release.ps1 -Notes "What changed"`. The dev installer,
`mise run build:dev`, is for internal use and is never published.

## One-time migration from Pricebook Sync (MarketHub)

The app has no compatibility layer for the old names. A one-time script moves an existing installation. The mapping:

| Item                                                       | Old (Pricebook Sync)                                                                  | New (Agio Sync)                                                                                         |
| ---------------------------------------------------------- | ------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------- |
| Settings file                                              | `%APPDATA%\dev.markethub.pricebooksync\pricebook-app-settings.json`                   | `%APPDATA%\app.agio.sync\agio-sync-settings.json`                                                       |
| Settings value `output_dir`                                | `...\AddOns\TradeWise`                                                                | `...\AddOns\Agio`                                                                                       |
| Local data folder                                          | `%LOCALAPPDATA%\dev.markethub.pricebooksync\`                                         | `%LOCALAPPDATA%\app.agio.sync\` (same file names)                                                       |
| Logs                                                       | `...\logs\pricebook-app-YYYY-MM-DD.jsonl`                                             | `...\logs\agio-sync-YYYY-MM-DD.jsonl`                                                                   |
| Backups                                                    | `...\backups\<account>\TradeWise-YYYYMMDD-HHMMSS.lua`                                 | `...\backups\<account>\Agio-YYYYMMDD-HHMMSS.lua`                                                        |
| Credentials                                                | service `dev.markethub.pricebooksync`, users `activation-token`, `device-signing-key` | service `app.agio.sync`, same users                                                                     |
| Addon folder                                               | `Interface\AddOns\TradeWise\` with `TradeWise.toc`                                    | `Interface\AddOns\Agio\` with `Agio.toc`                                                                |
| Saved variables file                                       | `WTF\Account\<account>\SavedVariables\TradeWise.lua`                                  | `...\SavedVariables\Agio.lua`                                                                           |
| Saved variables globals (inside the file, also in backups) | `TradeWiseDB`, `TradeWiseLogDB`, `TradeWiseHistoryDB`, `TradeWiseItemDB`              | `AgioDB`, `AgioLogDB`, `AgioHistoryDB`, `AgioItemDB`                                                    |
| Start with Windows entry                                   | Run value named after the old package `pricebook-app`                                 | Run value `agio-sync` (the script removes the old one)                                                  |
| Activation key                                             | `MH-XXXX-XXXX-XXXX-XXXX`                                                              | `AG-XXXX-XXXX-XXXX-XXXX` (issued by Agio Vault; not converted locally)                                  |
| Price files in the addon folder                            | `pricebook_*.lua`, `pricebook_*.json`                                                 | unchanged names; the schema strings inside change from `markethub.*` to `agio_vault.*` on the next sync |
| Installed executables                                      | `pricebook-app.exe`, installer `Pricebook Sync_<v>_x64-setup.exe`                     | `agio-sync.exe`, installer `Agio Sync_<v>_x64-setup.exe`                                                |
| CLI                                                        | `pricebook-sync`                                                                      | `agio-sync-cli`                                                                                         |

Environment variables for the CLI and the app change from `PRICEBOOK_*` to `AGIO_SYNC_*` (for example
`PRICEBOOK_SERVER_URL` becomes `AGIO_SYNC_SERVER_URL`, `PRICEBOOK_DATA_DIR` becomes `AGIO_SYNC_DATA_DIR`), and the
developer override `MARKETHUB_DEV_SERVER_URL` becomes `AGIO_SYNC_DEV_SERVER_URL`.
