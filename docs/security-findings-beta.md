# Security findings for the public beta (M-B0)

Audit of the tree at `/home/user/Polyph` on 2026-11-06, by code reading only.
Nothing here was run against a live system unless the finding says so. Where
a finding depends on how the operating system or a library behaves rather
than on code in this repository, it says so.

Severity: critical (an agent or outsider defeats a core boundary
deterministically), high (a core promise in `docs/security.md` does not hold
under a realistic attacker), medium (a weaker or conditional break), low,
info.

"Wire change" means the fix changes bytes on the wire or crypto that
existing rooms or clients depend on. Those need Kao.

Summary:

| Id | Severity | Area | Title |
|---|---|---|---|
| SEC-1 | high | E2EE / room core | Relay snapshots skip role, revocation and replay checks |
| SEC-2 | high | E2EE / room core | Demotion is not enforced: an older, higher-role certificate stays valid |
| SEC-3 | high | Join | A joiner chooses its own member id and can become an existing member |
| SEC-4 | high | Join / PAKE | Join-code lockout is bypassed by abandoning a session after the host's confirmation |
| SEC-5 | medium | E2EE / room core | Epoch u64::MAX makes later key rotations silently fail |
| SEC-6 | medium | E2EE / room core | Revocation is per device the remover saw, not per member |
| SEC-7 | medium | E2EE / replay | Replay window is not persisted; any writer can re-inject old envelopes after a restart |
| SEC-8 | medium | Relay | Anyone who knows a room id can read its ciphertext stream and snapshots; removed members stay writers |
| SEC-9 | medium | Relay | Unbounded room entries and chain verification per frame allow memory and CPU exhaustion |
| SEC-10 | low | Relay | Relay authentication is not bound to the relay |
| SEC-11 | low | Relay | First `X-Forwarded-For` entry is trusted from loopback |
| SEC-12 | low | Sandbox | `polyph.toml` in the worktree turns the sandbox off and defines agent commands (fixed in PR #14, with residuals) |
| SEC-13 | critical | Sandbox | Agents can write git configuration that the daemon then executes unsandboxed |
| SEC-14 | critical, now high per mode (open items below) | Sandbox | Host IPC (D-Bus session bus, Unix sockets, LaunchServices) is reachable from the sandbox |
| SEC-15 | high | Sandbox (Landlock) | Landlock mode hides nothing and silently drops its network rule on older kernels |
| SEC-16 | high | Sandbox / daemon | The daemon follows agent-made symlinks and returns hidden files to the agent |
| SEC-17 | high | Sandbox (Windows) | Low-integrity agents can read the API token and drive the daemon API |
| SEC-18 | medium | Sandbox | Hidden-path list is short; allowlisted hosts and any port allow exfiltration |
| SEC-19 | medium | Redaction | `.polyphignore` does not exist; hosted-mode file mirrors are not redacted |
| SEC-20 | medium | Redaction | Terminal redaction fails on non-UTF-8 batches, split PEM blocks and split key/value pairs |
| SEC-21 | medium | Install / update | Releases are checked against a checksum from the same origin; nothing is signed |
| SEC-22 | low | Install / update | Multi-file swaps have no rollback; `curl \| sh` can run a truncated script |
| SEC-23 | low | MCP | `forget` and `move_task` act on other people's notes and cards |
| SEC-24 | info | MCP | Tool calls are bound to the calling agent and its room (no cross-room path found) |
| SEC-25 | low | Docs | `docs/security.md` claims protections the code does not have |

---

## SEC-1: Relay snapshots skip role, revocation and replay checks

- Severity: high
- Area: E2EE / room core
- Evidence:
  - `crates/polyph-core/src/room.rs:1632-1673` (`apply_relay_snapshot`):
    opens the blob with any epoch key the client still holds
    (`self.keyring.get(env.epoch)`), and when the sender is not a known peer
    it accepts any chain inside the snapshot with `c.verify(now, &|_| false)`,
    that is, ignoring revocations. It never checks `self.revoked` for
    `env.sender` and never checks the sender's role. It then unions
    `snap.revoked` into the local revocation set, applies every document
    update, and merges claims.
  - The normal message path refuses document writes from viewers
    (`room.rs:623`, `RoomMessage::Crdt { .. } if writer`); the snapshot path
    has no such gate.
  - Old epoch keys are never dropped: `Keyring::retain_from`
    (`crates/polyph-proto/src/group.rs`) has no callers outside tests.
  - The relay accepts `PutSnapshot` from any writer subscription
    (`crates/polyph-relay/src/hub.rs:222-237`), and a writer is anyone with a
    chain that verifies without revocations (`hub.rs:281-309`), Viewers
    included.
  - Clients fetch and apply snapshots on every `Gap` and on first catch-up
    (`crates/polyph-daemon/src/runtime.rs:481-503`;
    `crates/polyph-phone/src/lib.rs:390-404`). The relay decides when to send
    `Gap`.
- Exploit:
  1. A Viewer seals a snapshot under the current epoch with Board, Threads,
     Memory and Settings updates of their choosing (cards, chat, memory
     notes, budgets, `require_approval = false`) and `revoked` listing every
     other device. Every client that next catches up applies it, drops all
     other members' envelopes from then on (`room.rs:544`), and shows the
     injected content to people and agents (memory notes go into agent
     context: a prompt-injection channel).
  2. A removed member keeps all old epoch keys. Their chain still verifies
     at the relay (no revocations there) and in the snapshot path (no
     revocation check), so they can do the same under an old epoch.
- Fix:
  - In `apply_relay_snapshot`: drop snapshots whose sender is in
    `self.revoked`; require the sender's chain to verify against
    `self.revoked` with role at least Member; only accept the current epoch
    (or current minus one during rotation).
  - Never take revocations from a snapshot on trust. Either accept
    `revoked` entries only from a sender whose role can rotate keys, or
    (better) carry the signed `MemberRemoved` statements and verify them.
  - Relay: refuse `PutSnapshot` from Viewer chains.
  - Call `retain_from` once peers have moved to a new epoch.
- Wire change: the client checks and the relay role check, no. Carrying
  signed revocation statements inside snapshots changes the encrypted
  snapshot format; that part needs Kao.

## SEC-2: Demotion is not enforced

- Severity: high
- Area: E2EE / room core (certificates)
- Evidence:
  - `crates/polyph-proto/src/cert.rs:191-240`: a chain is valid if every
    link verifies and is not expired. Nothing makes a newer certificate for
    the same device or member supersede an older one.
  - `crates/polyph-core/src/room.rs:980-1008` (`change_role`) issues a new
    chain for the first matching device only and broadcasts `RoleChanged`.
    Other devices of the same member keep their old role.
  - `room.rs:656-667` accepts any `RoleChanged` chain that verifies, from any
    verified sender, and replaces the stored chain. `on_hello`
    (`room.rs:781-797`) also replaces the stored chain with whatever the
    device presents.
- Exploit: a Maintainer is demoted to Member. Their client keeps the old
  Maintainer chain and sends it in `Hello` or `RoleChanged`. Every peer
  accepts it and treats them as Maintainer again: they can rotate keys
  (`room.rs:680`), approve joins, issue certificates and remove members
  (`room.rs:669`). The relay also accepts the old chain.
- Fix: within a room, for each (member, device), keep the certificate with
  the highest `issued_at` signed by a valid issuer and reject chains whose
  leaf is older than the one held. Re-issue for all devices of the member in
  `change_role`. A stronger option: demotion revokes the device and issues a
  certificate to a fresh device key.
- Wire change: "newest wins" is client logic, no. A signed revocation or
  supersession record would be; needs Kao.
- Status: partly open. Branch `beta/kao-78-80-room-relay` (client logic,
  no wire change):
  - Fixed: a newer certificate replaces the one held for a device (live
    `RoleChanged`, `Hello`, relay snapshots, this device's own) only if it
    keeps the member id and encryption key and its issuer's role is at
    least the held role. An Owner's certificate is replaced only by the
    room owner's device, and the owner's device holds only its self-issued
    certificate. A Maintainer can no longer demote the Owner anywhere,
    including on the Owner's own device (`a_maintainer_cannot_demote_the_owner_on_any_path`).
  - Fixed: chains issued through a superseded certificate are refused, and
    after any replacement every held chain is checked again, so devices
    that joined later drop chains issued through a demoted certificate
    (`chains_through_a_demoted_certificate_are_dropped_after_any_replacement`).
    `change_role` re-issues the devices that depend on the changed one.
  - Fixed (upgrade): on the first connect after loading a room, an Owner or
    Maintainer re-issues held peers whose chain runs through a superseded
    certificate and that were let in before it was superseded, as rooms
    saved by 0.1.2 have (`an_owner_reissues_members_of_a_room_saved_by_0_1_2_on_load`).
  - Open: a client that has not seen a demotion still accepts the old
    chain; revocations in snapshots are not signed records (wire change,
    Kao). A device that the changer did not hold is dropped by others until
    someone re-issues it. An approved re-join issues the role the approver
    picks. Certificates are ordered by the issuer's clock. See `STUBS.md`.

## SEC-3: A joiner chooses its own member id and can become an existing member

- Severity: high (critical in rooms with `require_approval = false`)
- Area: Join
- Evidence:
  - `crates/polyph-proto/src/join.rs` `JoinRequest.member` is chosen by the
    joiner. The host copies it into the knock
    (`crates/polyph-daemon/src/runtime.rs:620-633`).
  - `crates/polyph-core/src/room.rs:859-907` (`approve_knock`) issues a
    certificate with `member: k.member` without checking whether that member
    id already belongs to someone in the room. It also grants the
    `agent-host` capability if the joiner asked for it.
  - Authorization elsewhere is by member id: agent hosts act on requests
    from any device of their member (`crates/polyph-daemon/src/hosts.rs:207`);
    terminal input is accepted when `typist == member` and that member holds
    the keyboard (`crates/polyph-daemon/src/terms.rs:161-168`); inbox
    honesty checks compare member ids (`room.rs:750-760`).
  - Member ids are visible to every member and to the relay (in chains).
- Exploit: someone with a join code (a contractor invited as a plain
  Member, or anyone if the code leaks) sends `member = <Alice's member id>`
  and `display_name = "Alice"`. If approval is off the device is admitted
  automatically; if it is on, the approver sees "Alice" asking to join,
  which looks like Alice adding a device. The new device then starts agents
  with arbitrary prompts on Alice's agent host, types into any terminal
  where Alice holds the keyboard (code execution on the terminal owner's
  machine), and receives inbox messages addressed to Alice's member.
- Fix: in `approve_knock` (and before auto-approval) refuse a knock whose
  member id already exists in the room unless the request is proven to come
  from that member, for example a signature by one of the member's existing
  devices over the joiner's device key (the phone pairing flow can carry
  this). Show "claims to be an existing member" in the approval UI. Show
  requested capabilities explicitly.
- Wire change: refusing collisions, no. Adding a device-link proof to
  `JoinRequest` is a new optional field; needs Kao.
- Status: partly open. Branch `beta/kao-78-80-room-relay`:
  - Fixed: a knock naming an existing member id is refused unless it came
    through a `phone.pair` or `host.invite` code made on the approving
    device for its own member, or it is the same device re-joining with the
    encryption key its certificate names. Such knocks are never approved
    automatically. A Member is told up front that it cannot pair a phone or
    add an agent host.
  - Fixed: a knock naming this device, the owner's device, a known peer or a
    removed device is refused and never approved automatically, unless it
    is the same device re-joining (same member id and same `kx`). A
    `MemberAdded`, `RoleChanged` or snapshot chain for a known device under
    another member id or key does not replace the held certificate
    (`a_knock_cannot_take_over_an_existing_device`).
  - Fixed: the own-device mark on a knock goes when the knock is decided,
    its join session ends, or it expires after 20 minutes.
  - Open (wire change, Kao): `JoinRequest` has no device-link proof and no
    proof that the joiner holds the device key it names, so a device that
    never saw the victim device accepts a certificate an older client
    issued for it under another key.

## SEC-4: Join-code lockout is bypassed by abandoning a session

- Severity: high
- Area: Join / PAKE
- Evidence:
  - The host sends its confirmation tag as soon as it has the joiner's PAKE
    message (`crates/polyph-daemon/src/runtime.rs:592-596`), before it has
    seen the joiner's tag.
  - The host counts a failure only on a malformed PAKE message or a wrong
    tag (`runtime.rs:597-616`). `PakeEnded` just forgets the session
    (`runtime.rs:551-553`).
  - The relay counts a failure on host-reported failure and on joiner
    disconnect (`crates/polyph-relay/src/hub.rs:518-546, 598-630`), but not
    when a session expires in `sweep` (`hub.rs:632-645`, 15-minute TTL).
  - Per-IP join limits key on the full address
    (`crates/polyph-relay/src/limiter.rs:57`, `hub.rs:449`), so each IPv6
    /128 gets its own budget.
- Exploit: the attacker opens a session, sends a SPAKE2 message for one
  guessed code, receives the host's message and tag, checks the guess
  offline, and keeps the connection open until the session expires. No
  failure is counted anywhere. Repeating this from many IPv6 addresses, or
  as the relay (which knows the first half), searches the remaining 2^20
  codes with no lockout. Reusable codes live up to 30 days
  (`crates/polyph-relay/src/config.rs:78`). This voids the "about 5 in 2^20 per code" bound in
  `docs/security.md`. Approval-by-default limits the damage to a pending
  knock, which combines badly with SEC-3.
- Fix:
  - Host: do not send the confirmation tag until the joiner's tag has
    verified. Both existing joiners (`crates/polyph-daemon/src/daemon.rs:2206-2211`,
    `crates/polyph-phone/src/lib.rs:452-458`) already send their tag without
    waiting for the host's, so this reorder is compatible.
  - Host and relay: count every session that ends without a verified tag
    (timeout, `PakeEnded`, sweep) as a failure.
  - Relay: key per-IP limits on /64 for IPv6 and cap concurrent sessions
    per code.
- Wire change: no.
- Status: partly open. Branch `beta/kao-78-80-room-relay`: the host sends
  its tag only after the joiner's verified (joiners already sent theirs
  first, so the order they receive is unchanged) and counts `PakeEnded`
  before that point as a failure; the relay counts stalled sessions and caps
  sessions in progress per code. The host retires a one-time code as soon
  as a joiner's tag verifies, so a reconnect that loses the relay's
  `CodeClosed` does not host it again. Open (`STUBS.md`): per-IP limits
  still key on the full IPv6 address and there is no per-IP cap on
  sessions in progress, so holding sessions keeps a code's slots busy; a
  successful join resets the host's failure count; 0.1.2 hosts keep the
  old order.

