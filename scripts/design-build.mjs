// Builds the design prototype: the app's real window (ui/) with sample answers (design/bridge.js), into dist/prototype.
// The same files are the online artifact. The window's code is copied, never changed here.
import { cpSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const out = join(root, "dist", "prototype");
const bridge = readFileSync(join(root, "design/bridge.js"), "utf8");
const window_ = readFileSync(join(root, "ui/index.html"), "utf8");
const { version } = JSON.parse(readFileSync(join(root, "app/tauri.conf.json"), "utf8"));

// Every command the window calls needs a sample answer, so a new one cannot be forgotten.
const called = new Set();
for (const file of ["common", "main", "options"]) {
  const code = readFileSync(join(root, `ui/js/${file}.js`), "utf8");
  for (const [, name] of code.matchAll(/invoke\(\s*"([a-z_]+)"/g)) called.add(name);
}
for (const name of ["start_background_sync", "stop_background_sync"]) called.add(name);
const missing = [...called].filter((name) => !new RegExp(`^    ${name}: `, "m").test(bridge));
if (missing.length) throw new Error(`design/bridge.js has no sample answer for: ${missing.join(", ")}`);

const first = '<script src="js/common.js"></script>';
// The body carries data-view too: a view is only a section with the class.
if (!readFileSync(join(root, "ui/js/common.js"), "utf8").includes(`".view[data-view]"`))
  throw new Error("showView in ui/js/common.js must select only the .view sections");
if (!window_.includes(first)) throw new Error("ui/index.html no longer loads js/common.js first");

rmSync(out, { recursive: true, force: true });
cpSync(join(root, "ui"), out, { recursive: true });
rmSync(join(out, "index.html"));
writeFileSync(
  join(out, "window.html"),
  window_.replace(first, `<script src="version.js"></script>\n    <script src="bridge.js"></script>\n    ${first}`),
);
writeFileSync(join(out, "version.js"), `window.AGIO_PREVIEW_VERSION = ${JSON.stringify(version)};\n`);
cpSync(join(root, "design/bridge.js"), join(out, "bridge.js"));
cpSync(join(root, "design/index.html"), join(out, "index.html"));
console.log(JSON.stringify({ level: "info", event: "design.built", version, commands: called.size, out: "dist/prototype" }));
