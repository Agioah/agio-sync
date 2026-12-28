// Compact Options controller: 3 tabs (General, Houses, Account), saves immediately on change.
(function () {
  "use strict";

  const { invoke, t, setLanguage, reportError, showMessage, formatDateTime, segment } = window.AgioUI;
  const $ = (id) => document.getElementById(id);

  const HOUSE_REGIONS = ["eu", "us", "kr", "tw"];
  const HOUSE_RULESETS = ["normal", "pvp", "roleplay", "roleplay_pvp", "hardcore"];
  const HOUSE_FACTIONS = ["alliance", "horde"];
  const MAX_REALMS = 4;
  const TAB_ALIASES = {
    general: "general",
    window: "general",
    notifications: "general",
    houses: "houses",
    auction: "houses",
    account: "account",
    backups: "account",
  };

  let settings = null;
  let detected = null;
  let account = null;
  let realmStatuses = [];
  let backupsOpen = false;
  let addOpen = false;
  let draftRegion = "eu";
  let draftRuleset = "normal";
  let draftFaction = "alliance";
  let activeTab = "general";

  function selectTab(rawTab, { focus = false } = {}) {
    const tab = TAB_ALIASES[rawTab] || "general";
    activeTab = tab;
    const tabs = Array.from(document.querySelectorAll('#view-options [role="tab"]'));
    for (const btn of tabs) {
      const on = btn.dataset.tab === tab;
      btn.classList.toggle("on", on);
      btn.setAttribute("aria-selected", String(on));
      btn.tabIndex = on ? 0 : -1;
      if (on && focus) btn.focus();
      const panelId = btn.getAttribute("aria-controls");
      const panel = panelId ? $(panelId) : null;
      if (panel) {
        panel.hidden = !on;
        panel.classList.toggle("hidden", !on);
      }
    }
  }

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

  function getRealms() {
    if (Array.isArray(settings.realms) && settings.realms.length > 0) {
      const list = settings.realms.map((r) => ({
        region: r.region,
        ruleset: r.ruleset,
        faction: r.faction || "alliance",
        primary: !!r.primary,
      }));
      if (!list.some((r) => r.primary)) list[0].primary = true;
      return list;
    }
    const fallbackFaction =
      (settings.manual_selection && settings.manual_selection.faction) ||
      (detected && detected.faction) ||
      "alliance";
    const faction = fallbackFaction === "horde" ? "horde" : "alliance";
    const base =
      settings.manual_selection && settings.manual_selection.region && settings.manual_selection.ruleset
        ? { region: settings.manual_selection.region, ruleset: settings.manual_selection.ruleset, faction, primary: true }
        : detected && detected.region && detected.ruleset
          ? { region: detected.region, ruleset: detected.ruleset, faction, primary: true }
          : { region: "eu", ruleset: "normal", faction: "alliance", primary: true };
    return [base];
  }

  function formatHouseLabel(realm) {
    return `${t("region." + realm.region)} · ${t("ruleset." + realm.ruleset)}`;
  }

  async function saveRealms(nextRealms) {
    try {
      const updated = await invoke("save_realms", { realms: nextRealms });
      settings = updated;
    } catch (err) {
      reportError("save_realms", err);
      showMessage($("opt-message"), String(err), "error");
      return;
    }
    renderHouse();
    invoke("get_runtime_status")
      .then((rt) => {
        realmStatuses = (rt && rt.realm_statuses) || [];
        renderHouse();
      })
      .catch((err) => reportError("get_runtime_status", err));
    invoke("sync_now").catch((err) => reportError("sync_now", err));
  }

  function renderAddHousePanel() {
    const atLimit = getRealms().length >= MAX_REALMS;
    if (atLimit) addOpen = false;
    const panel = $("opt-house-add-panel");
    const addBtn = $("btn-opt-add-house");
    const maxNote = $("opt-house-max-note");
    panel.classList.toggle("hidden", !addOpen);
    addBtn.disabled = atLimit || addOpen;
    if (maxNote) {
      maxNote.classList.toggle("hidden", !atLimit);
      maxNote.textContent = atLimit ? t("options.houses_max_reached") : "";
    }
    if (!addOpen) {
      showMessage($("opt-house-add-error"), "");
      return;
    }
    segment($("opt-add-regions"), "region", HOUSE_REGIONS, draftRegion, (region) => {
      draftRegion = region;
      showMessage($("opt-house-add-error"), "");
      renderAddHousePanel();
    });
    segment($("opt-add-rulesets"), "ruleset", HOUSE_RULESETS, draftRuleset, (ruleset) => {
      draftRuleset = ruleset;
      showMessage($("opt-house-add-error"), "");
      renderAddHousePanel();
    });
    segment($("opt-add-factions"), "faction", HOUSE_FACTIONS, draftFaction, (faction) => {
      draftFaction = faction;
      showMessage($("opt-house-add-error"), "");
      renderAddHousePanel();
    });
  }

  function realmStatusText(realm) {
    const entry = realmStatuses.find((s) => s.region === realm.region && s.ruleset === realm.ruleset);
    if (!entry || entry.status === "missing") return t("options.houses_status_missing");
    if (entry.status === "failed") return t("options.houses_status_failed");
    return "";
  }

  function renderHouse() {
    const realms = getRealms();
    settings.realms = realms;
    const primary = realms.find((r) => r.primary) || realms[0];
    $("opt-house-value").textContent = t("options.houses_primary_value", { house: formatHouseLabel(primary) });

    const canRemove = realms.length > 1;

    const items = realms.map((realm, index) => {
      const item = document.createElement("div");
      item.className = "house-item";

      const meta = document.createElement("div");
      meta.className = "house-item-meta";

      const head = document.createElement("div");
      head.className = "house-item-head";

      const title = document.createElement("span");
      title.className = "house-item-title";
      title.textContent = formatHouseLabel(realm);
      head.append(title);

      if (realm.primary) {
        const badge = document.createElement("span");
        badge.className = "badge-primary";
        badge.textContent = t("options.houses_primary");
        head.append(badge);
      }

      const sub = document.createElement("span");
      sub.className = "house-item-sub";
      const factionLabel = t("faction." + (realm.faction || "alliance"));
      const statusText = realmStatusText(realm);
      sub.textContent = statusText ? `${factionLabel} · ${statusText}` : factionLabel;

      meta.append(head, sub);

      const actions = document.createElement("div");
      actions.className = "house-item-actions";

      if (!realm.primary) {
        const primaryBtn = document.createElement("button");
        primaryBtn.type = "button";
        primaryBtn.className = "btn xs";
        primaryBtn.textContent = t("options.houses_set_primary");
        primaryBtn.addEventListener("click", async () => {
          const next = realms.map((r, i) => ({ ...r, primary: i === index }));
          await saveRealms(next);
        });
        actions.append(primaryBtn);
      }

      const removeBtn = document.createElement("button");
      removeBtn.type = "button";
      removeBtn.className = "house-remove-btn";
      removeBtn.disabled = !canRemove;
      const removeLabel = canRemove ? t("options.houses_remove") : t("options.houses_min_one");
      removeBtn.setAttribute("aria-label", removeLabel);
      removeBtn.setAttribute("title", removeLabel);
      removeBtn.innerHTML =
        '<svg aria-hidden="true" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><path d="M18 6L6 18M6 6l12 12"/></svg>';
      removeBtn.addEventListener("click", async () => {
        if (realms.length <= 1) return;
        const removedPrimary = !!realms[index].primary;
        const next = realms.filter((_, i) => i !== index).map((r) => ({ ...r }));
        if (removedPrimary && next.length > 0) next[0].primary = true;
        await saveRealms(next);
      });
      actions.append(removeBtn);

      item.append(meta, actions);
      return item;
    });

    $("opt-houses-list").replaceChildren(...items);
    renderAddHousePanel();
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

    $("btn-opt-add-house").addEventListener("click", () => {
      if (getRealms().length >= MAX_REALMS) return;
      addOpen = true;
      draftRegion = "eu";
      draftRuleset = "normal";
      draftFaction = "alliance";
      showMessage($("opt-house-add-error"), "");
      renderAddHousePanel();
    });

    $("btn-opt-house-cancel").addEventListener("click", () => {
      addOpen = false;
      renderAddHousePanel();
    });

    $("btn-opt-house-confirm").addEventListener("click", async () => {
      const realms = getRealms();
      if (realms.length >= MAX_REALMS) {
        renderAddHousePanel();
        return;
      }
      const duplicate = realms.some((r) => r.region === draftRegion && r.ruleset === draftRuleset);
      if (duplicate) {
        showMessage($("opt-house-add-error"), t("options.houses_duplicate"), "error");
        return;
      }
      addOpen = false;
      const next = [...realms, { region: draftRegion, ruleset: draftRuleset, faction: draftFaction, primary: false }];
      await saveRealms(next);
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

    const tablist = document.querySelector('#view-options [role="tablist"]');
    if (tablist) {
      const tabs = Array.from(tablist.querySelectorAll('[role="tab"]'));
      for (const btn of tabs) {
        btn.addEventListener("click", () => selectTab(btn.dataset.tab));
      }
      tablist.addEventListener("keydown", (event) => {
        const idx = tabs.indexOf(document.activeElement);
        if (idx === -1) return;
        let next = null;
        if (event.key === "ArrowRight") next = (idx + 1) % tabs.length;
        else if (event.key === "ArrowLeft") next = (idx - 1 + tabs.length) % tabs.length;
        else if (event.key === "Home") next = 0;
        else if (event.key === "End") next = tabs.length - 1;
        if (next === null) return;
        event.preventDefault();
        selectTab(tabs[next].dataset.tab, { focus: true });
      });
    }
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
  async function open(tab) {
    if (!bound) {
      bindEvents();
      window.AgioUI.listen("sync-finished", async () => {
        try {
          const rt = await invoke("get_runtime_status");
          realmStatuses = (rt && rt.realm_statuses) || [];
          if (settings) renderHouse();
        } catch (err) {
          reportError("get_runtime_status", err);
        }
      });
      bound = true;
    }
    addOpen = false;
    selectTab(tab || activeTab);
    showMessage($("opt-message"), "");
    const [s, d, a, info, lang, rt] = await Promise.all([
      invoke("load_settings"),
      invoke("detect_state"),
      invoke("get_account_status"),
      invoke("get_app_info"),
      invoke("get_language"),
      invoke("get_runtime_status").catch((err) => {
        reportError("get_runtime_status", err);
        return null;
      }),
    ]);
    settings = s;
    detected = d;
    account = a;
    realmStatuses = (rt && rt.realm_statuses) || [];
    $("app-version").textContent = `v${info.version}`;
    renderLanguage(lang);
    renderAll();
  }

  window.AgioOptions = { open };
})();
