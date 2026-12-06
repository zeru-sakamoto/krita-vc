"""Self-check for kvc_client's error paths: `python krita-plugin/test_kvc_client.py`.

Only the failure modes matter here — every one of these used to reach a Qt slot as a
non-KvcError and abort Krita. Stubs `krita` so this runs outside Krita; no test runner
in the repo (the Rust tests are the real suite), so asserts in __main__ it is. The docker's
reopen-after-a-failed-op rule rides along, against stub Qt modules (`load_docker`).
"""

import importlib.util
import os
import subprocess
import sys
import types

_krita = types.ModuleType("krita")
_krita.Krita = types.SimpleNamespace(
    instance=lambda: types.SimpleNamespace(
        readSetting=lambda *a: "", writeSetting=lambda *a: None
    )
)
sys.modules["krita"] = _krita

# Loaded by path, not as `kritavc.kvc_client`: the package __init__ registers a docker
# with a live Krita, which there isn't one of out here.
_spec = importlib.util.spec_from_file_location(
    "kvc_client",
    os.path.join(os.path.dirname(os.path.abspath(__file__)), "kritavc", "kvc_client.py"),
)
kvc = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(kvc)


def fake_exec(out="", code=0):
    return lambda binary, args, timeout: (out, code)


def fake_run(raises):
    """Fakes subprocess.run, not _exec — _exec is what turns launch failures into KvcError."""

    def run(*args, **kwargs):
        raise raises

    return run


def expect_kvc_error(fn, needle=""):
    try:
        fn()
    except kvc.KvcError as e:
        assert needle in str(e), f"expected {needle!r} in {e!r}"
        return
    except Exception as e:
        raise AssertionError(f"leaked {type(e).__name__} instead of KvcError: {e}")
    raise AssertionError("expected KvcError, got a clean return")


def test_parse_rejects_non_json():
    # Wrong executable picked: prints its own help, not JSON.
    expect_kvc_error(lambda: kvc._parse("Usage: notepad [file]", 1), "unexpected")


def test_parse_rejects_empty():
    expect_kvc_error(lambda: kvc._parse("", 0), "(empty)")


def test_parse_rejects_non_dict():
    # .get() on a list is an AttributeError -> abort.
    expect_kvc_error(lambda: kvc._parse("[1, 2]", 1), "unexpected")


def test_parse_surfaces_cli_error():
    expect_kvc_error(lambda: kvc._parse('{"error": "unsaved changes"}', 1), "unsaved changes")


def test_parse_error_without_message():
    expect_kvc_error(lambda: kvc._parse("{}", 1), "unknown error")


def test_parse_ok():
    assert kvc._parse('{"changes": []}', 0) == {"changes": []}


def test_timeout_is_kvc_error():
    # A commit on a big .kra can legitimately outrun the timeout; that used to be an
    # uncaught TimeoutExpired straight out of a Qt slot.
    kvc.get_binary_path = lambda: "kvc"
    subprocess.run = fake_run(subprocess.TimeoutExpired("kvc", 30))
    expect_kvc_error(lambda: kvc._run(["status"]), "didn't finish")


def test_launch_failure_is_kvc_error():
    kvc.get_binary_path = lambda: "kvc"
    subprocess.run = fake_run(OSError("not executable"))
    expect_kvc_error(lambda: kvc._run(["status"]), "couldn't run kvc")


def test_missing_binary_is_kvc_error():
    kvc.get_binary_path = lambda: None
    expect_kvc_error(lambda: kvc._run(["status"]), "not found")


def test_verify_rejects_missing_file():
    expect_kvc_error(lambda: kvc.verify_binary("/nope/kvc.exe"), "doesn't exist")


def test_verify_rejects_wrong_binary():
    kvc._exec = fake_exec(out='{"error": "some other tool"}', code=1)
    expect_kvc_error(lambda: kvc.verify_binary(__file__), "isn't the kvc tool")


def test_verify_accepts_real_binary():
    kvc._exec = fake_exec(out='{"error": "usage: kvc <status|commit|...>"}', code=1)
    kvc.verify_binary(__file__)


def test_find_doc_survives_bad_paths():
    assert kvc.find_doc(None) is None
    assert kvc.find_doc("") is None
    assert kvc.find_doc("\0bad") is None
    # Only .kra documents are trackable at all.
    assert kvc.find_doc("swatches.gpl") is None


def capture_args():
    """Records the argv a wrapper builds, and returns kvc's minimal success shape."""
    seen = []

    def fake(binary, args, timeout):
        seen.append(args)
        return '{"ok": true}', 0

    kvc._exec = fake
    kvc.get_binary_path = lambda: "kvc"
    return seen


