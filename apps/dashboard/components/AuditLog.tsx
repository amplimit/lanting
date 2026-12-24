"use client";

/**
 * An audit log, newest first: a team's (`/team/audit?id=`) or the
 * gateway's own (`/settings/audit`).
 *
 * Pagination is `before=<rfc3339>&before_id=<id>` cursor-style — older
 * pages hang off the oldest visible row, those of its millisecond included. The action filter is a prefix; the gateway's
 * own log is also searched by the client address of sign-ins (issue #503).
 */

import { useEffect, useRef, useState } from "react";
import { useFormatter, useTranslations } from "use-intl";
import { ApiError, api, type AuditEntryView, type AuditListResponse } from "@/lib/api";
import { SkeletonList } from "@/components/SkeletonList";

const ALL = "(all)";

export function AuditLog({
  team,
  prefixes,
  denied,
  names = {},
  searchable = false,
}: {
  /** The team whose log it is; null for the gateway's own. */
  team: string | null;
  prefixes: readonly string[];
  /** What a refusal says. */
  denied: string;
  /** People's names by id; anyone else is shown by the start of their id. */
  names?: Record<string, string>;
  /** Searched by client address. */
  searchable?: boolean;
}) {
  const t = useTranslations("audit");
  const format = useFormatter();
  const [entries, setEntries] = useState<AuditEntryView[]>([]);
  // Where the next page begins; null after the last.
  const [next, setNext] = useState<Cursor | null>(null);
  // True while the first page for the current filter loads.
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  // The gateway refused: said in the dashboard's language as it is now.
  const [refused, setRefused] = useState(false);
  const [actionFilter, setActionFilter] = useState<string>(ALL);
  // The address searched for, and what is typed in the box.
  const [address, setAddress] = useState("");
  const [typed, setTyped] = useState("");

  // Bumped on every filter change, so an older page requested under the
  // previous filter is dropped when it arrives.
  const generation = useRef(0);

  async function loadMore() {
    if (!next || loading) return;
    const started = generation.current;
    setLoading(true);
    try {
      const res = await api.auditLog(team, {
        actionPrefix: prefixOrNone(actionFilter),
        ip: address,
        ...next,
      });
      if (started !== generation.current) return;
      setEntries((prev) => [...prev, ...res.entries]);
      setNext(cursorOf(res));
    } catch (e) {
      if (started === generation.current) setError(e instanceof Error ? e.message : String(e));
    } finally {
      if (started === generation.current) setLoading(false);
    }
  }

  useEffect(() => {
    let cancelled = false;
    api.auditLog(team, { actionPrefix: prefixOrNone(actionFilter), ip: address }).then(
      (res) => {
        if (cancelled) return;
        setEntries(res.entries);
        setNext(cursorOf(res));
        setError(null);
        setRefused(false);
        setLoading(false);
      },
      (e) => {
        if (cancelled) return;
        // Nothing found under another filter stays under this one's error.
        setEntries([]);
        setNext(null);
        if (e instanceof ApiError && e.status === 403) {
          setError(null);
          setRefused(true);
        } else {
          setError(e instanceof Error ? e.message : String(e));
        }
        setLoading(false);
      },
    );
    return () => {
      cancelled = true;
    };
  }, [team, actionFilter, address]);

  function search(ip: string) {
    const wanted = ip.trim();
    setTyped(wanted);
    if (wanted === address) return;
    generation.current += 1;
    setLoading(true);
    setAddress(wanted);
  }

  const who = (id: string) => names[id] ?? t("someone", { id: id.slice(0, 8) });

  const alert = (error || refused) && (
    <div
      className="card px-4 py-3 text-sm"
      style={{
        color: "var(--color-danger)",
        borderColor: "var(--color-danger-border)",
      }}
    >
      {error ?? denied}
    </div>
  );
  // Refused, there is nothing to filter or list.
  if (refused) return <div className="grid gap-4">{alert}</div>;

  return (
    <div className="grid gap-4">
      {alert}

      <div className="flex flex-wrap items-center gap-x-6 gap-y-2">
        <div className="flex items-center gap-2">
          <span className="text-xs uppercase tracking-wider" style={{ color: "var(--color-body)" }}>
            {t("filter")}
          </span>
          <select
            value={actionFilter}
            onChange={(e) => {
              generation.current += 1;
              setLoading(true);
              setActionFilter(e.target.value);
            }}
            className="bg-transparent text-sm"
            style={{ borderBottom: "1px solid var(--color-border-default)" }}
          >
            {[ALL, ...prefixes].map((p) => (
              <option key={p} value={p}>
                {p === ALL ? t("all") : p}
              </option>
            ))}
          </select>
        </div>
        {searchable && (
          <form
            role="search"
            className="flex items-center gap-2"
            onSubmit={(e) => {
              e.preventDefault();
              search(typed);
            }}
          >
            <label
              htmlFor="audit-address"
              className="text-xs uppercase tracking-wider"
              style={{ color: "var(--color-body)" }}
            >
              {t("address")}
            </label>
            <input
              id="audit-address"
              type="search"
              value={typed}
              onChange={(e) => {
                setTyped(e.target.value);
                // Cleared: everything again, without a press of Enter.
                if (e.target.value === "") search("");
              }}
              placeholder={t("addressPlaceholder")}
              title={t("addressHint")}
              spellCheck={false}
              autoComplete="off"
              className="bg-transparent font-mono text-sm"
              style={{ borderBottom: "1px solid var(--color-border-default)", width: "16rem", maxWidth: "100%" }}
            />
          </form>
        )}
      </div>

      {entries.length === 0 && loading ? (
        <SkeletonList />
      ) : entries.length === 0 && error ? null : entries.length === 0 ? (
        <p className="card px-4 py-6 text-sm" style={{ color: "var(--color-body)" }}>
          {t("noEntries")}
        </p>
      ) : (
        <ul className="grid gap-2">
          {entries.map((e) => (
            <li key={e.id} className="card px-4 py-3">
              <div className="flex items-center justify-between gap-3">
                <div>
                  <span className="font-mono text-sm" style={{ color: "var(--color-purple)" }}>
                    {e.action}
                  </span>
                  <span className="ml-3 text-xs" style={{ color: "var(--color-body)" }}>
                    {e.agent_id
                      ? t("byAgent", { user: who(e.user_id), agent: e.agent_id.slice(0, 8) })
                      : t("by", { user: who(e.user_id) })}
                  </span>
                  <Address ip={addressOf(e)} onSearch={searchable ? search : null} />
                </div>
                <span className="text-xs font-mono" style={{ color: "var(--color-body)" }}>
                  {format.dateTime(new Date(e.created_at), {
                    timeZone: "UTC",
                    year: "numeric",
                    month: "short",
                    day: "2-digit",
                    hour: "2-digit",
                    minute: "2-digit",
                    second: "2-digit",
                    hourCycle: "h23",
                  })}
                </span>
              </div>
              {Object.keys(e.details).length > 0 && (
                <details className="mt-2">
                  <summary className="cursor-pointer text-xs" style={{ color: "var(--color-body)" }}>
                    {t("details")}
                  </summary>
                  <pre
                    className="mt-1 overflow-x-auto text-xs leading-relaxed"
                    style={{
                      background: "var(--color-neutral-wash)",
                      padding: "8px",
                      borderRadius: "4px",
                    }}
                  >
                    {JSON.stringify(e.details, null, 2)}
                  </pre>
                </details>
              )}
            </li>
          ))}
        </ul>
      )}

      {next && (
        <button type="button" onClick={loadMore} disabled={loading} className="btn-ghost mx-auto">
          {loading ? t("loading") : t("loadOlder")}
        </button>
      )}
    </div>
  );
}

/** The client address a sign-in recorded, beside who signed in. */
function Address({ ip, onSearch }: { ip: string | null; onSearch: ((ip: string) => void) | null }) {
  const t = useTranslations("audit");
  if (ip === null) return null;
  return (
    <span className="ml-2 text-xs" style={{ color: "var(--color-body)" }}>
      {"· "}
      {onSearch ? (
        <button
          type="button"
          onClick={() => onSearch(ip)}
          title={t("sameAddress")}
          className="font-mono hover:underline"
        >
          {ip}
        </button>
      ) : (
        <span className="font-mono">{ip}</span>
      )}
    </span>
  );
}

type Cursor = { before: string; beforeId?: string };

function cursorOf(res: AuditListResponse): Cursor | null {
  if (res.next_before === null) return null;
  return { before: res.next_before, beforeId: res.next_before_id ?? undefined };
}

function addressOf(e: AuditEntryView): string | null {
  return typeof e.details.ip === "string" ? e.details.ip : null;
}

function prefixOrNone(p: string): string | undefined {
  return p === ALL ? undefined : p;
}
