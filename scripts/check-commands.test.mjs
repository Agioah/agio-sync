// Tests of the command check (`scripts/check-commands.mjs`). Run with `node --test scripts/`, as `mise run check:commands`
// does. The fixtures are written to a new temporary folder, and the last test checks the real repository.
import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import {
  bridgeCommands,
  checkRoot,
  invokedCommands,
  missingCommands,
  registeredCommands,
} from "./check-commands.mjs";

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");

const HANDLER = `
        .invoke_handler(tauri::generate_handler![
            commands::load_settings,
            // a comment with a name: commands::not_real
            link::start_link,
            activation::register_guest
        ])
`;

const BRIDGE = `
(function () {
  const settings = {
    version: 1,
    output_dir: "",
  };
  const commands = {
    load_settings: () => ({ ...settings }),
    start_link: ({ provider }) => ({ code: "ABCD-2345" }),
    report_ui_error: ({ context }) => null,
  };
  window.__TAURI__ = {};
})();
`;

test("reads every invoke call with its line", () => {
  const source = 'const a = 1;\nawait invoke("sync_now");\nawait invoke(\n  "start_link", { provider });\n';
  assert.deepEqual(invokedCommands(source), [
    { name: "sync_now", line: 2 },
    { name: "start_link", line: 3 },
  ]);
});

test("registered names are the last path segment of the handler entries, without comments", () => {
  assert.deepEqual([...registeredCommands(HANDLER)].sort(), ["load_settings", "register_guest", "start_link"]);
});

test("the prototype answers only the names of its commands object", () => {
  // `output_dir` is a settings key, not a command.
  assert.deepEqual([...bridgeCommands(BRIDGE)].sort(), ["load_settings", "report_ui_error", "start_link"]);
});

test("a call with no registered command is a finding", () => {
  const findings = missingCommands(
    [{ file: "ui/js/main.js", name: "unlink_device", line: 7 }],
    new Set(["start_link"]),
    new Set(["unlink_device"]),
  );
  assert.deepEqual(findings, [
    { file: "ui/js/main.js", name: "unlink_device", line: 7, rule: "not-registered-in-app" },
  ]);
});

test("a call with no prototype answer is a finding too", () => {
  const findings = missingCommands(
    [{ file: "ui/js/main.js", name: "start_link", line: 3 }],
    new Set(["start_link"]),
    new Set(),
  );
  assert.deepEqual(findings, [{ file: "ui/js/main.js", name: "start_link", line: 3, rule: "no-prototype-answer" }]);
});

test("a window that calls an unregistered command fails the check, and the repository passes it", () => {
  const root = mkdtempSync(join(tmpdir(), "agio-commands-"));
  try {
    mkdirSync(join(root, "ui", "js"), { recursive: true });
    mkdirSync(join(root, "app", "src"), { recursive: true });
    mkdirSync(join(root, "design"), { recursive: true });
    writeFileSync(join(root, "ui", "js", "main.js"), 'invoke("load_settings");\ninvoke("not_registered");\n');
    writeFileSync(join(root, "app", "src", "lib.rs"), HANDLER);
    writeFileSync(join(root, "design", "bridge.js"), BRIDGE);
    const result = checkRoot(root);
    assert.equal(result.calls, 2);
    assert.deepEqual(
      result.findings.map((f) => [f.name, f.rule]),
      [
        ["not_registered", "not-registered-in-app"],
        ["not_registered", "no-prototype-answer"],
      ],
    );
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("every window call of the repository is registered and answered by the prototype", () => {
  const result = checkRoot(repoRoot);
  assert.ok(result.calls > 0, "the window calls the Rust side");
  assert.deepEqual(result.findings, []);
});
