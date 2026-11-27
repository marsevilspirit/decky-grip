import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import {
  mkdtemp,
  readdir,
  readFile,
  rm,
  stat,
  writeFile,
} from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import test from "node:test";
import { quote, SSH_OPTIONS } from "../../scripts/deploy.mjs";
import {
  CAPTURE_SCRIPT,
  COPY_IMAGE_SCRIPT,
  screenshot,
  validatePng,
} from "../../scripts/screenshot.mjs";

// A complete, CRC-valid 1×1 grayscale/alpha PNG, including compressed image data.
const png = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
  "base64",
);

test("accepts a complete PNG and rejects nonbinary, truncated, or invalid image headers", () => {
  assert.deepEqual(validatePng(png), { width: 1, height: 1 });
  const zeroWidth = Buffer.from(png);
  zeroWidth.writeUInt32BE(0, 16);
  const wrongHeader = Buffer.from(png);
  wrongHeader.write("IDAT", 12, "ascii");
  for (const bytes of [
    null,
    png.toString("base64"),
    new Uint8Array(png),
    Buffer.alloc(45),
    png.subarray(0, 20),
    png.subarray(0, -1),
    Buffer.concat([png, Buffer.from("trailing output")]),
    zeroWidth,
    wrongHeader,
  ]) {
    assert.throws(() => validatePng(bytes), /未收到完整 PNG 截图/);
  }
});

test("passes the host as an SSH argument, copies the binary PNG, and removes its private temporary file", async () => {
  const calls = [];
  let imagePath;
  const size = await screenshot("deck@steamdeck.local", {
    platform: "darwin",
    runCommand: async (command, args, options) => {
      calls.push(command);
      if (command === "ssh") {
        assert.deepEqual(args, [
          ...SSH_OPTIONS,
          "deck@steamdeck.local",
          `bash -euo pipefail -c ${quote(CAPTURE_SCRIPT)}`,
        ]);
        assert.deepEqual(options, {
          capture: true,
          encoding: null,
          timeout: 30_000,
        });
        return png;
      }
      assert.equal(command, "/usr/bin/osascript");
      assert.deepEqual(args.slice(0, -1), [
        "-l",
        "JavaScript",
        "-e",
        COPY_IMAGE_SCRIPT,
      ]);
      assert.deepEqual(options, { timeout: 15_000 });
      imagePath = args.at(-1);
      assert.deepEqual(await readFile(imagePath), png);
      assert.equal((await stat(imagePath)).mode & 0o777, 0o600);
      assert.equal((await stat(dirname(imagePath))).mode & 0o777, 0o700);
    },
  });
  assert.deepEqual(calls, ["ssh", "/usr/bin/osascript"]);
  assert.deepEqual(size, { width: 1, height: 1 });
  await assert.rejects(stat(dirname(imagePath)), { code: "ENOENT" });
});

test("rejects unsafe SSH hosts before running any command", async () => {
  for (const host of ["-oProxyCommand=evil", "deck; echo injected", "$(id)"]) {
    await assert.rejects(
      screenshot(host, {
        platform: "darwin",
        runCommand: () => assert.fail("An unsafe host must not reach SSH"),
      }),
      /目标必须是 SSH 别名/,
    );
  }
});

test("rejects a non-Mac platform without contacting the Deck", async () => {
  await assert.rejects(
    screenshot("deck", {
      platform: "linux",
      runCommand: () => assert.fail("Non-Mac platforms must not run SSH"),
    }),
    /此命令需要在 Mac 上运行/,
  );
});

test("SSH failure or invalid screenshot data never reaches the clipboard", async () => {
  const disconnected = new Error("SSH disconnected");
  for (const result of [disconnected, png.subarray(0, -12)]) {
    const calls = [];
    await assert.rejects(
      screenshot(undefined, {
        platform: "darwin",
        runCommand: async (command, args) => {
          calls.push(command);
          assert.equal(command, "ssh");
          assert.equal(args.at(-2), "deck");
          if (result instanceof Error) throw result;
          return result;
        },
      }),
      result instanceof Error ? result : /未收到完整 PNG 截图/,
    );
    assert.deepEqual(calls, ["ssh"]);
  }
});

