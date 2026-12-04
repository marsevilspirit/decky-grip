"""Run with GRIP_LIBTEST and the path to Decky AI's tests/integration on PYTHONPATH."""
import base64
import json
from contextlib import ExitStack
import os
from pathlib import Path
import shlex
import struct
import tempfile
import unittest
import zlib

from guide_refresh_origin import EAST, WEST, URLS, grip_fixture, origin_server, pause_image

GUIDE = "heybox-0123456789ab"
OTHER = "heybox-123456789abc"
QUOTA_URLS = (*URLS, "https://imgheybox.max-c.com/third.png", "https://imgheybox.max-c.com/fourth.png")
MIB = 1024 * 1024


def padded(png):
    # A valid optional PNG chunk. Each of the four files is exactly 6 MiB.
    data = b"\0" * (6 * MIB - len(png) - 12)
    chunk = b"paDd" + data
    return png[:-12] + struct.pack(">I", len(data)) + chunk + struct.pack(">I", zlib.crc32(chunk)) + png[-12:]


def stage(peer, guide_id, title, urls, *, fresh=False):
    guide = dict(guideId=guide_id, title=title, author="Fixture",
                 sourceUrl=f"https://www.xiaoheihe.cn/app/bbs/link/{guide_id[7:]}",
                 sections=[dict(id="1", title="Room", html="<p>Step</p>" +
                                "".join(f'<img src="{url}">' for url in urls))],
                 imageUrls=list(urls))
    prepared = peer.call("guides.prepare_import", guide=guide, force_refresh=True)
    assert prepared.get("refreshImages", False) is fresh, prepared
    return dict(guide_id=guide_id, token=prepared["token"])


def publish(peer, guide_id, title, urls, *, fresh=False):
    token = stage(peer, guide_id, title, urls, fresh=fresh)
    for url in urls:
        if fresh:
            assert peer.call("guides.refresh_image", url=url, **token)
        else:
            assert peer.call("images.download", url=url)
    return peer.call("guides.commit_import", app_id="7", **token)


