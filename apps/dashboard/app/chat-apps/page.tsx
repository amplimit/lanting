"use client";

/**
 * `/chat-apps` — the Telegram, Lark / Feishu and Discord bots the gateway
 * runs for agents (issue #519), the operator's: each kind with whether its
 * adapter is installed, the chat apps of it with how each is doing, and a
 * form to add or change one. The platform's secrets are written, never read
 * back. Adapters are installed on the server with `lanting channel
 * install`: the page gives the command, and never runs it.
 */

import Link from "next/link";
import { useCallback, useEffect, useId, useRef, useState } from "react";
import { useFormatter, useTranslations } from "use-intl";
import { confirmed } from "@/components/Confirm";
import { Contents } from "@/components/Contents";
import { Commands, Fold } from "@/components/Widgets";
import {
  ApiError,
  api,
  chatAppRefusal,
  type ChatAppAdapter,
  type ChatAppAgent,
  type ChatAppChange,
  type ChatAppKind,
  type ChatAppRefusal,
  type ChatAppView,
  type ChatAppsView,
  type NewChatApp,
} from "@/lib/api";
import { useLanguage } from "@/lib/i18n";

type Words = ReturnType<typeof useTranslations<"chatApps">>;

const muted = { color: "var(--color-body)" };
const labelColor = { color: "var(--color-label)" };
const dangerText = { color: "var(--color-danger)" };
const code = (chunks: React.ReactNode) => <code className="font-mono">{chunks}</code>;

/** As the gateway checks them (crates/lanting-gateway/src/api/chat_apps.rs). */
const MAX_ID_CHARS = 64;
const UNIT_NAME_MAX = 255;
const MAX_LISTED = 1000;
const MAX_LISTED_CHARS = 200;
const MAX_SETTING_CHARS = 256;
const MAX_SECRET_BYTES = 4096;
const MAX_BOT_USERNAME_CHARS = 64;
/** How often the page asks how the chat apps are doing. */
const REFRESH_MS = 10_000;
/** Restarts of an adapter that never connected, past which it is said to keep exiting. */
const KEEPS_EXITING = 3;

const CONTROL = /[\u0000-\u001f\u007f]/;

/** Where the guide is, in the dashboard's language. */
function useGuide(): (anchor: string) => string {
  const { language } = useLanguage();
  return (anchor) => `https://github.com/amplimit/lanting/blob/main/docs/${language === "zh" ? "zh" : "en"}/channels.md#${anchor}`;
}

/** The adapter's own setup steps, by kind. */
const SETUP_STEPS: Record<string, string> = {
  telegram: "https://github.com/amplimit/lanting-channel-telegram#managed-mode",
  lark: "https://github.com/amplimit/lanting-channel-lark#1-lark-developer-console",
  discord: "https://github.com/amplimit/lanting-channel-discord#1-make-the-discord-bot",
};

export default function ChatAppsPage() {
  const t = useTranslations("chatApps");
  const [view, setView] = useState<ChatAppsView | null>(null);
  const [error, setError] = useState<{ status: number; message: string } | null>(null);
  // The request under way: one asked after it, or the page going away or
  // out of view, ends it.
  const asking = useRef<AbortController | null>(null);
  const load = useCallback(async (): Promise<void> => {
    asking.current?.abort();
    const ask = new AbortController();
    asking.current = ask;
    try {
      const v = await api.chatApps.list(ask.signal);
      if (ask.signal.aborted) return;
      setView(v);
      setError(null);
    } catch (e: unknown) {
      if (ask.signal.aborted) return;
      setError({
        status: e instanceof ApiError ? e.status : 0,
        message: e instanceof Error ? e.message : String(e),
      });
    } finally {
      if (asking.current === ask) asking.current = null;
    }
  }, []);
  const reload = useCallback(() => void load(), [load]);
  // How each is doing changes as its adapter connects: asked again while
  // the page is in view, each time a while after the last answer came.
  useEffect(() => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    let round = 0;
    const ask = () => {
      clearTimeout(timer);
      const mine = ++round;
      void load().then(() => {
        if (mine === round && document.visibilityState === "visible") timer = setTimeout(ask, REFRESH_MS);
      });
    };
    const stop = () => {
      round++;
      clearTimeout(timer);
      asking.current?.abort();
    };
    const visibility = () => {
      if (document.visibilityState === "visible") ask();
      else stop();
    };
    ask();
    document.addEventListener("visibilitychange", visibility);
    return () => {
      document.removeEventListener("visibilitychange", visibility);
      stop();
    };
  }, [load]);

  const secretsKey = view?.secrets_key !== false;
  return (
    <div className="toc-page">
      <div className="toc-frame">
        <h1 className="display-h2 mb-2">{t("title")}</h1>
        <p className="mb-8 text-sm" style={muted}>
          {t.rich("intro", { code })}
        </p>
        {error && (
          <div className="notice notice-danger mb-4" role="alert">
            {error.status === 403 ? t("notOperator") : t("loadFailed", { why: error.message })}
            {error.status !== 403 && (
              <button type="button" className="btn-quiet ml-3" onClick={reload}>
                {t("retry")}
              </button>
            )}
          </div>
        )}
        {!view && !error && (
          <p className="text-sm" style={muted} role="status">
            {t("loading")}
          </p>
        )}
        <Contents reserve />
        {view && (
          <>
            {!secretsKey && (
              <div id="no-key" className="notice notice-danger mb-6">
                <p className="m-0 font-medium">{t("noKey.title")}</p>
                <p className="m-0 mt-1">{t.rich("noKey.body", { code })}</p>
              </div>
            )}
            {view.kinds.map((kind) => (
              <KindSection
                key={kind.kind}
                kind={kind}
                adapter={view.adapters?.find((a) => a.kind === kind.kind) ?? null}
                apps={view.accounts.filter((a) => a.channel === kind.kind)}
                agents={view.agents ?? []}
                secretsKey={secretsKey}
                onChanged={reload}
              />
            ))}
          </>
        )}
      </div>
    </div>
  );
}

