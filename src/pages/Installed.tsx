import { useCallback, useEffect, useMemo, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import brandSymbol from "../assets/brand-symbol.png";
import { api, type InstalledEntry, type PackageUpdateInfo } from "../lib/api";
import { useI18n } from "../lib/i18n";
import { useToast } from "../components/toast";
import { RowMenu } from "../components/menu";
import { getUpdateCache, setUpdateCache } from "../lib/updateCache";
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
} from "../components/ui";
import {
  IconBox,
  IconCheck,
  IconLink,
  IconPlay,
  IconRefresh,
  IconSearch,
  IconTrash,
  IconX,
} from "../components/icons";

type Filter = "all" | "installed" | "pending";

function isInstalled(record: InstalledEntry): boolean {
  return record.installed_at !== null && record.uninstalled_at === null;
}

/** `https://github.com/owner/repo/releases/...` → `owner/repo`. */
function shortSource(url: string): string {
  const match = url.match(/github\.com\/([^/]+\/[^/#?]+)/i);
  return match ? match[1] : url;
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
    getUpdateCache,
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

  useEffect(() => {
    setUpdateCache(updateCheckResults);
  }, [updateCheckResults]);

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

  /** Hasil cek hanya berlaku untuk versi yang diperiksa. */
  function updateInfoFor(record: InstalledEntry): PackageUpdateInfo | undefined {
    const info = updateCheckResults.get(record.pkgname);
    return info && info.current_version === record.deb_version ? info : undefined;
  }

  const pendingUpdates = useMemo(
    () =>
      visible
        .filter((r) => isInstalled(r) && updateInfoFor(r)?.update_available)
        .map((r) => r.pkgname),
    // eslint-disable-next-line react-hooks/exhaustive-deps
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

  async function forget(record: InstalledEntry) {
    try {
      await api.deleteRecord(record.pkgname);
      reload();
    } catch (e) {
      onError(String(e));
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

  const filterTabs = [
    ["all", t("installed.stat.total"), stats.total],
    ["installed", t("installed.stat.installed"), stats.installed],
    ["pending", t("installed.stat.pending"), stats.pending],
  ] as const;

  return (
    <div className="mx-auto flex w-full max-w-[64rem] flex-col gap-4">
      <header className="min-w-0">
        <h1 className="text-[22px] font-semibold leading-tight tracking-tight">
          {t("installed.title")}
        </h1>
        <p className="mt-1 max-w-lg text-[13px] leading-relaxed text-[var(--muted)]">
          {t("installed.subtitle")}
        </p>
      </header>

      {records === null ? (
        <Card className="divide-y divide-[var(--border)]">
          {[0, 1, 2].map((i) => (
            <div key={i} className="px-3.5 py-3.5">
              <Skeleton width="35%" height={12} />
              <div className="mt-2.5">
                <Skeleton width="55%" height={10} />
              </div>
            </div>
          ))}
        </Card>
      ) : records.length === 0 ? (
        <EmptyState
          illustration={<img src={brandSymbol} alt="" className="h-20 w-20 object-contain" />}
          title={t("installed.empty")}
          description={t("installed.emptyBody")}
          action={<Button onClick={onGoHome}>{t("installed.emptyAction")}</Button>}
        />
      ) : (
        <>
          {/* Toolbar menempel di atas saat halaman digulir. */}
          <div className="sticky top-0 z-10 flex flex-wrap items-center gap-2 rounded-xl border border-[var(--border)] bg-[var(--surface)] px-3 py-2.5 shadow-[var(--shadow-sm)]">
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
              {filterTabs.map(([id, label, count]) => (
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
                  {label} <span className="tabular-nums text-[var(--faint)]">{count}</span>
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
            <Card className="px-4 py-10 text-center">
              <p className="text-[13px] font-medium">{t("installed.searchEmpty")}</p>
              <p className="mt-1 text-[12px] text-[var(--muted)]">{t("installed.searchEmptyBody")}</p>
            </Card>
          ) : (
            <Card>
              <ul aria-label={t("installed.tableRegion")} className="divide-y divide-[var(--border)]">
                {visible.map((record) => {
                  const installed = isInstalled(record);
                  const removed = record.uninstalled_at !== null;
                  const checking = checkingUpdates.has(record.pkgname);
                  const info = updateInfoFor(record);
                  const hasUpdate = installed && info?.update_available === true;
                  const hasSource = !!record.source_url && record.source_url.trim() !== "";
                  const isUpdating = updating === record.pkgname;

                  const menuItems = [
                    ...(installed
                      ? [
                          {
                            label: t("installed.editSource"),
                            icon: <IconLink size={13} />,
                            onSelect: () => void startEditingSource(record),
                          },
                          {
                            label: t("installed.uninstall"),
                            icon: <IconTrash size={13} />,
                            danger: true,
                            disabled: busy === record.pkgname,
                            onSelect: () => setTarget(record),
                          },
                        ]
                      : [
                          {
                            label: t("installed.forget"),
                            icon: <IconX size={13} />,
                            onSelect: () => void forget(record),
                          },
                        ]),
                  ];

                  return (
                    <li
                      key={record.id}
                      className="flex flex-wrap items-center gap-x-3 gap-y-2 px-3.5 py-3 transition-colors hover:bg-[var(--surface-2)]"
                    >
                      <div className="min-w-0 flex-1 basis-64">
                        <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
                          <span className="grid h-6 w-6 shrink-0 place-items-center rounded-md bg-[var(--surface-2)] text-[var(--accent)]">
                            <IconBox size={12} />
                          </span>
                          <code className="text-[13px] font-medium">{record.pkgname}</code>
                          <span className="text-[12px] tabular-nums text-[var(--muted)]">
                            {record.pkgver}
                          </span>
                          {installed ? (
                            <Pill tone="success">{t("installed.installed")}</Pill>
                          ) : removed ? (
                            <Pill tone="neutral">{t("installed.removed")}</Pill>
                          ) : (
                            <Pill tone="accent">{t("installed.converted")}</Pill>
                          )}
                        </div>

                        <div
                          className="mt-1 flex min-w-0 items-center gap-1.5 text-[11px] text-[var(--faint)]"
                          title={record.deb_path}
                        >
                          <span className="truncate">{record.deb_name}</span>
                          <span aria-hidden>·</span>
                          {hasSource ? (
                            <a
                              href={record.source_url ?? undefined}
                              target="_blank"
                              rel="noreferrer"
                              title={record.source_url ?? undefined}
                              className="inline-flex min-w-0 items-center gap-1 text-[var(--accent)] hover:underline"
                            >
                              <IconLink size={10} className="shrink-0" />
                              <span className="truncate">{shortSource(record.source_url ?? "")}</span>
                            </a>
                          ) : (
                            <span className="truncate">{t("installed.noSourceUrl")}</span>
                          )}
                        </div>

                        {checking ? (
                          <p className="mt-1.5 flex items-center gap-1.5 text-[11px] text-[var(--muted)]">
                            <span className="inline-block h-3 w-3 animate-spin rounded-full border-2 border-[var(--border-strong)] border-t-[var(--accent)]" />
                            {t("installed.checking")}
                          </p>
                        ) : info?.error ? (
                          <p className="mt-1.5 flex items-start gap-1.5 break-words text-[11px] text-[var(--error)]">
                            <IconX size={12} className="mt-px shrink-0" />
                            {info.error}
                          </p>
                        ) : hasUpdate ? (
                          <p className="mt-1.5 flex items-center gap-1.5 text-[11px] text-[var(--success)]">
                            <IconCheck size={12} className="shrink-0" />
                            {t("installed.updateAvailable")}:{" "}
                            <span className="tabular-nums">
                              {record.deb_version} → {info?.latest_version}
                            </span>
                          </p>
                        ) : info ? (
                          <p className="mt-1.5 text-[11px] text-[var(--muted)]">
                            {t("installed.upToDate")}
                          </p>
                        ) : null}
                        {isUpdating && updateStatus ? (
                          <p className="mt-1 text-[11px] text-[var(--muted)]" role="status">
                            {updateStatus}
                          </p>
                        ) : null}
                      </div>

                      <div className="flex shrink-0 items-center gap-1.5">
                        {hasUpdate ? (
                          <Button
                            variant="primary"
                            size="sm"
                            onClick={() => void updateOne(record.pkgname)}
                            disabled={updating !== null}
                            ariaLabel={`${t("installed.updateTo")} ${info?.latest_version ?? ""}: ${record.pkgname}`}
                          >
                            <IconRefresh size={12} className={isUpdating ? "animate-spin" : undefined} />
                            {isUpdating
                              ? t("installed.updating")
                              : `${t("installed.updateTo")} ${info?.latest_version ?? ""}`}
                          </Button>
                        ) : null}
                        {installed && record.launcher ? (
                          <Button
                            variant="ghost"
                            size="sm"
                            onClick={() => void open(record)}
                            title={t("installed.openHint")}
                            ariaLabel={`${t("installed.open")}: ${record.pkgname}`}
                          >
                            <IconPlay size={12} />
                            {t("installed.open")}
                          </Button>
                        ) : null}
                        <RowMenu label={`${t("installed.more")}: ${record.pkgname}`} items={menuItems} />
                      </div>
                    </li>
                  );
                })}
              </ul>
            </Card>
          )}
        </>
      )}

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
