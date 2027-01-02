# Capability: sync-app

> LIVING truth — keep this current. This file always describes what the system does _now_. Planned work lives in GitHub
> issues; the history of releases lives in Git.

## Purpose

Agio Sync is the Windows desktop app (`app`, Tauri, binary `agio-sync`) that reads the player's WoW: Forever files,
downloads the auction prices from Agio Vault through the Worker, writes the addon's `pricebook_*` files, and keeps itself
up to date. Code: `app/src/` (Rust shell), `ui/` (UI), `core/src/bridge.rs` (the Vault client)
The Worker and Agio Vault are a separate, private project.

## Activation

- **Guest by default.** A PC with no token registers by itself as a guest: the app calls `POST /v1/register`
  with its machine id and no key, and the Worker gives it a guest licence (see the api spec, Guest mode). No key is needed to
  start. The token is stored like any token, and `activation.json` marks it as a guest token (`guest: true`; `account: true` once linked, see Account link). The PC
  contacts nobody before the player acts: the welcome step registers it when the player presses "Empezar" (command
  `register_guest`), the first contact with the Vault. The welcome line says "Without a key you can update prices a few
  times a day"; the exact number, the Vault's `fetches_limit`, is in the main window. A failed registration keeps the
  player on the welcome step with the network message.
- **Optional key.** The Options > General card takes an activation key. Activating a key moves the PC to that licence: the
  new token replaces the guest token, and the guest device stays unused in its own licence. The owner generates the
  keys.
- **Account link (sign in).** The window's sign-in links this PC to a player's account on the website, which asks for the
  Discord or Google sign-in; the app never sees a password and names no provider (the Vault's status carries none). The
  app has no sign-in choice screen: every sign-in button starts the same flow. The flow, with the device's token as the
  bearer and `X-Machine-Id` on every route (the api spec, Device link):
  0. A PC with no token registers first as a guest (`ensure_guest_token`). The registration runs under the same gate as
     the sync pass, so the two never register twice and neither loses the token. A key device is never replaced.
  1. `POST /v1/link/start` answers a code, `expires_in` and `poll_seconds`. The app opens the account page
     in the default browser with the code (`<account page>?link=<code>`, built from one constant origin; the address the
     Vault names is not used). The browser opens through the shell (`ShellExecuteW`, verb `open`, https only), so Windows
     picks the default browser and no folder window opens. The waiting screen always offers to open it
     again with the same code (`reopen_link_browser`), without asking for a new one. The window shows the code, the time
     left and one line on the account. Only one start runs at a time: a second press while one is starting does nothing.
  2. The app polls `GET /v1/link/status` every `poll_seconds`, on its own thread: one request at a time, also while the
     window is hidden. The window reads the state with `poll_link_status` and never asks the Vault itself. The poll stops at
     the code's expiry, when the player cancels, when a new code starts, or when the state is no longer `pending`.
  3. `linked`: `activation.json` gets `account: true`, the window shows the account, and the fetch limits come from the
     Vault's `access` block (2 fetches in any rolling hour, the account window). `expired` and `offline` (three failed polls
     in a row, or the start failed) are the window's problem screens. A refused start or registration has its own screen:
     `max_devices_reached` (the "manage my PCs" screen), `has_key` (this PC already has a key), `rate_limited` (wait a
     minute), `guest_limit` (the guest limit of the PC or of its address: the app waits), `update_required` (the update
     screen) and `refused` (any other refusal of the Vault, for example a banned device). A failure to reach the Vault is
     `offline`. A status of `max_devices_reached` ends the sign in the same way. A state the app does not know is treated as
     `pending` and logged.
  4. `POST /v1/link/unlink` moves the PC back to a guest licence: the flag is cleared and the window returns to the visitor
     state. The guest state of the last answer is dropped until the next pass reads the Vault again. A PC the Vault no
     longer has (`403 device_revoked`, or `401` on unlink) gets the same local result, and it is logged.
  The Vault's answer decides the flag too: a manifest whose `access.kind` is `account` (or `guest`) sets it at the next pass.
  A PC removed on the account page (`403 device_revoked` on the status, the manifest or a file) is shown as signed out at
  that answer, and a sign in that waits ends there.
  A linked PC is never registered again as a new guest, even when its token cannot be read.
