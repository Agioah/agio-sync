# Agio Sync (desktop)

Agio Sync keeps the prices of your WoW: Forever Agio addon up to date. It finds your auction house from
the game files, downloads the prices in the background, and tells you when WoW needs a `/reload` to show the new
prices. Version 0.12.1.

## Install (players)

1. Download `Agio Sync_0.12.1_x64-setup.exe` and run it.
2. The installer runs as your own Windows user. It does not ask for administrator rights and installs under
   `%LOCALAPPDATA%`.
3. Windows 10 and 11 include WebView2, the browser engine the app uses. If it is missing, the installer downloads it,
   so it needs an internet connection the first time.
4. Open **Agio Sync** from the Start menu.

### SmartScreen: "Windows protected your PC"

The installer is not signed with a publisher certificate yet, so Microsoft SmartScreen shows a warning the first time
you run it:

1. Click **More info**.
2. Check that the publisher line says **Unknown publisher** and the file name is the one you downloaded.
3. Click **Run anyway**.

Download the installer only from the place the owner gave you.

## Start with Windows

The app starts with Windows by default, in your user account only. Turn it off in **Options → General → Start with
Windows**. The switch creates or removes the per-user Run entry.

## Uninstall

1. Quit the app from the tray icon menu (**Quit**). Closing the window only hides it to the tray.
2. Open **Settings → Apps → Installed apps**, choose **Agio Sync** and click **Uninstall**.
3. The uninstaller shows a **Delete application data** checkbox, **unticked by default**:
   - Unticked: the settings, logs, backups and the history cache stay on the PC.
   - Ticked: the app's data folders are removed (`%LOCALAPPDATA%\app.agio.sync` and
     `%APPDATA%\app.agio.sync`).

The uninstaller never touches your Agio addon folder inside WoW, with or without the checkbox.

## Where things are

| What                               | Where                                             |
| ---------------------------------- | ------------------------------------------------- |
| Settings                           | `%APPDATA%\app.agio.sync\agio-sync-settings.json` |
| Logs (JSON lines, seven days kept) | `%LOCALAPPDATA%\app.agio.sync\logs`               |
| Backups of your Agio data          | `%LOCALAPPDATA%\app.agio.sync\backups`            |
| Price files written for the addon  | your Agio addon folder (`pricebook_*.lua`)        |

The app keeps copies of your Agio saved variables, so a lost or emptied file can be restored. Restoring is only
allowed while WoW is closed, because WoW writes its data when you log out.

## Multiple realms

- In **Options → Auctions**, you can configure up to 4 realms (`settings.realms`), with one marked as your main realm
  and an optional faction (`alliance` or `horde`). Older settings files are migrated automatically without asking.
- The app uses your last played character's realm as the current realm if it is in your list; otherwise it uses your main
  realm (falling back to the character's faction, then the realm's saved faction, then Alliance).
- Each sync pass reads one manifest inside the same fetch window and keeps a local cache per realm. Removing a realm
  deletes its local cache. When your saved characters change, the app swaps the active files from the local cache without
  network requests.
- If `Agio_Realms/Agio_Realms.toc` exists, other configured realms are written into its slots (with the main realm first
  when another realm is current, and placeholders for unused slots). The app never creates `Agio_Realms`.
- The bridge path serves several realms; the legacy device path (`/v1/exports/*`) is not served by the Worker.

## Updates

The app never opens a dialog for an update. When a newer version is available, the main window shows one slim line
above the dashboard with **Install**. The tray menu has an item "Install update <version>" for the same action, and
Windows shows one notification per new version. If the Vault refuses this version, the line says that prices are paused
until you update. The version of the running app is at the bottom of the settings view. The details are in `development.md`.

## Build (developers)

The toolchain, the environment variables and the test commands are in `development.md`. The release build needs the
Agio Vault address at build time:

```powershell
$env:AGIO_VAULT_URL = "<vault-url>"
cargo build --release -p agio-sync
```

Outputs (the target folder is outside the source tree when `CARGO_TARGET_DIR` is set):

- `target\release\agio-sync.exe`, the single self-contained executable
- `target\release\bundle\nsis\Agio Sync_0.12.1_x64-setup.exe`, the NSIS installer (`cargo tauri build`)

Two installers come from the mise tasks at the repository root:

- `mise run build`: the prod installer, `AGIO_SYNC_CHANNEL=prod`, the one players install.
- `mise run build:dev`: the dev installer, `AGIO_SYNC_CHANNEL=dev` and `app/tauri.dev.conf.json`
  (identifier `app.agio.sync.dev`, product name `Agio Sync Dev`). It installs beside the prod app and never updates
  itself. Only one of the two runs at a time.

Publishing a prod release (`mise run release`) and how the update works are in `development.md`.

The server address is built into the executable. It is not shown in the app and it is not stored in the settings file.
A developer can override the server at run time with the hidden `AGIO_SYNC_DEV_SERVER_URL` variable (not in the UI,
not in the settings file).

The installer is configured in `app/tauri.conf.json` (`bundle.windows.nsis`): per-user install, Spanish and
English languages, and a WebView2 bootstrapper. The bundle has no custom NSIS hooks.
