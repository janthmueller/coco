# CoCo — Codex Coordinator

Run parallel Codex agents. Keep their work organized.

CoCo gives each agent a named **workspace** with its own checkout and
conversation. Start work across repositories, see which agents need attention,
and jump back into any conversation.

- **Work in parallel.** Give fixes, investigations, and features separate
  workspaces while keeping your current checkout available.
- **Move quickly.** Find work across repositories and return to it with
  `coco jump`.
- **Stay informed.** Follow agent activity, requests for input, token usage,
  remaining account quota, and available cost reports.
- **Connect your tools.** Agents publish structured signals; hooks run your
  programs in response.
- **Stay in control.** Add guards before workspace close or deletion, and
  set CPU, memory, and process/thread limits on supported Linux systems.

CoCo uses Codex App Server and your existing Codex login and configuration.

[Documentation](https://janthmueller.github.io/coco/) ·
[Quickstart](https://janthmueller.github.io/coco/getting-started/) ·
[Automation](https://janthmueller.github.io/coco/guides/signals/) ·
[Resource limits](https://janthmueller.github.io/coco/guides/resources/)

## Install

You need Git and a configured Codex installation. To install with Cargo, you
also need Rust 1.98.1 or newer, a C compiler, and a linker:

```bash
cargo install --locked codex-coordinator
```

See [Installation](https://janthmueller.github.io/coco/installation/) for
release binaries, Nix, and building from source.

Run `coco doctor` to check your installation and workspace connections.
See [Troubleshooting](https://janthmueller.github.io/coco/reference/current-limitations/#check-your-setup)
if a check reports a problem.

## Start two agents

Run `cocod` in another terminal and leave it running. Inside a Git repository
with at least one commit:

```bash
coco create fix/login -s "Fix the login redirect and add a regression test"
coco create review/cache -s "Review the cache for correctness issues"

coco status -a
coco jump fix/login
```

Run `coco create` for a guided setup, or add `-i` after a named create to walk
through its code, context, model, and start choices interactively.

Prefer describing the setup? Use `coco ai "Create fix/login from main"` and
review the proposed action in Codex. See
[natural-language control](https://janthmueller.github.io/coco/guides/ai/).

Each agent works in a separate Git checkout, called a worktree. The start
commands return while work continues. Use `jump` to read the conversation,
answer questions, or continue in the Codex terminal UI. Leaving that UI keeps
active work running.

You can also [work from another machine](https://janthmueller.github.io/coco/guides/homes/)
while your checkouts and conversations stay on your workstation or server.

## Build your workflow

Use [signals](https://janthmueller.github.io/coco/guides/signals/) to have an
agent report that a change is ready for review. Attach a
[hook](https://janthmueller.github.io/coco/guides/hooks/) to notify you or
update another tool. Add a
[guard](https://janthmueller.github.io/coco/guides/guards/) when closing or
deleting work should require your own checks.

Watch [resource use, tokens, and account quota](https://janthmueller.github.io/coco/guides/resources/)
as you run more agents, and set workspace limits to control their use of your
machine.

## Project status

CoCo runs on Linux and macOS and is tested with Codex 0.175.0, 0.171.0, 0.169.0,
and 0.166.0. Use matching Codex 0.175.0 or 0.171.0 on the home and remote
worker, and on both homes for workspace Move.
The 0.x series is under active development.
Resource measurements and limits are Linux features; limits require a
compatible systemd user session.

Keep `cocod` running during active work. Stopping it interrupts running turns;
your saved conversations and workspaces remain available.
See [Troubleshooting](https://janthmueller.github.io/coco/reference/current-limitations/)
for compatibility notes.
