"""Exercise the real macOS launch callback after packaging the desktop app."""
import ctypes
from ctypes import Structure, byref, c_bool, c_char_p, c_int, c_int64, c_long, c_uint32, c_uint64, c_uint8, c_void_p
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

STARTUP_TIMEOUT_SECONDS = 5.0
EXIT_TIMEOUT_SECONDS = 5.0
CLEANUP_TIMEOUT_SECONDS = 2.0
POLL_INTERVAL_SECONDS = 0.05
CPU_SAMPLE_SECONDS = 1.0
MAX_IDLE_CPU_SECONDS = 0.25


class _TimebaseInfo(Structure):
    _fields_ = [("numer", c_uint32), ("denom", c_uint32)]


class _RusageInfoV0(Structure):
    _fields_ = [
        ("ri_uuid", c_uint8 * 16),
        ("ri_user_time", c_uint64),
        ("ri_system_time", c_uint64),
        ("ri_pkg_idle_wkups", c_uint64),
        ("ri_interrupt_wkups", c_uint64),
        ("ri_pageins", c_uint64),
        ("ri_wired_size", c_uint64),
        ("ri_resident_size", c_uint64),
        ("ri_phys_footprint", c_uint64),
        ("ri_proc_start_abstime", c_uint64),
    ]


def process_cpu_seconds(pid):
    """Return total user + system CPU seconds consumed by `pid` on macOS."""
    lib = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
    lib.mach_timebase_info.argtypes = [ctypes.POINTER(_TimebaseInfo)]
    lib.mach_timebase_info.restype = c_int
    lib.proc_pid_rusage.argtypes = [c_int, c_int, c_void_p]
    lib.proc_pid_rusage.restype = c_int

    tb = _TimebaseInfo()
    if lib.mach_timebase_info(byref(tb)) != 0 or tb.denom == 0:
        raise RuntimeError("mach_timebase_info failed")
    usage = _RusageInfoV0()
    rusage_info_v0 = 0
    if lib.proc_pid_rusage(pid, rusage_info_v0, byref(usage)) != 0:
        raise RuntimeError(f"proc_pid_rusage failed for pid {pid}")
    ticks = usage.ri_user_time + usage.ri_system_time
    return (ticks * tb.numer / tb.denom) / 1e9


def onscreen_windows():
    """Return on-screen macOS window tuples of (window_number, owner_pid, owner_name)."""
    cg = ctypes.CDLL("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics")
    cf = ctypes.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")

    cg.CGWindowListCopyWindowInfo.argtypes = [c_uint32, c_uint32]
    cg.CGWindowListCopyWindowInfo.restype = c_void_p
    cf.CFArrayGetCount.argtypes = [c_void_p]
    cf.CFArrayGetCount.restype = c_long
    cf.CFArrayGetValueAtIndex.argtypes = [c_void_p, c_long]
    cf.CFArrayGetValueAtIndex.restype = c_void_p
    cf.CFDictionaryGetValue.argtypes = [c_void_p, c_void_p]
    cf.CFDictionaryGetValue.restype = c_void_p
    cf.CFNumberGetValue.argtypes = [c_void_p, c_long, c_void_p]
    cf.CFNumberGetValue.restype = c_bool
    cf.CFStringGetCString.argtypes = [c_void_p, c_char_p, c_long, c_uint32]
    cf.CFStringGetCString.restype = c_bool
    cf.CFRelease.argtypes = [c_void_p]

    k_on_screen_only = 1 << 0
    k_number_sint64 = 4
    k_utf8 = 0x08000100

    key_number = c_void_p.in_dll(cg, "kCGWindowNumber")
    key_pid = c_void_p.in_dll(cg, "kCGWindowOwnerPID")
    key_owner = c_void_p.in_dll(cg, "kCGWindowOwnerName")

    array = cg.CGWindowListCopyWindowInfo(k_on_screen_only, 0)
    if not array:
        raise RuntimeError("CGWindowListCopyWindowInfo returned NULL")
    try:
        windows = []
        for index in range(cf.CFArrayGetCount(array)):
            entry = cf.CFArrayGetValueAtIndex(array, index)
            number_ref = cf.CFDictionaryGetValue(entry, key_number)
            pid_ref = cf.CFDictionaryGetValue(entry, key_pid)
            owner_ref = cf.CFDictionaryGetValue(entry, key_owner)
            number = c_int64()
            pid = c_int64()
            if not (number_ref and pid_ref
                    and cf.CFNumberGetValue(number_ref, k_number_sint64, byref(number))
                    and cf.CFNumberGetValue(pid_ref, k_number_sint64, byref(pid))):
                continue
            owner = ""
            if owner_ref:
                buf = ctypes.create_string_buffer(256)
                if cf.CFStringGetCString(owner_ref, buf, len(buf), k_utf8):
                    owner = buf.value.decode("utf-8", errors="replace")
            windows.append((number.value, pid.value, owner))
        return windows
    finally:
        cf.CFRelease(array)


def user_notification_windows(windows):
    return {number for number, _, owner in windows if owner == "UserNotificationCenter"}


def pid_windows(windows, pid):
    return {number for number, owner_pid, _ in windows if owner_pid == pid}


@unittest.skipUnless(sys.platform == "darwin" and os.environ.get("VARDR_DESKTOP_BINARY"),
                     "requires a packaged macOS desktop binary")
