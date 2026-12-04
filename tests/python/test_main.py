import asyncio
import sys
import tempfile
import threading
import types
import unittest
from pathlib import Path
from unittest import mock


PROJECT_ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(PROJECT_ROOT))
sys.path.insert(0, str(PROJECT_ROOT / "py_modules"))


class _TestLogger:
    def info(self, _message):
        pass

    def error(self, _message):
        pass


fake_decky = types.ModuleType("decky")
fake_decky.DECKY_PLUGIN_SETTINGS_DIR = ""
fake_decky.logger = _TestLogger()
sys.modules["decky"] = fake_decky

import main as plugin_main  # noqa: E402
from rust_sidecar import RustSidecar, RustSidecarError  # noqa: E402


def make_sidecar():
    sidecar = mock.Mock()
    sidecar.responses = {
        "positions.snapshot": {},
        "positions.repair_all": {
            "positions": {"repaired": False, "backup": None},
            "readerPositions": {"repaired": False, "backup": None},
        },
        "reader_positions.get": None,
        "guides.list": [],
        "hotkey.status": {
            "available": False,
            "button": "L4",
            "device": None,
            "running": True,
        },
    }

    def request(method, _params, **_kwargs):
        if _kwargs.get("on_sent") is not None:
            _kwargs["on_sent"]()
        response = sidecar.responses.get(method)
        if isinstance(response, Exception):
            raise response
        return response

    sidecar.request.side_effect = request
    return sidecar


class PluginBridgeTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.settings_directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.settings_directory.cleanup)
        plugin_main.decky.DECKY_PLUGIN_SETTINGS_DIR = self.settings_directory.name
        self.sidecar = make_sidecar()
        self.start_patch = mock.patch.object(
            plugin_main.RustSidecar, "start", return_value=self.sidecar
        )
        self.start = self.start_patch.start()
        self.addCleanup(self.start_patch.stop)
        self.plugins = []

    async def asyncTearDown(self):
        for plugin in self.plugins:
            plugin._stop_hotkey()
            plugin._stop_preloading()

    def plugin(self):
        plugin = plugin_main.Plugin()
        self.plugins.append(plugin)
        return plugin

    async def test_constructor_requires_the_one_rust_backend(self):
        plugin = self.plugin()

        self.assertIs(plugin._sidecar, self.sidecar)
        self.assertEqual(
            self.start.call_args.args[1],
            Path(self.settings_directory.name) / "positions.json",
        )
        self.assertIs(
            self.sidecar.set_event_callback.call_args.args[0].__self__, plugin
        )

    async def test_start_failure_is_not_replaced_with_a_python_writer(self):
        self.start.side_effect = RustSidecarError("missing")
        with self.assertRaisesRegex(RustSidecarError, "missing"):
            plugin_main.Plugin()
        self.start.assert_called_once()

    async def test_running_sidecar_failure_does_not_switch_writers(self):
        plugin = self.plugin()
        self.sidecar.responses["positions.snapshot"] = RustSidecarError("dead")

        with self.assertRaisesRegex(RustSidecarError, "dead"):
            await plugin.get_positions()
        with self.assertRaisesRegex(RustSidecarError, "dead"):
            await plugin.get_positions()

        self.assertIs(plugin._sidecar, self.sidecar)
        self.start.assert_called_once()

    async def test_hotkey_event_is_validated_forwarded_and_stopped(self):
        plugin = self.plugin()
        callback = self.sidecar.set_event_callback.call_args.args[0]
        loop = mock.Mock()
        loop.is_closed.return_value = False
        plugin._event_loop = loop
        event = {
            "version": 1,
            "button": "L4",
            "sequence": 7,
            "detectedAtUnixMs": 1001,
        }

        callback("grip_hotkey", event)
        callback("grip_hotkey", {**event, "sequence": True})

        loop.call_soon_threadsafe.assert_called_once_with(plugin._emit_hotkey, event)
        self.assertEqual((await plugin.get_hotkey_status())["button"], "L4")
        await plugin._unload()
        self.sidecar.set_event_callback.assert_called_with(None)
        self.sidecar.close.assert_called_once_with()

    async def test_hotkey_emit_uses_decky_event_and_ignores_stopped_loop(self):
        plugin = self.plugin()
        event = {
            "version": 1,
            "button": "L4",
            "sequence": 1,
            "detectedAtUnixMs": 1001,
        }
        plugin._event_loop = None
        with mock.patch.object(asyncio, "create_task") as create_task:
            plugin._emit_hotkey(event)
        create_task.assert_not_called()

        plugin._event_loop = asyncio.get_running_loop()
        with mock.patch.object(
            plugin_main.decky,
            "emit",
            new_callable=mock.AsyncMock,
            create=True,
        ) as emit:
            plugin._emit_hotkey(event)
            await asyncio.sleep(0)
        emit.assert_awaited_once_with("grip_hotkey", event)

    async def test_position_rpcs_forward_and_shape_snapshots(self):
        plugin = self.plugin()
        self.sidecar.responses["positions.snapshot"] = {
            "1:2": {"scroll_top": 12.5, "updated_at_ms": 34}
        }
        self.sidecar.responses["positions.save"] = {"scroll_top": 2}

        self.assertEqual(
            await plugin.get_positions(),
            {"1:2": {"scrollTop": 12.5, "updatedAt": 34}},
        )
        self.assertEqual(await plugin.save_position("1:2", 2), {"scroll_top": 2})
        self.sidecar.request.assert_any_call(
            "positions.save", {"guide_key": "1:2", "scroll_top": 2}
        )

    async def test_reader_position_and_repair_bridges_shape_only_for_frontend(self):
        plugin = self.plugin()
        saved = {
            "scroll_top": 4040.25,
            "section_id": "7667220",
            "anchor_text": "定位文本",
            "anchor_offset": -17.5,
            "updated_at_ms": 34,
        }
        self.sidecar.responses["reader_positions.get"] = saved
        self.sidecar.responses["reader_positions.save"] = saved
        self.sidecar.responses["positions.repair_all"]["positions"] = {
            "repaired": True,
            "backup": "/tmp/positions.bak",
        }

        expected = {
            "scrollTop": 4040.25,
            "sectionId": "7667220",
            "anchorText": "定位文本",
            "anchorOffset": -17.5,
            "updatedAt": 34,
        }
        self.assertEqual(await plugin.get_reader_position("1:2"), expected)
        self.assertEqual(
            await plugin.save_reader_position(
                "1:2", 4040.25, "7667220", "定位文本", -17.5
            ),
            expected,
        )
        repairs = await plugin.repair_position_stores()
        self.assertTrue(repairs["positions"]["repaired"])
        self.assertFalse(repairs["readerPositions"]["repaired"])

    async def test_store_repair_forwards_the_combined_rust_result(self):
        plugin = self.plugin()
        self.sidecar.responses["positions.repair_all"]["readerPositions"] = {
            "repaired": False, "backup": None, "error": "reader unavailable",
        }

        repairs = await plugin.repair_position_stores()

        self.assertFalse(repairs["positions"]["repaired"])
        self.assertEqual(repairs["readerPositions"]["error"], "reader unavailable")
        self.sidecar.request.assert_called_once_with("positions.repair_all", {})

    async def test_position_io_remains_serialized_when_cancelled(self):
        plugin = self.plugin()
        events = []
        first_started = threading.Event()
        release_first = threading.Event()

        def operation(label):
            events.append(f"{label}:start")
            if label == "first":
                first_started.set()
                release_first.wait(timeout=2)
            events.append(f"{label}:end")

        first = asyncio.create_task(plugin._run_io(operation, "first"))
        self.assertTrue(await asyncio.to_thread(first_started.wait, 1))
        first.cancel()
        second = asyncio.create_task(plugin._run_io(operation, "second"))
        await asyncio.sleep(0.02)
        self.assertNotIn("second:start", events)
        release_first.set()
        results = await asyncio.wait_for(
            asyncio.gather(first, second, return_exceptions=True), timeout=2
        )

        self.assertIsInstance(results[0], asyncio.CancelledError)
        self.assertEqual(
            events,
            ["first:start", "first:end", "second:start", "second:end"],
        )

    async def test_unload_waits_for_an_inflight_position_request(self):
        plugin = self.plugin()
        started = threading.Event()
        release = threading.Event()

        def request(method, _params, **_kwargs):
            if method == "imports.shutdown":
                return None
            self.assertEqual(method, "positions.snapshot")
            started.set()
            release.wait(timeout=2)
            return {}

        self.sidecar.request.side_effect = request
        request = asyncio.create_task(plugin.get_positions())
        self.assertTrue(await asyncio.to_thread(started.wait, 1))
        unloading = asyncio.create_task(plugin._unload())
        await asyncio.sleep(0.02)
        self.assertFalse(self.sidecar.close.called)
        release.set()
        await asyncio.wait_for(asyncio.gather(request, unloading), timeout=2)
        self.sidecar.close.assert_called_once_with()

    async def test_guides_run_concurrently_and_forward_force_refresh(self):
        plugin = self.plugin()
        first_started = threading.Event()
        release_first = threading.Event()

        def request(method, params, *, timeout=None):
            self.assertEqual(method, "guides.get")
            self.assertEqual(timeout, RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS)
            guide_id = params["guide_id"]
            if guide_id == "1":
                first_started.set()
                release_first.wait(timeout=2)
            return {
                "guideId": guide_id,
                "forceRefresh": params["force_refresh"],
            }

        self.sidecar.request.side_effect = request
        first = asyncio.create_task(plugin.get_guide("1"))
        try:
            self.assertTrue(await asyncio.to_thread(first_started.wait, 1))
            self.assertEqual(
                await asyncio.wait_for(plugin.get_guide("2", True), timeout=1),
                {"guideId": "2", "forceRefresh": True},
            )
        finally:
            release_first.set()
            await asyncio.wait_for(first, timeout=2)

    async def test_cache_preload_has_a_separate_cancelable_worker(self):
        plugin = self.plugin()
        started = threading.Event()
        release = threading.Event()
        calls = []

        def request(method, params, *, timeout=None):
            self.assertEqual(method, "guides.get_cached")
            self.assertEqual(timeout, RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS)
            guide_id = params["guide_id"]
            calls.append(guide_id)
            if guide_id == "1":
                started.set()
                release.wait(timeout=2)
            return None

        self.sidecar.request.side_effect = request
        first = asyncio.create_task(plugin.get_cached_guide("1", background=True))
        self.assertTrue(await asyncio.to_thread(started.wait, 1))
        second = asyncio.create_task(plugin.get_cached_guide("2", background=True))
        await asyncio.sleep(0)
        second.cancel()
        await asyncio.sleep(0)
        self.assertTrue(second.done())
        release.set()
        results = await asyncio.gather(first, second, return_exceptions=True)
        self.assertIsInstance(results[1], asyncio.CancelledError)
        self.assertEqual(calls, ["1"])

        plugin._stop_preloading()
        for background in (False, True):
            self.assertIsNone(await plugin.get_cached_guide("3", background=background))

    async def test_foreground_cache_read_bypasses_serial_background_warming(self):
        plugin = self.plugin()
        started, release = threading.Event(), threading.Event()
        calls = []

        def request(method, params, *, timeout=None):
            self.assertEqual(method, "guides.get_cached")
            self.assertEqual(timeout, RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS)
            guide_id = params["guide_id"]
            calls.append(guide_id)
            if guide_id == "1":
                started.set()
                if not release.wait(2):
                    raise TimeoutError("test release timed out")
            return {"guideId": guide_id}

        self.sidecar.request.side_effect = request
        first = asyncio.create_task(plugin.get_cached_guide("1", background=True))
        second = None
        try:
            self.assertTrue(await asyncio.to_thread(started.wait, 1))
            second = asyncio.create_task(plugin.get_cached_guide("2", background=True))
            self.assertEqual(
                await asyncio.wait_for(plugin.get_cached_guide("3"), timeout=1),
                {"guideId": "3"},
            )
            self.assertFalse(second.done())
            self.assertEqual(calls, ["1", "3"])
        finally:
            release.set()
            await asyncio.gather(first, *([second] if second else []), return_exceptions=True)
        self.assertEqual(await second, {"guideId": "2"})
        self.assertEqual(calls, ["1", "3", "2"])

        plugin._closing = True
        self.sidecar.request.reset_mock()
        for background in (False, True):
            self.assertIsNone(await plugin.get_cached_guide("5", background=background))
        self.sidecar.request.assert_not_called()

    async def test_guide_library_is_a_bounded_cache_only_sidecar_query(self):
        plugin = self.plugin()
        entries = [
            {
                "appId": "1113000",
                "guideId": "3414883877",
                "updatedAt": 300,
                "cache": {"title": "完整攻略"},
            }
        ]
        self.sidecar.responses["guides.list"] = entries

        self.assertIs(await plugin.get_guide_library("1113000"), entries)
        self.sidecar.request.assert_called_with(
            "guides.list",
            {"app_id": "1113000"},
            timeout=RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS,
        )

    async def test_cancelled_guide_rpc_does_not_wait_for_worker(self):
        plugin = self.plugin()
        started = threading.Event()
        release = threading.Event()
        cancellation_observed = asyncio.Event()

        def request(method, _params, *, timeout=None):
            self.assertEqual(method, "guides.get")
            self.assertEqual(timeout, RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS)
            started.set()
            release.wait(timeout=2)
            return {}

        async def call():
            try:
                return await plugin.get_guide("1")
            except asyncio.CancelledError:
                cancellation_observed.set()
                raise

        self.sidecar.request.side_effect = request
        task = asyncio.create_task(call())
        self.assertTrue(await asyncio.to_thread(started.wait, 1))
        task.cancel()
        for _ in range(5):
            if cancellation_observed.is_set():
                break
            await asyncio.sleep(0)
        self.assertTrue(cancellation_observed.is_set())
        release.set()
        result = await asyncio.gather(task, return_exceptions=True)
        self.assertIsInstance(result[0], asyncio.CancelledError)

    async def test_cancelled_offline_delete_waits_for_the_result(self):
        plugin = self.plugin()
        started = threading.Event()
        release = threading.Event()

        def request(method, params, *, timeout=None):
            self.assertEqual(method, "guides.remove_offline")
            self.assertEqual(params, {"guide_id": "1"})
            self.assertEqual(timeout, RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS)
            started.set()
            release.wait(timeout=2)
            return {"filesRemoved": 1}

        self.sidecar.request.side_effect = request
        task = asyncio.create_task(plugin.remove_offline_guide("1"))
        self.assertTrue(await asyncio.to_thread(started.wait, 1))
        task.cancel()
        await asyncio.sleep(0.02)
        self.assertFalse(task.done())
        release.set()

        result = await asyncio.wait_for(
            asyncio.gather(task, return_exceptions=True), timeout=2
        )
        self.assertIsInstance(result[0], asyncio.CancelledError)

    async def test_image_and_cache_admin_rpcs_forward_protocol_methods(self):
        plugin = self.plugin()
        self.sidecar.responses["images.get"] = {"fromCache": True}
        self.sidecar.responses["images.download"] = True
        self.sidecar.responses["guides.download_status"] = {
            "state": "partial", "completed": 13, "total": 61
        }
        self.sidecar.responses["guides.clear"] = {"filesRemoved": 1}
        self.sidecar.responses["guides.remove_offline"] = {"filesRemoved": 3}
        self.sidecar.responses["images.set_limit"] = {"diskLimitBytes": 268435456}
        self.sidecar.responses["images.clear"] = {"filesRemoved": 2}
        self.sidecar.responses["reader_cache.stats"] = {
            "guides": {"files": 0},
            "images": {"files": 0},
        }

        self.assertTrue(
            (
                await plugin.get_guide_image(
                    "https://images.steamusercontent.com/a.png", False
                )
            )["fromCache"]
        )
        self.assertEqual((await plugin.clear_guide_cache())["filesRemoved"], 1)
        self.assertEqual((await plugin.get_guide_download_status("1"))["state"], "partial")
        self.sidecar.request.assert_any_call(
            "guides.download_status",
            {"guide_id": "1"},
            timeout=RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS,
        )
        self.assertEqual(await plugin.download_guide_image("https://images.steamusercontent.com/a.png"), {"saved": True})
        self.sidecar.request.assert_any_call(
            "images.download",
            {"url": "https://images.steamusercontent.com/a.png"},
            timeout=RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS,
        )
        self.assertEqual((await plugin.remove_offline_guide("1"))["filesRemoved"], 3)
        self.assertEqual((await plugin.set_image_cache_limit(268435456))["diskLimitBytes"], 268435456)
        self.assertEqual((await plugin.clear_image_cache())["filesRemoved"], 2)
        self.assertEqual((await plugin.get_reader_cache_stats())["guides"]["files"], 0)
        self.sidecar.request.assert_any_call(
            "images.get",
            {
                "url": "https://images.steamusercontent.com/a.png",
                "allow_download": False,
            },
            timeout=RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS,
        )
        for method, params in (
            ("guides.clear", {}),
            ("guides.remove_offline", {"guide_id": "1"}),
            ("images.set_limit", {"bytes": 268435456}),
            ("images.clear", {}),
        ):
            self.sidecar.request.assert_any_call(
                method,
                params,
                timeout=RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS,
            )


    async def test_rendered_import_uses_fixed_capture_and_existing_prepared_transaction(self):
        plugin = self.plugin()
        guide = {"guideId": "heybox-249c72219fed", "sourceUrl": "https://www.xiaoheihe.cn/app/bbs/link/249c72219fed"}
        self.sidecar.responses["imports.capture"] = guide
        self.assertEqual(await plugin.capture_heybox(guide["sourceUrl"], "a" * 32), guide)
        self.sidecar.request.assert_called_once_with(
            "imports.capture", {"source_url": guide["sourceUrl"], "marker": "a" * 32},
            timeout=130, on_sent=mock.ANY,
        )
        self.assertFalse(plugin._capture_sends)
        self.sidecar.responses["guides.prepare_import"] = {"token": "import", "guide": guide}
        self.assertEqual((await plugin.prepare_imported_guide(guide))["token"], "import")
        self.sidecar.request.assert_called_with("guides.prepare_import", {"guide": guide}, timeout=RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS)

    async def test_cancel_capture_and_unload_stop_only_live_owned_work(self):
        plugin = self.plugin()
        started, release = threading.Event(), threading.Event()

        def request(method, _params, **kwargs):
            if method == "imports.capture":
                kwargs["on_sent"]()
                started.set()
                if not release.wait(2):
                    raise TimeoutError("test release timed out")
                raise RustSidecarError("capture canceled", kind="download")
            release.set()

        self.sidecar.request.side_effect = request
        for shutdown in (False, True):
            started.clear()
            release.clear()
            task = asyncio.create_task(plugin.capture_heybox("source", "a" * 32))
            try:
                self.assertTrue(await asyncio.to_thread(started.wait, 2))
                with self.assertRaisesRegex(ValueError, "正在使用"):
                    await plugin.capture_heybox("source", "a" * 32)
                await plugin.cancel_heybox_capture("b" * 32)
                self.assertFalse(task.done())
                if shutdown:
                    await plugin._unload()
                else:
                    await plugin.cancel_heybox_capture("a" * 32)
                with self.assertRaisesRegex(RustSidecarError, "canceled"):
                    await task
            finally:
                release.set()
        self.assertFalse(plugin._capture_sends)

    async def test_phone_pairing_forwards_exact_session_ids_to_rust(self):
        plugin = self.plugin()
        self.sidecar.responses["imports.phone_start"] = {"id": "second", "url": "http://deck.local/#token", "expiresAt": 600}
        self.sidecar.responses["imports.phone_get"] = {"state": "waiting"}
        self.assertEqual((await plugin.start_phone_import())["id"], "second")
        await plugin.stop_phone_import("first")
        self.assertEqual(await plugin.get_phone_import("second"), {"state": "waiting"})
        self.assertEqual(self.sidecar.request.call_args_list, [
            mock.call("imports.phone_start", {}),
            mock.call("imports.phone_stop", {"session_id": "first"}),
            mock.call("imports.phone_get", {"session_id": "second"}),
        ])

    async def test_capture_cancellation_waits_for_queued_request_write_or_failure(self):
        loop = asyncio.get_running_loop()
        loop_errors = []
        self.addCleanup(loop.set_exception_handler, loop.get_exception_handler())
        loop.set_exception_handler(lambda _loop, context: loop_errors.append(context))
        for explicit, fail_write in ((True, False), (False, False), (False, True)):
            with self.subTest(explicit=explicit, fail_write=fail_write):
                plugin = self.plugin()
                queued, start_worker = asyncio.Event(), asyncio.Event()
                finish_capture = threading.Event()
                calls = []
                run_io = plugin._run_executor_io

                async def queued_io(function, *args, **kwargs):
                    if not queued.is_set():
                        queued.set()
                        await start_worker.wait()
                    return await run_io(function, *args, **kwargs)

                def request(method, _params, **kwargs):
                    calls.append(method)
                    if method == "imports.capture":
                        if fail_write:
                            raise ValueError("write failed")
                        kwargs["on_sent"]()
                        if not finish_capture.wait(2):
                            raise TimeoutError("test release timed out")
                        raise RustSidecarError("canceled")
                    finish_capture.set()

                self.sidecar.request.side_effect = request
                with mock.patch.object(plugin, "_run_executor_io", side_effect=queued_io):
                    capture = asyncio.create_task(plugin.capture_heybox("source", "a" * 32))
                    await queued.wait()
                    if explicit:
                        cancellation = asyncio.create_task(plugin.cancel_heybox_capture("a" * 32))
                    else:
                        capture.cancel()
                        cancellation = capture
                    await asyncio.sleep(0)
                    self.assertFalse(cancellation.done())
                    self.assertFalse(calls)
                    if not explicit:
                        capture.cancel()  # Cleanup must survive another cancellation.
                    start_worker.set()
                    try:
                        results = await asyncio.wait_for(asyncio.gather(capture, cancellation, return_exceptions=True), 2)
                        self.assertIsInstance(results[0], RustSidecarError if explicit else asyncio.CancelledError)
                        self.assertEqual(calls, ["imports.capture", "imports.cancel_capture"])
                        self.assertFalse(plugin._capture_sends)
                        await asyncio.sleep(0)
                        self.assertEqual(loop_errors, [])
                    finally:
                        finish_capture.set()

    async def test_owned_operations_propagate_real_errors(self):
        plugin = self.plugin()
        for method, call in (
            ("positions.snapshot", plugin.get_positions),
            ("imports.capture", lambda: plugin.capture_heybox("source", "a" * 32)),
            ("imports.phone_start", plugin.start_phone_import),
        ):
            for error in (ValueError("invalid input"), RustSidecarError("transport failed")):
                with self.subTest(method=method, error=error):
                    self.sidecar.responses[method] = error
                    with self.assertRaises(type(error)) as raised:
                        await call()
                    self.assertIs(raised.exception, error)
        self.assertFalse(plugin._capture_sends)

    async def test_unload_rejects_new_receivers_and_captures_before_sidecar_closes(self):
        plugin = self.plugin()
        closing, release = threading.Event(), threading.Event()

        def slow_close():
            closing.set()
            release.wait(2)

        self.sidecar.close.side_effect = slow_close
        task = asyncio.create_task(plugin._unload())
        try:
            await asyncio.to_thread(closing.wait, 2)
            self.assertTrue(closing.is_set())
            with self.assertRaisesRegex(RuntimeError, "卸载"):
                await plugin.start_phone_import()
            with self.assertRaisesRegex(RuntimeError, "卸载"):
                await plugin.capture_heybox("source", "a" * 32)
            self.sidecar.request.assert_called_once_with("imports.shutdown", {})
        finally:
            release.set()
            await task
        self.assertEqual(await plugin.get_phone_import("closed"), {"state": "expired"})

    async def test_capture_submit_failure_releases_a_waiting_cancel(self):
        plugin = self.plugin()
        queued, fail_submission = asyncio.Event(), asyncio.Event()
        run_io = plugin._run_executor_io

        async def failing_executor(function, *args, **kwargs):
            if args[0] == "imports.capture":
                queued.set()
                await fail_submission.wait()
                raise RuntimeError("executor closed")
            return await run_io(function, *args, **kwargs)

        with mock.patch.object(plugin, "_run_executor_io", side_effect=failing_executor):
            capture = asyncio.create_task(plugin.capture_heybox("source", "a" * 32))
            await queued.wait()
            cancel = asyncio.create_task(plugin.cancel_heybox_capture("a" * 32))
            await asyncio.sleep(0)
            self.assertFalse(cancel.done())
            fail_submission.set()
            results = await asyncio.wait_for(asyncio.gather(capture, cancel, return_exceptions=True), 1)
        self.assertIsInstance(results[0], RuntimeError)
        self.assertIsNone(results[1])
        self.assertFalse(plugin._capture_sends)
        self.sidecar.request.assert_called_once_with("imports.cancel_capture", {"marker": "a" * 32})

    async def test_canceled_phone_start_waits_for_cleanup_before_allowing_retry(self):
        plugin = self.plugin()
        started, release = threading.Event(), threading.Event()
        calls = []

        def request(method, params, **_kwargs):
            calls.append((method, params))
            if method == "imports.phone_start":
                if not started.is_set():
                    started.set()
                    if not release.wait(2):
                        raise TimeoutError("test release timed out")
                    return {"id": "first"}
                return {"id": "second"}

        self.sidecar.request.side_effect = request
        task = asyncio.create_task(plugin.start_phone_import())
        try:
            self.assertTrue(await asyncio.to_thread(started.wait, 2))
            task.cancel()
            await asyncio.sleep(0)
            task.cancel()
            self.assertFalse(task.done())
            retry = asyncio.create_task(plugin.start_phone_import())
            await asyncio.sleep(0)
            self.assertFalse(retry.done())
            self.assertEqual(calls, [("imports.phone_start", {})])
            self.assertNotIn(("imports.phone_stop", {"session_id": "first"}), calls)
        finally:
            release.set()
        with self.assertRaises(asyncio.CancelledError):
            await task
        self.assertEqual(await retry, {"id": "second"})
        self.assertEqual(calls, [
            ("imports.phone_start", {}),
            ("imports.phone_stop", {"session_id": "first"}),
            ("imports.phone_start", {}),
        ])
        self.assertNotIn(("imports.phone_stop", {"session_id": "second"}), calls)

    async def test_unload_and_uninstall_keep_import_resources_ahead_of_sidecar_shutdown(self):
        for method, fail in (("_unload", False), ("_uninstall", False), ("_unload", True)):
            with self.subTest(method=method, fail=fail):
                plugin = self.plugin()
                events = []
                def request(name, _params):
                    events.append(name)
                    if fail:
                        raise RustSidecarError("shutdown failed")

                self.sidecar.request.side_effect = request
                self.sidecar.close.side_effect = lambda: events.append("sidecar")
                with (
                    mock.patch.object(plugin, "_stop_hotkey", side_effect=lambda: events.append("hotkey")),
                    mock.patch.object(plugin, "_stop_preloading", side_effect=lambda: events.append("preload")),
                ):
                    if fail:
                        with self.assertRaisesRegex(RustSidecarError, "shutdown failed"):
                            await getattr(plugin, method)()
                    else:
                        await getattr(plugin, method)()
                self.assertEqual(events, ["imports.shutdown", "hotkey", "preload", "sidecar"])

    async def test_offline_transaction_and_structured_image_errors(self):
        plugin = self.plugin()
        self.sidecar.responses["guides.prepare"] = {"token": "candidate", "guide": {"title": "New"}}
        self.sidecar.responses["guides.commit"] = {"title": "New"}
        self.sidecar.responses["guides.discard"] = True
        self.assertEqual((await plugin.prepare_guide("1", True))["token"], "candidate")
        self.assertEqual((await plugin.commit_guide("1", "candidate"))["title"], "New")
        self.assertTrue(await plugin.discard_guide("1", "candidate"))
        for method, params in (
            ("guides.prepare", {"guide_id": "1", "force_refresh": True}),
            ("guides.commit", {"guide_id": "1", "token": "candidate"}),
            ("guides.discard", {"guide_id": "1", "token": "candidate"}),
        ):
            self.sidecar.request.assert_any_call(method, params, timeout=RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS)
        for kind in ("capacity", "download", "transport"):
            self.sidecar.responses["images.download"] = RustSidecarError("image error", kind=kind)
            self.assertEqual(await plugin.download_guide_image("https://images.steamusercontent.com/a.png"), {"saved": False, "kind": kind, "error": "image error"})

    async def test_refresh_uses_the_candidates_token_and_reads_only_the_named_publication(self):
        plugin = self.plugin()
        guide = {"guideId": "heybox-0123456789ab"}
        self.sidecar.responses["guides.prepare_import"] = {"token": "stage", "refreshImages": True}
        await plugin.prepare_imported_guide(guide, True)
        self.sidecar.request.assert_called_with("guides.prepare_import", {"guide": guide, "force_refresh": True},
                                                timeout=RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS)
        url = "https://imgheybox.max-c.com/example.png"
        self.sidecar.responses["guides.refresh_image"] = True
        self.assertEqual(await plugin.refresh_guide_image(guide["guideId"], "stage", url), {"saved": True})
        self.sidecar.request.assert_called_with("guides.refresh_image", {"guide_id": guide["guideId"], "token": "stage", "url": url},
                                               timeout=RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS)
        self.sidecar.responses["guides.get_published_image"] = None
        self.assertIsNone(await plugin.get_guide_image(url, False, guide["guideId"], "a" * 32))
        self.sidecar.request.assert_called_with("guides.get_published_image", {"guide_id": guide["guideId"], "publication_id": "a" * 32, "url": url},
                                               timeout=RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS)

        self.sidecar.request.reset_mock()
        with self.assertRaises(ValueError):
            await plugin.get_guide_image(url, False, guide_id=guide["guideId"])
        self.sidecar.request.assert_not_called()

    async def test_reader_publication_preserves_the_selected_game_and_rejections(self):
        plugin = self.plugin()
        guide_id = "heybox-249c72219fed"
        for publication in (None, "a" * 32):
            self.sidecar.responses["guides.get_publication"] = publication
            self.assertEqual(await plugin.get_guide_publication(guide_id, "456"), publication)
            self.sidecar.request.assert_called_with(
                "guides.get_publication", {"guide_id": guide_id, "app_id": "456"},
                timeout=RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS,
            )
        self.sidecar.responses["guides.get_publication"] = RustSidecarError("withdrawn", kind="cache")
        with self.assertRaisesRegex(RustSidecarError, "withdrawn"):
            await plugin.get_guide_publication(guide_id, "456")

    async def test_linking_an_offline_copy_is_separate_from_downloading_and_preserves_failures(self):
        plugin = self.plugin()
        guide_id = "heybox-249c72219fed"
        params = {"guide_id": guide_id, "app_id": "456"}
        self.sidecar.responses["guides.link_offline"] = True
        self.assertIs(await plugin.link_offline_guide(guide_id, "456"), True)
        self.sidecar.request.assert_called_once_with(
            "guides.link_offline", params, timeout=RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS,
        )
        token = "a" * 32
        self.assertIs(await plugin.link_offline_guide(guide_id, "456", token), True)
        self.sidecar.request.assert_called_with(
            "guides.link_offline", {**params, "reimport_publication_id": token},
            timeout=RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS,
        )
        self.sidecar.responses["guides.link_offline"] = RustSidecarError("edition changed", kind="cache")
        with self.assertRaisesRegex(RustSidecarError, "edition changed"):
            await plugin.link_offline_guide(guide_id, "456")

    async def test_import_commit_uses_one_rust_rpc(self):
        plugin = self.plugin()
        guide_id = "heybox-249c72219fed"
        guide = {"guideId": guide_id, "title": "Imported"}
        self.sidecar.responses["guides.commit_import"] = guide
        self.assertIs(await plugin.commit_imported_guide(guide_id, "candidate", "1113000"), guide)
        self.sidecar.request.assert_called_once_with(
            "guides.commit_import", {"guide_id": guide_id, "token": "candidate", "app_id": "1113000"},
            timeout=RustSidecar.LONG_RESPONSE_TIMEOUT_SECONDS,
        )

    async def test_import_commit_validation_and_publication_failures_never_report_success(self):
        plugin = self.plugin()
        for error in (ValueError("invalid AppID"), RustSidecarError("publication failed"), RustSidecarError("association failed")):
            with self.subTest(error=error):
                self.sidecar.responses["guides.commit_import"] = error
                self.sidecar.request.reset_mock()
                with self.assertRaises(type(error)) as raised:
                    await plugin.commit_imported_guide("heybox-249c72219fed", "candidate", "1113000")
                self.assertIs(raised.exception, error)
                self.assertEqual(self.sidecar.request.call_count, 1)

    async def test_unload_and_cancellation_wait_for_import_association_and_reject_queued_commits(self):
        for cancel in (False, True):
            with self.subTest(cancel=cancel):
                plugin = self.plugin()
                publishing, release = threading.Event(), threading.Event()
                calls = []
                guide = {"guideId": "heybox-249c72219fed"}

                def request(method, _params, **_kwargs):
                    calls.append(method)
                    if method == "guides.commit_import":
                        publishing.set()
                        if not release.wait(2):
                            raise TimeoutError("test release timed out")
                        return guide
                    return None

                self.sidecar.request.side_effect = request
                self.sidecar.close.side_effect = lambda: calls.append("close")
                self.sidecar.close.reset_mock()
                committing = asyncio.create_task(plugin.commit_imported_guide(guide["guideId"], "candidate", "1113000"))
                try:
                    self.assertTrue(await asyncio.to_thread(publishing.wait, 2))
                    queued = asyncio.create_task(plugin.commit_imported_guide(guide["guideId"], "queued", "1113000"))
                    if cancel:
                        committing.cancel()
                    unloading = asyncio.create_task(plugin._unload())
                    await asyncio.sleep(0)
                    self.assertTrue(plugin._closing)
                    self.assertFalse(committing.done())
                    self.sidecar.close.assert_not_called()
                finally:
                    release.set()
                results = await asyncio.wait_for(asyncio.gather(committing, queued, unloading, return_exceptions=True), 2)
                if cancel:
                    self.assertIsInstance(results[0], asyncio.CancelledError)
                else:
                    self.assertIs(results[0], guide)
                self.assertIsInstance(results[1], RuntimeError)
                self.assertIn("卸载", str(results[1]))
                self.assertIsNone(results[2])
                self.assertEqual(calls, ["guides.commit_import", "imports.shutdown", "close"])


if __name__ == "__main__":
    unittest.main()
