"""NixOS test script. All mutable paths and credentials below are guest fixtures."""

import json
import re
import shlex
from uuid import UUID

USER = "move-fixture"
HOME = f"/home/{USER}"
FIXTURE = "/etc/coco-move-fixture"
DAEMON = "coco-move-daemon.service"
WORKSPACE = "verify/two-home"
CODEX_CONFIG = """thread_unload_delay_secs = 1
model_provider = 'fixture'
model = 'gpt-6.2-sol'
approval_policy = 'never'
sandbox_mode = 'danger-full-access'
web_search = 'disabled'
check_for_update_on_startup = false
model_auto_compact_token_limit = 1000000
[features]
unified_exec = true
shell_snapshot = false
multi_environment_mcp = false
remote_plugin = false
[model_providers.fixture]
name = 'Local scripted fixture'
base_url = 'http://127.0.0.1:18290/v1'
wire_api = 'responses'
requires_openai_auth = false
supports_websockets = false
"""


def state(machine):
    return "/var/lib/coco-move-" + ("source" if machine is sender else "target")


def repo(machine):
    return f"{state(machine)}/repo"


def user(*args):
    return shlex.join(["runuser", "-u", USER, "--", f"{FIXTURE}/env", *args])


def coco(machine, *args):
    command = "cd " + shlex.quote(repo(machine)) + " && exec " + shlex.join(["coco", *args])
    return "timeout -k 3s 75s " + user("bash", "-ec", command)


def write(machine, path, contents, *, mode="0600", owner=USER):
    path = shlex.quote(path)
    machine.succeed(
        f"printf %s {shlex.quote(contents)} > {path}",
        f"chown {owner} {path} && chmod {mode} {path}",
    )


def git(machine, path, *args):
    return machine.succeed(user("git", "-C", path, *args)).strip()


def commit(machine, path, message):
    machine.succeed(user(
        "env", "GIT_AUTHOR_DATE=2026-01-01T00:00:00Z", "GIT_COMMITTER_DATE=2026-01-01T00:00:00Z",
        "git", "-C", path, "-c", "user.name=CoCo Fixture", "-c", "user.email=fixture@example.invalid",
        "-c", "commit.gpgsign=false", "commit", "-m", message,
    ))


def wait_daemon(machine):
    ready = f"test -S {state(machine)}/cocod.sock && " + coco(machine, "--home", "local", "repo", "list")
    try:
        machine.wait_until_succeeds(ready + " >/dev/null 2>&1", timeout=95)
    except Exception:
        print(machine.succeed(user("journalctl", "--user", "-u", DAEMON, "--no-pager", "-n", "25")))
        raise


def prepare(machine):
    root = state(machine)
    keys = f"{root}/data/workspace-transfer-keys"
    machine.wait_for_unit("user@2081.service")
    machine.succeed(
        f"install -d -m 0700 -o {USER} {root} {root}/bin {root}/codex {root}/data {root}/worktrees {repo(machine)} {keys} {HOME}/.ssh",
        user("ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", f"{keys}/signing"),
    )
    write(machine, f"{root}/codex/config.toml", CODEX_CONFIG)
    assert machine.succeed(user("codex", "--version")).strip() == "codex-cli @CODEX_VERSION@"
    assert machine.succeed(user("coco", "--version")).strip() == "coco @COCO_VERSION@"
    assert machine.succeed(user("cocod", "--version")).strip() == "cocod @COCO_VERSION@"

    git(machine, repo(machine), "init", "-b", "main")
    write(machine, f"{repo(machine)}/readme.txt", "Identical base on the two homes\n")
    git(machine, repo(machine), "add", "readme.txt")
    commit(machine, repo(machine), "fixture base")
    machine.succeed(user("systemctl", "--user", "start", DAEMON))
    wait_daemon(machine)
    machine.wait_until_succeeds("ss -ltn 'sport = :18290' | grep -F '127.0.0.1:18290'", timeout=15)
    machine.succeed(coco(machine, "repo", "add", "."))


