import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const read = (rel) => readFileSync(join(root, rel), "utf8");

test("set_ruleset sends region, characterKey, and ruleset", () => {
  const main = read("ui/js/main.js");
  assert.match(
    main,
    /invoke\("set_ruleset",\s*\{\s*region:\s*detected\.region,\s*characterKey:\s*detected\.character_key,\s*ruleset:\s*chosenRuleset/,
  );
});

test("options and main use camelCase IPC args and listen for tray options-open", () => {
  const main = read("ui/js/main.js");
  const options = read("ui/js/options.js");
  assert.match(main, /listen\("options-open"/);
  assert.match(main, /invoke\("pick_addon_folder",\s*\{\s*title:/);
  assert.match(options, /invoke\("pick_addon_folder",\s*\{\s*title:/);
  assert.match(main, /invoke\("restore_backup",\s*\{\s*accountId:/);
  assert.match(options, /invoke\("restore_backup",\s*\{\s*accountId[,:]/);
  assert.match(options, /invoke\("activate_license",\s*\{\s*activationKey:/);
  assert.match(options, /HOUSE_REGIONS\s*=\s*\["eu",\s*"us",\s*"kr",\s*"tw"\]/);
  assert.match(options, /HOUSE_FACTIONS\s*=\s*\["alliance",\s*"horde"\]/);
});

test("view transition CSS defines .view-leaving fadeOut animation", () => {
  const css = read("ui/styles.css");
  assert.match(css, /\.view-leaving\s*\{[\s\S]*?animation:\s*fadeOut/);
});

test("unauthorized start_link refusal maps to signin-refused instead of offline", () => {
  const main = read("ui/js/main.js");
  assert.match(main, /unauthorized:\s*"signin-refused"/);
});

test("required update screen takes priority over the first-run welcome screen", () => {
  const main = read("ui/js/main.js");
  const requiredIdx = main.indexOf('runtime.update.status === "required"');
  const firstRunIdx = main.indexOf("if (settings && !settings.setup_done)");
  assert.ok(requiredIdx !== -1 && firstRunIdx !== -1 && requiredIdx < firstRunIdx);
});

test("opening Options never resizes or fullscreens the window", () => {
  const main = read("ui/js/main.js");
  const win = read("app/src/main_window.rs");
  assert.doesNotMatch(main, /setFullscreen/);
  assert.match(win, /\.resizable\(false\)/);
});
