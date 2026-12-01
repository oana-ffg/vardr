"""Exercise the real macOS launch callback after packaging the desktop app."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


@unittest.skipUnless(sys.platform == "darwin" and os.environ.get("VARDR_DESKTOP_BINARY"),
                     "requires a packaged macOS desktop binary")
class DesktopStartup(unittest.TestCase):
    def test_invalid_data_directory_reports_error_without_aborting(self):
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory) / "not-a-directory"
            home.write_text("This regular file must be preserved.\n")
            environment = dict(os.environ, VARDR_HOME=str(home), RUST_BACKTRACE="1")
            with subprocess.Popen([os.environ["VARDR_DESKTOP_BINARY"]], env=environment,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
                                  text=True) as app:
                try:
                    _, error = app.communicate(timeout=5)
                except subprocess.TimeoutExpired:
                    # With a GUI session the error dialog awaits its Quit button.
                    _, error = stop(app)
                else:
                    # A headless runner dismisses the dialog at once; its Quit exits with 1.
                    # A signal (such as SIGABRT, -6) or 0 would mean the error was not handled.
                    self.assertEqual(app.returncode, 1, error)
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
