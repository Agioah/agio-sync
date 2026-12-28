// Compact Options controller: one short page, max 6 rows, saves immediately on change.
(function () {
  "use strict";

  const { invoke, t, setLanguage, reportError, showMessage, formatDateTime, segment } = window.AgioUI;
  const $ = (id) => document.getElementById(id);

  const REGIONS = ["us", "eu", "kr", "tw"];
  const RULESETS = ["normal", "pvp", "roleplay", "roleplay_pvp"];
  const FACTIONS = ["alliance", "horde", "neutral"];

  let settings = null;
  let detected = null;
  let account = null;
  let backupsOpen = false;

  function setSwitch(el, on) {
    el.classList.toggle("on", !!on);
    el.setAttribute("aria-checked", String(!!on));
  }

  function formatSize(bytes) {
    return `${Math.max(1, Math.round(bytes / 1024))} KB`;
  }

  async function save(patch) {
    Object.assign(settings, patch);
    try {
      await invoke("save_settings", { settings });
    } catch (err) {
      reportError("save_settings", err);
      showMessage($("opt-message"), String(err), "error");
    }
  }

  function renderAccount() {
    const val = $("opt-account-value");
    const btn = $("btn-opt-account");
    if (account && account.kind === "account") {
      val.textContent = t("options.account_signed_in");
      btn.textContent = t("options.sign_out");
      btn.onclick = async () => {
        try {
          await invoke("unlink_account");
          account = await invoke("get_account_status");
          renderAccount();
        } catch (err) {
          reportError("unlink_account", err);
        }
      };
      return;
    }
    if (account && account.kind === "license") {
      val.textContent = t("options.account_license");
      btn.textContent = t("options.sign_out");
      btn.classList.add("hidden");
      return;
    }
    btn.classList.remove("hidden");
    const total = (account && account.access && account.access.fetches_limit) || 2;
    val.textContent = t("options.account_guest", { total });
    btn.textContent = t("main.sign_in");
    btn.onclick = () => {
      if (window.AgioMain) window.AgioMain.openSignIn();
    };
  }

  function renderHouse() {
    const auto = !!settings.detect_from_game;
    setSwitch($("sw-opt-auto-house"), auto);
    const manual = $("opt-manual-pickers");
    manual.classList.toggle("hidden", auto);
    if (auto) {
      const text =
        detected && detected.region && detected.faction
          ? `${t("options.house_auto")} · ${t("region." + detected.region)} · ${detected.ruleset ? t("ruleset." + detected.ruleset) : "—"} · ${t("faction." + detected.faction)}`
          : t("options.house_auto");
      $("opt-house-value").textContent = text;
      return;
    }
    const sel = settings.manual_selection || { region: "us", ruleset: "normal", faction: "alliance" };
    $("opt-house-value").textContent = `${t("options.house_manual")} · ${t("region." + sel.region)} · ${t("ruleset." + sel.ruleset)} · ${t("faction." + sel.faction)}`;
    const pick = async (patch) => {
      const next = { ...sel, ...patch };
      await save({ manual_selection: next, detect_from_game: false });
      await invoke("set_manual_selection", next).catch((err) => reportError("set_manual_selection", err));
      renderHouse();
    };
    segment($("opt-regions"), "region", REGIONS, sel.region, (region) => pick({ region }));
    segment($("opt-rulesets"), "ruleset", RULESETS, sel.ruleset, (ruleset) => pick({ ruleset }));
    segment($("opt-factions"), "faction", FACTIONS, sel.faction, (faction) => pick({ faction }));
  }

  async function renderBackups() {
    const panel = $("opt-backups-panel");
    panel.classList.toggle("hidden", !backupsOpen);
    if (!backupsOpen) return;
    try {
      const list = await invoke("list_backups");
      const entries = (list && list[0] && list[0].entries) || [];
      if (!entries.length) {
        const empty = document.createElement("p");
        empty.className = "desc";
        empty.textContent = t("options.backups_empty");
        panel.replaceChildren(empty);
        return;
      }
      const accountId = list[0].account_id;
      const rows = entries.slice(0, 4).map((entry) => {
        const row = document.createElement("div");
        row.className = "backup-item";
        const label = document.createElement("span");
        label.textContent = `${formatDateTime(entry.created_unix)} · ${formatSize(entry.size)}`;
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "btn sm";
        btn.textContent = t("options.backups_restore");
        btn.addEventListener("click", async () => {
          try {
            const running = await invoke("wow_running");
            if (running) {
              showMessage($("opt-message"), t("problem.wow_running"), "info");
              return;
            }
            await invoke("restore_backup", { accountId, file: entry.file });
            showMessage($("opt-message"), "OK", "ok");
          } catch (err) {
            reportError("restore_backup", err);
            showMessage($("opt-message"), String(err), "error");
          }
        });
        row.append(label, btn);
        return row;
      });
      const openBtn = document.createElement("button");
      openBtn.type = "button";
      openBtn.className = "link";
      openBtn.textContent = t("options.backups_open");
      openBtn.addEventListener("click", () => {
        invoke("open_backups_folder").catch((err) => reportError("open_backups_folder", err));
      });
      panel.replaceChildren(...rows, openBtn);
    } catch (err) {
      reportError("list_backups", err);
    }
  }

  function renderAll() {
    renderAccount();
    $("opt-folder-value").textContent = (detected && detected.addon_dir) || t("options.folder_missing");
    renderHouse();
    setSwitch($("sw-opt-startup"), settings.start_with_windows);
    setSwitch($("sw-opt-start-minimized"), settings.start_minimized);
    const notifyOn = !!(
      settings.notify_new_prices ||
      settings.notify_sync_problems ||
      settings.notify_history ||
      settings.notify_backup
    );
    setSwitch($("sw-opt-notify"), notifyOn);
    setSwitch($("sw-opt-share"), settings.share_price_updates);
  }

  function bindEvents() {
    $("btn-opt-folder").addEventListener("click", async () => {
      try {
        const res = await invoke("pick_addon_folder", {
          title: t("problem.choose_folder"),
        });
        if (res && res.status === "chosen" && res.path) {
          await save({ output_dir: res.path });
          detected = await invoke("detect_state");
          renderAll();
        }
      } catch (err) {
        reportError("pick_addon_folder", err);
        showMessage($("opt-message"), String(err), "error");
      }
    });

    $("sw-opt-auto-house").addEventListener("click", async () => {
      const next = !settings.detect_from_game;
      await save({ detect_from_game: next });
      renderHouse();
    });

    $("sw-opt-startup").addEventListener("click", async () => {
      await save({ start_with_windows: !settings.start_with_windows });
      setSwitch($("sw-opt-startup"), settings.start_with_windows);
    });

    $("sw-opt-start-minimized").addEventListener("click", async () => {
      await save({ start_minimized: !settings.start_minimized });
      setSwitch($("sw-opt-start-minimized"), settings.start_minimized);
    });

    $("sw-opt-notify").addEventListener("click", async () => {
      const next = !(
        settings.notify_new_prices ||
        settings.notify_sync_problems ||
        settings.notify_history ||
        settings.notify_backup
      );
      await save({
        notify_new_prices: next,
        notify_sync_problems: next,
        notify_history: next,
        notify_backup: next,
        notify_still_in_tray: next,
      });
      setSwitch($("sw-opt-notify"), next);
    });

    $("btn-opt-backups").addEventListener("click", async () => {
      backupsOpen = !backupsOpen;
      await renderBackups();
    });

    $("sw-opt-share").addEventListener("click", async () => {
      const next = !settings.share_price_updates;
      settings.share_price_updates = next;
      try {
        await invoke("set_price_sharing", { enabled: next });
        setSwitch($("sw-opt-share"), next);
      } catch (err) {
        reportError("set_price_sharing", err);
      }
    });

    $("btn-opt-key-toggle").addEventListener("click", () => {
      $("opt-key-box").classList.toggle("hidden");
    });

    $("btn-opt-key-activate").addEventListener("click", async () => {
      const key = $("opt-key-input").value.trim();
      if (!key) return;
      try {
        await invoke("activate_license", { activationKey: key });
        account = await invoke("get_account_status");
        $("opt-key-box").classList.add("hidden");
        showMessage($("opt-message"), t("options.key_ok"), "ok");
        renderAccount();
      } catch (err) {
        reportError("activate_license", err);
        showMessage($("opt-message"), t("options.key_error"), "error");
      }
    });

    // The choice is saved at once; the window, the tray and the next notifications switch with it.
    $("sel-opt-lang").addEventListener("change", async (event) => {
      await save({ language: event.target.value });
      const lang = await invoke("get_language");
      await setLanguage(lang.code, lang.tag);
      renderAll();
    });
  }

  // The language list: the automatic entry first (its label follows the window's language), then each language by its
  // own name. A native select: the keyboard and the screen reader work, and the dark colour scheme reaches the list.
  function renderLanguage(lang) {
    const select = $("sel-opt-lang");
    const auto = new Option(t("options.language_auto"), "auto");
    auto.setAttribute("data-i18n", "options.language_auto");
    select.replaceChildren(auto, ...lang.choices.map((choice) => new Option(choice.name, choice.code)));
    const hasSetting = Array.from(select.options).some((opt) => opt.value === lang.setting);
    select.value = hasSetting ? lang.setting : lang.code;
  }

  let bound = false;
  async function open() {
    if (!bound) {
      bindEvents();
      bound = true;
    }
    showMessage($("opt-message"), "");
    const [s, d, a, info, lang] = await Promise.all([
      invoke("load_settings"),
      invoke("detect_state"),
      invoke("get_account_status"),
      invoke("get_app_info"),
      invoke("get_language"),
    ]);
    settings = s;
    detected = d;
    account = a;
    $("app-version").textContent = `v${info.version}`;
    renderLanguage(lang);
    renderAll();
  }

  window.AgioOptions = { open };
})();
