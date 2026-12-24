// The dashboard's English words for components/AuditLog.tsx: the keys every language has.
const audit = {
  filter: "filter:",
  all: "(all)",
  address: "address:",
  addressPlaceholder: "IP address, or its first characters",
  addressHint: "An address, or the first characters of one as written: 1 finds 1.x, 10.x and 100.x.",
  sameAddress: "what came from this address",
  noEntries: "no entries.",
  someone: "{id}…",
  by: "by {user}",
  byAgent: "by {user} · agent {agent}…",
  details: "details",
  loading: "loading…",
  loadOlder: "load older",
} as const;

export default audit;
