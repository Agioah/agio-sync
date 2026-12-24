# Design

The prototype of Agio Sync is the app's real window (`ui/`) running in a browser. `bridge.js` answers in place of the
Rust side with fixed sample data, and `index.html` chooses the screen, the size and the language.

- `mise run design:build` writes it to `dist/prototype`. It fails when the window calls a command that has no sample answer.
- The owner reviews it as a private online artifact, updated from `dist/prototype`. Its address is not written here.
- A change of the window is validated there **before** it is merged. The steps are in `../AGENTS.md`, "Design first".
- The app never loads anything of this folder.
- `DECISIONS.md` holds what the owner decided.
