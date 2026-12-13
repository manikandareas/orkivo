import { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { X } from "lucide-react";
import { getVersion } from "@tauri-apps/api/app";
import { Button } from "@/components/ui/button";
import { api, errorMessage, type AppRelease } from "@/ipc";
import { playSound } from "@/lib/sound";

const UPDATE_CHECK_MS = 6 * 60 * 60 * 1000;

type Status = "checking" | "ready" | "installing" | "installed" | "failed";

export function AppUpdates({ sessionActive, toastRoot }: { sessionActive: boolean; toastRoot: HTMLElement | null }) {
  const [version, setVersion] = useState<string>();
  const [release, setRelease] = useState<AppRelease | null>(null);
  // The newest release found; stays marked beside the version after the toast is dismissed.
  const [available, setAvailable] = useState<AppRelease | null>(null);
  const [status, setStatus] = useState<Status>("ready");
  const [message, setMessage] = useState("");
  // A dismissed version is not shown again by the periodic check; a newer one is.
  const dismissed = useRef<string | null>(null);
  const announced = useRef<string | null>(null);

  async function check() {
    setStatus("checking");
    setMessage("");
    try {
      const latest = await api.checkAppUpdate();
      setRelease(latest);
      setAvailable(latest);
      setStatus("ready");
    } catch {
      setRelease(null);
      setStatus("ready");
    }
  }

  useEffect(() => {
    let current = true;
    void getVersion().then((value) => {
      if (current) setVersion(value);
    }, () => {});
    const poll = () => void api.checkAppUpdate().then((latest) => {
      // A failed or empty check keeps any release already shown.
      if (!current || !latest) return;
      setAvailable(latest);
      if (latest.version !== dismissed.current) setRelease(latest);
      if (latest.version === announced.current) return;
      announced.current = latest.version;
      void api.notifyAway(`Orkivo ${latest.version} is available`, "Open Orkivo to update.", null).then((away) => { if (away) playSound("finished"); });
    }, () => {});
    poll();
    // Long-running windows still hear about new releases.
    const timer = window.setInterval(poll, UPDATE_CHECK_MS);
    return () => { current = false; window.clearInterval(timer); };
  }, []);

  async function openReleases() {
    try {
      await api.openAppReleases();
    } catch (error) {
      setMessage(errorMessage(error));
    }
  }

  async function install() {
    if (!release?.canInstall || sessionActive) return;
    setStatus("installing");
    setMessage("Downloading and verifying update…");
    try {
      await api.installAppUpdate(release.version);
      setStatus("installed");
      setMessage("Update installed. Close and reopen Orkivo to use it.");
    } catch (error) {
      setStatus("failed");
      setMessage(errorMessage(error));
    }
  }

  const busy = status === "checking" || status === "installing";

  return (
    <>
      {version && (
        <p className="relative mt-1.5 flex items-center justify-end gap-2 font-mono text-xs font-normal tracking-normal">
          {available && status !== "installed" && (
            <button type="button" aria-label={`Orkivo v${available.version} available: show update`}
              className="inline-flex items-center gap-1 rounded-sm bg-primary px-1.5 py-0.5 text-primary-foreground hover:opacity-90"
              onClick={() => { dismissed.current = null; setRelease(available); }}>
              <span aria-hidden className="size-1.5 rounded-full bg-current" /> Update v{available.version}
            </button>
          )}
          <span aria-label="Installed Orkivo version">v{version}</span>
        </p>
      )}
      {release && toastRoot && createPortal(
        <section aria-label="Orkivo update" className="pointer-events-auto border border-border bg-card p-3 text-sm text-card-foreground shadow-lg">
          <div className="flex items-start justify-between gap-3">
            <div role="status" className="min-w-0 space-y-1 break-words">
              {status !== "installed" && <p className="font-semibold">Orkivo v{release.version} available</p>}
              {message && <p>{message}</p>}
              {release.canInstall && sessionActive && status !== "installed" && (
                <p>Stop active sessions to update.</p>
              )}
            </div>
            <Button variant="ghost" size="icon-xs" aria-label="Dismiss update notification"
              disabled={busy} onClick={() => { dismissed.current = release.version; setRelease(null); }}><X aria-hidden /></Button>
          </div>
          {status !== "installed" && (
            <div className="mt-2 flex flex-wrap items-center gap-x-3 gap-y-1">
              {release.canInstall && <Button size="xs" onClick={install}
                disabled={busy || sessionActive}>Update now</Button>}
              <Button variant="link" size="xs" className="h-auto p-0" onClick={openReleases}>Open releases</Button>
              <Button variant="link" size="xs" className="h-auto p-0" disabled={busy} onClick={check}>
                {status === "checking" ? "Checking…" : "Check for updates"}
              </Button>
            </div>
          )}
        </section>,
        toastRoot,
      )}
    </>
  );
}
