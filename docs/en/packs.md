# Capability packs

**English** | [简体中文](../zh/packs.md)

Some agent workloads need capabilities Lanting doesn't build into core (browser, code interpreter, vendor CLI). Lanting provides generic primitives — bind mounts, tmpfs mounts, seccomp allowances — and external capability packs wire them together. Packs live in separate repositories. `sudo lanting pack install <name>` installs one (see [Installing a pack](#installing-a-pack)); `lanting update` lists packs but does not update them (see [Upgrading](install.md#upgrading)).

Shell commands get `LANTING_CHAT`, the id of the chat they run for, the same in every turn of that chat (unset in turns that have no chat, such as heartbeats and scheduled tasks): a pack's tool that keeps state between commands, such as the browser's session, can keep one per chat instead of the chats of an agent sharing one.

| Pack | Repository | Description |
|------|-----------|-------------|
| Browser | [lanting-pack-browser](https://github.com/amplimit/lanting-pack-browser) | Playwright CLI + Chromium for web browsing |
| Video | [lanting-pack-video](https://github.com/amplimit/lanting-pack-video) | The `/watch` skill (claude-video) + ffmpeg: frames, contact sheets and captions of a video, its sound for `transcribe`, clips |
| Semantic | [lanting-pack-semantic](https://github.com/amplimit/lanting-pack-semantic) | `search_files` and `search_chats`: the workspace's text files and the owner's past chats searched by meaning and by words, in any language (multilingual-e5-small, on the CPU; Lanting 0.4.0 or later) |

## Pack manifest

`lanting pack` reads it from the pack's archive ([#520](https://github.com/amplimit/lanting/issues/520)). A pack whose release has none yet is installed as its README says.

Each pack carries `pack.toml` at its top: what it needs, which Lanting applies without knowing the pack. A key Lanting does not know is refused, and so is `seccomp`: a pack never relaxes the syscall blocklist.

| Key | What |
|-----|------|
| `name` | Lowercase letters, digits and `-`, starting with a letter |
| `version`, `lanting` | The pack's version and the Lanting it needs at least, `major.minor.patch` |
| `description` | `{ en = "...", zh = "..." }`, `zh` optional |
| `installer`, `uninstaller` | Scripts in the pack, run as root to install (and update) and to remove; no process they start outlives them, so a service is a systemd unit they install ([how they run](#installing-a-pack)) |
| `skills` | Paths in the pack, each a `SKILL.md` or a directory holding one, placed in the workspace of an agent the pack is enabled for |
| `[limits]` | `memory_mb`, `pids_max`: the least an agent the pack is enabled for needs |
| `[[mounts]]` | `path` below `/opt/lanting` or `/usr/share/lanting`, read-only, seen by every agent as `[[extra_mounts]]` are |
| `[[tmpfs]]` | `path = "/dev/shm"`, `size_mb` up to 2048 and no more than `limits.memory_mb`, which its pages count against |
| `[[settings]]` | `name`, `file` (in one of the pack's mounts, `name=value` lines and not a shell file: see **Settings** in [Enabling a pack for an agent](#enabling-a-pack-for-an-agent)), `type` (`int`, `bool` or `string`), `default`, `min` and `max` for an `int`, `description` |
| `[mcp_servers.<name>]` | As in a policy's `mcp_servers`, with less allowed: a `binary` the pack installs in `/usr/share/lanting/mcp-servers`, never a remote `url`; `extra_paths_ro` only below `/usr/share/lanting` or in the pack's mounts, no `extra_paths_rw`; no `enabled = false`; in `env`, no `secret:` value (secrets are the agent owner's to give) and none of `LD_*`, `DYLD_*`, `LANTING_*`, `PATH`, `HOME`, `ENV`, `BASH_ENV`, `GCONV_PATH`, `GLIBC_TUNABLES`, `PYTHONPATH`, `PYTHONHOME`, `PYTHONSTARTUP`, `PYTHONUSERBASE`, `NODE_OPTIONS`, `NODE_PATH`, `PERL5LIB`, `PERL5OPT`, `PERLLIB`, `RUBYOPT`, `RUBYLIB` (in any case). `chats = true` grants nothing: the server runs with the owner's chats off, and only the agent's owner turns them on, with an entry of the server's name in the agent's own MCP settings (never a role) |

The browser pack's, for example:

```toml
name = "browser"
version = "0.1.0"
lanting = "0.4.0"
installer = "setup.sh"
uninstaller = "uninstall.sh"
skills = ["SKILL.md"]
description = { en = "Playwright CLI and Chromium, for pages web_fetch cannot read." }

[limits]
memory_mb = 1536
pids_max = 256

[[mounts]]
path = "/opt/lanting/node"

[[mounts]]
path = "/opt/lanting/playwright-cli"

[[tmpfs]]
path = "/dev/shm"
size_mb = 1024

[[settings]]
name = "max_browsers"
file = "/opt/lanting/playwright-cli/settings.conf"
type = "int"
default = 2
min = 0
max = 100
description = { en = "Browsers one agent may run at once; 0: no limit." }
```

`lanting pack install` keeps each pack it installs, unpacked, in `/var/lib/lanting/packs/<name>/` (skills are copied from there, and `lanting pack remove` runs the uninstaller from there), and a record of it in `/etc/lanting/packs/<name>.toml`: the manifest, where the pack came from, its SHA-256, whether its signature was verified, when and by whom it was installed, and which of its mounts it created, the only ones removing it may delete, and then only if no other installed pack has them too, or a mount within one or holding one.

## Installing a pack

`lanting pack` installs, updates, lists and removes packs, as root, on the gateway's host. It is a command, not a page of the dashboard, on purpose: a pack's installer runs as root and may install system packages, so whoever installs one can see first what it is and whether it suits the company (IT, or an AI that knows the system).

```bash
sudo lanting pack install browser            # amplimit's browser pack, its latest release
sudo lanting pack install video@0.2.0        # a release other than the latest
sudo lanting pack install ./my-pack.tar.gz   # a pack's archive from elsewhere
sudo lanting pack list
sudo lanting pack update                     # each pack installed from a release, to a newer release
sudo lanting pack remove video
```

- **By name**: `browser`, `video` or `semantic` (or `lanting-pack-<name>`), with `@VERSION` for a release other than the latest. The release's `lanting-pack-<name>-<version>.tar.gz` is downloaded from `amplimit/lanting-pack-<name>`, with its `.sha256`, which it must match, and its `.minisig`. Any other pack is installed from its file.
- **From a file**: the `.sha256` and `.minisig` beside it, when they are there, are checked the same way. They are read only as regular files (not through a link), of at most 64 KiB.
- **Signatures**: official releases are signed with minisign, and the public keys that verify them ship in `lanting`. Whether a pack's signature verifies, and whether one that does not may be installed, is decided before anything of it is unpacked or parsed. An official release must verify: once a release of Lanting ships its release key, a release that does not, or has no `.minisig`, is refused, `--unsigned-ok` or not. A pack's file that does not verify, or has no signature, is installed only with `--unsigned-ok`, and recorded as unsigned. A pack whose installed version verified is never replaced by one that does not, `--unsigned-ok` or not: remove it first to install that one. A signature made with one of those keys that does not verify the archive is refused in every case: the archive is not the one that was signed. No release key has been made yet, so until a release of Lanting ships one, an official release too is installed only with `--unsigned-ok`, and the message says that this ends once the key ships.
- **Checked**: the archive holds only directories and regular files, at paths within it, with `pack.toml` at its top or in its one top directory. The manifest is read as [above](#pack-manifest); it must be for this Lanting or an older one (`lanting`), and a release's must have the release's name and version. The installer, uninstaller and skills it names must be in the archive.
- **Agreed to**: then it says what the pack asks for: where it comes from, its SHA-256 and signature, the installer that runs as root, the mounts and tmpfs every agent's sandbox gets, and the limits, skills, settings and MCP servers of an agent it is enabled for, with the servers that would like the owner's chats. It is installed once you answer yes; `--yes` agrees without being asked, and is needed where nobody can be asked.
- **Installed**: its files are put in `/var/lib/lanting/packs/<name>/` in one rename (root's, mode 0755 or, for a file not executable in the archive, 0644), its installer runs from there as root, and its record is written to `/etc/lanting/packs/<name>.toml` (mode 0644), `installed_by` the user who ran `sudo` (`SUDO_USER`). `/var/lib/lanting` and `/var/lib/lanting/packs` are made (root's, 0755) if they are missing; if either is a link, not a directory, not root's, or writable by group or others, `lanting pack` refuses to go on. The mounts of the manifest that were not there before are the pack's own: the only ones removing it deletes.
- **The installer's run**: with no input, umask 0022, and an environment of its own: `PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin`, `HOME=/root`, `LANG=C`, and `http_proxy`, `https_proxy` and `no_proxy` (in either case) when `lanting pack` has them; nothing else of the environment it was run in, so a pack's own variables (such as the browser pack's `LANTING_PACK_SKIP_DEPS`) do not reach it. It runs in a cgroup of its own (`/sys/fs/cgroup/lanting-pack-<pid>-<start>-<n>`, by the pid and start time of the `lanting pack` that made it), which it joins before it begins, so every process it starts is in it, one that calls `setsid` or forks twice too. When the installer ends, whether it succeeded or failed, when it runs for more than 30 minutes, and when `lanting pack` gets SIGINT (Ctrl-C), SIGTERM or SIGHUP (a hangup) while it runs, every process in that cgroup is killed and waited for, and the cgroup removed: no process an installer starts outlives it. So an installer must not leave a daemon running (one it leaves is killed, with a warning); a pack that needs a service installs a systemd unit, which systemd starts and runs. Where cgroup v2 cannot be used, `lanting pack` says so in a warning and runs the installer in a process group of its own instead, which is killed the same way; a process that leaves that group (by `setsid`, or a double fork) is not. The uninstaller runs the same way.
- **Put back**: an installer that fails or is stopped (it ran too long, or `lanting pack` got one of those signals), a signal before the record is written, or a record that cannot be written, leaves the pack as it was, and `lanting pack` exits with an error that says what was undone: the directories made in the pack's mounts removed, its settings files as they were and, for an update, the files of the version before back in one exchange and its record the one before; for a first install, its files removed and no record. What else the installer changed, such as system packages, stays. Should putting it back fail too, the message says what is where and how to finish by hand. An uninstaller that fails or is stopped leaves the pack installed: its record and files as they were. A signal that arrives once the record is written (while the files of the version before are deleted, say) undoes nothing: `lanting pack` finishes, says the pack is installed and a signal arrived, and exits with an error; one that arrives once an uninstaller has run lets the removal finish, and says so the same way. `lanting pack update` stops after the pack it was on when a signal arrived, whether that pack was updated or put back.
- **Stopped some other way**: a `lanting pack` killed with SIGKILL, or a machine that stops, cannot put anything back. The next `lanting pack` that takes the lock sees to what it left, and says each. A cgroup of its scripts (one whose `lanting pack`, by pid and start time, is gone) that is empty is removed; one that still has processes in it is refused, naming them, as its installer may still be installing (apt, dpkg): wait for it to end, or kill it (`echo 1 | sudo tee /sys/fs/cgroup/<name>/cgroup.kill`), then run `lanting pack` again. It removes the directories it unpacked packs into (`/var/lib/lanting/packs/.stage-*`) and records not yet in place (`/etc/lanting/packs/.<name>.toml.part`); and it says which of `/var/lib/lanting/packs` holds a pack's files with no record (an install or removal stopped midway: install the pack again, or remove its files). A stage that holds the version of a pack its record names, while the pack's files are of another, is an update stopped before the version before was put back: `lanting pack` says so, with the commands that put it back, and refuses to go on until it is. A stage of a pack whose record cannot be read is kept too, as it may hold the only good version, and refused the same way until the record is seen to.
- **Updated**: `lanting pack update [name]` installs the newer release of each pack installed from a release, as installing does. A pack installed from a file is updated by `lanting pack install` of a newer file; the same or an older version is refused. The pack's files are exchanged with the old ones in one step, and the files its settings are in are kept as they were, whatever its installer writes.
- **Listed**: `lanting pack list` shows each pack's version, where it came from, its signature and whether a newer release is out. `lanting update` shows the same in its table.
- **Removed**: `lanting pack remove <name>` runs the uninstaller as root, then deletes the record, the mounts the pack installed (a link as a link, never what it points at) and its files. It is refused while another installed pack has one of those mounts too, or a mount within one: remove that one first. A mount of its own within another pack's mount, or holding one, is left where it is. The system packages its installer added stay: remove them yourself if nothing else needs them.

One `lanting pack` changes packs at a time: it holds a lock on `/var/lib/lanting/packs/.lanting-pack.flock`, and another waits up to two seconds for it, then is turned away. The gateway holds the same lock, shared, for the moment it takes to read a pack's record and skills when the pack is enabled for an agent; a `lanting pack` waits for it the same way.

## Installed packs

The gateway reads the records in `/etc/lanting/packs` when it starts and again whenever one is added, changed or removed: an installed pack applies to agents started after it was installed, with no gateway restart. An agent that is running keeps the mounts it started with until it is restarted. The gateway logs each pack it finds installed, updated or removed.

- A record is read only if it is a regular file owned by root that no one else may write, in a directory owned by root that no one else may write in, named for the pack it records (`browser.toml` for `browser`), and checks; any other is ignored, with a warning in the gateway's log.
- Every installed pack's `[[mounts]]` are in every agent's sandbox, beside `[[extra_mounts]]`, read-only, at the path the manifest gives. When an agent starts, each is resolved through any symbolic link on the way (the video pack's `/opt/lanting/ffmpeg` is one) and must still be a directory below `/opt/lanting` or `/usr/share/lanting`. Every directory the path, or a link's target, goes through from `/`, and the one it resolves to, must be owned by root and writable by no one else (not group- or world-writable): anyone else who could write in one could point the mount anywhere. A mount that resolves anywhere else or fails these checks is refused and one that does not exist is left out; the agent starts without it, and the gateway's log says why, once until it changes. Where `[[extra_mounts]]` names the same path, config.toml's entry is the one used.
- The checks are made when an agent starts; the sandbox binds the path a moment later and follows its links again. Someone who could change a link or a directory on the way in between could still point the mount elsewhere, but after these checks only root may write in any of them.
- A tmpfs mount that `[[tmpfs_mounts]]` in config.toml sets is used as set there, as config.toml wins for mounts: a pack that asks for more at the same path does not get it, and the gateway's log names the pack and both sizes. `size_mb = 0` in config.toml is the kernel's default (half of the host's memory), and config.toml's choice like any other size. A path config.toml does not set gets one mount of the largest size any installed pack asks for; packs cannot ask for 0.

`lanting doctor` lists the installed packs, with whether each was signed, and flags a record the gateway ignores and a mount that agents would start without: one that does not exist (install the pack again) apart from one refused (check where its link points and who owns the directories on the way).

## Enabling a pack for an agent

An installed pack's mounts are in every agent's sandbox; its skills, limits and MCP servers are an agent's only once the pack is enabled for it. Only the gateway's operator enables and disables packs, on the dashboard or with the [API](#api); enabling installs nothing. With `trust_header` on, nobody is the operator, so nobody does.

Enabling a pack for an agent:

- **Places its skills** in the agent's workspace, copied from `/var/lib/lanting/packs/<name>/` and owned by the agent as its own skills are: a pack of one skill in `skills/<pack>/`; a pack of several each in `skills/<pack>-<directory>/`, by the directory the skill is or its `SKILL.md` is in (`skills/<pack>/` for a `SKILL.md` at the top of the pack). A skill the manifest names as a `SKILL.md` is that file alone, not what is beside it. The pack's files are read as root, one name at a time, without following a link: a symbolic link anywhere in a skill, a device, FIFO or socket, a directory on the way someone but root may write in, or a skill without a `SKILL.md` that reads refuses the pack, and nothing is placed. Each file must be owned by root and writable by no one else, as each directory on the way must. The pack's record and its files are read while the lock of `lanting pack` is held, shared: a `lanting pack` installing, updating or removing packs is waited for up to two seconds, and enabling is refused (409) while it runs, so the skills placed are of the version the record names. A folder of `skills/` that has something in it already is left as it is, not overwritten, and the answer says so; disabling leaves it too. Nothing in the workspace is followed if it is a link. Should enabling fail once the skills are placed (the agent's config cannot be written, say), the folders it placed are deleted, not archived: nothing of them was the agent's.
- **Raises its limits** (`memory_mb`, `pids_max`) to the pack's least, in the agent's own policy, where the agent's are lower; no limit (0) stays no limit. Which are lower is worked out from the agent's config as it is when it is written, a limit its own policy does not set being its owner's, so a change made to it meanwhile (`PATCH /agents/{id}`, its MCP settings) stays: a limit raised further meanwhile is not lowered. Where the agent is held to its owner's role (everyone's agents with `trust_header`, and otherwise those of everyone but an operator), a least above what the role allows is refused, saying which role (the owner's role in the agent's team, or their roles, or the defaults of an owner in no team) and what it allows: raise the limits in the role first. Roles stay the ceiling. A `memory_mb` above `[agents] memory_total_mb`, which caps all agents together, is refused too.
- **Gives it the pack's MCP servers**, which are written nowhere, neither in the agent's own policy nor anywhere else: each time the agent's policy is resolved (when it starts, and for each check the gateway makes), the servers of the packs enabled for it are added, by the manifests installed then. A pack updated gives its new servers; a pack removed from the host gives none; a pack disabled gives none from then on; and a server the owner's policy stops giving is gone for the agent too, as nothing of the owner's is copied into the agent's own policy. A server the agent has already under the same name, its own or its owner's, is the one that runs. One of the agent's own MCP settings of the same name that does not run as the pack's does (the same binary, arguments, environment and paths, the owner's chats aside) is refused (rename or remove it first), and so is a server of the same name of another pack enabled for the agent that does not. Each of the pack's servers runs with the owner's chats off, whatever the manifest says: only the agent's owner turns them on, with an entry of the server's name in the agent's MCP settings, which then runs as written there; enabling never writes one. The pack's servers run only with MCP on, so enabling turns it on in the agent's own policy (`can_use_mcp`) when it is off, and only then, and the answer says so. Where the agent is held to its owner's role, a pack's server runs only if the role lists one of its name, on, that runs as the pack's does, the owner's chats aside, as with the agent's own servers (see [MCP servers](mcp.md)): a role with MCP off, or one that does not list one of the pack's servers so, is refused, saying which role and which servers, so turn MCP on, or list the servers, in the role first; a server the role stops listing so later stops running for the agent.
- **Restarts the agent** if it runs; one that is stopped gets all of it when it starts.
- **Is recorded** in the agent's config (`packs`): the pack's version, when and by whom, whether it turned MCP on, and the folders of `skills/` it placed, which disabling takes out. Only enabling and disabling write it: `PATCH /agents/{id}` refuses to. It is audited as `pack.enabled`, with what was done.

Disabling takes the folders of `skills/` that enabling placed out of `skills/` (to `.archive/`, as a skill removed on the dashboard is), takes the pack out of the agent's config, so its MCP servers are the agent's no more, leaves the agent's own policy as it is, the limits and `can_use_mcp` included (the answer says when MCP, which enabling turned on, stays on; the agent's owner turns it off in the agent's MCP settings), restarts the agent if it runs, and is audited as `pack.disabled`.

A pack removed from the host while it is enabled for agents is listed as missing, and gives them no MCP servers; its skills stay in their workspaces until it is disabled, which needs nothing of the pack.

**Settings.** A pack's `[[settings]]` are the whole gateway's, edited on the packs page: only those the manifest declares, each with a value of its type, within `min` and `max` for an `int`; a `string` is one line of printable text, without a line break, NUL or other control character, or a space at its start or end. A settings file is one `name=value` per line, the name and the value trimmed. It is not a shell file: a pack's tools read it line by line and must never `source` it, as a value is taken as it is, quotes and `$` included. Blank lines and lines starting with `#` are kept as they are, and so is a line such as `export name=value`, which sets nothing; a byte order mark at the start is no part of the first name. The lines that set the settings given are changed, each of them where a name is set twice, and every other line is kept as it was; a setting no line sets is added at the end, ending as the file's first line does (`\r\n` or `\n`). The file is written as a new file beside it, with the old file's owner, group and permission bits (root's, mode 0644, for a file made now), renamed over it, and the rename written to disk, opening each directory on the way, and the file, without following a link. The pack's tools read it on their next command. Audited as `pack.settings.changed`, with the names of the settings set, never their values.

### API

Each is the operator's alone; anyone else gets 403.

| Request | What |
|---------|------|
| `GET /settings/packs` | `packs`: each installed pack's `name`, `version`, `description` (`en`, `zh`), `source`, `signature`, `installed_at`, `installed_by`, `limits`, `skills`, `mounts`, `mcp_servers` (with `chats` for one that would like the owner's chats), `settings` (as the manifest declares them, with `value`, what the pack's tools take, and `set` when its file gives one it may hold), `settings_problems` (a settings file that cannot be read), and `agents`, those it is enabled for (with the `version` it was enabled at, and `outdated` when that is not the installed one). `missing`: packs enabled for agents that are no longer installed, with those agents. Whether a newer release is out is not shown yet: `lanting pack list` says, on the host. |
| `PUT /settings/packs/{name}/settings` | A JSON object of settings and their values, such as `{"max_browsers": 3}`; the others are left as they are. Answers the pack as `GET` shows it. A setting the manifest does not declare, or a value it may not hold, is 400; a file that cannot be written, 409. |
| `PUT /agents/{id}/packs/{name}` | Enable. Answers what was done: `skills` placed, `kept_skills`, `limits` raised (`limit`, `from`, `to`), `mcp_servers` (the pack's servers that run for the agent), `kept_mcp_servers` (those the agent's own MCP settings define as the pack does, which run as written there), `mcp_turned_on` (MCP was off for the agent and is on), `chats_off` (the pack's servers that would like the owner's chats, which they do not have), `mcp_servers_off` (the pack's servers that do not run, with why), and `restart` (`restarted`, and `error` if it could not be). `changed` is `false` when the pack was enabled already, and nothing is done; 404 when it is not installed. A least above the role's limits or `memory_total_mb`, or a role with MCP off or that does not list one of the pack's servers as the pack has it, is 403; skills that cannot be placed, a `lanting pack` changing packs, or an MCP server of the same name that is not the pack's (of the agent's own, or of another pack enabled for it), 409. |
| `DELETE /agents/{id}/packs/{name}` | Disable. Answers the `skills` taken out, `skills_gone` (those already gone), `mcp_left_on` (MCP, which enabling turned on, is left on) and `restart`. 404 when the pack is not enabled for the agent. |
