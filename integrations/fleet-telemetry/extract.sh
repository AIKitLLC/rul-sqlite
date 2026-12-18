#!/usr/bin/env bash
# Regenerate the anonymised fleet-telemetry extract (issue #84).
# Source: completed GitHub Actions runs of AIKitLLC/rul-sqlite via gh.
# Anonymisation: keeps ONLY workflow, event, conclusion, whole-second
# duration, start date and start hour (UTC). Run id, actor, head SHA,
# branch and URL are never written to the file.
set -euo pipefail
cd "$(dirname "$0")"
gh run list -R AIKitLLC/rul-sqlite --limit 1000 \
  --json name,conclusion,event,createdAt,updatedAt,status | python3 -c "
import json, sys, csv
from datetime import datetime
runs = [r for r in json.load(sys.stdin) if r['status'] == 'completed']
runs.sort(key=lambda x: x['createdAt'])
with open('data/actions_extract_2026-12-18.csv', 'w', newline='') as f:
    w = csv.writer(f)
    w.writerow(['workflow','event','conclusion','duration_s','started_date','started_hour'])
    for r in runs:
        c = datetime.fromisoformat(r['createdAt'].replace('Z','+00:00'))
        u = datetime.fromisoformat(r['updatedAt'].replace('Z','+00:00'))
        w.writerow([r['name'], r['event'], r['conclusion'] or 'none',
                    int((u-c).total_seconds()), c.strftime('%Y-%m-%d'), c.hour])
print(f'{len(runs)} completed runs written')
"
