// The dashboard's English words for app/packs/page.tsx: the keys every language has.
const packs = {
  title: "packs",
  intro:
    "Capability packs give agents what Lanting does not build in, such as a browser. They are installed on the server with <code>lanting pack</code>, never from here. Here you see what is installed, change a pack's settings, and see which agents use each; a pack is enabled for an agent on that agent's settings page.",
  loading: "loading…",
  loadFailed: "Could not read the packs: {why}",
  notOperator: "Only the gateway's operator sees the packs.",
  retry: "try again",
  none: "No pack is installed on this gateway.",
  version: "version {version}",
  signature: {
    verified: "signature verified",
    verifiedDetail: "Its signature verifies with a key Lanting ships (<code>{key}</code>): it is the file that was released.",
    unsigned: "not verified",
    unsignedDetail:
      "Installed without a signature that verifies (<code>--unsigned-ok</code>): nothing shows who made it or that it is the file that was released. Whoever installed it vouched for it.",
  },
  newer: "{version} is out",
  newerBody:
    "{version} of this pack is out. IT updates it on the server; agents it is enabled for keep the skills of the version they were enabled at until it is disabled and enabled again for them.",
  facts: {
    from: "from",
    release: "the release <link>{tag}</link> of {repository}",
    file: "the file <code>{path}</code>, not a release of Amplimit's",
    installed: "installed",
    installedBy: "{when}, by {who}",
  },
  sandbox: {
    title: "in every agent's sandbox",
    body: "Whether the pack is enabled for an agent or not, read-only.",
    mount: "<code>{path}</code>",
    tmpfs: "<code>{path}</code>, up to {size, number} MB of memory",
    none: "Nothing.",
  },
  enabled: {
    title: "for an agent it is enabled for",
    memory: "memory at least {mb, number} MB",
    pids: "at least {count, number} processes",
    network: "needs network access: enabling the pack does not turn it on, the agent's owner does",
    skill: "the skill <code>{path}</code>",
    server: "the MCP server <code>{name}</code>",
    serverChats:
      "the MCP server <code>{name}</code>, which would like the owner's chats: only the agent's owner gives them, in the agent's MCP settings",
    none: "Nothing more.",
  },
  settings: {
    title: "settings",
    body: "For the whole gateway. Written to the file each setting names; the pack's tools read it on their next command.",
    fromFile: "set in <code>{file}</code>",
    fromDefault: "the default, {value}",
    range: "from {min, number} to {max, number}",
    min: "{min, number} or more",
    max: "at most {max, number}",
    on: "on",
    off: "off",
    notWhole: "A whole number.",
    outOfRange: "From {min, number} to {max, number}.",
    belowMin: "{min, number} or more.",
    aboveMax: "At most {max, number}.",
    badText: "One line, without a space at its start or end.",
    save: "save",
    saving: "saving…",
    unchanged: "Nothing changed yet.",
    saved: "Saved. The pack's tools read the new values on their next command.",
    notSaved: "Not saved.",
    conflict: "The gateway did not write them: {why}",
    conflictHint:
      "Either <code>lanting pack</code> is changing packs on the server right now, or the pack was updated since this page read it. Look at its settings again, then save.",
    lookAgain: "look again",
    problems: "A settings file could not be read: {why}",
  },
  agents: {
    title: "agents it is enabled for",
    none: "Not enabled for any agent yet. Enable it on an agent's settings page.",
    open: "{name}'s packs",
    enabledAt: "enabled at {version}, {when}",
    outdated: "older skills",
    outdatedBody:
      "Enabled at {version}: its skills are that version's until the pack is disabled and enabled again for the agent.",
    serverOff: "<code>{name}</code> does not run: {why}",
    network: {
      off: "No network access, so the pack's tools cannot reach the internet. Turn it on under <link>web access</link> in the agent's settings; the change applies once the agent restarts.",
      offOwner:
        "No network access, so the pack's tools cannot reach the internet. Its owner can turn it on in the agent's settings, under web access.",
      denied:
        "No network access, so the pack's tools cannot reach the internet. The owner has no role that allows it: change their role, or give them one that does, on the <link>teams page</link>.",
      allowlist: "Allowed domains only: each new domain waits for your answer in the chat.",
      allowlistOwner: "Allowed domains only: each new domain waits for the owner's answer in the chat.",
    },
  },
  server: {
    title: "on the server",
    body: "IT runs these on the gateway's host. The gateway sees what they did without a restart.",
    update: "update this pack to its newest release",
    reinstall: "install a newer file of it",
    remove: "remove it: its files and mounts; the system packages its installer added stay",
  },
  missing: {
    title: "no longer installed",
    body: "Still enabled for these agents: such a pack gives them no MCP servers any more, and its skills stay in their workspaces until it is disabled for each, on the agent's settings page.",
    pack: "the {name} pack",
  },
  install: {
    title: "installing, updating and removing",
    body: "A pack's installer runs as root on the server and may install system packages, and its files are in every agent's sandbox. So installing one is not a button here: it is for someone who can judge whether it is safe and whether it suits the company, such as IT, or an AI the company trusts with the server.",
    signed:
      "Amplimit's packs (browser, video, semantic) are installed by name, from their releases, and their signatures are checked. A file from anywhere else is installed only with <code>--unsigned-ok</code>, and is listed here as not verified.",
    commandsLabel: "commands for installing, updating and removing packs",
    official: "an Amplimit pack, its newest release",
    file: "a pack's file from elsewhere",
    list: "what is installed, and newer releases",
    updateAll: "every pack installed from a release, to its newest",
    remove: "remove a pack",
  },
} as const;

export default packs;
