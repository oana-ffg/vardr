"""Exercise the real macOS launch callback after packaging the desktop app."""
import ctypes
from ctypes import byref, c_bool, c_char_p, c_int64, c_long, c_uint32, c_void_p
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest

STARTUP_TIMEOUT_SECONDS = 5.0
CLEANUP_TIMEOUT_SECONDS = 2.0
POLL_INTERVAL_SECONDS = 0.05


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
    def test_invalid_data_directory_reports_error_without_aborting(self):
        before_notifications = user_notification_windows(onscreen_windows())
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory) / "not-a-directory"
            home.write_text("This regular file must be preserved.\n")
            environment = dict(os.environ, VARDR_HOME=str(home), RUST_BACKTRACE="1")
            with subprocess.Popen([os.environ["VARDR_DESKTOP_BINARY"]], env=environment,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
                                  text=True) as app:
                presented_in_process = False
                new_notifications = set()
                terminated_by_test = False
                try:
                    deadline = time.monotonic() + STARTUP_TIMEOUT_SECONDS
                    while time.monotonic() < deadline:
                        if app.poll() is not None:
                            break
                        windows = onscreen_windows()
                        new_notifications = user_notification_windows(windows) - before_notifications
                        if new_notifications:
                            break
                        if pid_windows(windows, app.pid):
                            presented_in_process = True
                            break
                        time.sleep(POLL_INTERVAL_SECONDS)

                    if app.poll() is None:
                        terminated_by_test = True
                        _, error = stop(app)
                    else:
                        _, error = app.communicate(timeout=10)
                finally:
                    if app.poll() is None:
                        stop(app)

                self.assertFalse(
                    new_notifications,
                    f"startup error must not use out-of-process UserNotificationCenter alerts: {error}",
                )
                if terminated_by_test:
                    self.assertTrue(
                        presented_in_process,
                        f"startup error alert was neither presented in-process nor exited within "
                        f"{STARTUP_TIMEOUT_SECONDS}s: {error}",
                    )
                    # Accept intentional SIGTERM cleanup or a concurrent natural exit(1).
                    self.assertIn(app.returncode, (-signal.SIGTERM, 1), error)
                else:
                    # Any natural early exit must come from the Quit handler (exit 1),
                    # never SIGABRT (-6), another signal, or exit 0.
                    self.assertEqual(app.returncode, 1, error)

                cleanup_deadline = time.monotonic() + CLEANUP_TIMEOUT_SECONDS
                remaining_own = pid_windows(onscreen_windows(), app.pid)
                while remaining_own and time.monotonic() < cleanup_deadline:
                    time.sleep(POLL_INTERVAL_SECONDS)
                    remaining_own = pid_windows(onscreen_windows(), app.pid)
                self.assertFalse(remaining_own, f"test alert window lingered after exit: {remaining_own}")

                after_notifications = user_notification_windows(onscreen_windows()) - before_notifications
                self.assertFalse(
                    after_notifications,
                    f"orphaned UserNotificationCenter alert left behind: {after_notifications}",
                )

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
