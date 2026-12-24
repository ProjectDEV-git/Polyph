# Agent sandbox

Every agent, and everything it spawns, runs in a sandbox. So do the shell
commands an agent asks Polyph to run for it (ACP `terminal/create`). Run
`polyph sandbox test` to see which protections work on a machine; `polyph
agents doctor` shows the mechanism in use.

## What each agent gets

- Its **worktree**: readable and writable. Under bubblewrap and Seatbelt,
  the checkout's `.git` stays read-only and cannot be renamed or removed.
  An agent in your own checkout (no task) can run read-only git commands
  but not commit. A task agent works on `polyph/<task id>/<name>` and can
  also write its task's folder in `refs/heads/polyph/` and in
  `logs/refs/heads/polyph/`, and its own `.git/worktrees/<name>/` folder,
  which holds its own object store, so it can commit on its task branch.
  Its commits go into that store (`GIT_OBJECT_DIRECTORY`, set by Polyph,
  with the shared store as a read-only alternate); the shared `objects/`
  stays read-only, and Polyph copies the task's commits into it at the end
  of each turn and when the task finishes or is handed over, checking
  every object's hash. Other entries in its task folders when it starts,
  the `commondir`, `gitdir` and `config.worktree` files in its own folder,
  and its own store's `info/` (`worktrees/<name>/objects/info/`, where an
  `alternates` file would go) stay read-only. Its store is mounted on its
  own, so it cannot be renamed and replaced with one of the agent's
  making. Every other ref,
  `main` included, and every other reflog are read-only. A branch outside
  its own task's folder gets no commits from the agent; the daemon commits
  the work when the task finishes. Landlock, Windows and container mode do
  not do this (see `docs/security.md`).
- Polyph's own git writes in a task's folders (its commits for the agent,
  moving branches) run in a sandbox too, bubblewrap or Seatbelt, where
  only those folders and the worktree are writable. On Landlock, Windows
  and in container mode (and where bubblewrap cannot create namespaces)
  they run unconfined, with only the daemon's check for links in `.git`;
  the daemon logs one line at start when that is the case.
- **Hard links** only between files in the folders it may write. Under
  Seatbelt the profile denies `file-link` from anywhere else, and from the
  read-only paths inside those folders; under bubblewrap every writable
  folder is its own mount, and Linux refuses links across mounts.
- Its own **config/cache directory** (for example `~/.claude` for Claude Code),
  so it can keep its login and session files.
- A **private temp directory**, exported as `TMPDIR`. The shared `/tmp` is
  not writable.
