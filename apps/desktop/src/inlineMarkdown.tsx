import type { ReactNode } from "react";
import "./inlineMarkdown.css";

const MAX_NESTING_DEPTH = 3;

function renderNodes(
  text: string,
  allowLinks: boolean,
  depth: number,
): ReactNode[] {
  if (depth >= MAX_NESTING_DEPTH) {
    return [text];
  }

  const nodes: ReactNode[] = [];
  // Precedence at equal start offset: inline code > http(s) link > bold > strike > italic.
  // Each branch is linear-time (disjoint inner tokens) and only accepts http(s) URLs.
  const pattern =
    /(`[^`\n]+`|\[([^\]\n]+)\]\((https?:\/\/(?:[^\s()]|\([^\s()]*\))+)\)|\*\*(?!\s)(?:[^*\n]|\*(?!\*))+(?<!\s)\*\*|~~(?!\s)[^~\n]+(?<!\s)~~|\*(?!\s|\*)[^*\n]+(?<!\s)\*)/g;

  let lastIndex = 0;
  let match: RegExpExecArray | null;
  let key = 0;

  while ((match = pattern.exec(text)) !== null) {
    if (match.index > lastIndex) {
      nodes.push(text.slice(lastIndex, match.index));
    }

    const token = match[0];
    const linkLabel = match[2];
    const linkUrl = match[3];

    if (token.startsWith("`") && token.endsWith("`")) {
      nodes.push(
        <code key={key++} className="inline-md-code">
          {token.slice(1, -1)}
        </code>,
      );
    } else if (linkLabel !== undefined && linkUrl !== undefined) {
      if (allowLinks) {
        nodes.push(
          <a
            key={key++}
            className="inline-md-link"
            href={linkUrl}
            target="_blank"
            rel="noopener noreferrer"
          >
            {renderNodes(linkLabel, false, depth + 1)}
          </a>,
        );
      } else {
        nodes.push(...renderNodes(linkLabel, false, depth + 1));
      }
    } else if (token.startsWith("**") && token.endsWith("**")) {
      nodes.push(
        <strong key={key++} className="inline-md-strong">
          {renderNodes(token.slice(2, -2), allowLinks, depth + 1)}
        </strong>,
      );
    } else if (token.startsWith("~~") && token.endsWith("~~")) {
      nodes.push(
        <del key={key++}>
          {renderNodes(token.slice(2, -2), allowLinks, depth + 1)}
        </del>,
      );
    } else if (token.startsWith("*") && token.endsWith("*")) {
      nodes.push(
        <em key={key++}>
          {renderNodes(token.slice(1, -1), allowLinks, depth + 1)}
        </em>,
      );
    } else {
      nodes.push(token);
    }

    lastIndex = match.index + token.length;
  }

  if (lastIndex < text.length) {
    nodes.push(text.slice(lastIndex));
  }

  return nodes;
}

/**
 * Render basic inline Markdown (`` `code` ``, `[label](https://...)`,
 * `**bold**`, `~~strike~~`, `*italic*`) as safe React nodes with no HTML
 * injection. Only `http://` and `https://` links become anchors.
 */
export function renderInlineMarkdown(text: string): ReactNode[] {
  return renderNodes(text, true, 0);
}
