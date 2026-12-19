"use client";

/**
 * Updating Lanting and backing it up from `/settings` (issue #501): the
 * operator's, and nobody else sees it. The gateway starts `lanting update`
 * or `lanting backup` on the server; this follows the run it starts, also
 * while the update restarts the gateway.
 */

import { useCallback, useEffect, useId, useRef, useState } from "react";
import { Check, ChevronRight, Copy, ExternalLink, Minus, X } from "lucide-react";
import { useFormatter, useTranslations } from "use-intl";
import { confirmed } from "@/components/Confirm";
import { Markdown } from "@/components/Markdown";
import { useCopy } from "@/components/Widgets";
import {
  ApiError,
  api,
  type BackupItem,
  type BackupsView,
  type ComponentCheck,
  type RunStep,
  type RunStepId,
  type UpdateRun,
  type UpdateView,
} from "@/lib/api";

const muted = { color: "var(--color-body)" };
const said = (e: unknown) => (e instanceof Error ? e.message : String(e));
const code = (chunks: React.ReactNode) => <code className="font-mono">{chunks}</code>;

const DASHBOARD_VERSION = process.env.NEXT_PUBLIC_DASHBOARD_VERSION ?? "unknown";
/** How often a run is asked after, and the components while they are checked. */
const RUN_EVERY_MS = 2000;
const COMPONENTS_EVERY_MS = 3000;
/** How long a gateway that does not answer is waited for: it may be restarting. */
const PATIENCE_MS = 15 * 60 * 1000;
/** The steps of each kind of run, in order, for those still to come. */
const UPDATE_STEPS: RunStepId[] = ["preflight", "download", "verify", "backup", "prune", "install", "restart", "wait", "adapters"];
const BACKUP_STEPS: RunStepId[] = ["preflight", "backup", "prune"];
/** In these the gateway is restarted: a request may fail. */
const RESTARTING: RunStepId[] = ["restart", "wait"];

/** Something of the run goes on: it is followed. */
const going = (run: UpdateRun | null): boolean => run !== null && (run.effective === "running" || run.active);

function size(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 ** 2) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 ** 3) return `${(bytes / 1024 ** 2).toFixed(1)} MB`;
  return `${(bytes / 1024 ** 3).toFixed(1)} GB`;
}

/** Now, again every `every` milliseconds. */
function useNow(every: number): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    const id = setInterval(() => setNow(Date.now()), every);
    return () => clearInterval(id);
  }, [every]);
  return now;
}

/** Whom a run's `started_by` names: the reader, or someone of `/people`. */
type Who = { me: string | null; names: Record<string, string> };

/** Why a run is not heard of now. */
type Lost = { kind: "restarting" } | { kind: "unreachable"; why: string } | { kind: "gaveUp" };