- **Read-only** access to the rest of the filesystem, except hidden paths:
  Polyph's own data directory (it holds the device keys), `~/.ssh`, `~/.aws`,
  `~/.gnupg`, `~/.config/gcloud`, `~/.azure`, `~/.kube`, `~/.docker`,
  `~/.netrc`, `~/.git-credentials`, the GitHub CLI's and package
  registries' logins, shell and database histories, browser profiles,
  password stores, and the login folders of the other built-in agents (never
  the agent's own). So OpenCode, which can load skills from `~/.claude`, no
  longer sees them there. The full list is `Policy::default_hidden` in
  `crates/polyph-sandbox/src/lib.rs`.
- **No host IPC.** Agents do not reach your session bus, `systemd --user`,
  keyring, gpg or ssh agents, display servers (X11, Wayland), window
  managers or container engines (`docker.sock`, Podman). The variables
  naming them (`DBUS_SESSION_BUS_ADDRESS`, `DBUS_SYSTEM_BUS_ADDRESS`,
  `XDG_RUNTIME_DIR`, `SSH_AUTH_SOCK`, `GPG_AGENT_INFO`, `DISPLAY`,
  `WAYLAND_DISPLAY`, `SWAYSOCK`, `I3SOCK`, `TMUX`, `DOCKER_HOST`,
  `CONTAINER_HOST`, `NOTIFY_SOCKET`, `WSL_INTEROP`) are removed under
  bubblewrap, Landlock and Seatbelt. How each mechanism does it, and what
  it still allows, is under "Host IPC" below. So an agent cannot push
  with your ssh-agent, sign with gpg, run `docker`, or open apps; Polyph
  pushes and merges for it.
- **Network only through Polyph's proxy.** `HTTP(S)_PROXY` and `ALL_PROXY`
  point at it and `NO_PROXY` is empty, so even local services go through it.
  Allowlisted hosts (the agent's model API, package registries, GitHub, plus
  `[sandbox] allow_hosts` in `polyph.toml`) pass; any other host becomes an
  approval request in the room, routed like every other approval. A host on
  the list passes on ports 80 and 443; write `host:port` to allow another.
  IP addresses and `localhost` pass on any port, for local model servers.
  An allowlist cannot stop everything: an agent can still send what it
  reads to a host you allow, for example in a gist or a model request.

## Mechanisms

| Platform | Mechanism | Files | Network |
|---|---|---|---|
| Linux (preferred) | bubblewrap: read-only root bind, writable binds for the paths above, tmpfs over hidden paths, `/tmp`, `/run` and `/var/run`, new PID, IPC, UTS, session and network namespaces; the forwarding helper applies the seccomp filter and starts in its own session | enforced | the agent's network namespace has only loopback; a helper inside it listens on `127.0.0.1:3128` and forwards to the proxy's Unix socket |
| Linux (no bubblewrap) | Landlock and a seccomp filter (Unix, UDP and raw sockets, `TIOCSTI`/`TIOCLINUX`), applied by a helper that starts in its own session and then runs the agent | writes limited to the paths above; hidden paths cannot be read, though their names can be listed (see below) | TCP connects allowed only to the proxy's port; needs kernel 6.7 (Landlock ABI 4), and agents do not start on older ones |
| macOS | Seatbelt profile run with `sandbox-exec` | writes only to the worktree, writable paths and the agent's own TMPDIR (not the shared `/private/tmp` or `/private/var/folders`); hidden paths denied for reading | outbound only to the proxy's port on localhost |
| Windows | low integrity level, applied by a helper that then runs the agent, inside a job object (the agent and its children die with the helper) | writes only to the worktree, writable paths and the agent's own TMPDIR (labelled low integrity); hidden paths are **not** hidden | proxy variables only; a program that ignores them is not stopped |
| Any (opt-in) | rootless Podman or Docker, `[sandbox] mode = "container"` with an image | only the worktree is mounted | `--network none` plus the proxy helper |

On Windows, network isolation is weaker than on Linux and macOS: the
proxy variables steer well-behaved programs, but a program can open other
connections. Writes are limited by Windows' mandatory integrity control: a
low-integrity process cannot write to ordinary user files, which are medium
integrity. The helper labels the worktree, the configured writable paths
and the agent's TMPDIR low (the label stays on them afterwards, so other
low-integrity programs may write there too). Agents that keep settings in
the user profile need those folders in their `writable` list. Claims,
approvals, the filesystem watcher and review apply as everywhere. Container
mode is the strong option on Windows; AppContainer support is listed in
`STUBS.md`.

### Hidden paths under Landlock

Landlock can only allow, so the helper grants reading everything *beside*
the hidden paths, folder by folder, instead of the whole disk. Two effects:

- A folder that holds a hidden path, such as your home folder, is opened
  entry by entry when the agent starts. A file created directly in it
  later, or replaced there (many editors save that way), cannot be read by
  an agent that is already running. Folders beside it are not affected.
- The names of hidden files can still be listed; their contents cannot be
  read.

bubblewrap has neither limit, and works on older kernels.

### Host IPC

A read-only mount does not stop a program connecting to a Unix socket, so
each mechanism handles IPC separately (SEC-14):

