// Stands in for the app's Rust side, so the real window (ui/) runs in a browser with sample data. Prototype only: the
// app never loads this file. Every answer has the shape of the command of the same name in app/src/commands.rs.
(function () {
  "use strict";

  const now = () => Math.floor(Date.now() / 1000);
  const iso = (seconds) => new Date(seconds * 1000).toISOString();
  const params = new URLSearchParams(location.hash.slice(1).replaceAll("_", "&").replaceAll(".", "="));
  const state = params.get("state") || "ready";
  const language = params.get("lang") || "es";
  // The languages of the app. The prototype mirrors the list of `i18n::LANGUAGES` in app/src/i18n.rs.
  const CHOICES = [
    { code: "es", tag: "es", name: "Español" },
    { code: "en", tag: "en", name: "English" },
    { code: "de", tag: "de", name: "Deutsch" },
    { code: "fr", tag: "fr", name: "Français" },
    { code: "it", tag: "it", name: "Italiano" },
    { code: "pt", tag: "pt", name: "Português" },
    { code: "ru", tag: "ru", name: "Русский" },
    { code: "ko", tag: "ko", name: "한국어" },
    { code: "zh-cn", tag: "zh-CN", name: "简体中文" },
    { code: "zh-tw", tag: "zh-TW", name: "繁體中文" },
  ];
  // What the window shows for a stored choice: `auto` is the prototype's own language here.
  const languageOut = () => {
    const code = settings.language === "auto" ? language : settings.language;
    const choice = CHOICES.find((c) => c.code === code) || CHOICES[1];
    return { setting: settings.language, code: choice.code, tag: choice.tag, choices: CHOICES };
  };
  const listeners = {};
  const firstRun = state === "first-run";

  const connectionError = "HTTP transport error: sample";
  const addonError =
    "addon_version_mismatch:update_addon:installed=sample:required_format=2:supported_max=1";
  const syncError =
    state === "failed" ? connectionError : state === "failed-addon" ? addonError : null;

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
    realms:
      state === "manual"
        ? [{ region: "eu", ruleset: "pvp", faction: "horde", primary: true }]
        : [
            { region: "eu", ruleset: "normal", faction: "alliance", primary: true },
            { region: "us", ruleset: "pvp", faction: "horde", primary: false },
          ],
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
    share_notice_seen: true,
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
  const guest = ["guest", "first-run"].includes(state) || (state.startsWith("signin-") && state !== "signin-done");
  const accountState = {
    kind: guest ? "guest" : "account",
    access: guest
      ? {
          fetches_limit: 2,
          fetches_left: 1,
          last_fetch_at: iso(start - 2 * 3600),
          next_fetch_at: iso(start + 6 * 3600),
          period_seconds: 86400,
        }
      : {
          fetches_limit: 2,
          fetches_left: 1,
          last_fetch_at: iso(start - 12 * 60),
          next_fetch_at: iso(start + 18 * 60),
          period_seconds: 3600,
        },
    link_state:
      state === "signin-waiting"
        ? "waiting"
        : state === "signin-expired"
          ? "expired"
          : state === "signin-max-devices"
            ? "max_devices"
            : state === "signin-offline"
              ? "offline"
              : state === "signin-service-error"
                ? "service_error"
                : null,
    link_code: state === "signin-waiting" ? "ABCD-2345" : null,
  };

  const runtime = {
    running: true,
    interval_minutes: guest ? 720 : 30,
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
    next_sync_utc: iso(start + (guest ? 6 * 3600 : 18 * 60)),
    last_sync_unix: firstRun ? 0 : start - 12 * 60,
    item_count: firstRun ? 0 : 7279,
    realm_statuses: [
      { region: "eu", ruleset: "normal", status: "ok", error: null },
      { region: "us", ruleset: "pvp", status: "ok", error: null },
    ],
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

  const backups = [0, 1, 2, 4].map((days, index) => ({
    file: "Agio-sample-" + index + ".lua",
    utc_day: Math.floor(start / 86400) - days,
    created_unix: start - days * 86400 - 3600,
    size: (412 - index * 9) * 1024,
  }));

  let polls = 0;

  const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const emit = (event, payload) =>
    (listeners[event] || []).forEach((handler) => handler({ payload }));

  const commands = {
    load_settings: () => structuredClone(settings),
    get_language: () => languageOut(),
    save_settings: ({ settings: next }) => {
      const before = languageOut().code;
      Object.assign(settings, structuredClone(next));
      if (languageOut().code !== before) emit("language-changed", languageOut());
    },
    save_realms: ({ realms }) => {
      settings.realms = structuredClone(realms);
      return structuredClone(settings);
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
      await wait(900);
      const ok = syncError === null;
      runtime.last = {
        at_utc: iso(now()),
        ok,
        synced: 3,
        not_modified: 5,
        error: syncError,
      };
      if (ok) {
        runtime.last_sync_unix = now();
        runtime.item_count = 7279;
      }
      runtime.next_sync_utc = iso(now() + 1800);
      return { ok, error: syncError, already_running: false };
    },
    get_app_info: () => ({ name: "Agio Sync", version: window.AGIO_PREVIEW_VERSION }),
    install_update: async () => {
      runtime.update.installing = true;
      emit("update-changed");
      await wait(1200);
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
    register_guest: () => {
      accountState.kind = "guest";
      return {
        activated: true,
        machine_id: "synthetic",
        device_id: "synthetic",
        guest: true,
      };
    },
    activate_license: () => {
      accountState.kind = "license";
      return {
        activated: true,
        machine_id: "synthetic",
        device_id: "synthetic",
        guest: false,
      };
    },
    get_account_status: () => structuredClone(accountState),
    // The refusals of a start have their own screens: this PC has a key, the Vault asks to wait a minute, the PC or its
    // address reached the guest limit, or the Vault refused the PC. The browser does not open in "signin-browser-failed".
    start_link: () => {
      polls = 0;
      const refusals = {
        "signin-has-key": "has_key",
        "signin-rate-limited": "rate_limited",
        "signin-guest-limit": "guest_limit",
        "signin-refused": "refused",
        "signin-service-error": "service_error",
      };
      if (refusals[state]) {
        return { code: null, expires_in: null, poll_seconds: null, error: refusals[state], browser_opened: false };
      }
      return {
        code: "ABCD-2345",
        expires_in: 600,
        poll_seconds: 3,
        error: null,
        browser_opened: state !== "signin-browser-failed",
      };
    },
    // Opens the browser again with the code that is waiting, without asking for a new one.
    reopen_link_browser: () => null,
    // The third answer says that the browser confirmed, so the whole flow can be walked with sample data.
    poll_link_status: () => {
      polls += 1;
      if (polls < 3) return { state: "pending" };
      accountState.kind = "account";
      accountState.link_state = null;
      runtime.next_sync_utc = iso(now() + 18 * 60);
      return { state: "linked" };
    },
    cancel_link: () => null,
    unlink_account: () => {
      accountState.kind = "guest";
      return null;
    },
    open_account_page: () => null,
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
  if (state === "options") {
    window.AGIO_INITIAL_VIEW = { view: "options" };
  } else if (["signin-done", "signin-has-key", "signin-rate-limited", "signin-guest-limit", "signin-refused", "signin-service-error"].includes(state)) {
    window.AGIO_INITIAL_VIEW = { view: "main", mode: state };
  }
})();
