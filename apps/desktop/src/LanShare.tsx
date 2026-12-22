import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "./api";
import { QrCodeSvg } from "./TailscaleShare";
import "./LanShare.css";

interface Network {
  name: string;
  ip: string;
  prefix: number;
}
interface Settings {
  network: Network;
  port: number;
}
interface Share {
  settings: Settings;
  active: boolean;
  message: string | null;
}
type Shares = Record<string, Share>;

// One snapshot per dashboard, even when the runtime is offline. Revoking a
// listener must remain possible independently of container status.
export function useLanShares(loaded: boolean, operating: boolean) {
  const [shares, setShares] = useState<Shares>({});
  const [unavailable, setUnavailable] = useState(false);
  const sequence = useRef(0);
  const refresh = useCallback(async () => {
    const request = ++sequence.current;
    try {
      const current = await invoke<Shares>("list_lan_shares");
      if (request === sequence.current && current) {
        setShares(current);
        setUnavailable(false);
      }
    } catch {
      if (request === sequence.current) setUnavailable(true);
    }
  }, []);
  const polling = Object.keys(shares).length > 0;
  useEffect(() => {
    if (!loaded) return;
    void refresh();
    window.addEventListener("focus", refresh);
    const timer = polling ? window.setInterval(refresh, 4000) : undefined;
    return () => {
      window.removeEventListener("focus", refresh);
      window.clearInterval(timer);
    };
  }, [loaded, operating, polling, refresh]);
  async function change(id: string, settings: Settings | null) {
    const result = await invoke<Shares>("set_project_lan", { id, settings });
    ++sequence.current;
    setShares(result);
    setUnavailable(false);
  }
  return { shares, unavailable, refresh, change };
}

function defaultPort(url?: string | null) {
  if (url) {
    try {
      return new URL(url).port || "8080";
    } catch {
      /* No address yet. */
    }
  }
  return "8080";
}

