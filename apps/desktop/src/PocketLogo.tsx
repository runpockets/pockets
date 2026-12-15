import { useEffect, useRef, useState } from "react";
import type { Project } from "./CreationPanel";
import "./PocketLogo.css";

function pocketLogoInitial(name: string): string {
  const trimmed = name.trim();
  const alnum = /[A-Za-z0-9]/.exec(trimmed);
  if (alnum) return alnum[0].toUpperCase();
  const first = Array.from(trimmed)[0];
  return first ? first.toUpperCase() : "P";
}

/** Use the same URL in the library and sidebar so both can reuse a cached icon. */
export function ProjectLogo({
  project,
  running,
}: {
  project: Project;
  running: boolean;
}) {
  const cacheKey = project.sourceDigest.slice(0, 12) + (running ? "-1" : "-0");
  const src = `/api/projects/${encodeURIComponent(project.id)}/favicon?v=${encodeURIComponent(cacheKey)}`;
  return <PocketLogo name={project.manifest.metadata.name} src={src} />;
}

export function PocketLogo({ src, name }: { src: string; name: string }) {
  const [loadState, setLoadState] = useState<{
    src: string;
    status: "loaded" | "missing";
  } | null>(null);
  const imgRef = useRef<HTMLImageElement | null>(null);

  const state = loadState?.src === src ? loadState.status : "loading";

  useEffect(() => {
    const img = imgRef.current;
    if (img && img.complete && img.naturalWidth > 0) {
      setLoadState({ src, status: "loaded" });
    }
  }, [src]);

  return (
    <span className="pocket-logo" aria-hidden="true">
      {state !== "loaded" && (
        <span className="pocket-logo-letter">{pocketLogoInitial(name)}</span>
      )}
      {state !== "missing" && (
        <img
          key={src}
          ref={imgRef}
          className="pocket-logo-img"
          src={src}
          alt=""
          data-loaded={state === "loaded" ? "true" : undefined}
          onLoad={() => setLoadState({ src, status: "loaded" })}
          onError={() => setLoadState({ src, status: "missing" })}
        />
      )}
    </span>
  );
}
