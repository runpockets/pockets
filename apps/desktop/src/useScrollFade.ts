import { useEffect, useRef, type RefObject } from "react";

const SCROLL_FADE_THRESHOLD_PX = 2;
const SCROLLBAR_HIDE_DELAY_MS = 800;

let autoHideInstalled = false;

/**
 * Reveal scrollbars across the app only while an element is actively scrolling,
 * then hide them after a short idle pause (paired with CSS rules for
 * `[data-scrolling="true"]`).
 */
export function installAutoHideScrollbars(
  hideDelayMs: number = SCROLLBAR_HIDE_DELAY_MS,
): () => void {
  if (typeof document === "undefined") return () => {};
  const timers = new WeakMap<HTMLElement, number>();

  const onScroll = (event: Event) => {
    const target = event.target;
    if (!(target instanceof HTMLElement)) return;
    target.dataset.scrolling = "true";
    const existing = timers.get(target);
    if (existing !== undefined) {
      window.clearTimeout(existing);
    }
    const timer = window.setTimeout(() => {
      delete target.dataset.scrolling;
      timers.delete(target);
    }, hideDelayMs);
    timers.set(target, timer);
  };

  document.addEventListener("scroll", onScroll, {
    capture: true,
    passive: true,
  });

  return () => {
    document.removeEventListener("scroll", onScroll, true);
  };
}

export function ensureAutoHideScrollbars(): void {
  if (autoHideInstalled) return;
  autoHideInstalled = true;
  installAutoHideScrollbars();
}

export function updateScrollFadeAttributes(el: HTMLElement): void {
  const canScrollUp = el.scrollTop > SCROLL_FADE_THRESHOLD_PX;
  const canScrollDown =
    el.scrollTop + el.clientHeight < el.scrollHeight - SCROLL_FADE_THRESHOLD_PX;

  if (canScrollUp) {
    el.dataset.fadeTop = "true";
  } else {
    delete el.dataset.fadeTop;
  }

  if (canScrollDown) {
    el.dataset.fadeBottom = "true";
  } else {
    delete el.dataset.fadeBottom;
  }
}

/**
 * Track whether a scrollable container has off-screen content above or below
 * its visible viewport, toggling `data-fade-top` and `data-fade-bottom` for
 * CSS edge-fade masks (`.scroll-fade`).
 */
export function useScrollFade<T extends HTMLElement>(
  deps: ReadonlyArray<unknown> = [],
): RefObject<T | null> {
  const ref = useRef<T | null>(null);

  useEffect(() => {
    const el = ref.current;
    if (!el) return;

    let rafId: number | null = null;
    const sync = () => {
      updateScrollFadeAttributes(el);
    };
    const scheduleSync = () => {
      if (rafId !== null) return;
      rafId = window.requestAnimationFrame(() => {
        rafId = null;
        sync();
      });
    };

    sync();
    el.addEventListener("scroll", sync, { passive: true });
    window.addEventListener("resize", scheduleSync, { passive: true });

    let resizeObserver: ResizeObserver | null = null;
    if (typeof ResizeObserver !== "undefined") {
      resizeObserver = new ResizeObserver(scheduleSync);
      resizeObserver.observe(el);
      if (el.firstElementChild instanceof HTMLElement) {
        resizeObserver.observe(el.firstElementChild);
      }
    }

    let mutationObserver: MutationObserver | null = null;
    if (typeof MutationObserver !== "undefined") {
      mutationObserver = new MutationObserver(scheduleSync);
      mutationObserver.observe(el, {
        childList: true,
        subtree: true,
        attributes: true,
        attributeFilter: ["hidden", "open"],
      });
    }

    return () => {
      if (rafId !== null) window.cancelAnimationFrame(rafId);
      el.removeEventListener("scroll", sync);
      window.removeEventListener("resize", scheduleSync);
      resizeObserver?.disconnect();
      mutationObserver?.disconnect();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, deps);

  return ref;
}
