"""Synthetic release and HTTP fixtures: no credentials, upload or release edits."""
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

SPEC = importlib.util.spec_from_file_location(
    "release_security_scan", Path(__file__).resolve().parents[1] / "scripts/release_security_scan.py")
scan = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(scan)
KEY = "a" * 64  # Synthetic placeholder, never sent to a service.
HASH = "b" * 64
STATS = {"malicious": 0, "suspicious": 0, "undetected": 60, "harmless": 0,
         "type-unsupported": 5, "timeout": 1, "confirmed-timeout": 0, "failure": 0}
DONE = {"status": "completed", "date": 123, "stats": STATS, "results": {}}


def asset(name="EvoParseq.exe", payload=b"fixture"):
    import hashlib
    return {"id": 7, "name": name, "size": len(payload),
            "digest": "sha256:" + hashlib.sha256(payload).hexdigest(), "download_count": 0}


def release(assets=None):
    return {"draft": False, "published_at": "2026-01-01", "tag_name": "v1.2.3-dev.1",
            "html_url": "https://github.com/example/repo/releases/tag/v1.2.3-dev.1",
            "body": "Existing release notes", "assets": [asset()] if assets is None else assets}


class Fixtures(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)

    def test_commands_do_not_expose_output_on_failure(self):
        with patch.object(scan.subprocess, "run", return_value=Mock(returncode=0, stdout="ok")):
            self.assertEqual(scan.command(["fixture"]), "ok")
        for response in [Mock(returncode=1, stderr="SECRET"), OSError("SECRET"),
                         subprocess.TimeoutExpired("SECRET", 1)]:
            kwargs = {"side_effect": response} if isinstance(response, Exception) else {"return_value": response}
            with patch.object(scan.subprocess, "run", **kwargs):
                with self.assertRaises(scan.ScanError) as caught:
                    scan.command(["fixture"])
                self.assertNotIn("SECRET", str(caught.exception))

    def test_github_uses_structured_input(self):
        with patch.object(scan, "command", return_value='{"ok":true}') as run:
            self.assertEqual(scan.github("repos/a/b", "PATCH", {"body": "a\nb"}), {"ok": True})
            self.assertIn("--input", run.call_args.args[0])
            self.assertEqual(json.loads(run.call_args.kwargs["input"]), {"body": "a\nb"})

    def test_asset_scope_and_names(self):
        rows = [asset(n) for n in ["a.exe", "b.apk", "c.flatpak", "ignored.zip", "SECURITY-SCAN.json"]]
        self.assertEqual(len(scan.select_assets(release(rows))), 3)
        for name in ["../secret.apk", "x[1].apk", "--x.exe", "x;touch.apk"]:
            with self.assertRaises(scan.ScanError):
                scan.safe_name(name)
        for rows in [[], [asset()] * 2, [asset(f"{n}.exe") for n in range(21)]]:
            with self.assertRaises(scan.ScanError):
                scan.select_assets(release(rows))

    def test_native_versioned_packages_are_in_the_unchanged_publication_gate(self):
        names = ["EvoParseq-Client-v1.0.0-next.1-win64.zip",
                 "EvoParseq-Client-v1.0.0-pre-alpha.1-win64.zip",
                 "EvoParseq-Client-v1.0.0-win64.zip",
                 "EvoParseq-Host-v1.0.0-next.1-win64.msi"]
        self.assertEqual([a["name"] for a in scan.select_assets(release([asset(n) for n in names]))], names)
        for name in ["EvoParseq-Client-v1.0.0-next.0-win64.zip", "EvoParseq-Client-v1.0.0-pre-alpha.0-win64.zip", "unrelated.zip"]:
            with self.assertRaises(scan.ScanError):
                scan.select_assets(release([asset(name)]))
        rows = [asset(names[0]), asset(names[-1])]
        changed = [rows[0], rows[1] | {"digest": "sha256:" + "0" * 64}]
        self.assertNotEqual(scan.asset_identity(rows),scan.asset_identity(changed))

    def test_download_verifies_publication_digest_and_size(self):
        def download(_args):
            (self.root / "EvoParseq.exe").write_bytes(b"fixture")
        with patch.object(scan, "command", side_effect=download):
            path = scan.download("a/b", "v1", asset(), self.root)
            self.assertEqual(path.read_bytes(), b"fixture")
            for changed in [{"size": 0}, {"size": scan.MAX_SIZE + 1}, {"digest": None},
                            {"size": 1}, {"digest": "sha256:" + "0" * 64}]:
                with self.assertRaises(scan.ScanError):
                    scan.download("a/b", "v1", asset() | changed, self.root)

    def test_api_key_and_upload_endpoint_validation(self):
        for key in ["", "short", "a" * 64 + '\nheader = "evil"']:
            with self.assertRaises(scan.ScanError):
                scan.VirusTotal(key)
        client = scan.VirusTotal(KEY)
        for url in ["http://www.virustotal.com/x", "https://evil.invalid/x",
                    "https://www.virustotal.com:444/x", "https://user@www.virustotal.com/x",
                    "https://www.virustotal.com/x#fragment"]:
            with self.assertRaises(scan.ScanError):
                client.request(url)

    @patch.object(scan.time, "sleep")
    def test_requests_are_throttled_and_key_is_stdin_only(self, sleep):
        client = scan.VirusTotal(KEY)
        with patch.object(scan, "command", return_value='{"data":1}\n200') as run:
            client.next_request = scan.time.monotonic() + 10
            self.assertEqual(client.request(scan.VT_API + "files", self.root / "a.apk"), {"data": 1})
            self.assertNotIn(KEY, " ".join(run.call_args.args[0]))
            self.assertIn(KEY, run.call_args.kwargs["input"])
            self.assertGreater(sleep.call_args.args[0], 0)

    @patch.object(scan.time, "sleep")
    def test_quota_backoff_and_errors_are_bounded(self, _sleep):
        client = scan.VirusTotal(KEY)
        with patch.object(scan, "command", side_effect=["{}\n429", "{}\n200"]):
            self.assertEqual(client.request(scan.VT_API + "files"), {})
        for output in ["{}\n403", "not JSON\n200", "{}\n429"]:
            with patch.object(scan, "command", return_value=output) as run:
                with self.assertRaises(scan.ScanError):
                    client.request(scan.VT_API + "files")
                self.assertLessEqual(run.call_count, 3)

    @patch.object(scan.time, "sleep")
    def test_analysis_waits_for_completion_and_preserves_findings(self, _sleep):
        path = self.root / "file.apk"
        path.write_bytes(b"fixture")
        client = scan.VirusTotal(KEY)
        response = {"data": {"attributes": DONE}, "meta": {"file_info": {"sha256": HASH}}}
        queued = {"data": {"attributes": {"status": "queued"}}}
        with patch.object(client, "request", side_effect=[{"data": {"id": "analysis"}}, queued, response]):
            self.assertEqual(client.scan(path, HASH)["stats"], STATS)
        with patch.object(client, "request", side_effect=[{"data": {"id": "analysis"}}, response]):
            with self.assertRaisesRegex(scan.ScanError, "hash mismatch"):
                client.scan(path, "0" * 64)
        with patch.object(scan.time, "monotonic", side_effect=[0, 601]), \
                patch.object(client, "request", return_value={"data": {"id": "analysis"}}):
            with self.assertRaisesRegex(scan.ScanError, "10 minutes"):
                client.scan(path, HASH)

    @patch.object(scan.time, "sleep")
    def test_large_files_use_the_dedicated_upload_endpoint(self, _sleep):
        path = Mock(suffix=".apk")
        path.stat.return_value.st_size = 33 * 1024 * 1024
        client = scan.VirusTotal(KEY)
        with patch.object(client, "request", side_effect=[{"data": scan.VT_API + "large"},
                          {"data": {"id": "analysis"}}, {"data": {"attributes": DONE}}]) as request:
            client.scan(path, HASH)
            self.assertEqual(request.call_args_list[1].args[0], scan.VT_API + "large")

    @patch.object(scan.time, "sleep")
    def test_known_exe_requests_new_analysis_without_upload(self, _sleep):
        client = scan.VirusTotal(KEY)
        path = self.root / "portable.EXE"
        descriptor = {"data": {"type": "analysis", "id": "new/id"}}
        completed = {"data": {"id": "new/id", "attributes": DONE},
                     "meta": {"file_info": {"sha256": HASH}}}
        replies = [json.dumps(body) + "\n200" for body in (descriptor, completed)]
        with patch.object(scan, "command", side_effect=replies) as run:
            row = client.scan(path, HASH)
        self.assertEqual(row["submission"], "sha256-reanalysis")
        first, second = [call.args[0] for call in run.call_args_list]
        self.assertIn(scan.VT_API + f"files/{HASH}/analyse", first)
        self.assertIn("POST", first)
        self.assertNotIn("--form", first)
        self.assertIn(scan.VT_API + "analyses/new%2Fid", second)
        self.assertNotIn("POST", second)
        for reply in [completed | {"meta": {}},
                      completed | {"data": {"id": "old", "attributes": DONE}}]:
            with patch.object(client, "request", side_effect=[descriptor, reply]):
                with self.assertRaisesRegex(scan.ScanError, "identity mismatch"):
                    client.scan(path, HASH)

    @patch.object(scan.time, "sleep")
    def test_only_unknown_exe_uses_original_upload(self, _sleep):
        client = scan.VirusTotal(KEY)
        path = self.root / "app.exe"
        path.write_bytes(b"fixture")
        with patch.object(scan, "command", side_effect=["{}\n404", '{"data":{"id":"new"}}\n200']) as run:
            self.assertEqual(client.submit(path, HASH), ("new", False))
            self.assertIn("--form", run.call_args.args[0])
        for response in ["{}\n403", "{}\n409", '{"data":{"type":"file"}}\n200']:
            with patch.object(scan, "command", return_value=response) as run:
                with self.assertRaises(scan.ScanError):
                    client.submit(path, HASH)
                self.assertEqual(run.call_count, 1)
        with self.assertRaises(scan.ScanError):
            client.submit(path, "../bad")

    def test_same_hash_scanned_once_and_failures_do_not_turn_green(self):
        path = self.root / "a.exe"
        path.write_bytes(b"fixture")
        client = Mock()
        client.scan.return_value = DONE
        cache = {}
        first = scan.scan_file(client, path, "a.exe", cache)
        scan.scan_file(client, path, "b.exe", cache)
        self.assertEqual(client.scan.call_count, 1)
        self.assertFalse(scan.needs_attention(first))
        client.scan.side_effect = scan.ScanError("API unavailable")
        self.assertTrue(scan.needs_attention(scan.scan_file(client, path, "a.exe", {})))
        client.scan.side_effect = KeyError("sensitive response")
        row = scan.scan_file(client, path, "a.exe", {})
        self.assertNotIn("sensitive", row["error"])
        for stats in [STATS | {"malicious": 1}, STATS | {"suspicious": 1}, {"type-unsupported": 70}]:
            self.assertTrue(scan.needs_attention({"status": "completed", "stats": stats}))

    def test_reports_preserve_notes_and_do_not_label_unsupported_clean(self):
        report = {"generated_at": "fixture", "files": [
            {"name": "a.exe", "sha256": HASH, "report_url": "https://example.invalid/report", **DONE},
            {"name": "b.flatpak", "status": "completed", "stats": {"type-unsupported": 70}},
            {"name": "c.apk", "status": "error", "error": "API unavailable"}]}
        text = scan.markdown(report)
        self.assertIn("ATTENTION", text)
        self.assertIn("Not submitted", text)
        self.assertIn("API unavailable", text)
        notes = scan.replace_section("User notes", text)
        self.assertTrue(notes.startswith("User notes"))
        self.assertEqual(scan.replace_section(notes, text), notes)
        self.assertIn("suffix", scan.replace_section(notes + "suffix", "new report"))
        for malformed in [scan.START, scan.END, scan.START * 2 + scan.END, scan.END + scan.START]:
            with self.assertRaises(scan.ScanError):
                scan.replace_section(malformed, text)

    def test_flatpak_payload_is_extracted_never_executed(self):
        path = self.root / "checkout/files/bin/evoparseq-linux"
        path.parent.mkdir(parents=True)
        path.write_bytes(b"\x7fELFfixture")
        outputs = ["", "", "app/io.github.vampywiz17.EvoParseq/x86_64/master", HASH, ""]
        with patch.object(scan, "command", side_effect=outputs) as run:
            self.assertEqual(scan.flatpak_payload(self.root / "a.flatpak", self.root), path)
            self.assertTrue(all(c.args[0][0] in ["ostree", "flatpak"] for c in run.call_args_list))
        for refs, commit, content in [("app/wrong/ref", HASH, b"\x7fELF"),
                                       (outputs[2], "wrong", b"\x7fELF"),
                                       (outputs[2], HASH, b"not ELF")]:
            path.write_bytes(content)
            with patch.object(scan, "command", side_effect=["", "", refs, commit, ""]):
                with self.assertRaises(scan.ScanError):
                    scan.flatpak_payload(self.root / "a.flatpak", self.root)
        with patch.object(scan, "command", side_effect=outputs), \
                patch.object(Path, "is_symlink", return_value=True):
            with self.assertRaisesRegex(scan.ScanError, "escapes"):
                scan.flatpak_payload(self.root / "a.flatpak", self.root)

    @unittest.skipUnless(shutil.which("flatpak") and shutil.which("ostree"), "Linux inspection tools required")
    def test_real_flatpak_roundtrip_without_runtime_installation_or_execution(self):
        tree = self.root / "tree"
        exe = tree / "files/bin/evoparseq-linux"
        exe.parent.mkdir(parents=True)
        exe.write_bytes(b"\x7fELFsynthetic-not-executable")
        metadata = "[Application]\nname=io.github.vampywiz17.EvoParseq\nruntime=org.freedesktop.Platform/x86_64/25.08\n"
        (tree / "metadata").write_text(metadata)
        repo = self.root / "source-repo"
        scan.command(["ostree", f"--repo={repo}", "init", "--mode=archive-z2"])
        scan.command(["ostree", f"--repo={repo}", "commit", "--subject=Offline scanner fixture",
                      "--branch=app/io.github.vampywiz17.EvoParseq/x86_64/master",
                      f"--tree=dir={tree}", f"--add-metadata-string=xa.metadata={metadata}"])
        bundle = self.root / "fixture.flatpak"
        scan.command(["flatpak", "build-bundle", str(repo), str(bundle), "io.github.vampywiz17.EvoParseq"])
        unpack = self.root / "unpack"
        unpack.mkdir()
        self.assertEqual(scan.flatpak_payload(bundle, unpack).read_bytes(), exe.read_bytes())

    def run_release(self, initial, latest=None, client=None, extraction=None, publish=False,
                    repo="a/b", release_id=1):
        reads = 0
        self.updates = []
        def api(endpoint, method="GET", payload=None):
            nonlocal reads
            if endpoint == f"repos/{repo}":
                return {"private": False}
            if method == "PATCH":
                self.assertIn("Existing release notes", payload["body"])
                self.updates.append(payload)
                return {}
            reads += 1
            return initial if reads == 1 else latest or initial
        def download(_repo, _tag, item, work):
            path = work / item["name"]
            path.write_bytes(b"fixture")
            return path
        client = client or Mock(scan=Mock(return_value=DONE))
        previous = Path.cwd()
        os.chdir(self.root)
        self.addCleanup(os.chdir, previous)
        with patch.object(scan, "github", side_effect=api), patch.object(scan, "download", side_effect=download), \
                patch.object(scan, "command") as upload, patch.object(scan, "flatpak_payload", side_effect=extraction), \
                patch.dict(os.environ, {"GITHUB_STEP_SUMMARY": str(self.root / "summary.md")}):
            return scan.scan_release(repo, release_id, client, self.root, publish=publish), upload

    def test_pa4_exception_preserves_detection_and_scans_remaining_exe(self):
        draft = release([asset(scan.PA4_BUNDLE), asset()]) | {
            "draft": True, "published_at": None, "tag_name": "v1.0.0-pre-alpha.4", "prerelease": True}
        ms = {"engine_name": "Microsoft", "category": "malicious", "result": "Trojan:Script/Wacatac.B!ml"}
        results = {str(i): {"category": "undetected"} for i in range(64)} | {"Microsoft": ms}
        stats = STATS | {"malicious": 1, "undetected": 64, "timeout": 0}
        client = Mock(scan=Mock(side_effect=[DONE, DONE | {"stats": stats, "results": results}, DONE]))
        payload = self.root / "payload"
        payload.write_bytes(b"synthetic")
        with patch.object(scan, "sha256", side_effect=[scan.PA4_CONTAINER, scan.PA4_ELF, HASH]):
            result, _ = self.run_release(draft, client=client, extraction=lambda *_: payload,
                                         publish=True, repo="EvoParseq/EvoParseq", release_id=505648521)
        self.assertEqual(result, 0)
        self.assertEqual(client.scan.call_count, 3)
        self.assertFalse(self.updates[-1]["draft"])
        self.assertIn("Accepted exception (Microsoft)", self.updates[-1]["body"])
        report = json.loads((self.root / "security-scan-results/SECURITY-SCAN.json").read_text())
        row = report["files"][1]
        self.assertEqual(row["stats"], stats)
        self.assertEqual(row["accepted_exception"]["result"], ms["result"])
        invalid = [{"source": row["source"] | {key: "changed"}} for key in row["source"]]
        invalid += [{"name": "other"}, {"sha256": HASH}, {"status": "error"},
                    {"stats": stats | {"timeout": 1}}, {"stats": stats | {"suspicious": 1}},
                    {"results": results | {"other": ms}}, {"results": {"Microsoft": ms}},
                    {"results": results | {"Microsoft": ms | {"result": "Trojan:Script/Wacatac.C!ml"}}}]
        for change in invalid:
            with self.subTest(change=change):
                self.assertTrue(scan.needs_attention(row | change))

    def test_clean_draft_is_published_only_after_completed_scans(self):
        draft = release() | {"draft": True, "published_at": None}
        result, _ = self.run_release(draft, publish=True)
        self.assertEqual(result, 0)
        self.assertEqual(self.updates[-1]["draft"], False)
        self.assertEqual(self.updates[-1]["make_latest"], "true")
        self.assertEqual(self.updates[-1]["tag_name"], draft["tag_name"])

    def test_changed_release_tag_stops_publication(self):
        draft = release() | {"draft": True, "published_at": None}
        with self.assertRaisesRegex(scan.ScanError, "tag changed"):
            self.run_release(draft, latest=draft | {"tag_name": "other"}, publish=True)
        self.assertEqual(self.updates, [])

    def test_positive_verdict_stops_submissions_and_keeps_release_draft(self):
        draft = release([asset(), asset("a.apk")]) | {"draft": True, "published_at": None}
        client = Mock(scan=Mock(return_value=DONE | {"stats": STATS | {"malicious": 1}}))
        result, _ = self.run_release(draft, client=client, publish=True)
        self.assertEqual(result, 1)
        self.assertEqual(client.scan.call_count, 1)
        self.assertNotIn("draft", self.updates[-1])
        report = json.loads((self.root / "security-scan-results/SECURITY-SCAN.json").read_text())
        self.assertEqual(report["files"][1]["status"], "not_scanned")

    def test_only_exact_sole_trapmine_label_is_accepted_for_windows_exe(self):
        finding = {"engine_name": "Trapmine", "category": "malicious",
                   "result": "Suspicious.Low.ML.Score"}
        row = DONE | {"name": "EvoParseq.exe", "stats": STATS | {"malicious": 1},
                      "results": {"Trapmine": finding}}
        self.assertFalse(scan.needs_attention(row))
        suspicious = row | {"stats": STATS | {"suspicious": 1},
                            "results": {"Trapmine": finding | {"category": "suspicious"}}}
        self.assertFalse(scan.needs_attention(suspicious))
        invalid = [row | {"name": "app.apk"}, row | {"name": "app.flatpak"},
                   row | {"status": "error"}, row | {"results": {}},
                   row | {"stats": STATS | {"malicious": 2}},
                   row | {"stats": STATS | {"malicious": 1, "suspicious": 1}},
                   row | {"stats": {"malicious": 1}},
                   row | {"stats": STATS | {"suspicious": 1}},
                   row | {"results": {"Other": finding}},
                   row | {"results": {"Trapmine": finding | {"engine_name": "Other"}}},
                   row | {"results": {"Trapmine": finding | {"result": "Malicious.High.ML.Score"}}},
                   row | {"results": {"Trapmine": finding, "Other": finding}},
                   row | {"results": {"Trapmine": finding | {"category": "undetected"}}}]
        for candidate in invalid:
            with self.subTest(candidate=candidate):
                self.assertTrue(scan.needs_attention(candidate))

    def test_accepted_exception_is_disclosed_before_publication(self):
        draft = release() | {"draft": True, "published_at": None}
        finding = {"engine_name": "Trapmine", "category": "malicious",
                   "result": "suspicious.low.ml.score"}
        client = Mock(scan=Mock(side_effect=[DONE | {"stats": STATS | {"malicious": 1},
                                                    "results": {"Trapmine": finding}}, DONE]))
        result, _ = self.run_release(draft, client=client, publish=True)
        self.assertEqual(result, 0)
        self.assertEqual(client.scan.call_count, 1)
        self.assertFalse(self.updates[-1]["draft"])
        self.assertIn("Accepted exception (Trapmine)", self.updates[-1]["body"])
        self.assertIn("not a confirmed false positive", self.updates[-1]["body"])
        report = json.loads((self.root / "security-scan-results/SECURITY-SCAN.json").read_text())
        self.assertEqual(report["files"][0]["stats"]["malicious"], 1)
        self.assertEqual(report["files"][0]["accepted_exception"]["engine"], "Trapmine")

    def test_cached_exe_exception_does_not_exempt_an_apk(self):
        draft = release([asset(), asset("a.apk")]) | {"draft": True, "published_at": None}
        finding = {"engine_name": "Trapmine", "category": "malicious",
                   "result": "suspicious.low.ml.score"}
        client = Mock(scan=Mock(return_value=DONE | {"stats": STATS | {"malicious": 1},
                                                   "results": {"Trapmine": finding}}))
        result, _ = self.run_release(draft, client=client, publish=True)
        self.assertEqual(result, 1)
        self.assertNotIn("draft", self.updates[-1])

    def test_publication_gate_rejects_already_public_releases(self):
        with patch.object(scan, "github", side_effect=[release(), {"private": False}]):
            with self.assertRaisesRegex(scan.ScanError, "draft release"):
                scan.scan_release("a/b", 1, Mock(), self.root, publish=True)

    def test_concurrent_publication_cannot_bypass_the_gate(self):
        draft = release() | {"draft": True, "published_at": None}
        with self.assertRaisesRegex(scan.ScanError, "publication state"):
            self.run_release(draft, latest=release(), publish=True)

    def test_published_release_report_snapshot_and_live_notes(self):
        first = release()
        latest = release([asset() | {"download_count": 42}])
        result, publish = self.run_release(first, latest)
        self.assertEqual(result, 0)
        self.assertIn("--clobber", publish.call_args.args[0])
        report = json.loads((self.root / "security-scan-results/SECURITY-SCAN.json").read_text())
        self.assertEqual(report["files"][0]["stats"], STATS)
        self.assertIn("Release malware scan", (self.root / "summary.md").read_text())

    def test_private_and_draft_releases_are_never_submitted(self):
        for initial, private in [(release() | {"draft": True}, False),
                                 (release() | {"published_at": None}, False), (release(), True)]:
            with patch.object(scan, "github", side_effect=[initial, {"private": private}]):
                with self.assertRaises(scan.ScanError):
                    scan.scan_release("a/b", 1, Mock(), self.root)

    def test_changed_assets_do_not_publish_stale_results(self):
        with self.assertRaisesRegex(scan.ScanError, "changed"):
            self.run_release(release(), release([asset() | {"digest": "sha256:" + HASH}]))

    def test_scan_errors_and_flatpak_extraction_errors_are_published_as_failures(self):
        result, _ = self.run_release(release([asset("a.flatpak")]), extraction=scan.ScanError("Cannot extract"))
        self.assertEqual(result, 1)
        report = json.loads((self.root / "security-scan-results/SECURITY-SCAN.json").read_text())
        self.assertEqual(report["files"][1]["status"], "error")

    def test_flatpak_inner_elf_is_a_separate_report_row(self):
        payload = self.root / "linux-elf"
        payload.write_bytes(b"\x7fELFfixture")
        result, _ = self.run_release(release([asset("a.flatpak")]), extraction=lambda *_: payload)
        self.assertEqual(result, 0)
        report = json.loads((self.root / "security-scan-results/SECURITY-SCAN.json").read_text())
        self.assertEqual(len(report["files"]), 2)
        self.assertNotEqual(report["files"][0]["sha256"], report["files"][1]["sha256"])

    def test_main_validates_configuration_without_printing_secrets(self):
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": "a/b", "RELEASE_ID": "1", "VIRUSTOTAL": KEY}), \
                patch.object(scan, "scan_release", return_value=0) as run:
            self.assertEqual(scan.main(), 0)
            self.assertEqual(run.call_args.args[:2], ("a/b", 1))
        with patch.dict(os.environ, {"GITHUB_REPOSITORY": "../bad", "RELEASE_ID": "1"}):
            with self.assertRaises(scan.ScanError):
                scan.main()


if __name__ == "__main__":
    unittest.main()
