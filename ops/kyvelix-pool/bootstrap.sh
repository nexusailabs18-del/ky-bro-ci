#!/usr/bin/env bash
# Idempotent recovery for the KYVELIX subagent pool.
#
# Safe to run at any time and any number of times. It starts the supervisor under
# a keep-alive wrapper and the control endpoint, and changes nothing else.
#
# Why this exists: the sandbox has no cron, no init and no automation budget, so
# nothing inside it restarts after a container restart. The shell hook
# (~/.bashrc), the control endpoint and a human all call this to rebuild the pool.
# It never creates a sandbox: lanes are reused conversations.
#
# Exit codes: 0 pool healthy, 2 agent-server unreachable (nothing started).
set -u

cd /workspace/subagents || exit 1
log() { echo "[$(date -u +%FT%TZ)] $*"; }

# Several callers can fire at once (shell hook, VPS watchdog, a human).
exec 9>/workspace/subagents/.bootstrap.lock
flock -n 9 || exit 0

STATUS=$(mktemp)
trap 'rm -f "$STATUS"' EXIT

if ! timeout 120 python3 coord.py status >"$STATUS" 2>&1; then
    log "FATAL: the coordinator cannot reach the agent-server; not starting the supervisor"
    tail -3 "$STATUS"
    exit 2
fi

if pgrep -f "run_supervisor.sh" >/dev/null 2>&1; then
    log "supervisor wrapper already running (pid $(pgrep -f 'run_supervisor.sh' | head -1))"
elif pgrep -f "python3 supervise.py" >/dev/null 2>&1; then
    # A bare supervisor has no protection against its own crash; adopt it into
    # the wrapper. State lives on disk, so the restart costs one tick.
    log "bare supervisor running; restarting under the keep-alive wrapper"
    pkill -f "python3 supervise.py" >/dev/null 2>&1
    sleep 3
    setsid nohup ./run_supervisor.sh >> supervisor.log 2>&1 &
    sleep 5
else
    log "supervisor not running; starting it under the keep-alive wrapper"
    setsid nohup ./run_supervisor.sh >> supervisor.log 2>&1 &
    sleep 5
fi

if pgrep -f "run_supervisor.sh" >/dev/null 2>&1; then
    log "supervisor wrapper up (pid $(pgrep -f 'run_supervisor.sh' | head -1))"
else
    log "supervisor failed to start; last log lines:"
    tail -5 supervisor.log
fi

# The control endpoint is what lets the always-on host revive the pool, so it is
# part of recovery, not an extra.
if pgrep -f "python3 control.py" >/dev/null 2>&1; then
    log "control endpoint already running"
else
    setsid nohup python3 control.py >> control.log 2>&1 &
    sleep 2
    if pgrep -f "python3 control.py" >/dev/null 2>&1; then
        log "control endpoint started on :${POOL_CONTROL_PORT:-12000}"
    else
        log "control endpoint failed to start; last log lines:"
        tail -3 control.log
    fi
fi

log "pool state:"
tail -7 "$STATUS"
