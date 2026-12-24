#!/usr/bin/env node
/**
 * Privacy check over the tracked files (`mise run check:privacy`, part of `mise run check` and of the pre-commit hook).
 *
 * It looks for values that must never reach the repository (AGENTS.md, "Never commit private data"):
 *
 * - owner-like absolute paths: a drive letter followed by `Users`, `Github` or `BattleNet`;
 * - private IPv4 addresses (10/8, 172.16/12, 192.168/16, and 100.64/10 for carrier NAT and Tailscale);
 * - `*.ts.net` names (a tailnet host);
 * - `/home/<user>/` paths of a Linux home folder;
 * - e-mail addresses whose domain is not an example domain and whose local part is not a no-reply address.
 *
 * Each finding prints the file and the line, and the rule. The matched value is never printed. A value is allowed only
 * when it is one of the exact fixtures in `ALLOWED_FIXTURES`, in the named file, with its reason written down. The list is
 * kept short on purpose: a fixture that needs a value to be private gets a placeholder instead.
 *
 * Only the tracked files are read (`git ls-files`). Binary files are skipped (a NUL byte in the first 8 KiB). The run
 * reads the whole list once and takes a few seconds on the repository.
 *
 * The check runs in the repository root (`mise run` does that). Exit code: 0 when nothing is found, 1 when at least one
 * finding is printed, 2 when git cannot list the files.
 * Logs are JSON lines on stderr. They never contain a matched value, only the file and the rule.
 */
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

/**
 * A rule of the check. `pattern` is global, `label` is shown in the output, and `accept` (optional) drops a match that
 * is a documented placeholder.
 *
 * @typedef {{
 *   readonly id: string,
 *   readonly label: string,
 *   readonly pattern: RegExp,
 *   readonly accept?: (value: string) => boolean,
 * }} Rule
 */

/**
 * Exact values that the rules find and that are allowed on purpose. Each one names its file and its reason.
 * Keep this list small: prefer a placeholder in the text over a new entry.
 *
 * @type {readonly { readonly file: string, readonly value: string, readonly reason: string }[]}
 */
export const ALLOWED_FIXTURES = [
  {
    file: "app/src/paths.rs",
    // Joined at run time, so that this file does not hold the path it allows.
    value: ["C:", "/Users/player/AppData/Local"].join(""),
    reason:
      "a synthetic folder in the path unit tests, joined in memory and never opened",
  },
];

/** Example domains that RFC 2606 reserves for documentation and tests. */
const EXAMPLE_DOMAIN = /(^|\.)example\.(com|org|net|test|invalid)$/i;

/**
 * File extensions that look like a top-level domain in a file name (`128x128@2x.png`). They are not e-mail domains.
 */
const FILE_EXTENSIONS = new Set([
  "bat",
  "bmp",
  "cjs",
  "css",
  "csv",
  "dll",
  "exe",
  "gif",
  "go",
  "html",
  "avif",
  "ico",
  "jpeg",
  "jpg",
  "mp3",
  "mp4",
  "ogg",
  "otf",
  "pdf",
  "png",
  "ttf",
  "wav",
  "webm",
  "woff",
  "woff2",
  "js",
  "json",
  "jsx",
  "lock",
  "log",
  "lua",
  "md",
  "mjs",
  "mts",
  "ps1",
  "py",
  "rs",
  "sh",
  "svg",
  "toml",
  "tmp",
  "ts",
  "tsx",
  "txt",
  "wasm",
  "webp",
  "xml",
  "yaml",
  "yml",
  "zip",
]);

/**
 * Whether a matched e-mail text is a placeholder, a no-reply address or a file name, which is not a private contact.
 *
 * @param {string} value The text as found.
 * @returns {boolean} True when the text may be published.
 */
export function isPlaceholderEmail(value) {
  const at = value.lastIndexOf("@");
  const local = value.slice(0, at).toLowerCase();
  const domain = value.slice(at + 1).toLowerCase();
  const tld = domain.slice(domain.lastIndexOf(".") + 1);
  return (
    EXAMPLE_DOMAIN.test(domain) ||
    FILE_EXTENSIONS.has(tld) ||
    domain.includes("noreply") ||
    local.includes("noreply") ||
    local.includes("no-reply")
  );
}