class Migration(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.settings = self.root / "settings"
        self.settings.mkdir()
        self.wrapper = self.root / "peer"
        # The RPC helper whitelists its child environment. Isolate the child's remaining paths.
        self.wrapper.write_text("""#!/bin/sh
set -eu
umask 077
private="$(mktemp -d "${GRIP_FIXTURE_SETTINGS:?}/../peer.XXXXXX")"
export HOME="$private/home" TMPDIR="$private/tmp" XDG_CONFIG_HOME="$private/config"
export XDG_CACHE_HOME="$private/cache" XDG_DATA_HOME="$private/data" XDG_STATE_HOME="$private/state"
export XDG_RUNTIME_DIR="$private/run"
mkdir -p "$HOME" "$TMPDIR" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$XDG_RUNTIME_DIR"
exec """ + shlex.quote(os.environ["GRIP_LIBTEST"]) + ' "$@"\n')
        self.wrapper.chmod(0o700)
        stack = ExitStack()
        self.addCleanup(stack.close)
        self.origin = stack.enter_context(origin_server())

    def peer(self, enabled=True):
        return grip_fixture(self.wrapper, self.settings, self.origin, enabled)

    def check_offline(self, peer, guide_id, title, urls, pixels=None):
        self.assertEqual(peer.call("guides.download_status", guide_id=guide_id),
                         {"state": "complete", "completed": len(urls), "total": len(urls)})
        guide = peer.call("guides.get_cached", guide_id=guide_id)
        self.assertEqual(guide["title"], title)
        if pixels:
            for url, expected in zip(urls, pixels, strict=True):
                if publication := guide.get("publicationId"):
                    image = peer.call("guides.get_published_image", guide_id=guide_id,
                                      publication_id=publication, url=url)
                else:
                    image = peer.call("images.get", url=url, allow_download=False)
                self.assertEqual(base64.b64decode(image["base64"], validate=True), expected)

    def legacy(self, enabled, urls):
        with self.peer(enabled) as old:
            old.call("images.set_limit", bytes=64 * MIB)
            publish(old, GUIDE, "First", urls)
            old.call("reader_positions.save", guide_key=f"7:{GUIDE}", scroll_top=103,
                     section_id="1", anchor_text="saved", anchor_offset=7)
            self.check_offline(old, GUIDE, "First", urls)
        receipt = self.settings / "guide-sources-v1" / f"{GUIDE}.json"
        self.assertEqual(json.loads(receipt.read_bytes())["version"] if receipt.exists() else 0,
                         int(enabled))

    def second_refresh(self, enabled):
        self.origin.pixels = tuple(padded(p) for p in EAST[1])
        self.legacy(enabled, QUOTA_URLS)
        with ExitStack() as stack:
            writer = stack.enter_context(self.peer())
            self.assertEqual(writer.call("reader_cache.stats")["images"]["diskBytes"], 24 * MIB)
            publish(writer, GUIDE, "Second", QUOTA_URLS, fresh=True)
            self.check_offline(writer, GUIDE, "Second", QUOTA_URLS)
            if not enabled:
                stack.close()
                writer = stack.enter_context(self.peer())
            stats = writer.call("reader_cache.stats")["images"]
            self.assertEqual(stats["diskLimitBytes"], 64 * MIB)
            try:
                publish(writer, GUIDE, "Third", QUOTA_URLS, fresh=True)
            except AssertionError as error:
                self.fail(f"another 24 MiB edition must fit under 64 MiB; after migration {stats}: {error}")
        with self.peer() as cold:
            self.check_offline(cold, GUIDE, "Third", QUOTA_URLS)
            self.assertEqual(cold.call("reader_positions.get", guide_key=f"7:{GUIDE}")["scroll_top"], 103)

    def test_next_equal_refresh_from_unenrolled_source(self):
        self.second_refresh(False)

    def test_next_equal_refresh_from_v1_source(self):
        self.second_refresh(True)

    def test_other_committed_legacy_guide_keeps_its_shared_bytes(self):
        self.legacy(False, URLS)
        with self.peer(False) as other:
            publish(other, OTHER, "Shared", URLS[:1])
        with self.peer() as writer:
            self.origin.pixels = WEST[1]
            publish(writer, GUIDE, "Second", URLS, fresh=True)
        with self.peer() as cold:
            self.check_offline(cold, OTHER, "Shared", URLS[:1], EAST[1][:1])
            self.check_offline(cold, GUIDE, "Second", URLS, WEST[1])

    def test_other_live_process_can_finish_existing_download_without_refetch(self):
        self.legacy(True, URLS)
        with self.peer(False) as other, self.peer() as writer:
            pending = stage(other, OTHER, "Downloading", URLS[:1])
            self.assertTrue(other.call("images.download", url=URLS[0]))
            self.origin.pixels = WEST[1]
            publish(writer, GUIDE, "Second", URLS, fresh=True)
            gets = self.origin.gets.copy()
            other.call("guides.commit_import", app_id="8", **pending)
            self.assertEqual(gets, self.origin.gets)
        with self.peer() as cold:
            self.check_offline(cold, OTHER, "Downloading", URLS[:1], EAST[1][:1])

    def interrupted_download(self, restart_writer):
        self.origin.pixels = tuple(padded(p) for p in EAST[1])
        self.legacy(True, QUOTA_URLS)
        with self.peer(False) as other, self.peer() as writer:
            stage(other, OTHER, "Interrupted", QUOTA_URLS)
            for url in QUOTA_URLS:
                self.assertTrue(other.call("images.download", url=url))
            publish(writer, GUIDE, "Second", QUOTA_URLS, fresh=True)
            other.crash()
            if restart_writer:
                writer.crash()
            else:
                publish(writer, GUIDE, "Third", QUOTA_URLS, fresh=True)
        with self.peer() as cold:
            self.assertEqual(cold.call("guides.download_status", guide_id=OTHER)["state"], "missing")
            if restart_writer:
                publish(cold, GUIDE, "Third", QUOTA_URLS, fresh=True)
            self.check_offline(cold, GUIDE, "Third", QUOTA_URLS)

    def test_cold_start_reclaims_after_current_writer_and_pending_peer_exit(self):
        self.interrupted_download(True)

    def test_next_refresh_recovers_after_only_the_pending_peer_exits(self):
        self.interrupted_download(False)

    def test_http_failure_and_discard_before_switch_preserve_old_legacy_images(self):
        self.legacy(True, URLS)
        for cancelled in (False, True):
            with self.subTest(cancelled=cancelled), self.peer() as writer:
                self.origin.pixels = WEST[1]
                token = stage(writer, GUIDE, "Interrupted", URLS, fresh=True)
                writer.call("guides.refresh_image", url=URLS[0], **token)
                if cancelled:
                    with pause_image(self.origin, 1, writer, **token) as request:
                        self.assertTrue(writer.call("guides.discard", **token))
                    self.assertFalse(writer.receive(request)["ok"])
                else:
                    self.origin.pixels = WEST[1][0], None
                    writer.rejected("guides.refresh_image", url=URLS[1], **token)
                writer.rejected("guides.commit_import", app_id="7", **token)
                writer.crash()
            with self.peer() as cold:
                self.check_offline(cold, GUIDE, "First", URLS, EAST[1])
                self.assertEqual(cold.call("reader_positions.get", guide_key=f"7:{GUIDE}")["scroll_top"], 103)


if __name__ == "__main__":
    unittest.main()