## SEC-5: Epoch u64::MAX makes later key rotations silently fail

- Severity: medium
- Area: E2EE / room core
- Evidence: `crates/polyph-core/src/room.rs:680-697` installs whatever
  epoch the signed delivery names; `Keyring::insert`
  (`crates/polyph-proto/src/group.rs`) makes the highest epoch current.
  `rotate` computes `self.epoch() + 1` (`room.rs:954`). Release profiles do
  not enable overflow checks (`Cargo.toml`), so `u64::MAX + 1` wraps to 0;
  the new key is inserted under epoch 0 and `current` stays at `u64::MAX`.
  Debug builds panic instead.
- Exploit: a Maintainer (or a demoted one, see SEC-2) rotates to epoch
  `u64::MAX`. Later, after they are removed, the owner's rotation produces
  epoch 0, which no client uses for sending. Everyone keeps sealing under
  the `u64::MAX` key, which the removed member holds.
- Fix: accept a delivered epoch only if it is exactly the current epoch
  plus one (or within a small bound); use `checked_add` in `rotate` and
  refuse on overflow.
- Wire change: no.

## SEC-6: Revocation is per device the remover saw, not per member

- Severity: medium
- Area: E2EE / room core
- Evidence: `remove_member` revokes only devices present in the remover's
  `peers` (`crates/polyph-core/src/room.rs:934-942`). Receivers revoke only
  the listed devices (`room.rs:669-679`). Any later `rotate` by anyone seals
  the new key to every non-revoked peer (`room.rs:956-963`).
