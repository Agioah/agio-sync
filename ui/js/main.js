// Compact main view controller for Agio Sync.
(function () {
  "use strict";

  const { invoke, listen, t, setLanguage, reportError, showMessage, relativeTime, bindTitlebar, showView, segment } =
    window.AgioUI;

  const RULESETS = ["normal", "pvp", "roleplay", "roleplay_pvp", "hardcore"];
  const $ = (id) => document.getElementById(id);

  let settings = null;
  let detected = null;
  let runtime = null;
  let account = null;
  let missingAccounts = [];
  let chosenRuleset = "normal";
  let uiMode = "auto"; // "auto" | "signin-waiting" | "signin-done" | "signin-expired" | "signin-max-devices" | "signin-has-key" | "signin-rate-limited" | "signin-guest-limit" | "signin-refused" | "signin-offline"
  let linkCode = "";
  let linkStarting = false; // a sign in is asking for its code: the sign-in buttons show busy and ignore a second press
  let browserOpened = true; // false when the browser did not open with the code: the button that opens it again is then the main one
  let linkEndsAt = 0; // ms; 0 when the time left is not known
  let countdownTimer = null;
  let pollTimer = null;
  let syncing = false;

  function houseLabel() {
    if (!detected || !detected.region || !detected.faction) return "";
    const ruleset = detected.ruleset ? t("ruleset." + detected.ruleset) : "—";
    return `${t("region." + detected.region)} · ${ruleset} · ${t("faction." + detected.faction)}`;
  }

  function isAddonOutdated(err) {
    return typeof err === "string" && err.includes("addon_version_mismatch");
  }

  function updatePill() {
    const pill = $("conn-pill");
    const err = runtime && runtime.last && !runtime.last.ok ? runtime.last.error : null;
    if (isAddonOutdated(err)) {
      pill.textContent = t("titlebar.addon_outdated");
      pill.className = "pill bad";
      return;
    }
    if (err || uiMode === "signin-offline") {
      pill.textContent = t("titlebar.offline");
      pill.className = "pill bad";
      return;
    }
    pill.className = "pill hidden";
  }

  function hideAllPanels() {
    for (const id of ["update-strip", "panel-ready", "panel-first-run", "panel-signin-waiting", "panel-signin-done", "panel-problem"]) {
      $(id).classList.add("hidden");
    }
    showMessage($("main-message"), "");
  }

  const PROBLEM_ICONS = {
    clock: '<svg aria-hidden="true" width="26" height="26" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="8.5"/><path d="M12 7.5V12l3 2"/></svg>',
    devices: '<svg aria-hidden="true" width="26" height="26" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="2.5" y="4" width="13" height="10" rx="1.5"/><path d="M6 18h6M9 14v4M18.5 9h1a2 2 0 0 1 2 2v5a2 2 0 0 1-2 2H16"/></svg>',
    offline: '<svg aria-hidden="true" width="26" height="26" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M4 4l16 16M8.5 15.5a5 5 0 0 1 6.4-.5M5 12a10 10 0 0 1 4.6-2.6M13.5 9.1A10 10 0 0 1 19 12M12 19h.01"/></svg>',
  };

  // The code in two groups of tiles, easy to compare with the one of the website.
  function renderCode() {
    const box = $("signin-code");
    box.setAttribute("aria-label", linkCode);
    box.replaceChildren(
      ...[...linkCode].map((char) => {
        const cell = document.createElement(char === "-" ? "i" : "b");
        cell.setAttribute("aria-hidden", "true");
        cell.textContent = char === "-" ? "" : char;
        return cell;
      }),
    );
  }

  function renderTimeLeft() {
    const seconds = Math.max(0, Math.round((linkEndsAt - Date.now()) / 1000));
    const time = `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
    $("signin-left").textContent = linkEndsAt ? t("signin.time_left", { time }) : "";
  }

  function showProblem({ icon, title, body, primaryText, onPrimary, secondaryText, onSecondary, showRuleset }) {
    $("panel-problem").classList.remove("hidden");
    $("problem-icon").classList.toggle("hidden", !icon);
    $("problem-icon").innerHTML = icon ? PROBLEM_ICONS[icon] : "";
    $("problem-title").textContent = title;
    $("problem-body").textContent = body;
    const primary = $("btn-problem-primary");
    primary.textContent = primaryText;
    primary.onclick = onPrimary;
    const secondary = $("btn-problem-secondary");
    if (secondaryText && onSecondary) {
      secondary.textContent = secondaryText;
      secondary.onclick = onSecondary;
      secondary.classList.remove("hidden");
    } else {
      secondary.classList.add("hidden");
    }
    const picker = $("problem-ruleset-picker");
    if (showRuleset) {
      picker.classList.remove("hidden");
      segment($("problem-rulesets"), "ruleset", RULESETS, chosenRuleset, (val) => {
        chosenRuleset = val;
        render();
      });
    } else {
      picker.classList.add("hidden");
    }
  }

  function renderAccountLine() {
    const line = $("main-account");
    if (account && account.kind === "account") {
      line.textContent = t("main.account_signed_in");
      return;
    }
    if (account && account.kind === "license") {
      line.textContent = t("main.account_license");
      return;
    }
    const total = (account && account.access && account.access.fetches_limit) || 2;
    const left = account && account.access ? account.access.fetches_left : 2;
    const text = document.createElement("span");
    text.textContent = t("main.account_guest", { total, left });
    const sep = document.createElement("span");
    sep.className = "dot-sep";
    sep.textContent = "·";
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "link";
    btn.textContent = linkStarting ? t("signin.starting") : t("main.sign_in");
    btn.disabled = linkStarting;
    btn.addEventListener("click", startLink);
    line.replaceChildren(text, sep, btn);
  }

  function renderReady() {
    if (runtime && runtime.update && runtime.update.status === "available") {
      $("update-strip").classList.remove("hidden");
      $("update-strip-text").textContent = t("main.update_available", { version: runtime.update.version });
      $("btn-update-install").textContent = runtime.update.installing
        ? t("main.update_installing")
        : t("main.update_install");
      $("btn-update-install").disabled = !!runtime.update.installing;
    }
    $("panel-ready").classList.remove("hidden");
    $("main-house").textContent = houseLabel();
    const lastUnix = runtime && runtime.last_sync_unix;
    $("main-age").textContent = lastUnix ? t("main.age_value", { when: relativeTime(lastUnix) }) : t("main.age_none");
    const nextIso = runtime && runtime.next_sync_utc;
    const nextUnix = nextIso ? Math.floor(Date.parse(nextIso) / 1000) : null;
    $("main-next").textContent = nextUnix ? t("main.next_update", { when: relativeTime(nextUnix) }) : "";
    $("btn-sync").textContent = syncing ? t("main.updating") : t("main.update_now");
    $("btn-sync").disabled = syncing;
    renderAccountLine();
  }

  function render() {
    hideAllPanels();
    updatePill();

    if (uiMode === "signin-waiting") {
      renderCode();
      renderTimeLeft();
      $("panel-signin-waiting").classList.remove("hidden");
      $("btn-signin-reopen").classList.toggle("primary", !browserOpened);
      return;
    }
    if (uiMode === "signin-done") {
      $("panel-signin-done").classList.remove("hidden");
      return;
    }
    if (uiMode === "signin-expired") {
      showProblem({
        icon: "clock",
        title: t("signin.expired_title"),
        body: t("signin.expired_body"),
        primaryText: t("signin.retry"),
        onPrimary: startLink,
        secondaryText: t("signin.cancel"),
        onSecondary: () => {
          uiMode = "auto";
          render();
        },
      });
      return;
    }
    if (uiMode === "signin-max-devices") {
      showProblem({
        icon: "devices",
        title: t("signin.max_devices_title"),
        body: t("signin.max_devices_body"),
        primaryText: t("signin.manage_pcs"),
        onPrimary: () => {
          invoke("open_account_page").catch((err) => reportError("open_account_page", err));
        },
        secondaryText: t("titlebar.back"),
        onSecondary: () => {
          uiMode = "auto";
          render();
        },
      });
      return;
    }
    if (uiMode === "signin-has-key") {
      showProblem({
        icon: "devices",
        title: t("signin.has_key_title"),
        body: t("signin.has_key_body"),
        primaryText: t("titlebar.back"),
        onPrimary: () => {
          uiMode = "auto";
          render();
        },
      });
      return;
    }
    if (uiMode === "signin-rate-limited") {
      showProblem({
        icon: "clock",
        title: t("signin.rate_limited_title"),
        body: t("signin.rate_limited_body"),
        primaryText: t("signin.retry"),
        onPrimary: startLink,
        secondaryText: t("signin.cancel"),
        onSecondary: () => {
          uiMode = "auto";
          render();
        },
      });
      return;
    }
    if (uiMode === "signin-guest-limit" || uiMode === "signin-refused") {
      const limited = uiMode === "signin-guest-limit";
      showProblem({
        icon: limited ? "clock" : "devices",
        title: t(limited ? "signin.guest_limit_title" : "signin.refused_title"),
        body: t(limited ? "signin.guest_limit_body" : "signin.refused_body"),
        primaryText: t("titlebar.back"),
        onPrimary: () => {
          uiMode = "auto";
          render();
        },
      });
      return;
    }
    if (uiMode === "signin-offline") {
      showProblem({
        icon: "offline",
        title: t("signin.offline_title"),
        body: t("signin.offline_body"),
        primaryText: t("signin.retry"),
        onPrimary: startLink,
        secondaryText: t("signin.cancel"),
        onSecondary: () => {
          uiMode = "auto";
          render();
        },
      });
      return;
    }
    if (uiMode === "signin-service-error") {
      showProblem({
        icon: "clock",
        title: t("signin.service_error_title"),
        body: t("signin.service_error_body"),
        primaryText: t("signin.retry"),
        onPrimary: startLink,
        secondaryText: t("signin.cancel"),
        onSecondary: () => {
          uiMode = "auto";
          render();
        },
      });
      return;
    }

    if (runtime && runtime.update && runtime.update.status === "required") {
      showProblem({
        title: t("problem.blocked_title"),
        body: t("problem.blocked_body", { version: runtime.update.version }),
        primaryText: runtime.update.installing ? t("main.update_installing") : t("main.update_install"),
        onPrimary: handleInstallUpdate,
      });
      return;
    }

    if (settings && !settings.setup_done) {
      $("panel-first-run").classList.remove("hidden");
      const signIn = $("btn-fr-signin");
      signIn.disabled = linkStarting;
      signIn.textContent = linkStarting ? t("signin.starting") : t("signin.button");
      const sw = $("sw-fr-share");
      const on = !!settings.share_price_updates;
      sw.classList.toggle("on", on);
      sw.setAttribute("aria-checked", String(on));
      return;
    }

    if (missingAccounts.length > 0) {
      showProblem({
        title: t("problem.restore_title"),
        body: t("problem.restore_body"),
        primaryText: t("problem.restore_action"),
        onPrimary: handleQuickRestore,
      });
      return;
    }

    if (detected && !detected.addon_dir) {
      showProblem({
        title: t("problem.missing_title"),
        body: t("problem.missing_body"),
        primaryText: t("problem.choose_folder"),
        onPrimary: handlePickFolder,
      });
      return;
    }

    if (detected && detected.state === "needs-ruleset" && !(settings && Array.isArray(settings.realms) && settings.realms.length > 0)) {
      showProblem({
        title: t("problem.ruleset_title"),
        body: t("problem.ruleset_body"),
        primaryText: t("problem.save_ruleset"),
        showRuleset: true,
        onPrimary: async () => {
          try {
            await invoke("set_ruleset", {
              region: detected.region,
              characterKey: detected.character_key,
              ruleset: chosenRuleset,
            });
            await refresh();
          } catch (err) {
            reportError("set_ruleset", err);
            showMessage($("main-message"), String(err), "error");
          }
        },
      });
      return;
    }

    const lastErr = runtime && runtime.last && !runtime.last.ok ? runtime.last.error : null;
    if (lastErr) {
      const outdated = isAddonOutdated(lastErr);
      showProblem({
        title: t(outdated ? "problem.addon_title" : "problem.failed_title"),
        body: t(outdated ? "problem.addon_body" : "problem.failed_body"),
        primaryText: t("signin.retry"),
        onPrimary: handleSyncNow,
      });
      return;
    }

    renderReady();
  }

  async function refresh() {
    const [s, d, r, a, m] = await Promise.all([
      invoke("load_settings"),
      invoke("detect_state"),
      invoke("get_runtime_status"),
      invoke("get_account_status"),
      invoke("get_missing_data_accounts"),
    ]);
    settings = s;
    detected = d;
    runtime = r;
    account = a;
    missingAccounts = m || [];
    if (uiMode === "auto" && account && account.link_state) {
      // A waiting sign in is shown only with its code: the page must show the same one.
      if (account.link_state === "waiting" && account.link_code) {
        uiMode = "signin-waiting";
        linkCode = account.link_code;
      } else if (account.link_state === "expired") {
        uiMode = "signin-expired";
      } else if (account.link_state === "max_devices") {
        uiMode = "signin-max-devices";
      } else if (account.link_state === "offline") {
        uiMode = "signin-offline";
      } else if (account.link_state === "service_error") {
        uiMode = "signin-service-error";
      }
    }
    render();
  }

  async function handleSyncNow() {
    if (syncing) return;
    syncing = true;
    render();
    try {
      await invoke("sync_now");
      await refresh();
    } catch (err) {
      reportError("sync_now", err);
      showMessage($("main-message"), t("problem.failed_body"), "error");
    } finally {
      syncing = false;
      render();
    }
  }

  async function handleInstallUpdate() {
    try {
      await invoke("install_update");
      await refresh();
    } catch (err) {
      reportError("install_update", err);
    }
  }

  async function handlePickFolder() {
    try {
      const res = await invoke("pick_addon_folder", {
        title: t("problem.choose_folder"),
      });
      if (res && res.status === "chosen" && res.path) {
        const next = { ...settings, output_dir: res.path };
        await invoke("save_settings", { settings: next });
        settings = next;
        await refresh();
      }
    } catch (err) {
      reportError("pick_addon_folder", err);
      showMessage($("main-message"), String(err), "error");
    }
  }

  async function handleQuickRestore() {
    try {
      const running = await invoke("wow_running");
      if (running) {
        showMessage($("main-message"), t("problem.wow_running"), "info");
        return;
      }
      const list = await invoke("list_backups");
      const first = list && list[0] && list[0].entries && list[0].entries[0];
      if (!first) return;
      await invoke("restore_backup", { accountId: list[0].account_id, file: first.file });
      await refresh();
    } catch (err) {
      reportError("restore_backup", err);
    }
  }

  function stopPolling() {
    if (pollTimer) {
      clearInterval(pollTimer);
      pollTimer = null;
    }
    if (countdownTimer) {
      clearInterval(countdownTimer);
      countdownTimer = null;
    }
    linkEndsAt = 0;
  }

  // The window's refusals of a start, each with its own screen. `update_required` is answered by the update screen.
  const REFUSAL_MODES = {
    max_devices_reached: "signin-max-devices",
    has_key: "signin-has-key",
    rate_limited: "signin-rate-limited",
    guest_limit: "signin-guest-limit",
    refused: "signin-refused",
    unauthorized: "signin-refused",
    service_error: "signin-service-error",
  };

  // Every sign-in button starts here: the PC registers as a guest when it has no token, asks for a code and waits for
  // it. A second press while one is starting does nothing.
  async function startLink() {
    if (linkStarting) return;
    linkStarting = true;
    stopPolling();
    render();
    try {
      const res = await invoke("start_link");
      if (res.error) {
        uiMode = res.error === "update_required" ? "auto" : REFUSAL_MODES[res.error] || "signin-offline";
        return;
      }
      linkCode = res.code;
      browserOpened = res.browser_opened !== false;
      uiMode = "signin-waiting";
      linkEndsAt = res.expires_in ? Date.now() + res.expires_in * 1000 : 0;
      countdownTimer = setInterval(renderTimeLeft, 1000);
      pollTimer = setInterval(async () => {
        try {
          const status = await invoke("poll_link_status");
          if (status.state === "linked") {
            stopPolling();
            if (settings && !settings.setup_done) {
              await invoke("set_setup_done");
            }
            uiMode = "signin-done";
            await refresh();
          } else if (status.state === "expired") {
            stopPolling();
            uiMode = "signin-expired";
            render();
          } else if (status.state === "max_devices_reached") {
            stopPolling();
            uiMode = "signin-max-devices";
            render();
          } else if (status.state === "offline") {
            // The Rust side could not reach the Vault for its polls: the same screen as a failed start.
            stopPolling();
            uiMode = "signin-offline";
            render();
          } else if (status.state === "service_error") {
            stopPolling();
            uiMode = "signin-service-error";
            render();
          } else if (status.state === "idle") {
            // The sign in ended on the Rust side without a result here: this PC was removed on the account page.
            stopPolling();
            uiMode = "auto";
            await refresh();
          }
        } catch (err) {
          stopPolling();
          reportError("poll_link_status", err);
        }
      }, (res.poll_seconds || 3) * 1000);
    } catch (err) {
      if (err === "busy") return;
      reportError("start_link", err);
      uiMode = "signin-offline";
    } finally {
      linkStarting = false;
      render();
      if (uiMode === "auto") await refresh();
    }
  }

  async function cancelLink() {
    stopPolling();
    try {
      await invoke("cancel_link");
    } catch (err) {
      reportError("cancel_link", err);
    }
    uiMode = "auto";
    render();
  }

  function bindEvents() {
    $("btn-sync").addEventListener("click", handleSyncNow);
    $("btn-update-install").addEventListener("click", handleInstallUpdate);
    $("btn-fr-signin").addEventListener("click", startLink);
    $("btn-fr-guest").addEventListener("click", async () => {
      try {
        await invoke("register_guest");
        await invoke("set_setup_done");
        await refresh();
      } catch (err) {
        reportError("register_guest", err);
      }
    });
    $("sw-fr-share").addEventListener("click", async () => {
      const next = !settings.share_price_updates;
      settings.share_price_updates = next;
      await invoke("set_price_sharing", { enabled: next }).catch((err) => reportError("set_price_sharing", err));
      render();
    });
    $("btn-signin-cancel-wait").addEventListener("click", cancelLink);
    // The browser did not open with the code: it opens again with the same code, and no new code is asked for.
    $("btn-signin-reopen").addEventListener("click", async () => {
      try {
        await invoke("reopen_link_browser");
        browserOpened = true;
        render();
      } catch (err) {
        reportError("reopen_link_browser", err);
      }
    });
    $("btn-signin-done").addEventListener("click", () => {
      uiMode = "auto";
      render();
    });
  }

  function openOptions({ animate = true, tab = null } = {}) {
    showView("options", { animate });
    if (window.AgioOptions) return window.AgioOptions.open(tab);
  }

  async function closeOptions() {
    showView("main");
    await refresh();
  }

  async function start() {
    bindTitlebar({
      onOptions: () => openOptions(),
      onBack: () => closeOptions(),
    });
    document.addEventListener("keydown", (event) => {
      if (event.key === "Escape" && document.body.dataset.view === "options") {
        closeOptions();
      }
    });
    bindEvents();

    const lang = await invoke("get_language");
    await setLanguage(lang.code, lang.tag);
    await refresh();

    if (window.AGIO_INITIAL_VIEW && window.AGIO_INITIAL_VIEW.view === "options") {
      await openOptions({ animate: false, tab: window.AGIO_INITIAL_VIEW.tab || "general" });
    } else if (window.AGIO_INITIAL_VIEW && window.AGIO_INITIAL_VIEW.mode) {
      uiMode = window.AGIO_INITIAL_VIEW.mode;
      render();
    }

    listen("options-open", ({ payload }) => openOptions({ tab: payload && payload.tab }));
    listen("language-changed", async ({ payload }) => {
      await setLanguage(payload.code, payload.tag);
      render();
    });
    listen("update-changed", () => refresh());
    // This PC was unlinked or removed on the Vault while the window was open: the account line reads the new state.
    listen("link-changed", () => refresh());
  }

  window.AgioMain = {
    openSignIn: () => {
      showView("main");
      startLink();
    },
    refresh,
  };

  start().catch((err) => reportError("main.start", err));
})();
