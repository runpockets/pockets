import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "./api";
import { IconCheck, IconCopy, IconExternalLink } from "./Icons";
import { StatusPip, type PipTone } from "./Status";
import "./HubSubmissionPanel.css";

export interface SubmissionCheck {
  id: string;
  label: string;
  status: "pass" | "warn" | "fail" | "pending" | string;
  detail: string;
}

export interface HubSubmissionReport {
  projectId: string;
  pocketId: string;
  pocketName: string;
  detectedRepo?: string | null;
  resolvedRepo?: string | null;
  detectedBranch?: string | null;
  resolvedBranch?: string | null;
  nestedInParentPrefix?: string | null;
  parentRepo?: string | null;
  alreadyInHub: boolean;
  readyToSubmit: boolean;
  remoteVerified: boolean;
  checks: SubmissionCheck[];
  catalogEntryJson?: string | null;
  prEditUrl: string;
}

function checkTone(status: string): PipTone {
  if (status === "pass") return "ok";
  if (status === "pending") return "stopped";
  return "warn";
}

function checkWord(status: string): string {
  if (status === "pass") return "Pass";
  if (status === "warn") return "Note";
  if (status === "fail") return "Required";
  return "Pending";
}

export default function HubSubmissionPanel({
  projectId,
}: {
  projectId: string;
}) {
  const [expanded, setExpanded] = useState(false);
  const [repoInput, setRepoInput] = useState("");
  const [repoDirty, setRepoDirty] = useState(false);
  const [branchInput, setBranchInput] = useState("");
  const [branchDirty, setBranchDirty] = useState(false);
  const [report, setReport] = useState<HubSubmissionReport | null>(null);
  const [checkedInput, setCheckedInput] = useState<string | null>(null);
  const [checkedBranch, setCheckedBranch] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [verifying, setVerifying] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);
  const copiedTimer = useRef<number | null>(null);
  const epoch = useRef(0);

  useEffect(() => {
    epoch.current++;
    setExpanded(false);
    setRepoInput("");
    setRepoDirty(false);
    setBranchInput("");
    setBranchDirty(false);
    setCheckedInput(null);
    setCheckedBranch(null);
    setReport(null);
    setLoading(false);
    setVerifying(false);
    setError(null);
    setCopied(false);
    return () => {
      if (copiedTimer.current !== null) {
        window.clearTimeout(copiedTimer.current);
        copiedTimer.current = null;
      }
    };
  }, [projectId]);

  const runCheck = useCallback(
    async (
      repoOverride: string | undefined,
      branchOverride: string | undefined,
      verifyRemote: boolean,
    ) => {
      const current = ++epoch.current;
      setCheckedInput(null);
      setCheckedBranch(null);
      setCopied(false);
      if (verifyRemote) setVerifying(true);
      else setLoading(true);
      setError(null);
      try {
        const payload: Record<string, unknown> = {
          id: projectId,
          repo: repoOverride?.trim() || undefined,
          verifyRemote,
        };
        if (branchOverride !== undefined) {
          payload.branch = branchOverride.trim();
        }
        const next = await invoke<HubSubmissionReport>(
          "check_hub_submission",
          payload,
        );
        if (epoch.current !== current) return;
        setReport(next);
        setCheckedInput(repoOverride?.trim() || next.detectedRepo || "");
        const resolvedBranchVal =
          branchOverride !== undefined
            ? branchOverride.trim()
            : (next.resolvedBranch ?? next.detectedBranch ?? "");
        setCheckedBranch(resolvedBranchVal);
        if (!repoOverride && next.detectedRepo) {
          setRepoInput((prev) => (prev === "" ? next.detectedRepo! : prev));
        }
        if (branchOverride === undefined && next.detectedBranch) {
          setBranchInput((prev) => (prev === "" ? next.detectedBranch! : prev));
        }
      } catch (failure) {
        if (epoch.current === current) {
          setError(
            failure instanceof Error ? failure.message : String(failure),
          );
        }
      } finally {
        if (epoch.current === current) {
          setLoading(false);
          setVerifying(false);
        }
      }
    },
    [projectId],
  );

  useEffect(() => {
    if (!expanded) return;
    void runCheck(
      repoDirty ? repoInput : undefined,
      branchDirty ? branchInput : undefined,
      false,
    );
    // Run local check once on expand; manual verify runs via button.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [expanded, projectId]);

  async function copyEntry() {
    if (!report?.catalogEntryJson) return;
    try {
      await navigator.clipboard.writeText(report.catalogEntryJson);
      setCopied(true);
      if (copiedTimer.current !== null) {
        window.clearTimeout(copiedTimer.current);
      }
      copiedTimer.current = window.setTimeout(() => {
        copiedTimer.current = null;
        setCopied(false);
      }, 2000);
    } catch {
      // Ignore clipboard denials in restricted browser contexts.
    }
  }

  function openExternal(url: string) {
    if (!/^https:\/\//i.test(url.trim())) return;
    window.open(url.trim(), "_blank", "noopener,noreferrer");
  }

  const reportMatchesInput =
    checkedInput === repoInput.trim() && checkedBranch === branchInput.trim();
  const canOpenPr =
    reportMatchesInput && report?.readyToSubmit && report.remoteVerified;

  return (
    <details
      open={expanded}
      className="pane-details hub-submission"
      onToggle={(event) => setExpanded(event.currentTarget.open)}
    >
      <summary>Submit to Pockets Hub</summary>
      {expanded && (
        <div
          className="hub-submission-content"
          aria-busy={loading || verifying}
        >
          <p className="hint">
            Publish a stable GitHub release with a tag matching{" "}
            <code>metadata.version</code> (for example, <code>v1.0.0</code>, or{" "}
            <code>pocket-v1.0.0</code> on upstream forks). Tags alone, drafts
            and prereleases do not qualify. Verify the release and open a pull
            request to <code>runpockets/pockets-hub</code>. Submissions are
            queued and reviewed in batches; in the meantime, anyone can pull
            your repo directly from <strong>New pocket → GitHub</strong>.
          </p>

          {loading && report === null && (
            <p className="hint">Running submission readiness checks…</p>
          )}

          {error && (
            <p role="alert" className="error">
              {error}
            </p>
          )}

          {report?.alreadyInHub ? (
            <div className="hub-submission-listed">
              <StatusPip tone="ok" word="Listed in Pockets Hub" />
              <p className="hint">
                This Pocket is already in the Pockets Hub catalog. Publish a new
                stable release to update its listing and notify users.
              </p>
            </div>
          ) : report ? (
            <>
              {report.nestedInParentPrefix && !report.remoteVerified && (
                <div className="hub-submission-nested-note" role="note">
                  <strong>Publish only the Pocket folder:</strong> this Pocket
                  lives in <code>{report.nestedInParentPrefix}/</code> inside{" "}
                  {report.parentRepo ? (
                    <>
                      <code>{report.parentRepo}</code>
                    </>
                  ) : (
                    "a parent Git repository"
                  )}
                  . Push only <code>{report.nestedInParentPrefix}/</code> to its
                  own standalone GitHub repository (with{" "}
                  <code>pocket.yaml</code> at the root) so users pull just the
                  Pocket version, not the original project.
                </div>
              )}

              <form
                className="hub-submission-repo-form"
                onSubmit={(event) => {
                  event.preventDefault();
                  const effectiveBranch =
                    branchDirty || branchInput.trim() !== ""
                      ? branchInput
                      : undefined;
                  void runCheck(repoInput, effectiveBranch, true);
                }}
              >
                <div className="hub-submission-label">
                  <label htmlFor={`hub-repo-input-${projectId}`}>
                    Public GitHub repository
                  </label>
                  <div className="hub-submission-repo-row">
                    <input
                      id={`hub-repo-input-${projectId}`}
                      type="text"
                      value={repoInput}
                      disabled={loading || verifying}
                      placeholder="owner/repo"
                      onChange={(event) => {
                        setRepoDirty(true);
                        setRepoInput(event.target.value);
                        setCopied(false);
                        setError(null);
                      }}
                    />
                    <button
                      type="submit"
                      disabled={loading || verifying || repoInput.trim() === ""}
                    >
                      {verifying ? "Verifying…" : "Verify GitHub repo"}
                    </button>
                  </div>
                </div>
                <div className="hub-submission-label">
                  <label htmlFor={`hub-branch-input-${projectId}`}>
                    Branch{" "}
                    <span className="hub-submission-optional">(optional)</span>
                  </label>
                  <input
                    id={`hub-branch-input-${projectId}`}
                    type="text"
                    value={branchInput}
                    disabled={loading || verifying}
                    placeholder="Default branch (leave blank for main/master)"
                    onChange={(event) => {
                      setBranchDirty(true);
                      setBranchInput(event.target.value);
                      setCopied(false);
                      setError(null);
                    }}
                  />
                </div>
              </form>

              <ul
                className="hub-submission-checks"
                aria-label="Hub submission checks"
              >
                {report.checks
                  .filter(
                    (check) => reportMatchesInput || check.id !== "github",
                  )
                  .map((check) => (
                    <li
                      key={check.id}
                      className="hub-submission-check"
                      data-status={check.status}
                    >
                      <div className="hub-submission-check-head">
                        <span className="hub-submission-check-label">
                          {check.label}
                        </span>
                        <StatusPip
                          tone={checkTone(check.status)}
                          word={checkWord(check.status)}
                        />
                      </div>
                      <p className="hub-submission-check-detail">
                        {check.detail}
                      </p>
                    </li>
                  ))}
              </ul>

              {reportMatchesInput && report.catalogEntryJson && (
                <div className="hub-submission-snippet">
                  <div className="hub-submission-snippet-head">
                    <span className="hub-submission-snippet-title">
                      Entry for <code>catalog.json</code>
                    </span>
                    <button
                      type="button"
                      className="hub-submission-copy"
                      onClick={() => void copyEntry()}
                    >
                      {copied ? (
                        <>
                          <IconCheck size={12} className="tone-live" /> Copied
                        </>
                      ) : (
                        <>
                          <IconCopy size={12} /> Copy entry
                        </>
                      )}
                    </button>
                  </div>
                  <pre className="hub-submission-code">
                    {report.catalogEntryJson}
                  </pre>
                </div>
              )}

              <div className="hub-submission-actions">
                <button
                  type="button"
                  className="button-primary"
                  disabled={!canOpenPr}
                  onClick={() => openExternal(report.prEditUrl)}
                >
                  Open PR on GitHub <IconExternalLink size={12} />
                </button>
              </div>
              {!canOpenPr && (
                <p className="hint">
                  Pass every required check above and click{" "}
                  <strong>Verify GitHub repo</strong> to enable submission.
                </p>
              )}
            </>
          ) : null}
        </div>
      )}
    </details>
  );
}

interface ReleasePlan {
  repo: string;
  branch: string;
  tag: string;
  commit: string;
}

export function PublishRelease({ projectId }: { projectId: string }) {
  const [plan, setPlan] = useState<ReleasePlan | null>(null);
  const [title, setTitle] = useState("");
  const [notes, setNotes] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [url, setUrl] = useState<string | null>(null);

  async function reviewOrPublish() {
    setBusy(true);
    setError(null);
    setUrl(null);
    try {
      if (plan) {
        const link = await invoke<string>("publish_release", {
          id: projectId,
          plan,
          title,
          notes,
        });
        setUrl(link);
        setPlan(null);
        setTitle("");
        setNotes("");
      } else {
        setPlan(
          await invoke<ReleasePlan>("prepare_release", { id: projectId }),
        );
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
      setPlan(null);
    } finally {
      setBusy(false);
    }
  }

  return (
    <details className="pane-details hub-submission">
      <summary>Publish release</summary>
      <div className="hub-submission-content" aria-busy={busy}>
        <p className="hint">
          Update <code>metadata.version</code> in <code>pocket.yaml</code>,
          commit and push to GitHub. Sign in with <code>gh auth login</code> on
          the Pockets host.
        </p>
        {plan && (
          <>
            <p className="hub-submission-nested-note">
              Publish <strong>{plan.tag}</strong> from <code>{plan.repo}</code>{" "}
              on <code>{plan.branch}</code> at{" "}
              <code>{plan.commit.slice(0, 12)}</code> as the latest stable
              release. This makes the update available to Stable users.
            </p>
            <label className="hub-submission-label">
              Release title
              <input
                type="text"
                disabled={busy}
                maxLength={200}
                placeholder={plan.tag}
                value={title}
                onChange={(event) => setTitle(event.currentTarget.value)}
              />
            </label>
            <label className="hub-submission-label">
              Release notes
              <textarea
                rows={4}
                disabled={busy}
                maxLength={16000}
                placeholder="Leave blank to generate notes on GitHub"
                value={notes}
                onChange={(event) => setNotes(event.currentTarget.value)}
              />
            </label>
          </>
        )}
        {error && (
          <p className="error" role="alert">
            {error}
          </p>
        )}
        {url && (
          <p role="status">
            Release published.{" "}
            <a href={url} target="_blank" rel="noopener noreferrer">
              View on GitHub
            </a>
          </p>
        )}
        <div className="hub-submission-actions">
          {plan && (
            <button type="button" disabled={busy} onClick={() => setPlan(null)}>
              Cancel
            </button>
          )}
          <button
            type="button"
            className="button-primary"
            disabled={busy}
            onClick={() => void reviewOrPublish()}
          >
            {plan
              ? busy
                ? "Publishing…"
                : `Publish ${plan.tag} on GitHub`
              : busy
                ? "Checking…"
                : "Review release"}
          </button>
        </div>
      </div>
    </details>
  );
}