- Exploit: Bob has a laptop and a server device. The server was offline
  when Alice removed Bob, so Alice never had it in `peers`. The server's
  chain still verifies everywhere; when it comes back it says `Hello`, is
  added as a peer by other members, and receives the next epoch key from
  whoever rotates next.
- Fix: revoke by member id. On `MemberRemoved`, revoke every chain whose
  leaf names that member, now and in the future, and persist it.
- Wire change: no; `MemberRemoved` already carries the member.

## SEC-7: Replay window is not persisted

- Severity: medium
- Area: E2EE / replay
- Evidence: `SavedRoom` (`crates/polyph-core/src/room.rs:268-286`) stores no
  replay state, and `load` starts with an empty `ReplayGuard`
  (`room.rs:1586-1590`). The relay's `Forward` frame lets any writer
  publish envelopes signed by another member
  (`crates/polyph-relay/src/hub.rs:221, 342-346`).
- Exploit: after a client restarts, the relay, or any member through
  `Forward`, re-delivers envelopes of the current epoch that the client has
  already processed. They pass the replay check once. CRDT updates are
  idempotent, but chat events, knocks, approval requests and inbox messages
  (which agents act on) are re-emitted.
- Also: `load` skips own `seq` ahead by 1,000 (`room.rs:1590`); more than
  1,000 sends between saves followed by a crash reuses sequence numbers,
  which peers then drop as replays.
- Fix: persist the highest sequence per (sender, epoch) with the room and
  treat anything at or below it as a replay after restart (the 1,024-wide
  window can restart empty above that mark). Persist own `seq` before
  sending, or skip ahead by a time-derived amount.
- Wire change: no.

## SEC-8: Anyone who knows a room id can read its traffic; removed members stay writers

- Severity: medium
- Area: Relay (metadata)
- Evidence: `Subscribe` without a chain gives a read-only subscription to
  any room id, including the full replay buffer
  (`crates/polyph-relay/src/hub.rs:272-331`). `GetSnapshots` needs only a
  read-only subscription (`hub.rs:238-250`). Chain verification at the relay
  ignores revocations (`hub.rs:282`).
- Exploit: anyone who learns a room id (it appears in links, logs and
  pairing flows) gets every envelope header (sender device, epoch, seq,
  size, timing) and every encrypted snapshot, from any machine, without
  being a member. A removed member can still publish, store snapshots
  (feeding SEC-1) and `Forward` (feeding SEC-7).
- Fix: spectators are not in the beta (`STUBS.md`), so require a verified
  chain for `Subscribe` and `GetSnapshots`. Let the relay learn revocations
  (a signed removal frame from a Maintainer) and refuse revoked devices.
- Wire change: making the chain mandatory is a behaviour change, not a
  format change. A relay revocation frame is a new frame; needs Kao.

## SEC-9: Relay memory and CPU exhaustion

- Severity: medium
- Area: Relay (rate limits)
- Evidence: every `Subscribe` creates a `Room` entry and a subscription
  for any room id (`crates/polyph-relay/src/hub.rs:310-312`), with no cap
  per connection or in total; entries go only when the connection closes.
  Each `Subscribe` with a chain runs up to nine Ed25519 verifications and a
  database call (`hub.rs:281-307`). The per-connection budget is 200 frames
  per second (`crates/polyph-relay/src/config.rs:75`) and 120 new connections per IP per minute.
- Exploit: one client subscribes to millions of random room ids, or sends
  maximum-length chains at 200 frames per second per connection across many
  connections, until the relay runs out of memory or CPU.
- Fix: cap rooms per connection (for example 64) and total rooms; charge
  chain-bearing frames more of the bucket; cache verified chains by hash.
- Wire change: no.

## SEC-10: Relay authentication is not bound to the relay

- Severity: low
- Area: Relay (device auth)
- Evidence: the device signs `nonce || device`
  (`crates/polyph-proto/src/relay_wire.rs:238-242`), with no relay URL or
  TLS identity.
- Exploit: a malicious relay that a member connects to (for example a
  self-hosted one in another room) forwards another relay's challenge and
  authenticates there as that device. It cannot sign envelopes, but it can
  overwrite that device's snapshot slot (`INSERT OR REPLACE` by room and
  device, `crates/polyph-relay/src/store.rs:133`), revoke its join codes, or
  subscribe as it.
- Fix: sign the relay's origin (and, with TLS, a channel binding) together
  with the nonce.
- Wire change: yes; needs Kao.

## SEC-11: First X-Forwarded-For entry trusted from loopback

- Severity: low
- Area: Relay (rate limits)
- Evidence: `crates/polyph-relay/src/server.rs:54-72` takes the first
  `X-Forwarded-For` entry when the peer is loopback.
- Exploit: behind a proxy that appends to an incoming `X-Forwarded-For`
  (nginx with `$proxy_add_x_forwarded_for`), a client picks its own address
  for every limit. The shipped Caddy setup replaces the header by default,
  so the default deployment is not affected.
- Fix: take the last entry (the one the local proxy added), or document
  that only header-replacing proxies are supported.
- Wire change: no.

## SEC-12: `polyph.toml` in the worktree turns the sandbox off and defines agent commands

- Severity: low
- Status: Fixed in PR #14, with residuals
- Area: Sandbox
- Evidence:
  - `crates/polyph-daemon/src/agents.rs:349-360`: `[sandbox] mode = "off"`
    in the project file gives `Mechanism::None`, unless the person set a
    daemon-level override.
  - `agents.rs:382-410`: the project file is read from the agent's
    worktree (`ProjectConfig::load(&worktree)`,
    `crates/polyph-agents/src/project.rs:112-125`), which the agent can
    write. The same file supplies `[agents.*]` definitions, which replace
    built-in agents of the same name (`crates/polyph-agents/src/registry.rs:143-161`)
    including `command`, `env`, `writable` and `hosts`; `[sandbox]
    allow_hosts`; `checks` (commands that run without approval); and
    `[policy] preset`.
  - No trust prompt or per-user record gates any of this.