export function LanShare({
  lan,
  id,
  minecraft,
  ready,
  busy,
  url,
}: {
  lan: ReturnType<typeof useLanShares>;
  id: string;
  minecraft: boolean;
  ready: boolean;
  busy: boolean;
  url?: string | null;
}) {
  const share = lan.shares[id];
  const [networks, setNetworks] = useState<Network[]>([]);
  const [index, setIndex] = useState(0);
  const [customPort, setPort] = useState<string>();
  const [loading, setLoading] = useState(false);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string>();
  const [copied, setCopied] = useState<string>();
  const port = customPort ?? (minecraft ? "25565" : defaultPort(url));
  const network = networks[index];
  const valid =
    /^\d+$/.test(port) && Number(port) >= 1024 && Number(port) <= 65535;
  const address =
    share && `${share.settings.network.ip}:${share.settings.port}`;
  const webUrl = `http://${address}`;
  const label = lan.unavailable
    ? "Status unavailable"
    : share?.message
      ? "Needs attention"
      : share?.active
        ? address
        : share
          ? "Paused"
          : "Off";

  async function loadNetworks() {
    setLoading(true);
    setError(undefined);
    setNetworks([]);
    setIndex(0);
    try {
      const choices = await invoke<Network[]>("lan_interfaces");
      setNetworks(choices);
      setIndex(choices.length > 1 ? -1 : 0);
      if (!choices.length)
        setError(
          "No private IPv4 address found. Connect to Wi-Fi or Ethernet and refresh.",
        );
    } catch (e) {
      setError(String(e));
    } finally {
      setLoading(false);
    }
  }
  async function save(settings: Settings | null) {
    setSaving(true);
    setError(undefined);
    setCopied(undefined);
    try {
      await lan.change(id, settings);
      if (!settings) await loadNetworks();
    } catch (e) {
      setError(String(e));
      void lan.refresh();
    } finally {
      setSaving(false);
    }
  }
  useEffect(() => {
    if (!copied) return;
    const timer = window.setTimeout(() => setCopied(undefined), 1500);
    return () => window.clearTimeout(timer);
  }, [copied]);
  async function copy(value: string) {
    try {
      await navigator.clipboard.writeText(value);
      setCopied(value);
      setError(undefined);
    } catch {
      setError("Select the address above to copy it manually.");
    }
  }

  return (
    <details
      className="creation-lan"
      onToggle={(event) => {
        if (event.currentTarget.open) {
          void lan.refresh();
          if (!share) void loadNetworks();
        }
      }}
    >
      <summary className="section-disclosure">
        LAN sharing
        <span
          className={`creation-disclosure-meta ${share?.message || lan.unavailable ? "creation-tailscale-meta-warn" : share?.active ? "creation-tailscale-meta-active" : ""}`}
        >
          {label}
        </span>
      </summary>
      <div className="creation-tailscale-body">
        {share ? (
          <>
            <div className="creation-tailscale-row">
              <div className="creation-tailscale-label">
                <span>
                  {address} · {share.settings.network.name}
                </span>
                <p className="hint">
                  {share.message ??
                    (share.active
                      ? "Anyone on this subnet can connect. Pockets adds no login or encryption."
                      : "Sharing resumes when this Pocket is ready on the approved network.")}
                </p>
              </div>
              <button
                type="button"
                disabled={saving}
                onClick={() => void save(null)}
              >
                Turn off LAN sharing
              </button>
            </div>
            {share.active && !lan.unavailable && address && (
              <div className="creation-tailscale-qr-block">
                <QrCodeSvg
                  value={webUrl}
                  size={116}
                  label="Scan to open the LAN web page"
                />
                <div className="creation-tailscale-qr-copy">
                  <code>{webUrl}</code>
                  <p className="hint">
                    {minecraft
                      ? `Join in Minecraft Java with ${address}. Scan for the dashboard.`
                      : "Scan to open in a browser on the same local network."}
                  </p>
                  <div className="creation-tailscale-actions">
                    <button type="button" onClick={() => void copy(webUrl)}>
                      {copied === webUrl ? "Copied" : "Copy web URL"}
                    </button>
                    <button type="button" onClick={() => void copy(address)}>
                      {copied === address
                        ? "Copied"
                        : minecraft
                          ? "Copy server address"
                          : "Copy host and port"}
                    </button>
                  </div>
                </div>
              </div>
            )}
          </>
        ) : (
          <>
            <p className="hint">
              {minecraft
                ? "Share the dashboard and Minecraft Java server on one TCP port."
                : "Share this Pocket’s installed TCP service."}{" "}
              Anyone on the selected subnet can connect. Pockets adds no login
              or encryption. Only share on a trusted network.
            </p>
            <div className="lan-fields">
              <label>
                Local address
                <select
                  value={index}
                  disabled={!networks.length || saving}
                  onChange={(event) => setIndex(Number(event.target.value))}
                >
                  {networks.length > 1 && (
                    <option value={-1} disabled>
                      Choose an address
                    </option>
                  )}
                  {!networks.length && (
                    <option value={0}>
                      {loading ? "Checking…" : "No address"}
                    </option>
                  )}
                  {networks.map((net, i) => (
                    <option key={i} value={i}>
                      {net.ip}/{net.prefix} · {net.name}
                    </option>
                  ))}
                </select>
              </label>
              <label>
                TCP port
                <input
                  type="number"
                  min={1024}
                  max={65535}
                  value={port}
                  disabled={saving}
                  onChange={(event) => setPort(event.target.value)}
                />
              </label>
              <button
                type="button"
                disabled={loading || saving}
                onClick={() => {
                  void lan.refresh();
                  void loadNetworks();
                }}
              >
                Refresh
              </button>
            </div>
            {!valid && (
              <p className="error">Choose a port from 1024 to 65535.</p>
            )}
            {!ready && (
              <p className="hint">
                Start the Pocket and wait until it’s ready to share.
              </p>
            )}
            <div className="creation-tailscale-actions">
              <button
                type="button"
                disabled={
                  busy ||
                  saving ||
                  loading ||
                  !ready ||
                  !network ||
                  !valid ||
                  lan.unavailable
                }
                onClick={() => void save({ network, port: Number(port) })}
              >
                {saving ? "Sharing…" : "Share on LAN"}
              </button>
            </div>
          </>
        )}
        <p className="hint">
          Sharing pauses when the Pocket stops. Restarting the Pockets daemon or
          detecting an address change ends approval. Turn sharing off before
          switching networks. Closing this tab leaves sharing on.
        </p>
        {error && (
          <p role="alert" className="error">
            {error}
          </p>
        )}
      </div>
    </details>
  );
}
