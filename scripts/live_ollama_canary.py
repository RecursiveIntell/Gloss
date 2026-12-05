#!/usr/bin/env python3
"""Run real tiny-model owners on a disposable GitHub-hosted Linux runner.

No existing Ollama service, user model directory, credentials, cloud provider
or HTTP fixture is used. A missing service/model is a failed required gate.
The downloaded release, model identities, command output and native artifacts
are bound to the source snapshot in the resulting evidence directory.
With --desktop, the same owned service remains alive for the native UI driver.
An optional --prebuilt-config keeps that driver on the installer's extracted AppRun.
"""
from __future__ import annotations

import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import platform
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import time
import urllib.request

from source_snapshot import capture_source_identity

# Official release asset digests, verified against the release's expanded assets.
# https://github.com/ollama/ollama/releases/expanded_assets/v0.11.10
VERSION = "0.11.10"
ASSET = "ollama-linux-amd64.tgz"
ASSET_SHA256 = "da2be71e972752e3099ef1d1226050d2b3d1ce79a4fec3bdb6edc70a7601e060"
# The official expanded-assets page reports 1.16 GB for this full AMD64 bundle;
# 1.5 GB allows approximately 29% unit/transfer margin, not an unbounded fetch.
MAX_ARCHIVE_BYTES = 1_500_000_000
RELEASE = f"https://github.com/ollama/ollama/releases/download/v{VERSION}"
MODELS = {
    # Official tags: https://ollama.com/library/all-minilm:22m
    "all-minilm:22m": {"digest_prefix": "1b226e2802db", "max_bytes": 100_000_000},
    # Official tags: https://ollama.com/library/qwen3:0.6b
    "qwen3:0.6b": {"digest_prefix": "7df6b6e09427", "max_bytes": 700_000_000},
}
ENDPOINT = "http://127.0.0.1:11435"
TEST = "live_ollama_embed_publish_reload_chat_and_precancel"
CANARY_SCHEMA = "GlossHostedOllamaCanaryV1"


def now() -> str:
    return datetime.now(timezone.utc).isoformat()


def sha256(path: Path) -> str:
    with path.open("rb") as file:
        return hashlib.file_digest(file, "sha256").hexdigest()


def read_owned_json(path: Path, evidence: Path) -> tuple[dict, str]:
    """Share one bounded reader between diagnostic input and parent summaries."""
    def require(condition: bool, message: str) -> None:
        if not condition:
            raise ValueError(message)

    bound = 2 * 1024 * 1024
    root = evidence.absolute()
    require(root.resolve() == root and not root.is_symlink(), "Linked evidence root")
    relative = path.absolute().relative_to(root)
    require(".." not in relative.parts, "Outside evidence root")
    for count in range(len(relative.parts) + 1):
        component = root.joinpath(*relative.parts[:count])
        info = component.lstat()
        require(not stat.S_ISLNK(info.st_mode), "Linked evidence ancestor or file")
        if count < len(relative.parts):
            require(stat.S_ISDIR(info.st_mode), "Non-directory evidence ancestor")
    require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1, "Evidence must be a single-link regular file")
    require(info.st_size <= bound, "Evidence exceeds diagnostic bound")
    descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(descriptor, "rb") as stream:
        opened = os.fstat(stream.fileno())
        require((opened.st_dev, opened.st_ino) == (info.st_dev, info.st_ino)
                and stat.S_ISREG(opened.st_mode) and opened.st_nlink == 1
                and opened.st_size <= bound, "Evidence identity changed before read")
        raw = stream.read(bound + 1)
    require(len(raw) <= bound, "Evidence exceeds diagnostic bound")
    return json.loads(raw), hashlib.sha256(raw).hexdigest()


def validate_release(archive: Path, checksums: Path) -> dict:
    matching = [line.split()[0] for line in checksums.read_text().splitlines()
                if len(line.split()) == 2 and Path(line.split()[1].lstrip("*")).name == ASSET]
    if matching != [ASSET_SHA256]:
        raise ValueError("Published checksum does not match the reviewed pinned release")
    actual = sha256(archive)
    if actual != ASSET_SHA256:
        raise ValueError("Downloaded Ollama archive SHA256 mismatch")
    return {"version": VERSION, "asset": ASSET, "url": f"{RELEASE}/{ASSET}",
            "sha256": actual, "bytes": archive.stat().st_size,
            "published_checksum_matched": True}


