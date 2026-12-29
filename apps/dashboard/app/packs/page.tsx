"use client";

/**
 * `/packs` — the capability packs installed on the gateway's host (issue
 * #520), the operator's: what each is, where it came from and whether its
 * signature verified, what it puts in every agent's sandbox and gives an
 * agent it is enabled for, its settings, and the agents using it. Packs are
 * installed, updated and removed on the server with `lanting pack`: the
 * page gives the commands, and never runs them.
 */

import Link from "next/link";
import { useCallback, useEffect, useId, useState } from "react";
import { useFormatter, useTranslations } from "use-intl";
import { Contents } from "@/components/Contents";
import { Commands, Fold } from "@/components/Widgets";
import {
  ApiError,
  api,
  type PackAgent,
  type PackSetting,
  type PackSettingValue,
  type PackText,
  type PackView,
  type PacksView,
} from "@/lib/api";
import { useLanguage } from "@/lib/i18n";

type Words = ReturnType<typeof useTranslations<"packs">>;

const muted = { color: "var(--color-body)" };
const code = (chunks: React.ReactNode) => <code className="font-mono">{chunks}</code>;

/** A pack's text in the dashboard's language, where the pack has it. */
function useText(): (text: PackText) => string {
  const { language } = useLanguage();
  return (text) => (language === "zh" && text.zh ? text.zh : text.en);
}

export default function PacksPage() {
  const t = useTranslations("packs");
  const [view, setView] = useState<PacksView | null>(null);
  const [error, setError] = useState<{ status: number; message: string } | null>(null);
  // Whose settings the reader may open: their own agents'.
  const [me, setMe] = useState<string | null>(null);
  useEffect(() => {
    api.me().then(
      (m) => setMe(m.id),
      () => {},
    );
  }, []);
  const load = useCallback(() => {
    api.packs.list().then(
      (v) => {
        setView(v);
        setError(null);
      },
      (e: unknown) =>
        setError({
          status: e instanceof ApiError ? e.status : 0,
          message: e instanceof Error ? e.message : String(e),
        }),
    );
  }, []);
  useEffect(load, [load]);

  const replace = (pack: PackView) =>
    setView((was) => was && { ...was, packs: was.packs.map((p) => (p.name === pack.name ? pack : p)) });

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
              <button type="button" className="btn-quiet ml-3" onClick={load}>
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
            {view.packs.length === 0 && (
              <p className="card mb-6 px-4 py-4 text-sm" style={muted}>
                {t("none")}
              </p>
            )}
            {view.packs.map((pack) => (
              <Pack key={pack.name} pack={pack} me={me} onSaved={replace} onStale={load} />
            ))}
            {view.missing.length > 0 && <Missing missing={view.missing} />}
            <Installing />
          </>
        )}
      </div>
    </div>
  );
}

