# Publishing Agio Sync

Only the owner publishes. Releases are built from `prod`, either through GitHub Actions (with owner approval in the
`production` environment) or manually from a local machine.

## GitHub Actions publishing

The workflow `.github/workflows/publish.yml` runs on pushes to `prod` and on manual `workflow_dispatch` (with optional
`notes` input). It only runs when the repository variable `PUBLISH_ENABLED` is `true`, and it waits for owner approval
in the `production` environment (restricted to the `prod` branch).

### Required secrets in the `production` environment

| Secret | Content |
| --- | --- |
| `AGIO_VAULT_URL` | The address of Agio Vault (`https://vault.agioah.com`) |
| `AGIO_SYNC_SIGNING_KEY_CONTENT` | Full contents of the updater's minisign private key file |
| `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` | Optional password of that key, if it has one |
| `CLOUDFLARE_API_TOKEN` | Cloudflare API token with R2 Object Write access to `agio-vault` |
| `CLOUDFLARE_ACCOUNT_ID` | Cloudflare account ID owning the `agio-vault` bucket |

## Local publishing

| Variable | Content |
| --- | --- |
| `AGIO_VAULT_URL` | The address of Agio Vault. It is embedded in the app at build time |
| `AGIO_SYNC_SIGNING_KEY` | The path of the updater's private key file, kept outside the repository |
| `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` | The password of that key, when it has one |

The public key in `app/tauri.conf.json` must be the one of that private key: installed apps verify every update with it.

## Steps

1. Raise the version (plain `x.y.z`) in `app/tauri.conf.json` and `app/Cargo.toml`, and refresh `Cargo.lock`.
2. `mise run check`, then a pull request into `prod`.
3. Either approve the `Publish` workflow run in GitHub Actions (or run it via `workflow_dispatch` with optional notes),
   or on a clean local checkout of `prod`, run `mise run release` (for notes:
   `pwsh -NoProfile -File scripts/publish-release.ps1 -Notes "What changed"`).
4. `GET /v1/app/update?current=<previous-version>` answers `200` with the new version, and
   `GET /v1/app/download/latest` answers `200`.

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
