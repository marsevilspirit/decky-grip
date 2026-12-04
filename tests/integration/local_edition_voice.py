"""Local CLI, Decky callable and Unix voice socket acceptance for a GRIP local edition import."""
import argparse
from collections import Counter
from contextlib import contextmanager
from hashlib import sha256
from http.server import HTTPServer
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from threading import Thread

EAST, WEST = "沿东侧阶梯前进。", "沿西侧阶梯前进。"
REJECTED = "这份攻略需要重新整理。"
APPS = ("123", "456")
GUIDE = "heybox-0123456789ab"
GATE = "GRIP_GUIDE_SOURCES_V1"


def fingerprint(path):
    return sha256(path.read_bytes()).hexdigest()


def save(path, value):
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n")


def finish(output, record, calls):
    gate = [p["role"] for p in record["processes"] if p["publicationGate"] is not None]
    assert gate == (["grip-local-import"] if record["publicationEnabled"] else []), gate
    assert record["driverPublicationGate"] in (None, "0")
    save(output / "results.json", {**record, "calls": dict(calls)})


def stage(root, output):
    output.mkdir()
    for name in ("settings", "data"):
        shutil.copytree(root / name, output / name)


def edition(root, pid):
    return root / "settings/decky-grip/guide-editions-v2" / GUIDE / pid


def receipt(root):
    return json.loads((root / f"settings/decky-grip/guide-sources-v1/{GUIDE}.json").read_bytes())


XDG = ("XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR")


def isolated_env(root):
    paths = {"HOME": root / "home", "TMPDIR": root / "tmp",
             "XDG_CONFIG_HOME": root / "config", "XDG_DATA_HOME": root / "local",
             "XDG_CACHE_HOME": root / "cache", "XDG_STATE_HOME": root / "state",
             "XDG_RUNTIME_DIR": root / "run", "DECKY_PLUGIN_RUNTIME_DIR": root / "data"}
    for path in paths.values():
        path.mkdir(exist_ok=True, mode=0o700)
    return {**{k: str(p) for k, p in paths.items()}, "PATH": os.defpath, "PYTHONDONTWRITEBYTECODE": "1"}


def process_env(record, role, env, **scope):
    paths = {key: env[key] for key in ("HOME", *XDG, "TMPDIR", "DECKY_PLUGIN_RUNTIME_DIR")}
    assert all(Path(value).is_relative_to(Path(env["HOME"]).parent) for value in paths.values())
    record["processes"].append(dict(role=role, publicationGate=env.get(GATE), paths=paths, **scope))
    return env


def submitted(args, root, pid, raw, env, record):
    assert GATE not in env
    command_env = env | {GATE: "1"} if args.simulate_enabled_command else env
    environment = process_env(record, "grip-local-import", command_env)
    return subprocess.run([args.grip, "guide-import-local", root / "settings/decky-grip/positions.json",
                           "--app-id", APPS[0], "--guide-id", GUIDE, "--expected-publication", pid],
                          input=raw, capture_output=True, env=environment, timeout=35)


def check_socket(elf, stages, log, record, env):
    env = {**env, "DECKY_TEST_GRIP_PUBLICATIONS": str(stages)}
    name = "host::voice::publication_voice::real_grip_publications_cross_the_voice_socket"
    voice = subprocess.run([elf, "--ignored", "--exact", name, "--test-threads=1"], capture_output=True,
                           env=process_env(record, "decky-host-voice-test", env), timeout=75)
    log.write_bytes(voice.stdout + voice.stderr)
    assert voice.returncode == 0 and b"1 passed; 0 failed" in voice.stdout, voice.stdout + voice.stderr
    return dict(test=name, exit=voice.returncode, turns=8, transcription=8, responses=23, organize=0)


