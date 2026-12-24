# Capability packs

**English** | [简体中文](../zh/packs.md)

Some agent workloads need capabilities Lanting doesn't build into core (browser, code interpreter, vendor CLI). Lanting provides generic primitives — bind mounts, tmpfs mounts, seccomp allowances — and external capability packs wire them together. Packs live in separate repositories and install under `/opt/lanting/<pack>/`. `lanting update` lists them but does not update them: run a pack's newer `setup.sh` (see [Upgrading](install.md#upgrading)).

Shell commands get `LANTING_CHAT`, the id of the chat they run for, the same in every turn of that chat (unset in turns that have no chat, such as heartbeats and scheduled tasks): a pack's tool that keeps state between commands, such as the browser's session, can keep one per chat instead of the chats of an agent sharing one.

| Pack | Repository | Description |
|------|-----------|-------------|
| Browser | [lanting-pack-browser](https://github.com/amplimit/lanting-pack-browser) | Playwright CLI + Chromium for web browsing |
| Video | [lanting-pack-video](https://github.com/amplimit/lanting-pack-video) | The `/watch` skill (claude-video) + ffmpeg: frames, contact sheets and captions of a video, its sound for `transcribe`, clips |
| Semantic | [lanting-pack-semantic](https://github.com/amplimit/lanting-pack-semantic) | `search_files` and `search_chats`: the workspace's text files and the owner's past chats searched by meaning and by words, in any language (multilingual-e5-small, on the CPU; Lanting 0.4.0 or later) |

## Pack manifest

Not used yet: `lanting pack` reads it from the release that ships it ([#520](https://github.com/amplimit/lanting/issues/520)). Until then, install a pack as its README says.

Each pack carries `pack.toml` at its top: what it needs, which Lanting applies without knowing the pack. A key Lanting does not know is refused, and so is `seccomp`: a pack never relaxes the syscall blocklist.

| Key | What |
|-----|------|
| `name` | Lowercase letters, digits and `-`, starting with a letter |
| `version`, `lanting` | The pack's version and the Lanting it needs at least, `major.minor.patch` |
| `description` | `{ en = "...", zh = "..." }`, `zh` optional |
| `installer`, `uninstaller` | Scripts in the pack, run as root to install (and update) and to remove |
| `skills` | Paths in the pack, each a `SKILL.md` or a directory holding one, placed in the workspace of an agent the pack is enabled for |
| `[limits]` | `memory_mb`, `pids_max`: the least an agent the pack is enabled for needs |
| `[[mounts]]` | `path` below `/opt/lanting` or `/usr/share/lanting`, read-only, seen by every agent as `[[extra_mounts]]` are |
| `[[tmpfs]]` | `path = "/dev/shm"`, `size_mb` up to 2048 and no more than `limits.memory_mb`, which its pages count against |
| `[[settings]]` | `name`, `file` (in one of the pack's mounts, `name=value` lines), `type` (`int`, `bool` or `string`), `default`, `min` and `max` for an `int`, `description` |
| `[mcp_servers.<name>]` | As in a policy's `mcp_servers`, with less allowed: a `binary` the pack installs in `/usr/share/lanting/mcp-servers`, never a remote `url`; `extra_paths_ro` only below `/usr/share/lanting` or in the pack's mounts, no `extra_paths_rw`; no `enabled = false`; in `env`, no `secret:` value (secrets are the agent owner's to give) and none of `LD_*`, `DYLD_*`, `LANTING_*`, `PATH`, `HOME`, `ENV`, `BASH_ENV`, `GCONV_PATH`, `GLIBC_TUNABLES`, `PYTHONPATH`, `PYTHONHOME`, `PYTHONSTARTUP`, `PYTHONUSERBASE`, `NODE_OPTIONS`, `NODE_PATH`, `PERL5LIB`, `PERL5OPT`, `PERLLIB`, `RUBYOPT`, `RUBYLIB` (in any case). `chats = true` grants nothing: enabling the pack adds the server with the owner's chats off, and only the agent's owner turns them on, in the agent's own settings (never a role) |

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

`lanting pack install` keeps each pack it installs, unpacked, in `/var/lib/lanting/packs/<name>/` (skills are copied from there, and `lanting pack remove` runs the uninstaller from there), and a record of it in `/etc/lanting/packs/<name>.toml`: the manifest, where the pack came from, its SHA-256, whether its signature was verified, when and by whom it was installed, and which of its mounts it created, the only ones removing it may delete, and then only if no other installed pack has them too.

## Installed packs

The gateway reads the records in `/etc/lanting/packs` when it starts and again whenever one is added, changed or removed: an installed pack applies to agents started after it was installed, with no gateway restart. An agent that is running keeps the mounts it started with until it is restarted. The gateway logs each pack it finds installed, updated or removed.

- A record is read only if it is a regular file owned by root that no one else may write, in a directory owned by root that no one else may write in, named for the pack it records (`browser.toml` for `browser`), and checks; any other is ignored, with a warning in the gateway's log.
- Every installed pack's `[[mounts]]` are in every agent's sandbox, beside `[[extra_mounts]]`, read-only, at the path the manifest gives. When an agent starts, each is resolved through any symbolic link on the way (the video pack's `/opt/lanting/ffmpeg` is one) and must still be a directory below `/opt/lanting` or `/usr/share/lanting`; one that resolves anywhere else is refused and one that does not exist is left out, and the agent starts without it. Where `[[extra_mounts]]` names the same path, config.toml's entry is the one used.
- `[[tmpfs]]` mounts of all installed packs and `[[tmpfs_mounts]]` of config.toml are merged by path: one mount for each path, of the largest size asked for (`size_mb = 0` in config.toml, the kernel's default, counts as the largest).

`lanting doctor` lists the installed packs, with whether each was signed, and flags a record the gateway ignores and a mount that does not exist.