def identity(machine):
    authority, key = machine.succeed(coco(machine, "move-peer", "identity")).strip().splitlines()
    assert str(UUID(authority)) == authority and key.startswith("ssh-ed25519 ")
    return authority, key


def grant():
    source_id, source_key = identity(sender)
    target_id, target_key = identity(receiver)
    assert source_id != target_id
    write(sender, f"{state(sender)}/data/workspace-transfer-keys/{target_id}.pub", target_key + "\n")
    write(receiver, f"{state(receiver)}/data/workspace-transfer-keys/{source_id}.pub", source_key + "\n")

    root = state(receiver)
    transfer = f"{root}/bin/receive"
    write(receiver, transfer, f'''#!/run/current-system/sw/bin/sh
exec {FIXTURE}/coco move-peer receive --source {source_id} --repository {repo(receiver)}
''', mode="0755", owner="root")
    control = f"{root}/bin/control"
    write(receiver, control, f'''#!/run/current-system/sw/bin/sh
set -efu
set -- $SSH_ORIGINAL_COMMAND
[ "$#" -eq 4 ] && [ "$1" = exec ] && [ "$2" = {FIXTURE}/coco ] || exit 64
case "$3" in __home-probe-v1|__home-command-v1|__home-status-v1|__home-status-detail-v1|__home-jump-v1) ;; *) exit 64 ;; esac
case "$4" in *[!0-9a-f]*|'') exit 64 ;; esac
exec {FIXTURE}/coco "$3" "$4"
''', mode="0755", owner="root")

    receiver.wait_for_unit("sshd.service")
    host_key = " ".join(receiver.succeed("head -n 1 /etc/ssh/ssh_host_ed25519_key.pub").split()[:2])
    known_hosts, config, keys = [], [], []
    for alias in ("home-control", "home-transfer"):
        key_file = f"{HOME}/.ssh/{alias}"
        sender.succeed(user("ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", key_file))
        public = sender.succeed(user("head", "-n", "1", key_file + ".pub")).strip()
        command = f'pty,command="{control}"' if alias == "home-control" else f'command="{transfer}"'
        keys.append(f"restrict,{command} {public}\n")
        known_hosts.append(f"{alias} {host_key}\n")
        config.append(f"""Host {alias}
    HostName receiver
    HostKeyAlias {alias}
    User {USER}
    IdentityFile {key_file}
    IdentityAgent none
    IdentitiesOnly yes
    UserKnownHostsFile {HOME}/.ssh/fixture-hosts
    GlobalKnownHostsFile /dev/null
    StrictHostKeyChecking yes
    BatchMode yes
""")
    write(sender, f"{HOME}/.ssh/fixture-hosts", "".join(known_hosts))
    write(sender, f"{HOME}/.ssh/fixture-config", "\n".join(config))
    write(receiver, f"{HOME}/.ssh/authorized_keys", "".join(keys))

    # Keep the real pinned SSH round trip. Drop only the activation reply
    # after the target has committed it, and only once in the entire test.
    drop = f"{state(sender)}/drop-activation"
    ssh = f"/run/current-system/sw/bin/ssh -F {HOME}/.ssh/fixture-config"
    write(sender, f"{state(sender)}/bin/ssh", f"""#!/run/current-system/sw/bin/bash
set -o pipefail
if [[ ! -f {drop} ]]; then exec {ssh} "$@"; fi
{ssh} "$@" | while IFS= read -r line; do
    if [[ -f {drop} && $line == *'"state":"active"'* ]]; then
        rm -- {drop}
    else
        printf '%s\\n' "$line"
    fi
done
""", mode="0755", owner="root")

    sender.succeed(coco(sender, "home", "add", "homelab", "--ssh", "home-control", "--coco", f"{FIXTURE}/coco"))
    route = [
        "--no-input", "home", "move-setup", "--to", "homelab", "--from-repo", repo(sender),
        "--to-repo", repo(receiver), "--ssh", "home-transfer",
    ]
    public_file = f"{HOME}/.ssh/home-transfer.pub"
    public_key = sender.succeed(user("head", "-n", "1", public_file)).split()[1]
    preview = sender.succeed(coco(sender, *route, "--public-key", public_file))
    proposed = [line for line in preview.splitlines() if line.startswith("restrict,command=")]
    assert len(proposed) == 1 and proposed[0].endswith(f"ssh-ed25519 {public_key}"), preview
    write(receiver, f"{HOME}/.ssh/authorized_keys", keys[0] + proposed[0] + "\n")
    sender.succeed(coco(sender, *route, "--apply"))
    return drop


