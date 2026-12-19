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
  const shellFrameState = document.getElementById("shell-frame-state");
  const shellStateTitle = document.getElementById("shell-state-title");
  const shellStateMessage = document.getElementById("shell-state-message");
  const shellStateUrl = document.getElementById("shell-state-url");
  const shellStateActions = document.getElementById("shell-state-actions");
  const shellStateOpen = document.getElementById("shell-state-open");
  const shellStateRetry = document.getElementById("shell-state-retry");
  const shellStateHome = document.getElementById("shell-state-home");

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
  const FRAME_LOAD_TIMEOUT_MS = 12000;

  function isLoopbackOrIpHost(hostname) {
    const host = (hostname || "").toLowerCase().replace(/^\[|\]$/g, "");
    if (
      !host ||
      host === "localhost" ||
      host === "127.0.0.1" ||
      host === "::1" ||
      host.endsWith(".localhost")
    ) {
      return true;
    }
    if (/^\d{1,3}(?:\.\d{1,3}){3}$/.test(host)) {
      return true;
    }
    return host.includes(":");
  }

  function parsePortNumber(raw) {
    if (!raw || !/^\d+$/.test(String(raw).trim())) return null;
    const num = Number.parseInt(String(raw).trim(), 10);
    return num >= 1 && num <= 65535 ? num : null;
  }

  function resolvePocketUrl(rawHref, portAttr, loc) {
    const currentLoc = loc || window.location;
    const isHttpsPage = currentLoc.protocol === "https:";
    let parsed = null;
    if (rawHref) {
      try {
        parsed = new URL(rawHref, currentLoc.origin);
      } catch {
        parsed = null;
      }
    }

    const explicitPort =
      parsePortNumber(portAttr) ||
      (parsed ? parsePortNumber(parsed.port) : null);

    if (isHttpsPage) {
      if (
        parsed &&
        parsed.protocol === "https:" &&
        !isLoopbackOrIpHost(parsed.hostname) &&
        parsed.origin !== currentLoc.origin
      ) {
        return { ok: true, url: parsed.toString(), message: "" };
      }
      if (
        explicitPort &&
        explicitPort !== 443 &&
        currentLoc.hostname &&
        !isLoopbackOrIpHost(currentLoc.hostname)
      ) {
        return {
          ok: true,
          url: `https://${currentLoc.hostname}:${explicitPort}/`,
          message: "",
        };
      }
      return {
        ok: false,
        url: rawHref || "",
        message:
          "This Pocket resolved to an insecure or unreachable URL for an HTTPS Tailscale session. Open it directly instead.",
      };
    }

    if (
      parsed &&
      (parsed.protocol === "https:" || parsed.protocol === "http:")
    ) {
      return { ok: true, url: parsed.toString(), message: "" };
    }
    if (explicitPort && currentLoc.hostname) {
      return {
        ok: true,
        url: `${currentLoc.protocol}//${currentLoc.hostname}:${explicitPort}/`,
        message: "",
      };
    }
    return {
      ok: false,
      url: rawHref || "",
      message: "Could not resolve a valid URL for this Pocket.",
    };
  }

  /** @type {Map<string, { slug: string, id: string, name: string, port: number | null, url: string, urlOk: boolean, urlError: string }>} */
  const entriesBySlug = new Map();
  /** @type {Map<string, { slug: string, id: string, name: string, port: number | null, url: string, urlOk: boolean, urlError: string }>} */
  const entriesById = new Map();
  const cards = document.querySelectorAll("a.card[data-pocket-slug]");
  for (const card of cards) {
    const slug = (card.getAttribute("data-pocket-slug") || "").trim();
    const id = (card.getAttribute("data-pocket-id") || "").trim();
    const name = (card.getAttribute("data-pocket-name") || slug).trim();
    const portAttr = (card.getAttribute("data-pocket-port") || "").trim();
    const rawHref = card.getAttribute("href") || "";
    if (!slug) continue;
    const resolved = resolvePocketUrl(rawHref, portAttr, window.location);
    if (!resolved.url && !resolved.ok) continue;
    if (resolved.ok && resolved.url && resolved.url !== rawHref) {
      card.setAttribute("href", resolved.url);
      const wrap = card.closest(".card-wrap");
      const directLink = wrap ? wrap.querySelector("a.card-direct") : null;
      if (directLink) {
        directLink.setAttribute("href", resolved.url);
      }
    }
    const entry = {
      slug,
      id,
      name,
      port: parsePortNumber(portAttr),
      url: resolved.url,
      urlOk: resolved.ok,
      urlError: resolved.message,
    };
    entriesBySlug.set(slug.toLowerCase(), entry);
    if (id) {
      entriesById.set(id.toLowerCase(), entry);
    }

    card.addEventListener("click", (event) => {
      if (isModifiedClick(event)) return;
      event.preventDefault();
      openPocket(entry, { pushHistory: true });
    });
  }

  function findEntry(key) {
    if (!key) return null;
    const lower = key.toLowerCase();
    return entriesBySlug.get(lower) || entriesById.get(lower) || null;
  }

  /** @type {string | null} */
  let activeSlug = null;
  /** @type {"switcher" | "more" | null} */
  let openOverlay = null;
  /** @type {number | null} */
  let toastTimer = null;
  /** @type {number | null} */
  let frameLoadTimer = null;
  let loadGeneration = 0;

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

  function clearFrameLoadTimer() {
    if (frameLoadTimer !== null) {
      window.clearTimeout(frameLoadTimer);
      frameLoadTimer = null;
    }
  }

  function hideFrameState() {
    if (!shellFrameState) return;
    shellFrameState.hidden = true;
    shellFrameState.removeAttribute("data-state");
  }

  function showLoadingState(entry) {
    if (!shellFrameState || !shellStateTitle || !shellStateMessage) return;
    shellFrameState.setAttribute("data-state", "loading");
    shellStateTitle.textContent = `Loading ${entry.name}…`;
    shellStateMessage.textContent =
      "Checking connection to this Pocket over Tailscale HTTPS.";
    if (shellStateUrl) {
      shellStateUrl.textContent = entry.url;
      shellStateUrl.hidden = !entry.url;
    }
    if (shellStateOpen && entry.url) {
      shellStateOpen.setAttribute("href", entry.url);
    }
    if (shellStateActions) {
      shellStateActions.hidden = true;
    }
    shellFrameState.hidden = false;
  }

  function showErrorState(entry, { title, message, directUrl }) {
    clearFrameLoadTimer();
    shellFrameHost.replaceChildren();
    const targetUrl = directUrl !== undefined ? directUrl : entry.url || "";
    actionOpen.setAttribute("href", targetUrl || "/");
    if (!shellFrameState || !shellStateTitle || !shellStateMessage) return;
    shellFrameState.setAttribute("data-state", "error");
    shellStateTitle.textContent = title || `Can’t display ${entry.name} here`;
    shellStateMessage.textContent =
      message ||
      "This Pocket could not be loaded inside the launcher frame. Open it directly in a new tab instead.";
    if (shellStateUrl) {
      shellStateUrl.textContent = targetUrl;
      shellStateUrl.hidden = !targetUrl || targetUrl === "/";
    }
    if (shellStateOpen) {
      shellStateOpen.setAttribute("href", targetUrl || "/");
      shellStateOpen.hidden = !targetUrl || targetUrl === "/";
    }
    if (shellStateActions) {
      shellStateActions.hidden = false;
    }
    shellFrameState.hidden = false;
  }

  function titleForProbeReason(reason, name) {
    if (reason === "frame_blocked") {
      return `${name} blocks embedded viewing`;
    }
    if (reason === "redirect_blocked") {
      return `${name} redirects outside the launcher`;
    }
    if (reason === "stopped") {
      return `${name} is stopped`;
    }
    if (reason === "unreachable") {
      return `Can’t reach ${name}`;
    }
    return `Can’t display ${name} here`;
  }

  function attachFrameListeners(iframe, entry, gen) {
    clearFrameLoadTimer();
    iframe.addEventListener("load", () => {
      if (gen !== loadGeneration) return;
      clearFrameLoadTimer();
      hideFrameState();
    });
    iframe.addEventListener("error", () => {
      if (gen !== loadGeneration) return;
      showErrorState(entry, {
        title: `Can’t load ${entry.name}`,
        message:
          "The browser could not load this Pocket inside the launcher. Open it directly in a new tab instead.",
        directUrl: entry.url,
      });
    });
    frameLoadTimer = window.setTimeout(() => {
      if (gen !== loadGeneration) return;
      showErrorState(entry, {
        title: `${entry.name} didn’t finish loading`,
        message:
          "The embedded Pocket view timed out. Open it directly in a new tab or retry.",
        directUrl: entry.url,
      });
    }, FRAME_LOAD_TIMEOUT_MS);
  }

  function mountFrame(entry, gen) {
    const iframe = document.createElement("iframe");
    iframe.className = "shell-frame";
    iframe.title = entry.name;
    iframe.setAttribute("referrerpolicy", "no-referrer");
    iframe.setAttribute("allow", "fullscreen; clipboard-write");
    attachFrameListeners(iframe, entry, gen);
    iframe.src = entry.url;
    shellFrameHost.replaceChildren(iframe);
  }

  async function probePocketEmbeddability(entry) {
    if (typeof window.fetch !== "function") {
      return null;
    }
    try {
      const resp = await window.fetch(
        `/_probe/${encodeURIComponent(entry.slug)}`,
        {
          method: "GET",
          headers: { "X-Pockets-Portal": "1" },
          cache: "no-store",
        },
      );
      if (!resp.ok) {
        return null;
      }
      const payload = await resp.json();
      return payload && typeof payload === "object" ? payload : null;
    } catch {
      return null;
    }
  }

  async function loadPocketFrame(entry, { gen, reuseExistingFrame }) {
    if (!entry.urlOk) {
      showErrorState(entry, {
        title: `Can’t open ${entry.name} here`,
        message: entry.urlError,
        directUrl: entry.url,
      });
      return;
    }

    const existingFrame = shellFrameHost.querySelector("iframe.shell-frame");
    const hasMatchingFrame =
      reuseExistingFrame &&
      existingFrame &&
      existingFrame.getAttribute("src") === entry.url;

    if (!hasMatchingFrame) {
      shellFrameHost.replaceChildren();
      showLoadingState(entry);
    }

    const probe = await probePocketEmbeddability(entry);
    if (gen !== loadGeneration) {
      return;
    }

    if (probe && probe.embeddable === false) {
      const directUrl =
        probe.reason === "stopped"
          ? ""
          : typeof probe.directUrl === "string" && probe.directUrl
            ? probe.directUrl
            : entry.url;
      showErrorState(entry, {
        title: titleForProbeReason(probe.reason, entry.name),
        message:
          typeof probe.message === "string" && probe.message
            ? probe.message
            : `${entry.name} cannot be embedded inside the launcher. Open it directly in a new tab instead.`,
        directUrl,
      });
      return;
    }

    if (hasMatchingFrame) {
      hideFrameState();
      return;
    }

    mountFrame(entry, gen);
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
    const gen = ++loadGeneration;
    clearFrameLoadTimer();
    closeOverlays({ restoreFocus: false });
    activeSlug = slugLower;

    actionOpen.setAttribute("href", entry.url || "/");
    updateSwitcherCurrent(slugLower);

    // Reveal the shell before creating/navigating the iframe so iOS/iPadOS
    // WebKit lays out `.shell-frame-host` with non-zero dimensions first.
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

    void loadPocketFrame(entry, { gen, reuseExistingFrame });
  }

  function closePocket({ updateHistory }) {
    loadGeneration += 1;
    clearFrameLoadTimer();
    hideFrameState();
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
    const requested = parseRequestedSlug();
    if (requested) {
      const entry = findEntry(requested);
      if (entry) {
        const entrySlugLower = entry.slug.toLowerCase();
        if (activeSlug !== entrySlugLower) {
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
      const gen = ++loadGeneration;
      void loadPocketFrame(entry, { gen, reuseExistingFrame: false });
    }
  });

  if (shellStateRetry) {
    shellStateRetry.addEventListener("click", () => {
      if (!activeSlug) return;
      const entry = entriesBySlug.get(activeSlug);
      if (entry) {
        const gen = ++loadGeneration;
        void loadPocketFrame(entry, { gen, reuseExistingFrame: false });
      }
    });
  }

  if (shellStateHome) {
    shellStateHome.addEventListener("click", (event) => {
      if (isModifiedClick(event)) return;
      event.preventDefault();
      closePocket({ updateHistory: true });
    });
  }

  window.addEventListener("securitypolicyviolation", (event) => {
    if (!activeSlug) return;
    const directive = String(
      event.effectiveDirective || event.violatedDirective || "",
    ).toLowerCase();
    if (
      !directive.startsWith("frame-src") &&
      !directive.startsWith("child-src")
    ) {
      return;
    }
    const entry = entriesBySlug.get(activeSlug);
    if (!entry) return;
    showErrorState(entry, {
      title: `Blocked by browser security policy`,
      message: `Content Security Policy (${directive}) prevented embedding ${entry.name}. Open it directly in a new tab instead.`,
      directUrl: entry.url,
    });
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