- **bubblewrap**: `/run` and `/var/run` are empty, at the real folder
  each one points to when it is a link (that is where
  `/run/user/<uid>` with the session bus, `systemd --user`, keyring and
  gpg sockets lives, and the system `docker.sock`); links in `/run` to
  folders outside it, such as NixOS's `/run/current-system`, are kept.
  If `/var/run` points at `/` or at a folder holding a writable path, that
  folder is not emptied and the container sockets in it are hidden one by
  one instead. The forwarding helper marks inherited file descriptors above
  2 close-on-exec, detaches from the controlling terminal (`setsid`) and
  applies the same seccomp filter as Landlock (Unix sockets refused except
  stream/seqpacket pairs; `io_uring_setup`, `TIOCSTI` and `TIOCLINUX`
  denied).
  `/tmp` was already empty (X11 and ssh-agent sockets). Container sockets
  elsewhere are hidden: `~/.docker`, `~/.colima`, `~/.rd`, `~/.lima`,
  `~/.orbstack`, Podman machine sockets, `/mnt/wslg`, and whatever
  `DOCKER_HOST` or `CONTAINER_HOST` names. The agent has its own IPC, UTS
  and network namespaces; the last one also separates abstract sockets.
  Still allowed: a Unix socket in any other readable place (for example
  the Nix daemon's socket under `/nix/var`) may remain connectable by path
  depending on what the mechanism can block.
- **Landlock**: the helper detaches from the controlling terminal
  (`setsid`) and applies a seccomp filter that refuses creating Unix
  sockets (`socket(AF_UNIX)`), socket pairs of any type but stream and
  seqpacket (a datagram pair, or a raw one, which Linux turns into a
  datagram pair, can `sendto` any datagram socket by path, such as
  journald's), `io_uring`, and `TIOCSTI`/`TIOCLINUX` ioctls. Inherited file
  descriptors above 2 are closed before the agent starts. Seccomp cannot
  see where a socket connects, so this refuses all Unix sockets, the
  agent's own included. Connected stream pairs (`socketpair`, which Node,
  Python and shells use for pipes) and seqpacket pairs still work. On
  Linux 6.12 and later (Landlock ABI 6) Landlock also refuses abstract
  sockets and signals outside the sandbox. What breaks there: tools that
  open a Unix socket of their own (Python `multiprocessing` managers, test
  servers on a socket path, `git credential-cache`, the fsmonitor daemon),
  user lookups through `sssd` or `nscd`, and 32-bit programs, which are
  ended. Install bubblewrap to avoid all of this. Without seccomp (an
  architecture other than x86_64, aarch64 or riscv64) agents still start,
  the helper says so on stderr, `polyph agents doctor` and `polyph sandbox
  test` say what is left open, and Unix sockets, UDP and raw sockets stay
  reachable. With it, the filter also refuses UDP, raw and every other kind
  of internet socket but plain TCP, which Landlock limits to the proxy, so
  a program that looks up DNS names itself fails; names resolve through the
  proxy.
- **Seatbelt**: the profile starts from `(deny default)`. Allowed: running
  programs (not `/usr/bin/open`, `osascript` or `osacompile`), reading
  everything but hidden paths, the write and hard-link rules above,
  `sysctl` reads, reading preferences, POSIX semaphores and shared memory,
  signals to its own processes, ioctls except on terminals, TCP to the
  proxy, listening on localhost, Unix sockets only in its own temp folder,
  and Mach lookups only to directory services, logging, notifications,
  `cfprefsd`, TLS trust (`SecurityServer`, `trustd`, `ocspd`), network
  settings (`configd`), `networkd`, FSEvents and power management. Not on
  the list: LaunchServices (so a copy of `open` fails too), Apple Events,
  the pasteboard and the window server. DNS lookups do not work inside;
  names resolve through the proxy. The keychain is not closed off:
  `com.apple.SecurityServer` is on the list (for TLS), and tools Apple
  trusts for a keychain item, such as `security`, `git
  credential-osxkeychain` and `docker-credential-osxkeychain`, return
  stored GitHub, git and Docker tokens to the agent without a prompt.
  This stays open until a follow-up change (see `STUBS.md`). The profile is tested
  only on the macOS CI runner; if a tool you rely on fails under it, the
  denial is in Console (`sandboxd`), and the Mach service list is
  `SEATBELT_MACH_SERVICES` in `crates/polyph-sandbox/src/lib.rs`.
- **Windows** (low integrity) and **container mode** are unchanged:
  named pipes and COM servers are not covered on Windows; a container
  mounts only the worktree and the proxy socket.

If no mechanism works, agents do not start. To run agents without a sandbox
anyway (for example inside a disposable VM), set `[sandbox] mode = "off"` in
`polyph.toml`.

## Trusting a project file

`polyph.toml` is read from your own checkout, not from an agent's task
worktree. Its security-relevant sections (`[sandbox]`, `[agents.*]`,
`checks`, `[policy] preset`, `[merge] approval`, `run_checks`, `via` and
`remote`, and `[prices]`) only apply after you run `polyph trust` in the repository.
`polyph trust` shows those sections and asks before it records anything;
`--yes` skips the question for scripts. That records the file's folder and the SHA-256 of its
content in `trusted-projects.json` in Polyph's data directory, outside any
repository, like `direnv allow`. Any edit to the file, including one made by
an agent or a pulled commit, needs another `polyph trust`. Until then those
sections are ignored: agents run in the default sandbox with the built-in
agent definitions, merges wait for a person's approval, tasks merge locally
instead of through a pull request (the task's merge entry says so), the
price table is empty, and the daemon log, the `project_untrusted` event and
`polyph agent start` say what was ignored. A merge whose checks were ignored
fails before anyone is asked to approve it and says to run `polyph trust`,
rather than merging unchecked. Dollar budgets stop the agent until
`polyph trust` is run when the file's prices were ignored, since every turn
would otherwise count as $0. `polyph trust --revoke` removes the record. Other sections, such
as `[planner]`, `[router]` and the rest of `[merge]`, apply without trust.

The daemon refuses to start an agent whose worktree, or one of whose
writable paths, contains Polyph's data directory, or whose worktree lies
inside it, since the agent could then read the device keys or change the
trust record. A path it cannot resolve is refused too. This check compares
resolved paths only: it does not detect bind mounts or Linux casefold
directories that reach the data directory by another name. The first layer
is the sandbox itself, which hides the data directory from every agent
(`Policy::default_hidden`); this check is a second one.

## Autonomy

The sandbox is the outer wall. Inside it, the autonomy preset decides what
needs a human (`[policy] preset` in `polyph.toml`, or `--preset` on
`polyph agent start`):

| Action | `ask-all` | `default` | `auto` |
|---|---|---|---|
| Read inside the worktree | allowed | allowed | allowed |
| Edit a file the agent has claimed | approval | allowed | allowed |
| Edit an unclaimed file | approval | claimed automatically, then allowed | claimed automatically, then allowed |
| Edit a file another agent claimed | refused, naming the holder | refused | refused |
| Polyph MCP tools | approval | allowed | allowed |
| A configured check command (`checks = [...]`) | approval | allowed | allowed |
| Any other command | approval | approval | allowed |
| Anything outside the worktree | approval | approval | approval |
| A host not on the allowlist | approval | approval | approval |
| `git push`, merges | approval | approval | approval |

Check commands must match exactly and may not contain shell operators
(`;`, `&`, `|`, `>`, `<`, `` ` ``, `$`).

Approvals go to the agent's owner first (all of their devices). After two
minutes anyone with the Member role or higher can answer. Viewers never can.
"Approve for this task" remembers the decision for that exact command, path
or host for the rest of the agent's task.

## Plugins

Plugins (`docs/extending.md`) run under the same mechanisms:

- A plugin's **tool server** is started by the agent, inside that agent's
  sandbox, from a copy of the plugin in the agent's private temp directory
  (Polyph's data directory, where plugins are installed, stays hidden). The
  plugin's declared hosts join that agent's allowlist.
- A plugin's **hooks** run in a fresh sandbox per run: a scratch copy of the
  plugin is the only writable directory, the hidden paths above stay
  hidden, and the proxy allows only the hosts the manifest declares and
  refuses everything else without asking. Hooks have a time limit (10 s by
  default, 60 s at most) and a 64 KiB output limit.