def status(machine):
    return json.loads(machine.succeed(coco(machine, "--home", "local", "status", WORKSPACE, "--json")))["workspace"]


def snapshot(machine, worktree):
    return (
        git(machine, worktree, "rev-parse", "HEAD"),
        git(machine, worktree, "status", "--porcelain=v1"),
        git(machine, worktree, "diff", "--binary", "--no-ext-diff", "--no-textconv", "--cached"),
        git(machine, worktree, "diff", "--binary", "--no-ext-diff", "--no-textconv"),
        machine.succeed(user("sha256sum", f"{worktree}/untracked.txt")).split()[0],
    )


def ledger(machine, transfer=""):
    query = """import sqlite3, sys
with sqlite3.connect('file:' + sys.argv[1] + '?mode=ro', uri=True) as db:
    rows = db.execute('SELECT transfer_id, phase FROM workspace_transfers').fetchall()
    print(dict(rows).get(sys.argv[2], 'missing') if sys.argv[2] else len(rows))
"""
    return machine.succeed(user("python3", "-I", "-c", query, f"{state(machine)}/data/coco.db", transfer)).strip()


def reject(machine, command, marker):
    error = machine.fail(command + " 2>&1")
    assert marker in error, error
    return error


def jump(cwd, thread):
    trusted = f'\n[projects."{cwd}"]\ntrust_level = "trusted"\n'
    write(receiver, f"{state(receiver)}/codex/config.toml", CODEX_CONFIG + trusted)
    tmux = ["tmux", "-S", f"{state(sender)}/jump.sock"]
    session = f"cd {shlex.quote(repo(sender))} && exec coco --home homelab jump {WORKSPACE}"
    sender.succeed(user(*tmux, "-f", "/dev/null", "new-session", "-d", "-x", "120", "-y", "42", session,
                        ";", "set-option", "-p", "remain-on-exit", "on"))
    capture = user(*tmux, "capture-pane", "-p", "-S", "-100")
    dead = user(*tmux, "display-message", "-p", "#{pane_dead}") + " | grep -Fx '1'"
    sender.wait_until_succeeds(capture + " | grep -F 'Two-host original answer two.' || " + dead, timeout=60)
    screen = sender.succeed(capture)
    assert "Two-host original answer one." in screen and "Two-host original answer two." in screen, screen
    sender.succeed(user(*tmux, "send-keys", "-l", "/quit"))
    sender.wait_until_succeeds(capture + " | grep -F '/quit'", timeout=15)
    sender.succeed(user(*tmux, "send-keys", "Enter"))
    sender.wait_until_succeeds(user(*tmux, "display-message", "-p", "#{pane_dead} #{pane_dead_status}")
                               + " | grep -Fx '1 0'", timeout=20)
    sender.succeed(user(*tmux, "kill-server"))
    assert status(receiver)["codexThreadId"] == thread


with subtest("Boot independent Homes and authorize the scoped SSH route"):
    start_all()
    assert sender.succeed("head -n 1 /proc/sys/kernel/random/boot_id") != receiver.succeed("head -n 1 /proc/sys/kernel/random/boot_id")
    for vm in (sender, receiver):
        prepare(vm)
    assert git(sender, repo(sender), "rev-parse", "HEAD") == git(receiver, repo(receiver), "rev-parse", "HEAD")
    drop_confirmation = grant()

