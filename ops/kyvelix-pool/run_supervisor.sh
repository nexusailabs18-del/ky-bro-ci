#!/bin/bash
# Keep the supervisor alive across its own crashes.
#
# A container restart still ends this loop -- nothing inside the sandbox can
# survive that (there is no cron, no init, no automation budget left). This only
# removes the failure mode where one bad tick kills the supervisor for good.
cd /workspace/subagents || exit 1
while true; do
    python3 supervise.py >> supervisor.log 2>&1
    rc=$?
    echo "[$(date -u +%FT%TZ)] supervisor exited rc=$rc; restarting in 10s" >> supervisor.log
    sleep 10
done