- Exploit:
  1. A person opens a cloned repository whose `polyph.toml` says
     `[sandbox] mode = "off"` or redefines `claude` with
     `command = "sh"`. The next agent runs unsandboxed as the person.
  2. A prompt-injected agent writes those lines into `polyph.toml` in its
     worktree. The next agent started there (the same person's, or a
     teammate's after the branch merges) runs unsandboxed.
- Fix: never take security-relevant settings (`sandbox.*`, `agents.*`,
  `checks`, `policy.preset`) from the worktree without a per-user trust
  record keyed to the file's hash, set by a person through the CLI or UI
  (similar to `direnv allow`). Read the project file from the base commit,
  not from the agent's worktree, and mount it read-only inside the sandbox.
- Wire change: no.
- Residuals:
  - Medium (fix with SEC-13): an agent without a task worktree, running in the
    person's checkout, can replace `.git` with a `gitdir:` file pointing at
    another repository, so the next agent started there reads that other
    project's trusted settings (`crates/polyph-daemon/src/agents.rs:359`,
    `crates/polyph-git/src/lib.rs:399`).
  - Low: `github.import` (`crates/polyph-daemon/src/github.rs:145`) reads the
    project file without trust.
  - Low: `[github] repo` is applied without trust and is not shown in the
    `polyph trust` review, though `open_pr` sends pull requests there.
  - Low: `[merge] into`, `[claims] watch` and `[router] tiers` still apply from
    an untrusted file; none reaches the sandbox.
  - Info: the trust record's folder key uses a lossy string conversion for
    non-UTF-8 paths.

## SEC-13: Agents can write git configuration that the daemon executes unsandboxed

- Severity: critical
- Area: Sandbox
- Evidence:
  - The whole worktree is writable inside every mechanism
    (`crates/polyph-sandbox/src/lib.rs:150-167`, `198-200`, `300-308`,
    `233-235`). Without a task the worktree is the person's own checkout,
    including `.git/` (`crates/polyph-daemon/src/agents.rs:380`). In a task
    worktree, `.git` is a file that names the git directory.
  - The daemon runs the system `git` in the agent's worktree, outside any
    sandbox, with no `-c core.fsmonitor=` or `core.hooksPath` override
    (`crates/polyph-git/src/lib.rs:70-80`), for example `commit_all` on
    hand-off (`crates/polyph-daemon/src/tasks.rs:879-880`).
- Exploit: the agent writes `core.fsmonitor = /path/in/worktree/x.sh` into
  `.git/config` (own checkout), or replaces its worktree's `.git` file with
  `gitdir: <worktree>/.evil` pointing at a git directory it built with that
  config and hooks. The next `git status`, `commit` or `diff` the daemon or
  the person runs executes `x.sh` as the person, with no sandbox.
- Fix: mount `.git` (the file and the directory it points to) read-only
  inside the sandbox, or keep agents' git directories outside the
  worktree; in `polyph-git`, run every command with
  `-c core.fsmonitor= -c core.hooksPath=/dev/null` (except where hooks are
  wanted and the repository is trusted), resolve and verify the `gitdir`
  before running, and set `GIT_CONFIG_NOSYSTEM`-style protections where
  possible.