- **Server address and transport.** A release build talks to an `https://` address only (`AGIO_VAULT_URL`, the developer
  override and the CLI are checked the same way: plain `http://` is allowed only for a loopback address in a debug
  build). The clients follow a redirect only to the same scheme, host and port, at most three; any other redirect is an
  error, so a token is never sent to another address. Every body read from the Vault is capped: 8 MiB for the manifest,
  64 MiB for a data answer or file (pricebooks, history, extras, history bundles, downloads, also after gzip), 1 MiB for
  the other JSON answers and for error bodies. A longer body is refused with an error and nothing is written.
- **File names from the manifest** are written as files directly in the output folder only: letters, digits, `.`, `_`
  and `-`, at most 128 characters, no `..`, no leading or trailing dot, and no Windows device name (`CON`, `NUL`,
  `COM1`... with or without an extension). Any other name stops the pass before a byte is written.
- **Guest limits.** The Worker allows 2 price fetches in any rolling 24 hours per guest, and 2 in any rolling hour per
  linked account (api spec). The app keeps the access block of each manifest, register and link answer:
  - A `429 guest_limit_reached` (or `guest_ip_limit_reached` when the PC cannot register) is not an error. The prices
    already written stay, nothing is retried before the time the Vault gives (`next_fetch_at`, or `Retry-After`), and the
    pass reports `fetch_wait_until`.
  - The manifest is read first, so a pass that finds nothing new downloads nothing and uses no fetch.
  - An automatic pass (every 30 minutes) waits 12 hours after the last fetch, so the two fetches of a day are spread. "Sync now"
    may use what is left at any time. A linked account has no such spacing: its window (2 fetches in an hour) is the
    Vault's rule, and the 30-minute passes fit in it. The same `next_fetch_at` and `429` rules apply to it.
  - The history bundle of a guest is downloaded only after a pass that synced new prices, in the same fetch window.
  - The main window shows a guest line with the fetches left and the next automatic update. A key licence has no line.
    One fetch left reads in the singular ("te queda 1 de 2"; "1 of 2 price updates left").
  - Automatic sync for a guest: a pass at most once every 12 hours after the last fetch (the app's rule, not the Vault's),
    so the automatic passes spread the fetches of a day (at most one per 12 hours) and never use both in the first hours. The 30-minute passes in between read nothing from the Vault
    while the wait lasts. "Sync now" is not spaced, and uses what is left. The main window says so: "checks for prices at
    most every 12 h, when there is news".
  - With no fetch left, "Sync now" is off until the time the guest line shows, and the limit notice explains why. With
    prices already downloaded the hero shows them as usual; a window that was spent by a download that did not finish is
    shown as a failed last download.
  - The connection pill is "connected" when the last pass answered, and also for a guest the Vault has answered before
    its first pass (the registration).
  - A PC whose token cannot be read registers again only when `activation.json` says guest: the Vault gives the guest
    device a new token for its machine id, and its used fetches stay. A key PC is not registered again (that would replace
    its key token); its pass fails with a local storage error, logged.
- The app creates a random machine id once (128 bits, hex) and keeps it in `activation.json` in the shared folder
  (see Channels).
- The app calls `POST /v1/register` on the Worker with `{ activation_key, machine_id, label: "agio-sync" }`. The Worker:
  - hashes the key with SHA-256 and looks the hash up in D1. A missing, revoked or expired license gets `403
invalid_or_inactive_license`.
  - when the machine already has a device of that license, reuses it and replaces its token (`200`).
  - when the machine is new, adds a device if the license has fewer active devices than `max_devices`
    (`201`); otherwise `403 max_devices_reached`.
  - refuses a revoked device with `403 device_revoked`.
  - returns a random device token (32 bytes, base64url), `device_id` and `license_id`. Only the SHA-256 of the token is stored.
