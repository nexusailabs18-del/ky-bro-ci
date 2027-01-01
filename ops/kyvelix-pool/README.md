# KYVELIX subagent pool

The orchestrator that runs four subagent lanes against this repository. It is not
part of the engine and is never compiled by CI; it is here so the recovery logic
is versioned with the code it drives.

## What it does

Lanes are long-lived agent conversations, each with a disjoint claim on the work
board. The supervisor keeps all four assigned, hands a busy lane its next task
before it finishes, and never creates a new sandbox: a lane is created once and
then fed tasks, which is what keeps the pool inside the daily sandbox budget.

| file | role |
|------|------|
| `supervise.py` | the loop: claims a blocker per lane, dispatches, records done |
| `blockers.py` | the board: parsing, claims with leases, areas, waves |
| `coord.py` | talks to the agent-server (status, dispatch, interrupt) |
| `run_supervisor.sh` | restarts `supervise.py` if it crashes |
| `bootstrap.sh` | idempotent recovery: supervisor + control endpoint, one command |
| `control.py` | `GET /status`, token-gated `POST /bootstrap`, for the external watchdog |
| `qwen.py`, `backlog_writer.py` | backlog generation, with dedupe and a destructive-action guard |

## Recovery, and its hard limit

The sandbox has no cron, no init system and no automation budget, so nothing
inside it restarts itself. What the pool provides:

- `run_supervisor.sh` survives a supervisor **crash**;
- the shell hook in `~/.bashrc` runs `bootstrap.sh` on the first shell opened
  after a **container restart**;
- an always-on host polls `control.py` every ten minutes and bootstraps when the
  supervisor count reaches zero.

A container restart that is never followed by a shell still needs one manual
`bootstrap.sh`. No arrangement inside the sandbox can fix that, because the
process that would do the restarting is the one that died. `RECOVERY.md` has the
detail.

## Secrets

None are committed. The control endpoint reads its token from `control_token`
next to the script, the remote host credentials live outside the repository, and
the agent-server session key is read from the running process at start.