/** The update and backups parts of `/settings`. */
export function UpdateSetting() {
  const t = useTranslations("settings");
  const [view, setView] = useState<UpdateView | null>(null);
  const [denied, setDenied] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [backups, setBackups] = useState<BackupsView | null>(null);
  const [backupsError, setBackupsError] = useState<string | null>(null);
  const [run, setRun] = useState<UpdateRun | null>(null);
  const [who, setWho] = useState<Who>({ me: null, names: {} });
  const [checking, setChecking] = useState(false);
  const [checkError, setCheckError] = useState<string | null>(null);
  const [cached, setCached] = useState(false);
  const [starting, setStarting] = useState<"update" | "backup" | null>(null);
  const [startError, setStartError] = useState<{ op: "update" | "backup"; text: string } | null>(null);
  const [lost, setLost] = useState<Lost | null>(null);
  const [again, setAgain] = useState(0);

  const loadBackups = useCallback(
    () =>
      api.update.backups().then(
        (b) => {
          setBackups(b);
          setBackupsError(null);
        },
        (e: unknown) => setBackupsError(said(e)),
      ),
    [],
  );

  useEffect(() => {
    api.update.get().then(
      (v) => {
        setView(v);
        setRun(v.run);
        void loadBackups();
        Promise.all([api.me(), api.login.people().catch(() => [])]).then(
          ([me, people]) =>
            setWho({ me: me.id, names: Object.fromEntries(people.map((p) => [p.id, p.display_name])) }),
          () => {},
        );
      },
      (e: unknown) => {
        if (e instanceof ApiError && e.status === 403) setDenied(true);
        else setError(said(e));
      },
    );
  }, [loadBackups]);

  // Opened from the sidebar's word of a newer release: the part is shown
  // once it is there.
  const loaded = view !== null;
  useEffect(() => {
    if (loaded && location.hash === "#update") document.getElementById("update")?.scrollIntoView();
  }, [loaded]);

  // The components are checked in the background: asked after until done.
  const pending = view?.check.components_pending ?? false;
  useEffect(() => {
    if (!pending) return;
    const id = setInterval(() => {
      api.update.get().then(setView, () => {});
    }, COMPONENTS_EVERY_MS);
    return () => clearInterval(id);
  }, [pending]);

  // A run that goes is asked after every 2 s. The update restarts the
  // gateway: from then on a request that fails is the restart, and the
  // page waits for it, up to 15 minutes without an answer.
  const following = going(run);
  const step = useRef<RunStepId | null>(null);
  useEffect(() => {
    step.current = run?.step ?? null;
  }, [run]);
  useEffect(() => {
    if (!following) return;
    let stopped = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let failingSince: number | null = null;
    const tick = async () => {
      try {
        const { run: now } = await api.update.run();
        if (stopped) return;
        failingSince = null;
        setLost(null);
        setRun(now);
        if (!going(now)) return;
      } catch (e) {
        if (stopped) return;
        const at = Date.now();
        failingSince ??= at;
        if (at - failingSince > PATIENCE_MS) {
          setLost({ kind: "gaveUp" });
          return;
        }
        setLost(
          step.current !== null && RESTARTING.includes(step.current)
            ? { kind: "restarting" }
            : { kind: "unreachable", why: said(e) },
        );
      }
      timer = setTimeout(() => void tick(), RUN_EVERY_MS);
    };
    timer = setTimeout(() => void tick(), RUN_EVERY_MS);
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  }, [following, again]);

  // A run that ended here: what it changed is shown.
  const wasFollowing = useRef(following);
  useEffect(() => {
    if (wasFollowing.current && !following) {
      api.update.get().then(setView, () => {});
      void loadBackups();
    }
    wasFollowing.current = following;
  }, [following, loadBackups]);

  async function check() {
    setChecking(true);
    setCheckError(null);
    try {
      const v = await api.update.check();
      setView(v);
      setCached(v.check.cached);
    } catch (e) {
      setCheckError(said(e));
    } finally {
      setChecking(false);
    }
  }

  async function begin(op: "update" | "backup") {
    if (!view) return;
    const release = view.check.latest;
    if (op === "update" && !release) return;
    const ok = await confirmed(
      op === "update"
        ? {
            title: t("update.start.title", { version: release ?? "" }),
            body: <UpdateQuestion view={view} backups={backups} />,
            action: t("update.start.action"),
            checkToConfirm: t("update.start.check"),
            wide: true,
          }
        : {
            title: t("backups.askTitle"),
            body: <BackupQuestion backups={backups} />,
            action: t("backups.action"),
            wide: true,
          },
    );
    if (!ok) return;
    setStarting(op);
    setStartError(null);
    setLost(null);
    try {
      const started = op === "update" && release ? await api.update.start(release) : await api.update.backUp();
      setRun(started.run);
    } catch (e) {
      const text =
        e instanceof ApiError && e.status === 409 ? t("update.start.conflict", { why: said(e) }) : said(e);
      setStartError({ op, text });
      // A run refused may still be shown: one that goes, or one that
      // systemd may have started all the same.
      api.update.run().then(({ run: now }) => setRun(now), () => {});
    } finally {
      setStarting(null);
    }
  }

  if (denied) return null;
  if (!view) {
    return error ? (
      <p className="mt-6 text-sm" role="alert" style={{ color: "var(--color-danger)" }}>
        {error}
      </p>
    ) : null;
  }
  const { check: looked, dashboard } = view;
  const busy = following || starting !== null;
  const why = dashboard.reason ? t(`update.start.reason.${dashboard.reason}`) : (dashboard.reason_text ?? "");
  const updateRun = run && run.op !== "backup" ? run : null;
  const backupRun = run && run.op === "backup" ? run : null;
  return (
    <>
      <section id="update" className="mt-6 card px-4 py-4" aria-labelledby="update-title">
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
          <h2 id="update-title" className="display-h3">
            {t("update.title")}
          </h2>
          {looked.latest &&
            (looked.newer ? (
              <span className="pill pill-newer">{t("update.newer", { version: looked.latest })}</span>
            ) : (
              <span className="pill pill-running">{t("update.upToDate")}</span>
            ))}
        </div>
        <Version view={view} />
        <div role="status" aria-live="polite" className="text-sm">
          {looked.error && (
            <p className="mt-2 wrap-anywhere" style={{ color: "var(--color-danger)" }}>
              {t("update.checkFailed", { why: looked.error })}
            </p>
          )}
          {checkError && (
            <p className="mt-2 wrap-anywhere" style={{ color: "var(--color-danger)" }}>
              {checkError}
            </p>
          )}
          {cached && !checking && (
            <p className="mt-2" style={muted}>
              {t("update.cached")}
            </p>
          )}
        </div>
        {looked.newer && looked.latest && <Notes view={view} />}
        <Components view={view} />
        <div className="mt-4 flex flex-wrap items-center gap-3">
          {looked.newer && looked.latest && dashboard.enabled && (
            <button
              type="button"
              className="btn-primary"
              disabled={busy || !dashboard.available}
              onClick={() => void begin("update")}
            >
              {starting === "update" ? t("update.start.starting") : t("update.start.button", { version: looked.latest })}
            </button>
          )}
          <button type="button" className="btn-ghost inline-flex items-center gap-2" disabled={checking} onClick={() => void check()}>
            {checking && <Spinner />}
            {checking ? t("update.checking") : t("update.check")}
          </button>
        </div>
        {!dashboard.enabled ? (
          <p className="mt-2 text-xs" style={muted}>
            {t.rich("update.start.off", { code })}
          </p>
        ) : (
          !dashboard.available &&
          looked.newer && (
            <p className="mt-2 text-xs" style={muted}>
              {t.rich("update.start.unavailable", { why, code })}
            </p>
          )
        )}
        {startError?.op === "update" && (
          <p className="mt-2 text-sm wrap-anywhere" role="alert" style={{ color: "var(--color-danger)" }}>
            {startError.text}
          </p>
        )}
        {updateRun && (
          <RunPanel
            run={updateRun}
            who={who}
            lost={following ? lost : null}
            backups={backups}
            onAskAgain={() => {
              setLost(null);
              setAgain((n) => n + 1);
            }}
          />
        )}
      </section>

      <section id="backups" className="mt-6 card px-4 py-4" aria-labelledby="backups-title">
        <h2 id="backups-title" className="display-h3 mb-2">
          {t("backups.title")}
        </h2>
        <p className="text-sm" style={muted}>
          {t("backups.body")}
        </p>
        {backups && (
          <p className="mt-2 text-sm" style={muted}>
            {backups.dir &&
              (backups.free_bytes !== null
                ? t.rich("backups.where", { dir: backups.dir, free: size(backups.free_bytes), code })
                : t.rich("backups.whereNoFree", { dir: backups.dir, code }))}
            {backups.dir && t("sentenceGap")}
            {backups.keep === 0 ? t.rich("backups.keepAll", { code }) : t("backups.keep", { keep: backups.keep })}
          </p>
        )}
        <div className="mt-3 flex flex-wrap items-center gap-3">
          {dashboard.enabled && (
            <button
              type="button"
              className="btn-ghost"
              disabled={busy || !dashboard.available}
              onClick={() => void begin("backup")}
            >
              {starting === "backup" ? t("backups.starting") : t("backups.button")}
            </button>
          )}
        </div>
        {(!dashboard.enabled || !dashboard.available) && (
          <p className="mt-2 text-xs" style={muted}>
            {!dashboard.enabled ? t.rich("backups.off", { code }) : t.rich("backups.unavailable", { why, code })}
          </p>
        )}
        {startError?.op === "backup" && (
          <p className="mt-2 text-sm wrap-anywhere" role="alert" style={{ color: "var(--color-danger)" }}>
            {startError.text}
          </p>
        )}
        {backupRun && (
          <RunPanel
            run={backupRun}
            who={who}
            lost={following ? lost : null}
            backups={backups}
            onAskAgain={() => {
              setLost(null);
              setAgain((n) => n + 1);
            }}
          />
        )}
        {backupsError && (
          <p className="mt-3 text-sm wrap-anywhere" role="alert" style={{ color: "var(--color-danger)" }}>
            {t("backups.loadFailed", { why: backupsError })}
          </p>
        )}
        {backups &&
          (backups.items.length === 0 ? (
            <p className="mt-4 text-sm" style={muted}>
              {t("backups.none")}
            </p>
          ) : (
            <ul className="mt-4 grid gap-2">
              {backups.items.map((item) => (
                <Backup key={item.path} item={item} />
              ))}
            </ul>
          ))}
      </section>
    </>
  );
}