/** A kind of chat app: whether its adapter is installed, how to set one up, its chat apps. */
function KindSection({
  kind,
  adapter,
  apps,
  agents,
  secretsKey,
  onChanged,
}: {
  kind: ChatAppKind;
  adapter: ChatAppAdapter | null;
  apps: ChatAppView[];
  agents: ChatAppAgent[];
  secretsKey: boolean;
  onChanged: () => void;
}) {
  const t = useTranslations("chatApps");
  const id = `kind-${kind.kind}`;
  const formId = `${id}-add`;
  const [adding, setAdding] = useState(false);
  const [said, setSaid] = useState<{ ok: boolean; text: string } | null>(null);
  const addButton = useRef<HTMLButtonElement>(null);
  const close = () => {
    setAdding(false);
    requestAnimationFrame(() => addButton.current?.focus());
  };
  return (
    <section id={id} className="card mb-6 px-4 py-4" aria-labelledby={`${id}-title`}>
      <div className="mb-2 flex flex-wrap items-center gap-x-3 gap-y-2">
        <h2 id={`${id}-title`} className="display-h3">
          {t("kindName", { kind: kind.kind })}
        </h2>
        <AdapterPill adapter={adapter} />
        <span className="flex-1" />
        <button
          ref={addButton}
          type="button"
          className="btn-primary"
          aria-expanded={adding}
          aria-controls={adding ? formId : undefined}
          aria-describedby={secretsKey ? undefined : "no-key"}
          disabled={!secretsKey}
          onClick={() => {
            setSaid(null);
            setAdding(!adding);
          }}
        >
          {t("add", { kind: kind.kind })}
        </button>
      </div>
      <AdapterNotice kind={kind.kind} adapter={adapter} />
      <div className="mb-3">
        <Fold head={<span className="text-xs font-medium">{t("setup.title")}</span>}>
          <Setup kind={kind.kind} />
        </Fold>
      </div>
      {said && (
        <p
          className={`notice ${said.ok ? "notice-success" : "notice-attention"} mb-3 wrap-anywhere`}
          role={said.ok ? "status" : "alert"}
        >
          {said.text}
        </p>
      )}
      {adding && (
        <AppForm
          formId={formId}
          kind={kind}
          agents={agents}
          adapter={adapter}
          onCancel={close}
          onSaved={(text, ok) => {
            setSaid({ ok, text });
            close();
            onChanged();
          }}
          onStale={onChanged}
        />
      )}
      {apps.length === 0 ? (
        !adding && (
          <p className="m-0 text-sm" style={muted}>
            {t("none")}
          </p>
        )
      ) : (
        <ul className="grid">
          {apps.map((app) => (
            <App
              key={`${app.source}-${app.account_id}`}
              app={app}
              kind={kind}
              adapter={adapter}
              agents={agents}
              secretsKey={secretsKey}
              onChanged={onChanged}
            />
          ))}
        </ul>
      )}
    </section>
  );
}

/** Whether the gateway can run the kind's adapters, at a glance. */
function AdapterPill({ adapter }: { adapter: ChatAppAdapter | null }) {
  const t = useTranslations("chatApps");
  if (!adapter || !adapter.known) return null;
  const why = adapter.cannot_run?.reason;
  if (!why) return <span className="pill pill-running">{t("adapter.installed")}</span>;
  if (why === "not_root" || why === "not_systemd_unit") return <span className="pill pill-stopped">{t("adapter.byHand")}</span>;
  if (why === "not_installed") return <span className="pill pill-attention">{t("adapter.notInstalled")}</span>;
  return <span className="pill pill-error">{t("adapter.cannotRun")}</span>;
}

/** Why the gateway cannot run the kind's adapters, and what IT runs on the server. */
function AdapterNotice({ kind, adapter }: { kind: string; adapter: ChatAppAdapter | null }) {
  const t = useTranslations("chatApps");
  const guide = useGuide();
  const why = adapter?.cannot_run;
  if (!why) return null;
  if (why.reason === "not_root" || why.reason === "not_systemd_unit") {
    return (
      <p className="mb-3 text-sm" style={muted}>
        {t.rich("adapter.host", {
          link: (chunks) => (
            <a className="underline" href={guide("adapters-the-gateway-runs")} target="_blank" rel="noreferrer">
              {chunks}
            </a>
          ),
        })}
      </p>
    );
  }
  const words =
    why.reason === "not_installed"
      ? t("adapter.notInstalledBody", { kind })
      : why.reason === "no_binary"
        ? t("adapter.noBinary", { kind })
        : why.reason === "binary_unsafe"
          ? t("adapter.binaryUnsafe", { kind })
          : t("adapter.other", { why: why.says });
  return (
    <div className="notice notice-attention mb-3">
      <p className="m-0">{words}</p>
      {why.run && <Commands lines={[why.run]} label={t("adapter.commandsLabel")} all={false} />}
      <p className="m-0 mt-2 text-xs">{t("adapter.afterInstall")}</p>
    </div>
  );
}

/** A link to a page elsewhere, opened apart. */
function outward(href: string, chunks: React.ReactNode): React.ReactNode {
  return (
    <a className="underline" href={href} target="_blank" rel="noreferrer">
      {chunks}
    </a>
  );
}

/** What to set up on the platform first: a few lines, and where the rest is. */
function Setup({ kind }: { kind: string }) {
  const t = useTranslations("chatApps");
  const steps = SETUP_STEPS[kind];
  let body: React.ReactNode = null;
  if (kind === "telegram") {
    body = t.rich("setup.telegram", { code, botfather: (chunks) => outward("https://t.me/BotFather", chunks) });
  } else if (kind === "lark") {
    body = t.rich("setup.lark", {
      code,
      lark: (chunks) => outward("https://open.larksuite.com/app", chunks),
      feishu: (chunks) => outward("https://open.feishu.cn/app", chunks),
    });
  } else if (kind === "discord") {
    body = t.rich("setup.discord", { code, portal: (chunks) => outward("https://discord.com/developers/applications", chunks) });
  }
  return (
    <div className="mt-2 grid gap-1 text-xs" style={muted}>
      {body && <p className="m-0">{body}</p>}
      {steps && <p className="m-0">{t.rich("setup.more", { link: (chunks) => outward(steps, chunks) })}</p>}
    </div>
  );
}

/** How a chat app is doing, as a pill and the words for it. */
function useStatus(app: ChatAppView, adapter: ChatAppAdapter | null): { pill: string; text: string } {
  const t = useTranslations("chatApps");
  if (app.unknown_policy) return { pill: "pill-error", text: t("status.unknownPolicy") };
  if (app.shadowed) return { pill: "pill-stopped", text: t("status.shadowed") };
  if (app.paused) return { pill: "pill-stopped", text: t("status.paused") };
  if (app.connected) {
    switch (app.adapter_state) {
      case "connected":
        return { pill: "pill-running", text: t("status.connected") };
      case "auth_failed":
        return { pill: "pill-error", text: t("status.authFailed", { kind: app.channel }) };
      case "failed":
        return { pill: "pill-error", text: t("status.failed") };
      default:
        // A managed adapter says how it is doing; one of config.toml's may say nothing.
        return app.managed || app.source === "dashboard"
          ? { pill: "pill-attention", text: t("status.connecting") }
          : { pill: "pill-running", text: t("status.connected") };
    }
  }
  if (app.source === "dashboard" && (app.unit?.cannot_run || adapter?.cannot_run)) {
    const host = adapter?.cannot_run?.reason === "not_root" || adapter?.cannot_run?.reason === "not_systemd_unit";
    if (!host) return { pill: "pill-attention", text: t("status.notRunning") };
  }
  if (app.unit?.runs && (app.unit.restarts ?? 0) >= KEEPS_EXITING) return { pill: "pill-error", text: t("status.keepsExiting") };
  if (app.unit?.runs) return { pill: "pill-attention", text: t("status.starting") };
  return { pill: "pill-stopped", text: t("status.notConnected") };
}

