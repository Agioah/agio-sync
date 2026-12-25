// Stands in for the app's Rust side, so the real window (ui/) runs in a browser with sample data. Prototype only: the
// app never loads this file. Every answer has the shape of the command of the same name in app/src/commands.rs.
(function () {
  "use strict";

  const now = () => Math.floor(Date.now() / 1000);
  const iso = (seconds) => new Date(seconds * 1000).toISOString();
  const params = new URLSearchParams(location.hash.slice(1).replaceAll("_", "&").replaceAll(".", "="));
  const state = params.get("state") || "ready";
  const language = params.get("lang") === "en" ? "en" : "es";
  const listeners = {};
  // The first run: the four steps, and the first sync of the last one.
  const firstRun = state === "wizard" || state === "wizard-addon";
  // The error texts of sync_now, as the Rust side returns them (app/src/background.rs, core/src/api.rs, core/src/manifest.rs).
  const connectionError = "HTTP transport error: sample";
  const addonError =
    "addon_version_mismatch:update_addon:installed=sample:required_format=2:supported_max=1";
  // The error of the last sync in this state, or null: a connection failure, or an addon that is out of date.
  const addonStates = ["wizard-addon", "failed-addon"];
  const syncError =
    state === "failed" ? connectionError : addonStates.includes(state) ? addonError : null;

  const settings = {
    version: 1,
    output_dir: "",
    language,
    auto_sync: true,
    detect_from_game: state !== "manual",
    manual_selection:
      state === "manual"
        ? { region: "eu", ruleset: "pvp", faction: "horde" }
        : null,
    remembered_rulesets: {},
    start_with_windows: true,
    start_minimized: false,
    always_minimize_to_tray: true,
    close_behavior: "minimize_to_tray",
    notify_still_in_tray: true,
    still_in_tray_shown: false,
    setup_done: !firstRun,
    notify_new_prices: true,
    notify_sync_problems: true,
    notify_history: true,
    notify_backup: true,
    share_price_updates: true,
    share_notice_seen: state !== "share",
  };

  const folder = "D:\\Games\\World of Warcraft\\_forever_\\Interface\\AddOns\\Agio";
  const addon = {
    addon_dir: state === "missing" ? null : folder,
    addon_source: state === "missing" ? "none" : "detected",
    chosen_invalid: false,
    detected_addon_dir: state === "missing" ? null : folder,
  };
  const nobody = { character_name: null, character_key: null };
  const hero = { character_name: "Sample", character_key: "Sample@synthetic" };
  const detection = {
    missing: {
      state: "missing",
      region: null,
      ruleset: null,
      faction: null,
      ...nobody,
      reason: "no_addon_folder",
    },
    ruleset: {
      state: "needs-ruleset",
      region: "us",
      ruleset: null,
      faction: "horde",
      ...hero,
      reason: null,
    },
    manual: {
      state: "manual",
      region: "eu",
      ruleset: "pvp",
      faction: "horde",
      ...nobody,
      reason: null,
    },
    ready: {
      state: "detected",
      region: "us",
      ruleset: "normal",
      faction: "alliance",
      ...hero,
      reason: null,
    },
  };
  let detected = { ...(detection[state] || detection.ready), ...addon };

  const start = now();
  const guest = state === "guest";
  const runtime = {
    running: true,
    interval_minutes: 30,
    last: firstRun
      ? null
      : {
          at_utc: iso(start - 12 * 60),
          ok: syncError === null,
          synced: 3,
          not_modified: 5,
          error: syncError,
          ...(state === "blocked" ? { update_required: "0.13.0" } : {}),
        },
    next_sync_utc: iso(start + 18 * 60),
    last_sync_unix: firstRun ? 0 : start - 12 * 60,
    item_count: firstRun ? 0 : 7279,
    update: {
      status:
        state === "update"
          ? "available"
          : state === "blocked"
            ? "required"
            : "none",
      version: state === "update" || state === "blocked" ? "0.13.0" : null,
      installing: false,
      install_failed: false,
    },
    guest: guest
      ? {
          fetches_left: 1,
          fetches_total: 2,
          next_update_utc: iso(start + 6 * 3600),
        }
      : null,
  };

  const backups = [0, 1, 2, 4, 5, 7, 9].map((days, index) => ({
    file: "Agio-sample-" + index + ".lua",
    utc_day: Math.floor(start / 86400) - days,
    created_unix: start - days * 86400 - 3600,
    size: (412 - index * 9) * 1024,
  }));

  const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const emit = (event, payload) =>
    (listeners[event] || []).forEach((handler) => handler({ payload }));

  const commands = {
    load_settings: () => ({ ...settings }),
    save_settings: ({ settings: next }) => {
      const changed = next.language !== settings.language;
      Object.assign(settings, next);
      if (changed) emit("language-changed", settings.language);
    },
    detect_state: () => ({ ...detected }),
    set_ruleset: ({ ruleset }) => {
      detected = { ...detected, state: "detected", ruleset };
    },
    set_manual_selection: (selection) => {
      detected = { ...detected, ...nobody, ...selection, state: "manual" };
    },
    set_setup_done: () => {
      settings.setup_done = true;
      settings.share_notice_seen = true;
    },
    set_price_sharing: ({ enabled }) => {
      settings.share_price_updates = enabled;
      settings.share_notice_seen = true;
    },
    sync_now: async () => {
      await wait(1400);
      const ok = syncError === null;
      const error = syncError;
      runtime.last = {
        at_utc: iso(now()),
        ok,
        synced: 3,
        not_modified: 5,
        error,
      };
      if (ok) {
        runtime.last_sync_unix = now();
        runtime.item_count = 7279;
      }
      runtime.next_sync_utc = iso(now() + 1800);
      return { ok, error, already_running: false };
    },
    get_app_info: () => ({ name: "Agio Sync", version: window.AGIO_PREVIEW_VERSION }),
    install_update: async () => {
      runtime.update.installing = true;
      emit("update-changed");
      await wait(1800);
      runtime.update.installing = false;
      runtime.update.install_failed = true;
      emit("update-changed");
    },
    get_runtime_status: () => structuredClone(runtime),
    start_background_sync: () => {
      runtime.running = true;
    },
    stop_background_sync: () => {
      runtime.running = false;
    },
    get_activation_status: () => ({
      activated: !firstRun,
      machine_id: "synthetic",
      device_id: firstRun ? null : "synthetic",
      guest,
    }),
    register_guest: () => ({
      activated: true,
      machine_id: "synthetic",
      device_id: "synthetic",
      guest: true,
    }),
    activate_license: () => ({
      activated: true,
      machine_id: "synthetic",
      device_id: "synthetic",
      guest: false,
    }),
    get_price_download: () => ({
      range: "30D",
      items: "own",
      neutral: true,
      other: false,
      accounts: 1,
    }),
    get_missing_data_accounts: () => (state === "restore" ? ["sample"] : []),
    wow_running: () => false,
    list_backups: () => [
      { account_id: "sample", account_name: "SAMPLE", entries: backups },
    ],
    restore_backup: () => ({ ok: true, message: "OK" }),
    open_backups_folder: () => null,
    pick_addon_folder: () => ({ status: "chosen", path: folder }),
    report_ui_error: ({ context, message }) =>
      console.error("[prototype]", context, message),
  };

  window.__TAURI__ = {
    core: {
      invoke: async (name, args) => {
        if (!commands[name]) throw new Error("no sample answer for " + name);
        return commands[name](args || {});
      },
    },
    event: {
      listen: async (event, handler) => {
        (listeners[event] ||= []).push(handler);
        return () => {};
      },
    },
    window: {
      getCurrentWindow: () => ({ minimize: async () => {}, close: async () => {} }),
    },
  };
  window.AGIO_CHANNEL = "prod";
  if (state.startsWith("options-")) {
    window.AGIO_INITIAL_VIEW = { view: "options", tab: state.slice(8) };
  }
})();
