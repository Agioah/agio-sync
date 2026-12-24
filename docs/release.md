# Publishing Agio Sync

Only the owner publishes. CI never builds an installer, never publishes and reads no secret.

There is no release in this repository yet. When there is one, it is built from `prod`.

## What the computer needs

| Variable                             | Content                                                                 |
| ------------------------------------ | ----------------------------------------------------------------------- |
| `AGIO_VAULT_URL`                     | The address of Agio Vault. It is embedded in the app at build time      |
| `AGIO_SYNC_SIGNING_KEY`              | The path of the updater's private key file, kept outside the repository |
| `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` | The password of that key, when it has one                               |

The public key in `app/tauri.conf.json` must be the one of that private key: installed apps verify every update with it.

## Steps

1. Raise the version (plain `x.y.z`) in `app/tauri.conf.json` and `app/Cargo.toml`, and refresh `Cargo.lock`.
2. `mise run check`, then a pull request into `dev` and one from `dev` into `prod`.
3. On a clean checkout of `prod`, `mise run release`. For notes, run
   `pwsh -NoProfile -File scripts/publish-release.ps1 -Notes "What changed"`.
4. `GET /v1/app/update?current=<previous-version>` answers `200` with the new version, and its download URL answers `200`.

The script stops at the first failure: a branch other than `prod`, a dirty working tree, two different versions, a version
not newer than the published one, or a missing variable. It builds and signs the installer, uploads it, uploads
`app/latest.json` last, so a player never sees a version that points at a missing file, and then deletes the previous
installer.

## Good to know

- Publishing starts the three-day gate of [spec.md](spec.md): older apps must then update to keep receiving prices.
- The test build (`mise run build:dev`, "Agio Sync Dev") installs beside the real one, is never published and never
  updates itself.
- **`Version X is not newer than the published Y`**: raise the version and run it again.
- **`The updater signature was not produced`**: check the key file.