test("clipboard failure propagates while still removing the temporary PNG and directory", async () => {
  const unavailable = new Error("clipboard unavailable");
  let imagePath;
  await assert.rejects(
    screenshot("deck", {
      platform: "darwin",
      runCommand: async (command, args) => {
        if (command === "ssh") return png;
        assert.equal(command, "/usr/bin/osascript");
        imagePath = args.at(-1);
        assert.deepEqual(await readFile(imagePath), png);
        throw unavailable;
      },
    }),
    unavailable,
  );
  await assert.rejects(stat(dirname(imagePath)), { code: "ENOENT" });
});

test("capture script selects the active Deck graphics session", async (t) => {
  const runtime = await mkdtemp(join(tmpdir(), "grip-capture-test-"));
  t.after(() => rm(runtime, { recursive: true, force: true }));
  const fixture = join(runtime, "fixture.png");
  const gameEnv = join(runtime, "gamescope-environment");
  await writeFile(fixture, png);
  await writeFile(
    gameEnv,
    "DISPLAY=:7\nXAUTHORITY=/gamescope auth\nPATH=/unused\n",
  );
  const programs = {
    loginctl: `case "$1 $2" in
  "show-seat seat0")
    if [[ -e "$XDG_RUNTIME_DIR/switched" ]]; then
      printf '43\\n'
    else
      printf '%s\\n' "$TEST_SESSION"
    fi
    ;;
  "show-session 42") printf 'User=%s\\nDesktop=%s\\nType=%s\\n' "$TEST_UID" "$TEST_DESKTOP" "$TEST_TYPE" ;;
  *) exit 2 ;;
esac`,
    flock: "exit 0",
    "systemd-run": `[[ "$*" == *"spectacle --new-instance --background --nonotify --fullscreen --output "* ]] || exit 2
printf 'Spectacle output\\n'
cp "$TEST_PNG" "\${!#}"
[[ "$TEST_SWITCH_SESSION" != yes ]] || touch "$XDG_RUNTIME_DIR/switched"
exit "$TEST_CAPTURE_STATUS"`,
    xprop: `printf 'xprop display=%s authority=%s\\n' "$DISPLAY" "\${XAUTHORITY:-}" >&2
case "$*" in
  "-root GAMESCOPE_FOCUSED_APP") printf 'GAMESCOPE_FOCUSED_APP(CARDINAL) = 1\\n' ;;
  "-root GAMESCOPECTRL_REQUEST_SCREENSHOT GAMESCOPECTRL_DEBUG_REQUEST_SCREENSHOT")
    printf 'GAMESCOPECTRL_REQUEST_SCREENSHOT(CARDINAL) = 3\\n' ;;
  *) exit 2 ;;
esac`,
  };
  for (const [name, body] of Object.entries(programs)) {
    await writeFile(join(runtime, name), `#!/bin/bash\n${body}\n`, {
      mode: 0o700,
    });
  }

  function capture(overrides = {}) {
    return spawnSync("bash", ["-euo", "pipefail", "-c", CAPTURE_SCRIPT], {
      env: {
        ...process.env,
        PATH: `${runtime}:${process.env.PATH}`,
        XDG_RUNTIME_DIR: runtime,
        DISPLAY: "localhost:10",
        XAUTHORITY: "/ssh",
        TEST_SESSION: "42",
        TEST_UID: String(process.getuid()),
        TEST_DESKTOP: "KDE",
        TEST_TYPE: "wayland",
        TEST_PNG: fixture,
        TEST_CAPTURE_STATUS: "0",
        TEST_SWITCH_SESSION: "no",
        ...overrides,
      },
      timeout: 5_000,
    });
  }

  for (const type of ["wayland", "x11"]) {
    await t.test(
      `captures KDE ${type} with a stale Gamescope session file`,
      () => {
        const { status, stdout, stderr } = capture({ TEST_TYPE: type });
        assert.equal(status, 0, stderr.toString());
        assert.deepEqual(stdout, png);
        assert.equal(stderr.toString(), "Spectacle output\n");
      },
    );
  }
  await t.test(
    "keeps failed desktop captures off stdout and removes their files",
    async () => {
      const { status, stdout, stderr } = capture({ TEST_CAPTURE_STATUS: "1" });
      assert.equal(status, 1);
      assert.equal(stdout.length, 0);
      assert.match(stderr.toString(), /桌面模式截图失败/);
      const entries = await readdir(runtime, { withFileTypes: true });
      assert.deepEqual(
        entries.filter((entry) => entry.isDirectory()),
        [],
      );
    },
  );
  await t.test("ignores a background Gamescope session from a console", () => {
    const { status, stdout, stderr } = capture({
      TEST_DESKTOP: "",
      TEST_TYPE: "tty",
    });
    assert.equal(status, 1);
    assert.equal(stdout.length, 0);
    assert.match(stderr.toString(), /当前图形会话不支持截图/);
    assert.doesNotMatch(stderr.toString(), /xprop|Spectacle/);
  });
  await t.test(
    "uses the Gamescope display or the legacy local default",
    async () => {
      const current = capture({ TEST_DESKTOP: "gamescope" });
      assert.match(
        current.stderr.toString(),
        /xprop display=:7 authority=\/gamescope auth/,
      );
      assert.match(current.stderr.toString(), /Steam 正在截图/);
      await rm(gameEnv);
      const legacy = capture({ TEST_DESKTOP: "gamescope" });
      assert.match(legacy.stderr.toString(), /xprop display=:0 authority=\n/);
      assert.match(legacy.stderr.toString(), /Steam 正在截图/);
    },
  );
  await t.test("rejects missing or other users' foreground sessions", () => {
    for (const overrides of [{ TEST_SESSION: "" }, { TEST_UID: "99999" }]) {
      const { status, stdout, stderr } = capture(overrides);
      assert.equal(status, 1);
      assert.equal(stdout.length, 0);
      assert.match(stderr.toString(), /找不到当前用户的活动图形会话/);
      assert.doesNotMatch(stderr.toString(), /xprop|Spectacle/);
    }
  });
  await t.test(
    "discards a screenshot after the foreground session changes",
    () => {
      const { status, stdout, stderr } = capture({
        TEST_SWITCH_SESSION: "yes",
      });
      assert.equal(status, 1);
      assert.equal(stdout.length, 0);
      assert.match(stderr.toString(), /截图期间 Deck 图形会话已切换/);
    },
  );
});