class DesktopStartup(unittest.TestCase):
    def _wait_for_alert_window(self, app, before_notifications):
        deadline = time.monotonic() + STARTUP_TIMEOUT_SECONDS
        while time.monotonic() < deadline:
            if app.poll() is not None:
                return False, set()
            windows = onscreen_windows()
            new_notifications = user_notification_windows(windows) - before_notifications
            if new_notifications:
                return False, new_notifications
            if pid_windows(windows, app.pid):
                return True, set()
            time.sleep(POLL_INTERVAL_SECONDS)
        return False, set()

    def _assert_no_leftover_windows(self, pid, before_notifications):
        cleanup_deadline = time.monotonic() + CLEANUP_TIMEOUT_SECONDS
        remaining_own = pid_windows(onscreen_windows(), pid)
        while remaining_own and time.monotonic() < cleanup_deadline:
            time.sleep(POLL_INTERVAL_SECONDS)
            remaining_own = pid_windows(onscreen_windows(), pid)
        self.assertFalse(remaining_own, f"test alert window lingered after exit: {remaining_own}")

        after_notifications = user_notification_windows(onscreen_windows()) - before_notifications
        self.assertFalse(
            after_notifications,
            f"orphaned UserNotificationCenter alert left behind: {after_notifications}",
        )

    def test_invalid_data_directory_reports_error_without_aborting(self):
        before_notifications = user_notification_windows(onscreen_windows())
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory) / "not-a-directory"
            home.write_text("This regular file must be preserved.\n")
            environment = dict(
                os.environ,
                VARDR_HOME=str(home),
                RUST_BACKTRACE="1",
                VARDR_DEV_ALERT_CONTROL="1",
            )
            with subprocess.Popen(
                [os.environ["VARDR_DESKTOP_BINARY"]],
                env=environment,
                stdin=subprocess.PIPE,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
                text=True,
            ) as app:
                try:
                    presented, new_notifications = self._wait_for_alert_window(
                        app, before_notifications
                    )
                    if new_notifications:
                        _, error = stop(app)
                        self.fail(
                            "startup error must not use out-of-process UserNotificationCenter "
                            f"alerts: {new_notifications} ({error})"
                        )
                    if not presented:
                        if app.poll() is None:
                            _, error = stop(app)
                            self.fail(
                                f"startup error alert was neither presented in-process nor exited "
                                f"within {STARTUP_TIMEOUT_SECONDS}s: {error}"
                            )
                        _, error = app.communicate(timeout=EXIT_TIMEOUT_SECONDS)
                    else:
                        # An open windowless alert must stay idle, not spin tao's wake-up timer.
                        cpu_before = process_cpu_seconds(app.pid)
                        time.sleep(CPU_SAMPLE_SECONDS)
                        self.assertIsNone(app.poll(), "alert closed unexpectedly during idle check")
                        cpu_delta = process_cpu_seconds(app.pid) - cpu_before
                        self.assertLess(
                            cpu_delta,
                            MAX_IDLE_CPU_SECONDS,
                            f"open startup alert burned {cpu_delta:.3f}s CPU in "
                            f"{CPU_SAMPLE_SECONDS:.1f}s",
                        )
                        try:
                            _, error = app.communicate("click\n", timeout=EXIT_TIMEOUT_SECONDS)
                        except subprocess.TimeoutExpired:
                            _, error = stop(app)
                            self.fail(
                                f"clicking Quit on the startup alert did not exit within "
                                f"{EXIT_TIMEOUT_SECONDS}s: {error}"
                            )
                finally:
                    if app.poll() is None:
                        stop(app)

                self.assertEqual(app.returncode, 1, error)
                self._assert_no_leftover_windows(app.pid, before_notifications)

            self.assertIn("Could not open Vardr", error)
            self.assertIn(str(home), error)
            self.assertNotIn("panicked", error)
            self.assertEqual(home.read_text(), "This regular file must be preserved.\n")

    def test_invalid_data_directory_quits_cleanly_on_app_terminate(self):
        before_notifications = user_notification_windows(onscreen_windows())
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory) / "not-a-directory"
            home.write_text("This regular file must be preserved.\n")
            environment = dict(
                os.environ,
                VARDR_HOME=str(home),
                RUST_BACKTRACE="1",
                VARDR_DEV_ALERT_CONTROL="1",
            )
            with subprocess.Popen(
                [os.environ["VARDR_DESKTOP_BINARY"]],
                env=environment,
                stdin=subprocess.PIPE,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE,
                text=True,
            ) as app:
                try:
                    presented, new_notifications = self._wait_for_alert_window(
                        app, before_notifications
                    )
                    if new_notifications:
                        _, error = stop(app)
                        self.fail(
                            "startup error must not use out-of-process UserNotificationCenter "
                            f"alerts: {new_notifications} ({error})"
                        )
                    if not presented:
                        if app.poll() is None:
                            _, error = stop(app)
                            self.fail(
                                f"startup error alert was neither presented in-process nor exited "
                                f"within {STARTUP_TIMEOUT_SECONDS}s: {error}"
                            )
                        _, error = app.communicate(timeout=EXIT_TIMEOUT_SECONDS)
                        self.assertEqual(app.returncode, 1, error)
                    else:
                        try:
                            _, error = app.communicate("terminate\n", timeout=EXIT_TIMEOUT_SECONDS)
                        except subprocess.TimeoutExpired:
                            _, error = stop(app)
                            self.fail(
                                f"NSApplication::terminate: hung while startup alert was open: "
                                f"{error}"
                            )
                        self.assertEqual(app.returncode, 0, error)
                finally:
                    if app.poll() is None:
                        stop(app)

                self._assert_no_leftover_windows(app.pid, before_notifications)

            self.assertIn("Could not open Vardr", error)
            self.assertIn(str(home), error)
            self.assertNotIn("panicked", error)
            self.assertEqual(home.read_text(), "This regular file must be preserved.\n")


def stop(app):
    """Stop only this test UI, so teardown cannot hang CI."""
    app.terminate()
    try:
        return app.communicate(timeout=10)
    except subprocess.TimeoutExpired:
        app.kill()
        return app.communicate(timeout=10)
