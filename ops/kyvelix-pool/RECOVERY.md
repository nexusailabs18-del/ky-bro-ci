# RESUME — how the pool comes back

## One command

    /workspace/subagents/bootstrap.sh

It is idempotent: starts the supervisor if missing, starts the control endpoint
if missing, and prints the board. Safe to run at any time.

## What survives a restart, and what does not

Survives (all under `/workspace/subagents`, persistent storage):
- the board (`blockers/`), the claim state (`blockers/state.json`), lane ids
- every lane report (`lanes/L*/`), RESULTS.md, LAUNCH.md, BACKLOG.md

Does not survive a full container restart (nothing in the sandbox restarts itself;
there is no cron here):
- the supervisor process, the control endpoint, and any in-flight lane turn.

## Automatic revival (partial)

The always-on host runs `~/kybro_pool_watch.sh` every 10 minutes from cron. It
polls the sandbox control endpoint at
`<sandbox-runtime-url>/status` and, if the
supervisor count is 0, POSTs `/bootstrap` with the token in
`~/.kybro_pool_token`. Log: `/mnt/sharedata/worktrack/pool-watch.log`.

This covers a dead supervisor while the container is alive. It does **not** cover
a full container restart, because the endpoint itself is gone and the host has no
inbound way to start a process inside the sandbox. After a full restart, run
`bootstrap.sh` once; the watchdog resumes controlling from then on.

## After a restart, check for interrupted lanes

A lane interrupted mid-task may hold a blocker whose report is partial. The lease
(`blockers.expire_leases`) returns the item to the board after it expires, so it
is retried rather than lost. Confirm with:

    python3 coord.py status
    python3 -c "import sys;sys.path.insert(0,'.');import blockers;print(blockers.load_blockers().keys())"

## Model

Backlog generation uses `qwen4-35b-a3b-bro` through the LiteLLM proxy on the
always-on host (`127.0.0.1:4000`, NVIDIA build keys). Override with
`QWEN_MODEL=...`; `qwen4-35b-a3b-jit` is the sibling alias.