/** The version that runs, and when the gateway last looked for another. */
function Version({ view }: { view: UpdateView }) {
  const t = useTranslations("settings.update");
  const gap = useTranslations("settings")("sentenceGap");
  const format = useFormatter();
  const now = useNow(30_000);
  const { check: looked } = view;
  const at = looked.checked_at ? new Date(looked.checked_at) : null;
  return (
    <p className="mt-2 text-sm" style={muted}>
      {t.rich("runs", { version: view.current, code })}
      {gap}
      {at ? (
        <time dateTime={looked.checked_at ?? undefined} title={format.dateTime(at, { dateStyle: "medium", timeStyle: "short" })}>
          {t("checkedAt", { when: format.relativeTime(at, now) })}
        </time>
      ) : (
        t("neverChecked")
      )}
      {gap}
      {looked.auto ? t("daily") : t.rich("notDaily", { code })}
    </p>
  );
}

/** The release notes of the newer release, folded. */
function Notes({ view }: { view: UpdateView }) {
  const t = useTranslations("settings.update");
  const format = useFormatter();
  const { latest, notes, url, published_at } = view.check;
  return (
    <div className="mt-4">
      <Fold
        head={
          <span className="text-sm font-medium" style={{ color: "var(--color-heading)" }}>
            {t("notes", { version: latest ?? "" })}
            {published_at && (
              <span className="ml-2 text-xs font-normal" style={muted}>
                {t("published", { when: format.dateTime(new Date(published_at), { dateStyle: "medium" }) })}
              </span>
            )}
          </span>
        }
        aside={
          url ? (
            <a
              href={url}
              target="_blank"
              rel="noreferrer"
              className="inline-flex shrink-0 items-center gap-1 text-xs underline"
              style={{ color: "var(--color-purple)" }}
            >
              {t("onGitHub")}
              <ExternalLink size={12} aria-hidden="true" />
            </a>
          ) : null
        }
      >
        <div className="release-notes mt-2 text-sm">
          {notes?.trim() ? <Markdown>{notes}</Markdown> : <p style={muted}>{t("noNotes")}</p>}
        </div>
      </Fold>
    </div>
  );
}