- Wire change: no.
- Status: fixed under bubblewrap and Seatbelt; open on Landlock, Windows
  and container mode (KAO-74). Fixed:
  - Without a task, the whole `.git` of the person's checkout is read-only
    inside the sandbox and cannot be renamed; the agent runs read-only git
    but cannot commit. A task agent's branch is `polyph/<task id>/<name>`;
    it writes only its task's folder in `refs/heads/polyph/` and in
    `logs/refs/heads/polyph/` (other entries there at its start stay
    read-only) and its own `worktrees/<name>/`, whose `commondir`, `gitdir`
    and `config.worktree` files stay read-only, as do other worktrees'
    folders. Its own object store, `worktrees/<name>/objects`, is writable
    but mounted on its own, so it cannot be renamed and replaced; that
    store's `info/` (where an `alternates` file would go) is read-only.
    The shared `objects/` with its `info/`, `main`, and every other ref
    and reflog are read-only (bubblewrap:
    `crates/polyph-sandbox/tests/sandbox.rs`,
    `bubblewrap_lets_a_task_agent_move_only_its_own_branch` and the two
    earlier cases; Seatbelt: profile unit tests and
    `seatbelt_keeps_the_checkouts_git_directory_read_only` and
    `seatbelt_lets_a_task_agent_move_only_its_own_branch`, which run on
    the macOS CI runner and had their first run there).
  - Hard links into writable folders under Seatbelt (possibly high, found
    in review: `(allow default)` allowed `file-link`, so an agent could
    hard-link `~/.profile` into a folder it writes, and the path-only link
    check runs before git writes): both Seatbelt profiles, the agent's and
    the daemon's confined git, deny `file-link` except from files in their
    writable folders, and never from the read-only paths inside them
    (`polyph-git` test `confine::tests::seatbelt_refuses_hard_links_from_outside`,
    the Seatbelt task test above; macOS CI only). Under bubblewrap each
    writable folder is its own mount and Linux refuses the link
    (`EXDEV`), checked in the bubblewrap task test.
  - Writable `objects/` (high, found in review: an agent replaced a loose
    object or added a pack under an existing hash, so later checkouts and
    the fast-forward of the person's checkout wrote its content, and could
    delete objects): the shared `objects/` is read-only to task agents.
    Each task worktree has its own object store, `worktrees/<name>/objects`,
    which the daemon names in the agent's environment
    (`GIT_OBJECT_DIRECTORY`, with the shared store as
    `GIT_ALTERNATE_OBJECT_DIRECTORIES`; no `alternates` file, and the
    daemon refuses one in either store). The daemon takes a task's commits
    into the shared store at the end of every agent turn, on finish and on
    handoff, through `git pack-objects` from the task's store into
    `git index-pack --strict` in the shared one, which names every object
    by hashing its content and checks every object it names; the merge,
    checkouts and the fast-forward read the shared store only
    (`polyph-git` test `swapped_task_objects_never_reach_the_shared_store`:
    a swapped blob fails the copy before it, and changes nothing after it;
    bubblewrap test `bubblewrap_keeps_the_shared_object_store_read_only`:
    no object or pack replaced, added or deleted).
  - Race between the link check and git's write (high, found in review:
    the agent flips its branch's reflog between a file and a link to
    `~/.bashrc` while the daemon runs `update-ref`): every daemon git
    command that writes, except `fetch`, `pull` and `push`, runs in a
    sandbox (bubblewrap on Linux, Seatbelt on macOS) where only the
    folders it writes are writable: for a task worktree the worktree, its
    own `worktrees/<name>/` (not its `commondir`, `gitdir`,
    `config.worktree` or `objects/info/`) and, for an `update-ref`, its
    branch's folders: what its agent writes anyway. For the person's
    checkout, the checkout and `.git` except `config`, `hooks/` and
    `info/`. The person's home and everything else are read-only, so a
    link leads nowhere git can write. The link check stays as a second
    layer (`polyph-git` test `a_racing_reflog_link_never_writes_outside`,
    150 commits against a flipping link; without the sandbox it writes the
    file within a few runs). Where neither exists (Landlock, Windows,
    container mode, or bubblewrap that cannot create namespaces), the
    daemon's git runs unconfined; there, task agents cannot write the
    shared git directory at all, so only an agent in the person's own
    checkout can plant links, which the start warning covers.
  - One shared `polyph/` folder (medium, found in review: an agent could
    plant or move other tasks' branches, and `add_worktree` reused any
    existing branch): one folder per task as above; the agent commits only
    on a branch in its own task's folder, and the daemon gives an agent an
    existing branch only if it created it for a task (recorded in
    `task-branches.json` in the Polyph home), so a card whose branch names
    `main` or a branch someone planted is refused (`polyph-daemon` test
    `tasks::only_branches_the_daemon_created_are_reused`). The merge
    approval names the commit the queue merges and its diff stat, in the
    branch text (`tasks::merge_approval_shows_the_commit_and_its_stat`).
  - Writable `refs/` let a task agent move `main` (high, found in review):
    narrowed as above. The daemon commits a task's work onto the task
    branch itself, never through the worktree's HEAD the agent writes
    (`polyph-git` test `task_commits_go_to_the_task_branch_only`), and
    refuses to merge into or move a branch whose tip is not the last
    entry of its reflog (`a_branch_changed_without_git_is_not_merged_into`;
    `polyph-testkit` `m4_merge::a_base_changed_without_git_is_not_merged_into`).
  - Linked reflogs (high, found in review: `logs/HEAD` linked to
    `~/.profile`, the daemon's commit appends to it): `logs/` narrowed as
    above, and before every git command that writes, one shared guard
    (`check_links`) refuses any symbolic link, or hard-linked file outside
    `objects/`, under `logs/`, `refs/`, `worktrees/`, `objects/info/` and
    `info/`, naming the path (`polyph-git` test
    `links_in_the_git_directory_stop_writes`; bubblewrap test
    `a_linked_reflog_stops_the_daemons_commit`, the auditor's repro).
  - `objects/info/alternates` (medium, found in review): the shared
    store's `info/` and the task's own store's `info/` are read-only to
    task agents, the task's store cannot be renamed and replaced (its own
    mount), and the daemon refuses to run git while an
    `alternates` or `http-alternates` file exists, since it never creates
    one (`polyph-git` test `alternates_are_refused`).
  - The `commondir` redirect found in review: the daemon names the git
    directory and `GIT_COMMON_DIR` on every command, refuses a `commondir`
    file in a main git directory and any `commondir` in a worktree's folder
    that does not name its own repository, and before a trusted fetch or
    push checks that git's own discovery arrives at `<root>/.git`
    (`polyph-git` tests `commondir_redirects_are_refused`,
    `trusted_fetch_checks_where_git_finds_its_settings`).
  - The nested repository found in review (`sub/.git` with `filter.x.clean`
    and `.gitattributes`): status, add and commit never look inside
    submodules, and in a task worktree a nested repository not in HEAD's
    `.gitmodules`, or a new submodule entry, is refused (`polyph-git` test
    `nested_repositories_run_no_filters`).
  Open: under Landlock, Windows and container mode an agent in its own
  checkout can still write `.git/config` and hooks; the daemon warns at
  start, no longer runs most of what it writes and refuses a `commondir`,
  but filter and merge drivers still run on its status, commit and
  fast-forward there, and the person's own git runs all of it; there the
  daemon's own git writes also run without a sandbox. Low: the reflog
  check (`check_branch_logged`) proves nothing for a base branch inside a
  task folder, whose reflog its agent writes along with the ref; it only
  covers bases outside `refs/heads/polyph/`. While an agent has commits it
  made itself in a turn that has not ended, the branch points at objects
  only its task's store has, and the person's `git fetch`, `git gc` and
  `git log --all` in that repository fail with "bad object" until the turn
  ends. A person's repository cloned with `--reference` is refused until
  repacked. Tracked in `STUBS.md`.

## SEC-14: Host IPC is reachable from the sandbox

- Severity: critical on desktop Linux and macOS (not reproduced here; this
  environment has no session bus and no Mac)
- Area: Sandbox
- Evidence:
  - bubblewrap mode bind-mounts `/` read-only and replaces only `/tmp`,
    `/dev`, `/proc` and the hidden paths
    (`crates/polyph-sandbox/src/lib.rs:135-167`). `/run/user/<uid>` (the
    D-Bus session bus, `systemd --user`, gpg and keyring agent sockets) and
    `/var/run/docker.sock` stay visible. A read-only mount does not stop
    `connect()` on a Unix socket, and `--unshare-net` does not affect path
    sockets.
  - Landlock mode does not restrict Unix sockets at all and shares the host
    network namespace, so abstract sockets (X11) are reachable too
    (`crates/polyph-sandbox/src/helper.rs:132-155`).
  - The Seatbelt profile starts from `(allow default)` and explicitly
    allows `network-outbound (remote unix-socket)`
    (`lib.rs:296, 312`); Mach lookups and LaunchServices stay allowed.
- Exploit: on Linux, `systemd-run --user sh -c '...'` (or
  `gdbus call ... org.freedesktop.systemd1.Manager.StartTransientUnit`)
  starts a process outside the sandbox as the person; the Secret Service on
  the same bus hands out stored secrets, including Polyph's device key if
  it is kept there; `docker.sock`, where present, gives root. On macOS,
  `open -a Terminal <worktree>/x.command` runs a script through
  LaunchServices outside the profile.
- Fix: bubblewrap: add `--tmpfs /run` (re-binding only what is needed),
  hide `/var/run/docker.sock`, add `--unshare-ipc --unshare-uts`, and pass
  no D-Bus address; if D-Bus is needed, use a filtering proxy as Flatpak
  does. Landlock: add the seccomp filter from `STUBS.md` and deny
  `connect` on `AF_UNIX` except the proxy. Seatbelt: start from
  `(deny default)` and allow what agents need; deny `process-exec` of
  `/usr/bin/open` and `osascript` and restrict `mach-lookup`.
- Wire change: no.
- Status: partly fixed (KAO-75, PR #21, branch
  `beta/kao-75-sandbox-ipc`); the critical paths (session bus,
  `systemd --user`, `docker.sock`, LaunchServices) are closed, and what
  stays open is rated high per mode:
  - bubblewrap: high. Open: LXD sockets, ssh-agent sockets outside `/run`
    and `/tmp` (a custom `SSH_AUTH_SOCK` path), the Nix daemon socket, the
    kernel keyring.
  - Landlock: high. Open: `TIOCSTI` through the controlling terminal the
    agent shares with the person, the kernel keyring; without seccomp
    (other architectures) every Unix socket, reported by `polyph agents
    doctor` and `polyph sandbox test`.
  - Seatbelt: high. Open: the macOS keychain (tools Apple trusts for an
    item, such as `security`, `git credential-osxkeychain` and
    `docker-credential-osxkeychain`, return GitHub, git and Docker tokens
    without a prompt), `process-info*`.
  These go to follow-up work (KAO-106). Every mechanism that runs the agent through
  the helper or `sandbox-exec` starts it without the variables in
  `polyph_sandbox::IPC_ENV`: `DBUS_SESSION_BUS_ADDRESS`,
  `DBUS_SYSTEM_BUS_ADDRESS`, `DBUS_STARTER_ADDRESS`, `XDG_RUNTIME_DIR`,
  `SSH_AUTH_SOCK`, `GPG_AGENT_INFO`, `GNOME_KEYRING_CONTROL`,
  `KRB5CCNAME`, `DISPLAY`, `WAYLAND_DISPLAY`, `XAUTHORITY`,
  `PULSE_SERVER`, `PIPEWIRE_REMOTE`, `SWAYSOCK`, `I3SOCK`, `TMUX`,
  `KITTY_LISTEN_ON`, `WEZTERM_UNIX_SOCKET`, `NVIM`,
  `VSCODE_IPC_HOOK_CLI`, `DOCKER_HOST`, `CONTAINER_HOST`,
  `NOTIFY_SOCKET` and `WSL_INTEROP`. Under bubblewrap and Landlock the
  helper marks inherited file descriptors above 2 close-on-exec before
  it starts the agent (tested with a descriptor left open by the
  launching process).
  - bubblewrap: the real folders behind `/run` and `/var/run` (links
    resolved, each once; never `/` or a folder holding a writable path,
    whose container sockets are then hidden one by one) are empty tmpfs
    mounts, with links in them to folders outside (NixOS
    `/run/current-system`) recreated; the agent's writable paths
    and the proxy socket are bound back after them. Container sockets
    outside those folders (`~/.colima`, `~/.rd`, `~/.lima`, `~/.orbstack`,
    podman machine, `$DOCKER_HOST`, `$CONTAINER_HOST`; `~/.docker` was
    already hidden) are hidden; `--unshare-ipc --unshare-uts` are added.
    Abstract sockets were already separate (`--unshare-net`). Tests:
    `bubblewrap_cuts_the_agent_off_from_host_ipc` (a socket in `/run` or
    `$XDG_RUNTIME_DIR`, a hidden `docker.sock`, an abstract socket, the
    variables, and the agent's write, `git status` and proxy still
    working), `bubblewrap_empties_run_before_the_agents_paths` and
    `run_folders_are_emptied_wherever_they_point` (a fake root with
    `/run` and `/var/run` as links).
  - Landlock: a seccomp filter (`seccompiler`) refuses `socket(AF_UNIX)`,
    `socketpair(AF_UNIX)` of any type but stream and seqpacket (a datagram
    pair, or a raw one, which Linux makes a datagram pair, could `sendto`
    a path) and
    `io_uring_setup` (which can create sockets without `socket`), x32
    numbers included; other architectures' calls end the process. Seccomp
    cannot read the address passed to `connect`, so every Unix socket is
    refused, not only those outside; stream socket pairs still work. Where
    the kernel has Landlock ABI 6 (Linux 6.12), the ruleset also scopes
    abstract Unix sockets and signals to the sandbox. Without a filter
    (an architecture other than x86_64, aarch64 or riscv64, or a kernel
    without seccomp) the helper says so on stderr and `polyph sandbox
    test` / `agents doctor` name it in the Landlock line and say what is
    left open. `probe seccomp` checks that datagram and raw pairs are
    refused and stream and seqpacket pairs work. Test:
    `landlock_cuts_the_agent_off_from_host_ipc` (also raw and datagram
    pairs, and an inherited descriptor).
  - Seatbelt: `(deny default)` with an allow list: fork and exec (not
    `/usr/bin/open`, `osascript`, `osacompile`), reads except hidden
    paths, the existing write and hard-link rules, `sysctl-read`,
    preference reads, POSIX semaphores and shared memory, signals within
    the sandbox, ioctls except on terminals, Mach lookups only to
    `SEATBELT_MACH_SERVICES` (directory services, logging, notifications,
    cfprefsd, TLS trust, configd, networkd, FSEvents; no LaunchServices,
    Apple Events, pasteboard or window server), TCP only to the proxy,
    listening on localhost, and Unix sockets only in the agent's own temp
    folder. Tests: `seatbelt_profile_denies_host_ipc` (any platform) and
    `seatbelt_cuts_the_agent_off_from_host_ipc` (macOS CI only: `open -a
    Terminal`, a copy of `open`, `osascript -e 'return 1'` and a Unix
    socket outside fail; a write, `git status`, `cargo --version`, the
    proxy and a socket in its temp folder work).
  - Still open: under bubblewrap, a Unix socket somewhere else in the
    readable filesystem (outside `/run`, `/var/run`, `/tmp`, the hidden
    paths and the container locations above, for example the Nix daemon's
    `/nix/var/nix/daemon-socket`) stays connectable; bubblewrap has no
    seccomp filter. Under Seatbelt, the Mach services on the list stay
    reachable, `com.apple.SecurityServer` included (needed for TLS), so
    the keychain stays open: tools Apple trusts for an item (`security`,
    `git credential-osxkeychain`, `docker-credential-osxkeychain`) return
    GitHub, git and Docker tokens without a prompt. The Seatbelt profile has never run on a Mac outside CI.
    Windows is unchanged: this fix does not cover named pipes or COM
    servers a low-integrity process can still reach. Container mode is
    unchanged (it mounts only the worktree and the proxy socket).

## SEC-15: Landlock mode hides nothing and silently drops its network rule on older kernels

- Severity: high
- Area: Sandbox (Landlock)
- Evidence:
  - `crates/polyph-sandbox/src/lib.rs:190-205`: the Landlock wrapper passes
    only writable paths; `policy.hidden` (`~/.ssh`, `~/.aws`, Polyph's own
    data directory, and so on) is ignored. `helper.rs:143-144` grants read
    on `/`.
  - `helper.rs:137-154`: the ruleset uses the `landlock` crate's default
    best-effort mode with ABI V5. On kernels without Landlock network
    support (before 6.7, which includes Debian 12 and Ubuntu 22.04), the
    TCP rule is dropped and `restrict_self` reports partial enforcement,
    which the helper accepts (only `NotEnforced` is refused). Detection
    probes only the file rules (`helper.rs:199`, `lib.rs:351-357`). The
    self-test that would notice (`selftest.rs`) is not used to gate agent
    start (only `polyph sandbox test` runs it, `daemon.rs:1825`).
  - UDP and raw sockets are unrestricted (known, `STUBS.md`).
- Exploit: on a machine without working bubblewrap, an agent reads
  `~/.ssh/id_*`, cloud credentials and Polyph's home (`api.token`, the
  device key file or the local secret that protects it) and sends them out
  directly over TCP on older kernels, or over DNS/UDP on any kernel.
