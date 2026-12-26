#!/usr/bin/env node
/**
 * Command check (`mise run check:commands`, part of `mise run check`).
 *
 * The window calls the Rust side with `invoke("name", ...)`. Every such name must be a command the app registers in its
 * invoke handler (`generate_handler!` in `app/src/lib.rs`), and every name the window calls must also have an answer in
 * the design prototype (`design/bridge.js`, which stands in for the Rust side in the browser). A name that is missing
 * on either side fails the check, so a command cannot be called from the window without existing in the app.
 *
 * Only the names are compared: the arguments and the answers are not. The findings print the file, the line and the
 * name. Exit code: 0 when nothing is missing, 1 when at least one name is missing, 2 when a file cannot be read.
 *
 * Usage: `node scripts/check-commands.mjs [repository-root]`. The root defaults to the repository (the folder above this
 * script); the tests point it at a fixture.
 */
import { readFileSync, readdirSync, statSync } from "node:fs";
import { join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

/** The window's files that call the Rust side, relative to the root. */
const WINDOW_DIRECTORY = "ui";
/** The design prototype's stand-in for the Rust side, relative to the root. */
const BRIDGE_FILE = "design/bridge.js";
/** The Rust file that registers the commands, relative to the root. */
const HANDLER_FILE = "app/src/lib.rs";

/**
 * Every `invoke("name"` call of a source text, with its line number (1-based).
 *
 * @param {string} source The text of a window file.
 * @returns {{ name: string, line: number }[]} The calls, in source order.
 */
export function invokedCommands(source) {
  const calls = [];
  const pattern = /\binvoke\(\s*["']([a-z_][a-z0-9_]*)["']/g;
  for (const match of source.matchAll(pattern)) {
    const line = source.slice(0, match.index).split("\n").length;
    calls.push({ name: match[1], line });
  }
  return calls;
}

/**
 * The names of the commands in the invoke handler of the app: the last path segment of each entry of
 * `generate_handler![...]`, so `commands::sync_now` and `link::start_link` are `sync_now` and `start_link`.
 *
 * @param {string} rustSource The text of `app/src/lib.rs`.
 * @returns {Set<string>} The registered names.
 */
export function registeredCommands(rustSource) {
  const block = /generate_handler!\[([\s\S]*?)\]\s*\)/.exec(rustSource);
  if (!block) return new Set();
  const names = block[1]
    .split("\n")
    .map((line) => line.replace(/\/\/.*$/, "").trim())
    .join(" ")
    .split(",")
    .map((entry) => entry.trim())
    .filter((entry) => entry.length > 0)
    .map((entry) => entry.split("::").pop());
  return new Set(names);
}

/**
 * The names the design prototype answers: the keys of its `const commands = { ... }` object.
 *
 * @param {string} bridgeSource The text of `design/bridge.js`.
 * @returns {Set<string>} The answered names.
 */
export function bridgeCommands(bridgeSource) {
  const block = /const commands = \{([\s\S]*?)\n {2}\};/.exec(bridgeSource);
  if (!block) return new Set();
  const names = [...block[1].matchAll(/^ {4}([a-z_][a-z0-9_]*)\s*:/gm)].map((match) => match[1]);
  return new Set(names);
}

/**
 * The names that a window call uses without a registered command or without a prototype answer.
 *
 * @param {{ file: string, name: string, line: number }[]} calls Every call of the window.
 * @param {Set<string>} registered The names the app registers.
 * @param {Set<string>} answered The names the prototype answers.
 * @returns {{ file: string, line: number, name: string, rule: string }[]} One finding per call and rule.
 */
export function missingCommands(calls, registered, answered) {
  const findings = [];
  for (const call of calls) {
    if (!registered.has(call.name)) {
      findings.push({ ...call, rule: "not-registered-in-app" });
    }
    if (!answered.has(call.name)) {
      findings.push({ ...call, rule: "no-prototype-answer" });
    }
  }
  return findings;
}

/** Every `.js` and `.html` file under a folder, in a stable order. */
function windowFiles(directory) {
  const files = [];
  for (const entry of readdirSync(directory).sort()) {
    const path = join(directory, entry);
    if (statSync(path).isDirectory()) {
      files.push(...windowFiles(path));
    } else if (/\.(js|html)$/.test(entry)) {
      files.push(path);
    }
  }
  return files;
}

/**
 * Runs the check over a repository root.
 *
 * @param {string} root The repository root.
 * @returns {{ findings: ReturnType<typeof missingCommands>, calls: number }} The findings and how many calls were read.
 */
export function checkRoot(root) {
  const calls = [];
  for (const file of windowFiles(join(root, WINDOW_DIRECTORY))) {
    const source = readFileSync(file, "utf8");
    for (const call of invokedCommands(source)) {
      calls.push({ ...call, file: relative(root, file).replaceAll("\\", "/") });
    }
  }
  const registered = registeredCommands(readFileSync(join(root, HANDLER_FILE), "utf8"));
  const answered = bridgeCommands(readFileSync(join(root, BRIDGE_FILE), "utf8"));
  return { findings: missingCommands(calls, registered, answered), calls: calls.length };
}

function main() {
  const root = resolve(process.argv[2] ?? join(fileURLToPath(import.meta.url), "..", ".."));
  let result;
  try {
    result = checkRoot(root);
  } catch (err) {
    process.stderr.write(`${JSON.stringify({ level: "error", message: "cannot read the files", error: err.message })}\n`);
    return 2;
  }
  for (const finding of result.findings) {
    process.stdout.write(`${finding.file}:${finding.line}: "${finding.name}" (${finding.rule})\n`);
  }
  if (result.findings.length > 0) {
    process.stderr.write(`${result.findings.length} finding(s): the window calls a command that is not in the check.\n`);
    return 1;
  }
  process.stdout.write(`check:commands: ${result.calls} window calls, all registered and answered.\n`);
  return 0;
}

if (process.argv[1] && fileURLToPath(import.meta.url) === resolve(process.argv[1])) {
  process.exitCode = main();
}