/** One installed pack. */
function Pack({
  pack,
  me,
  onSaved,
  onStale,
}: {
  pack: PackView;
  me: string | null;
  onSaved: (pack: PackView) => void;
  onStale: () => void;
}) {
  const t = useTranslations("packs");
  const format = useFormatter();
  const text = useText();
  const id = `pack-${pack.name}`;
  const verified = pack.signature.kind === "verified";
  const release = pack.source.kind === "release" ? pack.source : null;
  const when = (iso: string) => format.dateTime(new Date(iso), { dateStyle: "medium", timeStyle: "short" });
  const needs = [
    pack.limits.memory_mb !== undefined && t("enabled.memory", { mb: pack.limits.memory_mb }),
    pack.limits.pids_max !== undefined && t("enabled.pids", { count: pack.limits.pids_max }),
  ].filter((n): n is string => Boolean(n));
  const updateLines = [
    release ? `sudo lanting pack update ${pack.name}  # ${t("server.update")}` : `sudo lanting pack install ./${pack.name}.tar.gz  # ${t("server.reinstall")}`,
    `sudo lanting pack remove ${pack.name}  # ${t("server.remove")}`,
  ];
  return (
    <section id={id} className="card mb-6 px-4 py-4" aria-labelledby={`${id}-title`}>
      <div className="mb-2 flex flex-wrap items-center gap-x-3 gap-y-1">
        <h2 id={`${id}-title`} className="display-h3 font-mono">
          {pack.name}
        </h2>
        <span className="font-mono text-sm tabular" style={muted}>
          {t("version", { version: pack.version })}
        </span>
        <span className={`pill ${verified ? "pill-running" : "pill-attention"}`}>
          {verified ? t("signature.verified") : t("signature.unsigned")}
        </span>
        {pack.newer && <span className="pill pill-newer">{t("newer", { version: pack.newer })}</span>}
      </div>
      <p className="mb-4 text-sm">{text(pack.description)}</p>

      {pack.newer && (
        <div className="notice notice-attention mb-4">
          <p className="m-0">{t("newerBody", { version: pack.newer })}</p>
          <Commands lines={[`sudo lanting pack update ${pack.name}`]} />
        </div>
      )}

      <dl className="mb-4 grid grid-cols-[auto_minmax(0,1fr)] gap-x-4 gap-y-1.5 text-sm">
        <dt style={muted}>{t("facts.from")}</dt>
        <dd className="m-0 wrap-anywhere">
          {release
            ? t.rich("facts.release", {
                tag: release.tag,
                repository: release.repository,
                link: (chunks) => (
                  <a
                    className="underline"
                    href={`https://github.com/${release.repository}/releases/tag/${encodeURIComponent(release.tag)}`}
                    target="_blank"
                    rel="noreferrer"
                  >
                    {chunks}
                  </a>
                ),
              })
            : pack.source.kind === "file" && t.rich("facts.file", { path: pack.source.path, code })}
        </dd>
        <dt style={muted}>{t("facts.installed")}</dt>
        <dd className="m-0">{t("facts.installedBy", { when: when(pack.installed_at), who: pack.installed_by })}</dd>
      </dl>
      <p className="mb-4 text-xs wrap-anywhere" style={verified ? muted : { color: "var(--color-attention-text)" }}>
        {pack.signature.kind === "verified"
          ? t.rich("signature.verifiedDetail", { key: pack.signature.key_id, code })
          : t.rich("signature.unsignedDetail", { code })}
      </p>

      <div className="mb-4 grid gap-4 sm:grid-cols-2">
        <div>
          <h3 className="mb-1 text-sm font-medium" style={{ color: "var(--color-label)" }}>
            {t("sandbox.title")}
          </h3>
          <p className="mb-1 text-xs" style={muted}>
            {t("sandbox.body")}
          </p>
          {pack.mounts.length + (pack.tmpfs?.length ?? 0) === 0 ? (
            <p className="text-sm">{t("sandbox.none")}</p>
          ) : (
            <ul className="question-list text-sm">
              {pack.mounts.map((path) => (
                <li key={path}>{t.rich("sandbox.mount", { path, code })}</li>
              ))}
              {(pack.tmpfs ?? []).map((m) => (
                <li key={m.path}>{t.rich("sandbox.tmpfs", { path: m.path, size: m.size_mb, code })}</li>
              ))}
            </ul>
          )}
        </div>
        <div>
          <h3 className="mb-1 text-sm font-medium" style={{ color: "var(--color-label)" }}>
            {t("enabled.title")}
          </h3>
          {needs.length + pack.skills.length + pack.mcp_servers.length === 0 && !pack.network ? (
            <p className="text-sm">{t("enabled.none")}</p>
          ) : (
            <ul className="question-list text-sm">
              {needs.map((n) => (
                <li key={n}>{n}</li>
              ))}
              {pack.network && <li>{t("enabled.network")}</li>}
              {pack.skills.map((path) => (
                <li key={path}>{t.rich("enabled.skill", { path, code })}</li>
              ))}
              {pack.mcp_servers.map((s) => (
                <li key={s.name}>
                  {s.chats
                    ? t.rich("enabled.serverChats", { name: s.name, code })
                    : t.rich("enabled.server", { name: s.name, code })}
                </li>
              ))}
            </ul>
          )}
        </div>
      </div>

      {pack.settings_problems.map((why) => (
        <p key={why} className="notice notice-danger mb-3 text-sm" role="alert">
          {t("settings.problems", { why })}
        </p>
      ))}
      {pack.settings.length > 0 && <Settings pack={pack} onSaved={onSaved} onStale={onStale} />}

      <Agents pack={pack} me={me} when={when} />

      <div className="mt-4">
        <Fold head={<span className="text-xs font-medium">{t("server.title")}</span>}>
          <p className="mb-1 mt-2 text-xs" style={muted}>
            {t("server.body")}
          </p>
          <Commands lines={updateLines} all={false} />
        </Fold>
      </div>
    </section>
  );
}

