import importlib.util
import io
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "reconcile.py"
spec = importlib.util.spec_from_file_location("pangolin_reconcile", SCRIPT)
rec = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rec)

HEALTH = {"mode": "tcp", "interval": 30, "unhealthyInterval": 10, "timeout": 5,
          "healthyThreshold": 2, "unhealthyThreshold": 2}


def route(name, sub=None, svc="app"):
    return {"name": f"Kubernetes {name}", "domain": "example.com", "subdomain": sub, "public": True,
            "service": {"namespace": "ns", "name": svc, "port": 80}}


def resource(rid, name, host):
    return {"resourceId": rid, "name": name, "fullDomain": host}


class FakeApi:
    def __init__(self, resources=(), targets=None):
        self.resources = list(resources)
        self.targets = targets or {}
        self.calls = []
        self.fail_on = {}  # (method, path) -> exception

    def __call__(self, method, path, data=None):
        self.calls.append((method, path, data))
        if (method, path) in self.fail_on:
            raise self.fail_on[(method, path)]
        if method == "GET" and path.endswith("/domains"):
            return {"domains": [{"baseDomain": "example.com", "domainId": "d1"}]}
        if method == "GET" and path.endswith("/public-resources"):
            return {"resources": list(self.resources)}
        if method == "GET" and path.endswith("/targets"):
            rid = int(path.split("/")[2])
            return {"targets": self.targets.get(rid, [])}
        if method == "PUT" and path.endswith("/public-resource"):
            host = data["subdomain"] + ".example.com" if data["subdomain"] else "example.com"
            return {"resourceId": 99, "name": data["name"], "fullDomain": host, "http": True}
        if method == "PUT" and path.endswith("/target"):
            return {"targetId": 500}
        return {}

    def mutations(self):
        return [c for c in self.calls if c[0] != "GET"]


def make(routes, fake, **kw):
    config = {"api": "x", "organization": "org", "siteId": 1, "healthCheck": HEALTH, "routes": routes}
    return rec.Reconciler(config, api_fn=fake, service_ip_fn=lambda s: "10.0.0.5", **kw)


def good_target(tid=7):
    return {"targetId": tid, "siteId": 1, "ip": "10.0.0.5", "port": 80, "method": "http"}


def run(r):
    with redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
        return r.run()


