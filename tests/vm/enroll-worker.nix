{ pkgs }:
''
    def verify_worker(name="remote"):
        import time
        system = "${pkgs.stdenv.hostPlatform.system}"
        queued = api("POST", f"builders/{name}/probe", {"system":system, "native_system":system, "mode":"native"})
        deadline = time.monotonic() + 330
        while time.monotonic() < deadline:
            rows = api("GET", f"builders/{name}/capabilities")
            proof = next(row for row in rows if row["generation"] == queued["generation"])
            if proof["status"] not in ("queued", "running"):
                assert proof["ready"], proof
                return proof
            time.sleep(0.25)
        raise AssertionError("worker execution probe did not finish")
''