/** The agents a pack is enabled for. */
function Agents({ pack, me, when }: { pack: PackView; me: string | null; when: (iso: string) => string }) {
  const t = useTranslations("packs");
  return (
    <div className="mt-4">
      <h3 className="mb-1 text-sm font-medium" style={{ color: "var(--color-label)" }}>
        {t("agents.title")}
      </h3>
      {pack.agents.length === 0 ? (
        <p className="text-sm" style={muted}>
          {t("agents.none")}
        </p>
      ) : (
        <AgentList agents={pack.agents} me={me} when={when} />
      )}
    </div>
  );
}

/** What an agent's network access means for a pack whose tools need it. */
function NetworkNote({ agent, mine }: { agent: PackAgent; mine: boolean }) {
  const t = useTranslations("packs");
  const network = agent.network;
  if (!network || network.access === "all") return null;
  if (network.access === "allowlist") {
    return (
      <p className="m-0 text-xs" style={muted}>
        {mine ? t("agents.network.allowlist") : t("agents.network.allowlistOwner")}
      </p>
    );
  }
  const to = (href: string) =>
    function linked(chunks: React.ReactNode) {
      return (
        <Link href={href} className="underline">
          {chunks}
        </Link>
      );
    };
  return (
    <p className="m-0 text-xs" style={{ color: "var(--color-attention-text)" }}>
      {!network.permitted
        ? t.rich("agents.network.denied", { link: to("/teams") })
        : mine
          ? t.rich("agents.network.off", { link: to(`/agent/settings?id=${agent.id}#web-access`) })
          : t("agents.network.offOwner")}
    </p>
  );
}

function AgentList({
  agents,
  me,
  when,
}: {
  agents: PackAgent[];
  me?: string | null;
  when?: (iso: string) => string;
}) {
  const t = useTranslations("packs");
  return (
    <ul className="grid text-sm">
      {agents.map((a) => (
        <li key={a.id} className="grid gap-0.5 py-2" style={{ borderTop: "1px solid var(--color-border-default)" }}>
          <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
            <Link
              href={`/agent/settings?id=${a.id}#packs`}
              className="font-medium underline"
              aria-label={t("agents.open", { name: a.name })}
            >
              {a.name}
            </Link>
            {when && (
              <span className="text-xs" style={muted}>
                {t("agents.enabledAt", { version: a.version, when: when(a.enabled_at) })}
              </span>
            )}
            {a.outdated && <span className="pill pill-attention">{t("agents.outdated")}</span>}
          </div>
          {a.outdated && (
            <p className="m-0 text-xs" style={muted}>
              {t("agents.outdatedBody", { version: a.version })}
            </p>
          )}
          <NetworkNote agent={a} mine={a.owner_id === me} />
          {Object.entries(a.mcp_servers_off).map(([name, why]) => (
            <p key={name} className="m-0 text-xs wrap-anywhere" style={{ color: "var(--color-danger)" }}>
              {t.rich("agents.serverOff", { name, why, code })}
            </p>
          ))}
        </li>
      ))}
    </ul>
  );
}

/** What a setting's field holds while it is edited. */
type Draft = Record<string, string | boolean>;

function draftOf(settings: PackSetting[]): Draft {
  return Object.fromEntries(
    settings.map((s) => [s.name, s.type === "bool" ? s.value === true : String(s.value)]),
  );
}

/** The value of `draft` for `setting`, or why it cannot be one. */
function parse(setting: PackSetting, draft: string | boolean, t: Words): { value: PackSettingValue } | { error: string } {
  if (setting.type === "bool") return { value: draft === true };
  const raw = String(draft);
  if (setting.type === "int") {
    const text = raw.trim();
    if (!/^-?\d+$/.test(text)) return { error: t("settings.notWhole") };
    const n = Number(text);
    if (!Number.isSafeInteger(n)) return { error: t("settings.notWhole") };
    const { min, max } = setting;
    if ((min !== undefined && n < min) || (max !== undefined && n > max)) {
      if (min !== undefined && max !== undefined) return { error: t("settings.outOfRange", { min, max }) };
      if (min !== undefined) return { error: t("settings.belowMin", { min }) };
      return { error: t("settings.aboveMax", { max: max ?? n }) };
    }
    return { value: n };
  }
  // One line of printable text, without a space at either end.
  if (raw !== raw.trim() || /[\u0000-\u001f\u007f]/.test(raw)) return { error: t("settings.badText") };
  return { value: raw };
}

