import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render } from "@testing-library/react";
import {
  installAutoHideScrollbars,
  updateScrollFadeAttributes,
  useScrollFade,
} from "./useScrollFade";

function setScrollMetrics(
  el: HTMLElement,
  metrics: { scrollTop: number; clientHeight: number; scrollHeight: number },
) {
  Object.defineProperty(el, "scrollTop", {
    configurable: true,
    writable: true,
    value: metrics.scrollTop,
  });
  Object.defineProperty(el, "clientHeight", {
    configurable: true,
    value: metrics.clientHeight,
  });
  Object.defineProperty(el, "scrollHeight", {
    configurable: true,
    value: metrics.scrollHeight,
  });
}

function ScrollFadeHarness() {
  const ref = useScrollFade<HTMLDivElement>();
  return <div ref={ref} data-testid="scroller" className="scroll-fade" />;
}

describe("useScrollFade and auto-hiding scrollbars", () => {
  afterEach(() => {
    cleanup();
    vi.useRealTimers();
  });

  it("toggles data-fade-top and data-fade-bottom based on scroll overflow", () => {
    const { getByTestId } = render(<ScrollFadeHarness />);
    const el = getByTestId("scroller");

    // Fits cleanly: neither fade is shown.
    setScrollMetrics(el, {
      scrollTop: 0,
      clientHeight: 300,
      scrollHeight: 300,
    });
    updateScrollFadeAttributes(el);
    expect(el.dataset.fadeTop).toBeUndefined();
    expect(el.dataset.fadeBottom).toBeUndefined();

    // At top with overflow below: bottom fade only.
    setScrollMetrics(el, {
      scrollTop: 0,
      clientHeight: 300,
      scrollHeight: 600,
    });
    fireEvent.scroll(el);
    expect(el.dataset.fadeTop).toBeUndefined();
    expect(el.dataset.fadeBottom).toBe("true");

    // Mid-scroll: both top and bottom fades.
    setScrollMetrics(el, {
      scrollTop: 120,
      clientHeight: 300,
      scrollHeight: 600,
    });
    fireEvent.scroll(el);
    expect(el.dataset.fadeTop).toBe("true");
    expect(el.dataset.fadeBottom).toBe("true");

    // Scrolled all the way to the bottom: top fade only.
    setScrollMetrics(el, {
      scrollTop: 300,
      clientHeight: 300,
      scrollHeight: 600,
    });
    fireEvent.scroll(el);
    expect(el.dataset.fadeTop).toBe("true");
    expect(el.dataset.fadeBottom).toBeUndefined();
  });

  it("reveals data-scrolling on scroll and auto-hides after idle delay", () => {
    vi.useFakeTimers();
    const dispose = installAutoHideScrollbars(500);
    const { getByTestId } = render(<ScrollFadeHarness />);
    const el = getByTestId("scroller");

    try {
      expect(el.dataset.scrolling).toBeUndefined();
      fireEvent.scroll(el);
      expect(el.dataset.scrolling).toBe("true");

      vi.advanceTimersByTime(300);
      expect(el.dataset.scrolling).toBe("true");

      // Another scroll event extends the auto-hide timer.
      fireEvent.scroll(el);
      vi.advanceTimersByTime(300);
      expect(el.dataset.scrolling).toBe("true");

      vi.advanceTimersByTime(250);
      expect(el.dataset.scrolling).toBeUndefined();
    } finally {
      dispose();
    }
  });
});
