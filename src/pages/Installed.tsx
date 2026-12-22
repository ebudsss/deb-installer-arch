import { useCallback, useEffect, useMemo, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import brandSymbol from "../assets/brand-symbol.png";
import { api, type InstalledEntry, type PackageUpdateInfo } from "../lib/api";
import { useI18n } from "../lib/i18n";
import { useToast } from "../components/toast";
import {
  Banner,
  Button,
  Card,
  EmptyState,
  IconButton,
  Modal,
  Pill,
  SectionHeader,
  Skeleton,
  StatCard,
} from "../components/ui";
import {
  IconBox,
  IconCheck,
  IconClock,
  IconFolder,
  IconPackage,
  IconRefresh,
  IconPlay,
  IconSearch,
  IconTrash,
  IconX,
  IconLink,
} from "../components/icons";

type Filter = "all" | "installed" | "pending";

function isInstalled(record: InstalledEntry): boolean {
  return record.installed_at !== null && record.uninstalled_at === null;
}

export function Installed({
  onError,
  onGoHome,
}: {
  onError: (message: string) => void;
  onGoHome: () => void;
}) {
  const { t } = useI18n();
  const toast = useToast();
  const [records, setRecords] = useState<InstalledEntry[] | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [target, setTarget] = useState<InstalledEntry | null>(null);
  const [query, setQuery] = useState("");
  const [filter, setFilter] = useState<Filter>("all");
  const [log, setLog] = useState<string[]>([]);
  const [editTarget, setEditTarget] = useState<InstalledEntry | null>(null);
  const [editUrl, setEditUrl] = useState("");
  const [savingSource, setSavingSource] = useState(false);
  const [updateCheckResults, setUpdateCheckResults] = useState<Map<string, PackageUpdateInfo>>(
    new Map()
  );
  const [checkingUpdates, setCheckingUpdates] = useState<Set<string>>(new Set());
  const [updating, setUpdating] = useState<string | null>(null);
  const [updateStatus, setUpdateStatus] = useState("");

  useEffect(() => {
    const pending = listen<{ message: string }>("progress", (event) =>
      setUpdateStatus(event.payload.message),
    );
    return () => {
      void pending.then((off) => off());
    };
  }, []);

  const reload = useCallback(() => {
    api
      .listInstalled()
      .then(setRecords)
      .catch((e) => {
        setRecords([]);
        onError(String(e));
      });
  }, [onError]);

  useEffect(() => {
    reload();
  }, [reload]);

  const stats = useMemo(() => {
    const list = records ?? [];
    const installed = list.filter(isInstalled).length;
    return {
      total: list.length,
      installed,
      pending: list.length - installed,
    };
  }, [records]);

  const visible = useMemo(() => {
    const list = records ?? [];
    const needle = query.trim().toLowerCase();
    return list.filter((record) => {
      if (filter === "installed" && !isInstalled(record)) return false;
      if (filter === "pending" && isInstalled(record)) return false;
      if (!needle) return true;
      return (
        record.pkgname.toLowerCase().includes(needle) ||
        record.deb_name.toLowerCase().includes(needle) ||
        record.deb_version.toLowerCase().includes(needle)
      );
    });
  }, [records, query, filter]);

  const pendingUpdates = useMemo(
    () =>
      visible
        .filter((r) => isInstalled(r) && updateCheckResults.get(r.pkgname)?.update_available)
        .map((r) => r.pkgname),
    [visible, updateCheckResults],
  );

  const checkableSources = useMemo(
    () => visible.filter((record) => record.source_url && record.source_url.trim() !== "").length,
    [visible],
  );

  async function open(record: InstalledEntry) {
    try {
      await api.launch(record.pkgname);
    } catch (e) {
      onError(String(e));
    }
  }

  async function uninstall(record: InstalledEntry) {
    setBusy(record.pkgname);
    setLog([]);
    try {
      const outcome = await api.uninstall(record.pkgname);
      setLog(outcome.log);
      if (outcome.success) {
        toast.success(t("installed.uninstallDone"));
      } else {
        onError(outcome.diagnosis_message ?? t("installed.removeFailed"));
      }
      reload();
    } catch (e) {
      onError(String(e));
    } finally {
      setBusy(null);
      setTarget(null);
    }
  }

  async function startEditingSource(record: InstalledEntry) {
    setEditTarget(record);
    setEditUrl(record.source_url ?? "");
  }

  async function saveSourceUrl() {
    if (!editTarget) return;
    setSavingSource(true);
    try {
      await api.updateSourceUrl(editTarget.pkgname, editUrl || null);
      toast.success(t("installed.sourceUrlSaved"));
      setEditTarget(null);
      setEditUrl("");
      reload();
    } catch (e) {
      onError(String(e));
    } finally {
      setSavingSource(false);
    }
  }

  /** Satu pembaruan; mengembalikan true bila paket berhasil terpasang ulang. */
  async function runUpdate(pkgname: string): Promise<boolean> {
    setUpdating(pkgname);
    setUpdateStatus("");
    try {
      const outcome = await api.updatePackage(pkgname);
      if (!outcome.success) {
        onError(`${pkgname}: ${outcome.diagnosis_message ?? t("installed.updateFailed")}`);
        return false;
      }
      setUpdateCheckResults((prev) => {
        const next = new Map(prev);
        next.delete(pkgname);
        return next;
      });
      return true;
    } catch (e) {
      onError(`${pkgname}: ${String(e)}`);
      return false;
    } finally {
      setUpdating(null);
      setUpdateStatus("");
      reload();
    }
  }

  async function updateOne(pkgname: string) {
    if (await runUpdate(pkgname)) toast.success(t("installed.updateDone"));
  }

  async function updateAll() {
    // Berurutan: tiap pembaruan memanggil pkexec dan menulis riwayat.
    for (const pkgname of pendingUpdates) {
      if (!(await runUpdate(pkgname))) break;
    }
    toast.success(t("installed.updateAllDone"));
  }

  async function checkUpdatesForVisible() {
    const packages = visible
      .filter((r) => r.source_url && r.source_url.trim() !== "")
      .map((r) => r.pkgname);
    if (packages.length === 0) {
      toast.info(t("installed.noSourceUrl"));
      return;
    }
    setCheckingUpdates((prev) => new Set([...prev, ...packages]));
    try {
      const results = await api.checkPackageUpdates(packages);
      const map = new Map<string, PackageUpdateInfo>();
      for (const r of results) {
        map.set(r.pkgname, r);
      }
      setUpdateCheckResults(map);
      const hasUpdate = results.some((r) => r.update_available);
      if (hasUpdate) {
        toast.success(t("installed.updateFound"));
      } else {
        toast.info(t("installed.noUpdateFound"));
      }
    } catch (e) {
      onError(String(e));
    } finally {
      setCheckingUpdates((prev) => {
        const next = new Set(prev);
        for (const p of packages) next.delete(p);
        return next;
      });
    }
  }

  return (
    <div className="mx-auto flex h-full min-h-0 w-full max-w-[64rem] flex-col gap-5">
      <header className="flex shrink-0 flex-wrap items-start justify-between gap-3">
        <div className="min-w-0">
          <h1 className="text-[22px] font-semibold leading-tight tracking-tight">
            {t("installed.title")}
          </h1>
          <p className="mt-1 max-w-lg text-[13px] leading-relaxed text-[var(--muted)]">
            {t("installed.subtitle")}
          </p>
        </div>
        <Button variant="ghost" size="sm" onClick={reload}>
          <IconRefresh size={14} />
          {t("common.refresh")}
        </Button>
      </header>

      {records === null ? (
        <div className="grid shrink-0 gap-2.5 sm:grid-cols-3">
          {[0, 1, 2].map((i) => (
            <div
              key={i}
              className="rounded-xl border border-[var(--border)] bg-[var(--surface)] px-3.5 py-3"
            >
              <Skeleton width="45%" height={10} />
              <div className="mt-2.5">
                <Skeleton width="30%" height={20} />
              </div>
            </div>
          ))}
        </div>
      ) : (
        <div className="grid shrink-0 gap-2.5 sm:grid-cols-3">
          <StatCard
            label={t("installed.stat.total")}
            value={stats.total}
            hint={t("installed.stat.totalHint")}
            icon={<IconPackage size={14} />}
          />
          <StatCard
            label={t("installed.stat.installed")}
            value={stats.installed}
            hint={t("installed.stat.installedHint")}
            icon={<IconCheck size={14} />}
            tone="success"
          />
          <StatCard
            label={t("installed.stat.pending")}
            value={stats.pending}
            hint={t("installed.stat.pendingHint")}
            icon={<IconClock size={14} />}
            tone="accent"
          />
        </div>
      )}

      {records !== null && records.length === 0 ? (
        <EmptyState
          illustration={<img src={brandSymbol} alt="" className="h-20 w-20 object-contain" />}
          title={t("installed.empty")}
          description={t("installed.emptyBody")}
          action={<Button onClick={onGoHome}>{t("installed.emptyAction")}</Button>}
        />
      ) : records !== null ? (
        <Card className="flex min-h-0 flex-1 flex-col overflow-hidden">
          {/* Toolbar */}
          <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-[var(--border)] px-3 py-2.5">
            <div className="relative min-w-[12rem] flex-1">
              <span className="pointer-events-none absolute left-2.5 top-1/2 -translate-y-1/2 text-[var(--faint)]">
                <IconSearch size={14} />
              </span>
              <input
                value={query}
                onChange={(event) => setQuery(event.target.value)}
                placeholder={t("installed.search")}
                aria-label={t("installed.search")}
                className="h-8 w-full rounded-lg border border-[var(--border)] bg-[var(--bg-2)] pl-8 pr-8 text-[12.5px] text-[var(--fg)] placeholder:text-[var(--faint)] focus:border-[var(--accent)] focus:outline-none"
              />
              {query ? (
                <button
                  onClick={() => setQuery("")}
                  aria-label={t("common.cancel")}
                  className="absolute right-2 top-1/2 -translate-y-1/2 rounded p-0.5 text-[var(--faint)] hover:text-[var(--fg)]"
                >
                  <IconX size={12} />
                </button>
              ) : null}
            </div>
            <div className="flex items-center gap-0.5 rounded-lg bg-[var(--surface-2)] p-0.5">
              {(
                [
                  ["all", t("installed.stat.total")],
                  ["installed", t("installed.stat.installed")],
                  ["pending", t("installed.stat.pending")],
                ] as const
              ).map(([id, label]) => (
                <button
                  key={id}
                  onClick={() => setFilter(id)}
                  aria-pressed={filter === id}
                  className={`rounded-md px-2 py-1 text-[11.5px] font-medium transition-colors ${
                    filter === id
                      ? "bg-[var(--surface)] text-[var(--fg)] shadow-[var(--shadow-sm)]"
                      : "text-[var(--muted)] hover:text-[var(--fg)]"
                  }`}
                >
                  {label}
                </button>
              ))}
            </div>
            <Button
              variant="ghost"
              size="sm"
              onClick={() => void checkUpdatesForVisible()}
              disabled={checkableSources === 0 || checkingUpdates.size > 0}
              title={t("installed.checkUpdates")}
            >
              <IconRefresh
                size={13}
                className={checkingUpdates.size > 0 ? "animate-spin" : undefined}
              />
              {checkingUpdates.size > 0 ? t("installed.checking") : t("installed.checkUpdates")}
            </Button>
            {pendingUpdates.length > 0 ? (
              <Button
                variant="primary"
                size="sm"
                onClick={() => void updateAll()}
                disabled={updating !== null}
              >
                <IconRefresh size={13} className={updating !== null ? "animate-spin" : undefined} />
                {`${t("installed.updateAll")} (${pendingUpdates.length})`}
              </Button>
            ) : null}
            <IconButton label={t("common.refresh")} onClick={reload}>
              <IconRefresh size={14} />
            </IconButton>
          </div>

          {visible.length === 0 ? (
            <div className="px-4 py-10 text-center">
              <p className="text-[13px] font-medium">{t("installed.searchEmpty")}</p>
              <p className="mt-1 text-[12px] text-[var(--muted)]">{t("installed.searchEmptyBody")}</p>
            </div>
          ) : (
            <div
              className="min-h-0 flex-1 overflow-auto overscroll-x-contain"
              role="region"
              aria-label={t("installed.tableRegion")}
              tabIndex={0}
            >
              <table className="w-full min-w-[40rem] border-collapse text-left">
                <thead>
                  <tr className="border-b border-[var(--border)] text-[10.5px] uppercase tracking-wider text-[var(--faint)]">
                    <th className="sticky top-0 z-10 bg-[var(--surface)] px-3.5 py-2 font-medium">
                      {t("installed.package")}
                    </th>
                    <th className="sticky top-0 z-10 bg-[var(--surface)] px-3.5 py-2 font-medium">
                      {t("installed.version")}
                    </th>
                    <th className="sticky top-0 z-10 bg-[var(--surface)] px-3.5 py-2 font-medium">
                      {t("installed.status")}
                    </th>
                    <th className="sticky top-0 z-10 bg-[var(--surface)] px-3.5 py-2 font-medium">
                      {t("installed.source")}
                    </th>
                    <th className="sticky top-0 z-10 bg-[var(--surface)] px-3.5 py-2 text-right font-medium">
                      {t("installed.actions")}
                    </th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-[var(--border)]">
                  {visible.map((record) => {
                    const installed = isInstalled(record);
                    const removed = record.uninstalled_at !== null;
                    return (
                      <tr
                        key={record.id}
                        className="group transition-colors hover:bg-[var(--surface-2)]"
                      >
                        <td className="px-3.5 py-2.5">
                          <div className="flex items-center gap-2.5">
                            <span className="grid h-7 w-7 shrink-0 place-items-center rounded-lg bg-[var(--surface-2)] text-[var(--accent)]">
                              <IconBox size={13} />
                            </span>
                            <code className="truncate text-[12.5px] font-medium">
                              {record.pkgname}
                            </code>
                          </div>
                        </td>
                        <td className="whitespace-nowrap px-3.5 py-2.5 text-[12.5px] tabular-nums text-[var(--muted)]">
                          {record.pkgver}
                        </td>
                        <td className="px-3.5 py-2.5">
                          {installed ? (
                            <Pill tone="success">{t("installed.installed")}</Pill>
                          ) : removed ? (
                            <Pill tone="neutral">{t("installed.removed")}</Pill>
                          ) : (
                            <Pill tone="accent">{t("installed.converted")}</Pill>
                          )}
                        </td>
                        <td className="max-w-[16rem] px-3.5 py-2.5">
                          <div className="truncate text-[12px]">{record.deb_name}</div>
                          <div className="mt-0.5 flex items-center gap-1">
                            {record.source_url && record.source_url.trim() !== "" ? (
                              <a
                                href={record.source_url}
                                target="_blank"
                                rel="noreferrer"
                                className="inline-flex items-center gap-1 truncate text-[10.5px] text-[var(--accent)] hover:underline"
                                title={record.source_url}
                              >
                                <IconLink size={9} className="shrink-0" />
                                <span className="truncate">{record.source_url}</span>
                              </a>
                            ) : (
                              <span className="truncate text-[10.5px] text-[var(--faint)]">
                                {t("installed.noSourceUrl")}
                              </span>
                            )}
                          </div>
                          <div className="mt-0.5 flex items-center gap-1 truncate text-[10.5px] text-[var(--faint)]">
                            <IconFolder size={9} className="shrink-0" />
                            <span className="truncate">{record.deb_path}</span>
                          </div>
                        </td>
                        <td className="whitespace-nowrap px-3.5 py-2.5">
                          <div className="flex items-center justify-end gap-1.5">
                            {installed && record.launcher ? (
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => void open(record)}
                                title={t("installed.openHint")}
                              >
                                <IconPlay size={12} />
                                {t("installed.open")}
                              </Button>
                            ) : null}
                            {checkingUpdates.has(record.pkgname) ? (
                              <span className="flex items-center gap-1 text-[10.5px] text-[var(--muted)]">
                                <span className="inline-block h-3 w-3 rounded-full border-2 border-[var(--border-strong)] border-t-[var(--accent)] animate-spin" />
                                {t("installed.checking")}
                              </span>
                            ) : null}
                            {!checkingUpdates.has(record.pkgname) && updateCheckResults.has(record.pkgname) ? (
                              <span className="flex max-w-[14rem] min-w-0 items-center gap-1">
                                {(() => {
                                  const info = updateCheckResults.get(record.pkgname);
                                  if (!info) return null;
                                  if (info.update_available) {
                                    return (
                                      <Button
                                        variant="primary"
                                        size="sm"
                                        onClick={() => void updateOne(record.pkgname)}
                                        disabled={updating !== null || !installed}
                                        title={updating === record.pkgname ? updateStatus : undefined}
                                      >
                                        <IconRefresh
                                          size={12}
                                          className={updating === record.pkgname ? "animate-spin" : undefined}
                                        />
                                        {updating === record.pkgname
                                          ? updateStatus || t("installed.updating")
                                          : `${t("installed.updateTo")} ${info.latest_version ?? ""}`}
                                      </Button>
                                    );
                                  }
                                  if (info.error) {
                                    return (
                                      <>
                                        <IconX size={12} className="shrink-0 text-[var(--error)]" />
                                        <span
                                          className="truncate text-[10.5px] text-[var(--error)]"
                                          title={info.error}
                                        >
                                          {info.error}
                                        </span>
                                      </>
                                    );
                                  }
                                  return (
                                    <span className="truncate text-[10.5px] text-[var(--muted)]">
                                      {t("installed.noUpdateFound")}
                                    </span>
                                  );
                                })()}
                              </span>
                            ) : null}
                            {installed ? (
                              <Button
                                variant="ghost"
                                size="sm"
                                onClick={() => startEditingSource(record)}
                                title={t("installed.editSource")}
                              >
                                <IconLink size={12} />
                                {t("installed.editSource")}
                              </Button>
                            ) : null}
                            {installed ? (
                              <Button
                                variant="danger"
                                size="sm"
                                onClick={() => setTarget(record)}
                                disabled={busy === record.pkgname}
                              >
                                {busy === record.pkgname ? (
                                  <IconRefresh size={13} className="animate-spin" />
                                ) : (
                                  <IconTrash size={13} />
                                )}
                                {t("installed.uninstall")}
                              </Button>
                            ) : null}
                          </div>
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )}
        </Card>
      ) : null}

      {log.length > 0 ? (
        <section className="shrink-0">
          <SectionHeader title={t("progress.log")} />
          <Card className="p-0">
            <pre className="log max-h-52 overflow-auto p-3.5">{log.join("\n")}</pre>
          </Card>
        </section>
      ) : null}

      <Modal
        open={target !== null}
        onClose={() => setTarget(null)}
        title={t("installed.confirmTitle")}
        description={t("installed.confirmBody")}
        footer={
          <>
            <Button variant="ghost" onClick={() => setTarget(null)}>
              {t("common.cancel")}
            </Button>
            <Button
              variant="danger"
              onClick={() => target && void uninstall(target)}
              disabled={busy !== null}
            >
              {busy !== null ? <IconRefresh size={13} className="animate-spin" /> : <IconTrash size={13} />}
              {t("installed.uninstall")}
            </Button>
          </>
        }
      >
        {target ? (
          <div className="rounded-lg border border-[var(--border)] bg-[var(--bg-2)] px-3 py-2.5">
            <div className="flex items-center gap-2">
              <code className="text-[13px] font-medium">{target.pkgname}</code>
              <span className="text-[12px] tabular-nums text-[var(--muted)]">{target.pkgver}</span>
            </div>
            <div className="mt-1 truncate text-[11px] text-[var(--faint)]">{target.deb_path}</div>
          </div>
        ) : null}
        <div className="mt-3">
          <Banner tone="warning">{t("installed.confirmWarning")}</Banner>
        </div>
      </Modal>

      <Modal
        open={editTarget !== null}
        onClose={() => {
          setEditTarget(null);
          setEditUrl("");
        }}
        title={t("installed.editSourceUrlTitle")}
        description={t("installed.editSourceUrlDescription")}
        footer={
          <>
            <Button variant="ghost" onClick={() => setEditTarget(null)}>
              {t("common.cancel")}
            </Button>
            <Button
              variant="primary"
              onClick={() => void saveSourceUrl()}
              disabled={savingSource || editUrl.trim() === ""}
            >
              {savingSource ? (
                <>
                  <IconRefresh size={13} className="animate-spin" />
                  {t("installed.savingSource")}
                </>
              ) : (
                t("installed.saveSource")
              )}
            </Button>
          </>
        }
      >
        {editTarget && (
          <div className="space-y-3">
            <div className="rounded-lg border border-[var(--border)] bg-[var(--bg-2)] px-3 py-2.5">
              <div className="flex items-center gap-2">
                <code className="text-[13px] font-medium">{editTarget.pkgname}</code>
                <span className="text-[12px] tabular-nums text-[var(--muted)]">{editTarget.pkgver}</span>
              </div>
            </div>
            <div>
              <label className="block text-[12px] font-medium text-[var(--muted)]">
                {t("installed.sourceUrlLabel")}
              </label>
              <input
                type="url"
                value={editUrl}
                onChange={(e) => setEditUrl(e.target.value)}
                placeholder={t("installed.sourceUrlPlaceholder")}
                className="mt-1 w-full rounded-lg border border-[var(--border)] bg-[var(--bg-2)] px-3 py-2 text-[13px] placeholder:text-[var(--faint)] focus:border-[var(--accent)] focus:outline-none"
              />
              <p className="mt-1 text-[11px] text-[var(--faint)]">
                {t("installed.sourceUrlHint")}
              </p>
            </div>
          </div>
        )}
      </Modal>
    </div>
  );
}