/** A pack's settings, edited for the whole gateway. */
function Settings({
  pack,
  onSaved,
  onStale,
}: {
  pack: PackView;
  onSaved: (pack: PackView) => void;
  onStale: () => void;
}) {
  const t = useTranslations("packs");
  const formId = useId();
  const [draft, setDraft] = useState<Draft>(() => draftOf(pack.settings));
  const [touched, setTouched] = useState(false);
  const [saving, setSaving] = useState(false);
  const [result, setResult] = useState<
    { kind: "saved" } | { kind: "conflict"; why: string } | { kind: "error"; why: string } | null
  >(null);
  // A pack read again (saved, updated on the host) starts from what it holds.
  const [seen, setSeen] = useState(pack);
  if (seen !== pack) {
    setSeen(pack);
    setDraft(draftOf(pack.settings));
    setTouched(false);
  }
  const parsed = pack.settings.map((s) => ({ setting: s, parsed: parse(s, draft[s.name] ?? "", t) }));
  const changed = parsed.filter(
    (p): p is { setting: PackSetting; parsed: { value: PackSettingValue } } =>
      "value" in p.parsed && p.parsed.value !== p.setting.value,
  );
  const invalid = parsed.some((p) => "error" in p.parsed);

  async function save(e: React.FormEvent) {
    e.preventDefault();
    setTouched(true);
    if (invalid || changed.length === 0) return;
    setSaving(true);
    setResult(null);
    try {
      const values = Object.fromEntries(changed.map((c) => [c.setting.name, c.parsed.value]));
      onSaved(await api.packs.setSettings(pack.name, values));
      setResult({ kind: "saved" });
    } catch (err) {
      const why = err instanceof Error ? err.message : String(err);
      setResult(err instanceof ApiError && err.status === 409 ? { kind: "conflict", why } : { kind: "error", why });
    } finally {
      setSaving(false);
    }
  }

  return (
    <form id={formId} onSubmit={save} noValidate className="mt-4">
      <h3 className="mb-1 text-sm font-medium" style={{ color: "var(--color-label)" }}>
        {t("settings.title")}
      </h3>
      <p className="mb-3 text-xs" style={muted}>
        {t("settings.body")}
      </p>
      <div className="grid gap-4">
        {parsed.map(({ setting, parsed: p }) => (
          <SettingField
            key={setting.name}
            id={`${formId}-${setting.name}`}
            setting={setting}
            value={draft[setting.name] ?? ""}
            error={touched && "error" in p ? p.error : null}
            onChange={(v) => {
              setDraft((was) => ({ ...was, [setting.name]: v }));
              setResult(null);
            }}
          />
        ))}
      </div>
      <div className="mt-4 flex flex-wrap items-center gap-3">
        <button type="submit" className="btn-primary" disabled={saving || (changed.length === 0 && !invalid)}>
          {saving ? t("settings.saving") : t("settings.save")}
        </button>
        <span className="text-xs" role="status" style={result?.kind === "saved" ? { color: "var(--color-success-text)" } : muted}>
          {result?.kind === "saved" ? t("settings.saved") : changed.length === 0 && !invalid && !result ? t("settings.unchanged") : ""}
        </span>
      </div>
      {result?.kind === "conflict" && (
        <div className="notice notice-attention mt-3" role="alert">
          <p className="m-0 font-medium">{t("settings.notSaved")}</p>
          <p className="m-0 mt-1 wrap-anywhere">{t("settings.conflict", { why: result.why })}</p>
          <p className="m-0 mt-1 text-xs">{t.rich("settings.conflictHint", { code })}</p>
          <button type="button" className="btn-ghost mt-2" onClick={onStale}>
            {t("settings.lookAgain")}
          </button>
        </div>
      )}
      {result?.kind === "error" && (
        <p className="notice notice-danger mt-3 wrap-anywhere" role="alert">
          {t("settings.notSaved")} {result.why}
        </p>
      )}
    </form>
  );
}

