# Credential/archive regressions adapted from Ratatoskr (MIT, Oana Goge).
from contextlib import ExitStack, contextmanager, redirect_stderr, redirect_stdout
import io
import json
import os
from pathlib import Path
import plistlib
import stat
import signal
import sys
import subprocess
import tempfile
import tarfile
from types import SimpleNamespace
import unittest
from unittest.mock import ANY, call, patch
import zipfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from macos_signing import (APP, accepted, cleanup_preserving_error, extract_updater,
                          notarize, notary_command, pack_updater,
                          remove_keychain, run, security, sign, validate_candidate_archive,
                          verify_entitlements, verify_publisher as verify)
import macos_signing


requires_directory_descriptors = unittest.skipUnless(
    os.open in os.supports_dir_fd, "requires POSIX directory descriptors")


class NotaryContainerTests(unittest.TestCase):
    # The attach response is hdiutil's HFS+ plist shape on macOS 27.0.1.
    whole = "/dev/disk41"
    volume = "/dev/disk41s1"
    dummy_key = b"dummy notarization input"
    malformed_xml = b'<?xml version="1.0"?><plist><date>invalid</date></plist>'

    def setUp(self):
        stack = ExitStack()
        self.addCleanup(stack.close)
        directory = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        stack.enter_context(patch.dict(os.environ, {"TMPDIR": str(directory)}))
        self.local_mount = directory / "mounted-volume"
        self.local_mount.mkdir()
        self.key = self.local_mount / "private" / "credential.p8"
        self.name = "VardrNotary-1a2b3c4d"
        self.mount = Path("/Volumes") / self.name
        self.reported_mount = self.mount
        self.device = None
        self.mounted = False
        self.image = None
        self.ownership = {"GlobalPermissionsEnabled": True}
        self.reported_device = self.volume
        self.info_mount = self.mount
        self.device_id = self.local_mount.stat().st_dev
        self.attach_error = None
        self.attach_output = None
        self.mount_on_attach = True
        self.eject_failures = 0
        self.force_unmount_fails = False
        self.device_after_failed_eject = self.whole
        self.keep_attached = False
        self.bad_readback = False
        self.events = []
        self.eject_count = 0
        self.fds = set()
        self.open_calls = []
        self.existing_key = False
        self.open_file = os.open
        self.close_file = os.close
        self.stat_file = os.stat
        self.metadata = {"key_id": "ABCDE12345", "issuer_id": "00000000-0000-0000-0000-000000000000"}
        stack.enter_context(patch("macos_signing.notary_credentials", return_value=(self.metadata, self.dummy_key)))
        self.token_hex = stack.enter_context(patch("macos_signing.secrets.token_hex", return_value="1a2b3c4d"))
        stack.enter_context(patch("macos_signing.subprocess.run", side_effect=self.command))
        stack.enter_context(patch("macos_signing.os.path.ismount", side_effect=lambda path: self.mounted and path == self.reported_mount))
        stack.enter_context(patch("macos_signing.os.open", side_effect=self.open_mount_file))
        stack.enter_context(patch("macos_signing.os.close", side_effect=self.close_mount_file))
        stack.enter_context(patch("macos_signing.os.stat", side_effect=self.stat_volume_device))

    def open_mount_file(self, path, flags, mode=0o777, *, dir_fd=None):
        if path == self.mount or dir_fd in self.fds:
            self.open_calls.append((path, flags, mode))
            if path == "credential.p8" and self.existing_key:
                self.key.write_bytes(b"existing file")
            fd = self.open_file(self.local_mount if path == self.mount else path, flags, mode, dir_fd=dir_fd)
            self.fds.add(fd)
            return fd
        return self.open_file(path, flags, mode, dir_fd=dir_fd)

    def close_mount_file(self, fd):
        self.fds.discard(fd)
        self.close_file(fd)

    def stat_volume_device(self, path, *args, **kwargs):
        if path == self.volume:
            return SimpleNamespace(st_rdev=self.device_id)
        return self.stat_file(path, *args, **kwargs)

    def attach_entities(self):
        return [
            {"dev-entry": self.volume, "content-hint": "Apple_HFS",
             "mount-point": str(self.reported_mount), "potentially-mountable": True,
             "unmapped-content-hint": "48465300-0000-11AA-AA11-00306543ECAC", "volume-kind": "hfs"},
            {"dev-entry": self.whole, "content-hint": "GUID_partition_scheme",
             "potentially-mountable": False, "unmapped-content-hint": "GUID_partition_scheme"},
        ]

    def image_info(self):
        # A separate image of the same basename must never be ejected.
        other = {"image-path": str(self.image.parent.parent / "other" / self.image.name),
                 "system-entities": [{"dev-entry": "/dev/disk999", "content-hint": "GUID_partition_scheme"}]}
        if self.device is None:
            return plistlib.dumps({"images": [other]})
        entities = [{"dev-entry": self.device, "content-hint": "GUID_partition_scheme"},
                    {"dev-entry": self.volume, "content-hint": "48465300-0000-11AA-AA11-00306543ECAC"}]
        if self.mounted:
            entities[1]["mount-point"] = str(self.info_mount)
        # Match the canonical path even when the reported path contains "..".
        image = self.image.parent / ".." / self.image.parent.name / self.image.name
        return plistlib.dumps({"images": [other, {"image-path": str(image), "system-entities": entities}]})

    def command(self, argv, **kwargs):
        self.events.append(tuple(argv))
        tool, *args = argv
        output = b""
        exit_code = 0
        if tool == "xcrun":
            self.assertEqual(args, ["--find", "notarytool"])
            output = b"/mock/notarytool"
        elif tool == "/usr/bin/hdiutil" and args[0] == "create":
            self.image = Path(args[-1])
            self.image.write_bytes(b"encrypted image fixture")
        elif tool == "/usr/bin/hdiutil" and args[0] == "attach":
            self.device, self.mounted = self.whole, self.mount_on_attach
            if self.attach_error:
                raise self.attach_error
            output = self.attach_output if self.attach_output is not None else plistlib.dumps(
                {"system-entities": self.attach_entities()})
        elif tool == "/usr/bin/hdiutil" and args == ["info", "-plist"]:
            output = self.malformed_xml if self.bad_readback and self.eject_count else self.image_info()
        elif tool == "/usr/sbin/diskutil" and args[:2] == ["info", "-plist"]:
            output = plistlib.dumps({"DeviceNode": self.reported_device, "MountPoint": str(self.mount),
                                     **self.ownership})
        elif tool == "/usr/sbin/diskutil" and args[0] == "eject":
            self.assertFalse(self.fds, "volume descriptors must close before eject")
            self.eject_count += 1
            if self.eject_failures:
                self.eject_failures -= 1
                self.device = self.device_after_failed_eject
                self.mounted = self.device is not None
                exit_code = 1
            elif not self.keep_attached:
                self.device, self.mounted = None, False
        elif tool == "/usr/sbin/diskutil" and args[:2] == ["unmountDisk", "force"]:
            self.assertFalse(self.fds, "volume descriptors must close before forced unmount")
            if self.force_unmount_fails:
                exit_code = 1
            else:
                self.mounted = False
        elif tool == "/usr/bin/xattr":
            self.assertTrue((self.local_mount / ".metadata_never_index").is_file())
            self.assertFalse(self.key.exists())
        elif tool == "/mock/notarytool":
            self.assertFalse(self.fds, "volume descriptors must close before notarytool")
            self.assertEqual(self.key.read_bytes(), self.dummy_key)
            self.assertEqual(stat.S_IMODE(self.key.stat().st_mode), 0o600)
            self.assertEqual(Path(args[args.index("--key") + 1]), self.mount / "private" / "credential.p8")
        else:
            self.fail(f"Unexpected command: {argv}")
        return subprocess.CompletedProcess(argv, exit_code, stdout=output, stderr=b"busy" if exit_code else b"")

    def invoke(self):
        return notary_command("unused-dummy-entry", "submit", "dummy.zip")

    def assert_clean(self):
        self.assertIsNone(self.device)
        self.assertFalse(self.mounted)
        self.assertFalse(self.image.parent.exists())
        self.assertFalse(self.fds)

    def assert_rejected_and_cleaned(self, message):
        with self.assertRaisesRegex(ValueError, message):
            self.invoke()
        self.assertNotIn("/mock/notarytool", [event[0] for event in self.events])
        self.assertEqual(self.events[-2], ("/usr/sbin/diskutil", "eject", self.whole))
        self.assert_clean()

    @requires_directory_descriptors
    def test_create_and_attach_use_random_label_and_system_mount(self):
        self.assertEqual(self.invoke().returncode, 0)
        self.token_hex.assert_called_once_with(4)
        self.assertEqual(self.events[1], ("/usr/bin/hdiutil", "create", "-size", "64m", "-fs", "HFS+",
                                          "-layout", "GPTSPUD", "-volname", self.name, "-encryption", "AES-256",
                                          "-stdinpass", "-type", "UDIF", str(self.image)))
        self.assertEqual(self.events[2], ("/usr/bin/hdiutil", "attach", "-owners", "on", "-nobrowse",
                                          "-noautoopen", "-stdinpass", "-plist", str(self.image)))
        self.assertIn((".metadata_never_index", os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600),
                      self.open_calls)
        self.assertFalse(self.key.exists())
        self.assert_clean()

    def test_rejects_noncanonical_mounts(self):
        for mount in [Path(str(self.mount) + " 1"), Path("/System/Volumes") / self.name]:
            with self.subTest(mount=mount):
                self.reported_mount = mount
                self.assert_rejected_and_cleaned("Unexpected credential volume mount")

    def test_rejects_malformed_or_multi_volume_attach_plists(self):
        entities = self.attach_entities()
        extra = {**entities[0], "dev-entry": "/dev/disk41s2", "mount-point": "/Volumes/other"}
        for output in [b"invalid plist", self.malformed_xml, plistlib.dumps({"system-entities": [42]}),
                       plistlib.dumps({"system-entities": [*entities, extra]}),
                       plistlib.dumps({"system-entities": [*entities, entities[1]]})]:
            with self.subTest(output=output):
                self.attach_output = output
                self.assert_rejected_and_cleaned("plist|exactly one")

    def test_rejects_mount_that_does_not_match_exact_image(self):
        self.info_mount = Path("/Volumes/other")
        self.assert_rejected_and_cleaned("does not match the attached image")

    def test_rejects_diskutil_device_mismatch(self):
        self.reported_device = "/dev/disk75s1"
        self.assert_rejected_and_cleaned("does not match the mounted device")

    @requires_directory_descriptors
    def test_rejects_mount_descriptor_on_wrong_device(self):
        self.device_id += 1
        self.assert_rejected_and_cleaned("mount changed before opening")

    def test_rejects_disabled_or_missing_ownership(self):
        for ownership in [{"GlobalPermissionsEnabled": False}, {}]:
            with self.subTest(ownership=ownership):
                self.ownership = ownership
                self.assert_rejected_and_cleaned("Ownership is disabled")

    @requires_directory_descriptors
    def test_rejects_wrong_private_directory_uid_or_mode(self):
        fstat = os.fstat

        def directory_stat(fd):
            info = fstat(fd)
            if self.key.parent.is_dir() and info.st_ino == self.key.parent.stat().st_ino:
                return SimpleNamespace(st_dev=info.st_dev, st_ino=info.st_ino, st_uid=uid, st_mode=mode)
            return info

        for uid, mode in [(os.getuid() + 1, stat.S_IFDIR | 0o700), (os.getuid(), stat.S_IFDIR | 0o755)]:
            with self.subTest(uid=uid, mode=mode), patch("macos_signing.os.fstat", side_effect=directory_stat):
                self.assert_rejected_and_cleaned("Credential directory is not private")
                self.assertFalse(self.key.exists())
                self.key.parent.rmdir()

    @requires_directory_descriptors
    def test_exclusive_create_never_removes_an_existing_object(self):
        self.existing_key = True
        with self.assertRaises(FileExistsError):
            self.invoke()
        self.assertEqual(self.key.read_bytes(), b"existing file")
        self.assert_clean()

    @requires_directory_descriptors
    def test_partial_key_write_still_removes_created_key(self):
        fdopen = os.fdopen

        @contextmanager
        def fail_write(fd, *args, **kwargs):
            with fdopen(fd, *args, **kwargs) as file:
                write = file.write

                def incomplete_write(data):
                    write(data[:4])
                    raise OSError("test write error")

                with patch.object(file, "write", side_effect=incomplete_write):
                    yield file

        with patch("macos_signing.os.fdopen", side_effect=fail_write):
            with self.assertRaisesRegex(OSError, "test write error"):
                self.invoke()
        self.assertFalse(self.key.exists())
        self.assert_clean()

    @requires_directory_descriptors
    def test_unlink_failure_still_detaches_and_surfaces_the_error(self):
        unlink = os.unlink

        def fail_key_unlink(path, **kwargs):
            if path == "credential.p8":
                raise PermissionError("test unlink error")
            unlink(path, **kwargs)

        with patch("macos_signing.os.unlink", side_effect=fail_key_unlink):
            with self.assertRaisesRegex(ValueError, "Could not remove the notary key: test unlink error"):
                self.invoke()
        self.assertTrue(self.key.exists())  # The fixture stands in for the encrypted volume.
        self.assert_clean()

    def test_half_attached_image_is_ejected_without_a_mount_path(self):
        self.mount_on_attach = False
        self.attach_output = plistlib.dumps({"system-entities": self.attach_entities()[1:]})
        self.assert_rejected_and_cleaned("Expected exactly one mounted")

    @requires_directory_descriptors
    def test_eject_retry_checks_the_exact_image_and_removes_key_first(self):
        self.eject_failures = 1
        command = self.command

        def assert_key_removed(argv, **kwargs):
            if argv[:2] == ["/usr/sbin/diskutil", "eject"]:
                self.assertFalse(self.key.exists())
            return command(argv, **kwargs)

        with patch("macos_signing.subprocess.run", side_effect=assert_key_removed):
            self.assertEqual(self.invoke().returncode, 0)
        info = ("/usr/bin/hdiutil", "info", "-plist")
        eject = ("/usr/sbin/diskutil", "eject", self.whole)
        force = ("/usr/sbin/diskutil", "unmountDisk", "force", self.whole)
        self.assertEqual(self.events[-7:], [info, eject, info, force, info, eject, info])
        self.assert_clean()

    @requires_directory_descriptors
    def test_verified_eject_recovers_from_a_failed_forced_unmount(self):
        self.eject_failures = 1
        self.force_unmount_fails = True
        self.assertEqual(self.invoke().returncode, 0)
        self.assertEqual(self.eject_count, 2)
        self.assert_clean()

    @requires_directory_descriptors
    def test_force_retry_skips_a_device_that_no_longer_backs_the_image(self):
        self.eject_failures = 1
        self.device_after_failed_eject = None
        self.assertEqual(self.invoke().returncode, 0)
        self.assertNotIn("unmountDisk", [event[1] for event in self.events])
        self.assertEqual(self.eject_count, 1)
        self.assert_clean()

    @requires_directory_descriptors
    def test_force_retry_skips_a_reassigned_disk_number_and_retains_the_image(self):
        self.eject_failures = 1
        self.device_after_failed_eject = "/dev/disk72"
        with self.assertRaisesRegex(ValueError, "retained credential image"):
            self.invoke()
        self.assertNotIn("unmountDisk", [event[1] for event in self.events])
        self.assertEqual(self.eject_count, 1)
        self.assertTrue(self.image.is_file())
        self.assertFalse(self.key.exists())

    @requires_directory_descriptors
    def test_still_attached_after_force_retains_image(self):
        self.eject_failures = 1
        self.keep_attached = True
        with self.assertRaisesRegex(ValueError, "retained credential image.*credential.dmg"):
            self.invoke()
        self.assertIn(("/usr/sbin/diskutil", "unmountDisk", "force", self.whole), self.events)
        self.assertTrue(self.image.is_file())
        self.assertFalse(self.key.exists())

    @requires_directory_descriptors
    def test_unverifiable_detachment_retains_image(self):
        self.bad_readback = True
        with self.assertRaisesRegex(ValueError, "retained credential image.*Invalid hdiutil info plist"):
            self.invoke()
        self.assertTrue(self.image.is_file())

    def test_attach_timeout_is_redacted_and_still_ejects_the_image(self):
        self.mount_on_attach = False
        self.attach_error = subprocess.TimeoutExpired(["hdiutil", "sensitive argument"], 60,
                                                      output=b"sensitive output", stderr=b"sensitive error")
        self.assert_rejected_and_cleaned("^hdiutil timed out after 60s$")

    def test_run_timeout_is_passed_to_subprocess_and_diagnostics_are_redacted(self):
        timeout = subprocess.TimeoutExpired(["tool", "private argument"], 4, output=b"private command output")
        with patch("macos_signing.subprocess.run", side_effect=timeout) as consumer:
            with self.assertRaisesRegex(ValueError, "^tool timed out after 4s$") as error:
                run("/some/path/tool", "private argument", data=b"private input", sensitive=True, timeout=4)
        self.assertEqual(consumer.call_args.kwargs["timeout"], 4)
        self.assertTrue(error.exception.__suppress_context__)


