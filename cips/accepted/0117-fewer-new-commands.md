# CIP-117: fewer-new-commands — two commands that CIP-115 and CIP-116 do not need

Status: **accepted** (2027-01-01). Amends
[CIP-115](0115-host-lifecycle.md) §3.1 and §3.2 and
[CIP-116](0116-blue-green.md) §3.4.

## 1. The problem

Every command is something to learn, document and keep. CIP-115 and CIP-116
add three: `cix handover abort`, `cix activate` and `cix prune`. An existing
command, or cix itself, can do the work of the first two. None of them has
been released, so dropping them now costs nothing.

## 2. Prior work

- **Docker** has no command to start containers after a boot; the daemon does
  it. Old images do pile up there, and `docker image prune` is the chore that
  follows.
- **Kubernetes** keeps the last 10 versions of a deployment by default
  (`revisionHistoryLimit`) and drops older ones by itself. `kubectl rollout
  undo` goes back to the version before, also during a rollout.

## 3. Recommendation

### 3.1 `cix handover abort` becomes `cix rollback`

While a new version waits to take over, "back to the version before" means:
stop the new one and keep the old one. So `cix rollback` does that.

If the new version takes over at that same moment, `rollback` becomes an
ordinary handover back. The operator asked for the old version and gets it
either way. An abort had to refuse in that case.

### 3.2 `cix activate` becomes internal

Only `cix-boot.service` needs it. It stays in the binary, hidden from `--help`
and from the docs, like the other helpers. An operator uses `cix up`.

### 3.3 `cix prune --keep N` stays

Dropping old versions stays something the operator asks for. `cix up` removes
none by itself. The draft proposed to drop the command and let `cix up` keep
the last 10 versions.

### 3.4 What stays

| new name | why an existing place does not fit |
| --- | --- |
| `cix prune --keep N` | removes what a rollback could use, so the operator decides |
| `cix rollback --stop-first` | accepts a gap, so it must be asked for |
| compose `restart`, `limits`, `shm.group`, `loopback` | policy of the host; the item cannot know it |
| compose `handover` with `within` and `retire` | turns on a second instance; the times differ per service |
| `CLAIM loopback` | the maker of the item knows it needs a local service |
| `CIX_INSTANCE`, `CIX_ROLE` | the program must know whether it may take the lease |

## 4. Open questions

None left.

## 5. Decision

Adopted 2027-01-01 (Mathijs): `rollback` replaces `handover abort`, and
`activate` becomes internal. `prune` stays for now, against the draft.

## Changelog

- 2027-01-01: drafted and adopted as CIP-117, with `cix prune` kept.