function SettingField({
  id,
  setting,
  value,
  error,
  onChange,
}: {
  id: string;
  setting: PackSetting;
  value: string | boolean;
  error: string | null;
  onChange: (value: string | boolean) => void;
}) {
  const t = useTranslations("packs");
  const text = useText();
  const hintId = `${id}-hint`;
  const errorId = `${id}-error`;
  const shown = (v: PackSettingValue) =>
    typeof v === "boolean" ? (v ? t("settings.on") : t("settings.off")) : String(v);
  const range =
    setting.type !== "int"
      ? null
      : setting.min !== undefined && setting.max !== undefined
        ? t("settings.range", { min: setting.min, max: setting.max })
        : setting.min !== undefined
          ? t("settings.min", { min: setting.min })
          : setting.max !== undefined
            ? t("settings.max", { max: setting.max })
            : null;
  const where = setting.set
    ? t.rich("settings.fromFile", { file: setting.file, code })
    : t("settings.fromDefault", { value: shown(setting.default) });
  const described = [hintId, error ? errorId : null].filter(Boolean).join(" ");
  return (
    <div className="grid gap-1">
      {setting.type === "bool" ? (
        <label className="inline-flex items-center gap-2 text-sm">
          <input
            id={id}
            type="checkbox"
            checked={value === true}
            aria-describedby={described}
            onChange={(e) => onChange(e.target.checked)}
          />
          <span className="font-mono">{setting.name}</span>
        </label>
      ) : (
        <>
          <label htmlFor={id} className="label font-mono" style={{ marginBottom: 0 }}>
            {setting.name}
          </label>
          <input
            id={id}
            type={setting.type === "int" ? "number" : "text"}
            inputMode={setting.type === "int" ? "numeric" : undefined}
            step={setting.type === "int" ? 1 : undefined}
            min={setting.min}
            max={setting.max}
            value={String(value)}
            aria-invalid={error ? true : undefined}
            aria-describedby={described}
            onChange={(e) => onChange(e.target.value)}
            className="input font-mono"
            style={{ maxWidth: setting.type === "int" ? 160 : 420 }}
          />
        </>
      )}
      <p id={hintId} className="m-0 text-xs wrap-anywhere" style={muted}>
        {text(setting.description)}
        {range && ` · ${range}`}
        {" · "}
        {where}
      </p>
      {error && (
        <p id={errorId} className="m-0 text-xs" style={{ color: "var(--color-danger)" }}>
          {error}
        </p>
      )}
    </div>
  );
}

/** Packs enabled for agents that are no longer installed. */
function Missing({ missing }: { missing: PacksView["missing"] }) {
  const t = useTranslations("packs");
  return (
    <section id="missing" className="card mb-6 px-4 py-4" aria-labelledby="missing-title">
      <h2 id="missing-title" className="display-h3 mb-2">
        {t("missing.title")}
      </h2>
      <p className="mb-3 text-sm" style={muted}>
        {t("missing.body")}
      </p>
      {missing.map((m) => (
        <div key={m.name} className="mt-3">
          <h3 className="mb-1 font-mono text-sm font-medium" style={{ color: "var(--color-label)" }}>
            {t("missing.pack", { name: m.name })}
          </h3>
          <AgentList agents={m.agents} />
        </div>
      ))}
    </section>
  );
}

/** How packs are installed, updated and removed: on the server, by IT. */
function Installing() {
  const t = useTranslations("packs");
  const lines = [
    `sudo lanting pack install browser  # ${t("install.official")}`,
    `sudo lanting pack install ./my-pack.tar.gz  # ${t("install.file")}`,
    `sudo lanting pack list  # ${t("install.list")}`,
    `sudo lanting pack update  # ${t("install.updateAll")}`,
    `sudo lanting pack remove video  # ${t("install.remove")}`,
  ];
  return (
    <section id="installing" className="card mb-6 px-4 py-4" aria-labelledby="installing-title">
      <h2 id="installing-title" className="display-h3 mb-2">
        {t("install.title")}
      </h2>
      <p className="mb-2 text-sm" style={muted}>
        {t("install.body")}
      </p>
      <p className="mb-2 text-sm" style={muted}>
        {t.rich("install.signed", { code })}
      </p>
      <Commands lines={lines} label={t("install.commandsLabel")} all={false} />
    </section>
  );
}
