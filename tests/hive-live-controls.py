"""Exercise the restored Hive controls through the trusted local proxy boundary."""
import hashlib
import http.client
import json
import re
import subprocess
import time
from urllib.parse import parse_qs, urlencode, urlsplit

HEADERS = {"Host": "build.bresilla.com", "Origin": "https://build.bresilla.com",
           "X-Forwarded-Preferred-Username": "bresilla", "X-Forwarded-Groups": "admin"}
cookie = ""
csrf = ""


def request(method, path, values=None, port=8091):
    global cookie, csrf
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=40)
    headers = {**HEADERS, "Cookie": cookie}
    body = None
    if values is not None:
        body = urlencode({**values, "csrf": csrf})
        headers["Content-Type"] = "application/x-www-form-urlencoded"
    conn.request(method, path, body=body, headers=headers)
    response = conn.getresponse()
    text = response.read().decode()
    if response.getheader("Set-Cookie"):
        cookie = response.getheader("Set-Cookie").split(";", 1)[0]
    token = re.search(r'name=csrf value="([a-f0-9]+)"', text)
    if token:
        csrf = token[1]
    status, location = response.status, response.getheader("Location")
    conn.close()
    assert status in (200, 303), f"HTTP {status} for {path}"
    if location:
        flash = parse_qs(urlsplit(location).query).get("m", [""])[0]
        assert not flash.startswith("failed:"), flash
    return text


request("GET", "/-/builders")
before = json.loads(request("GET", "/api/v1/builders", port=8090))
maps = json.loads(request("GET", "/api/v1/systems", port=8090))
assert all(row["builder_name"] == "tron" for row in maps)
machine = next(row for row in before if row["name"] == "tron")
fields = {key: machine[key] for key in ("name", "address", "user", "jobs", "speed")}
fields.update(features=",".join(machine["features"]), enabled="on")
request("POST", "/-/builders/machine", fields)
request("POST", "/-/builders/check", {"name": "tron"})
for _ in range(45):
    text = request("GET", "/-/builders")
    if "reachable" in text:
        break
    time.sleep(1)
else:
    raise AssertionError("builder check did not become reachable")
scan = subprocess.check_output(["ssh-keyscan", "-t", "ed25519", "-T", "10", machine["address"]], stderr=subprocess.DEVNULL).decode()
assert any(" ".join(line.split()[1:3]) == machine["host_key"] for line in scan.splitlines() if not line.startswith("#"))
request("POST", "/-/builders/hostkey", {"name": "tron"})
for row in maps:
    system = row["system"]
    request("POST", "/-/builders/system", {"system": system, "machine": "tron"})
    request("POST", "/-/builders/test", {"system": system})
    for _ in range(150):
        text = request("GET", "/-/builders")
        result = re.search(r"<tr><td><code>" + re.escape(system) + r"</code>.*?</tr>", text, re.S)[0]
        assert "failed:" not in result, result
        if "built on a " in result:
            print(system + ": actual remote test build passed", flush=True)
            break
        time.sleep(1)
    else:
        raise AssertionError("test build timed out: " + system)
after = json.loads(request("GET", "/api/v1/builders", port=8090))
for old, new in zip(before, after):
    for field in ("name", "address", "user", "jobs", "speed", "features", "host_key", "enabled", "systems"):
        assert old[field] == new[field], field
assert maps == json.loads(request("GET", "/api/v1/systems", port=8090))
request("GET", "/-/settings")
assert csrf
paths = ["/var/lib/ci/secrets/attic-token", "/var/lib/ci/secrets/pin-token"]
values = [open(path).read().strip() for path in paths]
digests = [hashlib.sha256(open(path, "rb").read()).digest() for path in paths]
pid = subprocess.check_output(["systemctl", "show", "murosd", "-p", "MainPID", "--value"]).strip()
request("POST", "/-/settings", {"attic-token": values[0]})
for _ in range(60):
    next_pid = subprocess.check_output(["systemctl", "show", "murosd", "-p", "MainPID", "--value"]).strip()
    if next_pid != pid and next_pid != b"0":
        try:
            request("GET", "/health", port=8090)
            break
        except (OSError, AssertionError):
            pass
    time.sleep(1)
else:
    raise AssertionError("settings did not restart the daemon")
assert [hashlib.sha256(open(path, "rb").read()).digest() for path in paths] == digests
text = request("GET", "/-/settings")
assert all(value not in text for value in values)
print("HIVE_LIVE_CONTROLS_OK: builder save/check/key, three system tests, secret preservation and daemon restart", flush=True)
