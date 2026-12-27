// Shared page code for the main and options windows: Tauri calls, locale strings, the custom title bar and small
// formatting helpers. Every visible string comes from desktop/ui/locales/<lang>.json through t(); none is written here.
(function () {
  "use strict";

  const tauri = window.__TAURI__;
  const invoke = tauri.core.invoke;
  // The language every missing text, and every locale file that cannot be loaded, falls back to. The languages the app
  // ships are listed once, in Rust (`i18n::LANGUAGES`): the window gets the one it shows from `get_language`.
  const FALLBACK_LANGUAGE = "en";

  let language = FALLBACK_LANGUAGE;
  let tag = FALLBACK_LANGUAGE;
  let strings = {};
  let fallback = {};

  /** Loads one locale file from the app bundle. */
  async function loadLocale(code) {
    const response = await fetch(`locales/${code}.json`);
    if (!response.ok) {
      throw new Error(
        `locale ${code} could not be loaded (${response.status})`,
      );
    }
    return response.json();
  }

  /** Loads a locale file. One that cannot be loaded is logged, and English is read in its place. */
  async function loadLocaleOrFallback(code) {
    try {
      return await loadLocale(code);
    } catch (err) {
      reportError("locale_load", err);
      return loadLocale(FALLBACK_LANGUAGE);
    }
  }

  /** Looks up a key in the active language, then English, then shows the key itself so a gap is visible. */
  function t(key, vars) {
    let text = strings[key] ?? fallback[key] ?? key;
    if (vars) {
      text = text.replace(/\{(\w+)\}/g, (match, name) =>
        Object.prototype.hasOwnProperty.call(vars, name)
          ? String(vars[name])
          : match,
      );
    }
    return text;
  }

  /** Fills every element marked with data-i18n* attributes in `root`. */
  function applyTranslations(root = document) {
    root.querySelectorAll("[data-i18n]").forEach((node) => {
      node.textContent = t(node.dataset.i18n);
    });
    root.querySelectorAll("[data-i18n-aria-label]").forEach((node) => {
      node.setAttribute("aria-label", t(node.dataset.i18nAriaLabel));
    });
    root.querySelectorAll("[data-i18n-title]").forEach((node) => {
      node.setAttribute("title", t(node.dataset.i18nTitle));
    });
    root.querySelectorAll("[data-i18n-placeholder]").forEach((node) => {
      node.setAttribute("placeholder", t(node.dataset.i18nPlaceholder));
    });
  }

  /** Sets the page language from Rust: its code (the locale file) and its BCP 47 tag (`<html lang>` and the formatters). */
  async function setLanguage(code, languageTag) {
    language = code || FALLBACK_LANGUAGE;
    tag = languageTag || language;
    strings = await loadLocaleOrFallback(language);
    fallback =
      language === FALLBACK_LANGUAGE
        ? strings
        : await loadLocaleOrFallback(FALLBACK_LANGUAGE);
    document.documentElement.lang = tag;
    applyTranslations();
  }

  function currentLanguage() {
    return language;
  }

  /** Reports a caught error to the app log. The page keeps working; the log holds the detail. */
  function reportError(context, error) {
    const message = String(error);
    // The app log is the only record. If the log call itself fails, the console is the last place left to say so.
    invoke("report_ui_error", { context, message }).catch((logError) => {
      console.error("report_ui_error failed", logError);
    });
  }

  /** Calls a Tauri command. The error is rethrown: every caller reports it with `reportError` and shows it. */
  function call(command, args) {
    return invoke(command, args);
  }

  /** Shows a message in an element (`error`, `info` or `ok`), or hides it when the text is empty. */
  /** Plays the CSS entrance animation again on `element` (none on first paint: only when the page asks for it). */
  function enter(element, direction = "forward") {
    element.classList.remove("enter", "enter-back");
    void element.offsetWidth;
    element.classList.add(direction === "back" ? "enter-back" : "enter");
  }

  /** Briefly highlights `element` when its content changes (the hero status and the item count). */
  function flash(element) {
    element.classList.remove("flash");
    void element.offsetWidth;
    element.classList.add("flash");
  }

  /** Shows a message with a fade-in, or fades it out and hides it when `text` is empty. */
  function showMessage(element, text, kind = "error") {
    clearTimeout(element.leaveTimer);
    if (text) {
      element.className = "message " + kind;
      element.textContent = text;
      enter(element);
      return;
    }
    if (element.classList.contains("hidden")) return;
    element.classList.add("leaving");
    element.leaveTimer = setTimeout(() => {
      element.className = "message hidden";
      element.textContent = "";
    }, 180);
  }

  /**
   * The one view on screen: "main" (dashboard or wizard) or "options". The sections carry `data-view`. With `animate`
   * the view that leaves fades out over the view that arrives (which fades and slides in); without it, the switch is
   * at once (the start pass). The title bar shows the gear on the main view and a back arrow on the options view.
   */
  function showView(name, { animate = true } = {}) {
    const target = name === "options" ? "options" : "main";
    document.documentElement.style.setProperty(
      "--titlebar-h",
      document.querySelector(".titlebar").offsetHeight + "px",
    );
    for (const view of document.querySelectorAll(".view[data-view]")) {
      const on = view.dataset.view === target;
      if (on) {
        const wasHidden = view.classList.contains("hidden");
        view.classList.remove("hidden", "view-leaving");
        if (wasHidden && animate) enter(view);
      } else if (animate && !view.classList.contains("hidden")) {
        view.classList.add("view-leaving");
        const finishLeave = () => {
          clearTimeout(view.leaveTimer);
          // Shown again in the meantime: keep it on screen.
          if (view.dataset.view === document.body.dataset.view) return;
          view.classList.remove("view-leaving");
          view.classList.add("hidden");
        };
        clearTimeout(view.leaveTimer);
        view.leaveTimer = setTimeout(finishLeave, 240);
        view.addEventListener("animationend", finishLeave, { once: true });
      } else {
        view.classList.remove("view-leaving");
        view.classList.add("hidden");
      }
    }
    document.body.dataset.view = target;
    document
      .getElementById("btn-options")
      .classList.toggle("hidden", target === "options");
    document
      .getElementById("btn-options-back")
      .classList.toggle("hidden", target !== "options");
    const appName = document.getElementById("app-name");
    const appNameKey =
      window.AGIO_CHANNEL === "dev"
        ? "titlebar.app_name_dev"
        : "titlebar.app_name";
    const key = target === "options" ? "options.title" : appNameKey;
    appName.setAttribute("data-i18n", key);
    appName.textContent = t(key);
    document.dispatchEvent(new CustomEvent("pb:view", { detail: target }));
  }

  /** Relative time for a Unix time in seconds, in the page language (for example "12 minutes ago"). */
  function relativeTime(unixSeconds) {
    const diff = unixSeconds - Date.now() / 1000;
    const formatter = new Intl.RelativeTimeFormat(tag, { numeric: "auto" });
    const abs = Math.abs(diff);
    if (abs < 60) return formatter.format(Math.round(diff), "second");
    if (abs < 3600) return formatter.format(Math.round(diff / 60), "minute");
    if (abs < 86400) return formatter.format(Math.round(diff / 3600), "hour");
    return formatter.format(Math.round(diff / 86400), "day");
  }

  /** Date and time for a Unix time in seconds, in the page language. */
  function formatDateTime(unixSeconds) {
    return new Date(unixSeconds * 1000).toLocaleString(tag, {
      dateStyle: "medium",
      timeStyle: "short",
    });
  }

  /** Wires the title bar buttons of the window: the gear opens Options, the back arrow leaves it. */
  function bindTitlebar({ onOptions, onBack } = {}) {
    const win = tauri.window.getCurrentWindow();
    const minimize = document.getElementById("btn-min");
    const close = document.getElementById("btn-close");
    if (minimize) {
      minimize.addEventListener("click", () => {
        win.minimize().catch((error) => reportError("minimize", error));
      });
    }
    if (close) {
      close.addEventListener("click", () => {
        win.close().catch((error) => reportError("close", error));
      });
    }
    const gear = document.getElementById("btn-options");
    if (gear && onOptions) {
      gear.addEventListener("click", onOptions);
    }
    const back = document.getElementById("btn-options-back");
    if (back && onBack) {
      back.addEventListener("click", onBack);
    }
  }

  /**
   * Builds a segmented control in `container`. `prefix` is either a key prefix (`region` gives `region.us`) or a map
   * from each value to its full key. `onPick` receives the chosen value; `disabled` locks every option.
   */
  function segment(
    container,
    prefix,
    values,
    selected,
    onPick,
    disabled = false,
  ) {
    const keyOf =
      typeof prefix === "string"
        ? (value) => prefix + "." + value
        : (value) => prefix[value];
    let thumb = container.querySelector(":scope > .seg-thumb");
    if (!thumb) {
      thumb = document.createElement("span");
      thumb.className = "seg-thumb";
      thumb.setAttribute("aria-hidden", "true");
      if (typeof ResizeObserver !== "undefined") {
        // Keeps the thumb on the selected option when the window is resized; a resize does not slide it.
        new ResizeObserver(() => placeThumb(container, false)).observe(
          container,
        );
      }
    }
    container.replaceChildren(
      thumb,
      ...values.map((value) => {
        const button = document.createElement("button");
        button.type = "button";
        button.className = "seg-btn" + (value === selected ? " on" : "");
        button.textContent = t(keyOf(value));
        button.setAttribute("aria-pressed", String(value === selected));
        button.disabled = disabled;
        button.addEventListener("click", () => onPick(value));
        return button;
      }),
    );
    placeThumb(container, true);
  }

  /** Moves the selection thumb of a segmented control onto its selected option (sliding when `slide` is true). */
  function placeThumb(container, slide) {
    const thumb = container.querySelector(":scope > .seg-thumb");
    const on = container.querySelector(":scope > .seg-btn.on");
    if (!thumb) return;
    if (!on || !on.offsetWidth) {
      thumb.classList.add("hidden");
      return;
    }
    thumb.classList.remove("hidden");
    const first = !thumb.dataset.placed;
    if (first || !slide) thumb.classList.add("instant");
    thumb.style.left = on.offsetLeft + "px";
    thumb.style.top = on.offsetTop + "px";
    thumb.style.width = on.offsetWidth + "px";
    thumb.style.height = on.offsetHeight + "px";
    if (first || !slide) {
      void thumb.offsetWidth;
      thumb.classList.remove("instant");
    }
    thumb.dataset.placed = "1";
  }

  window.AgioUI = {
    invoke: call,
    listen: (event, handler) => tauri.event.listen(event, handler),
    t,
    setLanguage,
    currentLanguage,
    reportError,
    showMessage,
    relativeTime,
    formatDateTime,
    bindTitlebar,
    enter,
    flash,
    showView,
    segment,
  };
})();
