"""Synthetic tests. No holdout data, credentials or live object store required."""
from __future__ import annotations

import contextlib
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from scripts import bench_messy_streets as messy
from scripts import bench_enrich as enrich
from scripts import benchmark_evidence as evidence
from scripts import eval_scorecard as gate
from scripts import publish_r2 as legacy
from scripts import publish_txg_r2 as publisher


def report(engine: str, pct: int) -> str:
    return f"""## Paper Table 4
| Geocoder | GH6 (±0.6 km) |
|---|---|
| {engine} | {pct}.0% |
## Paper Table 5
| Geocoder | Gold Low-Div GH6 |
|---|---|
| {engine} | {pct}.0% |
## Full Gold Tier
| Metric | Value |
|---|---|
| Geohash 6 | {pct}.0% |
"""


class GateTests(unittest.TestCase):
    def test_software_exception_is_limited_to_initial_v093_tag_push(self):
        hook = Path(__file__).resolve().parents[2] / ".githooks" / "pre-push"
        with tempfile.TemporaryDirectory() as tmp:
            fake = Path(tmp) / "python3"
            fake.write_text('#!/bin/sh\necho "$@"\n')
            fake.chmod(0o755)
            exact = "refs/tags/v0.9.3"
            refs = [
                (exact, exact, "0"), (exact, exact, "b"),
                (exact, "refs/tags/v0.9.4", "0"), ("refs/heads/main", exact, "0"),
                ("refs/heads/v0.9.3", "refs/heads/v0.9.3", "0"),
            ]
            lines = "".join(f"{src} {'a'*40} {dst} {oid*40}\n" for src, dst, oid in refs)
            output = subprocess.check_output(
                ["bash", str(hook)], input=lines, text=True,
                env={**os.environ, "PATH": tmp + os.pathsep + os.environ["PATH"]},
            ).splitlines()
            self.assertIn("--release-ref " + exact, output[0])
            self.assertTrue(all("--release-ref" not in line for line in output[1:]))
            self.assertTrue(all("--check --require-evidence --base-ref origin/main" in line for line in output))

    def test_monthly_timezone_regression_blocks_refresh(self):
        with contextlib.ExitStack() as stack:
            stack.enter_context(patch.object(sys, "argv", ["bench", "--check-monthly"]))
            stack.enter_context(patch.object(enrich, "curated_tz_edge_cases",
                                             return_value=[{"id": 1, "expected_tzs": {"UTC"}}]))
            stack.enter_context(patch.object(enrich, "sample_holdout_points", return_value=[]))
            stack.enter_context(patch.object(enrich, "eval_timezone_pair", return_value={
                "id": 1, "sqlite_winter": {"tzid": "UTC"}, "txg": {"tzid": "Europe/Paris"},
            }))
            stack.enter_context(patch.object(enrich, "eval_geoip", return_value={
                "ok": True, "pub_found": (1, 1), "priv_ok": (1, 1), "total": 2,
            }))
            with self.assertRaisesRegex(SystemExit, "REGRESSION"):
                enrich.main()

    def test_legacy_skip_requires_matching_checksum(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(subprocess, "run") as run:
            pack = Path(tmp) / "pack.zst"
            pack.write_bytes(b"pack")
            checksum = evidence.sha256_file(pack)
            args = (pack, "bucket", "key", "endpoint", "immutable", "application/zstd", {}, checksum)
            run.return_value = subprocess.CompletedProcess([], 0, stdout="4")
            self.assertFalse(legacy.upload_one(*args)[2])
            self.assertIn(f"sha256={checksum}", run.call_args.args[0])
            run.return_value = subprocess.CompletedProcess([], 0, stdout=checksum)
            self.assertTrue(legacy.upload_one(*args)[2])

    def test_pushed_tree_without_the_ignored_lockfile(self):
        # CI has the source and receipt, but no local build or Cargo.lock.
        with tempfile.TemporaryDirectory() as tmp, patch.object(evidence, "ROOT", Path(tmp)):
            root = Path(tmp)
            source = root / "crates/engine/src/lib.rs"
            source.parent.mkdir(parents=True)
            source.write_text("fn example() {}")
            (root / "Cargo.toml").touch()
            (root / "eval").mkdir()
            report = root / "eval/report.md"
            report.write_text("synthetic")
            sources = {p.relative_to(root).as_posix(): evidence.sha256_file(p)
                       for p in (root / "Cargo.toml", source)}
            sources["Cargo.lock"] = "a" * 64
            (root / evidence.RECEIPT).write_text(json.dumps({
                "reports": {report.name: evidence.sha256_file(report)},
                "source": evidence.digest(sources), "lock": sources["Cargo.lock"],
                "release": "b" * 64, "binary": "c" * 64,
            }))

            def git(*args):
                return subprocess.check_output(["git", *args], cwd=root, text=True).strip()

            git("init", "-q")
            git("add", ".")
            original = git("write-tree")
            source.write_text("fn changed() {}")
            git("add", ".")
            evidence.check_receipt({report.name}, original)
            with self.assertRaisesRegex(ValueError, "Sources or reports"):
                evidence.check_receipt({report.name}, git("write-tree"))

    def test_messy_never_falls_back_to_sqlite(self):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            legacy = folder / messy.SQLITE_REPORT.name
            txg = folder / messy.DEFAULT_REPORT.name
            legacy.write_text(report("SQLite", 100))
            for wrong in ("", report("SQLite", 100), report("texspace (TXG v3)", 100)):
                if wrong:
                    txg.write_text(wrong)
                _, scores = gate.collect_reports(folder)
                self.assertTrue(all(v is None for k, v in scores.items() if k.startswith("messy_")))
            txg.write_text(report("**texspace (TXG v4)**", 0))
            _, scores = gate.collect_reports(folder)
            for key in ["messy_t4_gh6_pct", "messy_t5_gold_low_gh6_pct", "messy_gold_10k_gh6_pct"]:
                self.assertEqual(scores[key], 0.0)

    def test_empty_or_nonfinite_floors_fail(self):
        self.assertTrue(gate.evaluate_floors({}, {})[0])
        floors = {"metrics": {"m": {"direction": "higher", "floor": float("nan")}}}
        self.assertTrue(gate.evaluate_floors(floors, {"m": 1})[0])

    def test_missing_historical_ref_fails(self):
        with patch.object(subprocess, "run", return_value=subprocess.CompletedProcess([], 128)):
            self.assertTrue(gate.check_history(Path("eval/benchmark_floors.json"), {}, "missing"))

    def test_floor_cannot_be_redirected_to_another_suite(self):
        old = {"metrics": {"m": {"report": "a.md", "direction": "higher", "floor": 80}}}
        new = {"metrics": {"m": {"report": "b.md", "direction": "higher", "floor": 80}}}
        with patch.object(subprocess, "run", return_value=subprocess.CompletedProcess([], 0, json.dumps(old))):
            errors = gate.check_history(Path("eval/benchmark_floors.json"), new, "origin/main")
        self.assertIn("CHANGED REPORT", errors[0])

    def test_commit_reads_all_inputs_from_git_and_fails_on_a_missing_report(self):
        oid = "a" * 40
        txg = report("texspace (TXG v4)", 100)
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / messy.DEFAULT_REPORT.name).write_text(txg)
            md, _ = gate.collect_reports(Path(tmp))
        tree = {
            "eval/txg_messy_streets_report.md": txg,
            "eval/benchmark_floors.json": json.dumps({
                "metrics": {"messy_t4_gh6_pct": {"direction": "higher", "floor": 90}}
            }),
            "eval/COMPETITOR_SCORECARD.md": md,
        }

        def show(command, **kwargs):
            self.assertEqual(command[:2], ["git", "show"])
            revision, path = command[2].split(":", 1)
            self.assertEqual(revision, oid)
            return subprocess.CompletedProcess(command, 0 if path in tree else 128, tree.get(path, ""))

        with contextlib.ExitStack() as stack:
            stack.enter_context(patch.object(sys, "argv", ["gate", "--check", "--commit", oid]))
            stack.enter_context(patch.object(subprocess, "run", side_effect=show))
            stack.enter_context(contextlib.redirect_stdout(io.StringIO()))
            stack.enter_context(contextlib.redirect_stderr(io.StringIO()))
            stack.enter_context(patch.object(Path, "read_text", side_effect=AssertionError("read working tree")))
            gate.main()
            del tree["eval/txg_messy_streets_report.md"]
            with self.assertRaises(SystemExit) as exc:
                gate.main()
            self.assertEqual(exc.exception.code, 1)

    def test_pre_push_checks_each_object_and_skips_deletions(self):
        hook = Path(__file__).resolve().parents[2] / ".githooks" / "pre-push"
        with tempfile.TemporaryDirectory() as tmp:
            # Exercise Git's hook protocol without contacting a remote. Even
            # a child that drains stdin must not swallow the remaining refs.
            fake = Path(tmp) / "python3"
            fake.write_text('#!/bin/sh\necho "$@"\ncat >/dev/null\n')
            fake.chmod(0o755)
            refs = "".join(f"refs/heads/{x} {x * 40} refs/heads/{x} {'0' * 40}\n" for x in "a0b")
            proc = subprocess.run(
                ["bash", str(hook)], input=refs, capture_output=True, text=True, check=True,
                env={**os.environ, "PATH": tmp + os.pathsep + os.environ["PATH"]},
            )
            self.assertEqual(proc.stdout.splitlines(), [
                f"scripts/eval_scorecard.py --check --require-evidence --base-ref origin/main --commit {x * 40}" for x in "ab"
            ])

    def test_history_detects_past_weakening_on_main(self):
        def floors(score):
            return {"metrics": {"example": {"direction": "higher", "floor": score}}}
        responses = [
            subprocess.CompletedProcess([], 0, json.dumps(floors(80))),
            subprocess.CompletedProcess([], 0, "latest\nprevious\n"),
            subprocess.CompletedProcess([], 0, json.dumps(floors(90))),
        ]
        with patch.object(subprocess, "run", side_effect=responses):
            errors = gate.check_history(Path("eval/benchmark_floors.json"), floors(80), "origin/main")
        self.assertIn("WEAKENED FLOOR", errors[0])


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name).resolve()
        self.src = root / "data"
        (self.src / "shards").mkdir(parents=True)
        (self.src / "layers").mkdir()
        for rel, magic in (("router.txg", b"TXGR\4"), ("shards/local.txg", b"TXGS\4"),
                           ("tz.txg", b"TXGZ\1"), ("layers/example.txg", b"TXGL\1")):
            (self.src / rel).write_bytes(magic + bytes(5) + b"\1" + bytes(53))
        self.binary = root / "texspace"
        self.binary.write_bytes(b"test binary")
        (root / "eval").mkdir()
        for path in ("Cargo.lock", "Cargo.toml"):
            (root / path).touch()
        self.report = root / "eval" / "report.md"
        floors = {"metrics": {"example": {"report": self.report.name}}}
        (root / "eval" / "benchmark_floors.json").write_text(json.dumps(floors))
        stack = contextlib.ExitStack()
        self.addCleanup(stack.close)
        stack.enter_context(patch.multiple(evidence, ROOT=root, RECORDS=root / "evidence"))
        stack.enter_context(patch.object(publisher, "ROOT", root))
        stack.enter_context(patch.dict(os.environ, {
            "TEXSPACE_BENCH_EVIDENCE": "1",
            "R2_ENDPOINT": "test", "R2_BUCKET": "test", "R2_ACCESS_KEY_ID": "test", "R2_SECRET_ACCESS_KEY": "test",
        }, clear=True))
        stack.enter_context(contextlib.redirect_stdout(io.StringIO()))
        stack.enter_context(contextlib.redirect_stderr(io.StringIO()))
        stack.enter_context(patch.object(sys, "argv", ["publish", "--src", str(self.src), "--bin", str(self.binary)]))
        self.gate = stack.enter_context(patch.object(subprocess, "run"))
        self.upload = stack.enter_context(patch.object(publisher, "upload_one", side_effect=self.send))

    def send(self, path, bucket, key, endpoint, env, content_type, cache_control):
        return key, path.stat().st_size, 0

    def benchmark(self):
        evidence.prepare(self.src, self.binary)
        finish = evidence.start_run(self.report, self.src, self.binary)
        self.report.write_text("synthetic metrics")
        finish()
        receipt = evidence.verify(self.src, self.binary, evidence.archive_index(self.src))
        (evidence.ROOT / evidence.RECEIPT).write_text(json.dumps(receipt))

    def test_portable_record_binds_source_and_reports(self):
        self.benchmark()
        names = {self.report.name}
        evidence.check_receipt(names)
        for path in (self.report, evidence.ROOT / "Cargo.toml"):
            original = path.read_bytes()
            path.write_bytes(original + b"changed")
            with self.assertRaisesRegex(ValueError, "Sources or reports"):
                evidence.check_receipt(names)
            path.write_bytes(original)

    def test_local_release_must_match_portable_record(self):
        self.benchmark()
        path = evidence.ROOT / evidence.RECEIPT
        receipt = json.loads(path.read_text())
        receipt["release"] = "a" * 64
        path.write_text(json.dumps(receipt))
        with self.assertRaises(SystemExit):
            publisher.main()
        self.upload.assert_not_called()

    def test_mobile_and_offline_packs_match_manifest_and_benchmark(self):
        self.benchmark()
        pack = self.src / "sample.db.zst"
        pack.write_bytes(b"pack")
        row = {"path": pack.name, "compressed_bytes": 4, "sha256": evidence.sha256_file(pack)}
        for entries in ({"packs": [row]}, {"shards": {"sample": {"core": row}}}):
            mf = {"release": "v1", "benchmark_sha256": evidence.sha256_file(evidence.ROOT / evidence.RECEIPT),
                  **entries}
            files = {pack.name: pack}
            self.assertEqual(evidence.check_staged_packs(mf, "v1", files)[pack.name], row["sha256"])
            pack.write_bytes(b"diff")
            with self.assertRaises(ValueError):
                evidence.check_staged_packs(mf, "v1", files)
            pack.write_bytes(b"pack")
            with self.assertRaises(ValueError):
                evidence.check_staged_packs(mf, "v2", files)

    def test_messy_defaults_and_engine_mismatch(self):
        self.assertEqual(messy.report_target(self.src, None), (messy.DEFAULT_REPORT, "texspace (TXG v4)"))
        with self.assertRaises(ValueError):
            messy.report_target(self.src, messy.SQLITE_REPORT)
        with self.assertRaises(ValueError):
            messy.report_target(self.src.parent, messy.DEFAULT_REPORT)

    def test_gate_failure_blocks_upload(self):
        self.gate.side_effect = subprocess.CalledProcessError(1, "gate")
        with self.assertRaises(subprocess.CalledProcessError):
            publisher.main()
        self.upload.assert_not_called()

    def test_rejects_missing_shard(self):
        (self.src / "shards" / "local.txg").unlink()
        with self.assertRaises(ValueError):
            evidence.archive_files(self.src)

    def test_failed_upload_leaves_old_pointer_intact(self):
        self.benchmark()
        self.upload.side_effect = OSError("upload failed")
        with self.assertRaises(OSError):
            publisher.main()
        self.assertFalse(any(c.args[2].endswith("manifest.json") for c in self.upload.call_args_list))

    def test_every_archive_is_versioned_then_pointer_is_switched(self):
        self.benchmark()
        publisher.main()
        self.assertIn("--base-ref", self.gate.call_args.args[0])
        calls = self.upload.call_args_list
        manifest = json.loads((self.src / "manifest.json").read_text())
        prefix = "txg/v4/releases/" + evidence.digest(evidence.archive_index(self.src))
        self.assertEqual(manifest["prefix"], prefix)
        self.assertEqual(manifest["release"], prefix.split("/")[-1])
        self.assertEqual({c.args[2] for c in calls[:-1]}, {f"{prefix}/{path}" for path in evidence.archive_files(self.src)})
        self.assertTrue(all("immutable" in c.args[6] for c in calls[:-1]))
        self.assertEqual(calls[-1].args[2], "txg/v4/manifest.json")
        self.assertNotIn("immutable", calls[-1].args[6])

    def test_missing_and_stale_evidence_fails_before_any_upload(self):
        with self.assertRaises(SystemExit):
            publisher.main()
        for path in (self.report, self.binary, self.src.parent / "Cargo.toml", self.src / "tz.txg"):
            self.benchmark()
            with path.open("ab") as f:
                f.write(b"changed")
            with self.assertRaises(SystemExit):
                publisher.main()
        self.upload.assert_not_called()

    def test_new_run_invalidates_old_evidence(self):
        self.benchmark()
        evidence.prepare(self.src, self.binary)
        with self.assertRaises(SystemExit):
            publisher.main()
        self.upload.assert_not_called()

    def test_partial_run_can_only_be_used_outside_release_evidence(self):
        with self.assertRaisesRegex(ValueError, "complete TXG suite"):
            evidence.start_run(self.report, self.src, self.binary, full_suite=False)
        with patch.dict(os.environ, {"TEXSPACE_BENCH_EVIDENCE": "0"}):
            finish = evidence.start_run(self.report, self.src, self.binary, full_suite=False)
            finish()
            self.assertFalse(evidence.RECORDS.exists())

    def test_same_size_changed_bytes_give_a_different_release(self):
        index = evidence.archive_index(self.src)
        shard = self.src / "shards" / "local.txg"
        shard.write_bytes(shard.read_bytes()[:-1] + b"1")
        self.assertNotEqual(evidence.digest(index), evidence.digest(evidence.archive_index(self.src)))

    def test_change_during_upload_blocks_manifest(self):
        self.benchmark()

        def change(*args):
            if args[2].endswith("/router.txg"):
                self.report.write_text("changed")
            return self.send(*args)

        self.upload.side_effect = change
        with self.assertRaisesRegex(ValueError, "stale benchmark"):
            publisher.main()
        self.assertFalse(any(c.args[2].endswith("manifest.json") for c in self.upload.call_args_list))

    def test_change_during_run_invalidates_record(self):
        evidence.prepare(self.src, self.binary)
        finish = evidence.start_run(self.report, self.src, self.binary)
        self.binary.write_bytes(b"rebuilt")
        with self.assertRaises(ValueError):
            finish()


if __name__ == "__main__":
    unittest.main()
