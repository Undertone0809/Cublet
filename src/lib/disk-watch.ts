import type { DiskScan, DiskWatchStatus, getCachedDiskScan, getDiskScanView, getDiskWatchStatus } from "./disk-api";

export function watchingScope(status: DiskWatchStatus | null, source: DiskScan | null, allowProtected: boolean) {
  return !!status?.watching && !!source && status.allowProtected === allowProtected &&
    status.roots.length === source.roots.length &&
    status.roots.every((root, index) => root === source.roots[index]);
}

// A foreground navigation can start and finish during any RPC. The caller
// guards the original navigation generation as well as the currently open path.
export async function pollDiskWatch({
  current, allowProtected, drilledPath, lastGeneration, isCurrent,
  readStatus, readCache, readView, showStatus, adopt, acknowledge,
}: {
  current: DiskScan;
  allowProtected: boolean;
  drilledPath?: string;
  lastGeneration: number;
  isCurrent: () => boolean;
  readStatus: typeof getDiskWatchStatus;
  readCache: typeof getCachedDiskScan;
  readView: typeof getDiskScanView;
  showStatus: (status: DiskWatchStatus) => void;
  adopt: (scan: DiskScan, view: DiskScan | null) => void;
  acknowledge: (generation: number) => void;
}) {
  if (!isCurrent()) return;
  const status = await readStatus();
  if (!isCurrent()) return;
  showStatus(status);
  if (!watchingScope(status, current, allowProtected) || status.autoSyncedGeneration <= lastGeneration) return;
  if (status.scanId === current.scanId && current.status === "complete") {
    acknowledge(status.autoSyncedGeneration);
    return;
  }
  if (!isCurrent()) return;
  const latest = await readCache(current.roots.length === 1 ? current.roots[0] : undefined, allowProtected, current.scanId);
  if (!isCurrent() || !latest || latest.status !== "complete" || latest.scanId !== status.scanId ||
    !watchingScope(status, latest, allowProtected)) return;

  let view: DiskScan | null = null;
  if (drilledPath) {
    if (!isCurrent()) return;
    try {
      view = await readView(latest.scanId, drilledPath);
    } catch (error) {
      // A removed directory no longer has a view. Transient RPC errors leave
      // the generation pending, so the next poll can retry without jumping.
      if (!String(error).includes("not-indexed:")) throw error;
    }
  }
  if (!isCurrent()) return;
  adopt(latest, view?.viewDetailComplete ? view : null);
  acknowledge(status.autoSyncedGeneration);
}