class LocalPublisherBoundaries(unittest.TestCase):

    def test_credential_commands_do_not_expose_failure_output(self):
        failure = subprocess.CompletedProcess([], 1, stdout=b"private output", stderr=b"private output")
        with patch("macos_signing.subprocess.run", return_value=failure):
            with self.assertRaisesRegex(ValueError, "credential output suppressed") as error:
                run("gopass", "show", "entry", sensitive=True)
            self.assertNotIn("private output", str(error.exception))

    def test_keychain_diagnostics_redact_supplied_password(self):
        for password in ["secret-password", "-secret-password"]:
            failure = subprocess.CompletedProcess([], 1, stdout=b"", stderr=f"SecKeychainItemImport: {password} rejected".encode())
            with patch("macos_signing.subprocess.run", return_value=failure) as consumer:
                with self.assertRaises(ValueError) as error:
                    security("import", "encrypted.p12", "-P", password, redactions=(password,))
                self.assertNotIn(password, str(error.exception))
                self.assertNotIn(password, str(consumer.call_args.args))
                self.assertIn(password.encode(), consumer.call_args.kwargs["input"])

    @unittest.skipUnless(sys.platform == "darwin", "requires macOS codesign")
    def test_valid_ad_hoc_code_is_rejected_as_publisher_code(self):
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "main.c"
            binary = Path(directory) / "probe"
            source.write_text("int main(void) { return 0; }\n")
            run("xcrun", "clang", source, "-o", binary)
            run("codesign", "--force", "--sign", "-", "--identifier", "ratatoskr", binary)
            run("codesign", "--verify", "--strict", binary)
            with self.assertRaisesRegex(ValueError, "codesign failed"):
                verify(binary, "ratatoskr", "ABCDE12345")

    def test_only_final_apple_acceptance_passes(self):
        accepted({"status": "Accepted"})
        for result in [{}, {"status": "Rejected"}, {"status": "In Progress"}]:
            with self.assertRaisesRegex(ValueError, "did not accept"):
                accepted(result)


    def test_candidate_rejects_path_traversal_and_external_symlinks(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "candidate.zip"
            for name in ["/outside", f"{APP}/../outside", "outside/file", "outside\\file"]:
                with zipfile.ZipFile(path, "w") as archive:
                    archive.writestr(name, "untrusted candidate")
                with self.assertRaises(ValueError):
                    validate_candidate_archive(path)
            for target in ["/outside", "../../outside"]:
                with zipfile.ZipFile(path, "w") as archive:
                    link = zipfile.ZipInfo(f"{APP}/escape")
                    link.external_attr = (stat.S_IFLNK | 0o777) << 16
                    archive.writestr(link, target)
                with self.assertRaisesRegex(ValueError, "link or special"):
                    validate_candidate_archive(path)

    def test_candidate_rejects_links_special_files_and_appledouble(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "candidate.zip"
            for mode in [stat.S_IFLNK, stat.S_IFIFO, stat.S_IFCHR]:
                with zipfile.ZipFile(path, "w") as archive:
                    link = zipfile.ZipInfo(f"{APP}/link")
                    link.external_attr = (mode | 0o777) << 16
                    archive.writestr(link, "internal-or-external-target")
                with self.assertRaisesRegex(ValueError, "link or special"):
                    validate_candidate_archive(path)
            for name in [f"__MACOSX/{APP}/metadata", f"{APP}/Contents/._binary"]:
                with zipfile.ZipFile(path, "w") as archive:
                    archive.writestr(name, "metadata")
                with self.assertRaises(ValueError):
                    validate_candidate_archive(path)

    def test_updater_archive_roundtrip_has_only_app_files_without_metadata(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            app = root / APP
            (app / "Contents/MacOS").mkdir(parents=True)
            payload = app / "Contents/MacOS/ratatoskr"
            payload.write_bytes(b"public binary bytes")
            if sys.platform == "darwin":
                run("/usr/bin/xattr", "-w", "com.ratatoskr.archive-test", "metadata", app)
            archive = root / "updater.tar.gz"
            pack_updater(app, archive)
            with tarfile.open(archive) as file:
                names = file.getnames()
            self.assertEqual(names, [APP, f"{APP}/Contents", f"{APP}/Contents/MacOS", f"{APP}/Contents/MacOS/ratatoskr"])
            output = root / "extracted"
            extract_updater(archive, output)
            self.assertEqual((output / APP / "Contents/MacOS/ratatoskr").read_bytes(), payload.read_bytes())

    def test_updater_rejects_appledouble_paths_before_extraction(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name in [f"._{APP}", f"{APP}/Contents/MacOS/._ratatoskr", f"{APP}/../escape"]:
                archive = root / "unsafe.tar.gz"
                with tarfile.open(archive, "w:gz") as file:
                    member = tarfile.TarInfo(name)
                    member.size = 1
                    file.addfile(member, io.BytesIO(b"x"))
                destination = root / "must-not-be-created"
                with self.assertRaisesRegex(ValueError, "Unsafe updater"):
                    extract_updater(archive, destination)
                self.assertFalse(destination.exists())

    def test_cleanup_failure_keeps_original_failure_visible(self):
        def fail_cleanup():
            raise OSError("cannot remove credential container")
        with self.assertRaisesRegex(ValueError, "build failed; credential cleanup failed"):
            try:
                raise ValueError("build failed")
            finally:
                cleanup_preserving_error(fail_cleanup)


    def test_failed_keychain_deletion_locks_and_preserves_the_container(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            keychain = root / "owned.keychain-db"
            keychain.write_bytes(b"encrypted test fixture")
            with patch("macos_signing.run", side_effect=[ValueError("deletion failed"), b""]) as consumer:
                with self.assertRaisesRegex(ValueError, "deletion failed"):
                    remove_keychain(root, keychain)
            self.assertEqual(consumer.call_args.args[1], "lock-keychain")
            self.assertTrue(keychain.exists())


    def test_notary_parsing_preserves_receipts_and_rejection_logs(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            artifact = root / "public.zip"
            artifact.write_bytes(b"public candidate")
            log = root / "notary.json"
            for status in ["Accepted", "Invalid", "In Progress"]:
                response = subprocess.CompletedProcess([], 0, stdout=json.dumps({"id": "submission", "status": status}).encode(), stderr=b"")
                replies = [response, subprocess.CompletedProcess([], 0, stdout=b'{"issues":[]}', stderr=b"")]
                with patch("macos_signing.notary_command", side_effect=replies) as command, redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
                    if status == "Accepted":
                        notarize(artifact, "entry", log)
                    else:
                        with self.assertRaisesRegex(ValueError, "did not accept"):
                            notarize(artifact, "entry", log)
                    self.assertEqual(command.call_count, 2 if status == "Invalid" else 1)
                self.assertEqual(json.loads(log.with_suffix(".submission.json").read_text())["submission"]["status"], status)
                if status == "Invalid":
                    self.assertEqual(json.loads(log.read_text()), {"issues": []})


TEAM = "ABCDE12345"
ENTITLEMENTS = {"com.apple.application-identifier": f"{TEAM}.com.example.app",
                "keychain-access-groups": [f"{TEAM}.com.example.app", f"{TEAM}.com.example.ipc"]}


class EntitlementsFixture(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        # macOS temporary paths go through /var, a link to /private/var.
        self.root = Path(directory.name).resolve()
        self.plist = self.root / "app.entitlements"
        self.plist.write_bytes(plistlib.dumps(ENTITLEMENTS))
        output = redirect_stdout(io.StringIO())
        output.__enter__()
        self.addCleanup(output.__exit__, None, None, None)

    def invalid_entitlements(self):
        link = self.root / "link.entitlements"
        link.symlink_to(self.plist)
        malformed = self.root / "malformed.entitlements"
        malformed.write_bytes(b"not a plist")
        array = self.root / "array.entitlements"
        array.write_bytes(plistlib.dumps(["not a dictionary"]))
        return [(self.root / "missing.entitlements", FileNotFoundError, "missing.entitlements"),
                (link, ValueError, "regular file"),
                (self.root, ValueError, "regular file"),
                (malformed, ValueError, "Invalid entitlements plist"),
                (array, ValueError, "Invalid entitlements plist")]


class SigningTests(EntitlementsFixture):
    base = ["/usr/bin/codesign", "--force", "--sign", "FINGERPRINT", "--keychain", "keychain",
            "--identifier", "com.example.app", "--timestamp"]

    def sign(self, embedded=b"", **options):
        """Return the commands that sign() runs, with Apple's tools mocked."""
        def command(*args):
            return embedded if "--display" in args else b""
        with patch("macos_signing.run", side_effect=command) as consumer, \
                patch("macos_signing.verify_publisher") as self.publisher:
            try:
                sign("Example.app", "com.example.app", TEAM, ("keychain", "FINGERPRINT"), **options)
            finally:
                self.commands = [list(item.args) for item in consumer.call_args_list]
        return self.commands

    def test_default_signing_preserves_embedded_entitlements(self):
        self.assertEqual(self.sign(), [[*self.base, "--options", "runtime",
                                        "--preserve-metadata=entitlements", "Example.app"]])
        self.publisher.assert_called_once_with("Example.app", "com.example.app", TEAM, runtime=True)

    def test_signing_without_runtime_adds_no_options(self):
        self.assertEqual(self.sign(runtime=False), [[*self.base, "Example.app"]])
        self.publisher.assert_called_once_with("Example.app", "com.example.app", TEAM, runtime=False)

    def test_explicit_entitlements_replace_embedded_ones_and_are_read_back(self):
        commands = self.sign(embedded=plistlib.dumps(ENTITLEMENTS), entitlements=self.plist)
        self.assertEqual(commands, [
            [*self.base, "--options", "runtime", "--entitlements", self.plist, "Example.app"],
            ["/usr/bin/codesign", "--display", "--entitlements", "-", "--xml", "Example.app"]])
        self.publisher.assert_called_once_with("Example.app", "com.example.app", TEAM, runtime=True)

    def test_different_or_missing_signed_entitlements_fail(self):
        reordered = {**ENTITLEMENTS, "keychain-access-groups": ENTITLEMENTS["keychain-access-groups"][::-1]}
        extra = {**ENTITLEMENTS, "com.apple.security.get-task-allow": True}
        for embedded in [reordered, extra, {}]:
            with self.subTest(embedded=embedded), self.assertRaisesRegex(ValueError, "differ from the supplied"):
                self.sign(embedded=plistlib.dumps(embedded), entitlements=self.plist)
        with self.assertRaisesRegex(ValueError, "Invalid embedded entitlements plist"):
            self.sign(embedded=b"", entitlements=self.plist)

    def test_invalid_entitlements_are_rejected_before_signing(self):
        for path, error, message in self.invalid_entitlements():
            with self.subTest(path=path.name), self.assertRaisesRegex(error, message):
                self.sign(entitlements=path)
            self.assertEqual(self.commands, [])

    def test_entitlements_without_runtime_are_rejected_before_signing(self):
        with self.assertRaisesRegex(ValueError, "require the hardened runtime"):
            self.sign(runtime=False, entitlements=self.plist)
        self.assertEqual(self.commands, [])

    @unittest.skipUnless(sys.platform == "darwin", "requires macOS codesign")
    def test_real_codesign_embeds_and_preserves_the_exact_entitlements(self):
        source = self.root / "main.c"
        binary = self.root / "probe"
        source.write_text("int main(void) { return 0; }\n")
        run("xcrun", "clang", source, "-o", binary)
        # Ad hoc code has no publisher, so only that check is mocked.
        identity = (self.root / "unused.keychain-db", "-")
        with patch("macos_signing.verify_publisher"):
            sign(binary, "com.example.app", TEAM, identity, entitlements=self.plist)
            sign(binary, "com.example.app", TEAM, identity)
        verify_entitlements(binary, ENTITLEMENTS)
        with self.assertRaisesRegex(ValueError, "differ from the supplied"):
            verify_entitlements(binary, {})


class CommandLineTests(EntitlementsFixture):
    credentials = ["--certificate", "public.cer", "--signing-key-entry", "signing/entry", "--team-id", TEAM]

    def setUp(self):
        super().setUp()
        for context in [patch("macos_signing.sys.platform", "darwin"),
                        patch.dict(os.environ, {"GITHUB_ACTIONS": ""})]:
            context.start()
            self.addCleanup(context.stop)
        previous = Path.cwd()
        os.chdir(self.root)
        self.addCleanup(os.chdir, previous)

    def main(self, *args):
        with patch.object(sys, "argv", ["macos_signing.py", *map(str, args)]), \
                redirect_stderr(io.StringIO()) as self.stderr:
            macos_signing.main()

    def sign(self, *args):
        self.events = []

        @contextmanager
        def signing_identity(certificate, entry):
            self.events.append(("open", certificate, entry))
            try:
                yield "keychain", "FINGERPRINT"
            finally:
                self.events.append("close")

        def command(tool, *arguments):
            self.events.append((tool, *arguments))
            return plistlib.dumps(ENTITLEMENTS) if "--display" in arguments else b""

        with patch("macos_signing.signing_identity", signing_identity), \
                patch("macos_signing.run", side_effect=command), patch("macos_signing.verify_publisher"):
            self.main("sign", *self.credentials, *args)

    def codesign(self, name, identifier, *options):
        return ("/usr/bin/codesign", "--force", "--sign", "FINGERPRINT", "--keychain", "keychain",
                "--identifier", identifier, "--timestamp", *options, self.root / name)

    def test_sign_binds_entitlements_to_the_preceding_target(self):
        # Relative paths belong to the caller's directory, not the repository.
        self.sign("--target", "First App.app", "com.example.first", "--entitlements", "app.entitlements",
                  "--target", "second", "com.example.second")
        self.assertEqual(self.events, [
            ("open", self.root / "public.cer", "signing/entry"),
            self.codesign("First App.app", "com.example.first", "--options", "runtime",
                          "--entitlements", self.plist),
            ("/usr/bin/codesign", "--display", "--entitlements", "-", "--xml", self.root / "First App.app"),
            self.codesign("second", "com.example.second", "--options", "runtime",
                          "--preserve-metadata=entitlements"),
            "close"])

    def test_sign_without_runtime(self):
        self.sign("--no-runtime", "--target", "image.dmg", "com.example.installer")
        self.assertEqual(self.events[1:-1], [self.codesign("image.dmg", "com.example.installer")])

    def test_sign_rejects_any_invalid_entitlements_before_loading_credentials(self):
        valid = ["--target", "first", "com.example.first", "--entitlements", self.plist]
        for path, _, message in self.invalid_entitlements():
            with self.subTest(path=path.name), self.assertRaisesRegex(SystemExit, message):
                self.sign(*valid, "--target", "second", "com.example.second", "--entitlements", path)
            self.assertEqual(self.events, [])
        with self.assertRaisesRegex(SystemExit, "require the hardened runtime"):
            self.sign("--no-runtime", *valid)
        self.assertEqual(self.events, [])

    def test_ambiguous_or_incomplete_arguments_are_usage_errors(self):
        target = ["--target", "first", "com.example.first"]
        entitlements = ["--entitlements", self.plist]
        for args in [[], ["--target", "first"], [*entitlements, *target], [*target, *entitlements, *entitlements]]:
            with self.subTest(args=args), self.assertRaises(SystemExit) as error:
                self.sign(*args)
            self.assertEqual(error.exception.code, 2)
            self.assertEqual(self.events, [])
        for args in [[], ["notarize", "--path", "app.zip"]]:
            with self.subTest(args=args), self.assertRaises(SystemExit) as error:
                self.main(*args)
            self.assertEqual(error.exception.code, 2)

    def test_notarize_submits_the_artifact_and_writes_its_receipt(self):
        artifact = self.root / "app.zip"
        artifact.write_bytes(b"public candidate")
        response = subprocess.CompletedProcess([], 0, stdout=b'{"id": "submission", "status": "Accepted"}', stderr=b"")
        with patch("macos_signing.notary_command", return_value=response) as command:
            self.main("notarize", "--path", "app.zip", "--notary-entry", "notary/entry", "--log", "app.json")
        self.assertEqual(command.call_args_list, [call(
            "notary/entry", "submit", artifact, "--wait", "--timeout", ANY, "--output-format", "json")])
        receipt = json.loads((self.root / "app.submission.json").read_text())
        self.assertEqual((receipt["artifact"], receipt["submission"]["status"]), ("app.zip", "Accepted"))

    def test_notarize_rejects_unusable_paths_before_loading_credentials(self):
        (self.root / "Example.app").mkdir()
        (self.root / "app.zip").write_bytes(b"public candidate")
        with patch("macos_signing.gopass") as secret:
            for path, log, message in [("Example.app", "app.json", "requires a ZIP"),
                                       ("missing.zip", "app.json", "requires a ZIP"),
                                       ("app.zip", "missing/app.json", "Missing directory")]:
                with self.subTest(path=path, log=log), self.assertRaisesRegex(SystemExit, message):
                    self.main("notarize", "--path", path, "--notary-entry", "entry", "--log", log)
            secret.assert_not_called()

    def test_ci_cannot_load_credentials(self):
        (self.root / "app.zip").write_bytes(b"public candidate")
        with patch.dict(os.environ, {"GITHUB_ACTIONS": "true"}), patch("macos_signing.gopass") as secret:
            for args in [["sign", *self.credentials, "--target", "first", "com.example.first"],
                         ["notarize", "--path", "app.zip", "--notary-entry", "entry", "--log", "app.json"]]:
                with self.subTest(command=args[0]), self.assertRaisesRegex(SystemExit, "local Mac"):
                    self.main(*args)
            secret.assert_not_called()

    def test_termination_closes_the_signing_identity(self):
        with patch("macos_signing.sign", side_effect=lambda *_, **__: os.kill(os.getpid(), signal.SIGTERM)):
            with self.assertRaisesRegex(SystemExit, "Interrupted by signal"):
                self.sign("--target", "first", "com.example.first")
        self.assertEqual(self.events[-1], "close")