/** A status of a component as a pill's class. */
function tone(status: ComponentCheck["status"]): string {
  switch (status) {
    case "newer":
      return "pill pill-newer";
    case "current":
    case "updated":
    case "installed":
      return "pill pill-running";
    case "failed":
    case "not_read":
      return "pill pill-error";
    default:
      return "pill pill-stopped";
  }
}

/** What would become of each component, as `lanting update --check` says. */
function Components({ view }: { view: UpdateView }) {
  const t = useTranslations("settings.update.components");
  const format = useFormatter();
  const { components, components_at, components_error, components_pending } = view.check;
  return (
    <div className="mt-5">
      <h3 className="text-sm font-semibold" style={{ color: "var(--color-heading)" }}>
        {t("title")}
      </h3>
      <div role="status" aria-live="polite" className="text-sm">
        {components_pending && (
          <p className="mt-1 flex items-center gap-2" style={muted}>
            <Spinner />
            {t("pending")}
          </p>
        )}
      </div>
      {!view.dashboard.enabled || (components_error && components.length === 0) ? (
        components_error && (
          <p className="mt-1 text-sm wrap-anywhere" style={muted}>
            {t("off", { why: components_error })}
          </p>
        )
      ) : components.length === 0 ? (
        !components_pending && (
          <p className="mt-1 text-sm" style={muted}>
            {components_at ? t("none") : t("notChecked")}
          </p>
        )
      ) : (
        <>
          <ComponentTable rows={components} />
          {components_error && (
            <p className="mt-1 text-xs wrap-anywhere" style={{ color: "var(--color-danger)" }}>
              {components_error}
            </p>
          )}
          {components_at && (
            <p className="mt-1 text-xs" style={muted}>
              {t("checkedAt", { when: format.dateTime(new Date(components_at), { dateStyle: "medium", timeStyle: "short" }) })}
            </p>
          )}
        </>
      )}
    </div>
  );
}

