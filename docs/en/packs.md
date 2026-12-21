# Capability packs

**English** | [简体中文](../zh/packs.md)

Some agent workloads need capabilities Lanting doesn't build into core (browser, code interpreter, vendor CLI). Lanting provides generic primitives — bind mounts, tmpfs mounts, seccomp allowances — and external capability packs wire them together. Packs live in separate repositories and install under `/opt/lanting/<pack>/`. `lanting update` lists them but does not update them: run a pack's newer `setup.sh` (see [Upgrading](install.md#upgrading)).

Shell commands get `LANTING_CHAT`, the id of the chat they run for, the same in every turn of that chat (unset in turns that have no chat, such as heartbeats and scheduled tasks): a pack's tool that keeps state between commands, such as the browser's session, can keep one per chat instead of the chats of an agent sharing one.

| Pack | Repository | Description |
|------|-----------|-------------|
| Browser | [lanting-pack-browser](https://github.com/amplimit/lanting-pack-browser) | Playwright CLI + Chromium for web browsing |
| Video | [lanting-pack-video](https://github.com/amplimit/lanting-pack-video) | The `/watch` skill (claude-video) + ffmpeg: frames, contact sheets and captions of a video, its sound for `transcribe`, clips |
| Semantic | [lanting-pack-semantic](https://github.com/amplimit/lanting-pack-semantic) | `search_files` and `search_chats`: the workspace's text files and the owner's past chats searched by meaning and by words, in any language (multilingual-e5-small, on the CPU; Lanting 0.4.0 or later) |
