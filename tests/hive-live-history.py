"""Compare every restored build and attribute with the archived database export."""
import json
import os
import sys
from datetime import datetime

sys.path.insert(0, os.environ["CI_FRONTEND"])
import backend

expected = json.load(open(sys.argv[1]))
count = 0


def millis(value):
    if not value:
        return None
    parsed = datetime.fromisoformat(value)
    return int(parsed.timestamp()) * 1000 + parsed.microsecond // 1000


for entry in expected:
    source = entry["detail"]
    number = source["build"]["number"]
    actual = backend.frontend_api("GET", f'/api/repos/pull_based/{entry["owner"]}/{entry["name"]}/builds/{number}')
    for field in ("number", "branch", "commit_sha", "status", "error", "pr_number", "eval_warnings"):
        assert actual["build"][field] == source["build"][field], (number, field)
    rows = {row["attr"]: row for row in actual["attributes"]}
    assert len(rows) == len(source["attributes"])
    for original in source["attributes"]:
        row = rows[original["attr"]]
        for field in ("attr", "system", "status", "cached", "error"):
            assert row[field] == original[field], (number, original["attr"], field)
        for field in ("started_at", "finished_at"):
            a, b = row[field], original[field]
            assert millis(a) == millis(b), (number, field)
        count += 1
assert len(expected) == 14 and count == 458
print("HIVE_HISTORY_PARITY_OK: 14 original build numbers, 458 attributes, statuses, errors and timestamps")