def test_paths_flag_omitted_when_none():
    # A literal "null" would reach the CLI's serde parse as a non-array and error out;
    # omitting the flag is what means "everything".
    seen = capture_args()
    kvc.commit("R", "m", "me")
    assert "--paths" not in seen[0], seen[0]


def test_paths_flag_is_json_array():
    seen = capture_args()
    kvc.commit("R", "m", "me", ["a.kra", "b/c, d.kra"])
    assert seen[0][seen[0].index("--paths") + 1] == '["a.kra", "b/c, d.kra"]', seen[0]


def test_empty_paths_list_is_not_everything():
    # [] is falsy but means "no files" — it must still send --paths, or an empty tick set
    # would silently commit the whole tree.
    seen = capture_args()
    kvc.discard("R", [])
    assert seen[0][seen[0].index("--paths") + 1] == "[]", seen[0]


def test_write_wrappers_build_expected_argv():
    seen = capture_args()
    kvc.discard("R")
    kvc.stash("R", "me", "wip")
    kvc.stash_pop("R", "s1")
    kvc.stash_list("R")
    assert seen[0] == ["discard", "--repo", "R"], seen[0]
    assert seen[1] == ["stash", "--repo", "R", "--author", "me", "--label", "wip"], seen[1]
    assert seen[2] == ["stash-pop", "--repo", "R", "--id", "s1"], seen[2]
    assert seen[3] == ["stash-list", "--repo", "R"], seen[3]


def test_is_tracked_document_is_exact_identity():
    tracked = os.path.join("art", "repo", "hero.kra")
    assert kvc.is_tracked_document(tracked, tracked)
    # Normalized on both sides, so the same file spelled differently still matches.
    assert kvc.is_tracked_document(tracked, os.path.join("art", "repo", ".", "hero.kra"))
    # A neighbour in the same folder is a *different* history, not part of this one — the
    # folder-prefix test this replaced would have said yes to it.
    assert not kvc.is_tracked_document(tracked, os.path.join("art", "repo", "villain.kra"))
    assert not kvc.is_tracked_document(tracked, os.path.dirname(tracked))
    assert not kvc.is_tracked_document(tracked, None)
    assert not kvc.is_tracked_document(None, "x.kra")


def test_stat_key_of_missing_file_is_none():
    # Used to decide "did the op rewrite this?" — a deleted file must answer, not raise.
    assert kvc.stat_key(os.path.join(os.path.dirname(__file__), "nope.kra")) is None
    assert kvc.stat_key(__file__) is not None


def test_exec_requests_utf8_decoding():
    # kvc emits UTF-8 JSON; a locale-codepage decode mangles non-ASCII branch names/messages.
    captured = {}

    def run(*args, **kwargs):
        captured.update(kwargs)
        return types.SimpleNamespace(stdout='{"ok": true}', stderr="", returncode=0)

    subprocess.run = run
    kvc._exec("kvc", ["status"], 30)
    assert captured.get("encoding") == "utf-8", captured


def load_docker():
    """vc_docker, loaded against stub Qt/Krita modules — enough to call its methods unbound.

    Registered as `kritavc.vc_docker` beside the already-loaded client so its relative
    `from . import kvc_client` resolves without running the package __init__.
    """

    class Stubs(types.ModuleType):
        def __getattr__(self, name):
            return type(name, (), {})

    for name in ("PyQt5", "PyQt5.QtCore", "PyQt5.QtGui", "PyQt5.QtWidgets"):
        sys.modules.setdefault(name, Stubs(name))
    _krita.DockWidget = object
    pkg = types.ModuleType("kritavc")
    pkg.__path__ = [os.path.join(os.path.dirname(os.path.abspath(__file__)), "kritavc")]
    sys.modules["kritavc"] = pkg
    sys.modules["kritavc.kvc_client"] = kvc
    spec = importlib.util.spec_from_file_location(
        "kritavc.vc_docker", os.path.join(pkg.__path__[0], "vc_docker.py")
    )
    docker = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(docker)
    return docker


