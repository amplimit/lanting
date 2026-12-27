"use client";

/**
 * Updating Lanting and backing it up from `/settings` (issue #501): the
 * operator's, and nobody else sees it. The gateway starts `lanting update`
 * or `lanting backup` on the server; this follows the run it starts, also
 * while the update restarts the gateway.
 */

import { useCallback, useEffect, useEffectEvent, useId, useLayoutEffect, useRef, useState } from "react";
import { ChevronRight, ExternalLink } from "lucide-react";
import { useFormatter, useTranslations } from "use-intl";
import { confirmed } from "@/components/Confirm";
import { Markdown } from "@/components/Markdown";
import { CopyButton, Commands, Fold } from "@/components/Widgets";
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
const code = (chunks: React.ReactNode) => <code className="font-mono">{chunks}</code>;

const DASHBOARD_VERSION = process.env.NEXT_PUBLIC_DASHBOARD_VERSION ?? "unknown";
/** How often a run is asked after, and the components while they are checked. */
const RUN_EVERY_MS = 2000;
const COMPONENTS_EVERY_MS = 3000;
/** How long a gateway that does not answer is waited for: it may be restarting. */
const PATIENCE_MS = 15 * 60 * 1000;
/** How long "looked less than 2 minutes ago" stays said. */
const CACHED_SAID_MS = 30_000;
/** A run that ended longer ago than this is shown in a line, to open. */
const ENDED_LONG_AGO_MS = 24 * 60 * 60 * 1000;
/** The steps of each kind of run, in order, for those still to come. */
const UPDATE_STEPS: RunStepId[] = ["preflight", "download", "verify", "backup", "prune", "install", "restart", "wait", "adapters"];
const BACKUP_STEPS: RunStepId[] = ["preflight", "backup", "prune"];
/**
 * From `install` on, the CLI restarts the gateway within milliseconds of
 * saying so, so the page mostly sees `install` last: a request that fails
 * from then on is the restart.
 */
const RESTARTING: RunStepId[] = ["install", "restart", "wait", "rollback"];
/** Once one of these is reached, the programs on the server may have changed. */
const CHANGING: RunStepId[] = ["install", "restart", "wait", "rollback", "adapters"];

/** Something of the run goes on: it is followed. */
const going = (run: UpdateRun | null): boolean => run !== null && (run.effective === "running" || run.active);

/** The run reached a step that changes what is installed on the server. */
const changedServer = (run: UpdateRun): boolean =>
  CHANGING.includes(run.step) || run.steps.some((s) => CHANGING.includes(s.id));

/** A version as the page shows it: with a `v`, as the release tags are. */
function tagged(version: string): string {
  return /^\d/.test(version) ? `v${version}` : version;
}

/** A version without its `v`, to compare. */
const plain = (version: string): string => version.replace(/^v/, "");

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

/**
 * What went wrong with a request: what the gateway said, or in the
 * dashboard's words when it said nothing (no connection, no answer in time).
 */
function useSaid(): (e: unknown) => string {
  const t = useTranslations("settings.update");
  const errors = useTranslations("errors");
  return useCallback(
    (e: unknown) => {
      if (e instanceof ApiError) return e.message;
      if (e instanceof DOMException && (e.name === "TimeoutError" || e.name === "AbortError")) return t("timedOut");
      if (e instanceof TypeError) return errors("unreachable");
      return e instanceof Error ? e.message : String(e);
    },
    [t, errors],
  );
}

/** Whom a run's `started_by` names: the reader, or someone of `/people`. */
type Who = { me: string | null; names: Record<string, string> };

/** Why a run is not heard of now; `why` is what the gateway answered, if it did. */
type Lost = { kind: "restarting" } | { kind: "unreachable"; why: string | null } | { kind: "gaveUp" };

