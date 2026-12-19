// @vitest-environment jsdom
// @vitest-environment-options { "url": "https://pve-host.tail1234.ts.net/" }
import { afterEach, describe, expect, it, vi } from "vitest";
import portalJs from "../../../crates/pockets-core/src/assets/tailscale-portal.js?raw";

interface PortalCardSpec {
  slug: string;
  id: string;
  name: string;
  port?: number;
  href: string;
}

interface PortalHarnessOptions {
  pathAndHash?: string;
  cards?: PortalCardSpec[];
  probeResponse?: (
    url: string,
    init?: RequestInit,
  ) => Promise<{ ok: boolean; status: number; json: () => Promise<unknown> }>;
  initialIframeSrc?: string;
}

const cleanupFns: Array<() => void> = [];

function setupPortal(options: PortalHarnessOptions = {}) {
  const pathAndHash = options.pathAndHash ?? "/";
  window.history.replaceState(null, "", pathAndHash);

  const cards = options.cards ?? [
    {
      slug: "notes",
      id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      name: "Notes",
      port: 18791,
      href: "https://pve-host.tail1234.ts.net:18791/",
    },
    {
      slug: "finance",
      id: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
      name: "Finance",
      port: 18792,
      href: "https://pve-host.tail1234.ts.net:18792/",
    },
  ];

  const cardHtml = cards
    .map((card) => {
      const portAttr =
        card.port !== undefined ? ` data-pocket-port="${card.port}"` : "";
      return `<li class="card-wrap"><a class="card" href="${card.href}" data-pocket-slug="${card.slug}" data-pocket-id="${card.id}" data-pocket-name="${card.name}"${portAttr}>${card.name}</a><div class="card-actions"><a class="card-direct" href="${card.href}" target="_blank" rel="noopener noreferrer">Open</a></div></li>`;
    })
    .join("");

  const switcherHtml = cards
    .map(
      (card) =>
        `<button type="button" class="switcher-row" role="menuitemradio" aria-checked="false" data-switch-slug="${card.slug}">${card.name}</button>`,
    )
    .join("");

  const initialIframe = options.initialIframeSrc
    ? `<iframe class="shell-frame" title="Notes" src="${options.initialIframeSrc}" referrerpolicy="no-referrer" allow="fullscreen; clipboard-write"></iframe>`
    : "";

  document.body.className = "";
  document.body.innerHTML = `
  <main>
    <ul class="grid">${cardHtml}</ul>
  </main>
  <section id="pocket-shell" class="shell" hidden>
    <header class="shell-bar">
      <button type="button" id="shell-switcher-btn"></button>
      <button type="button" id="shell-fullscreen"></button>
      <button type="button" id="shell-more"></button>
    </header>
    <div id="shell-pull-zone" hidden></div>
    <div id="shell-scrim" hidden></div>
    <div id="shell-switcher" hidden>
      ${switcherHtml}
      <a id="shell-switcher-all" href="/">All pockets</a>
      <button type="button" id="shell-toggle-stopped" role="switch" aria-checked="true"></button>
    </div>
    <div id="shell-more-menu" hidden>
      <button type="button" id="shell-action-reload">Reload</button>
      <a id="shell-action-open" href="/" target="_blank" rel="noopener noreferrer">Open in browser</a>
      <button type="button" id="shell-action-copy">Copy link</button>
    </div>
    <div id="shell-frame-host" class="shell-frame-host">${initialIframe}</div>
    <div id="shell-frame-state" class="shell-frame-state" role="status" aria-live="polite" hidden>
      <div class="shell-state-card">
        <h2 id="shell-state-title" class="shell-state-title"></h2>
        <p id="shell-state-message" class="shell-state-message"></p>
        <code id="shell-state-url" class="shell-state-url" hidden></code>
        <div id="shell-state-actions" class="shell-state-actions" hidden>
          <a id="shell-state-open" class="shell-state-btn shell-state-primary" href="/" target="_blank" rel="noopener noreferrer">Open in new tab</a>
          <button type="button" id="shell-state-retry" class="shell-state-btn">Retry</button>
          <a id="shell-state-home" class="shell-state-btn shell-state-quiet" href="/">All pockets</a>
        </div>
      </div>
    </div>
  </section>
  <div id="shell-toast" hidden></div>`;

  // Track window event listeners installed by tailscale-portal.js so each test stays isolated.
  const trackedListeners: Array<{
    type: string;
    listener: EventListenerOrEventListenerObject;
    options?: boolean | AddEventListenerOptions;
  }> = [];
  const origAddListener = window.addEventListener.bind(window);
  window.addEventListener = ((
    type: string,
    listener: EventListenerOrEventListenerObject,
    listenerOptions?: boolean | AddEventListenerOptions,
  ) => {
    trackedListeners.push({ type, listener, options: listenerOptions });
    return origAddListener(type, listener, listenerOptions);
  }) as typeof window.addEventListener;

  const fetchMock = vi.fn(
    options.probeResponse ??
      (async (reqUrl: string) => ({
        ok: true,
        status: 200,
        json: async () => ({
          ok: true,
          embeddable: true,
          reason: "ok",
          directUrl: reqUrl.includes("finance")
            ? "https://pve-host.tail1234.ts.net:18792/"
            : "https://pve-host.tail1234.ts.net:18791/",
        }),
      })),
  );
  vi.stubGlobal("fetch", fetchMock);

  cleanupFns.push(() => {
    window.addEventListener = origAddListener;
    for (const entry of trackedListeners) {
      window.removeEventListener(entry.type, entry.listener, entry.options);
    }
    vi.unstubAllGlobals();
    document.body.innerHTML = "";
    document.body.className = "";
    window.history.replaceState(null, "", "/");
  });

  return {
    fetchMock,
    runPortal: () => {
      const fn = new Function(portalJs);
      fn();
    },
  };
}