/** What the agent of `id` is called, and whose it is. */
function agentOf(agents: ChatAppAgent[], id: string | null): ChatAppAgent | null {
  return id ? (agents.find((a) => a.id === id) ?? null) : null;
}

/** One chat app: how it is doing, what it is, and what can be done with it. */
function App({
  app,
  kind,
  adapter,
  agents,
  secretsKey,
  onChanged,
}: {
  app: ChatAppView;
  kind: ChatAppKind;
  adapter: ChatAppAdapter | null;
  agents: ChatAppAgent[];
  secretsKey: boolean;
  onChanged: () => void;
}) {
  const t = useTranslations("chatApps");
  const status = useStatus(app, adapter);
  const id = `app-${app.channel}-${app.source}-${app.account_id}`;
  const [editing, setEditing] = useState(false);
  const [busy, setBusy] = useState(false);
  const [outcome, setOutcome] = useState<Outcome | null>(null);
  const editButton = useRef<HTMLButtonElement>(null);
  const ours = app.source === "dashboard";
  const agent = agentOf(agents, app.agent_id);
  const closeForm = () => {
    setEditing(false);
    requestAnimationFrame(() => editButton.current?.focus());
  };

  async function act(what: "pause" | "resume" | "remove") {
    if (what === "remove") {
      const ok = await confirmed({
        title: t("remove.title", { name: app.account_id }),
        body: t("remove.body"),
        action: t("remove.action"),
        danger: true,
        typeToConfirm: app.account_id,
      });
      if (!ok) return;
    }
    setBusy(true);
    setOutcome(null);
    try {
      if (what === "pause") await api.chatApps.pause(app.channel, app.account_id);
      else if (what === "resume") await api.chatApps.resume(app.channel, app.account_id);
      else await api.chatApps.remove(app.channel, app.account_id);
      onChanged();
    } catch (e) {
      setOutcome(outcomeOf(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <li id={id} className="grid gap-2 py-3" style={{ borderTop: "1px solid var(--color-border-default)" }} aria-labelledby={`${id}-title`}>
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
        <h3 id={`${id}-title`} className="m-0 font-mono text-sm font-semibold" style={{ color: "var(--color-heading)" }}>
          {app.account_id}
        </h3>
        <span className={`pill ${status.pill}`}>{status.text}</span>
        {!ours && <span className="pill pill-created">{t("status.config")}</span>}
      </div>

      <dl className="m-0 grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 gap-y-1 text-sm">
        <dt style={muted}>{t("app.agent")}</dt>
        <dd className="m-0 wrap-anywhere">
          {agent ? (
            <>
              <Link href={`/agent/settings?id=${agent.id}`} className="underline">
                {agent.name}
              </Link>
              {agent.owner && (
                <span className="text-xs" style={muted}>
                  {" "}
                  {t("app.ownedBy", { owner: agent.owner })}
                </span>
              )}
            </>
          ) : app.agent_id ? (
            <span style={dangerText}>{t("app.agentGone")}</span>
          ) : (
            <span style={muted}>{t("app.agentNone")}</span>
          )}
        </dd>
        {kind.kind === "lark" && ours && (
          <>
            <dt style={muted}>{t("form.domain")}</dt>
            <dd className="m-0">
              {app.settings.domain ? t("app.domain", { domain: app.settings.domain }) : <span style={{ color: "var(--color-attention-text)" }}>{t("app.domainUnset")}</span>}
            </dd>
            <dt style={muted}>{t("form.setting", { name: "app_id" })}</dt>
            <dd className="m-0 font-mono wrap-anywhere">{app.settings.app_id ?? "—"}</dd>
          </>
        )}
        {ours &&
          kind.secrets.map((field) => (
            <SecretFact key={field} field={field} state={app.secrets[field]} />
          ))}
        <dt style={muted}>{t("app.who")}</dt>
        <dd className="m-0">
          {t("app.dm", { policy: app.dm_policy })}
          {" · "}
          {t("app.groups", { policy: app.group_policy })}
        </dd>
      </dl>

      <Notes app={app} kind={kind} adapter={adapter} secretsKey={secretsKey} />

      {outcome && <OutcomeNotice outcome={outcome} kind={kind.kind} onStale={onChanged} />}

      {ours && !app.unknown_policy && (
        <div className="flex flex-wrap items-center gap-2">
          <button
            ref={editButton}
            type="button"
            className="btn-ghost"
            aria-expanded={editing}
            aria-controls={editing ? `${id}-edit` : undefined}
            aria-label={t("actions.editLabel", { name: app.account_id })}
            onClick={() => setEditing(!editing)}
            disabled={busy}
          >
            {t("actions.edit")}
          </button>
          <button
            type="button"
            className="btn-ghost"
            aria-label={t(app.paused ? "actions.resumeLabel" : "actions.pauseLabel", { name: app.account_id })}
            onClick={() => void act(app.paused ? "resume" : "pause")}
            disabled={busy}
          >
            {app.paused ? t("actions.resume") : t("actions.pause")}
          </button>
          <button
            type="button"
            className="btn-word-danger"
            aria-label={t("actions.removeLabel", { name: app.account_id })}
            onClick={() => void act("remove")}
            disabled={busy}
          >
            {t("actions.remove")}
          </button>
        </div>
      )}
      {ours && app.unknown_policy && (
        <div>
          <button
            type="button"
            className="btn-word-danger"
            aria-label={t("actions.removeLabel", { name: app.account_id })}
            onClick={() => void act("remove")}
            disabled={busy}
          >
            {t("actions.remove")}
          </button>
        </div>
      )}
      {editing && (
        <AppForm
          formId={`${id}-edit`}
          kind={kind}
          agents={agents}
          adapter={adapter}
          app={app}
          onCancel={closeForm}
          onSaved={(text, ok) => {
            setOutcome(ok ? { kind: "saved", text } : { kind: "partial", text });
            closeForm();
            onChanged();
          }}
          onStale={onChanged}
        />
      )}
    </li>
  );
}

function SecretFact({ field, state }: { field: string; state: "set" | "missing" | undefined }) {
  const t = useTranslations("chatApps");
  return (
    <>
      <dt style={muted}>{t("form.secret", { name: field })}</dt>
      <dd className="m-0">
        {state === "set" ? (
          <span>{t("app.secretSet")}</span>
        ) : (
          <span style={{ color: "var(--color-attention-text)" }}>{t("app.secretMissing")}</span>
        )}
      </dd>
    </>
  );
}

/** What keeps a chat app from working, and what to do. */
function Notes({
  app,
  kind,
  adapter,
  secretsKey,
}: {
  app: ChatAppView;
  kind: ChatAppKind;
  adapter: ChatAppAdapter | null;
  secretsKey: boolean;
}) {
  const t = useTranslations("chatApps");
  const format = useFormatter();
  const when = (iso: string) => format.dateTime(new Date(iso), { dateStyle: "medium", timeStyle: "short" });
  const notes: React.ReactNode[] = [];
  const ours = app.source === "dashboard";
  const unit = app.unit;
  const logs = unit?.logs;

  if (!ours) notes.push(<p key="config" className="m-0 text-xs" style={muted}>{t("app.configNote")}</p>);
  if (app.shadowed) notes.push(<p key="shadowed" className="m-0 text-xs" style={muted}>{t("app.shadowedNote")}</p>);
  if (app.unknown_policy) notes.push(<p key="unknown" className="m-0 text-xs" style={muted}>{t("app.unknownPolicyNote")}</p>);
  if (ours && app.paused) notes.push(<p key="paused" className="m-0 text-xs" style={muted}>{t("app.pausedNote")}</p>);

  const active = ours && !app.paused && !app.shadowed && !app.unknown_policy;
  if (active) {
    const missing = kind.secrets.filter((f) => app.secrets[f] !== "set");
    if (missing.length > 0) {
      notes.push(
        <p key="missing" className="notice notice-attention m-0 text-sm">
          {t("problem.secretMissing", { fields: missing.map((f) => t("form.secret", { name: f })).join(", ") })}
        </p>,
      );
    }
    if (app.secrets_withheld) {
      notes.push(
        <div key="withheld" className="notice notice-attention text-sm">
          <p className="m-0">{!secretsKey ? t("problem.withheldNoKey") : t("problem.withheldConnection")}</p>
          <p className="m-0 mt-1 text-xs wrap-anywhere">{t("problem.says", { error: app.secrets_withheld })}</p>
        </div>,
      );
    }
    if (app.connected && app.adapter_state === "auth_failed") {
      notes.push(
        <div key="auth" className="notice notice-danger text-sm">
          <p className="m-0">{t("problem.authFailed", { kind: app.channel })}</p>
          <p className="m-0 mt-1">{t("problem.authFailedFix", { kind: app.channel })}</p>
        </div>,
      );
    } else if (app.connected && app.adapter_state === "failed") {
      notes.push(
        <div key="failed" className="notice notice-danger text-sm">
          <p className="m-0">{t("problem.failed", { kind: app.channel })}</p>
          {logs && <Commands lines={[logs]} label={t("problem.logsLabel")} all={false} />}
        </div>,
      );
    }
    if (app.connected && !app.managed && unit?.runs) {
      notes.push(
        <div key="old" className="notice notice-attention text-sm">
          <p className="m-0">{t("problem.notManaged")}</p>
          <Commands lines={[`sudo lanting channel install ${app.channel}`]} label={t("adapter.commandsLabel")} all={false} />
        </div>,
      );
    }
    if (!app.connected && unit?.runs && (unit.restarts ?? 0) >= KEEPS_EXITING) {
      notes.push(
        <div key="exiting" className="notice notice-attention text-sm">
          <p className="m-0">{t("problem.keepsExiting", { count: unit.restarts ?? 0 })}</p>
          <Commands
            lines={[unit.logs, `sudo lanting channel install ${app.channel}`]}
            label={t("adapter.commandsLabel")}
            all={false}
          />
        </div>,
      );
    }
    const foreign = unit?.cannot_run?.reason === "foreign" ? unit.cannot_run : null;
    if (foreign) {
      notes.push(
        <div key="foreign" className="notice notice-attention text-sm">
          <p className="m-0">{t("problem.foreign")}</p>
          {foreign.run && <Commands lines={[foreign.run]} label={t("adapter.commandsLabel")} all={false} />}
        </div>,
      );
    } else if (unit?.cannot_run && adapter?.cannot_run && !app.connected) {
      const host = adapter.cannot_run.reason === "not_root" || adapter.cannot_run.reason === "not_systemd_unit";
      if (!host) notes.push(<p key="kind" className="m-0 text-xs" style={muted}>{t("problem.kindCannotRun")}</p>);
    }
    if (unit?.error) {
      notes.push(
        <p key="unit" className="m-0 text-xs wrap-anywhere" style={dangerText}>
          {t("problem.unitError", { error: unit.error })}
        </p>,
      );
    }
  }
  // The last error stays until the adapter connects: said while it is not.
  if (ours && app.last_error && app.adapter_state !== "connected" && !app.paused) {
    const said = lastError(app.last_error);
    notes.push(
      <p key="last" className="m-0 text-xs wrap-anywhere" style={muted}>
        {t("problem.lastError", {
          when: app.last_error_at ? when(app.last_error_at) : "—",
          state: said.state,
          error: said.error,
        })}
      </p>,
    );
  }
  if (notes.length === 0) return null;
  return <div className="grid gap-2">{notes}</div>;
}

/** A chat app's last error, as the gateway keeps it: `<state>: <error>`. */
function lastError(text: string): { state: string; error: string } {
  const m = /^(auth_failed|failed|secrets withheld): ([\s\S]*)$/.exec(text);
  if (!m) return { state: "other", error: text };
  return { state: m[1] === "secrets withheld" ? "withheld" : m[1], error: m[2] };
}

/** What changing a chat app came to, said where it is. */
type Outcome =
  | { kind: "saved"; text: string }
  | { kind: "partial"; text: string }
  | { kind: "refused"; refusal: ChatAppRefusal | null; why: string; status: number }
  | { kind: "failed"; why: string }
  | { kind: "reloaded" };

function outcomeOf(e: unknown): Outcome {
  const why = e instanceof Error ? e.message : String(e);
  if (e instanceof ApiError && (e.status === 400 || e.status === 409)) {
    return { kind: "refused", refusal: chatAppRefusal(e), why, status: e.status };
  }
  return { kind: "failed", why };
}

function OutcomeNotice({ outcome, kind, onStale }: { outcome: Outcome; kind: string; onStale: () => void }) {
  const t = useTranslations("chatApps");
  if (outcome.kind === "saved") {
    return (
      <p className="notice notice-success m-0 text-sm" role="status">
        {outcome.text}
      </p>
    );
  }
  if (outcome.kind === "partial") {
    return (
      <p className="notice notice-attention m-0 text-sm wrap-anywhere" role="alert">
        {outcome.text}
      </p>
    );
  }
  if (outcome.kind === "reloaded") {
    return (
      <p className="notice notice-attention m-0 text-sm" role="status">
        {t("form.reloaded")}
      </p>
    );
  }
  if (outcome.kind === "failed") {
    return (
      <p className="notice notice-danger m-0 text-sm wrap-anywhere" role="alert">
        {t("refused.failed", { why: outcome.why })}
      </p>
    );
  }
  const words = outcome.refusal ? refusalWords(outcome.refusal, kind, t) : null;
  return (
    <div className="notice notice-danger m-0 text-sm" role="alert">
      <p className="m-0 font-medium">{t("refused.title")}</p>
      <p className="m-0 mt-1 wrap-anywhere">{words ?? t("refused.says", { why: outcome.why })}</p>
      {outcome.refusal?.reason.kind === "changed" && (
        <button type="button" className="btn-ghost mt-2" onClick={onStale}>
          {t("refused.lookAgain")}
        </button>
      )}
    </div>
  );
}

/** A field's name as the form says it. */
function fieldName(field: string, t: Words): string {
  switch (field) {
    case "allow_from":
      return t("form.allowFrom");
    case "allow_groups":
      return t("form.allowGroups");
    case "admins":
      return t("form.admins");
    case "bot_username":
      return t("form.botUsername");
    case "domain":
      return t("form.domain");
    case "app_id":
      return t("form.setting", { name: field });
    case "bot_token":
    case "app_secret":
      return t("form.secret", { name: field });
    default:
      return field;
  }
}

/**
 * Why the gateway refused, in the dashboard's words; `null` for a reason
 * it does not know, which the gateway's own words then say.
 */
function refusalWords(refusal: ChatAppRefusal, kind: string, t: Words): string | null {
  const r = refusal.reason;
  switch (r.kind) {
    case "unknown_kind":
      return t("refused.unknownKind", { kinds: r.kinds.join(", ") });
    case "bad_id":
      return t("refused.badId", { max: r.max });
    case "id_too_long":
      return t("refused.idTooLong", { max: r.max });
    case "too_many":
      return t("refused.tooMany", { field: fieldName(r.field, t), max: r.max });
    case "bad_listed":
      return t("refused.badListed", { field: fieldName(r.field, t), max: r.max });
    case "bad_bot_username":
      return t("refused.badBotUsername", { max: r.max });
    case "settings_not_object":
      return t("refused.settingsNotObject");
    case "secret_in_settings":
      return t("refused.secretInSettings", { field: fieldName(r.field, t) });
    case "unknown_setting":
      return t("refused.unknownSetting", { field: r.field });
    case "setting_not_text":
      return t("refused.badSetting", { field: fieldName(r.field, t), max: MAX_SETTING_CHARS });
    case "bad_setting":
      return t("refused.badSetting", { field: fieldName(r.field, t), max: r.max });
    case "not_a_choice":
    case "setting_missing":
      return r.field === "domain" ? t("form.errors.domain") : t("refused.settingMissing", { field: fieldName(r.field, t) });
    case "bad_agent":
    case "no_agent":
      return t("refused.noAgent");
    case "no_key":
      return t("refused.noKey");
    case "unknown_secret":
      return t("refused.unknownSecret", { secrets: r.secrets.map((s) => fieldName(s, t)).join(", ") });
    case "bad_secret":
      return t("refused.badSecret", { field: fieldName(r.field, t), max: r.max });
    case "in_config":
      return t("refused.inConfig");
    case "config_policies_only":
      return t("refused.configPoliciesOnly");
    case "config_uses_token":
      return t("refused.configUsesToken", { credential: r.credential });
    case "exists":
      return t("refused.exists", { kind });
    case "unknown_policy":
      return t("refused.unknownPolicy");
    case "changed":
      return t("refused.changed");
    case "token_not_shown":
      return t("refused.tokenNotShown");
    default:
      return null;
  }
}

/** What the form's fields hold while it is filled in. */
type Draft = {
  id: string;
  agent: string;
  dm: "allowlist" | "open";
  allowFrom: string;
  groups: "off" | "allowlist" | "open";
  allowGroups: string;
  admins: string;
  botUsername: string;
  settings: Record<string, string>;
  /** Secrets typed in: replaced on save; empty, the one set stays. */
  secrets: Record<string, string>;
};

function draftOf(app: ChatAppView | undefined, agents: ChatAppAgent[]): Draft {
  return {
    id: app?.account_id ?? "",
    agent: app?.agent_id ?? (agents.length === 1 ? agents[0].id : ""),
    dm: app?.dm_policy === "open" ? "open" : "allowlist",
    allowFrom: (app?.allow_from ?? []).join("\n"),
    groups: app?.group_policy === "open" ? "open" : app?.group_policy === "allowlist" ? "allowlist" : "off",
    allowGroups: (app?.allow_groups ?? []).join("\n"),
    admins: (app?.admins ?? []).join("\n"),
    botUsername: app?.bot_username ?? "",
    settings: { ...(app?.settings ?? {}) },
    secrets: {},
  };
}

/** The lines of a list field, as the gateway takes them. */
function lines(text: string): string[] {
  return text
    .split("\n")
    .map((l) => l.trim())
    .filter((l) => l !== "");
}

/** The length of the adapter's unit name for `id`, as systemd escapes it. */
function unitNameLength(kind: string, id: string): number {
  const dashes = id.split("-").length - 1;
  return `lanting-channel-${kind}@.service`.length + id.length + 3 * dashes;
}

/** What is wrong with each field of `draft`, by field. */
function check(draft: Draft, kind: ChatAppKind, app: ChatAppView | undefined, t: Words): Record<string, string> {
  const errors: Record<string, string> = {};
  if (!app) {
    if (draft.id === "") errors.id = t("form.errors.required");
    else if (draft.id.length > MAX_ID_CHARS || !/^[a-z0-9][a-z0-9_-]*$/.test(draft.id))
      errors.id = t("form.errors.id", { max: MAX_ID_CHARS });
    else if (unitNameLength(kind.kind, draft.id) > UNIT_NAME_MAX) errors.id = t("form.errors.idLong");
  }
  for (const setting of kind.settings) {
    const value = (draft.settings[setting.name] ?? "").trim();
    const had = !app || app.settings[setting.name] !== undefined;
    if (value === "") {
      if (setting.required && had)
        errors[setting.name] = setting.name === "domain" ? t("form.errors.domain") : t("form.errors.required");
    } else if (setting.choices.length > 0 && !setting.choices.includes(value)) {
      errors[setting.name] = setting.name === "domain" ? t("form.errors.domain") : t("form.errors.required");
    } else if (value.length > MAX_SETTING_CHARS || CONTROL.test(value)) {
      errors[setting.name] = t("form.errors.setting", { max: MAX_SETTING_CHARS });
    }
  }
  for (const field of kind.secrets) {
    const value = (draft.secrets[field] ?? "").trim();
    if (value === "") {
      if (!app || app.secrets[field] !== "set") errors[`secret-${field}`] = t("form.errors.required");
    } else if (new TextEncoder().encode(value).length > MAX_SECRET_BYTES || CONTROL.test(value)) {
      errors[`secret-${field}`] = t("form.errors.secret", { max: MAX_SECRET_BYTES });
    }
  }
  for (const [name, text] of [
    ["allowFrom", draft.allowFrom],
    ["allowGroups", draft.allowGroups],
    ["admins", draft.admins],
  ] as const) {
    const listed = lines(text);
    if (listed.length > MAX_LISTED) errors[name] = t("form.errors.tooMany", { max: MAX_LISTED });
    else if (listed.some((l) => [...l].length > MAX_LISTED_CHARS || CONTROL.test(l)))
      errors[name] = t("form.errors.lineLong", { max: MAX_LISTED_CHARS });
  }
  const username = draft.botUsername.trim().replace(/^@+/, "");
  if (username !== "" && (username.length > MAX_BOT_USERNAME_CHARS || !/^[A-Za-z0-9_]+$/.test(username)))
    errors.botUsername = t("form.errors.botUsername", { max: MAX_BOT_USERNAME_CHARS });
  return errors;
}

/** The settings of `draft` for the gateway: those filled in. */
function settingsOf(draft: Draft, kind: ChatAppKind): Record<string, string> {
  const settings: Record<string, string> = {};
  for (const s of kind.settings) {
    const value = (draft.settings[s.name] ?? "").trim();
    if (value !== "") settings[s.name] = value;
  }
  return settings;
}

function same(a: string[], b: string[]): boolean {
  return a.length === b.length && a.every((x, i) => x === b[i]);
}

/**
 * What `draft` changes of `base`, the chat app as the form was opened with
 * it, sent with that revision: so a change made elsewhere since is refused,
 * not undone. `null` when nothing changes.
 */
function changeOf(draft: Draft, base: ChatAppView, kind: ChatAppKind): ChatAppChange | null {
  const change: ChatAppChange = {};
  if ((draft.agent || null) !== base.agent_id) change.agent_id = draft.agent || null;
  if (draft.dm !== base.dm_policy) change.dm_policy = draft.dm;
  if (!same(lines(draft.allowFrom), base.allow_from)) change.allow_from = lines(draft.allowFrom);
  if (draft.groups !== base.group_policy) change.group_policy = draft.groups;
  if (!same(lines(draft.allowGroups), base.allow_groups)) change.allow_groups = lines(draft.allowGroups);
  if (!same(lines(draft.admins), base.admins)) change.admins = lines(draft.admins);
  const username = draft.botUsername.trim().replace(/^@+/, "") || null;
  if (username !== base.bot_username) change.bot_username = username;
  const settings = settingsOf(draft, kind);
  const keys = new Set([...Object.keys(settings), ...Object.keys(base.settings)]);
  if ([...keys].some((k) => settings[k] !== base.settings[k])) change.settings = settings;
  if (Object.keys(change).length === 0) return null;
  if (base.revision !== null) change.revision = base.revision;
  return change;
}

/** Adding a chat app, or changing one: its secrets written, never read back. */
function AppForm({
  formId,
  kind,
  agents,
  adapter,
  app,
  onCancel,
  onSaved,
  onStale,
}: {
  formId: string;
  kind: ChatAppKind;
  agents: ChatAppAgent[];
  adapter: ChatAppAdapter | null;
  app?: ChatAppView;
  onCancel: () => void;
  /** Saved: what to say, and whether all of it was. */
  onSaved: (text: string, ok: boolean) => void;
  onStale: () => void;
}) {
  const t = useTranslations("chatApps");
  const uid = useId();
  const field = (name: string) => `${uid}-${name}`;
  // The chat app as the form was opened with it: `app` is asked for anew
  // while the form is open, and what changed elsewhere since is not this
  // form's to send.
  const [base, setBase] = useState<ChatAppView | undefined>(app);
  const [draft, setDraft] = useState<Draft>(() => draftOf(app, agents));
  const [touched, setTouched] = useState(false);
  const [saving, setSaving] = useState(false);
  const [outcome, setOutcome] = useState<Outcome | null>(null);
  const [replacing, setReplacing] = useState<Record<string, boolean>>({});
  // The chat app as it was when looking again was asked for: the form
  // takes the next one read, keeping the secrets typed in.
  const [stale, setStale] = useState<ChatAppView | null>(null);
  if (stale && app && app !== stale) {
    setStale(null);
    setBase(app);
    setDraft((was) => ({ ...draftOf(app, agents), secrets: was.secrets }));
    setTouched(false);
    setOutcome({ kind: "reloaded" });
  }
  const lookAgain = () => {
    if (app) setStale(app);
    onStale();
  };
  const form = useRef<HTMLFormElement>(null);
  const errors = check(draft, kind, base, t);
  const shown = touched ? errors : {};
  const set = <K extends keyof Draft>(key: K, value: Draft[K]) => {
    setDraft((was) => ({ ...was, [key]: value }));
    setOutcome(null);
  };

  useEffect(() => {
    form.current?.querySelector<HTMLElement>("input:not([type=hidden]), select, textarea")?.focus();
  }, []);

  const kindRuns = !adapter?.cannot_run;

  async function submit(e: React.FormEvent) {
    e.preventDefault();
    setTouched(true);
    if (Object.keys(errors).length > 0) {
      requestAnimationFrame(() => {
        // The first field marked, or the first choice of a group marked.
        const first = form.current?.querySelector<HTMLElement>("[aria-invalid=true]");
        (first?.matches("input, select, textarea") ? first : first?.querySelector<HTMLElement>("input"))?.focus();
      });
      return;
    }
    setSaving(true);
    setOutcome(null);
    const secrets = kind.secrets
      .map((f) => [f, (draft.secrets[f] ?? "").trim()] as const)
      .filter(([, v]) => v !== "");
    try {
      let channel = kind.kind;
      let accountId = draft.id;
      let changed = false;
      if (!base) {
        const made: NewChatApp = {
          channel,
          account_id: draft.id,
          agent_id: draft.agent || null,
          dm_policy: draft.dm,
          allow_from: lines(draft.allowFrom),
          group_policy: draft.groups,
          allow_groups: lines(draft.allowGroups),
          admins: lines(draft.admins),
          bot_username: draft.botUsername.trim().replace(/^@+/, "") || null,
          settings: settingsOf(draft, kind),
        };
        await api.chatApps.create(made);
        changed = true;
      } else {
        channel = base.channel;
        accountId = base.account_id;
        const change = changeOf(draft, base, kind);
        if (change) {
          await api.chatApps.update(channel, accountId, change);
          changed = true;
        }
      }
      for (const [name, value] of secrets) {
        try {
          await api.chatApps.setSecret(channel, accountId, name, value);
          changed = true;
        } catch (err) {
          const out = outcomeOf(err);
          const why =
            out.kind === "refused" ? (out.refusal ? refusalWords(out.refusal, kind.kind, t) : null) ?? out.why : out.kind === "failed" ? out.why : "";
          onSaved(t("form.secretNotSet", { field: fieldName(name, t), why }), false);
          return;
        }
      }
      if (!changed) {
        setOutcome({ kind: "saved", text: t("form.unchanged") });
        return;
      }
      onSaved(base ? t("form.saved") : kindRuns ? t("form.added") : t("form.addedNotRun"), true);
    } catch (err) {
      setOutcome(outcomeOf(err));
    } finally {
      setSaving(false);
    }
  }

  const describe = (name: string, hint: boolean) =>
    [hint ? `${field(name)}-hint` : null, shown[name] ? `${field(name)}-error` : null].filter(Boolean).join(" ") || undefined;
  const errorLine = (name: string) =>
    shown[name] ? (
      <p id={`${field(name)}-error`} className="m-0 text-xs" style={dangerText}>
        {shown[name]}
      </p>
    ) : null;
  const owners = new Set(agents.map((a) => a.owner));

  return (
    <form
      id={formId}
      ref={form}
      onSubmit={submit}
      noValidate
      className="card-elevated grid gap-4 px-4 py-4"
      aria-labelledby={`${formId}-title`}
    >
      <h3 id={`${formId}-title`} className="m-0 text-sm font-medium" style={labelColor}>
        {base ? t("form.editTitle", { name: base.account_id }) : t("form.addTitle", { kind: kind.kind })}
      </h3>

      {!base && (
        <div className="grid gap-1">
          <label htmlFor={field("id")} className="label" style={{ marginBottom: 0 }}>
            {t("form.id")}
          </label>
          <input
            id={field("id")}
            className="input font-mono"
            style={{ maxWidth: 320 }}
            value={draft.id}
            autoComplete="off"
            spellCheck={false}
            aria-invalid={shown.id ? true : undefined}
            aria-describedby={describe("id", true)}
            onChange={(e) => set("id", e.target.value)}
          />
          <p id={`${field("id")}-hint`} className="m-0 text-xs" style={muted}>
            {t("form.idHint", { max: MAX_ID_CHARS })}
          </p>
          {errorLine("id")}
        </div>
      )}

      {[...kind.settings.filter((s) => s.choices.length > 0), ...kind.settings.filter((s) => s.choices.length === 0)].map((setting) =>
        setting.choices.length > 0 ? (
          <fieldset key={setting.name} className="grid gap-1" aria-describedby={describe(setting.name, true)}>
            <legend className="label" style={{ marginBottom: 4 }}>
              {setting.name === "domain" ? t("form.domain") : setting.name}
            </legend>
            <div className="flex flex-wrap gap-x-5 gap-y-2 text-sm" role="radiogroup" aria-invalid={shown[setting.name] ? true : undefined}>
              {setting.choices.map((choice) => (
                <label key={choice} className="inline-flex items-center gap-2">
                  <input
                    type="radio"
                    name={field(setting.name)}
                    value={choice}
                    checked={draft.settings[setting.name] === choice}
                    onChange={() => set("settings", { ...draft.settings, [setting.name]: choice })}
                  />
                  {setting.name === "domain" ? t("form.domainChoice", { domain: choice }) : choice}
                </label>
              ))}
            </div>
            <p id={`${field(setting.name)}-hint`} className="m-0 text-xs" style={muted}>
              {setting.name === "domain"
                ? base && !base.settings.domain
                  ? t("form.domainUnsetHint")
                  : t("form.domainHint")
                : null}
            </p>
            {errorLine(setting.name)}
          </fieldset>
        ) : (
          <div key={setting.name} className="grid gap-1">
            <label htmlFor={field(setting.name)} className="label" style={{ marginBottom: 0 }}>
              {t("form.setting", { name: setting.name })}
            </label>
            <input
              id={field(setting.name)}
              className="input font-mono"
              style={{ maxWidth: 420 }}
              value={draft.settings[setting.name] ?? ""}
              autoComplete="off"
              spellCheck={false}
              aria-invalid={shown[setting.name] ? true : undefined}
              aria-describedby={describe(setting.name, true)}
              onChange={(e) => set("settings", { ...draft.settings, [setting.name]: e.target.value })}
            />
            <p id={`${field(setting.name)}-hint`} className="m-0 text-xs" style={muted}>
              {t("form.settingHint", { name: setting.name })}
            </p>
            {errorLine(setting.name)}
          </div>
        ),
      )}

      {kind.secrets.map((name) => {
        const key = `secret-${name}`;
        const isSet = base?.secrets[name] === "set";
        const open = !isSet || replacing[name];
        return (
          <div key={name} className="grid gap-1">
            {open ? (
              <label htmlFor={field(key)} className="label" style={{ marginBottom: 0 }}>
                {t("form.secret", { name })}
              </label>
            ) : (
              <span className="label" style={{ marginBottom: 0 }}>
                {t("form.secret", { name })}
              </span>
            )}
            {isSet && (
              <div className="flex flex-wrap items-center gap-2 text-sm">
                <span>{t("form.secretSet")}</span>
                <button
                  type="button"
                  className="btn-quiet"
                  aria-expanded={open}
                  onClick={() => {
                    setReplacing((was) => ({ ...was, [name]: !open }));
                    if (open) set("secrets", { ...draft.secrets, [name]: "" });
                  }}
                >
                  {open ? t("form.keep") : t("form.replace")}
                </button>
              </div>
            )}
            {open && (
              <input
                id={field(key)}
                type="password"
                className="input font-mono"
                style={{ maxWidth: 420 }}
                value={draft.secrets[name] ?? ""}
                autoComplete="new-password"
                spellCheck={false}
                aria-invalid={shown[key] ? true : undefined}
                aria-describedby={describe(key, true)}
                onChange={(e) => set("secrets", { ...draft.secrets, [name]: e.target.value })}
              />
            )}
            <p id={`${field(key)}-hint`} className="m-0 text-xs" style={muted}>
              {t("form.secretHint", { kind: kind.kind })} {t("form.writeOnly")}
            </p>
            {errorLine(key)}
          </div>
        );
      })}

      <div className="grid gap-1">
        <label htmlFor={field("agent")} className="label" style={{ marginBottom: 0 }}>
          {t("form.agent")}
        </label>
        <select
          id={field("agent")}
          className="input"
          style={{ maxWidth: 420 }}
          value={draft.agent}
          aria-describedby={`${field("agent")}-hint`}
          onChange={(e) => set("agent", e.target.value)}
        >
          <option value="">{t("form.agentNone")}</option>
          {base?.agent_id && !agentOf(agents, base.agent_id) && <option value={base.agent_id}>{t("app.agentGone")}</option>}
          {agents.map((a) => (
            <option key={a.id} value={a.id}>
              {owners.size > 1 && a.owner ? t("form.agentOf", { name: a.name, owner: a.owner }) : a.name}
            </option>
          ))}
        </select>
        <p id={`${field("agent")}-hint`} className="m-0 text-xs" style={muted}>
          {t("form.agentHint")}
        </p>
      </div>

      <fieldset className="grid gap-1">
        <legend className="label" style={{ marginBottom: 4 }}>
          {t("form.dm")}
        </legend>
        <div className="flex flex-wrap gap-x-5 gap-y-2 text-sm" role="radiogroup">
          {(["allowlist", "open"] as const).map((p) => (
            <label key={p} className="inline-flex items-center gap-2">
              <input type="radio" name={field("dm")} checked={draft.dm === p} onChange={() => set("dm", p)} />
              {p === "open" ? t("form.dmOpen", { kind: kind.kind }) : t("form.dmAllowlist")}
            </label>
          ))}
        </div>
        {draft.dm === "allowlist" && (
          <div className="mt-2 grid gap-1">
            <label htmlFor={field("allowFrom")} className="text-xs" style={muted}>
              {t("form.allowFrom")}
            </label>
            <textarea
              id={field("allowFrom")}
              className="input font-mono"
              rows={2}
              style={{ maxWidth: 420 }}
              value={draft.allowFrom}
              spellCheck={false}
              aria-invalid={shown.allowFrom ? true : undefined}
              aria-describedby={describe("allowFrom", true)}
              onChange={(e) => set("allowFrom", e.target.value)}
            />
            <p id={`${field("allowFrom")}-hint`} className="m-0 text-xs" style={muted}>
              {t("form.allowFromHint", { kind: kind.kind })}
            </p>
            {errorLine("allowFrom")}
          </div>
        )}
      </fieldset>

      <fieldset className="grid gap-1">
        <legend className="label" style={{ marginBottom: 4 }}>
          {t("form.groups")}
        </legend>
        <div className="flex flex-wrap gap-x-5 gap-y-2 text-sm" role="radiogroup">
          {(["off", "allowlist", "open"] as const).map((p) => (
            <label key={p} className="inline-flex items-center gap-2">
              <input type="radio" name={field("groups")} checked={draft.groups === p} onChange={() => set("groups", p)} />
              {t("form.groupsChoice", { policy: p })}
            </label>
          ))}
        </div>
        {draft.groups === "allowlist" && (
          <div className="mt-2 grid gap-1">
            <label htmlFor={field("allowGroups")} className="text-xs" style={muted}>
              {t("form.allowGroups")}
            </label>
            <textarea
              id={field("allowGroups")}
              className="input font-mono"
              rows={2}
              style={{ maxWidth: 420 }}
              value={draft.allowGroups}
              spellCheck={false}
              aria-invalid={shown.allowGroups ? true : undefined}
              aria-describedby={describe("allowGroups", true)}
              onChange={(e) => set("allowGroups", e.target.value)}
            />
            <p id={`${field("allowGroups")}-hint`} className="m-0 text-xs" style={muted}>
              {t("form.allowGroupsHint")}
            </p>
            {errorLine("allowGroups")}
          </div>
        )}
      </fieldset>

      <Fold head={<span className="text-xs font-medium">{t("form.more")}</span>} open={Boolean(shown.admins || shown.botUsername)}>
        <div className="mt-2 grid gap-4">
          <div className="grid gap-1">
            <label htmlFor={field("admins")} className="label" style={{ marginBottom: 0 }}>
              {t("form.admins")}
            </label>
            <textarea
              id={field("admins")}
              className="input font-mono"
              rows={2}
              style={{ maxWidth: 420 }}
              value={draft.admins}
              spellCheck={false}
              aria-invalid={shown.admins ? true : undefined}
              aria-describedby={describe("admins", true)}
              onChange={(e) => set("admins", e.target.value)}
            />
            <p id={`${field("admins")}-hint`} className="m-0 text-xs" style={muted}>
              {t("form.adminsHint")}
            </p>
            {errorLine("admins")}
          </div>
          <div className="grid gap-1">
            <label htmlFor={field("botUsername")} className="label" style={{ marginBottom: 0 }}>
              {t("form.botUsername")}
            </label>
            <input
              id={field("botUsername")}
              className="input font-mono"
              style={{ maxWidth: 320 }}
              value={draft.botUsername}
              autoComplete="off"
              spellCheck={false}
              aria-invalid={shown.botUsername ? true : undefined}
              aria-describedby={describe("botUsername", true)}
              onChange={(e) => set("botUsername", e.target.value)}
            />
            <p id={`${field("botUsername")}-hint`} className="m-0 text-xs" style={muted}>
              {t("form.botUsernameHint")}
            </p>
            {errorLine("botUsername")}
          </div>
        </div>
      </Fold>

      {touched && Object.keys(errors).length > 0 && (
        <p className="m-0 text-xs" style={dangerText} role="alert">
          {t("form.errors.fixAbove")}
        </p>
      )}
      {outcome && <OutcomeNotice outcome={outcome} kind={kind.kind} onStale={lookAgain} />}

      <div className="flex flex-wrap items-center gap-3">
        <button type="submit" className="btn-primary" disabled={saving}>
          {saving ? (base ? t("form.saving") : t("form.adding")) : base ? t("form.save") : t("form.add")}
        </button>
        <button type="button" className="btn-ghost" onClick={onCancel} disabled={saving}>
          {t("form.cancel")}
        </button>
      </div>
    </form>
  );
}
