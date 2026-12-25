// Main window: status hero, auction house (detected, chosen by hand, or waiting for a ruleset), the "missing" pickers,
// the banner for missing Agio data, the addon folder and the auto-sync switch. The state comes from the
// backend (`detect_state`); this page only shows it and sends the player's choices back.
(function () {
  "use strict";

  const AgioUI = window.AgioUI;
  const t = AgioUI.t;

  const REGIONS = ["us", "eu", "kr", "tw"];
  const RULESETS = ["normal", "pvp", "roleplay", "roleplay_pvp", "hardcore"];
  /** Player-facing factions. Neutral stays accepted internally but is not offered (Forever characters have a faction). */
  const FACTIONS = ["alliance", "horde"];
  /** Connected = the last pass succeeded within this window (one auto-sync interval plus a margin, Q8). */
  const CONNECTED_WINDOW_MS = 35 * 60 * 1000;
  const RUNTIME_POLL_MS = 10 * 1000;
  const DETECT_POLL_MS = 30 * 1000;
  /** Event from the backend: a running window is asked to show the Options view on a tab. */
  const OPTIONS_EVENT = "options-open";

  const el = (id) => document.getElementById(id);

  /** Last known state from the backend. */
  let detect = null;
  let runtime = null;
  let missingAccounts = [];
  let wowRunning = false;
  /** The sharing choice as saved: { on, seen }, or null until it is read. */
  let sharing = null;
  /** True while a manual sync (the button or "Use and sync") runs. */
  let busy = false;
  /** True from the Install click of the update line until the backend call returns (a double click is one install). */
  let installingUpdate = false;
  /** The ruleset picked in the needs-ruleset card, not saved yet. */
  let pendingRuleset = null;
  /** The pickers of the missing card. */
  let missingPick = { region: "us", ruleset: "normal", faction: "alliance" };

  function isConnected() {
    const last = runtime && runtime.last;
    // A guest the Vault has answered is connected, before its first pass (the answer came at registration).
    if (!last) return Boolean(runtime && runtime.guest);
    if (!last.ok || last.setup_pending) return false;
    const at = Date.parse(last.at_utc);
    return Number.isFinite(at) && Date.now() - at <= CONNECTED_WINDOW_MS;
  }

  /** The pill text: connected, offline, or the addon when the last failed pass says the addon is the cause. */
  function titlebarKey(connected) {
    if (connected) return "titlebar.connected";
    const last = runtime && runtime.last;
    return last && !last.ok && isAddonCause(last.error)
      ? "titlebar.addon_outdated"
      : "titlebar.offline";
  }

  function renderTitlebar() {
    const pill = el("conn-pill");
    const connected = isConnected();
    const cls = "pill " + (connected ? "ok" : "offline");
    const changed = pill.dataset.ready === "1" && pill.className !== cls;
    pill.className = cls;
    pill.textContent = t(titlebarKey(connected));
    // The pill pulses once when the connection state changes (not on the first paint).
    if (changed) {
      pill.classList.remove("pulse");
      void pill.offsetWidth;
      pill.classList.add("pulse");
    }
    pill.dataset.ready = "1";
  }

  function addonMismatchKey(errText, prefix) {
    if (typeof errText !== "string") return null;
    if (errText.startsWith("addon_version_mismatch:update_addon"))
      return prefix + "update_addon";
    if (errText.startsWith("addon_version_mismatch:update_sync"))
      return prefix + "update_sync";
    if (errText.startsWith("addon_version_mismatch:mixed_install"))
      return prefix + "mixed_install";
    if (errText.startsWith("addon_version_mismatch:invalid_manifest"))
      return prefix + "invalid_manifest";
    return null;
  }

  /**
   * True when the error text of a failed sync says the addon is the cause: it is old, mixed or incomplete, and the
   * player updates the addon. `update_sync` is the app that is too old for the addon: that is not the addon's fault.
   */
  function isAddonCause(errText) {
    const mismatch = addonMismatchKey(errText, "");
    return (
      mismatch === "update_addon" ||
      mismatch === "mixed_install" ||
      mismatch === "invalid_manifest"
    );
  }

  function heroTitleKey() {
    if (busy) return "hero.title_syncing";
    if (detect && detect.state === "needs-ruleset")
      return "hero.title_choose_ruleset";
    if (runtime && runtime.last && runtime.last.setup_pending)
      return "hero.title_setup_pending";
    if (runtime && runtime.last && runtime.last.update_required)
      return "hero.title_update_required";
    if (!runtime || !runtime.last) return "hero.title_never";
    if (!runtime.last.ok) {
      return (
        addonMismatchKey(runtime.last.error, "hero.title_addon_") ||
        "hero.title_failed"
      );
    }
    if (!isConnected()) return "hero.title_offline";
    return "hero.title_up_to_date";
  }

  function renderHero() {
    // A needed choice (ruleset or missing character) replaces the status hero: the two are never stacked.
    const replaced = Boolean(
      detect &&
      (detect.state === "needs-ruleset" || detect.state === "missing"),
    );
    el("hero").classList.toggle("hidden", replaced);
    const title = t(heroTitleKey());
    if (el("hero-title").textContent !== title) AgioUI.flash(el("hero-title"));
    el("hero-title").textContent = title;
    const parts = [];
    const lastSync = runtime ? runtime.last_sync_unix : 0;
    parts.push(
      lastSync > 0
        ? t("hero.meta_last", { when: AgioUI.relativeTime(lastSync) })
        : t("hero.meta_never"),
    );
    if (runtime && runtime.item_count > 0) {
      parts.push(
        t("hero.meta_items", {
          count: runtime.item_count.toLocaleString(AgioUI.currentLanguage()),
        }),
      );
    }
    if (runtime && runtime.running && runtime.next_sync_utc) {
      const next = Date.parse(runtime.next_sync_utc) / 1000;
      if (Number.isFinite(next))
        parts.push(t("hero.meta_next", { when: AgioUI.relativeTime(next) }));
    }
    const meta = parts.join(" · ");
    if (el("hero-meta").textContent !== meta) AgioUI.flash(el("hero-meta"));
    el("hero-meta").textContent = meta;
    // A guest with no fetch left waits for the time the guest line shows: Sync now is off until then.
    const guestWaits = Boolean(
      runtime &&
      runtime.guest &&
      runtime.guest.fetches_left === 0 &&
      runtime.guest.next_update_utc,
    );
    el("btn-sync").disabled =
      busy ||
      guestWaits ||
      !detect ||
      detect.state === "needs-ruleset" ||
      detect.state === "missing";
    el("btn-sync").classList.toggle("busy", busy);
    el("btn-sync").textContent = t(
      busy ? "hero.title_syncing" : "hero.sync_now",
    );
  }

  function renderNeedsRuleset() {
    const show = detect && detect.state === "needs-ruleset";
    el("needs-ruleset").classList.toggle("hidden", !show);
    if (!show) return;
    el("needs-title").textContent = t("house.needs_title", {
      name: detect.character_name || "",
    });
    AgioUI.segment(
      el("needs-rulesets"),
      "ruleset",
      RULESETS,
      pendingRuleset,
      (value) => {
        pendingRuleset = value;
        renderNeedsRuleset();
      },
    );
    el("btn-needs-save").disabled = !pendingRuleset || busy;
    el("needs-hint").textContent = pendingRuleset
      ? ""
      : t("house.needs_pick_hint");
  }

  function renderMissing() {
    const show = detect && detect.state === "missing";
    el("missing").classList.toggle("hidden", !show);
    if (!show) return;
    const reasonKeys = {
      no_addon_folder: "missing.reason_no_addon_folder",
      region_not_detected: "missing.reason_region",
      faction_not_detected: "missing.reason_faction",
    };
    el("missing-reason").textContent =
      detect.reason && reasonKeys[detect.reason]
        ? t(reasonKeys[detect.reason])
        : "";
    const rerender = () => renderMissing();
    AgioUI.segment(
      el("missing-regions"),
      "region",
      REGIONS,
      missingPick.region,
      (value) => {
        missingPick.region = value;
        rerender();
      },
    );
    AgioUI.segment(
      el("missing-rulesets"),
      "ruleset",
      RULESETS,
      missingPick.ruleset,
      (value) => {
        missingPick.ruleset = value;
        rerender();
      },
    );
    AgioUI.segment(
      el("missing-factions"),
      "faction",
      FACTIONS,
      missingPick.faction,
      (value) => {
        missingPick.faction = value;
        rerender();
      },
    );
    el("btn-use-manual").disabled = busy;
  }

  function renderHouse() {
    const state = detect ? detect.state : null;
    const show = state === "detected" || state === "manual";
    el("house").classList.toggle("hidden", !show);
    if (!show) return;
    const manual = state === "manual";
    el("house-title").textContent = t(
      manual ? "house.title_manual" : "house.title_detected",
    );
    el("house-region").textContent = detect.region
      ? t("region." + detect.region)
      : "—";
    el("house-ruleset").textContent = detect.ruleset
      ? t("ruleset." + detect.ruleset)
      : "—";
    el("house-faction").textContent = detect.faction
      ? t("faction." + detect.faction)
      : "—";
    el("house-source").textContent = manual
      ? t("house.manual_hint")
      : t("house.character", { name: detect.character_name || "" });
  }

  function renderAddon() {
    const found = Boolean(detect && detect.addon_dir);
    el("addon-title").textContent = t(
      found ? "addon.found" : "addon.not_found",
    );
    el("addon-path").textContent = found
      ? detect.addon_dir
      : t("addon.not_found_hint");
    el("addon-icon").className = "badge-icon " + (found ? "ok" : "accent");
  }

  function renderAutoSync() {
    const on = Boolean(runtime && runtime.running);
    const button = el("btn-auto");
    button.className = "switch" + (on ? " on" : "");
    button.setAttribute("aria-checked", String(on));
  }

  function renderBanner() {
    const show = missingAccounts.length > 0;
    el("banner").classList.toggle("hidden", !show);
    el("btn-banner-restore").disabled = wowRunning || busy;
    el("banner-wow").classList.toggle("hidden", !wowRunning);
  }

  /**
   * The update line: a newer version is available, or the Vault refuses this build and prices are paused. The backend
   * decides which one (`runtime.update.status`); this only shows it. A dev build never gets a status, so never a line.
   */
  function renderUpdate() {
    const view = runtime && runtime.update;
    const status = view ? view.status : "none";
    el("update-line").classList.toggle("hidden", status === "none");
    if (status === "none") return;
    el("update-text").textContent =
      status === "required"
        ? t("update.blocked")
        : t("update.available", { version: view.version || "" });
    const button = el("btn-update-install");
    button.disabled = view.installing || installingUpdate;
    button.classList.toggle("busy", view.installing);
    button.textContent = t(
      view.installing ? "update.installing" : "update.install",
    );
    const failure = view.install_failed ? t("update.install_failed") : "";
    if (el("update-message").textContent !== failure)
      AgioUI.showMessage(el("update-message"), failure, "error");
  }

  /**
   * The guest line: the fetches left and when the next automatic update may run. Shown only for a guest PC
   * (`runtime.guest`); a PC with a key has no line.
   */
  /** The fetches left of a guest, in the words for one or for more. */
  function fetchesLeftText(view) {
    const count = view.fetches_left ?? 0;
    const one = count === 1;
    if (view.fetches_total == null) {
      return t(
        one ? "guest.fetches_left_only_one" : "guest.fetches_left_only",
        {
          count,
        },
      );
    }
    return t(one ? "guest.fetches_left_one" : "guest.fetches_left", {
      count,
      total: view.fetches_total,
    });
  }

  function renderGuest() {
    const view = runtime && runtime.guest;
    el("guest-line").classList.toggle("hidden", !view);
    if (!view) return;
    const next = view.next_update_utc
      ? new Date(view.next_update_utc).toLocaleString(
          document.documentElement.lang || undefined,
          { dateStyle: "short", timeStyle: "short" },
        )
      : "";
    let text;
    if (view.fetches_left === 0 && next) {
      text = t("guest.limit_reached", { time: next });
    } else {
      text = fetchesLeftText(view);
      if (next) text += " " + t("guest.next_update", { time: next });
    }
    el("guest-text").textContent = text;
  }

  function renderAll() {
    renderActivationStatus();
    renderTitlebar();
    renderHero();
    renderNeedsRuleset();
    renderMissing();
    renderHouse();
    renderAddon();
    renderAutoSync();
    renderBanner();
    renderUpdate();
    renderGuest();
    renderSharing();
    renderWizard();
  }

  /** The state of the price sharing, always in view, and the notice for a player who was not told about it yet. */
  function renderSharing() {
    // A PC with no key cannot share (the Vault takes no scans from a guest): no notice, and the state says a key is needed.
    const noKey = noKeyPc();
    el("share-notice").classList.toggle(
      "hidden",
      noKey || !sharing || sharing.seen,
    );
    el("share-state").textContent = noKey
      ? t("share.state_guest")
      : sharing
        ? t(sharing.on ? "share.state_on" : "share.state_off")
        : "";
  }

  async function refreshSharing() {
    try {
      const settings = await AgioUI.invoke("load_settings");
      sharing = {
        on: settings.share_price_updates,
        seen: settings.share_notice_seen,
      };
    } catch (error) {
      AgioUI.reportError("refreshSharing", error);
    }
    renderSharing();
  }

  async function answerSharing(enabled) {
    try {
      await AgioUI.invoke("set_price_sharing", { enabled });
    } catch (error) {
      AgioUI.reportError("answerSharing", error);
      AgioUI.showMessage(el("main-message"), t("error.generic"), "error");
    }
    await refreshSharing();
  }

  /** Reads the detection, the missing-data accounts and the WoW state, then redraws. */
  async function refreshDetect() {
    try {
      const [nextDetect, missing, running] = await Promise.all([
        AgioUI.invoke("detect_state"),
        AgioUI.invoke("get_missing_data_accounts"),
        AgioUI.invoke("wow_running"),
      ]);
      detect = nextDetect;
      missingAccounts = missing;
      wowRunning = running;
      if (detect.state !== "needs-ruleset") pendingRuleset = null;
      renderAll();
    } catch (error) {
      AgioUI.reportError("refreshDetect", error);
      AgioUI.showMessage(el("main-message"), t("error.generic"), "error");
    }
  }

  async function refreshRuntime() {
    try {
      runtime = await AgioUI.invoke("get_runtime_status");
      renderAll();
    } catch (error) {
      AgioUI.reportError("refreshRuntime", error);
      AgioUI.showMessage(el("main-message"), t("error.generic"), "error");
    }
  }

  async function refreshAll() {
    await Promise.all([refreshDetect(), refreshRuntime(), refreshSharing()]);
  }

  /** One sync pass now. The result of the pass (ok or failed) is shown in the hero through `last`. */
  async function syncNow() {
    busy = true;
    AgioUI.showMessage(el("sync-message"), "");
    renderAll();
    try {
      const result = await AgioUI.invoke("sync_now");
      if (result.already_running) {
        AgioUI.showMessage(
          el("sync-message"),
          t("sync.already_running"),
          "warn",
        );
      } else if (!result.ok) {
        const errKey =
          addonMismatchKey(result.error, "error.addon_mismatch_") ||
          "error.generic";
        AgioUI.showMessage(el("sync-message"), t(errKey), "error");
      }
    } catch (error) {
      AgioUI.reportError("syncNow", error);
      AgioUI.showMessage(el("sync-message"), t("error.generic"), "error");
    } finally {
      busy = false;
      await refreshAll();
    }
  }

  async function saveRuleset() {
    if (!pendingRuleset) {
      // The button is disabled until a ruleset is picked; a click that gets through says so instead of doing nothing.
      AgioUI.showMessage(
        el("main-message"),
        t("house.needs_pick_hint"),
        "info",
      );
      return;
    }
    if (!detect || !detect.region || !detect.character_key) {
      AgioUI.reportError(
        "saveRuleset",
        new Error(
          "character not ready, state " + (detect ? detect.state : "none"),
        ),
      );
      AgioUI.showMessage(el("main-message"), t("error.generic"), "error");
      return;
    }
    try {
      await AgioUI.invoke("set_ruleset", {
        region: detect.region,
        characterKey: detect.character_key,
        ruleset: pendingRuleset,
      });
      pendingRuleset = null;
    } catch (error) {
      AgioUI.reportError("saveRuleset", error);
      AgioUI.showMessage(el("main-message"), t("error.generic"), "error");
    }
    await refreshAll();
  }

  async function useAndSync() {
    try {
      await AgioUI.invoke("set_manual_selection", {
        region: missingPick.region,
        ruleset: missingPick.ruleset,
        faction: missingPick.faction,
      });
    } catch (error) {
      AgioUI.reportError("useAndSync", error);
      AgioUI.showMessage(el("missing-message"), t("error.generic"), "error");
      return;
    }
    AgioUI.showMessage(el("missing-message"), "");
    await syncNow();
  }

  /** The Install button of the update line. The backend runs one install at a time; the result comes back as state. */
  async function installUpdate() {
    if (installingUpdate) return;
    installingUpdate = true;
    renderUpdate();
    try {
      await AgioUI.invoke("install_update");
    } catch (error) {
      AgioUI.reportError("installUpdate", error);
    } finally {
      installingUpdate = false;
      await refreshRuntime();
    }
  }

  /** Restores the newest good copy of the first account with missing data. Refused while WoW runs. */
  async function restoreNewest() {
    const message = el("banner-message");
    const accountId = missingAccounts[0];
    try {
      const accounts = await AgioUI.invoke("list_backups");
      const account = accounts.find((item) => item.account_id === accountId);
      if (!account || account.entries.length === 0) {
        AgioUI.showMessage(message, t("banner.no_copy"), "error");
        return;
      }
      const result = await AgioUI.invoke("restore_backup", {
        accountId,
        file: account.entries[0].file,
      });
      AgioUI.showMessage(message, result.message, result.ok ? "ok" : "error");
    } catch (error) {
      AgioUI.reportError("restoreNewest", error);
      AgioUI.showMessage(message, t("error.generic"), "error");
    }
    await refreshDetect();
  }

  async function toggleAutoSync() {
    const button = el("btn-auto");
    button.disabled = true;
    try {
      await AgioUI.invoke(
        runtime && runtime.running
          ? "stop_background_sync"
          : "start_background_sync",
      );
    } catch (error) {
      AgioUI.reportError("toggleAutoSync", error);
      AgioUI.showMessage(el("main-message"), t("error.generic"), "error");
    } finally {
      button.disabled = false;
      await refreshRuntime();
    }
  }

  /** Shows the Options view of this same window on `tab` (the gear, "Not right?" and the tray "Options…"). */
  function openOptions(tab) {
    window.AgioOptions.open(tab);
  }

  // First-time setup: four steps, shown until the player finishes them (settings.setup_done). After that the main
  // window works as before; re-detection keeps running in the background.
  const WIZARD_STEPS = 4;
  let setupDone = true;
  let wizStep = 1;
  /** True while a wizard action runs (save the house, sync, finish). */
  let wizBusy = false;
  /** The first sync of step 4: "idle", "running", "done", "failed", or "elsewhere" (another sync was running). */
  let wizSync = "idle";
  /** The error text the last failed first sync returned (the codes of `sync_now`), or null. */
  let wizSyncError = null;
  /** The ruleset picked in step 3 (the needs-ruleset card and the missing pickers share it). */
  let wizRuleset = null;
  /** Region and faction picked in step 3 when the character was not found. */
  let wizPick = { region: null, faction: null };

  const wizNeedsRuleset = () =>
    Boolean(detect && detect.state === "needs-ruleset");
  const wizMissing = () => Boolean(detect && detect.state === "missing");

  /** Step 3 can continue: a house is known, or the player has picked every required field. */
  function wizHouseReady() {
    if (!detect || !detect.addon_dir) return false;
    if (detect.state === "detected" || detect.state === "manual") return true;
    if (wizNeedsRuleset()) return Boolean(wizRuleset);
    if (wizMissing())
      return Boolean(wizRuleset && wizPick.region && wizPick.faction);
    return false;
  }

  function wizCanContinue() {
    if (wizStep === 2) return Boolean(detect && detect.addon_dir);
    if (wizStep === 3) return wizHouseReady();
    return true;
  }

  /**
   * The activation card (Options > General): a guest needs no key, and the key stays optional. The card always works;
   * it only says which mode this PC is in.
   */
  /** The last activation status read from the backend; the texts are drawn from it again on a language change. */
  let activationStatus = null;

  /** Draws the activation line and the notes only a guest needs. With no argument, it draws the last status read. */
  /** Whether this PC has no key: a guest, or a PC not registered yet (it becomes a guest). It sends no scans. */
  function noKeyPc() {
    return Boolean(
      activationStatus &&
      (activationStatus.guest || !activationStatus.activated),
    );
  }

  function renderActivationStatus(status) {
    if (status) activationStatus = status;
    if (!activationStatus) return;
    const noKey = noKeyPc();
    const guest = Boolean(activationStatus.guest);
    // The options view reads this to show its sharing switch off for a PC with no key.
    document.body.dataset.noKey = String(noKey);
    window.dispatchEvent(new Event("agio-activation-changed"));
    renderSharing();
    // Parts only a PC with no key needs (its limit, the note of the sharing switch) show for it alone; the sharing row
    // of the welcome step, which sends nothing for such a PC, is hidden for it.
    document.querySelectorAll("[data-no-key-only]").forEach((node) => {
      node.classList.toggle("hidden", !noKey);
    });
    document.querySelectorAll("[data-no-key-hidden]").forEach((node) => {
      node.classList.toggle("hidden", noKey);
    });
    const autosync = el("autosync-desc");
    if (autosync) {
      autosync.textContent = t(noKey ? "autosync.guest_desc" : "autosync.desc");
    }
    const line = el("activation-status");
    if (!line) return;
    line.textContent = t(
      guest
        ? "activation.guest_status"
        : activationStatus.activated
          ? "activation.key_status"
          : "activation.none_status",
    );
  }

  async function refreshActivationStatus() {
    try {
      const status = await AgioUI.invoke("get_activation_status");
      renderActivationStatus(status);
    } catch (error) {
      // The backend may not be ready yet. The page still works; the log holds the detail.
      AgioUI.reportError("activationStatus", error);
      const msg = el("wiz-activation-msg");
      if (msg) {
        msg.textContent = t("wizard.activation_status_unavailable");
        msg.className = "message warn";
        msg.classList.remove("hidden");
      }
    }
  }

  // The codes of activate_license (`ActivationError` in activation.rs) and the locale key each one shows.
  const ACTIVATION_ERROR_KEYS = {
    missing_key: "wizard.activation_missing_key",
    key_refused: "wizard.activation_error.key_refused",
    update_required: "wizard.activation_error.update_required",
    network: "wizard.activation_error.network",
    server: "wizard.activation_error.server",
    storage: "wizard.activation_error.storage",
  };
  /** The locale key for an activation error code. An unknown code shows the generic text; the log holds the detail. */
  function activationErrorKey(code) {
    return Object.prototype.hasOwnProperty.call(ACTIVATION_ERROR_KEYS, code)
      ? ACTIVATION_ERROR_KEYS[code]
      : "wizard.activation_error.unknown";
  }

  const activateBtn = el("btn-wiz-activate");
  if (activateBtn) {
    activateBtn.addEventListener("click", async () => {
      const input = el("wiz-activation-key");
      const msg = el("wiz-activation-msg");
      const key = input ? input.value.trim() : "";
      if (!key) {
        if (msg) {
          msg.textContent = t("wizard.activation_missing_key");
          msg.className = "message warn";
          msg.classList.remove("hidden");
        }
        return;
      }
      activateBtn.disabled = true;
      try {
        await AgioUI.invoke("activate_license", { activationKey: key });
        if (input) input.value = "";
        if (msg) {
          msg.textContent = t("wizard.activation_done");
          msg.className = "message ok";
          msg.classList.remove("hidden");
        }
        await refreshActivationStatus();
        await refreshRuntime();
      } catch (err) {
        activateBtn.disabled = false;
        AgioUI.reportError("activate_license", err);
        if (msg) {
          msg.textContent = t(activationErrorKey(String(err)));
          msg.className = "message err";
          msg.classList.remove("hidden");
        }
      }
      renderWizardButtons();
    });
  }

  /** The key of the hint that says why the step cannot continue yet, or null. */
  function wizHintKey() {
    if (wizStep === 2 && !wizCanContinue()) return "wizard.hint_folder";
    if (wizStep === 3 && !(detect && detect.addon_dir))
      return "wizard.hint_folder";
    if (wizStep === 3 && !wizHouseReady())
      return wizNeedsRuleset() ? "wizard.hint_ruleset" : "wizard.hint_pickers";
    if (wizStep === 4 && wizBusy) return "wizard.hint_sync_running";
    return null;
  }

  /** The step last drawn: a change of step slides the new panel in (none on the first paint). */
  let shownWizStep = 0;

  function renderWizard() {
    el("wizard").classList.toggle("hidden", setupDone);
    el("dashboard").classList.toggle("hidden", !setupDone);
    if (setupDone) return;
    el("wizard-count").textContent = t("wizard.step_of", {
      current: wizStep,
      total: WIZARD_STEPS,
    });
    for (const item of document.querySelectorAll("#wizard-steps li")) {
      const step = Number(item.dataset.step);
      item.classList.toggle("on", step === wizStep);
      item.classList.toggle("done", step < wizStep);
    }
    const changed = shownWizStep !== 0 && shownWizStep !== wizStep;
    for (const panel of document.querySelectorAll("[data-panel]")) {
      const on = Number(panel.dataset.panel) === wizStep;
      if (on && changed)
        AgioUI.enter(panel, wizStep < shownWizStep ? "back" : "forward");
      panel.classList.toggle("hidden", !on);
    }
    shownWizStep = wizStep;
    renderWizardFolder();
    renderWizardHouse();
    renderWizardSync();
    renderWizardButtons();
  }

  function renderWizardFolder() {
    const found = Boolean(detect && detect.addon_dir);
    el("wiz-folder-title").textContent = t(
      found ? "wizard.folder_found" : "wizard.folder_not_found",
    );
    el("wiz-folder-path").textContent = found
      ? detect.addon_dir
      : t("addon.not_found_hint");
    el("wiz-folder-icon").className = "badge-icon " + (found ? "ok" : "accent");
    const invalid = Boolean(detect && detect.chosen_invalid);
    el("wiz-folder-warning").textContent = invalid
      ? t(
          found
            ? "general.folder_chosen_invalid"
            : "general.folder_chosen_invalid_none",
        )
      : "";
    el("wiz-folder-warning").classList.toggle("hidden", !invalid);
    el("btn-wiz-folder-change").disabled = wizBusy;
    el("btn-wiz-folder-detect").disabled = wizBusy;
  }

  function renderWizardHouse() {
    const state = detect ? detect.state : null;
    const needs = wizNeedsRuleset();
    const missing = wizMissing();
    const bodyKey =
      state === "detected"
        ? "wizard.house_body_detected"
        : needs
          ? "wizard.house_body_ruleset"
          : "wizard.house_body_manual";
    el("wiz-house-body").textContent = t(bodyKey);
    el("wiz-house-character").textContent =
      detect && detect.character_name
        ? t("house.character", { name: detect.character_name })
        : "";
    el("wiz-house-tiles").classList.toggle("hidden", missing);
    el("wiz-house-region").textContent =
      detect && detect.region ? t("region." + detect.region) : "—";
    el("wiz-house-ruleset-tile").classList.toggle("hidden", needs);
    el("wiz-house-ruleset").textContent =
      detect && detect.ruleset ? t("ruleset." + detect.ruleset) : "—";
    el("wiz-house-faction").textContent =
      detect && detect.faction ? t("faction." + detect.faction) : "—";
    el("wiz-pickers").classList.toggle("hidden", !(needs || missing));
    el("wiz-col-region").classList.toggle("hidden", !missing);
    el("wiz-col-faction").classList.toggle("hidden", !missing);
    if (missing) {
      AgioUI.segment(
        el("wiz-regions"),
        "region",
        REGIONS,
        wizPick.region,
        (value) => {
          wizPick.region = value;
          renderWizard();
        },
        wizBusy,
      );
      AgioUI.segment(
        el("wiz-factions"),
        "faction",
        FACTIONS,
        wizPick.faction,
        (value) => {
          wizPick.faction = value;
          renderWizard();
        },
        wizBusy,
      );
    }
    if (needs || missing) {
      AgioUI.segment(
        el("wiz-rulesets"),
        "ruleset",
        RULESETS,
        wizRuleset,
        (value) => {
          wizRuleset = value;
          renderWizard();
        },
        wizBusy,
      );
    }
  }

  /**
   * The text of a failed first sync, from the error text of `sync_now`: an addon that is old or incomplete says so
   * (the player updates the addon), a connection failure keeps the connection text, any other failure the neutral one.
   */
  function wizSyncFailureKey(errText) {
    if (isAddonCause(errText)) return "wizard.sync_failed_addon";
    if (
      typeof errText === "string" &&
      errText.startsWith("HTTP transport error:")
    )
      return "wizard.sync_failed";
    return "error.generic";
  }

  function renderWizardSync() {
    el("wiz-progress").classList.toggle("hidden", wizSync !== "running");
    const key =
      wizSync === "done"
        ? "wizard.sync_done"
        : wizSync === "failed"
          ? wizSyncFailureKey(wizSyncError)
          : wizSync === "elsewhere"
            ? "sync.already_running"
            : null;
    const kind =
      wizSync === "failed" ? "error" : wizSync === "elsewhere" ? "warn" : "ok";
    AgioUI.showMessage(el("wiz-sync-result"), key ? t(key) : "", kind);
  }

  function renderWizardButtons() {
    const back = el("btn-wiz-back");
    back.classList.toggle("hidden", wizStep === 1);
    back.disabled = wizBusy;
    const next = el("btn-wiz-next");
    const last = wizStep === WIZARD_STEPS;
    next.classList.toggle("hidden", last);
    next.disabled = wizBusy || !wizCanContinue();
    const nextKey =
      wizStep === 1
        ? "wizard.start"
        : wizStep === 3 && (wizNeedsRuleset() || wizMissing())
          ? "wizard.save_next"
          : "wizard.next";
    next.textContent = t(nextKey);
    const finish = el("btn-wiz-finish");
    finish.classList.toggle("hidden", !(last && wizSync === "done"));
    finish.disabled = wizBusy;
    const retry = el("btn-wiz-retry");
    retry.classList.toggle(
      "hidden",
      !(last && (wizSync === "failed" || wizSync === "elsewhere")),
    );
    retry.disabled = wizBusy;
    const hintKey = wizHintKey();
    el("wizard-hint").textContent = hintKey ? t(hintKey) : "";
  }

  async function wizardBack() {
    if (wizBusy || wizStep === 1) return;
    wizStep -= 1;
    renderWizard();
  }

  async function wizardNext() {
    if (wizBusy || !wizCanContinue()) return;
    if (wizStep === 1 && noKeyPc()) {
      await registerWizardGuest();
      return;
    }
    if (wizStep === 1 || wizStep === 2) {
      wizStep += 1;
      renderWizard();
      return;
    }
    if (wizStep === 3) {
      if (wizNeedsRuleset() || wizMissing()) {
        await saveWizardHouse();
        return;
      }
      wizStep = 4;
      renderWizard();
      await runWizardSync();
    }
  }

  /**
   * "Empezar" of a PC with no key: the first contact with the Vault. The PC registers as a guest now, and the welcome
   * step moves on. A failed registration keeps the player on the welcome step with the reason.
   */
  async function registerWizardGuest() {
    wizBusy = true;
    renderWizard();
    try {
      await AgioUI.invoke("register_guest");
      wizStep = 2;
    } catch (error) {
      AgioUI.reportError("registerGuest", error);
      AgioUI.showMessage(
        el("wizard-message"),
        t("wizard.activation_error.network"),
        "error",
      );
    } finally {
      wizBusy = false;
      renderWizard();
      refreshActivationStatus();
    }
  }

  /** Saves the ruleset of the character, or the hand-picked house, then moves on to the first sync. */
  async function saveWizardHouse() {
    wizBusy = true;
    renderWizard();
    try {
      if (wizNeedsRuleset()) {
        await AgioUI.invoke("set_ruleset", {
          region: detect.region,
          characterKey: detect.character_key,
          ruleset: wizRuleset,
        });
      } else {
        await AgioUI.invoke("set_manual_selection", {
          region: wizPick.region,
          ruleset: wizRuleset,
          faction: wizPick.faction,
        });
      }
    } catch (error) {
      AgioUI.reportError("saveWizardHouse", error);
      AgioUI.showMessage(el("wizard-message"), t("error.generic"), "error");
      wizBusy = false;
      renderWizard();
      return;
    }
    wizBusy = false;
    await refreshDetect();
    wizStep = 4;
    renderWizard();
    await runWizardSync();
  }

  /** The first sync of the wizard. Shows progress, then "done" (type /reload) or "failed" (try again). */
  async function runWizardSync() {
    wizBusy = true;
    wizSync = "running";
    wizSyncError = null;
    renderWizard();
    try {
      const result = await AgioUI.invoke("sync_now");
      if (result.already_running) {
        wizSync = "elsewhere";
      } else {
        wizSync = result.ok ? "done" : "failed";
        wizSyncError = result.ok ? null : result.error || null;
      }
    } catch (error) {
      AgioUI.reportError("runWizardSync", error);
      wizSync = "failed";
    } finally {
      wizBusy = false;
      await refreshAll();
      renderWizard();
    }
  }

  async function wizardRetry() {
    if (wizBusy) return;
    await runWizardSync();
  }

  /** Writes the addon folder into the saved settings (the rest of the settings are kept as they are). */
  async function saveAddonFolder(path) {
    const settings = await AgioUI.invoke("load_settings");
    await AgioUI.invoke("save_settings", {
      settings: { ...settings, output_dir: path },
    });
  }

  async function wizardChangeFolder() {
    if (wizBusy) return;
    wizBusy = true;
    renderWizard();
    try {
      const result = await AgioUI.invoke("pick_addon_folder", {
        title: t("general.folder_picker_title"),
      });
      if (result.status === "chosen") {
        await saveAddonFolder(result.path);
        AgioUI.showMessage(el("wizard-message"), "");
      } else if (result.status === "invalid") {
        AgioUI.showMessage(
          el("wizard-message"),
          t("general.folder_invalid"),
          "error",
        );
      }
    } catch (error) {
      AgioUI.reportError("wizardChangeFolder", error);
      AgioUI.showMessage(el("wizard-message"), t("error.generic"), "error");
    } finally {
      wizBusy = false;
      await refreshDetect();
    }
  }

  async function wizardDetectAgain() {
    if (wizBusy) return;
    wizBusy = true;
    renderWizard();
    try {
      await saveAddonFolder("");
      AgioUI.showMessage(el("wizard-message"), "");
    } catch (error) {
      AgioUI.reportError("wizardDetectAgain", error);
      AgioUI.showMessage(el("wizard-message"), t("error.generic"), "error");
    } finally {
      wizBusy = false;
      await refreshDetect();
    }
  }

  const wizSharePricesBtn = el("wiz-share-prices");
  let wizSharePrices = true;
  function renderWizSharePrices() {
    if (!wizSharePricesBtn) return;
    wizSharePricesBtn.className = "switch" + (wizSharePrices ? " on" : "");
    wizSharePricesBtn.setAttribute("aria-checked", String(wizSharePrices));
  }
  if (wizSharePricesBtn) {
    AgioUI.invoke("load_settings")
      .then((settings) => {
        if (settings && typeof settings.share_price_updates === "boolean") {
          wizSharePrices = settings.share_price_updates;
        }
        renderWizSharePrices();
      })
      .catch((err) => AgioUI.reportError("loadWizSharePrices", err));
    wizSharePricesBtn.addEventListener("click", async () => {
      wizSharePrices = !wizSharePrices;
      renderWizSharePrices();
      try {
        const settings = await AgioUI.invoke("load_settings");
        await AgioUI.invoke("save_settings", {
          settings: { ...settings, share_price_updates: wizSharePrices },
        });
      } catch (err) {
        wizSharePrices = !wizSharePrices;
        renderWizSharePrices();
        AgioUI.reportError("saveWizSharePrices", err);
      }
    });
  }

  async function finishWizard() {
    if (wizBusy || wizSync !== "done") return;
    wizBusy = true;
    renderWizard();
    try {
      await AgioUI.invoke("set_setup_done");
      setupDone = true;
      await refreshSharing();
    } catch (error) {
      AgioUI.reportError("finishWizard", error);
      AgioUI.showMessage(el("wizard-message"), t("error.generic"), "error");
    } finally {
      wizBusy = false;
      renderAll();
    }
  }

  async function init() {
    let language = "es";
    try {
      const settings = await AgioUI.invoke("load_settings");
      language = settings.language || "es";
      setupDone = settings.setup_done === true;
    } catch (error) {
      AgioUI.reportError("init", error);
      AgioUI.showMessage(el("main-message"), t("error.generic"), "error");
    }
    await AgioUI.setLanguage(language);
    // Read after the locale is loaded: the activation line is drawn with its texts.
    refreshActivationStatus();
    window.AgioOptions.bind();
    AgioUI.bindTitlebar({
      onOptions: () => openOptions(null),
      onBack: () => window.AgioOptions.close(),
    });

    el("btn-sync").addEventListener("click", syncNow);
    el("btn-update-install").addEventListener("click", installUpdate);
    el("btn-needs-save").addEventListener("click", saveRuleset);
    el("btn-search").addEventListener("click", refreshDetect);
    el("btn-use-manual").addEventListener("click", useAndSync);
    el("btn-banner-restore").addEventListener("click", restoreNewest);
    el("btn-auto").addEventListener("click", toggleAutoSync);
    el("btn-share-keep").addEventListener("click", () => answerSharing(true));
    el("btn-share-off").addEventListener("click", () => answerSharing(false));
    el("btn-not-right").addEventListener("click", () => openOptions("auction"));
    el("btn-wiz-back").addEventListener("click", wizardBack);
    el("btn-wiz-next").addEventListener("click", wizardNext);
    el("btn-wiz-finish").addEventListener("click", finishWizard);
    el("btn-wiz-retry").addEventListener("click", wizardRetry);
    el("btn-wiz-folder-change").addEventListener("click", wizardChangeFolder);
    el("btn-wiz-folder-detect").addEventListener("click", wizardDetectAgain);

    // A language change in the options view reaches this window at once (and the tray, through the backend).
    await AgioUI.listen("language-changed", async (event) => {
      await AgioUI.setLanguage(event.payload);
      renderAll();
    });
    // The tray "Options..." item on a running window asks for the Options view on a tab.
    await AgioUI.listen(OPTIONS_EVENT, (event) =>
      openOptions(event.payload.tab),
    );
    // The update state changed (a newer version, a refused build, an install): read the runtime status at once.
    await AgioUI.listen("update-changed", () => refreshRuntime());
    // Back on the dashboard after the Options view: show the current state at once.
    document.addEventListener("pb:view", (event) => {
      if (event.detail === "main") refreshAll();
    });

    await refreshAll();
    // A window opened from the tray on the Options view: the start script says which view to show.
    if (
      window.AGIO_INITIAL_VIEW &&
      window.AGIO_INITIAL_VIEW.view === "options"
    ) {
      window.AgioOptions.open(window.AGIO_INITIAL_VIEW.tab, { animate: false });
    }
    setInterval(refreshRuntime, RUNTIME_POLL_MS);
    setInterval(refreshDetect, DETECT_POLL_MS);
    // Coming back from the tray: show the current state at once.
    window.addEventListener("focus", refreshAll);
  }

  init();
})();
