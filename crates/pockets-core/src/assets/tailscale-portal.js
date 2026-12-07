(() => {
  const main = document.querySelector("main");
  const shell = document.getElementById("pocket-shell");
  const shellSwitcherBtn = document.getElementById("shell-switcher-btn");
  const shellFullscreen = document.getElementById("shell-fullscreen");
  const shellMore = document.getElementById("shell-more");
  const shellPullZone = document.getElementById("shell-pull-zone");
  const shellScrim = document.getElementById("shell-scrim");
  const shellSwitcher = document.getElementById("shell-switcher");
  const shellSwitcherAll = document.getElementById("shell-switcher-all");
  const shellToggleStopped = document.getElementById("shell-toggle-stopped");
  const shellMoreMenu = document.getElementById("shell-more-menu");
  const actionReload = document.getElementById("shell-action-reload");
  const actionOpen = document.getElementById("shell-action-open");
  const actionCopy = document.getElementById("shell-action-copy");
  const shellToast = document.getElementById("shell-toast");
  const shellFrameHost = document.getElementById("shell-frame-host");

  if (
    !main ||
    !shell ||
    !shellSwitcherBtn ||
    !shellFullscreen ||
    !shellMore ||
    !shellPullZone ||
    !shellScrim ||
    !shellSwitcher ||
    !shellSwitcherAll ||
    !shellToggleStopped ||
    !shellMoreMenu ||
    !actionReload ||
    !actionOpen ||
    !actionCopy ||
    !shellToast ||
    !shellFrameHost
  ) {
    return;
  }

  const FS_STORAGE_PREFIX = "pockets.portal.fullscreen.";
  const SHOW_STOPPED_STORAGE_KEY = "pockets.portal.showStopped";

  /** @type {Map<string, { slug: string, name: string, url: string }>} */
  const entriesBySlug = new Map();
  const cards = document.querySelectorAll("a.card[data-pocket-slug]");
  for (const card of cards) {
    const slug = (card.getAttribute("data-pocket-slug") || "").trim();
    const name = (card.getAttribute("data-pocket-name") || slug).trim();
    const url = card.getAttribute("href") || "";
    if (!slug || !url) continue;
    const entry = { slug, name, url };
    entriesBySlug.set(slug.toLowerCase(), entry);

    card.addEventListener("click", (event) => {
      if (isModifiedClick(event)) return;
      event.preventDefault();
      openPocket(entry, { pushHistory: true });
    });
  }

  /** @type {string | null} */
  let activeSlug = null;
  /** @type {"switcher" | "more" | null} */
  let openOverlay = null;
  /** @type {number | null} */
  let toastTimer = null;

  function isModifiedClick(event) {
    return (
      event.defaultPrevented ||
      event.button !== 0 ||
      event.metaKey ||
      event.ctrlKey ||
      event.shiftKey ||
      event.altKey
    );
  }

  function readFullscreenPref(slug) {
    try {
      return window.localStorage.getItem(FS_STORAGE_PREFIX + slug) === "1";
    } catch {
      return false;
    }
  }

  function writeFullscreenPref(slug, enabled) {
    try {
      window.localStorage.setItem(
        FS_STORAGE_PREFIX + slug,
        enabled ? "1" : "0",
      );
    } catch {
      // Storage unavailable (private browsing / sandboxed context).
    }
  }

  function setFullscreen(enabled, { persist, restoreFocus, showHint = false }) {
    resetPullVisuals();
    if (enabled) {
      closeOverlays({ restoreFocus: false });
      shell.classList.add("is-fullscreen");
      shellPullZone.hidden = false;
      if (showHint) {
        showToast("Pull top handle down to show bar");
      }
    } else {
      shell.classList.remove("is-fullscreen");
      shellPullZone.hidden = true;
      if (restoreFocus) {
        shellFullscreen.focus();
      }
    }
    if (persist && activeSlug) {
      writeFullscreenPref(activeSlug, enabled);
    }
  }

  function getFocusableItems(container) {
    return Array.from(
      container.querySelectorAll(
        'button:not([disabled]), a[href]:not([aria-disabled="true"])',
      ),
    );
  }

  function closeOverlays({ restoreFocus }) {
    const previous = openOverlay;
    openOverlay = null;
    shellSwitcher.hidden = true;
    shellMoreMenu.hidden = true;
    shellScrim.hidden = true;
    shellSwitcherBtn.setAttribute("aria-expanded", "false");
    shellMore.setAttribute("aria-expanded", "false");

    if (restoreFocus) {
      if (previous === "switcher") {
        shellSwitcherBtn.focus();
      } else if (previous === "more") {
        shellMore.focus();
      }
    }
  }

  function toggleOverlay(kind, { moveFocus = false } = {}) {
    if (openOverlay === kind) {
      closeOverlays({ restoreFocus: moveFocus });
      return;
    }
    closeOverlays({ restoreFocus: false });
    openOverlay = kind;
    shellScrim.hidden = false;

    const panel = kind === "switcher" ? shellSwitcher : shellMoreMenu;
    const trigger = kind === "switcher" ? shellSwitcherBtn : shellMore;
    panel.hidden = false;
    trigger.setAttribute("aria-expanded", "true");

    if (moveFocus) {
      const items = getFocusableItems(panel);
      if (items.length > 0) {
        items[0].focus();
      }
    }
  }

  function showToast(message) {
    shellToast.textContent = message;
    shellToast.hidden = false;
    if (toastTimer !== null) {
      window.clearTimeout(toastTimer);
    }
    toastTimer = window.setTimeout(() => {
      shellToast.hidden = true;
      toastTimer = null;
    }, 1800);
  }

  function canCopy() {
    return Boolean(
      (navigator.clipboard &&
        typeof navigator.clipboard.writeText === "function") ||
      (typeof document.queryCommandSupported === "function" &&
        document.queryCommandSupported("copy")),
    );
  }

  if (!canCopy()) {
    actionCopy.hidden = true;
  }

  async function copyUrl(url) {
    if (
      navigator.clipboard &&
      typeof navigator.clipboard.writeText === "function"
    ) {
      try {
        await navigator.clipboard.writeText(url);
        showToast("Link copied");
        return;
      } catch {
        // Fall through to execCommand fallback.
      }
    }
    try {
      const ta = document.createElement("textarea");
      ta.value = url;
      ta.setAttribute("readonly", "");
      ta.style.position = "fixed";
      ta.style.top = "-9999px";
      ta.style.opacity = "0";
      document.body.appendChild(ta);
      ta.select();
      const copied = document.execCommand("copy");
      document.body.removeChild(ta);
      if (copied) {
        showToast("Link copied");
      }
    } catch {
      // Clipboard unavailable.
    }
  }

  function mountFrame(entry) {
    const iframe = document.createElement("iframe");
    iframe.className = "shell-frame";
    iframe.title = entry.name;
    iframe.setAttribute("referrerpolicy", "no-referrer");
    iframe.setAttribute("allow", "fullscreen; clipboard-write");
    iframe.src = entry.url;
    shellFrameHost.replaceChildren(iframe);
  }

  function updateSwitcherCurrent(slugLower) {
    const rows = shellSwitcher.querySelectorAll("[data-switch-slug]");
    for (const row of rows) {
      const rowSlug = (
        row.getAttribute("data-switch-slug") || ""
      ).toLowerCase();
      const isCurrent = rowSlug === slugLower;
      row.setAttribute("aria-checked", isCurrent ? "true" : "false");
      row.classList.toggle("is-current", isCurrent);
    }
  }

  function openPocket(entry, { pushHistory, reuseExistingFrame = false }) {
    const slugLower = entry.slug.toLowerCase();
    closeOverlays({ restoreFocus: false });
    activeSlug = slugLower;

    actionOpen.setAttribute("href", entry.url);
    updateSwitcherCurrent(slugLower);

    const existingFrame = shellFrameHost.querySelector("iframe.shell-frame");
    if (
      !reuseExistingFrame ||
      !existingFrame ||
      existingFrame.getAttribute("src") !== entry.url
    ) {
      mountFrame(entry);
    }

    shell.hidden = false;
    main.hidden = true;
    document.body.classList.add("shell-open");
    document.title = `${entry.name} — Pockets`;

    const wantFullscreen = readFullscreenPref(slugLower);
    setFullscreen(wantFullscreen, { persist: false, restoreFocus: false });

    if (pushHistory) {
      const targetHash = `#pocket/${encodeURIComponent(entry.slug)}`;
      const cleanUrl = `${window.location.pathname}${targetHash}`;
      if (window.location.hash !== targetHash || window.location.search) {
        window.history.pushState({ pocket: entry.slug }, "", cleanUrl);
      }
    }
  }

  function closePocket({ updateHistory }) {
    closeOverlays({ restoreFocus: false });
    resetPullVisuals();
    activeSlug = null;
    shellFrameHost.replaceChildren();
    shell.classList.remove("is-fullscreen");
    shellPullZone.hidden = true;
    shell.hidden = true;
    main.hidden = false;
    document.body.classList.remove("shell-open");
    document.title = "Pockets";

    if (
      updateHistory &&
      (window.location.hash.startsWith("#pocket/") ||
        window.location.search.includes("pocket="))
    ) {
      window.history.replaceState(null, "", "/");
    }
  }

  function parseRequestedSlug() {
    const hash = window.location.hash || "";
    if (hash.startsWith("#pocket/")) {
      const raw = hash.slice("#pocket/".length).split(/[/?#]/)[0];
      if (raw) {
        try {
          return decodeURIComponent(raw).toLowerCase();
        } catch {
          return raw.toLowerCase();
        }
      }
    }
    try {
      const params = new URLSearchParams(window.location.search);
      const q = params.get("pocket");
      if (q) return q.trim().toLowerCase();
    } catch {
      // Ignore malformed query strings.
    }
    return null;
  }

  function syncFromLocation({ initial = false } = {}) {
    const slug = parseRequestedSlug();
    if (slug) {
      const entry = entriesBySlug.get(slug);
      if (entry) {
        if (activeSlug !== slug) {
          openPocket(entry, {
            pushHistory: false,
            reuseExistingFrame: initial,
          });
        }
        return;
      }
      closePocket({ updateHistory: true });
      return;
    }
    if (activeSlug !== null) {
      closePocket({ updateHistory: false });
    }
  }

  // Pockets logo button -> toggle Pocket switcher (which includes "All pockets" home link)
  shellSwitcherBtn.addEventListener("click", (event) => {
    toggleOverlay("switcher", { moveFocus: event.detail === 0 });
  });

  // Switcher rows -> switch to selected running Pocket
  const switchRows = shellSwitcher.querySelectorAll(
    "button[data-switch-slug]:not([disabled])",
  );
  for (const row of switchRows) {
    row.addEventListener("click", () => {
      const slug = (row.getAttribute("data-switch-slug") || "").toLowerCase();
      const entry = entriesBySlug.get(slug);
      if (!entry) return;
      if (activeSlug === slug) {
        closeOverlays({ restoreFocus: false });
      } else {
        openPocket(entry, { pushHistory: true });
      }
    });
  }

  function readShowStoppedPref() {
    try {
      return window.localStorage.getItem(SHOW_STOPPED_STORAGE_KEY) !== "0";
    } catch {
      return true;
    }
  }

  function writeShowStoppedPref(show) {
    try {
      window.localStorage.setItem(SHOW_STOPPED_STORAGE_KEY, show ? "1" : "0");
    } catch {
      // Storage unavailable.
    }
  }

  let showStopped = readShowStoppedPref();

  function applyShowStopped() {
    shellSwitcher.classList.toggle("hide-stopped", !showStopped);
    shellToggleStopped.setAttribute(
      "aria-checked",
      showStopped ? "true" : "false",
    );
  }

  applyShowStopped();

  // Switcher "All pockets" footer -> return to launcher list
  shellSwitcherAll.addEventListener("click", (event) => {
    if (isModifiedClick(event)) return;
    event.preventDefault();
    closePocket({ updateHistory: true });
  });

  // Switcher "Stopped" toggle opposite All pockets -> hide/show stopped Pockets
  shellToggleStopped.addEventListener("click", () => {
    showStopped = !showStopped;
    writeShowStoppedPref(showStopped);
    applyShowStopped();
  });

  // Start / Stop controls on the All Pockets launcher screen
  const controlButtons = document.querySelectorAll(
    "button.card-control[data-control-slug][data-control-action]",
  );
  for (const btn of controlButtons) {
    btn.addEventListener("click", async (event) => {
      event.preventDefault();
      event.stopPropagation();
      const slug = (btn.getAttribute("data-control-slug") || "").trim();
      const action = (btn.getAttribute("data-control-action") || "").trim();
      if (!slug || (action !== "start" && action !== "stop")) return;

      const originalLabel = btn.textContent || "";
      btn.disabled = true;
      btn.setAttribute("aria-busy", "true");
      btn.textContent = action === "start" ? "Starting…" : "Stopping…";

      try {
        const tokenMeta = document.querySelector(
          'meta[name="pockets-portal-token"]',
        );
        const portalToken = tokenMeta
          ? (tokenMeta.getAttribute("content") || "").trim()
          : "";
        const reqHeaders = { "X-Pockets-Portal": "1" };
        if (portalToken) {
          reqHeaders["X-Pockets-Portal-Token"] = portalToken;
        }
        const resp = await window.fetch(
          `/_control/${encodeURIComponent(slug)}/${action}`,
          {
            method: "POST",
            headers: reqHeaders,
          },
        );
        let payload = null;
        try {
          payload = await resp.json();
        } catch {
          payload = null;
        }
        if (!resp.ok || !payload || !payload.ok) {
          const msg =
            (payload && typeof payload.error === "string" && payload.error) ||
            `Could not ${action} Pocket.`;
          throw new Error(msg);
        }
        window.location.reload();
      } catch (err) {
        btn.disabled = false;
        btn.removeAttribute("aria-busy");
        btn.textContent = originalLabel;
        const message =
          err instanceof Error && err.message
            ? err.message
            : `Could not ${action} Pocket.`;
        showToast(message);
      }
    });
  }

  // Full screen button -> hide top bar; pull down from top edge to reveal it again
  shellFullscreen.addEventListener("click", () => {
    setFullscreen(true, { persist: true, restoreFocus: false, showHint: true });
  });

  // Pull-down gesture on the top-edge grabber slides the Pockets bar itself
  // down from under the status bar; releasing past the threshold snaps it open,
  // while pushing back up lets it slide back out of view.
  const BAR_PULL_HEIGHT = 44;
  const PULL_SNAP_THRESHOLD = 24;

  let pullStartY = null;
  let pullStartX = null;
  let pullDeltaY = 0;

  function resetPullVisuals() {
    pullStartY = null;
    pullStartX = null;
    pullDeltaY = 0;
    shell.classList.remove("is-pulling");
    shellPullZone.classList.remove("is-pulling");
    shell.style.removeProperty("--pull-dy");
  }

  function startPull(x, y) {
    if (!shell.classList.contains("is-fullscreen")) {
      resetPullVisuals();
      return;
    }
    pullStartX = x;
    pullStartY = y;
    pullDeltaY = 0;
    shellPullZone.classList.add("is-pulling");
  }

  function updatePull(x, y) {
    if (pullStartY === null || !shell.classList.contains("is-fullscreen")) {
      return false;
    }
    const dy = y - pullStartY;
    const dx = Math.abs(x - (pullStartX || 0));
    if (dx > 80 && dy < 24) {
      resetPullVisuals();
      return false;
    }
    const clamped = Math.max(0, Math.min(BAR_PULL_HEIGHT, dy));
    pullDeltaY = Math.max(0, dy);
    if (clamped > 0) {
      shell.classList.add("is-pulling");
      shell.style.setProperty("--pull-dy", `${Math.round(clamped)}px`);
      return true;
    }
    shell.classList.remove("is-pulling");
    shell.style.removeProperty("--pull-dy");
    return false;
  }

  function commitPull() {
    const shouldReveal = pullDeltaY >= PULL_SNAP_THRESHOLD;
    resetPullVisuals();
    if (shouldReveal) {
      setFullscreen(false, { persist: true, restoreFocus: false });
    }
  }

  shellPullZone.addEventListener(
    "touchstart",
    (event) => {
      if (event.touches.length !== 1) {
        resetPullVisuals();
        return;
      }
      const touch = event.touches[0];
      startPull(touch.clientX, touch.clientY);
    },
    { passive: true },
  );
  shellPullZone.addEventListener(
    "touchmove",
    (event) => {
      if (event.touches.length !== 1 || pullStartY === null) return;
      const touch = event.touches[0];
      const active = updatePull(touch.clientX, touch.clientY);
      if (active && event.cancelable) {
        event.preventDefault();
      }
    },
    { passive: false },
  );
  shellPullZone.addEventListener(
    "touchend",
    (event) => {
      if (pullStartY === null) return;
      if (event.changedTouches.length === 1) {
        const touch = event.changedTouches[0];
        updatePull(touch.clientX, touch.clientY);
      }
      commitPull();
    },
    { passive: true },
  );
  shellPullZone.addEventListener("touchcancel", resetPullVisuals, {
    passive: true,
  });

  // Mouse/pointer fallback for pulling down from the top handle on desktop
  shellPullZone.addEventListener("pointerdown", (event) => {
    if (event.pointerType === "touch") return;
    startPull(event.clientX, event.clientY);
  });
  window.addEventListener("pointermove", (event) => {
    if (event.pointerType === "touch" || pullStartY === null) return;
    updatePull(event.clientX, event.clientY);
  });
  window.addEventListener("pointerup", (event) => {
    if (event.pointerType === "touch" || pullStartY === null) return;
    updatePull(event.clientX, event.clientY);
    commitPull();
  });
  window.addEventListener("pointercancel", (event) => {
    if (event.pointerType === "touch") return;
    resetPullVisuals();
  });

  // More menu button & actions
  shellMore.addEventListener("click", (event) => {
    toggleOverlay("more", { moveFocus: event.detail === 0 });
  });

  actionReload.addEventListener("click", (event) => {
    closeOverlays({ restoreFocus: event.detail === 0 });
    if (!activeSlug) return;
    const entry = entriesBySlug.get(activeSlug);
    if (entry) {
      mountFrame(entry);
    }
  });

  actionOpen.addEventListener("click", () => {
    closeOverlays({ restoreFocus: false });
  });

  actionCopy.addEventListener("click", (event) => {
    const entry = activeSlug ? entriesBySlug.get(activeSlug) : null;
    closeOverlays({ restoreFocus: event.detail === 0 });
    if (entry) {
      void copyUrl(entry.url);
    }
  });

  // Scrim closes any open menu
  shellScrim.addEventListener("click", () => {
    closeOverlays({ restoreFocus: false });
  });

  // Keyboard navigation, focus trapping, and Escape handling
  window.addEventListener("keydown", (event) => {
    if (activeSlug === null) return;

    if (openOverlay !== null) {
      const panel = openOverlay === "switcher" ? shellSwitcher : shellMoreMenu;
      const items = getFocusableItems(panel);

      if (event.key === "Escape") {
        event.preventDefault();
        closeOverlays({ restoreFocus: true });
        return;
      }

      if (event.key === "Tab" && items.length > 0) {
        event.preventDefault();
        const idx = items.indexOf(document.activeElement);
        const next = event.shiftKey
          ? idx <= 0
            ? items.length - 1
            : idx - 1
          : idx < 0 || idx >= items.length - 1
            ? 0
            : idx + 1;
        items[next].focus();
        return;
      }

      if (
        (event.key === "ArrowDown" ||
          event.key === "ArrowUp" ||
          event.key === "Home" ||
          event.key === "End") &&
        items.length > 0
      ) {
        event.preventDefault();
        const idx = items.indexOf(document.activeElement);
        let next = 0;
        if (event.key === "ArrowDown") {
          next = idx < 0 || idx >= items.length - 1 ? 0 : idx + 1;
        } else if (event.key === "ArrowUp") {
          next = idx <= 0 ? items.length - 1 : idx - 1;
        } else if (event.key === "End") {
          next = items.length - 1;
        }
        items[next].focus();
        return;
      }
      return;
    }

    if (event.key === "Escape") {
      if (shell.classList.contains("is-fullscreen")) {
        event.preventDefault();
        setFullscreen(false, { persist: true, restoreFocus: true });
      } else {
        event.preventDefault();
        closePocket({ updateHistory: true });
      }
    }
  });

  window.addEventListener("popstate", () => syncFromLocation());
  window.addEventListener("hashchange", () => syncFromLocation());

  syncFromLocation({ initial: true });
})();
