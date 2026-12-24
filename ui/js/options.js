// Options view (inside the main window): four tabs (General, Auction house, Notifications, Backups). Save applies the
// changes of the first three tabs; Cancel and the back arrow discard them. Backups acts at once, as the design says.
// window.AgioOptions is the only entry point: bind() once at start, open(tab) to show the view, close() to leave it.
(function () {
  "use strict";

  const AgioUI = window.AgioUI;
  const t = AgioUI.t;

  const REGIONS = ["us", "eu", "kr", "tw"];
  const RULESETS = ["normal", "pvp", "roleplay", "roleplay_pvp", "hardcore"];
  /** Player-facing factions. Neutral stays accepted internally (the server keeps a neutral house) but is not offered. */
  const FACTIONS = ["alliance", "horde"];
  const LANGUAGES = ["es", "en"];
  const TABS = ["general", "window", "auction", "notifications", "backups"];
  /** Switches of the General and Notifications tabs: element id -> settings key. */
  const SWITCHES = {
    "sw-start-with-windows": "start_with_windows",
    "sw-start-minimized": "start_minimized",
    "sw-always-minimize": "always_minimize_to_tray",
    "sw-detect": "detect_from_game",
    "sw-notify-still-in-tray": "notify_still_in_tray",
    "sw-notify-new-prices": "notify_new_prices",
    "sw-notify-sync-problems": "notify_sync_problems",
    "sw-notify-history": "notify_history",
    "sw-notify-backup": "notify_backup",
    "sw-share-prices": "share_price_updates",
  };

  const el = (id) => document.getElementById(id);
  /** Backup copies listed at most; the folder button opens them all. Keeps the tab inside the window without scrolling. */
  const BACKUP_ROWS_SHOWN = 6;

  /** The settings as the page edits them. Saved back over a fresh read of the file (see save). */
  let draft = null;
  /** The addon folder as saved on disk, to tell a folder picked now apart from the saved choice. */
  let savedFolder = "";
  let detected = null;
  /** The download choice the addon wrote (read only here), or null when it could not be read. */
  let priceDownload = null;
  /** Ruleset picked for the detected character, not saved yet. */
  let pendingRuleset = null;
  /** Manual house for the detect-off case. */
  let manual = { region: "us", ruleset: "normal", faction: "alliance" };
  let activeTab = "general";
  let saving = false;

  function setSwitch(button, on) {
    button.className = "switch" + (on ? " on" : "");
    button.setAttribute("aria-checked", String(on));
  }

  /**
   * The download choice the addon wrote, as one read-only line. The player changes it in Agio, in the game. The
   * disclaimer shows when every item's history is asked for.
   */
  function renderDownloadChoice() {
    const line = el("download-choice");
    const disclaimer = el("history-disclaimer");
    if (!priceDownload) {
      line.textContent = t("general.download_unavailable");
      disclaimer.classList.add("hidden");
      return;
    }
    const houses = [];
    if (priceDownload.neutral) houses.push(t("general.download_house_neutral"));
    if (priceDownload.other) houses.push(t("general.download_house_other"));
    line.textContent = t("general.download_line", {
      range:
        priceDownload.range === "none"
          ? t("general.download_range_none")
          : priceDownload.range,
      items: t(
        priceDownload.items === "all"
          ? "general.download_items_all"
          : "general.download_items_own",
      ),
      houses: houses.length
        ? houses.join(", ")
        : t("general.download_houses_none"),
    });
    if (priceDownload.accounts === 0) {
      line.textContent += " " + t("general.download_defaults");
    }
    disclaimer.classList.toggle("hidden", priceDownload.items !== "all");
  }

  function renderGeneral() {
    setSwitch(el("sw-start-with-windows"), draft.start_with_windows);
    setSwitch(el("sw-start-minimized"), draft.start_minimized);
    setSwitch(el("sw-always-minimize"), draft.always_minimize_to_tray);
    // A PC with no key sends no scans: the switch shows off and cannot be changed. The saved choice stays as it is, so
    // the player finds it again when a key is activated.
    const noKey = document.body.dataset.noKey === "true";
    const share = el("sw-share-prices");
    share.disabled = noKey;
    setSwitch(share, !noKey && draft.share_price_updates);
    renderDownloadChoice();
    AgioUI.segment(
      el("language"),
      "language",
      LANGUAGES,
      draft.language,
      (value) => {
        draft.language = value;
        renderAll();
      },
    );
    renderFolder();
    const closeToTray = draft.close_behavior !== "quit";
    el("close-hint").textContent = t(
      closeToTray ? "general.close_hint_tray" : "general.close_hint_quit",
    );
    AgioUI.segment(
      el("close-behavior"),
      closeLabelKeys(),
      ["quit", "minimize_to_tray"],
      closeToTray ? "minimize_to_tray" : "quit",
      (value) => {
        draft.close_behavior = value;
        renderGeneral();
      },
    );
  }

  /** The Agio folder in use and where it comes from. Detection wins; the chosen folder is the fallback. */
  /**
   * Shows the folder the app is using. The page's draft decides what Save will do: no draft folder means automatic
   * detection; a folder picked now (not saved yet) is shown as chosen; the saved choice is shown as the backend
   * resolved it, including the warning when it is no longer valid.
   */
  function renderFolder() {
    const pending = draft.output_dir || "";
    let dir = "";
    let source = "";
    let invalid = false;
    if (!pending) {
      dir =
        detected && detected.detected_addon_dir
          ? detected.detected_addon_dir
          : "";
      source = dir ? "detected" : "";
    } else if (pending !== savedFolder) {
      dir = pending;
      source = "chosen";
    } else {
      dir = detected && detected.addon_dir ? detected.addon_dir : "";
      source = detected && detected.addon_source ? detected.addon_source : "";
      invalid = Boolean(detected && detected.chosen_invalid);
    }
    el("folder-path").textContent = dir || t("general.folder_none");
    el("folder-source").textContent = source
      ? t("general.folder_" + source)
      : "";
    const warning = el("folder-warning");
    warning.textContent = invalid
      ? t(
          dir
            ? "general.folder_chosen_invalid"
            : "general.folder_chosen_invalid_none",
        )
      : "";
    warning.classList.toggle("hidden", !invalid);
  }

  async function changeFolder() {
    try {
      const result = await AgioUI.invoke("pick_addon_folder", {
        title: t("general.folder_picker_title"),
      });
      if (result.status === "chosen") {
        draft.output_dir = result.path;
        AgioUI.showMessage(el("footer-message"), "");
      } else if (result.status === "invalid") {
        AgioUI.showMessage(
          el("footer-message"),
          t("general.folder_invalid"),
          "error",
        );
      }
    } catch (error) {
      AgioUI.reportError("changeFolder", error);
      AgioUI.showMessage(el("footer-message"), t("error.generic"), "error");
    }
    renderAll();
  }

  /** Back to automatic detection: the chosen folder is cleared when the page is saved. */
  function detectFolderAgain() {
    draft.output_dir = "";
    AgioUI.showMessage(el("footer-message"), "");
    renderAll();
  }

  /** The labels of the close choice: `general.close_quit` and `general.close_tray`. */
  function closeLabelKeys() {
    return {
      quit: "general.close_quit",
      minimize_to_tray: "general.close_tray",
    };
  }

  function renderAuction() {
    const detect = draft.detect_from_game;
    setSwitch(el("sw-detect"), detect);
    el("auction-detected").classList.toggle("hidden", !detect);
    el("auction-manual").classList.toggle("hidden", detect);
    if (detect) {
      const hasCharacter = Boolean(detected && detected.character_key);
      el("auction-source").textContent = hasCharacter
        ? t("house.character", { name: detected.character_name || "" })
        : t("auction.no_character");
      el("detected-region").textContent =
        detected && detected.region ? t("region." + detected.region) : "—";
      const ruleset = pendingRuleset || (detected && detected.ruleset);
      el("detected-ruleset").textContent = ruleset
        ? t("ruleset." + ruleset)
        : "—";
      el("detected-faction").textContent =
        detected && detected.faction ? t("faction." + detected.faction) : "—";
      AgioUI.segment(
        el("detected-rulesets"),
        "ruleset",
        RULESETS,
        ruleset || null,
        (value) => {
          pendingRuleset = value;
          renderAuction();
        },
        !hasCharacter,
      );
    } else {
      const rerender = () => renderAuction();
      AgioUI.segment(
        el("manual-regions"),
        "region",
        REGIONS,
        manual.region,
        (value) => {
          manual.region = value;
          rerender();
        },
      );
      AgioUI.segment(
        el("manual-rulesets"),
        "ruleset",
        RULESETS,
        manual.ruleset,
        (value) => {
          manual.ruleset = value;
          rerender();
        },
      );
      AgioUI.segment(
        el("manual-factions"),
        "faction",
        FACTIONS,
        manual.faction,
        (value) => {
          manual.faction = value;
          rerender();
        },
      );
    }
  }

  function renderNotifications() {
    for (const [id, key] of Object.entries(SWITCHES)) {
      if (key.startsWith("notify_")) setSwitch(el(id), draft[key]);
    }
  }

  function showTab(name) {
    activeTab = TABS.includes(name) ? name : "general";
    for (const tab of TABS) {
      const button = el("tab-" + tab);
      const selected = tab === activeTab;
      button.classList.toggle("on", selected);
      button.setAttribute("aria-selected", String(selected));
      el("panel-" + tab).classList.toggle("hidden", !selected);
    }
    if (activeTab === "backups") {
      loadBackups();
    }
  }

  /** Lists every copy, newest first, with its own restore button. Restore is disabled while WoW runs. */
  async function loadBackups() {
    try {
      const [accounts, wow] = await Promise.all([
        AgioUI.invoke("list_backups"),
        AgioUI.invoke("wow_running"),
      ]);
      el("backups-wow").classList.toggle("hidden", !wow);
      const rows = [];
      for (const account of accounts) {
        for (const entry of account.entries) {
          rows.push({
            accountId: account.account_id,
            accountName: account.account_name,
            entry,
          });
        }
      }
      rows.sort((a, b) => b.entry.created_unix - a.entry.created_unix);
      const shown = rows.slice(0, BACKUP_ROWS_SHOWN);
      el("backups-empty").classList.toggle("hidden", rows.length > 0);
      el("backups-table").classList.toggle("hidden", rows.length === 0);
      el("backups-more").classList.toggle(
        "hidden",
        rows.length <= BACKUP_ROWS_SHOWN,
      );
      el("backups-more").textContent = t("backups.more", {
        shown: shown.length,
        total: rows.length,
      });
      el("backups-rows").replaceChildren(
        ...shown.map((row) => backupRow(row, wow)),
      );
    } catch (error) {
      AgioUI.reportError("loadBackups", error);
      AgioUI.showMessage(el("backups-message"), t("error.generic"), "error");
    }
  }

  function backupRow({ accountId, accountName, entry }, wow) {
    const tr = document.createElement("tr");
    const date = document.createElement("td");
    date.textContent = AgioUI.formatDateTime(entry.created_unix);
    const size = document.createElement("td");
    size.textContent = t("backups.size_kb", {
      kb: Math.max(1, Math.round(entry.size / 1024)),
    });
    const account = document.createElement("td");
    // The folder name is shown on the player's own PC; copies made before the name was stored show the opaque id.
    account.textContent = accountName || accountId;
    const actions = document.createElement("td");
    actions.className = "actions";
    const restore = document.createElement("button");
    restore.type = "button";
    restore.className = "btn";
    restore.textContent = t("backups.restore");
    restore.disabled = wow;
    restore.addEventListener("click", () => restoreCopy(accountId, entry.file));
    actions.append(restore);
    tr.append(date, size, account, actions);
    return tr;
  }

  async function restoreCopy(accountId, file) {
    try {
      const result = await AgioUI.invoke("restore_backup", { accountId, file });
      AgioUI.showMessage(
        el("backups-message"),
        result.message,
        result.ok ? "ok" : "error",
      );
    } catch (error) {
      AgioUI.reportError("restoreCopy", error);
      AgioUI.showMessage(el("backups-message"), t("error.generic"), "error");
    }
    await loadBackups();
  }

  /** Applies the three tabs. Auction changes go through their own commands first; the rest is one settings save. */
  async function save() {
    if (saving) return;
    saving = true;
    el("btn-save").disabled = true;
    AgioUI.showMessage(el("footer-message"), "");
    try {
      if (draft.detect_from_game) {
        if (
          pendingRuleset &&
          detected &&
          detected.region &&
          detected.character_key
        ) {
          await AgioUI.invoke("set_ruleset", {
            region: detected.region,
            characterKey: detected.character_key,
            ruleset: pendingRuleset,
          });
        }
      } else {
        await AgioUI.invoke("set_manual_selection", {
          region: manual.region,
          ruleset: manual.ruleset,
          faction: manual.faction,
        });
      }
      // Read the file again: the main window may have saved a ruleset or the sync state since the page opened.
      const fresh = await AgioUI.invoke("load_settings");
      const next = { ...fresh };
      for (const key of [
        "start_with_windows",
        "start_minimized",
        "always_minimize_to_tray",
        "close_behavior",
        "detect_from_game",
        "language",
        "output_dir",
        "notify_still_in_tray",
        "notify_new_prices",
        "notify_sync_problems",
        "notify_history",
        "notify_backup",
        "share_price_updates",
        "share_notice_seen",
      ]) {
        next[key] = draft[key];
      }
      await AgioUI.invoke("save_settings", { settings: next });
      close();
    } catch (error) {
      AgioUI.reportError("save", error);
      AgioUI.showMessage(
        el("footer-message"),
        t("options.save_failed"),
        "error",
      );
      el("btn-save").disabled = false;
      saving = false;
    }
  }

  function bindSwitches() {
    // The page reports a change of the activation (a key, or the guest registration): the sharing switch follows it.
    window.addEventListener("agio-activation-changed", () => {
      if (draft) renderGeneral();
    });
    for (const id of Object.keys(SWITCHES)) {
      const key = SWITCHES[id];
      el(id).addEventListener("click", () => {
        draft[key] = !draft[key];
        // Whoever uses this switch knows about the sharing: the notice of the main window is not needed.
        if (key === "share_price_updates") draft.share_notice_seen = true;
        renderAll();
      });
    }
  }

  function renderAll() {
    renderGeneral();
    renderAuction();
    renderNotifications();
  }

  /** Loads the settings and the detection, then shows the Options view on `tab`. Each opening starts from the file. */
  async function open(tab, { animate = true } = {}) {
    let settings;
    try {
      settings = await AgioUI.invoke("load_settings");
    } catch (error) {
      AgioUI.reportError("open", error);
      AgioUI.showMessage(el("main-message"), t("error.generic"), "error");
      return;
    }
    draft = { ...settings };
    savedFolder = settings.output_dir || "";
    try {
      detected = await AgioUI.invoke("detect_state");
    } catch (error) {
      AgioUI.reportError("open", error);
      detected = null;
    }
    try {
      priceDownload = await AgioUI.invoke("get_price_download");
    } catch (error) {
      AgioUI.reportError("open", error);
      priceDownload = null;
    }
    pendingRuleset = null;
    saving = false;
    el("btn-save").disabled = false;
    AgioUI.showMessage(el("footer-message"), "");
    const source = settings.manual_selection || {};
    manual = {
      region: source.region || (detected && detected.region) || "us",
      ruleset: source.ruleset || (detected && detected.ruleset) || "normal",
      faction: source.faction || (detected && detected.faction) || "alliance",
    };
    renderAll();
    showTab(TABS.includes(tab) ? tab : "general");
    AgioUI.showView("options", { animate });
  }

  /** Leaves the Options view without saving: the next opening reads the file again. */
  function close() {
    pendingRuleset = null;
    saving = false;
    el("btn-save").disabled = false;
    AgioUI.showView("main");
  }

  /** The running version, at the bottom of the view: the product name and the version, from the backend. */
  async function loadAppInfo() {
    try {
      const info = await AgioUI.invoke("get_app_info");
      el("app-version").textContent = info.name + " " + info.version;
    } catch (error) {
      AgioUI.reportError("loadAppInfo", error);
    }
  }

  /** Wires the controls once, at start. The view itself is opened by open(). */
  function bind() {
    bindSwitches();
    loadAppInfo();
    for (const tab of TABS) {
      el("tab-" + tab).addEventListener("click", () => showTab(tab));
    }
    el("btn-folder-change").addEventListener("click", changeFolder);
    el("btn-folder-detect").addEventListener("click", detectFolderAgain);
    el("btn-cancel").addEventListener("click", close);
    el("btn-save").addEventListener("click", save);
    el("btn-open-backups").addEventListener("click", () => {
      AgioUI.invoke("open_backups_folder").catch((error) => {
        AgioUI.reportError("openBackupsFolder", error);
        AgioUI.showMessage(el("backups-message"), t("error.generic"), "error");
      });
    });
  }

  window.AgioOptions = { bind, open, close };
})();