- A failed activation shows a text chosen by a code, never the Vault's own message: `key_refused` (a 4xx answer of the
  Worker, such as an invalid or inactive license), `update_required` (426), `network` (the Worker cannot be reached),
  `server` (a 5xx answer or an answer the app does not read), `storage` (the machine id, the state file or the token
  cannot be saved), and `unknown` for anything else. The log keeps the HTTP status and the error code, never the key or
  the token.
- The token is stored in the Windows credential store (service `app.agio.sync`, user `activation-token`). If the credential
  store refuses the write (the failure is logged with its error kind, never the token), the token is kept in the file
  `activation.bin` in the shared folder, encrypted with Windows DPAPI for the current user. A plain file left by an older
  version is read once and rewritten encrypted.
- When this PC already holds a token, registering again sends it as `Authorization: Bearer <token>`, so the Worker can
  require it to re-register an active device (`REQUIRE_TOKEN_TO_REREGISTER`).
- Every later request to the Worker's device routes sends `Authorization: Bearer <token>` and `X-Machine-Id`. The Worker
  accepts it only when the token hash, the machine id, the device and the license are all active and the license has not
  expired; otherwise `401`.
- Keys and devices live only in Cloudflare D1 (`licenses`, `devices`). Keys are generated and revoked by
  the owner on the Worker. The app talks only to the Worker, and the Worker serves the price files from storage.
- A separate device signing key (credential store user `device-signing-key`, file `device.bin` as fallback, encrypted with
  DPAPI like `activation.bin`) belongs to the legacy device path. A new key is generated only when the credential store
  says there is none and no fallback exists; a read error is retried once and then fails the operation, so the registered
  device is never orphaned.
- `activation.json` is written atomically. A damaged file is kept as `activation.json.corrupt-<UTC time>` and its machine id
  is recovered when possible; a new machine id is generated only when none can be read (logged).
- One sync pass runs at a time: the automatic pass, "Sync now" and the tray share one gate, and a request while a pass runs
  is refused and shown as already running.
- A sync pass uses the legacy device path only when no activation token is stored and the PC cannot register as a guest.

## Channels

The build chooses its channel with `AGIO_SYNC_CHANNEL` (`prod`, the default, or `dev`; any other value fails the build,
`app/build.rs`).

| Channel | Build                     | Identifier          | Product name    | Config (`tauri.dev.conf.json` for dev) | Updates             |
| ------- | ------------------------- | ------------------- | --------------- | -------------------------------------- | ------------------- |
| `prod`  | `mise run build`     | `app.agio.sync`     | `Agio Sync`     | `tauri.conf.json`                      | Yes                 |
| `dev`   | `mise run build:dev` | `app.agio.sync.dev` | `Agio Sync Dev` | `tauri.dev.conf.json`                  | Never (see Updates) |

- **Own data.** Each channel has its own settings file, logs, history cache, backups and window state, in the folders of its
  identifier (`%APPDATA%\<identifier>`, `%LOCALAPPDATA%\<identifier>`).
