# Agent bundles

The skills, agents, and hooks hyprlayer installs for Claude and Codex ship as
two matching assets attached to each GitHub release:
`hyprlayer-assets-{claude,codex}-<version>.tar.gz`.

From **1.6.0** the bundle is pinned to a release version rather than tracking
`master`. Hyprlayer provisions the matching Claude/Codex pair automatically;
`hyprlayer ai reinstall` repairs it on demand. Both assets are downloaded and
their published SHA256 digests verified before either live integration is
changed (see [How downloads are verified](#how-downloads-are-verified)). A
release carrying only one half is not installable. Once the
installed version and symlinks match the wanted generation, startup performs
no network I/O at all.

On every supported OS, bundle bytes live in
`~/.config/hyprlayer/agents/<version>/{claude,codex}`. Claude and Codex agent
and skill locations are per-entry link farms into that central generation,
matching Omarchy's mixed-directory convention: Hyprlayer creates the native
directory and links each named entry into it without replacing unrelated
skills or agents. Claude skills go to `~/.claude/skills`; Codex-compatible
skills go to both `~/.agents/skills` and `~/.codex/skills`, as Omarchy does;
custom agents go to each harness's `agents` directory.

Windows refuses symlinks without Developer Mode or elevation. Directory entries
then become junctions and file entries hard links: one file under two names, so
never a copy that drifts. A hard link can't cross drives; if the store and the
harness folder are on different ones, setup stops with Developer Mode/elevation
guidance.

A hard link looks like an ordinary file. Hyprlayer treats one as its own only
when it is the same file as one of the same name in the store, so an editor that
saves by replacing the file makes it yours. Editing it in place changes the
store's copy, through a symlink too; see
[Your edits are kept](#your-edits-are-kept) for what happens then.

## Choosing a version

```bash
hyprlayer ai versions                      # releases carrying both supported bundles
hyprlayer ai versions --json --limit 20
hyprlayer ai reinstall --version 1.6.0     # pin to a version and install it
hyprlayer ai reinstall --unpin             # back to the binary's own bundle
hyprlayer ai reinstall --force             # bypass the local store and download again
```

A pin survives binary upgrades, so a bundle that regresses can be held back
until it is fixed. `hyprlayer ai status` shows one compact version and calls out
a pin or CLI skew only when relevant; `--json` exposes `assetsVersion`,
`pinnedVersion` and `binaryVersion` separately. A pin is refused if its bundle
needs a newer CLI than the one running.

`ai versions` needs GitHub's API for the full list. It runs on demand rather than
at startup, and its result is cached for an hour.

## How downloads are verified

From **1.6.6** each release carries `SHA256SUMS`, in `sha256sum` format, covering
every bundle and binary. Agent installs and `hyprlayer self-update` read it from
the same fixed download URL as the assets, and install nothing that doesn't
match. Both bundles must be listed before the first one is downloaded.

None of that uses GitHub's API, which allows 60 calls an hour without signing in,
shared by everyone on a network. The check for a new version doesn't either: it
reads where `releases/latest` redirects, and follows a renamed or moved repo as
long as every hop stays on github.com's release pages.

Releases before 1.6.6 have no such file, so their digests come from the API. Only
a 404 for the file does that: a malformed file, a missing entry or a wrong
checksum stops the install. When the limit is used up, the error says so and
gives the local time it resets, if GitHub sent one.

Behind a proxy that inspects HTTPS, hyprlayer needs your company's certificate.
From **1.6.6** it trusts the certificates installed on your computer (the macOS
keychain, the Windows Root store or your Linux distribution's), those in the PEM
file `SSL_CERT_FILE` names and the directory `SSL_CERT_DIR` names, and its own
built-in list. Each adds to the others, so a wrong path never takes one away.
Only certificate authorities in date count: a server's own certificate, or one
macOS or Windows is set to distrust, isn't added. Hostname and expiry are always
checked.

To check a download by hand (`shasum -a 256` on macOS):

```bash
sha256sum --check --ignore-missing SHA256SUMS
```

## Status without side effects

```bash
hyprlayer ai status --json --read-only
```

Plain `ai status` runs the startup checks first, which can download and link the
agent files. `--read-only` writes nothing at all. With
`HYPRLAYER_SKIP_AGENT_CHECK=1` set, startup leaves the agent files and the Stop hook alone.

Besides `platforms`, the JSON lists `providers`: `claude`, `codex`, `opencode`
and `antigravity`, each `linked` when every folder it reads is healthy.

| Folder | Read by |
|---|---|
| `~/.claude/skills` | Claude Code, OpenCode |
| `~/.claude/agents` | Claude Code |
| `~/.agents/skills` | Codex, OpenCode, Antigravity |
| `~/.codex/skills`, `~/.codex/agents` | Codex |

`edited` lists files edited in place and files added inside an installed skill
folder, or `[]`:

```json
"edited": [{ "path": "/Users/me/.claude/agents/herald.md", "affects": ["claude"] }]
```

`affects` names every provider that reads the edited copy. A skill that several
folders share is listed once, with all their readers. A file that can't be read
is listed too, since it can't be proven unchanged. Ask with `--read-only`:
without it, the startup checks may already have saved and replaced the edit, and
the list is then empty. If a whole folder such as `~/.agents/skills` is your own
link into the store, edits below it are listed too. See
[Your edits are kept](#your-edits-are-kept).

A healthy junction that Windows refuses to follow over ssh is judged by its
stored target, so it still counts as linked.

## Conflicts

A file, folder or link of yours at a name Hyprlayer ships is listed in
`conflicts`. So is a whole link folder that is itself a link, a link such as
`~/.agents` that leads into Hyprlayer's own store, and an entry that can't be
read, since Hyprlayer can't tell whose it is. A reinstall or upgrade stops at an
unreadable entry until you make it readable or settle it. If `~/.agents` links to
`~/.claude`, a skill they share is listed once. You choose:

```bash
hyprlayer ai resolve --replace "<path>" --keep "<path>" [--no-backup] [--json]
```

`--replace` moves yours to `agent-backups/<time>/` in Hyprlayer's config folder
and links ours; a linked folder moves only the link. `--no-backup` covers only
the paths you name: other edits it would drop are still saved. `--keep` records
the path in `agentsKept`: it counts as healthy and updates leave it alone until
the file is gone or you replace it. Every choice in one call is applied, or
none.

If the downloaded version itself was edited, conflicts can't be listed or settled
until `ai reinstall` has saved the edit and downloaded a clean copy.

An `ai reinstall --version X` or `--unpin` that meets a conflict saves no pin
change, so `ai status` and `ai resolve` still mean the saved version. Give them
the same flag to mean the one you asked for; the error prints the commands:

```bash
hyprlayer ai status --version X
hyprlayer ai resolve --replace "<path>" --version X
```

`ai status` changes nothing when given either flag. `ai resolve` saves the pin,
or clears it, only once that version is fully installed. Until then, the startup
check of most other commands links the saved version again. Nothing is lost: X
stays downloaded, and your next `ai resolve` with the flag links it again.

## Your edits are kept

**Editing an installed file in place is not a lasting change.** The edit is
saved, then replaced with Hyprlayer's copy at the next check, which most
`hyprlayer` commands run on startup. Files you add inside an installed skill
folder stay until a reinstall or upgrade replaces it, and are saved then. Either
way one line says how many files were saved and where:
`agent-backups/<time>/` in Hyprlayer's config folder, under `.claude` or
`.codex`. A skill that several folders share is saved once, under `.claude`.
Edits from more than one version get a folder per version. When `ai resolve`
backs up what it replaces, edits it saves too go under `edited` in the same folder.

To keep a change for good, put the saved file in an agent or skill with a new
name. Hyprlayer never touches those. Copy files, not an installed agent or skill
itself: that can be a link, and a copied link is still Hyprlayer's and is
removed. For a whole skill, `cp -RL` copies the files.

Replacing your own link into the store saves the edits below it that would go
out of use, even with `--no-backup`.

If a backup can't be made, no agent file is changed: `ai reinstall` stops with the
reason, while a startup check warns and lets your command run. A failed download
also leaves the edit where it is. `hyprlayer ai status --read-only` lists files
edited in place without replacing them.

Each version is compared with its own manifest. If that is missing or damaged,
every file Hyprlayer can't recognise is saved. Deleted files are put back, and
`.DS_Store` and `Thumbs.db` are ignored.

Installs never replace a personal file or an external link that occupies a
managed name. They leave the collision in place, report the incomplete pair,
and wait for you to resolve it (see [Conflicts](#conflicts)). On the first store-mode install, exact
digest-matched copies from older Hyprlayer releases are migrated to links;
anything modified is treated as personal and kept. The desktop presents
store-backed agents as read-only System entries, so customizations are made by
creating a separate personal agent rather than editing shared release bytes.

`~/.claude/settings.json` remains mutable configuration rather than an agent
asset: an existing file is preserved, and only a missing file receives the
starter settings.

Skills retired before 1.6.0 are cleaned up too. `ci_commit`, `create_plan_nt`
and the six others dropped at that release are still on disk on every machine
that ran an older hyprlayer — pre-1.6.0 installs kept no record, so nothing
could prove they were ours to delete, and the harness kept finding them next to
the skills that replaced them. The binary now carries a digest list of exactly
what those installs wrote, so an install removes them, and removes only files
that still match it byte for byte. Edit one and it is yours; it stays.

1.6.0 handled that first install differently: it copied each file it replaced to
`<name>.hyprlayer-backup`, which left one inside nearly every skill directory —
extra files sitting where the harness scans for skills. Installs from 1.6.1 on
clear them out, on the daily refresh as well as an explicit reinstall. Only
copies sitting beside a file hyprlayer ships are removed — that is exactly the
set that install could have written, so anything of yours wearing the same
suffix stays. `settings.json.hyprlayer-backup` stays too: it may be the only
copy left of the settings that install replaced, so merge it back and delete it
yourself.

## Frozen legacy trees

The root `claude/` directory is **frozen** and exists only to serve Claude
installs made by CLIs older than 1.6.0, whose download path is compiled in and
cannot be retargeted. It is not a live installation source. Current Claude
and Codex work happens in `assets/`, which is where release bundles are cut
from. See
[assets/FROZEN.md](assets/FROZEN.md).

Once the paired Claude + Codex setup is healthy, an upgrade also retires the
Copilot and OpenCode files installed by pre-1.6.0 Hyprlayer clients. Cleanup is
per-file and digest-guarded: known unmodified Hyprlayer files are removed,
while edited files, personal files, and the shared harness roots remain.