async function flushMicrotasks() {
  for (let i = 0; i < 6; i += 1) {
    await Promise.resolve();
  }
}

describe("Tailscale mobile portal (#pocket/<id>)", () => {
  afterEach(() => {
    while (cleanupFns.length > 0) {
      cleanupFns.pop()?.();
    }
    vi.useRealTimers();
    vi.restoreAllMocks();
  });

  it("opens #pocket/<id> with Tailscale HTTPS URL and reveals shell before mounting iframe for WebKit", async () => {
    const { fetchMock, runPortal } = setupPortal({
      pathAndHash: "/#pocket/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    });

    const shell = document.getElementById("pocket-shell") as HTMLElement;
    const host = document.getElementById("shell-frame-host") as HTMLElement;

    let shellWasVisibleBeforeMount = false;
    const origReplaceChildren = host.replaceChildren.bind(host);
    host.replaceChildren = (...nodes: (Node | string)[]) => {
      if (nodes.some((n) => n instanceof HTMLIFrameElement)) {
        shellWasVisibleBeforeMount = !shell.hidden;
      }
      return origReplaceChildren(...nodes);
    };

    runPortal();
    await flushMicrotasks();

    expect(shellWasVisibleBeforeMount).toBe(true);
    expect(shell.hidden).toBe(false);
    expect(document.body.classList.contains("shell-open")).toBe(true);
    expect(fetchMock).toHaveBeenCalledWith(
      "/_probe/notes",
      expect.objectContaining({ method: "GET" }),
    );

    const iframe = host.querySelector(
      "iframe.shell-frame",
    ) as HTMLIFrameElement;
    expect(iframe).toBeTruthy();
    expect(iframe.src).toBe("https://pve-host.tail1234.ts.net:18791/");
    expect(iframe.getAttribute("sandbox")).toBeNull();

    const stateEl = document.getElementById("shell-frame-state") as HTMLElement;
    expect(stateEl.hidden).toBe(false);
    expect(stateEl.getAttribute("data-state")).toBe("loading");

    iframe.dispatchEvent(new Event("load"));
    expect(stateEl.hidden).toBe(true);
  });

  it("never embeds insecure loopback or LAN HTTP URLs on HTTPS Tailscale and upgrades via port", async () => {
    const { runPortal } = setupPortal({
      pathAndHash: "/#pocket/notes",
      cards: [
        {
          slug: "notes",
          id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
          name: "Notes",
          port: 18791,
          href: "http://127.0.0.1:18791/",
        },
        {
          slug: "lan-only",
          id: "cccccccccccccccccccccccccccccccc",
          name: "LAN Only",
          href: "http://192.168.1.50/",
        },
      ],
    });

    runPortal();
    await flushMicrotasks();

    const host = document.getElementById("shell-frame-host") as HTMLElement;
    const iframe = host.querySelector(
      "iframe.shell-frame",
    ) as HTMLIFrameElement;
    expect(iframe).toBeTruthy();
    expect(iframe.src).toBe("https://pve-host.tail1234.ts.net:18791/");

    window.location.hash = "#pocket/lan-only";
    window.dispatchEvent(new Event("hashchange"));
    await flushMicrotasks();

    expect(host.querySelector("iframe")).toBeNull();
    const stateEl = document.getElementById("shell-frame-state") as HTMLElement;
    expect(stateEl.hidden).toBe(false);
    expect(stateEl.getAttribute("data-state")).toBe("error");
    expect(
      document.getElementById("shell-state-message")?.textContent,
    ).toContain("insecure or unreachable");
  });

  it("shows clear fallback and Open in new tab button instead of a blank white screen when framing is blocked", async () => {
    let blocked = true;
    const { runPortal } = setupPortal({
      pathAndHash: "/#pocket/notes",
      probeResponse: async () => ({
        ok: true,
        status: 200,
        json: async () =>
          blocked
            ? {
                ok: true,
                embeddable: false,
                reason: "frame_blocked",
                header: "X-Frame-Options: SAMEORIGIN",
                message:
                  "This Pocket sets X-Frame-Options: SAMEORIGIN, which Safari blocks across ports (:443 to :18791). Open it directly in a new tab instead.",
                directUrl: "https://pve-host.tail1234.ts.net:18791/",
              }
            : {
                ok: true,
                embeddable: true,
                reason: "ok",
                directUrl: "https://pve-host.tail1234.ts.net:18791/",
              },
      }),
    });

    runPortal();
    await flushMicrotasks();

    const host = document.getElementById("shell-frame-host") as HTMLElement;
    expect(host.querySelector("iframe")).toBeNull();

    const stateEl = document.getElementById("shell-frame-state") as HTMLElement;
    expect(stateEl.hidden).toBe(false);
    expect(stateEl.getAttribute("data-state")).toBe("error");
    expect(document.getElementById("shell-state-title")?.textContent).toBe(
      "Notes blocks embedded viewing",
    );
    expect(
      document.getElementById("shell-state-message")?.textContent,
    ).toContain("X-Frame-Options: SAMEORIGIN");

    const openLink = document.getElementById(
      "shell-state-open",
    ) as HTMLAnchorElement;
    expect(openLink.hidden).toBe(false);
    expect(openLink.getAttribute("href")).toBe(
      "https://pve-host.tail1234.ts.net:18791/",
    );
    expect(openLink.getAttribute("target")).toBe("_blank");

    // Clicking Retry re-probes and mounts the iframe once embeddable.
    blocked = false;
    const retryBtn = document.getElementById(
      "shell-state-retry",
    ) as HTMLButtonElement;
    retryBtn.click();
    await flushMicrotasks();

    const iframe = host.querySelector(
      "iframe.shell-frame",
    ) as HTMLIFrameElement;
    expect(iframe).toBeTruthy();
    expect(iframe.src).toBe("https://pve-host.tail1234.ts.net:18791/");
    iframe.dispatchEvent(new Event("load"));
    expect(stateEl.hidden).toBe(true);
  });

  it("surfaces a clear fallback with Open in new tab on CSP frame-src violation and iframe error", async () => {
    const { runPortal } = setupPortal({
      pathAndHash: "/#pocket/notes",
    });

    runPortal();
    await flushMicrotasks();

    const cspEvent = new Event("securitypolicyviolation");
    Object.defineProperty(cspEvent, "effectiveDirective", {
      value: "frame-src",
    });
    window.dispatchEvent(cspEvent);

    const stateEl = document.getElementById("shell-frame-state") as HTMLElement;
    expect(stateEl.hidden).toBe(false);
    expect(stateEl.getAttribute("data-state")).toBe("error");
    expect(document.getElementById("shell-state-title")?.textContent).toBe(
      "Blocked by browser security policy",
    );
    expect(
      document.getElementById("shell-state-open")?.getAttribute("href"),
    ).toBe("https://pve-host.tail1234.ts.net:18791/");

    const retryBtn = document.getElementById(
      "shell-state-retry",
    ) as HTMLButtonElement;
    retryBtn.click();
    await flushMicrotasks();

    const iframe = document.querySelector(
      "iframe.shell-frame",
    ) as HTMLIFrameElement;
    expect(iframe).toBeTruthy();
    iframe.dispatchEvent(new Event("error"));

    expect(stateEl.hidden).toBe(false);
    expect(stateEl.getAttribute("data-state")).toBe("error");
    expect(document.getElementById("shell-state-title")?.textContent).toBe(
      "Can’t load Notes",
    );
  });

  it("replaces an SSR-rendered iframe with fallback UI when /_probe detects framing headers", async () => {
    const { runPortal } = setupPortal({
      pathAndHash: "/?pocket=notes",
      initialIframeSrc: "https://pve-host.tail1234.ts.net:18791/",
      probeResponse: async () => ({
        ok: true,
        status: 200,
        json: async () => ({
          ok: true,
          embeddable: false,
          reason: "frame_blocked",
          header: "Content-Security-Policy: frame-ancestors 'none'",
          message:
            "This Pocket blocks embedded viewing (frame-ancestors 'none') from https://pve-host.tail1234.ts.net. Open it directly in a new tab instead.",
          directUrl: "https://pve-host.tail1234.ts.net:18791/",
        }),
      }),
    });

    runPortal();
    await flushMicrotasks();

    expect(document.querySelector("#shell-frame-host iframe")).toBeNull();
    const stateEl = document.getElementById("shell-frame-state") as HTMLElement;
    expect(stateEl.hidden).toBe(false);
    expect(stateEl.getAttribute("data-state")).toBe("error");
    expect(
      document.getElementById("shell-state-open")?.getAttribute("href"),
    ).toBe("https://pve-host.tail1234.ts.net:18791/");
  });

  it("surfaces a clear timeout fallback with Open in new tab if the iframe never finishes loading", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    const { runPortal } = setupPortal({
      pathAndHash: "/#pocket/notes",
    });

    runPortal();
    await flushMicrotasks();

    vi.advanceTimersByTime(12000);

    const stateEl = document.getElementById("shell-frame-state") as HTMLElement;
    expect(stateEl.hidden).toBe(false);
    expect(stateEl.getAttribute("data-state")).toBe("error");
    expect(document.getElementById("shell-state-title")?.textContent).toBe(
      "Notes didn’t finish loading",
    );
    expect(
      document.getElementById("shell-state-open")?.getAttribute("href"),
    ).toBe("https://pve-host.tail1234.ts.net:18791/");
  });
});