def run(args, root):
    sys.path.insert(0, str(args.ai_repo / "tests/integration"))
    import guide_publication as fixture
    from guide_publication_host import GuideHost, stdio_rpc
    from guide_history_cli import Handler

    class LocalModel(Handler):
        def do_POST(self):
            try:
                assert self.path == "http://model-api.test/v1/responses", self.path
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                if any(m.get("type") == "function_call_output" for m in body["input"]):
                    state.calls["guide_result"] += 1
                    wanted, jpg = state.expected
                    fixture.check_tool(body, (wanted, jpg))
                    answer = wanted.get("next_step", REJECTED)
                elif any(t.get("name") == "search_local_guide" for t in body.get("tools", [])):
                    state.calls["guide_question"] += 1
                    self.lookup()
                    return
                else:
                    state.calls["prepare"] += 1
                    assert state.click and WEST in json.dumps(body["input"], ensure_ascii=False)
                    assert "data:image/jpeg;base64," in json.dumps(body["input"])
                    answer = f"## 门厅\n- 线索：{fixture.CLUES}\n- 条件：无\n- 一步：{WEST}\n- 原图：I1 100 100 900 900"
                self.answer(answer)
            except Exception as err:
                state.errors.append(repr(err))
                self.reply(400, {"error": {"message": repr(err)}})

    for name in ("settings", "data"):
        shutil.copytree(args.seed / "first-both-prepared" / name, root / name)
    a = receipt(root)
    assert a["version"] == 2 and a["appIds"] == list(APPS)
    a_id = a["publicationId"]
    pinned = edition(root, a_id) / "body.json"
    a_bytes = pinned.read_bytes()
    assert fingerprint(pinned) == a["bodySha256"] and a_bytes.count(EAST.encode()) == 1
    b_bytes = a_bytes.replace(EAST.encode(), WEST.encode())
    assert len(b_bytes) == len(a_bytes)
    stages = args.output / "snapshots"
    stages.mkdir()
    record = {"guides": GUIDE, "a": a, "checks": [], "processes": [], "gripElfSha256": fingerprint(args.grip),
              "aiElfSha256": fingerprint(args.ai), "voiceElfSha256": fingerprint(args.voice_elf)}
    env = isolated_env(root)
    record["deckyHelperCommit"] = subprocess.check_output(
        ["git", "-C", args.ai_repo, "rev-parse", "HEAD"], env=process_env(record, "git-revision", env), text=True
    ).strip()
    record["driverPublicationGate"] = os.environ.get(GATE)
    record["publicationEnabled"] = args.simulate_enabled_command
    gripdir = root / "settings/decky-grip"
    config = root / "settings/Decky AI/services.toml"
    # Use only model-api.test through the local fixture. Never reuse provider settings from a seed.
    config.write_text(fixture.CONFIG, encoding="utf-8")

    @contextmanager
    def model():
        with HTTPServer(("127.0.0.1", 0), LocalModel) as server:
            server.calls, server.errors, server.click, server.expected = Counter(), [], False, None
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                yield server
            finally:
                server.shutdown()
                thread.join()

    def crop(app, pid):
        card = root / "data/game-guides" / app / GUIDE / ("pub-" + pid) / "scene-0001.jpg"
        return card.read_bytes()

    def assert_cards(host, label, pid, step=None):
        for app in APPS:
            info = host.inspect(app, GUIDE)
            assert info["revision"] == "pub-" + pid, info
            assert (info["reusedIndex"], info["sceneCount"]) == (step is not None, int(step is not None)), info
            expected = dict(status="unavailable", reason="prepare_required")
            jpeg = None
            if step:
                expected = dict(status="found", location="门厅", next_step=step, image_attached=True)
                jpeg = crop(app, pid)
            state.expected = expected, jpeg
            answer = subprocess.run([args.ai, "ask", config, "--game-app-id", app], text=True,
                                    input="请查攻略，北门路牌旁该怎么走？", capture_output=True,
                                    env=process_env(record, "decky-ask", env, phase=label, app=app), timeout=35)
            assert not state.errors and answer.returncode == 0, (state.errors, answer.stderr)
            assert answer.stdout.strip() == (step or REJECTED), answer.stdout
            state.expected = None
            record["checks"].append(dict(phase=label, app=app, inspect=info, answer=answer.stdout.strip(),
                                         tool=expected, jpegSha256=sha256(jpeg).hexdigest() if jpeg else None))

    @contextmanager
    def decky_host(phase):
        # The checked-in callable fixture starts the real host. Keep its socket under this test's XDG runtime.
        binary = root / "plugin/bin/decky-ai"
        binary.parent.mkdir(exist_ok=True, parents=True)
        if not binary.exists():
            binary.symlink_to(args.ai)
        assert binary.samefile(args.ai)
        (root / "logs").mkdir(exist_ok=True)
        process_env(record, "decky-python-bridge", env, phase=phase)
        process_env(record, "decky-plugin-host", env, phase=phase)
        plugin = args.ai_repo / "tests/fixtures/guide_plugin.py"
        with stdio_rpc([sys.executable, plugin, root], env) as exchange:
            host = GuideHost(exchange, Path(env["XDG_RUNTIME_DIR"]))
            assert host.call("probe")["canPrepare"]
            yield host

    def bookmarks():
        with fixture.grip_rpc(args.grip, gripdir, process_env(record, "grip-read-bookmarks", env)) as rpc:
            return {app: rpc("reader_positions.get", guide_key=f"{app}:{GUIDE}") for app in APPS}

    with model() as state:
        proxy = f"http://127.0.0.1:{state.server_port}"
        env = {**env, "HTTP_PROXY": proxy, "HTTPS_PROXY": proxy}
        original = bookmarks()
        assert [original[x]["scroll_top"] for x in APPS] == [100, 200]
        record["bookmarks"] = original
        with decky_host("initial") as host:
            assert_cards(host, "initial", a_id, EAST)
            mirror = gripdir / "guides" / (GUIDE + ".json")
            old_mirror = mirror.read_bytes()
            assert old_mirror.count(EAST.encode()) == 1
            meta = mirror.stat()
            mirror.write_bytes(old_mirror.replace(EAST.encode(), WEST.encode()))
            os.utime(mirror, ns=(meta.st_atime_ns, meta.st_mtime_ns))
            after = mirror.stat()
            assert (meta.st_ino, meta.st_size, meta.st_mtime_ns) == (after.st_ino, after.st_size, after.st_mtime_ns)
            other = args.seed / "second-both-prepared"
            other_id = receipt(other)["publicationId"]
            for name in a["images"]:
                legacy_image = gripdir / "images" / name
                other_pixels = (edition(other, other_id) / "images" / name).read_bytes()
                assert sha256(other_pixels).hexdigest() != a["images"][name]
                legacy_image.write_bytes(other_pixels)
            record["ordinaryEdit"] = dict(bytes=after.st_size, mtimeNs=after.st_mtime_ns,
                                           sameInode=True, compatibilityPngsChanged=len(a["images"]))
            assert receipt(root) == a and pinned.read_bytes() == a_bytes
            assert_cards(host, "ordinary_edit", a_id, EAST)
            stage(root, stages / "first-both-prepared")
            command = submitted(args, root, a_id, b_bytes, env, record)
            record["import"] = dict(exit=command.returncode, stdout=command.stdout.decode().strip(),
                                    stderr=command.stderr.decode().strip(), stdinBytes=len(b_bytes),
                                    stdinSha256=sha256(b_bytes).hexdigest())
            # Save the actual pointer before checking the result or issuing another RPC.
            pointer = gripdir / "guide-sources-v1" / (GUIDE + ".json")
            observed = {"path": str(pointer.relative_to(root)), "expectedBeforeImport": a_id}
            try:
                raw_pointer = pointer.read_bytes()
                observed["sha256"] = sha256(raw_pointer).hexdigest()
                observed["manifest"] = json.loads(raw_pointer)
            except (OSError, ValueError) as problem:
                observed["readError"] = str(problem)
            record["afterCommandReceipt"] = observed
            save(args.output / "results.json", {**record, "calls": dict(state.calls)})
            if command.returncode:
                assert observed.get("manifest") == a and receipt(root) == a and bookmarks() == original and not state.calls["prepare"]
                if args.expect_disabled:
                    assert command.returncode == 1 and command.stdout == b"", record["import"]
                    assert "未启用发布" in record["import"]["stderr"], record["import"]
                    assert pinned.read_bytes() == a_bytes
                    assert all(fingerprint(pinned.parent / "images" / name) == digest
                               for name, digest in a["images"].items())
                    assert_cards(host, "disabled_import", a_id, EAST)
                    record["afterFailureBookmarks"] = bookmarks()
                    assert record["afterFailureBookmarks"] == original and state.calls["prepare"] == 0
                    assert state.calls == {"guide_question": 6, "guide_result": 6}
                    # In this socket test the A stage checks both apps after refusal. The other
                    # three stages are independent, pre-existing controls from the seed.
                    voice_stages = args.output / "disabled-voice-input"
                    voice_stages.mkdir()
                    stage(root, voice_stages / "first-both-prepared")
                    for older in ("second-before-prepare", "second-both-prepared", "second-after-forget"):
                        shutil.copytree(args.seed / older, voice_stages / older)
                    record["socket"] = check_socket(args.voice_elf, voice_stages, args.output / "socket.log", record, env)
                    record["socket"]["turnsFromThisImport"] = 2
                    record["socket"]["existingControlTurns"] = 6
                finish(args.output, record, state.calls)
                if args.expect_disabled:
                    return
                raise RuntimeError(f"guide-import-local exited {command.returncode}: {record['import']['stderr']}")
            assert not args.expect_disabled, "disabled writer unexpectedly published"
            b = receipt(root)
            b_id = b["publicationId"]
            result = json.loads(command.stdout)
            assert result == {"changed": True, "publicationId": b_id} and b_id != a_id, result
            assert b["appIds"] == list(APPS) and bookmarks() == original
            new_body = edition(root, b_id) / "body.json"
            assert new_body.read_bytes() == b_bytes
            assert b["bodySha256"] == fingerprint(new_body) == sha256(b_bytes).hexdigest()
            for name, digest in b["images"].items():
                assert fingerprint(new_body.parent / "images" / name) == a["images"][name] == digest
            assert b["images"] == a["images"] and len(b["images"]) == 2
            record["b"] = b
            assert_cards(host, "import_before_prepare", b_id)
            assert state.calls["prepare"] == 0
            stage(root, stages / "second-before-prepare")
            for app in APPS:
                state.click = True
                try:
                    ready = host.prepare(f"explicit-local-{app}", app, GUIDE)
                finally:
                    state.click = False
                assert (ready["revision"], ready["sceneCount"], ready["reusedIndex"]) == ("pub-" + b_id, 1, False)
            assert_cards(host, "explicit_prepare", b_id, WEST)
            assert state.calls["prepare"] == 2
            stage(root, stages / "second-both-prepared")
        with decky_host("restart") as host:
            assert bookmarks() == original
            assert_cards(host, "restart", b_id, WEST)
            assert state.calls == {"prepare": 2, "guide_question": 10, "guide_result": 10}
            assert all(x["jpegSha256"] in (None, record["checks"][0]["jpegSha256"]) for x in record["checks"])
            record.update(explicitClicks=2, automaticPreparations=0, calls=dict(state.calls), restartBookmarks=bookmarks())
        # The existing Rust voice test expects an additional single-app stage. Only unlink in its copy.
        last = stages / "second-after-forget"
        stage(root, last)
        with fixture.grip_rpc(args.grip, last / "settings/decky-grip", process_env(record, "grip-forget-copy", env)) as rpc:
            assert rpc("reader_positions.forget", guide_key=f"{APPS[0]}:{GUIDE}") == {"removed": True}
            assert rpc("reader_positions.get", guide_key=f"{APPS[1]}:{GUIDE}") == original[APPS[1]]
    record["socket"] = check_socket(args.voice_elf, stages, args.output / "socket.log", record, env)
    finish(args.output, record, state.calls)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("grip", "ai", "voice-elf", "ai-repo", "seed", "output"):
        parser.add_argument("--" + name, type=Path, required=True)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--expect-disabled", action="store_true", help="Require the candidate to refuse to publish.")
    mode.add_argument("--simulate-enabled-command", action="store_true",
                      help="Set the publication gate only for the one-shot GRIP stdin import in the temporary fixture.")
    options = parser.parse_args()
    if os.environ.get(GATE) not in (None, "0"):
        parser.error(f"run the driver with {GATE} unset or 0")
    for key, path in vars(options).items():
        if isinstance(path, Path):
            setattr(options, key, path.resolve())
    for path in (options.grip, options.ai, options.voice_elf, options.seed / "first-both-prepared",
                 options.ai_repo / "tests/fixtures/guide_plugin.py", options.ai_repo / "tests/integration/guide_publication.py"):
        if not path.exists():
            parser.error(f"missing fixture dependency: {path}")
    options.output.mkdir()
    with tempfile.TemporaryDirectory(prefix="grip-e2e-") as tmp:
        run(options, Path(tmp))