/** @type {readonly Rule[]} */
export const RULES = [
  {
    id: "owner-path",
    label: "owner-like absolute path (drive, then Users, Github or BattleNet)",
    pattern:
      /(?<![A-Za-z0-9])[A-Za-z]:[\\/]+(?:Users|Github|BattleNet)(?![A-Za-z0-9_])[^\s"'`<>|(),;]*/gi,
  },
  {
    id: "private-ipv4",
    label: "private IPv4 address (10/8, 172.16/12, 192.168/16 or 100.64/10)",
    pattern:
      /(?<![\d.])(?:10\.\d{1,3}|192\.168|172\.(?:1[6-9]|2\d|3[01])|100\.(?:6[4-9]|[7-9]\d|1[01]\d|12[0-7]))\.\d{1,3}\.\d{1,3}(?!\d|\.\d)/g,
  },
  {
    id: "tailnet-host",
    label: "tailnet host name (*.ts.net)",
    pattern: /[A-Za-z0-9-]+\.ts\.net(?![A-Za-z0-9-])/gi,
  },
  {
    id: "linux-home",
    label: "Linux home folder path (/home/<user>/)",
    pattern: /\/home\/[A-Za-z0-9._-]+\//g,
  },
  {
    id: "email",
    label: "e-mail address that is not an example or no-reply address",
    pattern:
      /(?<![A-Za-z0-9._%+-])[A-Za-z0-9._%+-]+@(?:[A-Za-z0-9-]+\.)+[A-Za-z]{2,}(?![A-Za-z0-9-])/g,
    accept: (value) => isPlaceholderEmail(value),
  },
];

/**
 * Writes one structured log record as a JSON line on stderr.
 *
 * @param {"debug" | "info" | "warn" | "error"} level Severity of the record.
 * @param {string} event Stable English event name, for example `privacy.file_unreadable`.
 * @param {Record<string, unknown>} fields Extra fields. Never a matched value.
 * @returns {void}
 */
function log(level, event, fields = {}) {
  process.stderr.write(
    `${JSON.stringify({ time: new Date().toISOString(), level, event, component: "privacy-check", ...fields })}\n`,
  );
}

/**
 * Tells whether a match is one of the allowed fixtures of its file.
 *
 * @param {string} file The tracked file, relative to the repository root, with forward slashes.
 * @param {string} value The matched text.
 * @returns {boolean} True when the exact value is allowed in that file.
 */
export function isAllowedFixture(file, value) {
  return ALLOWED_FIXTURES.some(
    (fixture) => fixture.file === file && fixture.value === value,
  );
}

/**
 * Scans one text and returns its findings. A finding names the rule and the line, never the value.
 *
 * @param {string} file The file name, relative to the repository root, with forward slashes.
 * @param {string} text The file content.
 * @param {readonly Rule[]} [rules] The rules to apply. Defaults to `RULES`.
 * @returns {{ readonly file: string, readonly line: number, readonly rule: string }[]} The findings in line order.
 */
export function scanText(file, text, rules = RULES) {
  /** @type {{ file: string, line: number, rule: string }[]} */
  const findings = [];
  const lines = text.split(/\r?\n/);
  lines.forEach((content, index) => {
    for (const rule of rules) {
      for (const match of content.matchAll(rule.pattern)) {
        const value = match[0];
        if (rule.accept?.(value) || isAllowedFixture(file, value)) {
          continue;
        }
        findings.push({ file, line: index + 1, rule: rule.id });
      }
    }
  });
  return findings;
}

/**
 * Tells whether a buffer is binary: a NUL byte in its first 8 KiB.
 *
 * @param {Buffer} buffer The file content.
 * @returns {boolean} True for a binary file.
 */
export function isBinary(buffer) {
  return buffer.subarray(0, 8192).includes(0);
}

/**
 * Lists the tracked files of the repository, relative to the root, with forward slashes.
 *
 * @param {string} root The repository root.
 * @returns {string[] | undefined} The file list, or undefined when git fails.
 */
export function trackedFiles(root) {
  const result = spawnSync("git", ["ls-files", "-z"], {
    cwd: root,
    encoding: "utf8",
  });
  if (result.status !== 0) {
    log("error", "privacy.git_failed", {
      status: result.status,
      message: String(result.stderr).trim(),
    });
    return undefined;
  }
  return result.stdout.split("\0").filter((file) => file !== "");
}

/**
 * Runs the check over every tracked file and prints the findings.
 *
 * @param {string} root The repository root.
 * @returns {0 | 1 | 2} The exit code.
 */
export function runCheck(root) {
  const files = trackedFiles(root);
  if (files === undefined) {
    return 2;
  }
  let scanned = 0;
  let total = 0;
  const failedFiles = new Set();
  for (const file of files) {
    let buffer;
    try {
      buffer = readFileSync(join(root, file));
    } catch (error) {
      // A tracked file that is missing from the working tree (deleted, not yet restored) cannot be scanned: say so.
      log("warn", "privacy.file_unreadable", {
        file,
        message: error instanceof Error ? error.message : String(error),
      });
      continue;
    }
    if (isBinary(buffer)) {
      continue;
    }
    scanned += 1;
    const findings = scanText(
      file.replace(/\\/g, "/"),
      buffer.toString("utf8"),
    );
    for (const finding of findings) {
      total += 1;
      failedFiles.add(finding.file);
      const label =
        RULES.find((rule) => rule.id === finding.rule)?.label ?? finding.rule;
      process.stdout.write(
        `${finding.file}:${finding.line}: ${label} (value hidden)\n`,
      );
    }
  }
  if (total > 0) {
    process.stdout.write(
      `privacy:check: ${total} finding(s) in ${failedFiles.size} file(s). Fix them or use a placeholder.\n`,
    );
    return 1;
  }
  process.stdout.write(
    `privacy:check: no finding in ${scanned} tracked text file(s).\n`,
  );
  return 0;
}

/**
 * Entry point when the file runs as a script.
 *
 * @returns {void}
 */
function main() {
  process.exitCode = runCheck(process.cwd());
}

if (
  process.argv[1] !== undefined &&
  resolve(process.argv[1]) === fileURLToPath(import.meta.url)
) {
  main();
}