/** The update and backups parts of `/settings`. */
export function UpdateSetting() {
  const t = useTranslations("settings");
  const said = useSaid();
  const [view, setView] = useState<UpdateView | null>(null);
  const [denied, setDenied] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [backups, setBackups] = useState<BackupsView | null>(null);
  const [backupsError, setBackupsError] = useState<string | null>(null);
  const [run, setRun] = useState<UpdateRun | null>(null);
  const [who, setWho] = useState<Who>({ me: null, names: {} });
  const [checking, setChecking] = useState(false);
  const [checkError, setCheckError] = useState<string | null>(null);
  const [cachedAt, setCachedAt] = useState<number | null>(null);
  const [starting, setStarting] = useState<"update" | "backup" | null>(null);
  const [startError, setStartError] = useState<{ op: "update" | "backup"; text: string } | null>(null);
  const [lost, setLost] = useState<Lost | null>(null);
  const [again, setAgain] = useState(0);
  const [focusRun, setFocusRun] = useState<string | null>(null);

  const loadBackups = useCallback(
    () =>
      api.update.backups().then(
        (b) => {
          setBackups(b);
          setBackupsError(null);
        },
        (e: unknown) => setBackupsError(said(e)),
      ),
    [said],
  );

  const load = useCallback(() => {
    api.update.get().then(
      (v) => {
        setError(null);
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
  }, [loadBackups, said]);

  useEffect(() => {
    load();
  }, [load]);

  // The components are checked in the background: asked after until done.
  const pending = view?.check.components_pending ?? false;
  useEffect(() => {
    if (!pending) return;
    const id = setInterval(() => {
      api.update.get().then(setView, () => {});
    }, COMPONENTS_EVERY_MS);
    return () => clearInterval(id);
  }, [pending]);

  // "Looked a moment ago" is true for a moment only.
  useEffect(() => {
    if (cachedAt === null) return;
    const id = setTimeout(() => setCachedAt(null), CACHED_SAID_MS);
    return () => clearTimeout(id);
  }, [cachedAt]);

  // A run that ended here: what it changed is shown. An update that may have
  // restarted the gateway leaves no components checked (the gateway keeps
  // them in memory only), so they are not shown from before the update but
  // checked again.
  const finish = useEffectEvent((ended: UpdateRun | null) => {
    void loadBackups();
    const restarted = ended !== null && ended.op === "update" && changedServer(ended);
    if (restarted) {
      setView((v) => v && { ...v, check: { ...v.check, components: [], components_at: null, components_error: null } });
    }
    api.update.get().then(
      (v) => {
        setView(v);
        if (restarted && v.dashboard.enabled && v.check.components_at === null && !v.check.components_pending) {
          setChecking(true);
          api.update
            .check()
            .then(setView, () => {})
            .finally(() => setChecking(false));
        }
      },
      () => {},
    );
  });

  // A run that goes is asked after every 2 s. The update restarts the
  // gateway: from `install` on a request that fails is the restart, and the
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
        if (!going(now)) {
          finish(now);
          return;
        }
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
            : { kind: "unreachable", why: e instanceof ApiError ? e.message : null },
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

  async function check() {
    setChecking(true);
    setCheckError(null);
    try {
      const v = await api.update.check();
      setView(v);
      setCachedAt(v.check.cached ? Date.now() : null);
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
            title: t("update.start.title", { version: tagged(release ?? "") }),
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
      setFocusRun(started.run.run_id);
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
      <section id="update" className="mt-6 card px-4 py-4" aria-labelledby="update-title">
        <h2 id="update-title" className="display-h3">
          {t("update.title")}
        </h2>
        <p className="mt-2 text-sm wrap-anywhere" role="alert" style={{ color: "var(--color-danger)" }}>
          {t("update.loadFailed", { why: error })}
        </p>
        <button
          type="button"
          className="btn-ghost mt-3"
          onClick={() => {
            setError(null);
            load();
          }}
        >
          {t("update.retry")}
        </button>
      </section>
    ) : null;
  }
  const { check: looked, dashboard } = view;
  const busy = following || starting !== null;
  const why = dashboard.reason ? t(`update.start.reason.${dashboard.reason}`) : (dashboard.reason_text ?? "");
  const updateRun = run && run.op !== "backup" ? run : null;
  const backupRun = run && run.op === "backup" ? run : null;
  const askAgain = () => {
    setLost(null);
    setAgain((n) => n + 1);
  };
  return (
    <>
      <section id="update" className="mt-6 card px-4 py-4" aria-labelledby="update-title">
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
          <h2 id="update-title" className="display-h3">
            {t("update.title")}
          </h2>
          {looked.latest &&
            (looked.newer ? (
              <span className="pill pill-newer">{t("update.newer", { version: tagged(looked.latest) })}</span>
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
          {cachedAt !== null && !checking && (
            <p className="mt-2" style={muted}>
              {t("update.cached")}
            </p>
          )}
        </div>
        {looked.latest && (
          <Leaving shown={looked.newer}>
            <Notes view={view} />
          </Leaving>
        )}
        <Components view={view} />
        <div className="mt-4 flex flex-wrap items-center gap-3">
          {looked.latest && dashboard.enabled && (
            <Leaving shown={looked.newer} gap="0.75rem">
              <button
                type="button"
                className="btn-primary"
                disabled={busy || !dashboard.available}
                onClick={() => void begin("update")}
              >
                {starting === "update"
                  ? t("update.start.starting")
                  : t("update.start.button", { version: tagged(looked.latest) })}
              </button>
            </Leaving>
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
            key={updateRun.run_id}
            run={updateRun}
            current={view.current}
            who={who}
            lost={following ? lost : null}
            backups={backups}
            focus={focusRun}
            onAskAgain={askAgain}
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
            key={backupRun.run_id}
            run={backupRun}
            current={view.current}
            who={who}
            lost={following ? lost : null}
            backups={backups}
            focus={focusRun}
            onAskAgain={askAgain}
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
      {t.rich("runs", { version: tagged(view.current), code })}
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
            {t("notes", { version: tagged(latest ?? "") })}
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
              {row.installed ? tagged(row.installed) : "–"}
            </td>
            <td data-label={t("latest")} className="font-mono tabular">
              {row.latest ? tagged(row.latest) : "–"}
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
      <li>{t("update.start.from", { from: tagged(view.current), to: tagged(view.check.latest ?? "") })}</li>
      <li>{t("update.start.restart")}</li>
      <li>
        <BackupWhere backups={backups} />
      </li>
      <li>
        <Keeping backups={backups} />
      </li>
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
      {backups === null ? (
        <li>{t("backups.questionToUnknown")}</li>
      ) : (
        backups.dir && (
          <li>
            {backups.free_bytes !== null
              ? t.rich("backups.questionTo", { dir: backups.dir, free: size(backups.free_bytes), code })
              : t.rich("backups.questionToNoFree", { dir: backups.dir, code })}
          </li>
        )
      )}
      <li>
        <Keeping backups={backups} />
      </li>
    </ul>
  );
}

/** Where the backup before an update goes; not known while the backups could not be listed. */
function BackupWhere({ backups }: { backups: BackupsView | null }) {
  const t = useTranslations("settings.update.start");
  if (backups === null) return <>{t("backupUnknown")}</>;
  if (!backups.dir) return <>{t("backupHome")}</>;
  return backups.free_bytes !== null
    ? t.rich("backupTo", { dir: backups.dir, free: size(backups.free_bytes), code })
    : t.rich("backupToNoFree", { dir: backups.dir, code });
}

/** Which backups the next one may remove: those beyond the newest `keep`, itself among them. */
function Keeping({ backups }: { backups: BackupsView | null }) {
  const t = useTranslations("settings.keeping");
  if (backups === null) return t.rich("unknown", { code });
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
  return <span aria-hidden="true" className="spinner" />;
}

/** A backup, with how to restore it. */
function Backup({ item }: { item: BackupItem }) {
  const t = useTranslations("settings.backups");
  const format = useFormatter();
  const kind =
    item.kind === "before_update"
      ? item.for_release
        ? t("kind.before_update", { version: tagged(item.for_release) })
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
          {item.made_by && <> · {t("madeBy", { version: tagged(item.made_by) })}</>}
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

/**
 * How many seconds a step took, or has taken by `now`. A step that runs is
 * timed by the browser's clock against the server's: when they disagree so
 * far that it would be negative, nothing is said.
 */
function seconds(step: RunStep, now: number): number | null {
  if (!step.started_at) return null;
  const end = step.finished_at ? new Date(step.finished_at).getTime() : step.status === "running" ? now : null;
  if (end === null) return null;
  const spent = Math.round((end - new Date(step.started_at).getTime()) / 1000);
  if (Number.isNaN(spent) || spent < 0) return null;
  return spent;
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
  current,
  who,
  lost,
  backups,
  focus,
  onAskAgain,
}: {
  run: UpdateRun;
  /** The version the gateway runs. */
  current: string;
  who: Who;
  lost: Lost | null;
  backups: BackupsView | null;
  /** The run just started here: its heading takes the focus. */
  focus: string | null;
  onAskAgain: () => void;
}) {
  const t = useTranslations("settings.run");
  const format = useFormatter();
  const live = going(run);
  const now = useNow(live ? 1000 : 60_000);
  const heading = useRef<HTMLHeadingElement>(null);
  const detailsId = useId();
  const [opened, setOpened] = useState(false);
  // Seen going here: its end, when it comes, arrives with a motion.
  const [watched, setWatched] = useState(live);
  if (live && !watched) setWatched(true);
  useEffect(() => {
    if (focus === run.run_id) heading.current?.focus();
  }, [focus, run.run_id]);
  const title =
    run.op === "backup"
      ? t("backupTitle")
      : run.to
        ? t("updateTitle", { version: tagged(run.to) })
        : t("updateTitleNoVersion");
  const by = run.started_by
    ? run.started_by === who.me
      ? t("you")
      : (who.names[run.started_by] ?? t("user", { id: run.started_by.slice(0, 8) }))
    : null;
  const when = format.relativeTime(new Date(run.started_at), now);
  // Ended over a day ago: a line, opened on asking.
  const longAgo = !live && now - new Date(run.updated_at).getTime() > ENDED_LONG_AGO_MS;
  const details = (
    <>
      {!live && (
        <Arrival moves={watched}>
          <Ended run={run} current={current} backups={backups} />
        </Arrival>
      )}
      <div className="mt-3">
        <Fold head={<span className="text-xs font-medium">{t("steps")}</span>} open={live}>
          <Steps run={run} now={now} />
        </Fold>
      </div>
      <div className="mt-2">
        <Fold head={<span className="text-xs font-medium">{t("log")}</span>}>
          <Log lines={run.log} />
        </Fold>
      </div>
    </>
  );
  return (
    <div className="run-panel mt-5 pt-4">
      <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
        <h3 ref={heading} tabIndex={-1} className="run-title text-sm font-semibold" style={{ color: "var(--color-heading)" }}>
          {title}
        </h3>
        <span className={STATE_PILL[run.effective]}>
          {live && <span className="breathing-dot" aria-hidden="true" />}
          {t(`state.${run.effective}`)}
        </span>
        <span className="text-xs" style={muted} title={format.dateTime(new Date(run.started_at), { dateStyle: "medium", timeStyle: "medium" })}>
          {by ? t("by", { who: by, when }) : t("byUnknown", { when })}
        </span>
        {longAgo && (
          <button
            type="button"
            aria-expanded={opened}
            aria-controls={detailsId}
            onClick={() => setOpened(!opened)}
            className="inline-flex items-center gap-1 rounded py-0.5 text-xs"
            style={muted}
          >
            <ChevronRight size={14} className="fold-arrow shrink-0" data-open={opened} aria-hidden="true" />
            {opened ? t("hideDetails") : t("showDetails")}
          </button>
        )}
      </div>
      <div role="status" aria-live="polite" className="text-sm">
        {live && <GoingState run={run} lost={lost} />}
      </div>
      {live && <GoingMore run={run} lost={lost} onAskAgain={onAskAgain} />}
      {longAgo ? (
        <div id={detailsId} className="fold" data-open={opened} inert={!opened}>
          <div>{details}</div>
        </div>
      ) : (
        <div id={detailsId}>{details}</div>
      )}
    </div>
  );
}

/** Longer than any motion of the page's: a part that moves stops moving by then, its end heard of or not. */
const MOTION_DONE_MS = 600;

/** What comes at a run's end while it is watched: it opens into place, then stands as anything else. */
function Arrival({ moves, children }: { moves: boolean; children: React.ReactNode }) {
  const [moving, setMoving] = useState(moves);
  useEffect(() => {
    if (!moving) return;
    const timer = setTimeout(() => setMoving(false), MOTION_DONE_MS);
    return () => clearTimeout(timer);
  }, [moving]);
  return (
    <div
      className={moving ? "run-end" : undefined}
      onAnimationEnd={(e) => {
        if (e.target === e.currentTarget) setMoving(false);
      }}
    >
      <div>{children}</div>
    </div>
  );
}

/**
 * What goes away while the page is shown (the release just installed, and
 * the button to install it): it folds up as it fades, then is gone. In a
 * row it narrows, alone on its line it lowers; `gap` is the room the row
 * keeps between its parts, taken away with it.
 */
function Leaving({ shown, gap, children }: { shown: boolean; gap?: string; children: React.ReactNode }) {
  const [present, setPresent] = useState(shown);
  const [leaving, setLeaving] = useState(false);
  const [axis, setAxis] = useState<"x" | "y" | null>(null);
  const box = useRef<HTMLDivElement>(null);
  if (shown && (!present || leaving)) {
    setPresent(true);
    setLeaving(false);
    setAxis(null);
  }
  if (!shown && present && !leaving) setLeaving(true);
  useLayoutEffect(() => {
    if (!leaving || !box.current) return;
    // Beside the next part when the two share a line.
    const next = box.current.nextElementSibling?.getBoundingClientRect();
    const own = box.current.getBoundingClientRect();
    setAxis(next && next.top < own.bottom && own.top < next.bottom ? "x" : "y");
  }, [leaving]);
  useEffect(() => {
    if (!leaving) return;
    const timer = setTimeout(() => {
      setPresent(false);
      setLeaving(false);
      setAxis(null);
    }, MOTION_DONE_MS);
    return () => clearTimeout(timer);
  }, [leaving]);
  if (!present) return null;
  return (
    <div
      ref={box}
      className="leave"
      data-axis={axis ?? undefined}
      inert={leaving}
      style={gap ? ({ "--leave-gap": gap } as React.CSSProperties) : undefined}
      onAnimationEnd={(e) => {
        if (e.target !== e.currentTarget) return;
        setPresent(false);
        setLeaving(false);
        setAxis(null);
      }}
    >
      <div>{children}</div>
    </div>
  );
}

/** How a run that goes is now, for the live region: its step, and whether the gateway answers. */
function GoingState({ run, lost }: { run: UpdateRun; lost: Lost | null }) {
  const t = useTranslations("settings.run");
  if (lost?.kind === "gaveUp") {
    return (
      <div className="notice notice-attention mt-3">
        <p>{t.rich("gaveUp", { code })}</p>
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
  return (
    <>
      {lost?.kind === "unreachable" && (
        <p className="mt-2 wrap-anywhere" style={{ color: "var(--color-attention-text)" }}>
          {lost.why ? t("unreachableWhy", { why: lost.why }) : t("unreachable")}
        </p>
      )}
      <p className="mt-2 wrap-anywhere" style={{ color: "var(--color-label)" }}>
        {run.step === "launch"
          ? run.start_unknown
            ? t("startUnknown", { why: run.start_unknown })
            : t("launch")
          : `${t(`step.${run.step}`)}…`}
      </p>
    </>
  );
}

/** What changes often or is to act on, outside the live region: the step's detail, or asking again. */
function GoingMore({ run, lost, onAskAgain }: { run: UpdateRun; lost: Lost | null; onAskAgain: () => void }) {
  const t = useTranslations("settings.run");
  if (lost?.kind === "gaveUp") {
    return (
      <button type="button" className="btn-ghost mt-2" onClick={onAskAgain}>
        {t("askAgain")}
      </button>
    );
  }
  if (lost?.kind === "restarting" || run.step === "launch") return null;
  const now = [...run.steps].reverse().find((s) => s.status === "running");
  return now?.detail ? (
    <p className="mt-1 text-xs wrap-anywhere" style={muted}>
      {now.detail}
    </p>
  ) : null;
}

/**
 * How to restore the backup a run made, when that may be needed: said
 * first, as restoring loses what came after it; the commands folded.
 */
function Restore({ run, item }: { run: UpdateRun; item: BackupItem | undefined }) {
  const t = useTranslations("settings.run");
  const format = useFormatter();
  if (!item || item.restore.length === 0) return null;
  const made = item.created_at ?? run.steps.find((s) => s.id === "backup")?.finished_at ?? run.started_at;
  return (
    <div className="mt-3">
      <p className="text-xs">{t("restoreWhen", { when: format.dateTime(new Date(made), { dateStyle: "medium", timeStyle: "short" }) })}</p>
      <div className="mt-2">
        <Fold head={<span className="text-xs font-medium">{t("restoreCommands")}</span>}>
          <Commands lines={item.restore} />
        </Fold>
      </div>
    </div>
  );
}

/** How a run ended, and what to do about it. */
function Ended({ run, current, backups }: { run: UpdateRun; current: string; backups: BackupsView | null }) {
  const t = useTranslations("settings.run");
  const item = run.backup ? backups?.items.find((i) => i.path === run.backup?.path) : undefined;
  const version = tagged(run.to ?? "");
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
  const untouched = <p className="mt-2 text-xs">{t("untouched")}</p>;
  const restore = <Restore run={run} item={item} />;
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
    case "succeeded": {
      // As the sidebar says: the dashboard is not the gateway's.
      const reload = plain(current) !== plain(DASHBOARD_VERSION);
      return (
        <div className="notice notice-success mt-3">
          <p>{plain(current) === plain(version) ? t("succeeded", { version }) : t("succeededTo", { version })}</p>
          {reload && (
            <>
              <p className="mt-1">{t("reloadHint")}</p>
              <button type="button" className="btn-primary mt-3" onClick={() => location.reload()}>
                {t("reload")}
              </button>
            </>
          )}
        </div>
      );
    }
    case "rolled_back":
      return (
        <div className="notice notice-attention mt-3">
          <p>{t("rolledBack", { version })}</p>
          {errorLine}
          <p className="mt-2 text-xs">{t("rolledBackNoRestore")}</p>
          {backupUsed}
          {restore}
          {journal}
        </div>
      );
    case "interrupted":
      return (
        <div className="notice notice-attention mt-3">
          <p>{t("interrupted")}</p>
          {changedServer(run) ? (
            <>
              {backupUsed}
              {restore}
            </>
          ) : (
            untouched
          )}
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
                  {changedServer(run) ? restore : untouched}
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

type StepStatus = RunStep["status"] | Planned["status"];

/** Between steps that changed at the same time, each moves this much after the one before; together at most `STEPS_SPREAD_MS`. */
const STEP_STAGGER_MS = 180;
const STEPS_SPREAD_MS = 540;

/**
 * The steps' states as last shown, and those that changed then, each with
 * how long after the first of them it moves: what the page sees change,
 * not the states it opened on.
 */
type Seen = { states: Record<string, StepStatus>; moved: Record<string, number> };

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
  // A step's key is its id, and which time it is taken: a step to come keeps
  // it once taken, whatever comes before it.
  const counted: Record<string, number> = {};
  const keys = rows.map((s) => {
    counted[s.id] = (counted[s.id] ?? 0) + 1;
    return `${s.id}-${counted[s.id]}`;
  });
  const [seen, setSeen] = useState<Seen>(() => ({
    states: Object.fromEntries(keys.map((k, i) => [k, rows[i].status])),
    moved: {},
  }));
  const changed = keys.filter((k, i) => seen.states[k] !== rows[i].status);
  if (changed.length > 0) {
    const stagger = changed.length > 1 ? Math.min(STEP_STAGGER_MS, STEPS_SPREAD_MS / (changed.length - 1)) : 0;
    setSeen({
      states: Object.fromEntries(keys.map((k, i) => [k, rows[i].status])),
      moved: Object.fromEntries(changed.map((k, i) => [k, Math.round(i * stagger)])),
    });
  }
  return (
    <ol className="run-steps">
      {rows.map((s, i) => {
        const begun = "started_at" in s;
        const spent = begun ? seconds(s, now) : null;
        const length =
          spent === null
            ? null
            : spent < 60
              ? t("took", { seconds: spent })
              : t("tookMinutes", { minutes: Math.floor(spent / 60), seconds: spent % 60 });
        const after = seen.moved[keys[i]];
        return (
          <li
            key={keys[i]}
            data-status={s.status}
            data-moved={after !== undefined || undefined}
            style={after ? ({ "--step-after": `${after}ms` } as React.CSSProperties) : undefined}
          >
            <span className="run-step-mark" aria-hidden="true">
              <span className="run-step-dot" />
              {s.status === "done" ? (
                <StepGlyph strokes={["M4.5 12.5l5 5L19.5 7"]} />
              ) : s.status === "failed" ? (
                <StepGlyph strokes={["M17 7 7 17", "M7 7l10 10"]} />
              ) : s.status === "skipped" ? (
                <StepGlyph strokes={["M6 12h12"]} />
              ) : null}
            </span>
            <span className="min-w-0">
              <span className="run-step-name">{t(`step.${s.id}`)}</span>
              <span className="sr-only"> ({t(`stepState.${s.status}`)})</span>
              {begun && s.detail && <span className="run-step-detail">{s.detail}</span>}
            </span>
            <span className="run-step-time tabular">{length}</span>
          </li>
        );
      })}
    </ol>
  );
}

/** A step's mark, its strokes drawn in turn when the step is seen to end. */
function StepGlyph({ strokes }: { strokes: string[] }) {
  return (
    <svg
      className="run-step-glyph"
      width="12"
      height="12"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2.5"
      strokeLinecap="round"
      strokeLinejoin="round"
    >
      {strokes.map((d, i) => (
        <path key={d} d={d} pathLength={1} style={i > 0 ? ({ "--stroke-after": `${i * 90}ms` } as React.CSSProperties) : undefined} />
      ))}
    </svg>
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