test("capture script parses as Bash and gates full-composition output on a new completed PNG", () => {
  execFileSync("bash", ["-n"], { input: CAPTURE_SCRIPT, timeout: 5_000 });
  assert.match(
    CAPTURE_SCRIPT,
    /GAMESCOPECTRL_REQUEST_SCREENSHOT GAMESCOPECTRL_DEBUG_REQUEST_SCREENSHOT/,
  );
  assert.match(CAPTURE_SCRIPT, /32c -set GAMESCOPECTRL_REQUEST_SCREENSHOT 3/);
  assert.ok(CAPTURE_SCRIPT.includes("before=$(stat -c '%y:%s' \"$shot\")"));
  assert.ok(CAPTURE_SCRIPT.includes("\"$pending\" != *' = '* &&"));
  assert.ok(CAPTURE_SCRIPT.includes('!= "$before" &&'));
  assert.match(CAPTURE_SCRIPT, /tail -c 12/);
  assert.match(CAPTURE_SCRIPT, /0000000049454e44ae426082/);
  assert.match(CAPTURE_SCRIPT, /flock -n 9/);
  assert.match(COPY_IMAGE_SCRIPT, /image\.isValid/);
  assert.match(
    COPY_IMAGE_SCRIPT,
    /setDataForType\(data, \$\.NSPasteboardTypePNG\)/,
  );
  assert.match(COPY_IMAGE_SCRIPT, /copied\.isEqualToData\(data\)/);
});
