"use client";

/** `/settings/audit` — the gateway's own audit log, its operators' (issue #512). */

import Link from "next/link";
import { useEffect, useState } from "react";
import { useTranslations } from "use-intl";
import { AuditLog } from "@/components/AuditLog";
import { api } from "@/lib/api";

const ACTION_PREFIXES = [
  "update.",
  "backup.",
  "login.",
  "user.",
  "team.",
  "llm.",
  "settings.",
  "secrets.",
  "skill_rules.",
  "shared_skill.",
  "dreaming.",
  "workspace.",
  "tasks.",
  "pack.",
];

export default function GatewayAuditPage() {
  const t = useTranslations("settings.audit");
  const [names, setNames] = useState<Record<string, string>>({});
  useEffect(() => {
    // Without accounts there is nobody to name: ids are shown.
    api.login.people().then(
      (people) => setNames(Object.fromEntries(people.map((p) => [p.id, p.display_name]))),
      () => {},
    );
  }, []);
  const muted = { color: "var(--color-body)" };
  return (
    <div className="mx-auto max-w-3xl px-6 py-8">
      <Link href="/settings#audit" className="mb-2 inline-block text-sm" style={muted}>
        {t("back")}
      </Link>
      <h1 className="display-h2 mb-2">{t("title")}</h1>
      <p className="mb-8 text-sm" style={muted}>
        {t("body")}
      </p>
      <AuditLog
        team={null}
        prefixes={ACTION_PREFIXES}
        denied={t("notOperator")}
        names={names}
        searchable
      />
    </div>
  );
}