function ComponentTable({ rows }: { rows: ComponentCheck[] }) {
  const t = useTranslations("settings.update.components");
  return (
    <table className="component-table mt-2 w-full text-sm">
      <thead>
        <tr>
          <th scope="col">{t("component")}</th>
          <th scope="col">{t("installed")}</th>
          <th scope="col">{t("latest")}</th>
          <th scope="col">{t("result")}</th>
        </tr>
      </thead>
      <tbody>
        {rows.map((row) => (
          <tr key={row.component}>
            <th scope="row" className="font-mono">
              {row.component}
            </th>
            <td data-label={t("installed")} className="font-mono tabular">
              {row.installed ?? "–"}
            </td>
            <td data-label={t("latest")} className="font-mono tabular">
              {row.latest ?? "–"}
            </td>
            <td data-label={t("result")}>
              <span>
                <span className={tone(row.status)}>{t(`status.${row.status}`)}</span>
                {row.status === "not_updated" ? (
                  <span className="component-detail">{t.rich("pack", { code })}</span>
                ) : (
                  row.result && <span className="component-detail">{row.result}</span>
                )}
              </span>
            </td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}

/** What the operator confirms before an update. */
function UpdateQuestion({ view, backups }: { view: UpdateView; backups: BackupsView | null }) {
  const t = useTranslations("settings");
  return (
    <ul className="question-list">
      <li>{t("update.start.from", { from: view.current, to: view.check.latest ?? "" })}</li>
      <li>{t("update.start.restart")}</li>
      <li>
        <BackupWhere backups={backups} />
      </li>
      {backups && (
        <li>
          <Keeping backups={backups} />
        </li>
      )}
      <li>{t("update.start.page")}</li>
    </ul>
  );
}

/** What the operator confirms before a backup. */
function BackupQuestion({ backups }: { backups: BackupsView | null }) {
  const t = useTranslations("settings");
  return (
    <ul className="question-list">
      <li>{t("backups.question")}</li>
      {backups?.dir && (
        <li>
          {backups.free_bytes !== null
            ? t.rich("backups.questionTo", { dir: backups.dir, free: size(backups.free_bytes), code })
            : t.rich("backups.questionToNoFree", { dir: backups.dir, code })}
        </li>
      )}
      {backups && (
        <li>
          <Keeping backups={backups} />
        </li>
      )}
    </ul>
  );
}

function BackupWhere({ backups }: { backups: BackupsView | null }) {
  const t = useTranslations("settings.update.start");
  if (!backups?.dir) return <>{t("backupHome")}</>;
  return backups.free_bytes !== null
    ? t.rich("backupTo", { dir: backups.dir, free: size(backups.free_bytes), code })
    : t.rich("backupToNoFree", { dir: backups.dir, code });
}

/** Which backups the next one may remove: those beyond the newest `keep`, itself among them. */
function Keeping({ backups }: { backups: BackupsView }) {
  const t = useTranslations("settings.keeping");
  if (backups.keep === 0) return t.rich("all", { code });
  const removed = backups.items.slice(Math.max(backups.keep - 1, 0));
  if (removed.length === 0) return <>{t("room", { keep: backups.keep })}</>;
  return (
    <>
      {t("prune", {
        keep: backups.keep,
        count: removed.length,
        names: removed.map((item) => item.name).join(", "),
      })}
    </>
  );
}

function Spinner() {
  return (
    <span
      aria-hidden="true"
      className="shrink-0"
      style={{
        width: 12,
        height: 12,
        border: "1.5px solid color-mix(in srgb, currentColor 40%, transparent)",
        borderTopColor: "currentColor",
        borderRadius: "50%",
        display: "inline-block",
        animation: "lanting-spin 0.7s linear infinite",
      }}
    />
  );
}

/** A part that opens and closes, under a head that says what it holds. */
function Fold({
  head,
  aside,
  open: initial = false,
  children,
}: {
  head: React.ReactNode;
  aside?: React.ReactNode;
  open?: boolean;
  children: React.ReactNode;
}) {
  const id = useId();
  const [open, setOpen] = useState(initial);
  return (
    <div>
      <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1">
        <button
          type="button"
          aria-expanded={open}
          aria-controls={id}
          onClick={() => setOpen(!open)}
          className="flex min-w-0 items-center gap-1.5 rounded py-0.5 text-left"
          style={muted}
        >
          <ChevronRight size={14} className="fold-arrow shrink-0" data-open={open} aria-hidden="true" />
          {head}
        </button>
        {aside}
      </div>
      <div id={id} className="fold" data-open={open} inert={!open}>
        <div>{children}</div>
      </div>
    </div>
  );
}

/** A button that copies `text`, saying so. */
function CopyButton({ text, label }: { text: string; label: string }) {
  const t = useTranslations("settings.backups");
  const [copied, copy] = useCopy();
  return (
    <button
      type="button"
      className="copy-button"
      onClick={(e) => void copy(text, e.currentTarget)}
      aria-label={copied ? t("copied") : label}
      title={label}
      data-copied={copied || undefined}
    >
      {copied ? <Check size={14} aria-hidden="true" /> : <Copy size={14} aria-hidden="true" />}
    </button>
  );
}

/** Shell commands to run on the server, one a line, each to copy. */
function Commands({ lines }: { lines: string[] }) {
  const t = useTranslations("settings.backups");
  const [copied, copy] = useCopy();
  return (
    <div className="commands mt-2">
      <ol>
        {lines.map((line, i) => (
          <li key={i}>
            <code>{line}</code>
            <CopyButton text={line} label={t("copyLine")} />
          </li>
        ))}
      </ol>
      <div className="commands-foot">
        <button
          type="button"
          className="copy-button"
          data-copied={copied || undefined}
          onClick={(e) => void copy(lines.join("\n"), e.currentTarget)}
        >
          {copied ? <Check size={14} aria-hidden="true" /> : <Copy size={14} aria-hidden="true" />}
          {copied ? t("copied") : t("copyAll")}
        </button>
      </div>
    </div>
  );
}

/** A backup, with how to restore it. */
function Backup({ item }: { item: BackupItem }) {
  const t = useTranslations("settings.backups");
  const format = useFormatter();
  const kind =
    item.kind === "before_update"
      ? item.for_release
        ? t("kind.before_update", { version: item.for_release })
        : t("kind.before_update_no_version")
      : t(`kind.${item.kind}`);
  return (
    <li className="backup-item">
      <div className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1">
        <div className="flex flex-wrap items-center gap-2">
          <span className="text-sm font-medium" style={{ color: "var(--color-heading)" }}>
            {item.created_at ? format.dateTime(new Date(item.created_at), { dateStyle: "medium", timeStyle: "short" }) : item.name}
          </span>
          <span className={item.kind === "before_update" ? "pill pill-newer" : "pill pill-stopped"}>{kind}</span>
        </div>
        <span className="text-xs tabular" style={muted}>
          {size(item.bytes)}
          {item.made_by && <> · {t("madeBy", { version: item.made_by })}</>}
        </span>
      </div>
      <div className="mt-1.5 flex items-start gap-1">
        <code className="min-w-0 flex-1 break-all pt-1 font-mono text-xs" style={{ color: "var(--color-label)" }}>
          {item.path}
        </code>
        <CopyButton text={item.path} label={t("copyPath")} />
      </div>
      {item.incomplete === null ? (
        <p className="mt-1 text-xs" style={muted}>
          {t("unknownContents")}
        </p>
      ) : (
        item.incomplete.length > 0 && (
          <div className="mt-2 text-xs" style={{ color: "var(--color-attention-text)" }}>
            <p className="font-medium">{t("incomplete", { count: item.incomplete.length })}</p>
            <ul className="mt-1 list-disc pl-5 wrap-anywhere">
              {item.incomplete.map((what, i) => (
                <li key={i}>{what}</li>
              ))}
            </ul>
          </div>
        )
      )}
      {item.restore.length > 0 && (
        <div className="mt-2">
          <Fold head={<span className="text-xs font-medium">{t("restore")}</span>}>
            <p className="mt-2 text-xs" style={muted}>
              {t("restoreBody")}
            </p>
            <Commands lines={item.restore} />
          </Fold>
        </div>
      )}
    </li>
  );
}

/** How many seconds a step took, or has taken by `now`. */
function seconds(step: RunStep, now: number): number | null {
  if (!step.started_at) return null;
  const end = step.finished_at ? new Date(step.finished_at).getTime() : step.status === "running" ? now : null;
  if (end === null) return null;
  return Math.max(0, Math.round((end - new Date(step.started_at).getTime()) / 1000));
}

const STATE_PILL: Record<UpdateRun["effective"], string> = {
  running: "pill pill-newer",
  succeeded: "pill pill-running",
  failed: "pill pill-error",
  rolled_back: "pill pill-attention",
  interrupted: "pill pill-attention",
};

/** A run: who started it and when, how it goes or how it ended, its steps and what it said. */
function RunPanel({
  run,
  who,
  lost,
  backups,
  onAskAgain,
}: {
  run: UpdateRun;
  who: Who;
  lost: Lost | null;
  backups: BackupsView | null;
  onAskAgain: () => void;
}) {
  const t = useTranslations("settings.run");
  const format = useFormatter();
  const live = going(run);
  const now = useNow(live ? 1000 : 60_000);
  const title =
    run.op === "backup"
      ? t("backupTitle")
      : run.to
        ? t("updateTitle", { version: run.to })
        : t("updateTitleNoVersion");
  const by = run.started_by
    ? run.started_by === who.me
      ? t("you")
      : (who.names[run.started_by] ?? t("user", { id: run.started_by.slice(0, 8) }))
    : null;
  const when = format.relativeTime(new Date(run.started_at), now);
  return (
    <div className="run-panel mt-5 pt-4">
      <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
        <h3 className="text-sm font-semibold" style={{ color: "var(--color-heading)" }}>
          {title}
        </h3>
        <span className={STATE_PILL[run.effective]}>
          {live && <span className="breathing-dot" aria-hidden="true" />}
          {t(`state.${run.effective}`)}
        </span>
        <span className="text-xs" style={muted} title={format.dateTime(new Date(run.started_at), { dateStyle: "medium", timeStyle: "medium" })}>
          {by ? t("by", { who: by, when }) : t("byUnknown", { when })}
        </span>
      </div>
      <div role="status" aria-live="polite" className="text-sm">
        {live && <Going run={run} lost={lost} onAskAgain={onAskAgain} />}
      </div>
      {!live && <Ended run={run} backups={backups} />}
      <div className="mt-3">
        {live ? (
          <Steps run={run} now={now} />
        ) : (
          <Fold head={<span className="text-xs font-medium">{t("steps")}</span>}>
            <Steps run={run} now={now} />
          </Fold>
        )}
      </div>
      <div className="mt-2">
        <Fold head={<span className="text-xs font-medium">{t("log")}</span>}>
          <Log lines={run.log} />
        </Fold>
      </div>
    </div>
  );
}

/** How a run that goes is now. */
function Going({ run, lost, onAskAgain }: { run: UpdateRun; lost: Lost | null; onAskAgain: () => void }) {
  const t = useTranslations("settings.run");
  if (lost?.kind === "gaveUp") {
    return (
      <div className="notice notice-attention mt-3">
        <p>{t.rich("gaveUp", { code })}</p>
        <button type="button" className="btn-ghost mt-2" onClick={onAskAgain}>
          {t("askAgain")}
        </button>
      </div>
    );
  }
  if (lost?.kind === "restarting") {
    return (
      <p className="mt-2 flex items-center gap-2" style={{ color: "var(--color-label)" }}>
        <Spinner />
        {t("restarting")}
      </p>
    );
  }
  const current = [...run.steps].reverse().find((s) => s.status === "running");
  return (
    <>
      {lost?.kind === "unreachable" && (
        <p className="mt-2 wrap-anywhere" style={{ color: "var(--color-attention-text)" }}>
          {t("unreachable", { why: lost.why })}
        </p>
      )}
      <p className="mt-2 wrap-anywhere" style={{ color: "var(--color-label)" }}>
        {run.step === "launch"
          ? run.start_unknown
            ? t("startUnknown", { why: run.start_unknown })
            : t("launch")
          : `${t(`step.${run.step}`)}…${current?.detail ? ` ${current.detail}` : ""}`}
      </p>
    </>
  );
}

/** How a run ended, and what to do about it. */
function Ended({ run, backups }: { run: UpdateRun; backups: BackupsView | null }) {
  const t = useTranslations("settings.run");
  const restore = run.backup ? backups?.items.find((item) => item.path === run.backup?.path)?.restore : undefined;
  const version = run.to ?? "";
  const failedComponents = run.components.filter((c) => c.status === "failed");
  const errorLine = run.error && <pre className="run-error">{run.error}</pre>;
  const journal = (
    <p className="mt-2 text-xs" style={muted}>
      {t.rich("journal", { code })}
    </p>
  );
  const backupUsed = run.backup && (
    <p className="mt-2 text-xs wrap-anywhere">{t.rich("backupUsed", { path: run.backup.path, code })}</p>
  );
  const restoring = restore && restore.length > 0 && (
    <>
      <p className="mt-2 text-xs">{t("restoreHint")}</p>
      <Commands lines={restore} />
    </>
  );
  if (run.op === "backup") {
    if (run.effective === "succeeded" && run.backup) {
      return (
        <div className="notice notice-success mt-3">
          <p className="wrap-anywhere">{t.rich("backedUp", { path: run.backup.path, size: size(run.backup.bytes), code })}</p>
        </div>
      );
    }
    return (
      <div className="notice notice-danger mt-3">
        <p>{run.effective === "interrupted" ? t("interrupted") : t("backupFailed")}</p>
        {errorLine}
        {journal}
      </div>
    );
  }
  switch (run.effective) {
    case "succeeded":
      return (
        <div className="notice notice-success mt-3">
          <p>{t("succeeded", { version })}</p>
          {version.replace(/^v/, "") !== DASHBOARD_VERSION && (
            <button type="button" className="btn-primary mt-3" onClick={() => location.reload()}>
              {t("reload")}
            </button>
          )}
        </div>
      );
    case "rolled_back":
      return (
        <div className="notice notice-attention mt-3">
          <p>{t("rolledBack", { version })}</p>
          {errorLine}
          {backupUsed}
          {restoring}
          {journal}
        </div>
      );
    case "interrupted":
      return (
        <div className="notice notice-attention mt-3">
          <p>{t("interrupted")}</p>
          {backupUsed}
          {restoring}
          {journal}
        </div>
      );
    default:
      return (
        <div className="notice notice-danger mt-3">
          {run.gateway_updated ? (
            <>
              <p>{t("partly", { version })}</p>
              {failedComponents.length > 0 && (
                <ul className="mt-1 list-disc pl-5 text-xs wrap-anywhere">
                  {failedComponents.map((c) => (
                    <li key={c.component}>
                      <span className="font-mono">{c.component}</span>
                      {c.result && `: ${c.result}`}
                    </li>
                  ))}
                </ul>
              )}
              {errorLine}
            </>
          ) : (
            <>
              <p>{t("failed")}</p>
              {errorLine}
              {run.backup ? (
                <>
                  {backupUsed}
                  {restoring}
                </>
              ) : (
                run.step !== "launch" && <p className="mt-2 text-xs">{t("noBackup")}</p>
              )}
            </>
          )}
          {journal}
        </div>
      );
  }
}

/** A step to come: not in the run's steps yet. */
type Planned = { id: RunStepId; status: "pending" };

/** The steps taken, and while the run goes, those to come. */
function Steps({ run, now }: { run: UpdateRun; now: number }) {
  const t = useTranslations("settings.run");
  const taken = run.steps.filter((s) => s.id !== "done");
  let planned: Planned[] = [];
  if (going(run)) {
    const order = run.op === "backup" ? BACKUP_STEPS : UPDATE_STEPS;
    const last = Math.max(-1, ...taken.map((s) => order.indexOf(s.id)));
    planned = order.slice(last + 1).filter((id) => !taken.some((s) => s.id === id)).map((id) => ({ id, status: "pending" }));
  }
  const rows: (RunStep | Planned)[] = [...taken, ...planned];
  return (
    <ol className="run-steps">
      {rows.map((s, i) => {
        const done = "started_at" in s;
        const spent = done ? seconds(s, now) : null;
        const length =
          spent === null
            ? null
            : spent < 60
              ? t("took", { seconds: spent })
              : t("tookMinutes", { minutes: Math.floor(spent / 60), seconds: spent % 60 });
        return (
          <li key={`${s.id}-${i}`} data-status={s.status}>
            <span className="run-step-mark" aria-hidden="true">
              {s.status === "done" ? (
                <Check size={12} strokeWidth={2.5} />
              ) : s.status === "failed" ? (
                <X size={12} strokeWidth={2.5} />
              ) : s.status === "skipped" ? (
                <Minus size={12} strokeWidth={2.5} />
              ) : s.status === "running" ? (
                <span className="breathing-dot" />
              ) : null}
            </span>
            <span className="min-w-0">
              <span className="run-step-name">{t(`step.${s.id}`)}</span>
              <span className="sr-only"> ({t(`stepState.${s.status}`)})</span>
              {done && s.detail && <span className="run-step-detail">{s.detail}</span>}
            </span>
            <span className="run-step-time tabular">{length}</span>
          </li>
        );
      })}
    </ol>
  );
}

/** The last lines a run said, at the end. */
function Log({ lines }: { lines: string[] }) {
  const t = useTranslations("settings.run");
  const box = useRef<HTMLPreElement>(null);
  useEffect(() => {
    if (box.current) box.current.scrollTop = box.current.scrollHeight;
  }, [lines]);
  if (lines.length === 0) {
    return (
      <p className="mt-2 text-xs" style={muted}>
        {t("noLog")}
      </p>
    );
  }
  return (
    <pre ref={box} className="run-log mt-2" tabIndex={0}>
      {lines.join("\n")}
    </pre>
  );
}
