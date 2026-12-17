import { render } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { renderInlineMarkdown } from "./inlineMarkdown";

describe("renderInlineMarkdown", () => {
  it("renders bold, italic, strikethrough, and inline code without raw markers", () => {
    const { container } = render(
      <p>
        {renderInlineMarkdown(
          "**Saved artifacts.** Run `compose.yaml` with *live* ~~legacy~~ support.",
        )}
      </p>,
    );

    expect(container.querySelector("strong")?.textContent).toBe(
      "Saved artifacts.",
    );
    expect(container.querySelector("code")?.textContent).toBe("compose.yaml");
    expect(container.querySelector("em")?.textContent).toBe("live");
    expect(container.querySelector("del")?.textContent).toBe("legacy");
    expect(container.textContent).toBe(
      "Saved artifacts. Run compose.yaml with live legacy support.",
    );
  });

  it("renders nested inline formatting inside bold and links", () => {
    const { container } = render(
      <p>
        {renderInlineMarkdown(
          "**Updated `pocket.yaml`:** see [`#42`](https://github.com/org/repo/pull/42) and [docs](https://en.wikipedia.org/wiki/Foo_(bar)).",
        )}
      </p>,
    );

    const strong = container.querySelector("strong");
    expect(strong?.textContent).toBe("Updated pocket.yaml:");
    expect(strong?.querySelector("code")?.textContent).toBe("pocket.yaml");

    const links = Array.from(container.querySelectorAll("a"));
    expect(links).toHaveLength(2);
    expect(links[0].getAttribute("href")).toBe(
      "https://github.com/org/repo/pull/42",
    );
    expect(links[0].getAttribute("rel")).toBe("noopener noreferrer");
    expect(links[0].querySelector("code")?.textContent).toBe("#42");
    expect(links[1].getAttribute("href")).toBe(
      "https://en.wikipedia.org/wiki/Foo_(bar)",
    );
    expect(links[1].textContent).toBe("docs");
  });

  it("keeps code spans literal and refuses non-http(s) links", () => {
    const { container } = render(
      <p>
        {renderInlineMarkdown(
          "Use `**literal**` and `[not a link](https://example.com)` instead of [click](javascript:alert(1)).",
        )}
      </p>,
    );

    expect(container.querySelector("strong")).toBeNull();
    expect(container.querySelector("a")).toBeNull();
    const codes = Array.from(container.querySelectorAll("code")).map(
      (el) => el.textContent,
    );
    expect(codes).toEqual([
      "**literal**",
      "[not a link](https://example.com)",
    ]);
    expect(container.textContent).toContain("[click](javascript:alert(1))");
  });

  it("does not misparse loose asterisks or math expressions", () => {
    const { container } = render(
      <p>{renderInlineMarkdown("2 * 3 * 4 and 2 ** 3 ** 4")}</p>,
    );

    expect(container.querySelector("em")).toBeNull();
    expect(container.querySelector("strong")).toBeNull();
    expect(container.textContent).toBe("2 * 3 * 4 and 2 ** 3 ** 4");
  });
});