with subtest("Seed an actual Codex conversation and an exact dirty Git state"):
    sender.succeed(coco(sender, "--home", "local", "create", WORKSPACE))
    for prompt in ("Two host source turn one", "Two host source turn two"):
        sender.succeed(coco(sender, "--home", "local", "send", WORKSPACE, prompt, "--wait"))
    old = status(sender)
    old_path, thread_id = old["worktreePath"], old["codexThreadId"]
    assert thread_id and old_path
    write(sender, f"{old_path}/readme.txt", "Committed change\n")
    git(sender, old_path, "add", "readme.txt")
    commit(sender, old_path, "local fixture commit")
    write(sender, f"{old_path}/readme.txt", "Staged change\n")
    git(sender, old_path, "add", "readme.txt")
    write(sender, f"{old_path}/readme.txt", "Staged change\nUnstaged change\n")
    write(sender, f"{old_path}/untracked.txt", "Untracked fixture bytes\n")
    before = snapshot(sender, old_path)
    move = ["--home", "local", "move", WORKSPACE, "--to", "homelab"]
    check = sender.succeed(coco(sender, *move, "--dry-run"))
    assert "Move checks passed:" in check and "Recorded conversation:" in check and "No changes made." in check, check
    assert ledger(sender) == ledger(receiver) == "0"
    assert snapshot(sender, old_path) == before

with subtest("Lost acknowledgement must preserve the held source"):
    sender.succeed(user("touch", drop_confirmation))
    interrupted = reject(sender, coco(sender, *move), "not complete")
    transfer_match = re.search(r"Transfer ID: ([0-9a-f-]+)", interrupted)
    assert transfer_match, interrupted
    transfer_id = str(UUID(transfer_match[1]))
    sender.succeed(f"test ! -e {shlex.quote(drop_confirmation)}")
    assert ledger(sender, transfer_id) == "source_released"
    assert ledger(receiver, transfer_id) == "target_active"
    assert snapshot(sender, old_path) == before
    rollouts = f"find {state(sender)}/codex/sessions -name {shlex.quote(f'*-{thread_id}.jsonl')} -print -quit"
    sender.succeed(f"{rollouts} | grep -q .")
    reject(sender, coco(sender, "--home", "local", "send", WORKSPACE, "Source must stay held"), "WORKSPACE_TRANSFER_HELD")

with subtest("Restart, retry the same transfer ID, and clean up only after confirmation"):
    pid = user("systemctl", "--user", "show", "-p", "MainPID", "--value", DAEMON)
    old_pid = int(receiver.succeed(pid))
    receiver.succeed(user("systemctl", "--user", "restart", DAEMON))
    wait_daemon(receiver)
    assert old_pid > 1 and int(receiver.succeed(pid)) not in (0, old_pid)
    retry_args = [*move, "--transfer-id", transfer_id]
    assert "Moved " + WORKSPACE in sender.succeed(coco(sender, *retry_args))
    arrived = status(receiver)
    assert arrived["codexThreadId"] == thread_id
    assert snapshot(receiver, arrived["worktreePath"]) == before
    assert ledger(sender) == ledger(receiver) == "1"
    sender.succeed(f"test ! -e {shlex.quote(old_path)}", f'test -z "$({rollouts})"')
    reject(sender, coco(sender, "--home", "local", "status", WORKSPACE, "--json"), "WORKSPACE_NOT_FOUND")
    assert "source removed" in sender.succeed(coco(sender, *retry_args))

with subtest("Jump through the named Home and display the native conversation"):
    jump(arrived["worktreePath"], thread_id)
    for vm, expected in ((sender, 2), (receiver, 0)):
        provider_log = vm.succeed(user("journalctl", "--user", "-u", "coco-move-provider", "--no-pager", "-o", "cat"))
        assert provider_log.splitlines().count("SCRIPTED_REQUEST") == expected
        assert "UNEXPECTED_REQUEST" not in provider_log
