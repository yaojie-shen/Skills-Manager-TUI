---
title: "Root backup and sync"
description: "Back up the complete Library root with Git."
---

Root backup treats the entire Library root as one Git working tree.

- It includes skill content, metadata, notes, presets, configuration, and deletions.
- A successful Library mutation can trigger it after automatic sync is configured.
- Status probes may contact the remote, but never commit, merge, or push.
- Conflicts stop synchronization; no operation force-pushes or resets the root.

This backup is separate from each skill's upstream source. Configuration may contain machine-specific paths, so use a trusted remote suitable for that data.

## Configure backup

For a new backup, run `configure` with an empty remote on the machine that has your Library. If the root has no Git repository, `configure` creates one; an existing repository must be the root's own `.git` directory, not a parent repository or a linked Git worktree. Remote credentials must already work.

```sh
skills sync status
skills sync configure git@github.com:YOUR-ACCOUNT/YOUR-BACKUP.git --branch main
```

To add another machine, select a new, empty root there and run the same command. The CLI's `configure` then pulls the Library, including its configuration and registered agents, from the remote. Do not run `skills init` first: Git will not overwrite the `config.toml` that `init` writes, so `configure` fails. If you already ran it, delete `.skills-meta/config.toml` from the new root and run `configure` again.

```sh
mkdir -p "$HOME/skills-library" "$HOME/.config/skills-tui"
printf '%s\n' "$HOME/skills-library" > "$HOME/.config/skills-tui/root"
skills sync configure git@github.com:YOUR-ACCOUNT/YOUR-BACKUP.git --branch main
```

You can also clone the backup with `git clone --branch main URL`, use the clone as the root, and run `configure` in it with the same URL.

| Where configured | Immediate effect |
| --- | --- |
| CLI | Enables automatic backup and immediately runs a full sync. |
| TUI | Enables automatic backup without immediately committing, merging, or pushing. |

An existing `origin` with another URL is not silently replaced. The branch defaults to `main`, and the checked-out root branch must pass validation.

Settings live in the root's `.git/config` as `remote.origin.url`, `skills.sync-branch`, and `skills.autosync`. Configure each clone separately. These settings stay in `.git/config` because `.skills-meta/config.toml` is itself synced: a remote or on/off switch stored there would follow every pull to every machine, so turning automatic sync off on one machine would turn it off everywhere. Legacy per-skill backup repositories are not converted automatically.

## Manual commands

| Command | Effect |
| --- | --- |
| `skills sync status` | Prints `url`, `branch`, and `enabled`; it is not a remote-freshness report. |
| `skills sync --dry-run` | Validates the local root and reports changes that would be saved; no remote fetch, merge, or push. |
| `skills sync` / `skills sync run` | Saves local changes, merges remote updates, then pushes without force. |
| `skills sync push` | Saves local changes and pushes without pulling first. |
| `skills sync pull` | Saves local changes and merges remote updates without pushing. It may create a backup commit. |
| `skills sync disable` | Disables automatic sync while retaining history and configuration. |

`skills sync run`, `skills sync push`, and `skills sync pull` support `--dry-run`; `skills sync configure` and `skills sync disable` do not. Manual operations remain available while automatic sync is disabled.

## Status probes and mutating sync

| Operation | May contact remote | Changes Library or Git refs | Commit / merge / push |
| --- | --- | --- | --- |
| TUI status probe | Yes | No | No |
| `skills sync --dry-run` | No | No | No |
| `skills sync pull` | Yes | May save local work and merge | Commit / merge, no push |
| `skills sync run` | Yes | Yes | Commit / merge / push, never force |

The TUI probes status at startup and periodically, whether or not automatic sync is enabled. Probes update cached dirty, ahead, and behind state only. Remote comparison may use a separate cache under `.git`.

Automatic sync follows the command's declared mutation scope, not the final diff. A successful Library-scoped command can trigger it even when no files changed. The sync stages every current non-ignored root change, including pre-existing external files. Reads, previews, and Agent-only deployment changes do not trigger automatic sync, and the CLI does not sync when it starts. While automatic sync is enabled, an open TUI also syncs when a status probe finds remote updates or uncommitted root changes. It waits until root changes stop changing and input pauses; the `[sync]` table in [configuration](../configuration/) sets both waits.

## Failure behavior

Sync saves local work before merging remote updates. On conflict, it attempts to abort the merge and retains the local backup commit. Check Git status, resolve the repository deliberately, then retry manually. Network or authentication failures may leave local changes or commits pending; a successful Library command does not guarantee that remote backup succeeded.

Runtime paths `.skills-meta/.sync`, `.skills-meta/.staging`, `.skills-meta/.bundle-cache`, `.skills-meta/.repair-backups`, `.skills-meta/.metadata.lock`, and `.skills-meta/backups` are excluded through local Git excludes. Standard Git ignore rules also apply. Ignored content is not backed up. [Troubleshooting](../troubleshooting/) covers recovery without force-push or `reset --hard`.