def test_rebuild_docs_reopens_when_a_later_step_fails():
    # "Set aside & switch": the set-aside reverts the file on disk, then the switch fails. The
    # reopen must still happen, or Krita keeps the pre-set-aside document marked unmodified and
    # the next Ctrl+S writes the set-aside work back over the reverted file.
    docker = load_docker()
    disk = {"stat": ("old", 1)}
    reopened = []
    fake = types.SimpleNamespace(
        _repo_docs=lambda: {"art.kra": (object(), False)},
        _show_error=lambda message: None,
        _set_busy=lambda busy: None,
        _reopen=lambda path, doc, expected: reopened.append(path),
    )

    def op():
        disk["stat"] = ("reverted", 1)  # step one rewrote the file
        raise kvc.KvcError("busy")  # step two failed

    real_stat = kvc.stat_key
    kvc.stat_key = lambda path: disk["stat"]
    try:
        docker.VcDocker._rebuild_docs(fake, op)
    except kvc.KvcError:
        pass
    else:
        raise AssertionError("the failed step must still reach the caller")
    finally:
        kvc.stat_key = real_stat
    assert reopened == ["art.kra"], reopened


def test_poll_does_not_overwrite_a_fresh_message():
    # Set-aside / bring-back report in the status line, then refresh() — which writes "✓ Saved"
    # there on every tick. Without the hold their message (or refusal) vanished at once.
    docker = load_docker()
    shown = []
    fake = types.SimpleNamespace(
        status_label=types.SimpleNamespace(setText=shown.append), _notice_until=0.0
    )
    fake._notify = lambda text: docker.VcDocker._notify(fake, text)
    docker.VcDocker._show_error(fake, "Save (Ctrl+S) first.")
    docker.VcDocker._show_state(fake, "✓ Saved")
    assert shown == ["⚠ Save (Ctrl+S) first."], shown
    fake._notice_until = 0.0  # the hold ran out
    docker.VcDocker._show_state(fake, "✓ Saved")
    assert shown[-1] == "✓ Saved", shown


def test_stash_title_names_another_branch():
    docker = load_docker()
    stash = {"label": "sky", "branch": "idea", "changes": [{"path": "a.kra"}]}
    assert docker._stash_title(stash, "idea") == "sky — 1 file"
    assert docker._stash_title(stash, "main") == "sky — 1 file (from “idea”)"
    assert docker._stash_title({"changes": [{"path": "x/a.kra"}]}) == "a.kra — 1 file"


def test_status_poll_skips_the_spawn_while_nothing_changed():
    # The docker polls every 1.5 s on Krita's UI thread. While the document and the store's
    # state files are as they were at the last answer, that answer stands — no process.
    spawns = []
    disk = {"doc": 1}
    real_status, real_stat = kvc.status, kvc.stat_key
    kvc.status = lambda repo: spawns.append(repo) or {"store": "S", "changes": []}
    kvc.stat_key = lambda path: (disk["doc"] if path == "D" else 0, 1)
    try:
        kvc._status_cache.clear()
        for _ in range(5):
            kvc.status_cached("D")
        # First call learns the store; second takes the key; the rest are free.
        assert len(spawns) == 2, spawns
        disk["doc"] = 2  # a save
        kvc.status_cached("D")
        kvc.status_cached("D")
        assert len(spawns) == 3, spawns
        kvc.forget_status()  # the docker ran an operation itself
        kvc.status_cached("D")
        kvc.status_cached("D")
        assert len(spawns) == 4, spawns
    finally:
        kvc.status, kvc.stat_key = real_status, real_stat
        kvc._status_cache.clear()


def test_async_commit_builds_the_same_argv():
    # The docker runs the commit through QProcess with `commit_args`; the blocking `commit`
    # must keep building the very same command line.
    seen = capture_args()
    kvc.commit("R", "m", "me", ["a.kra"])
    assert seen[0] == kvc.commit_args("R", "m", "me", ["a.kra"]), seen[0]


def test_autodiscovered_binary_must_verify():
    # An auto-discovered kvc is identity-checked before use: a failing check isn't trusted, and
    # a passing one is cached (verified once) so the poll doesn't respawn kvc every 1.5s.
    kvc._verified_paths.clear()
    real_verify = kvc.verify_binary
    calls = []

    def fake_verify(path):
        calls.append(path)
        if "bad" in path:
            raise kvc.KvcError("not kvc")

    kvc.verify_binary = fake_verify
    try:
        assert kvc._verified("/good/kvc") is True
        assert kvc._verified("/good/kvc") is True  # cached: no second spawn
        assert calls == ["/good/kvc"], calls
        assert kvc._verified("/bad/kvc") is False  # a rogue binary is not run
    finally:
        kvc.verify_binary = real_verify
        kvc._verified_paths.clear()


if __name__ == "__main__":
    real = (kvc._exec, kvc.get_binary_path, subprocess.run)
    for name, fn in sorted(globals().items()):
        if name.startswith("test_"):
            kvc._exec, kvc.get_binary_path, subprocess.run = real
            fn()
            print(f"ok {name}")
    print("all good")
