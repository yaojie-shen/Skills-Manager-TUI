# Skills Manager

Skills Manager (`skills`) keeps your Agent Skills in one folder, the Library, and symlinks the ones you pick into the skills folders of Claude Code, Codex and other coding agents. A Git remote can keep the Library the same on every machine you use.

![Skills Manager for coding agents: copies of pdf-tools in ~/.claude/skills, ~/.codex/skills and ~/.gemini/skills, struck out beside the words One Library, with the lines "Keep each Agent Skill once and link it into the agents you use. Sync the Library across your machines with Git."; below, the Library tab of the skills TUI in its default Grid layout, grouped by repository: the Local group of four skills is folded, and the Team toolkit group shows four skill cards (code-review, dependency-upgrade, pdf-tools and test-plan), each with its description, its source, one tag and, if the skill is in a preset, one preset; pdf-tools, which is selected, shows +1 for a second tag](assets/cover.png)

Claude Code, Codex, Gemini CLI and other agents mostly look for skills in their own skills folders. A skill you want in several agents gets copied into each of those folders, and again on every development server you work on, and the copies drift apart. Skills Manager keeps one copy of each skill in the Library, links it into the agents you pick, and syncs the Library between your machines through Git.

## What you get

- **One copy, linked into each agent you pick.** Claude Code, Codex, Cursor, GitHub Copilot, the [other built-in agents](#supported-agents) and any folder you register.
- **Install from GitHub, Git URLs or archives.** For skills installed this way, `skills` records the source, revision and a hash of the files.
- **Updates that stop for your edits.** `skills update` compares each skill with its recorded hash and holds back any you have changed until you keep your copy or take upstream's.
- **Tags and presets.** Tags group skills for browsing; a preset deploys a saved set in one step.
- **Search in English or Chinese.** Ranks matches in names, descriptions, tags, notes and `SKILL.md` text; `评审` finds a skill that says "review".
- **Health checks and repair.** `skills status` and the Health tab list broken links, missing skills and invalid `SKILL.md` files; `skills repair --apply` fixes links whose skill was moved or renamed.
- **The same Library on every machine.** Connect the Library to a Git remote once, attach your other machines to it, and they share the same skills, tags and presets. See [Sync across machines](#sync-across-machines).
- **A TUI and a CLI over the same Library.** The TUI browses, searches and deploys; the same tasks are commands with `--json` output.

## Install

```sh
curl -fsSL https://github.com/yaojie-shen/Skills-Manager-TUI/raw/main/install.sh | sh
```

Prebuilt binaries are available for macOS and Linux on arm64 and x86_64. This command downloads and runs [install.sh](install.sh). Review the script before running it if required by your environment.

The script checks the download against the release's `SHA256SUMS`, installs `skills` into `~/.local/bin`, and adds that folder to your shell profile when it is not on your `PATH`. `skills` uses `git` to install skills from Git hosts and `curl` for archive URLs.

The [Installation](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/installation/) guide lists the prerequisites, the installer's options and other ways to install:

- [A specific release, or the nightly build of `main`](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/installation/#install-a-release)
- [A different install directory](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/installation/#choose-the-destination)
- [The Arch Linux AUR package](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/installation/#arch-linux-aur) `skills-manager-tui`, maintained by the community
- [Building from source with Cargo](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/installation/#build-from-source). The `skills` crate on crates.io is a different project.

## Quick start

Create a Library in `~/.skills`, install one skill and link it into Claude Code, then open the TUI:

```sh
mkdir -p ~/.skills ~/.config/skills-tui
echo '~/.skills' > ~/.config/skills-tui/root
skills init
skills install anthropics/skills/skills/skill-creator --deploy claude
skills status
skills
```

The file `~/.config/skills-tui/root` tells `skills` where the Library is, and `skills init` registers Claude Code and Codex. The install line takes the `skills/skill-creator` folder of the GitHub repository [anthropics/skills](https://github.com/anthropics/skills). `skills` with no arguments opens the TUI (press F1 there to list the keys), and `skills --help` lists the commands.

Register other agents with `skills agents add KEY`, for example `skills agents add cursor`. To choose the Library per shell instead of the file, run `export SKILLS_HOME="$HOME/.skills"`; it takes precedence. `skills adopt PATH` moves a skill that is already in an agent's folder into the Library and, if that agent is registered, leaves a link in its place.

## Sync across machines

On the machine that has your Library, connect it to an empty Git repository you can push to. This commits the Library and pushes it:

```sh
skills sync configure URL --branch main
```

On each other machine, install `skills`, attach an empty `~/.skills` to the same remote, and link the skills you want there:

```sh
mkdir -p ~/.skills ~/.config/skills-tui
echo '~/.skills' > ~/.config/skills-tui/root
skills sync configure URL --branch main
skills list
skills deploy SKILL --agent claude
```

- Skip `skills init` on these machines. The configuration, including the registered agents, comes from the remote.
- `SKILL` is the full key in the first column of `skills list`. Keys of skills installed from GitHub, a Git URL or an archive start with `repos/`. To link a saved set instead, run `skills preset deploy NAME --agent claude`.
- Skills, tags, notes and presets are shared. Links in agent folders are not, so each machine deploys its own.
- A command that changes the Library commits and pushes. `skills sync` pulls in the other machines' changes, and an open TUI pulls them by itself.
- Run `skills sync` before editing on a machine that may be behind. If both machines edit the same part of a file (adding different skills to the same tag can do this) or each creates a preset of the same name with different skills, sync stops on that machine until you resolve the conflict with Git in the Library folder.

See [Root backup & sync](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/sync/) for details.

## Screenshots

![The Library tab in the List layout, searching for review: code-review is ranked first with "review" highlighted in its name and "Review" in its description, then dependency-upgrade, matched by "reviewable" in its description, and incident-triage, matched by "review" in its SKILL.md; on the right, code-review's preview with its tag, preset, deploy status (claude ✓, codex ✓, gemini-cli —), Git source and SKILL.md](assets/screenshot-search.png)

*Search in the List layout: `review` finds code-review by its name and description, dependency-upgrade by "reviewable" in its description, and incident-triage by a line in its `SKILL.md`. The preview beside the results shows the selected skill's tags, presets, the agents it is linked into, its source and its `SKILL.md`.*

![The deploy picker, Install to agents · 1 skill, over the Library tab: one checkbox per agent skills folder (Claude Code ~/.claude/skills, Codex ~/.codex/skills, Gemini CLI ~/.gemini/skills), with Claude Code and Gemini CLI ticked and 2 pending destinations](assets/screenshot-deploy.png)

*The advanced picker (press `a` in the deployment menu) still lets you choose individual agents.*

![The Root backup dialog over the Library tab: Backed up, Everything is current, auto sync on; LOCAL clean with 0 to push, REMOTE branch main with 0 to pull; the actions Sync now (recommended), Check remote, Push only, Pull only, Configure remote and branch, and Turn off auto sync](assets/screenshot-backup.png)

*Root backup, the TUI's view of Git sync. The backup button in the header (`[✓ Backed up]` here) opens it, as does the "Root backup and sync" command in the command palette (<kbd>:</kbd> outside a text input). It counts uncommitted changes and the commits waiting to be pushed or pulled; Sync now previews the plan, then commits local changes if needed, fetches and merges remote updates, and pushes. See [Sync across machines](#sync-across-machines).*

![The Health tab, grouped by agent folder: a broken pr-summary link in both Claude Code and Codex, marked fault; sql-style in Codex's folder, marked independent; release-notes in Gemini CLI's folder, marked review. The detail pane offers to remove the selected broken link](assets/screenshot-health.png)

*The Health tab: broken links, a skill in an agent's folder that the Library does not have, and an agent's own copy of a Library skill to review. Health also lists invalid, modified and missing skills in the Library.*

## What it touches

- **The Library folder you choose.** Skills are ordinary folders with a `SKILL.md`, and metadata lives in TOML files under `.skills-meta/`. There is no database.
- **Agent folders.** `skills` creates an agent's skills folder if needed, and adds and removes its own symbolic links there. Other entries change only through commands you run for them, such as `skills adopt` or `skills agents clean`.
- **The network.** `skills` connects only through `git` and `curl`: to reach a skill's remote source, and to reach your sync remote once Git sync is set up.
- **Git sync.** It stays off until you set it up with `skills sync configure URL --branch main` or with the Set up backup button in the TUI header; read [Root backup & sync](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/sync/) first. The remote gets the whole Library, including its metadata and the agent list. Sync commits unignored changes across the Library, aborts a merge that conflicts and keeps the local backup commit, and never force-pushes.

## Deploy and load on demand

Select a skill in Library, or press `m` and use Space to pick several. Press `d` for Global, Local or Router. On a preset, press `b`. Global and Local link into both `.agents/skills` and `.claude/skills` under your home or the displayed project. Press `p` to change the project. Preview before applying. Use `u` on the same destination to undeploy.

A **Router** exposes one entry skill that finds the best member for a task and loads only that one. It starts flat. Put members in subdirectories such as `docs/review` whenever you want to browse or search a narrower set. The **Router** tab, the last one in the tab strip, manages all of this without a Library selection: `c` creates a Router, `e` picks skills for the open location, `n` adds a subdirectory, which may stay empty, `v` moves, `t` tests a task and `b` deploys the entry. `Ctrl+Z` takes back Router edits made in the session. Press `a` there for the full list. Members stay in the Library with their resources. The client needs the `skills` CLI and access to that Library.

```sh
skills deploy hello-skill --dry-run
skills router create writing hello-skill -d "Use for drafting greetings"
skills router add writing --preset daily --branch docs
skills router move writing hello-skill --to letters
skills router find writing "draft greetings" --branch letters
skills router load writing --key hello-skill
skills --local router deploy writing --dry-run
skills --local router deploy writing
skills --local router undeploy writing
```

`skills router` and `skills bundle` are the same command. Routers and Trees made by pre-release builds keep working unchanged, and a Tree shows up as a Router with subdirectories.

Open a member or entry with Enter. In a regular skill preview press `r` for raw Markdown. Press `v` and move to select text, `y` to copy, `Y` for the whole file or `p` for its path. See [deployment and clipboard options](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/deployment/) for SSH, refresh and safety details.

The local metadata ranking and shared subdirectories draw on [SkillRouter](https://github.com/jax-agent/skill-router) (MIT, jax-agent) and [Skill Tree Generator](https://github.com/openBitFun/skill_tree) (MIT, Skill Tree Generator contributors). Both features are implemented in Rust here.

## Limits

- macOS and Linux only; there is no Windows build.
- In the TUI, <kbd>Ctrl</kbd>+<kbd>Z</kbd> undoes installs, tag, note and preset edits, and advanced deployments that only add or remove links, made in the current session; the CLI has no undo. Removing, updating or adopting a skill cannot be undone, nor can a deploy that also repairs a broken link or clears other entries out of an agent's folder.
- An update keeps your copy or the upstream copy whole; there is no per-file merge.
- `skills repair` fixes links whose skill was moved or renamed. Other problems that Health reports, such as a link to a deleted skill, have their own commands, listed in [Health & repair](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/health/).

## Supported agents

Built in: Claude Code, Codex, Cursor, GitHub Copilot, Gemini CLI, OpenCode, Windsurf, Trae, Cline, Roo Code, Amp, Qwen Code and more. `skills init` registers Claude Code and Codex. Register another built-in agent with `skills agents add KEY` (`skills agents catalog` lists the keys your installed version knows), or any other folder with `skills agents add NAME --dir DIR`. See [Agent deployment](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/deployment/).

## Documentation

The [user guide](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/) is in English and [简体中文](https://yaojie-shen.github.io/Skills-Manager-TUI/zh-cn/guide/).

- Install and set up: [Installation](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/installation/) · [Quick start](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/quickstart/)
- Understand sources and deployment: [Library & sources](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/library/) · [Agent deployment](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/deployment/)
- Organize and maintain: [Tags & presets](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/tags-presets/) · [Updates & baselines](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/updates/) · [Health & repair](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/health/) · [Root backup & sync](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/sync/)
- Configure and troubleshoot: [Configuration](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/configuration/) · [Reference](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/reference/) · [Troubleshooting](https://yaojie-shen.github.io/Skills-Manager-TUI/guide/troubleshooting/)

## Develop

The application is written in Rust and needs Rust 1.98 or newer.

```sh
cargo build
cargo test
```

CI ([ci.yml](.github/workflows/ci.yml)) also checks formatting and Clippy warnings on Linux and macOS.

## License

[MIT](LICENSE). The English-Chinese dictionary data under `data/dict` keep their own licenses, listed in [SOURCES.md](data/dict/SOURCES.md).
