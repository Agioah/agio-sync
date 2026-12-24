# Contributing

Thank you for helping. This is Agio Sync, the desktop app of Agio, for Windows.

## How to run it

You need Windows and [mise](https://mise.jdx.dev). It installs the tools of `mise.toml`.

```sh
mise install            # the tools of mise.toml
mise run install        # the locked dependencies and the git hooks
mise run check          # every check, the same as CI
mise run design:build   # the window with sample data, in dist/prototype
```

[development.md](../docs/development.md) explains the environment variables and the builds. The server is a separate,
private project: the tests run without it.

## Where things are

| Folder     | What it holds                                                                                                         |
| ---------- | --------------------------------------------------------------------------------------------------------------------- |
| `core/`    | The library and the command line tool, in Rust.                                                                       |
| `app/`     | The desktop app, with [Tauri](https://tauri.app): tray, updates, backups and settings.                                |
| `ui/`      | Its window: HTML, CSS, JavaScript and the texts in Spanish and English.                                               |
| `design/`  | The prototype: the real window with sample data, reviewed before a change is merged.                                  |
| `scripts/` | The checks and the release.                                                                                           |
| `docs/`    | [For players](../docs/app.md), [development](../docs/development.md), [how it works](../docs/spec.md) and [releases](../docs/release.md).            |

## What is accepted

- Fixes for bugs and for wrong texts, in Spanish and in English. Every visible text has both versions.
- Documentation and tests.
- Ideas, through the issue form. Discuss a larger change in an issue before you write it.

Only the owner validates design. A change of the window is reviewed in the prototype before it is merged.

## Rules

- Open a pull request against `dev`, in a branch of its own, one change per pull request.
- Read [AGENTS.md](../AGENTS.md): it holds the rules of the code.
- Commits and pull requests in English, following Conventional Commits (`feat:`, `fix:`, `docs:`, `chore:`, ...).
- A change of behaviour comes with its test.
- Never add a key, a token, an address of a server, an e-mail, a personal path, a character name or a real SavedVariables
  file.
- Do not skip the hooks (`--no-verify`). Fix what they report.

What you send is published under the license of the project, GPL-3.0.

## Reporting

Bugs and ideas: the issue forms. Security problems: see `SECURITY.md`.