def validate_models(tags: dict) -> dict:
    found = {}
    for name, expected in MODELS.items():
        rows = [row for row in tags.get("models", []) if row.get("name") == name]
        if len(rows) != 1:
            raise ValueError(f"Required live model unavailable or duplicated: {name}")
        row = rows[0]
        digest = row.get("digest", "")
        size = row.get("size", 0)
        if (not isinstance(digest, str) or len(digest) != 64
                or any(char not in "0123456789abcdef" for char in digest)
                or not digest.startswith(expected["digest_prefix"])):
            raise ValueError(f"Required model digest changed: {name}")
        if type(size) is not int or not 0 < size <= expected["max_bytes"]:
            raise ValueError(f"Required model exceeds reviewed download size: {name}")
        found[name] = row
    return found


def api(path: str, body: dict | None = None) -> dict:
    request = urllib.request.Request(ENDPOINT + path,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Content-Type": "application/json"})
    # Never let environment proxies change the loopback target.
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(request, timeout=5) as response:
        data = response.read(1024 * 1024 + 1)
    if len(data) > 1024 * 1024:
        raise ValueError("Canary metadata response exceeds 1 MiB")
    return json.loads(data)


def terminate_group(process: subprocess.Popen) -> None:
    """Stop owned compilers/model runners together with their parent command."""
    try:
        os.killpg(process.pid, signal.SIGTERM)
    except ProcessLookupError:
        process.wait(timeout=5)
        return
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        pass
    # The parent can exit before its children; still close the owned group.
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    process.wait(timeout=5)


class CanaryCancelled(RuntimeError):
    """The parent requested cancellation of this canary's owned work."""


class OwnedProcesses:
    """Cooperatively unwind only sessions created by this canary."""

    def __init__(self) -> None:
        self.processes: list[subprocess.Popen] = []
        self.handlers: dict = {}
        self.cancel_signal: int | None = None

    def install(self) -> None:
        for sig in (signal.SIGTERM, signal.SIGINT):
            self.handlers[sig] = signal.signal(sig, self.request_cancel)

    def request_cancel(self, sig: int, _frame) -> None:
        # Do not raise asynchronously between Popen and ownership registration,
        # or interrupt cleanup when the parent repeats its termination request.
        self.cancel_signal = sig

    def check_cancelled(self) -> None:
        if self.cancel_signal is not None:
            raise CanaryCancelled(f"Canary cancelled by signal {self.cancel_signal}")

    def start(self, command: list[str], **kwargs) -> subprocess.Popen:
        self.check_cancelled()
        process = subprocess.Popen(command, start_new_session=True, **kwargs)
        self.processes.append(process)
        return process

    def wait(self, process: subprocess.Popen, timeout: int) -> int:
        deadline = time.monotonic() + timeout
        while True:
            self.check_cancelled()
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise subprocess.TimeoutExpired(process.args, timeout)
            try:
                return process.wait(timeout=min(0.2, remaining))
            except subprocess.TimeoutExpired:
                pass

    def stop(self, process: subprocess.Popen) -> None:
        terminate_group(process)
        self.processes.remove(process)

    def close(self) -> None:
        errors = []
        try:
            for process in list(reversed(self.processes)):
                try:
                    self.stop(process)
                except (OSError, subprocess.SubprocessError) as error:
                    errors.append(str(error))
        finally:
            for sig, handler in self.handlers.items():
                signal.signal(sig, handler)
        if errors:
            raise RuntimeError("Owned canary process cleanup failed: " + "; ".join(errors))


def desktop_configuration(models: dict) -> dict:
    """Carry the owned service identity to the existing native desktop driver."""
    return {"schema": "gloss-desktop-ollama-config/v1", "provider": "ollama",
        "base_url": ENDPOINT, "runtime_version": VERSION,
        "chat_model": "qwen3:0.6b", "embedding_model": "all-minilm:22m",
        "chat_model_digest": models["qwen3:0.6b"]["digest"],
        "embedding_model_digest": models["all-minilm:22m"]["digest"]}


def validate_desktop_receipt(child: dict, source: dict, configuration: dict,
                             prebuilt: dict | None = None) -> None:
    # The desktop driver owns its case list and acceptance logic. Do not create
    # a second interpretation of partial/blocked desktop release evidence here.
    from live_desktop_smoke import LIVE_SCHEMA, result_exit_code
    if child.get("schema") != LIVE_SCHEMA or child.get("source") != source:
        raise ValueError("Desktop receipt is not bound to the current source")
    if child.get("ollama_config") != configuration:
        raise ValueError("Desktop receipt does not match the owned Ollama configuration")
    if result_exit_code(child, require_integrated=True) != 0:
        raise ValueError("Required integrated native desktop workflow did not pass")
    if prebuilt is not None:
        # A packaged completion claim must retain the exact launcher/build
        # selected by the installer, as well as the complete native acceptance.
        if child.get("status") != "pass" or child.get("prebuilt_config") != prebuilt:
            raise ValueError("Packaged desktop receipt is incomplete or changed its prebuilt identity")
        build = child["build"]
        if (build.get("artifact_sha256") != prebuilt["artifact_sha256"]
                or build.get("command") != prebuilt["build_command"]
                or build["binary"]["sha256"] != prebuilt["binary_sha256"]
                or not isinstance(build.get("launcher"), dict)
                or build["launcher"].get("sha256") != prebuilt["application_sha256"]
                or build["log"]["sha256"] != sha256(Path(prebuilt["build_log"]))):
            raise ValueError("Packaged desktop receipt changed its archive, launcher, binary or build proof")


def failed_turn_summary(result: dict) -> dict:
    """Keep decisive synthetic observations available when artifact GET fails."""
    verified = result.get("verified_request", {})
    material = verified.get("request_material", {})
    messages = material.get("messages", [])
    query = messages[-1].get("content", "") if messages else ""
    return {"status": result.get("status"), "error": str(result.get("error", ""))[:1000],
        "source_sha256": result.get("source", {}).get("source_sha256"),
        "request_material_sha256": verified.get("request_material_sha256"),
        "user_turn_sha256": hashlib.sha256(query.encode()).hexdigest() if messages else None,
        "current_query": query[:2000], "current_query_truncated": len(query) > 2000,
        "model": material.get("model"),
        "observations": [{"label": call.get("label"), "status": call.get("status"),
            "request_sha256": call.get("request_sha256"),
            "answer": str(call.get("answer", ""))[:3000],
            "answer_truncated": len(str(call.get("answer", ""))) > 3000,
            "answer_sha256": call.get("answer_sha256"),
            "raw_response_sha256": call.get("raw_response_sha256"),
            "error": str(call.get("error", ""))[:1000]} for call in result.get("calls", [])[:2]]}


def run_desktop_with_diagnostic(run, command: list[str], root: Path, output: Path,
                                owned: OwnedProcesses, receipt: dict, save) -> None:
    """Observe a failed turn on the owned service; never change desktop acceptance."""
    try:
        run("native-desktop-workflow", command, 1200)
    except CanaryCancelled:
        raise
    except Exception as original:
        diagnostic = {"status": "pending", "original_error": str(original)}
        receipt["failure_diagnostic"] = diagnostic
        result_path = output / "failed-turn-diagnostic" / "receipt.json"
        try:
            if owned.cancel_signal is not None:
                diagnostic["status"] = "skipped_cancelled"
            else:
                save()
                run("failed-turn-diagnostic", [sys.executable,
                    str(root / "scripts" / "diagnose_failed_ollama_turn.py"),
                    "--repo", str(root), "--evidence", str(output)], 190)
                diagnostic["status"] = "completed"
        except CanaryCancelled as error:
            diagnostic.update({"status": "cancelled", "error": str(error)})
        except Exception as error:
            diagnostic.update({"status": "error", "error": str(error)})
        finally:
            result = diagnostic
            try:
                result, result_digest = read_owned_json(result_path, output)
                diagnostic.update(path=str(result_path.relative_to(output)), sha256=result_digest)
                if diagnostic["status"] == "completed":
                    diagnostic["status"] = result["status"]
            except Exception as error:
                diagnostic["summary_error"] = str(error)
                if diagnostic["status"] == "completed":
                    diagnostic.update(status="error", error="Could not read owned diagnostic receipt")
            try:
                summary = failed_turn_summary(result)
                summary["command_status"] = diagnostic["status"]
                print("FAILED_TURN_DIAGNOSTIC " + json.dumps(summary, ensure_ascii=False), flush=True)
            except Exception as error:
                diagnostic["summary_error"] = str(error)
            try:
                save()
            except Exception as error:
                # Evidence I/O must not replace the failure that caused it.
                diagnostic["save_error"] = str(error)
        raise


def execute(root: Path, output: Path, desktop: bool = False,
            prebuilt_config: Path | None = None) -> int:
    output.mkdir(parents=True, exist_ok=False)
    receipt = {"schema": CANARY_SCHEMA, "status": "running",
        "started_utc": now(), "live_service_exercised": False,
        "source": capture_source_identity(root), "commands": [],
        "desktop_requested": desktop, "desktop_status": "pending" if desktop else "not_requested",
        "pins": {"version": VERSION, "archive_sha256": ASSET_SHA256, "models": MODELS},
        "coverage_limits": (["Hosted synthetic tiny-model owner and native UI cases only",
                             "Full desktop acceptance is reported separately by the desktop receipt",
                             "No user-installed model, GPU, or Candle claim"] if desktop else
                            ["Hosted synthetic tiny-model canary only",
                             "No user-installed model, desktop GUI, or Tauri orchestration proof"])}
    receipt_path = output / "receipt.json"
    owned = OwnedProcesses()

    def save() -> None:
        receipt_path.write_text(json.dumps(receipt, indent=2) + "\n")

    def run(label: str, command: list[str], seconds: int, env: dict | None = None) -> None:
        entry = {"id": label, "argv": command, "started_utc": now(), "timeout_seconds": seconds}
        receipt["commands"].append(entry)
        save()
        with (output / f"{label}.log").open("wb") as log:
            process = owned.start(command, cwd=root, env=env, stdout=log,
                                  stderr=subprocess.STDOUT)
            try:
                entry["exit_code"] = owned.wait(process, seconds)
            except subprocess.TimeoutExpired:
                entry["exit_code"] = 124
                entry["error"] = "command deadline exceeded"
            except CanaryCancelled as error:
                entry["exit_code"] = 128 + owned.cancel_signal
                entry["error"] = str(error)
                raise
            finally:
                owned.stop(process)
                entry["finished_utc"] = now()
                save()
        if entry["exit_code"] != 0:
            # Preserve actionable diagnostics in the job log even when an
            # artifact cannot be downloaded. Complete output remains on disk.
            with (output / f"{label}.log").open("rb") as log:
                log.seek(0, os.SEEK_END)
                log.seek(max(0, log.tell() - 32 * 1024))
                print(f"{label} failure output (last 32 KiB):\n"
                      + log.read().decode("utf-8", errors="replace"), flush=True)
            raise RuntimeError(f"{label} failed (exit {entry['exit_code']}); see {label}.log")

    save()
    try:
        owned.install()
        if prebuilt_config is not None and not desktop:
            raise ValueError("--prebuilt-config requires --desktop")
        # Isolated runners: GitHub-hosted VMs, or the single-use MSI runner (a fresh
        # container per job, destroyed afterwards; marked by MSI_CI_EPHEMERAL=1).
        isolated = (os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
                    or (os.environ.get("RUNNER_ENVIRONMENT") == "self-hosted"
                        and os.environ.get("MSI_CI_EPHEMERAL") == "1"))
        if (os.environ.get("GITHUB_ACTIONS") != "true" or not isolated
                or platform.system() != "Linux" or platform.machine() != "x86_64"):
            raise RuntimeError("This gate requires an isolated (GitHub-hosted or single-use MSI) Linux x86_64 runner")
        if desktop and (not os.environ.get("DISPLAY") or not os.environ.get("DBUS_SESSION_BUS_ADDRESS")):
            raise RuntimeError("Desktop mode requires the dbus-run-session and Xvfb outer wrapper")
        prebuilt = None
        if prebuilt_config is not None:
            from live_desktop_smoke import load_prebuilt_config
            prebuilt = load_prebuilt_config(prebuilt_config, receipt["source"])
            receipt["prebuilt_config"] = prebuilt
        # A pre-existing identity belongs to another installation; never reuse it.
        if (Path.home() / ".ollama").exists():
            raise RuntimeError("Refusing to use an existing Ollama installation identity")
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 11435))
        receipt["runner"] = {"os": platform.platform(), "machine": platform.machine(),
                              "environment": os.environ["RUNNER_ENVIRONMENT"]}
        with tempfile.TemporaryDirectory(prefix="gloss-live-ollama-", dir=os.environ.get("RUNNER_TEMP")) as scratch:
            work = Path(scratch)
            archive = work / ASSET
            checksums = output / "upstream-sha256sum.txt"
            run("download-checksums", ["curl", "--fail", "--location", "--silent", "--show-error",
                "--proto", "=https", "--connect-timeout", "15", "--max-time", "30",
                "--max-filesize", "1048576", "--output", str(checksums), f"{RELEASE}/sha256sum.txt"], 40)
            run("download-runtime", ["curl", "--fail", "--location", "--silent", "--show-error",
                "--proto", "=https", "--connect-timeout", "15", "--max-time", "360",
                "--max-filesize", str(MAX_ARCHIVE_BYTES), "--output", str(archive), f"{RELEASE}/{ASSET}"], 370)
            receipt["runtime_download"] = validate_release(archive, checksums)
            run("extract-runtime", ["tar", "-xzf", str(archive), "-C", str(work)], 90)
            binary = work / "bin" / "ollama"
            if not binary.is_file():
                raise RuntimeError("Pinned archive did not contain bin/ollama")
            receipt["runtime_binary_sha256"] = sha256(binary)
            # Preserve the hosted runner's existing HOME; models and working files
            # use an isolated directory. No user/API credentials enter this env.
            service_env = {key: os.environ[key] for key in ("PATH", "HOME", "TMPDIR") if key in os.environ}
            service_env.update({"LANG": "C.UTF-8", "OLLAMA_HOST": "127.0.0.1:11435",
                "OLLAMA_MODELS": str(work / "models"), "OLLAMA_NO_CLOUD": "1",
                "OLLAMA_MAX_LOADED_MODELS": "1", "OLLAMA_NUM_PARALLEL": "1",
                "OLLAMA_KEEP_ALIVE": "60s", "OLLAMA_CONTEXT_LENGTH": "1024",
                "CUDA_VISIBLE_DEVICES": "-1", "ROCR_VISIBLE_DEVICES": "-1"})
            with (output / "ollama-service.log").open("wb") as log:
                service = owned.start([str(binary), "serve"], cwd=work,
                    env=service_env, stdout=log, stderr=subprocess.STDOUT)
                try:
                    deadline = time.monotonic() + 30
                    while True:
                        owned.check_cancelled()
                        if service.poll() is not None:
                            raise RuntimeError("Isolated Ollama service exited during startup")
                        try:
                            version = api("/api/version")
                            break
                        except (OSError, ValueError):
                            if time.monotonic() >= deadline:
                                raise RuntimeError("Isolated Ollama service unavailable after 30s")
                            time.sleep(0.25)
                    if version.get("version") != VERSION:
                        raise RuntimeError(f"Service version does not match pinned release: {version}")
                    (output / "service-version.json").write_text(json.dumps(version, indent=2) + "\n")
                    run("ollama-version", [str(binary), "--version"], 10, service_env)
                    for name, seconds in [("all-minilm:22m", 120), ("qwen3:0.6b", 240)]:
                        run("pull-" + name.split(":")[0], [str(binary), "pull", name], seconds, service_env)
                    tags = api("/api/tags")
                    (output / "model-tags.json").write_text(json.dumps(tags, indent=2) + "\n")
                    models = validate_models(tags)
                    receipt["models"] = models
                    for name in MODELS:
                        (output / ("model-show-" + name.split(":")[0] + ".json")).write_text(
                            json.dumps(api("/api/show", {"model": name}), indent=2) + "\n")
                    test_env = os.environ.copy()
                    test_env.update({"GLOSS_LIVE_OLLAMA_CANARY": "1", "OLLAMA_HOST": "127.0.0.1:11435",
                        "GLOSS_LIVE_OLLAMA_RECEIPT": str(output / "owners.json"),
                        "GLOSS_LIVE_EMBED_DIGEST": models["all-minilm:22m"]["digest"],
                        "GLOSS_LIVE_CHAT_DIGEST": models["qwen3:0.6b"]["digest"]})
                    run("rust-live-owners", ["cargo", "test", "--locked", "--manifest-path",
                        "validation/native_harness/Cargo.toml", "--test", "live_ollama_canary", "--",
                        "--ignored", "--exact", TEST, "--nocapture", "--test-threads=1"], 720, test_env)
                    owner = json.loads((output / "owners.json").read_text())
                    if (owner.get("status") != "pass" or owner.get("real_service_exercised") is not True
                            or owner.get("http_fixture_used") is not False):
                        raise RuntimeError("Required live owner receipt is missing or invalid")
                    receipt["live_service_exercised"] = True
                    if desktop:
                        configuration = desktop_configuration(models)
                        configuration_path = output / "desktop-ollama-config.json"
                        configuration_path.write_text(json.dumps(configuration, indent=2) + "\n")
                        desktop_output = output / "desktop"
                        receipt["desktop_status"] = "running"
                        desktop_command = [sys.executable,
                            str(root / "scripts" / "live_desktop_smoke.py"), "--repo", str(root),
                            "--output", str(desktop_output), "--ollama-config", str(configuration_path),
                            "--require-integrated"]
                        if prebuilt_config is not None:
                            desktop_command.extend(["--prebuilt-config", str(prebuilt_config)])
                        run_desktop_with_diagnostic(run, desktop_command, root, output,
                                                    owned, receipt, save)
                        desktop_receipt = desktop_output / "LIVE_DESKTOP_SMOKE_RECEIPT.json"
                        child = json.loads(desktop_receipt.read_text())
                        validate_desktop_receipt(child, receipt["source"], configuration, prebuilt)
                        if prebuilt_config is not None and load_prebuilt_config(prebuilt_config, receipt["source"]) != prebuilt:
                            raise ValueError("Prebuilt manifest changed during the packaged workflow")
                        receipt["desktop_status"] = "pass"
                        receipt["desktop_receipt"] = {
                            "path": str(desktop_receipt.relative_to(output)),
                            "sha256": sha256(desktop_receipt),
                            "integrated_status": child["integrated_status"],
                            "full_acceptance_status": child["status"]}
                    (output / "loaded-models.json").write_text(json.dumps(api("/api/ps"), indent=2) + "\n")
                finally:
                    owned.stop(service)
        receipt["source_after"] = capture_source_identity(root)
        if receipt["source_after"] != receipt["source"]:
            raise RuntimeError("Source changed during the live canary")
        owned.check_cancelled()
        receipt["status"] = "pass"
    except Exception as error:
        receipt["status"] = "fail"
        if desktop and receipt["desktop_status"] != "pass":
            receipt["desktop_status"] = "fail"
        receipt["error"] = f"{type(error).__name__}: {error}"
    finally:
        try:
            owned.close()
        except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
            receipt["status"] = "fail"
            receipt["cleanup_error"] = str(error)
        if owned.cancel_signal is not None:
            receipt["status"] = "fail"
            receipt["cancel_signal"] = owned.cancel_signal
            if desktop:
                receipt["desktop_status"] = "fail"
        receipt["finished_utc"] = now()
        receipt["evidence"] = [{"path": str(path.relative_to(output)), "sha256": sha256(path)}
            for path in sorted(output.rglob("*")) if path.is_file() and path != receipt_path]
        save()
    print(json.dumps({"status": receipt["status"], "receipt": str(receipt_path),
                      "error": receipt.get("error")}, indent=2))
    return 0 if receipt["status"] == "pass" else 1


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=Path(__file__).resolve().parents[1])
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--desktop", action="store_true",
                        help="Require the native desktop workflow against this same isolated Ollama service.")
    parser.add_argument("--prebuilt-config", type=Path,
                        help="With --desktop, replay the installer's source-bound extracted AppRun without rebuilding.")
    args = parser.parse_args()
    if args.prebuilt_config and not args.desktop:
        parser.error("--prebuilt-config requires --desktop")
    return execute(args.repo.resolve(), args.output.resolve(), desktop=args.desktop,
                   prebuilt_config=args.prebuilt_config.resolve() if args.prebuilt_config else None)


if __name__ == "__main__":
    raise SystemExit(main())