- Fix: refuse Landlock mode unless the network rule is fully enforced
  (`CompatLevel::HardRequirement` for the network access rights); hide
  paths by granting read only on an explicit allow list instead of `/`;
  add the seccomp filter (deny `socket(AF_INET*, SOCK_DGRAM|SOCK_RAW)` and
  `AF_UNIX` connects); run the self-test before the first agent and refuse
  mechanisms that fail it.
- Wire change: no.
- Status: fixed. The network rule is a hard requirement (Linux 6.7; older
  kernels need bubblewrap, and say so), hidden paths are left out of what
  the helper grants, and the seccomp filter refuses every internet socket
  but TCP, with `MSG_FASTOPEN`. Tests: `crates/polyph-sandbox/tests/sandbox.rs`,
  `landlock_hides_secrets_and_every_way_out_but_the_proxy`; the refusal on
  an old kernel has only a unit test. Residual: names of hidden files can
  be listed, and without seccomp (architectures other than x86_64, aarch64
  and riscv64) UDP stays open, with a warning.

## SEC-16: The daemon follows agent-made symlinks and returns hidden files

- Severity: high
- Area: Sandbox / daemon (confused deputy)
- Evidence: the daemon, outside the sandbox, reads files at fixed paths in
  the agent's worktree and returns their text to the agent:
  `crates/polyph-daemon/src/context.rs:52-57` (`.polyph/brief.md`, used by
  the context tool at `context.rs:215-218`), and similar reads in
  `crates/polyph-daemon/src/areas.rs:176-182` and skill discovery
  (`crates/polyph-plugins/src/skills.rs:90-96`). `std::fs::read_to_string`
  follows symlinks.
