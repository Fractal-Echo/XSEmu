import sys, unittest

from pr_check import HEAD_BYTES, check, head_of, looks_binary, read_head


HEAD = "1234567890abcdef"
BODY = "**Tested**\nSynthetic fixtures\n**Not tested**\nRetail titles\n**AI use**\nNone\n"


def changed(path, binary=False, size=10):
    """`binary`: GitHub gave no diff for the file and its head is a binary file's."""
    return (path, "modified", binary, lambda: size, lambda: binary)


def no_patch(path, binary, size=10):
    return (path, "added", True, lambda: size, lambda: binary)


class TestOnlyApprovalTests(unittest.TestCase):
    def test_runtime_path_requires_smoke_until_approved(self):
        files = [changed("crates/xcl/src/hle/d3d12x/vram.rs")]
        problems = check(BODY, HEAD, files, lambda _: False)
        self.assertEqual(2, len(problems))
        self.assertTrue(all("Regression run" in problem for problem in problems))
        self.assertEqual([], check(BODY, HEAD, files, lambda _: False, test_only=True))

    def test_approval_keeps_description_and_asset_checks(self):
        files = [
            changed("crates/xcl/src/hle/d3d12x/vram.rs"),
            changed("assets/content.rpf"),
            changed("notes/attachment.txt", binary=True),
        ]
        body = "**Tested**\nSynthetic fixtures\n**AI use**\nQwen\n"
        problems = check(body, HEAD, files, lambda _: False, test_only=True)
        self.assertEqual(3, len(problems))
        for reason in ("Not tested", "content.rpf", "attachment.txt"):
            self.assertTrue(any(reason in problem for problem in problems), problems)

    def test_model_name_in_ai_use_is_accepted(self):
        body = ("**Tested**\nSynthetic fixtures\n**Not tested**\nRetail titles\n"
                "**AI use**\nDeepSeek V4.1 Flash wrote the code; Qwen 32B wrote the tests\n")
        self.assertEqual([], check(body, HEAD, [], lambda _: False))

    def test_test_paths_do_not_need_approval(self):
        files = [changed("crates/xcl/tests/integration.rs"), changed("crates/xcl/src/gpu/recomp/tests.rs")]
        self.assertEqual([], check(BODY, HEAD, files, lambda _: False))


class NoPatchTests(unittest.TestCase):
    """A file GitHub sent no diff for is read to tell text from binary (ZOR-714: an import's 3 MB
    Rust files came back with no patch, and every one of them counted as a binary file)."""

    def test_a_large_text_file_without_a_patch_is_not_binary(self):
        files = [no_patch("core/crates/victory-gpu/src/host.rs", binary=False, size=3_000_000)]
        self.assertEqual([], check(BODY, HEAD, files, lambda _: False))

    def test_a_file_without_a_patch_whose_head_is_binary_is_refused(self):
        files = [no_patch("core/crates/victory-formats/src/tables.bin", binary=True, size=77982)]
        problems = check(BODY, HEAD, files, lambda _: False)
        self.assertEqual(1, len(problems))
        self.assertIn("tables.bin", problems[0])

    def test_a_game_data_name_is_refused_whether_or_not_it_has_a_patch(self):
        files = [no_patch("game/content.rpf", binary=False, size=10)]
        problems = check(BODY, HEAD, files, lambda _: False)
        self.assertEqual(1, len(problems))
        self.assertIn("game data", problems[0])

    def test_binary_is_only_asked_of_a_file_with_no_patch(self):
        asked = []

        def probe():
            asked.append(True)
            return False

        files = [("launcher/src/core/Runner.cpp", "modified", False, lambda: 10, probe)]
        self.assertEqual([], check(BODY, HEAD, files, lambda _: False))
        self.assertEqual([], asked)

    def test_a_file_that_cannot_be_read_is_not_passed(self):
        # a rate limit or a network failure must not turn a binary into a pass
        files = [("assets/logo.png", "added", True, lambda: 4096, lambda: None)]
        problems = check(BODY, HEAD, files, lambda _: False)
        self.assertEqual(1, len(problems))
        self.assertIn("logo.png", problems[0])
        self.assertIn("could not be read", problems[0])

    def test_a_name_that_refuses_the_file_is_never_read(self):
        # a .rpf or a .dll is refused by name: fetching its blob first spends the download for nothing
        def refuse_to_be_read():
            raise AssertionError("a file refused by name must not be fetched")

        files = [
            ("game/content.rpf", "added", True, lambda: 10, refuse_to_be_read),
            ("appxmanifest.xml", "added", True, lambda: 10, refuse_to_be_read),
            ("assets/texture.dll", "added", True, lambda: 10, refuse_to_be_read),
        ]
        problems = check(BODY, HEAD, files, lambda _: False)
        self.assertEqual(3, len(problems))

    def test_an_error_body_is_not_the_file(self):
        # gh prints an API error to stdout: that must not be read as text content
        self.assertIsNone(head_of(1, b'{"message":"API rate limit exceeded"}'))
        self.assertIsNone(head_of(22, b""))
        self.assertEqual(b"fn main() {}\n", head_of(0, b"fn main() {}\n"))
        self.assertEqual(b"", head_of(0, b""))
        self.assertEqual(b"x" * 8, head_of(0, b"x" * 40, count=8))

    def test_read_head_keeps_the_head_of_a_call_that_succeeded(self):
        head = read_head([sys.executable, "-c", r"import sys; sys.stdout.buffer.write(b'fn main() {}\n' * 5000)"])
        self.assertEqual((b"fn main() {}\n" * 5000)[:HEAD_BYTES], head)
        self.assertEqual(HEAD_BYTES, len(head))
        self.assertEqual(8, len(read_head([sys.executable, "-c", "import sys; sys.stdout.buffer.write(b'x' * 4096)"], count=8)))

    def test_read_head_is_none_when_the_call_failed(self):
        self.assertIsNone(read_head([sys.executable, "-c", "import sys; sys.stdout.write('{\"message\":\"rate limit\"}'); sys.exit(1)"]))
        self.assertIsNone(read_head([sys.executable, "-c", "import sys; sys.exit(22)"]))

    def test_read_head_is_none_when_the_call_timed_out(self):
        self.assertIsNone(read_head([sys.executable, "-c", "import time; time.sleep(30)"], timeout=0.2))

    def test_the_probe_looks_for_a_nul_byte(self):
        self.assertFalse(looks_binary(b"fn main() {}\n" * 1000))
        self.assertFalse(looks_binary(b""))
        self.assertTrue(looks_binary(b"MZ\x90\x00\x03"))
        self.assertTrue(looks_binary(b"\x7fELF" + b"\x00" * 16))
        # the head is all the checker reads, so a NUL past it is not asked for
        self.assertFalse(looks_binary(b"x" * 8192))


if __name__ == "__main__":
    unittest.main()