class ReconcilerTests(unittest.TestCase):
    def test_create(self):
        fake = FakeApi()
        self.assertTrue(run(make([route("A", "a")], fake)))
        methods = [(m, p) for m, p, _ in fake.mutations()]
        self.assertIn(("PUT", "/org/org/public-resource"), methods)
        self.assertIn(("PUT", "/public-resource/99/target"), methods)
        self.assertIn(("POST", "/target/500"), methods)

    def test_noop_keeps_target_and_does_not_delete(self):
        fake = FakeApi([resource(1, "Kubernetes A", "a.example.com")], {1: [good_target()]})
        self.assertTrue(run(make([route("A", "a")], fake)))
        methods = [m for m, _, _ in fake.mutations()]
        self.assertNotIn("DELETE", methods)
        self.assertNotIn(("PUT", "/org/org/public-resource"), [(m, p) for m, p, _ in fake.mutations()])

    def test_target_change_updates_in_place(self):
        old = {"targetId": 7, "siteId": 1, "ip": "10.9.9.9", "port": 80, "method": "http"}
        fake = FakeApi([resource(1, "Kubernetes A", "a.example.com")], {1: [old]})
        self.assertTrue(run(make([route("A", "a")], fake)))
        muts = fake.mutations()
        self.assertFalse([c for c in muts if c[0] == "DELETE"])
        self.assertFalse([c for c in muts if c[0] == "PUT" and c[1].endswith("/target")])
        update = next(c for c in muts if c[1] == "/target/7")
        self.assertEqual(update[2]["ip"], "10.0.0.5")

    def test_surplus_targets_deleted_after_update(self):
        fake = FakeApi([resource(1, "Kubernetes A", "a.example.com")], {1: [good_target(7), good_target(8)]})
        run(make([route("A", "a")], fake))
        muts = [(m, p) for m, p, _ in fake.mutations()]
        self.assertLess(muts.index(("POST", "/target/7")), muts.index(("DELETE", "/target/8")))

    def test_prune_removed_managed_route(self):
        fake = FakeApi([resource(1, "Kubernetes A", "a.example.com"), resource(2, "Kubernetes B", "b.example.com"),
                        resource(3, "Kubernetes C", "c.example.com")],
                       {1: [good_target()], 2: [good_target()], 3: [good_target()]})
        self.assertTrue(run(make([route("A", "a"), route("B", "b")], fake)))
        deletes = [p for m, p, _ in fake.mutations() if m == "DELETE"]
        self.assertEqual(deletes, ["/public-resource/3"])

    def test_unmanaged_never_deleted(self):
        fake = FakeApi([resource(1, "Kubernetes A", "a.example.com"), resource(2, "Handmade", "hand.example.com"),
                        resource(3, "kubernetes lower", "low.example.com")], {1: [good_target()]})
        self.assertTrue(run(make([route("A", "a")], fake)))
        self.assertEqual([c for c in fake.mutations() if c[0] == "DELETE"], [])

    def test_guard_zero_routes(self):
        fake = FakeApi([resource(1, "Kubernetes A", "a.example.com")])
        self.assertFalse(run(make([], fake)))
        self.assertEqual(fake.mutations(), [])

    def test_guard_too_many_deletes(self):
        res = [resource(i, f"Kubernetes R{i}", f"r{i}.example.com") for i in range(1, 11)]
        fake = FakeApi(res, {1: [good_target()]})
        # keep 5 of 10 -> delete 5 > max 3
        self.assertFalse(run(make([route(f"R{i}", f"r{i}") for i in range(1, 6)], fake)))
        self.assertEqual([c for c in fake.mutations() if c[0] == "DELETE"], [])

    def test_guard_share(self):
        res = [resource(i, f"Kubernetes R{i}", f"r{i}.example.com") for i in range(1, 5)]
        fake = FakeApi(res, {i: [good_target()] for i in range(1, 5)})
        # delete 2 of 4 = 50% -> allowed; delete 3 of 4 = 75% -> blocked
        self.assertTrue(run(make([route("R1", "r1"), route("R2", "r2")], fake)))
        fake = FakeApi(res, {i: [good_target()] for i in range(1, 5)})
        self.assertFalse(run(make([route("R1", "r1")], fake)))
        self.assertEqual([c for c in fake.mutations() if c[0] == "DELETE"], [])

    def test_dry_run_makes_no_mutations(self):
        fake = FakeApi([resource(1, "Kubernetes A", "a.example.com"), resource(3, "Kubernetes C", "c.example.com")],
                       {1: [{"targetId": 7, "siteId": 1, "ip": "10.9.9.9", "port": 80, "method": "http"}]})
        out = io.StringIO()
        with redirect_stdout(out), redirect_stderr(io.StringIO()):
            ok = make([route("A", "a"), route("N", "n")], fake, dry_run=True).run()
        self.assertTrue(ok)
        self.assertEqual(fake.mutations(), [])
        self.assertIn("[dry-run] DELETE /public-resource/3", out.getvalue())
        self.assertIn("[dry-run] PUT /org/org/public-resource", out.getvalue())

    def test_failing_route_still_prunes_and_fails(self):
        fake = FakeApi([resource(1, "Kubernetes A", "a.example.com"), resource(3, "Kubernetes C", "c.example.com")],
                       {1: [good_target()]})
        r = make([route("A", "a")], fake)
        r._service_ip = lambda s: (_ for _ in ()).throw(RuntimeError("k8s down"))
        self.assertFalse(run(r))
        self.assertIn(("DELETE", "/public-resource/3"), [(m, p) for m, p, _ in fake.mutations()])

    def test_create_then_prune_does_not_delete_new_resource(self):
        # The create response must not feed the prune candidates, even if it looks stale.
        fake = FakeApi([resource(1, "Kubernetes A", "a.example.com")], {1: [good_target()]})
        orig = fake.__call__
        def odd(method, path, data=None):
            out = orig(method, path, data)
            if method == "PUT" and path.endswith("/public-resource"):
                # Server-normalised variant: managed name, known domain, but not a desired hostname.
                out["fullDomain"] = "n-normalised.example.com"
            return out
        self.assertTrue(run(make([route("A", "a"), route("N", "n")], odd)))
        self.assertEqual([c for c in fake.mutations() if c[0] == "DELETE"], [])

    def test_hostnames_case_insensitive(self):
        fake = FakeApi([resource(1, "Kubernetes A", "A.Example.COM")], {1: [good_target()]})
        self.assertTrue(run(make([route("A", "a")], fake)))
        self.assertEqual([c for c in fake.mutations() if c[0] == "DELETE" or c[1].endswith("public-resource")], [])

    def test_validate_rejects_uppercase(self):
        bad = {"routes": [{"name": "Kubernetes A", "domain": "Example.com", "subdomain": None}]}
        with self.assertRaises(RuntimeError):
            rec.validate(bad)

    def test_managed_name_without_fulldomain_skipped(self):
        fake = FakeApi([resource(1, "Kubernetes A", "a.example.com"), resource(2, "Kubernetes TCP", None),
                        resource(3, "Kubernetes Foreign", "x.other.org")], {1: [good_target()]})
        self.assertTrue(run(make([route("A", "a")], fake)))
        self.assertEqual([c for c in fake.mutations() if c[0] == "DELETE"], [])

    def test_other_site_target_not_updated_in_place(self):
        foreign = {"targetId": 7, "siteId": 2, "ip": "10.0.0.5", "port": 80, "method": "http"}
        fake = FakeApi([resource(1, "Kubernetes A", "a.example.com")], {1: [foreign]})
        self.assertTrue(run(make([route("A", "a")], fake)))
        muts = [(m, p) for m, p, _ in fake.mutations()]
        self.assertIn(("PUT", "/public-resource/1/target"), muts)
        self.assertNotIn(("POST", "/target/7"), muts)
        self.assertLess(muts.index(("POST", "/target/500")), muts.index(("DELETE", "/target/7")))

    def test_list_failures_abort_without_mutations(self):
        for path in ("/org/org/public-resources", "/org/org/domains"):
            fake = FakeApi([resource(1, "Kubernetes A", "a.example.com")])
            fake.fail_on[("GET", path)] = OSError("boom")
            with self.assertRaises(OSError):
                run(make([route("A", "a")], fake))
            self.assertEqual(fake.mutations(), [])

    def test_delete_failure_midway_continues_and_fails(self):
        res = [resource(i, f"Kubernetes R{i}", f"r{i}.example.com") for i in range(1, 8)]
        fake = FakeApi(res, {i: [good_target()] for i in range(1, 8)})
        fake.fail_on[("DELETE", "/public-resource/5")] = OSError("boom")
        routes = [route(f"R{i}", f"r{i}") for i in (1, 2, 3, 4)]
        self.assertFalse(run(make(routes, fake)))
        deletes = [p for m, p, _ in fake.calls if m == "DELETE"]
        self.assertEqual(deletes, ["/public-resource/5", "/public-resource/6", "/public-resource/7"])

    def test_guard_boundaries(self):
        res = [resource(i, f"Kubernetes R{i}", f"r{i}.example.com") for i in range(1, 9)]
        targets = {i: [good_target()] for i in range(1, 9)}
        # exactly 3 of 8 (37.5%) passes
        fake = FakeApi(res, targets)
        self.assertTrue(run(make([route(f"R{i}", f"r{i}") for i in range(1, 6)], fake)))
        self.assertEqual(len([c for c in fake.mutations() if c[0] == "DELETE"]), 3)
        # 4 of 8 (exactly 50%) is blocked by the count limit
        fake = FakeApi(res, targets)
        self.assertFalse(run(make([route(f"R{i}", f"r{i}") for i in range(1, 5)], fake)))
        self.assertEqual([c for c in fake.mutations() if c[0] == "DELETE"], [])

    def test_invalid_limits_fail_closed(self):
        for env in ({"PRUNE_MAX_DELETES": "abc"}, {"PRUNE_MAX_SHARE": "x"}, {"PRUNE_MAX_DELETES": "-1"},
                    {"PRUNE_MAX_SHARE": "nan"}, {"PRUNE_MAX_SHARE": "1.5"}):
            with self.assertRaises(RuntimeError, msg=env):
                rec.parse_limits(env)
        self.assertEqual(rec.parse_limits({}), (3, 0.5))

    def test_validate_requires_prefix(self):
        bad = {"routes": [{"name": "Nope", "domain": "example.com", "subdomain": None}]}
        with self.assertRaises(RuntimeError):
            rec.validate(bad)

    def test_real_routes_json_valid(self):
        import json
        rec.validate(json.loads((SCRIPT.parent / "routes.json").read_text()))

    def test_service_ip_uses_mocked_k8s_api(self):
        from unittest.mock import patch, MagicMock
        token = MagicMock(); token.read_text.return_value = "tok"
        with patch.object(rec, "Path", return_value=token), \
             patch.object(rec.ssl, "create_default_context"), \
             patch.object(rec, "request", return_value={"spec": {"clusterIP": "10.1.1.1", "ports": [{"port": 80}]}}):
            self.assertEqual(rec.service_ip({"namespace": "n", "name": "s", "port": 80}), "10.1.1.1")
            with self.assertRaises(RuntimeError):
                rec.service_ip({"namespace": "n", "name": "s", "port": 81})


if __name__ == "__main__":
    unittest.main()