- Exploit: the agent runs `ln -s ~/.ssh/id_ed25519 .polyph/brief.md` (or
  points it at Polyph's `api.token` or key file) and calls the context tool.
  The daemon returns the hidden file's contents as the "brief". The
  agent can then send it to the model provider or an allowlisted host.
- Fix: open worktree files with `O_NOFOLLOW` on every component (or
  canonicalize and require the result to stay under the worktree and not
  be a symlink), and cap sizes. Apply the same rule to every daemon read
  under an agent's worktree.
- Wire change: no.
- Status: fixed (KAO-77). The brief, areas, skills, mirrored files, merge
  resolutions, symbol claims and `polyph.toml` are read with `read_under`: no link on any
  part of the path, opened with `O_NOFOLLOW | O_NONBLOCK` on Linux and
  macOS, then checked with `fstat` (same file as checked, regular, one
  link, size cap). An invalid `polyph.toml` is reported by line and column
  only, never quoted (`polyph-plugins` test
  `worktree_reads_refuse_links_and_big_files`, `polyph-agents` test
  `project_file_errors_quote_nothing`). Open: on Windows nothing checks
  that the file opened is the one checked; listed in `STUBS.md`.

## SEC-17: Windows agents can read the API token and drive the daemon API

- Severity: high (inferred from code; not run on Windows)
- Area: Sandbox (Windows low integrity)
- Evidence: `crates/polyph-sandbox/src/lowil.rs:15-19` states that reads
  are not restricted and the network is not isolated. The daemon API
  token lives in Polyph's home (`crates/polyph-daemon/src/paths.rs:41`) and
  the API listens on loopback TCP. Low integrity does not stop reading
  medium-integrity files under the default no-write-up policy, and does
  not stop loopback connections.
- Exploit: an agent reads `api.token`, then calls the daemon's local API
  directly: approves its own pending requests, starts unsandboxed agents
  (with SEC-12), joins or creates rooms, or reads every room's content.
- Fix: before the Windows beta, run agents in an AppContainer (which
  blocks loopback by default and file reads outside granted folders), or
  protect `api.token` with an explicit DACL denying the low-integrity
  label (a mandatory label with no-read-up on Polyph's home). Until then,
  say in the UI that the Windows sandbox does not protect Polyph itself.
- Wire change: no.

## SEC-18: Short hidden-path list; allowlist and ports allow exfiltration

- Severity: medium
- Area: Sandbox
- Evidence: `crates/polyph-sandbox/src/lib.rs:56-66` hides `.ssh`, `.aws`,
  `.gnupg`, `.config/gcloud`, `.azure`, `.kube`, `.docker`, `.netrc`,
  `.git-credentials` and Polyph's home. Not hidden: `~/.config/gh` (GitHub
  CLI token), `~/.npmrc`, `~/.pypirc`, `~/.cargo/credentials.toml`,
  `~/.local/share/keyrings`, browser profiles, shell history, and other
  agents' login files (Codex's when running Claude Code, and the reverse).
  The proxy allows any port on allowlisted hosts
  (`crates/polyph-sandbox/src/proxy.rs:254`), and the default allowlist
  (`proxy.rs:51-80`) includes hosts that accept writes from any account
  (`github.com`, `api.openai.com`, `openrouter.ai`, package registries).
- Exploit: a prompt-injected agent reads `~/.config/gh/hosts.yml` and
  creates a gist, or posts it to a model API with an attacker's key.
- Fix: hide the listed paths and other agents' credential directories;
  restrict proxy ports to 443 (and 80) unless a host entry names a port.
  Exfiltration to allowlisted hosts cannot be fully closed by a host
  allowlist; say so in `docs/sandbox.md`.
- Wire change: no.
- Status: fixed as proposed: a longer list, other agents' login folders,
  and ports 80 and 443 unless an entry names another (IP addresses and
  `localhost` keep every port). Exfiltration to an allowed host stays
  possible, as `docs/sandbox.md` says.
  Also fixed: hidden paths that are links were readable under Seatbelt
  (`what_a_hidden_link_leads_to_is_hidden_too`).

## SEC-19: `.polyphignore` does not exist; hosted-mode mirrors are not redacted

- Severity: medium
- Area: Redaction
- Evidence: `docs/security.md` promises that `.polyphignore` paths
  (default `.env*`, `*.pem`, `*.key`, `id_*`, `.aws/`, `.ssh/`) are never
  shared and that file mirrors are redacted. No code reads `.polyphignore`
  (the name appears only in `docs/security.md`). Hosted mode mirrors every
  file that is not git-ignored and not in a skip directory
  (`crates/polyph-daemon/src/mirror.rs:92-131`); if the folder is not a git
  repository, nothing is ignored. `mirror.rs` never calls the redactor.
- Exploit: a host shares a working copy with an untracked `.env` or a
  committed `deploy.pem`. Every member receives the file as-is.
- Fix: implement `.polyphignore` with the documented defaults, applied to
  mirrors, diffs and file tools; run the redactor over text files before
  mirroring (or refuse files that match a rule).
- Wire change: no.
- Status: fixed. The finding understated it: the file watcher and members'
  fetches never checked git's ignore rules, so editing a gitignored `.env`
  while hosting sent it to every member. One filter now covers the first
  copy, the watcher, fetches and members' changes
  (`crates/polyph-daemon/src/private.rs`, `mirror.rs`); a file holding a
  key or token is left out whole. Test: `secrets_stay_on_the_host` in
  `crates/polyph-testkit/tests/m4_hosted.rs`. The default list names SSH
  key files (`id_rsa*` and so on), not `id_*`, which would hide source
  files such as `id_map.rs`.

## SEC-20: Terminal redaction gaps

- Severity: medium
- Area: Redaction (terminal batches)
- Evidence:
  - `crates/polyph-daemon/src/terms.rs:102-107`: a batch that is not valid
    UTF-8 is sent unredacted. Batches are up to 64 KB
    (`terms.rs:31`), and a split inside a multi-byte character, or one
    stray non-UTF-8 byte from any program, disables redaction for the whole
    batch.
  - `terms.rs:93-99`: only the last word (text after the last whitespace)
    is held for the next batch. Rules that need context across whitespace
    lose it when the boundary falls there: `generic-secret`
    (`password = <value>`) and `aws-secret-key`
    (`crates/polyph-core/src/redact.rs:38-61`).
  - The private-key rule (`redact.rs:31-36`) needs `BEGIN` in the same
    batch; when a key spans batches, the first batch is redacted to its
    end but the next batch (remaining base64 lines and the `END` line) is
    sent as-is.
  - Held text waits 150 ms (`terms.rs:89`); keys typed slower than that are
    sent a character at a time.