- **Shared activation.** The activation files (`activation.json`, `activation.bin`), the device files (`device.bin`,
  `device.json`), the machine id and the keyring entries of service `app.agio.sync` are read from and written to the prod
  folder `%LOCALAPPDATA%\app.agio.sync\` by both channels (`paths::shared_dir`). The dev build therefore uses the same
  activation and the same device slot as the prod app and takes no extra device.
- **One app at a time.** Both channels take the named mutex `Local\AgioSync.Running` at start (`instance.rs`). A build that
  finds it taken:
  - on a manual launch, shows a warning dialog that says another version is open, and exits when the dialog is closed;
  - on a sign-in launch (the autostart entry passes `--autostart`), exits without a window or a dialog.

  The same build opened twice is handled first by the single-instance plugin. Isolated test builds (`AGIO_SYNC_DATA_DIR`
  in debug or `e2e` builds) do not take the mutex.

- **Autostart.** Each channel has its own "start with Windows" entry, named after its product name (`Agio Sync` or
  `Agio Sync Dev`). The prod entry keeps its name, so existing entries keep working.
- **Dev never updates and is never blocked.** A dev build never asks the updater, never shows an update line, a tray item or
  an update notification, and the Worker never refuses it (`X-Agio-Sync-Channel: dev`) when its licence is a dev licence
  (`allow_dev_channel = 1`, set by the owner). A dev build activated with an ordinary licence is gated like prod.

## Addon files

- **Layout.** The app writes the addon's files into the `Agio` folder of the WoW AddOns folder, as before, unless the split
  addons are installed. `Agio_Prices\Agio_Prices.toc` next to it selects the split layout (`agio_sync_core::layout`, the
  one place that decides it, logged once per pass):
  - `Agio_Prices\`: `pricebook_active.lua`, `pricebook_status.lua`, `pricebook_extras.lua`;
  - `Agio_History\`: `pricebook_history.lua`;
  - `Agio_Houses\`: `pricebook_houses.lua`.
  - `Agio_Realms\`: slot files for additional configured realms, written only when `Agio_Realms\Agio_Realms.toc`
    already exists (the app never creates the `Agio_Realms` folder).
- **State stays in `Agio`.** The `.etag-state.json`, the per-series `.json` files, the houses cache (`pricebook_houses_<region>_<ruleset>.lua`,
  with its three houses) and the `.houses` cache stay in the `Agio` folder in both layouts. The split layout writes no
  per-series `.lua` copy.
- **Legacy copies.** When the split layout is used, the app removes the five legacy files and any other `pricebook_*.lua`
  from the `Agio` folder, after the new files exist. `Agio.toc` and files that are not `pricebook_*.lua` are never removed.
- **Houses without the active house.** In the split layout `pricebook_houses.lua` leaves out the house of
  `pricebook_active.lua`, which the addon answers from the active file. The legacy file keeps all three houses.
- **Houses the player keeps.** `pricebook_houses.lua` also leaves out the houses the player unticked in the addon
  (`houses.neutral`, Blackwater, and `houses.other`, the other faction's house). The whole houses file cached in the Agio
  folder keeps all three; only the addon-facing copy is filtered, in both layouts.
- **Packed rows.** The price rows are packed to keep the addon's memory low. `pricebook_active.lua`, the legacy
  per-series `.lua` copy, the houses cache and `pricebook_houses.lua` use the same format:
  - the `items` table of a price book, and each house of the houses file, has `packed = true,` before `columns`;
  - each row is a string `[id] = "v1,v2,...",` holding the values in the order of `columns`, joined by `,`. A number is
    written as the server sent it (`12345`, `3.25`, `0.0`); a row shorter than `columns` has fewer fields, and the
    values the row does not have are absent.
  - `pricebook_history.lua`, `pricebook_extras.lua` and `pricebook_status.lua` are not packed.
    The houses cache is the same file as the whole houses file, so the addon-facing `pricebook_houses.lua` is still a
    text cut of it (the blocks of the left-out houses are removed) and needs no second format.
- **Format version.** `.etag-state.json` stores `addon_format`: the format the addon-facing Lua files were written in
  (`ADDON_LUA_FORMAT`, `2` for the packed rows). A state file without the field is format `1`. A new state is format `2`.
  - In the sync pass, when the stored format differs, the files are re-rendered without waiting for a `200` (a `304`
    writes nothing): `pricebook_houses.lua` and the whole houses file from the `.houses` cache, and `pricebook_active.lua`
    (and the legacy per-series `.lua` copy, when it exists) from the series' saved `<stem>.json`. A series that was synced
    and has no saved JSON gets its ETag cleared, so its next request is a `200`. The same happens when the active file is
    missing for a synced series.
  - In bridge mode the app renders nothing itself: when the stored format differs, the pass fetches the active copy and the
    houses file again, whatever their checksum says.
  - The stored format is written once those files are done. A pass that fails before that is retried by the next pass.
  - Each re-render logs `addon_files_rewritten` once (info) with `from`, `to`, the files written and the ETags cleared.
- **Compact files.** An addon that has `"packed_format": 1` in `Agio/manifest.json` gets its price rows and its history in the
  compact form. The addon owns the format: the contract is in its specification (Agioah/agio-addon#250, "Compact format 1"),
  and `core/tests/fixtures` has its test vectors. Without the field, or with a number the app does not know, the files are the
  ones described above, byte by byte. `OutputLayout::form` holds the choice, made once per pass.
  - **Where.** `pricebook_active.lua`, `pricebook_houses.lua`, `pricebook_realm_N.lua` and `pricebook_history.lua`, in the same
    folders. Everything else stays raw: the per-series copies, the whole houses file, the per-realm caches and the JSON files. The
    checksums and the `304` answers are those of the raw data, so they do not change with the form.
  - **How.** `compact.rs` turns the raw text of a file into its compact text and back; it is the only place that knows the format.
    `price_files.rs` applies it as the last step of each write, then compares with the file on disk. Each block is read back
    before it is used. A table that does not fit stays raw, and logs `price_table_left_raw` (warn) with the reason.
  - **Change of form.** At the start of a pass, before any request and before a guest's wait, the files on disk are converted
    (`price_files_converted`, info). To compact: from the file itself. To raw: from the file on this computer whose compact
    form is exactly the one on disk; without one, the values of the compact file are written as rows. A converted file keeps its
    time, because the time of the active file is shown as the last sync. A half-installed addon gets no conversion.
  - **Raw copy.** In the split layout with one house, nothing else has the bytes of the active file, so they are kept in
    `Agio\.raw\pricebook_active.lua` while the active file is compact.
  - **Reading.** Every reader of these files takes both forms (`expand_text`, `compact_row_count`). A broken compact file counts as a
    file without data for the prices, and as unreadable for the history, which is then not overwritten with fewer items.

## Download choice (the addon)

The player chooses in the addon what the app downloads. The addon writes it into its SavedVariables file as
`AgioDB.priceDownload` (version 1): `historyRange` (`none`, `1D`, `7D`, `14D`, `30D`, `60D`, `90D`), `historyItems`
(`own` or `all`) and `houses` (`neutral`, `other`). The app reads it from every account's file (`price_download.rs`) and
merges the accounts to the widest choice: the longest range, `all` over `own`, and each house on if any account has it on.
An account without the table, or with a version the app does not read, has no choice and is left out of the merge. When no
account has a choice, the defaults apply: `30D`, `own`, Blackwater on and the other faction off. An invalid value falls
back to its default for that setting only. The fallbacks are logged once per pass, and so is the applied choice.

The settings view shows the choice as a read-only line; the app has no toggle for it. An older settings file that still has
`history_all_items` loads, and the key is ignored.

## History

- **Per-item refresh.** Every sync pass (every 30 minutes) asks `POST /v1/exports/history` for the scope items; the answer
  is cached per item in `history_cache.json` and written to `pricebook_history.lua` (`ns.PricebookHistory`).
- **Range `none`.** The history is not fetched, and `pricebook_history.lua` is the empty stub the addon ships.
- **All items.** With `historyItems = "all"`, the scope is every item of the pricebook, and the app also reads the house's
  `pricebook_history_<region>_<ruleset>_<faction>.json` bundle. The publisher rebuilds that bundle on every publish pass
  (every 15 minutes); the app downloads it again when its bytes change.
- **Fresh hours.** The server sends one point per hour of the 168-hour window (repeating the last known price), so `1D`
  and `7D` have their 24 and 168 points and the addon draws them as they come, without filling gaps.
- **Reduced before writing.** Before `pricebook_history.lua` is written, the hourly part of each item keeps every point of the
  last 24 hours, one point per local 6-hour bucket for the points up to 168 hours old (lowest of the lowests, typical
  averaged and rounded to the copper, newest key and listings), and drops the older ones.
- **Limited to the range.** After that reduction, the file keeps what the range asks for. `1D` keeps the hourly points of the
  last 24 hours and no daily points. Every other range keeps the hourly part as reduced and the daily points of its last
  days, today included: `7D` 7 UTC days, `14D` 14, `30D` 30, `60D` 60, `90D` 90. The daily points older than that are dropped.

## Price sharing

The app sends the prices of the player's own Full Scans to the Vault (`POST /v1/scans`, see the api spec). It is optional
and on by default (`share_price_updates`).

- **The player is told first.** The welcome step of the first-time setup explains it and has its switch. A player who
  finished the setup before it existed gets a notice in the main window with "Share" and "Do not share". Nothing is sent until
  then (`share_notice_seen`). The main window always shows the state, and Options > General has the switch.
- **When.** After each successful sync pass, and when WoW writes the SavedVariables (`/reload` or logout).
- **What.** For each house of `AgioDB.houseFullScan`, the entries of `AgioDB.houseLatest` that carry the time of that Full Scan.
  Searches, absences and random-enchant variants (`i:<id>:<suffix>`) are not sent. A scan older than one hour is not sent:
  the server already gets the prices of Blizzard every hour.
- **Only changes.** `scan_upload_state.json` (local data folder) keeps the last accepted price per item and house, and the last
  Full Scan handled. A scan is compared once and only the prices that differ are sent, in gzip, at most 20,000 items per
  upload. A SavedVariables file with the same size and modification time is not read again.
- **Failures.** A network error, `401`, `429` or a server error is tried again on the next pass. A ban (`403`) or a refused
  content (`400`, `413`) drops that scan. No failure changes the result of the sync.
- **Guests do not share.** The Vault refuses uploads from a guest licence (`403 guest_upload_not_allowed`), so a guest PC
  sends nothing: the pass ends without an error and without a notice, the notice of the main window stays hidden, and the
  state line says that sharing needs an activation key. The welcome step has no sharing row for a PC with no key: it
  gives the limit line instead. In Options > General the switch shows off and cannot be changed, with the note "Needs an
  activation key". The saved choice does not change, so the player finds it again after activating a key.
- **Privacy.** The payload has the house, the scan time, the versions and the item prices. It has no character or account name.
  The Worker links the upload to the device and the licence.

## Updates (prod)

The app never opens a dialog for an update. Every pass records the latest release announced by the Worker, and the main
window, the tray and the notifications show that state.

1. **Announcement.** Every manifest request (`GET /v1/manifest`) sends `X-Agio-Sync-Version` (the running version, from
   `Cargo.toml`) and `X-Agio-Sync-Channel`. The Worker answers with a top-level `app` field in the manifest:
   `{ version, notes, pub_date }`, taken from R2 `app/latest.json`. A dev build ignores the field. The app's `notes` are
   stored and served, but the app does not display them.
2. **Refusal.** The Worker can answer `426 update_required` instead of the data (see Three-day gate). The app is then
   blocked: prices are paused until the app is updated. Entering the blocked state sends one OS notification; the next
   successful pass clears the block.
3. **What the player sees** (`ui/index.html`, `update-line`; `app/src/tray.rs`):

   ```text
   +----------------------------------------------------------------------------+
   | New version of Agio Sync available (0.12.4).                    [ Install ] |
   +----------------------------------------------------------------------------+
   ```

   When the Vault refuses the build, the line reads "Prices are paused until you update Agio Sync." and the hero title
   switches to the out-of-date text. The line sits above the dashboard. A failed install shows a short failure text on
   the same line.

   The tray menu gets one item above the other items while an update is offered:

   ```text
   <status header, e.g. "Up to date">
   --------------------------------------
   Install update 0.12.4                  <- greyed out as "Installing update…" while it runs
   --------------------------------------
   Open / Sync now / Pause / Options
   --------------------------------------
   Quit
   ```

   An OS notification ("There is a new version of Agio Sync. Open it to install the update.") is sent once per new version
   and per app run. It follows the sync-problems switch (`notify_sync_problems`).
   The settings view shows the running version at the bottom left: `Agio Sync 0.12.4`.

4. **Install.** The window's Install button and the tray item both call the same install. One install runs at a time; a
   second request while one runs is refused.
   - The app asks the Tauri updater for `{Vault base}/v1/app/update?current=<running version>`. The base URL comes from the
     build (`AGIO_VAULT_URL`, or the hidden developer override).
   - `204` means no update. The offer is cleared unless the Vault still refuses the build.
   - `200` returns the static Tauri JSON: `version`, `notes`, `pub_date` and `platforms.windows-x86_64` with `signature` and
     a download URL under `/v1/app/download/<file>`.
   - The installer is downloaded and its signature is checked against the minisign public key in
     `app/tauri.conf.json` (`plugins.updater.pubkey`). The install is passive (`windows.installMode`
     `passive`). On Windows the installer ends the running app and restarts it.
   - A failure is logged with its stage (`endpoint`, `check` or `install`) and error, shows the update-failed notification,
     and the line shows its failure text. The player can try again from the line or the tray.
5. **Version.** The running version is shown at the bottom of the settings view, from `get_app_info`.

`tauri.conf.json` has no `bundle.createUpdaterArtifacts` and no endpoints. Normal builds never need the signing key. The
endpoint is set at run time, and the release script enables the updater artifacts for its own build only.

## Three-day gate

The Worker refuses data to outdated prod apps after a grace period (the Worker's own code, not public).

- **Routes.** `GET /v1/manifest` and `GET /v1/download/<file>`, after device authentication (a missing or invalid device
  token is still `401`, first).
- **Rule.** A request is refused with `426` when all of these hold:
  - the channel is not `dev` (a missing channel header counts as prod, and `dev` counts only for a licence with
    `allow_dev_channel = 1`; any other licence that declares `dev` is treated as prod);
  - a valid `app/latest.json` exists;
  - the client version is not the published version (a missing or invalid version, or one above the published version,
    counts as outdated);
  - more than 3 days have passed since the published release's `pub_date` (`UPDATE_GRACE_MS`). The clock starts when the
    release is published, not when the app is installed.
- **Answer.** `426 Upgrade Required`, `Cache-Control: no-cache`, no data:

  ```json
  {
    "error": "update_required",
    "latest_version": "0.13.0",
    "published_at": "2026-12-11T10:00:00Z"
  }
  ```

- **Missing release.** No valid `latest.json` refuses nobody.
- **App behaviour.** The app enters the blocked state (see Updates), notifies once and keeps the prices already written to
  WoW. It writes no new data until it is updated; the addon keeps reading the last files.
- **Old versions.** Versions 0.12.1 and older have no update support. After the gate they only show a sync error and need a
  manual install of the current installer.
- **Logs.** `update_required` is logged at `info` with `app_version`, `latest_version` and `app_channel`. No token is logged.

## Languages

- **Single list.** The app ships ten languages from `app/src/i18n.rs` (`LANGUAGES`): `es`, `en`, `de`, `fr`, `it`, `pt`,
  `ru`, `ko`, `zh-cn` and `zh-tw`. The window (`ui/js/common.js`, `options.js`, `main.js`), the tray (`tray.rs`),
  notifications (`notify.rs`) and restore results read the same `ui/locales/<code>.json` files. The window receives the
  active code, BCP 47 tag and choice list from `get_language`.
- **Automatic default.** A first run (no settings file) stores `language: "auto"`, which resolves from the Windows
  display language (`GetUserDefaultUILanguage`): Taiwan, Hong Kong, Macao and neutral Hant (`0x7C04`) map to `zh-tw`;
  other Chinese maps to `zh-cn`; any Portuguese maps to `pt`; any unsupported language maps to `en`. An existing saved
  choice (including `es` or `en`) is kept.
- **Fallback and logging.** An unknown stored code or a locale file that fails to parse falls back to English (`en`) and
  logs an error (`language_unknown` or `locale_invalid`).
- **Options and live updates.** Options offers a native `<select>` with Automatic first, then each language by its own
  name. Saving a change emits `language-changed` and refreshes the tray immediately; notifications read the active
  language when shown. Dates and relative times use `Intl.RelativeTimeFormat` and `toLocaleString` with `<html lang>`.
  System font fallbacks cover `zh-CN`, `zh-TW` and `ko` (`word-break: keep-all`).

## App icon

- The app, the installer and the tray icon use the Agio "A" alone (no coin, no text). The icons in `app/icons/` still
  show the earlier silver "A"; `docs/assets/agio-minimap-original.webp` now holds the current copper mark. The icons in
  `app/icons/` are `32x32.png`, `128x128.png`, `128x128@2x.png`, `icon.png` (512 px) and `icon.ico` (frames of 16, 24, 32,
  48, 64, 128 and 256 px).
- Shipped from Agio Sync 0.12.4.
- The tray adds its status dot on top of the A (`tray.rs`, `with_status_dot`).
- The window title bar shows the current copper "A" (`ui/index.html`).

## Known issues

- **Old icon after an update.** After an update from 0.12.3 or earlier, Windows can keep showing the old icon on the
  desktop and Start shortcuts and on the taskbar pin, because of its icon cache. The installed `agio-sync.exe` already
  carries the A. Not fixed; recorded only. Workarounds: unpin and pin the app again, refresh the icon cache
  (`ie4uinit.exe -show`), or sign out and back in.
- **Legacy device path.** Without an activation token the sync pass uses the core's direct API client (`/v1/exports/*`).
  The Worker does not serve those routes, so this path cannot sync against the Worker. The bridge path serves
  several realms in one pass; the legacy device path is not served by the Worker.
- **Generic title bar glyph.** See App icon.

## Realms and multi-realm sync

- **Realm list (`settings.realms`).** Settings keep up to 4 realms (`region`, `ruleset`, optional `faction` of
  `alliance` or `horde`, and `primary`). Exactly one realm is marked primary (the main realm). Editing the list goes
  through the dedicated `save_realms` command, so saving unrelated options from an older window state cannot revert or
  empty `settings.realms`.
- **Silent migration.** Older settings files (for example with `manual_selection` or legacy v1 fields) are migrated into
  `settings.realms` on read without asking the player.
- **Current realm rule.** When the last played character's realm is in `settings.realms`, that realm is the current
  realm; otherwise the main realm is current. The faction follows a fixed fallback order: the detected character's
  faction (`alliance` or `horde`), then the realm's saved `faction`, then `alliance`.
- **Single manifest, per-realm cache.** A sync pass reads one manifest per pass inside the same fetch window and writes
  a local per-realm cache for each configured realm. When a realm is removed from `settings.realms`, its local cache
  files are deleted.
- **`Agio_Realms` slots.** Extra configured realms are placed into `Agio_Realms` slots only when
  `Agio_Realms\Agio_Realms.toc` exists (never creating the folder). When the current realm is not the main realm, the
  main realm is placed in the first slot; active slots are rewritten and unused slots receive a placeholder.
- **Swap without network.** When saved characters change in WoW's `SavedVariables`, the app swaps the active addon
  files and `Agio_Realms` slots from the local per-realm cache without hitting the network.
- **Wrong-faction protection.** When swapping to a character of the other faction on the same realm and its active
  pricebook is not cached yet, Agio Sync writes the empty active stub (`EMPTY_ACTIVE_STUB`) so the addon never shows the
  other faction's prices as the character's own and falls back to `pricebook_houses.lua` (which has all allowed houses).
- **Bridge vs legacy path.** Multi-realm sync runs through the bridge path, which serves several realms; the legacy
  device path (`/v1/exports/*`) is not served by the Worker.

## Release process

The steps and what the script checks are in [release.md](release.md). Only the owner publishes.
