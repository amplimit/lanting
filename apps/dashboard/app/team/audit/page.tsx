"use client";

/** `/team/audit?id=` — admin-only audit log viewer. */

import { useTranslations } from "use-intl";
import { useSearchParams } from "next/navigation";
import { AuditLog } from "@/components/AuditLog";

const ACTION_PREFIXES = [
  "agent.",
  "credential.",
  "team.",
  "member.",
  "role.",
  "memory.",
  "skill.",
  "team_credential.",
];

export default function TeamAuditPage() {
  const t = useTranslations("team.audit");
  const id = useSearchParams().get("id") ?? "";
  return <AuditLog key={id} team={id} prefixes={ACTION_PREFIXES} denied={t("notAdmin")} />;
}