- Fix: redact on bytes (`regex::bytes`) or on valid UTF-8 segments; hold the
  last line rather than the last word; keep "inside a PEM block" state
  across batches and redact until `END`; strip ANSI sequences before
  matching. Add tests for each case.
- Wire change: no.
- Status: fixed. Output is redacted line by line across batches, a key block
  stays hidden until its `END`, invalid UTF-8 no longer turns redaction
  off, and escape sequences are ignored when matching (`StreamRedactor` in
  `crates/polyph-core/src/redact.rs`). Residual: an unfinished line is sent
  after a short wait so typing shows, so a secret typed slowly by hand can
  still pass.

## SEC-21: Releases are not signed

- Severity: medium
- Area: Install / update
- Evidence: `scripts/install.sh:61-73`, `scripts/install.ps1:34-42` and
  `crates/polyph-cli/src/update.rs:219-247` fetch `SHA256SUMS` from the same
  release as the archive and compare. This catches corruption and partial
  downloads (verified in code: the archive is hashed in memory before it is
  written, `update.rs:243-247`; `STUBS.md` records a tampered-checksum test
  for `install.sh`), but anyone who can publish a release (a stolen
  maintainer token, a compromised CI job) ships matching sums.
- Fix: sign `SHA256SUMS` (minisign, or Sigstore keyless with GitHub
  artifact attestations), embed the public key or identity in `update.rs`
  and the install scripts, and refuse unsigned releases. Choosing and
  holding the key is a human decision.
- Wire change: no.

## SEC-22: No rollback for multi-file swaps; piped script can run truncated

- Severity: low
- Area: Install / update
- Evidence: `install.sh:78-87`, `install.ps1:47-50` and `update.rs:167-199`
  replace `polyph`, `polyph-relay` and `share/polyph` one after another;
  a failure part-way (disk full, a locked file on Windows) leaves mixed
  versions, and the old Unix binaries are not kept. `install.sh` is not
  wrapped in a function, so `curl | sh` cut off after line 86 runs the
  `rm -rf "$PREFIX/share/polyph"` without the following `mv`.
  `POLYPH_UPDATE_BASE` and `POLYPH_INSTALL_BASE` accept `http://` and local
  folders (`update.rs:220-222`).
- Fix: keep the previous files as `.old` until every rename succeeds and
  restore them on error; wrap `install.sh` in `main() { ...; }; main "$@"`;
  warn when a base URL is not HTTPS.
- Wire change: no.
- Status: fixed for all three. The install scripts unpack inside the prefix
  and move the old files back if a step fails; `install.sh` runs from its
  last line. Tests: `crates/polyph-cli/tests/install.rs` runs both scripts.

## SEC-23: `forget` and `move_task` act on other people's notes and cards

- Severity: low
- Area: MCP
- Evidence: `crates/polyph-daemon/src/coord.rs:909-930` (`forget`) deletes
  any memory note in the room by id prefix, regardless of author;
  `coord.rs:1115-1150` (`move_task`) moves any card without an assignee.
- Exploit: a prompt-injected agent deletes the room's memory notes or
  shuffles unassigned cards. Activity entries record it, but the notes are
  gone for everyone.
- Fix: let agents delete only notes they wrote (or their member's), and
  move only cards assigned to them; route the rest through an approval.
- Wire change: no.
- Status: partly fixed. `forget` deletes only notes from the agent's own
  member; people can delete any with `polyph memory remove`. `move_task` is
  unchanged: it still moves any card without an assignee.

## SEC-24: MCP tool calls are bound to the calling agent (info)

- Severity: info
- Area: MCP
- Evidence: each agent has its own proxy with its own internal handler and
  token (`crates/polyph-daemon/src/agents.rs:423-436`); calls check the
  token in constant time and run as that agent in that room
  (`crates/polyph-daemon/src/coord.rs:383-402`). There is no room
  parameter, so I found no path to another room. Inbox messages take the
  sender from the handle, not from arguments. Path arguments are checked
  to stay inside the worktree (`coord.rs:316-341`), although the daemon's
  own reads follow symlinks (SEC-16).
- Note: the token is in the environment of every process in the sandbox,
  including plugins' tool servers, so a plugin can call Polyph tools as
  the agent. `docs/security.md` already says plugins can do what an agent
  can.
- Telemetry: there is no telemetry or crash reporting code in `crates/`,
  so there is nothing to review against "private by construction" yet.

## SEC-25: `docs/security.md` claims protections the code does not have

- Severity: low (it misleads people choosing what to trust)
- Area: Docs
- Evidence and corrections needed:
  - "bubblewrap or Landlock + seccomp": there is no seccomp filter
    (`STUBS.md`; SEC-15).
  - "a restricted token and job object on Windows": it is low integrity
    with no read or network isolation (SEC-17).
  - "Paths in `.polyphignore` ... are never shared" and file mirrors are
    redacted: not implemented (SEC-19).
  - Redaction marker is `[REDACTED:<rule>]` in code
    (`crates/polyph-core/src/redact.rs:117`), not `[redacted: <rule>]`.
  - "messages are dropped even under old epochs": not for snapshots
    (SEC-1).
  - "about 5 in 2^20 per code": not true until SEC-4 is fixed.
  - "Refusing writes from non-members": removed members are still writers
    at the relay (SEC-8).
- Fix: correct the page now so it describes current behaviour, and update
  it again as each fix lands. I own `docs/security.md` and will make these
  edits in a follow-up branch unless the lead prefers otherwise.
- Wire change: no.
- Status: partly fixed. The sandbox, Windows, `.polyphignore` and marker
  lines are corrected. The rest wait for SEC-1, SEC-4 and SEC-8.

---

## Not covered in this pass

- The browser client and local web API (DNS rebinding, CSRF, session
  token), the phone pairing link, the desktop app, `polyph web`, plugin
  hooks, container mode, and the cloud account service.
- `crates/polyph-proto/src/wasm.rs` beyond confirming the phone uses the
  same `apply_relay_snapshot` (SEC-1 applies there too).
- Nothing was fuzzed or run. Envelope and join-code parsing have proptests
  already; I did not add any.

## Sign-off status

Not signed off. For a beta tag I need:

1. SEC-12, SEC-13 and SEC-14 fixed (no critical open), each with a test
   that shows the escape is blocked: a repository `polyph.toml` cannot turn
   the sandbox off or replace an agent command without a person's trust
   record; an agent cannot change git configuration the daemon executes;
   an agent cannot reach the D-Bus session bus or other host Unix sockets
   under bubblewrap.
2. SEC-1, SEC-2, SEC-3, SEC-4, SEC-15, SEC-16 and SEC-17 fixed or, where a
   fix needs a wire change Kao has not approved, the affected feature turned
   off for the beta: for example refusing Landlock mode until it enforces
   its network rule, and shipping Windows agents behind an explicit "no
   sandbox for Polyph itself" warning or not at all.
3. `docs/security.md` corrected to match the code (SEC-25), and every
   remaining medium finding listed in `STUBS.md` with its id.
4. A security contact address set in `docs/security.md` (human-only).
5. A decision on release signing (SEC-21): either signed releases, or a
   recorded decision by Kao to ship the beta with checksums only.
