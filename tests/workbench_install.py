#!/usr/bin/env python3
"""Offline installer integration fixtures using local Git repositories and tool stubs."""

import json
import os
import platform
import shlex
import shutil
import subprocess
import tempfile
import time
import unittest
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
INSTALLER = ROOT / "scripts" / "install-workbench.sh"
REAL_GIT = shutil.which("git")
REAL_NODE = os.environ.get("ECHIDNA_TEST_NODE") or shutil.which("node")


def run(args, *, env, check=True, timeout=30):
    result = subprocess.run(
        args,
        env=env,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=timeout,
    )
    if check and result.returncode:
        raise AssertionError(
            f"command failed ({result.returncode}): {args}\nstdout:\n{result.stdout}\nstderr:\n{result.stderr}"
        )
    return result


class WorkbenchInstallTests(unittest.TestCase):
    def setUp(self):
        if not REAL_GIT:
            self.skipTest("git is required for local installer fixtures")
        if not REAL_NODE:
            self.skipTest("Node.js >=22.16 is required for local installer fixtures")
        version = subprocess.check_output([REAL_NODE, "--version"], text=True).strip()
        if tuple(map(int, version.lstrip("v").split(".")[:2])) < (22, 16):
            self.skipTest("select Node.js >=22.16 with ECHIDNA_TEST_NODE")
        self.node_version = version
        self.temp = tempfile.TemporaryDirectory(prefix="echidna workbench fixtures ")
        self.root = Path(self.temp.name).resolve()
        self.tools = self.root / "tools"
        self.tools.mkdir()
        self.harness_remote, self.harness_work, self.harness_sha = self._repository("harness")
        self.web_remote, self.web_work, self.web_sha = self._repository("web")
        self._write_tools()

    def tearDown(self):
        self.temp.cleanup()

    def _git(self, *args):
        return subprocess.run(
            [REAL_GIT, *map(str, args)],
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        ).stdout.strip()

    def _repository(self, name):
        remote = self.root / f"{name}.git"
        work = self.root / f"{name} source"
        self._git("init", "--bare", remote)
        self._git("init", work)
        self._git("-C", work, "checkout", "-b", "main")
        self._git("-C", work, "config", "user.name", "Installer Fixture")
        self._git("-C", work, "config", "user.email", "installer@example.invalid")
        if name == "harness":
            (work / "Cargo.toml").write_text('[package]\nname = "echidna"\nversion = "0.0.1"\n')
            (work / "src").mkdir()
            (work / "src" / "main.rs").write_text("fn main() {}\n")
        else:
            (work / "package.json").write_text('{"name":"echidna-web","type":"module"}\n')
            (work / "package-lock.json").write_text('{"name":"echidna-web","lockfileVersion":3}\n')
            (work / "assets").mkdir()
            (work / "assets" / "tracked.js").write_text("export {};\n")
            (work / "tests").mkdir()
            (work / "tests" / "not-runtime.test.mjs").write_text("// fixture\n")
            (work / "config.toml").write_text("must not ship\n")
        self._git("-C", work, "add", ".")
        self._git("-C", work, "commit", "-m", "fixture source")
        self._git("-C", work, "remote", "add", "origin", remote)
        self._git("-C", work, "push", "-u", "origin", "main")
        self._git("--git-dir", remote, "symbolic-ref", "HEAD", "refs/heads/main")
        sha = self._git("-C", work, "rev-parse", "HEAD")
        if name == "web":
            self._git("-C", work, "tag", "fixture-v1")
            self._git("-C", work, "push", "origin", "fixture-v1")
        return remote, work, sha

    def _write_tools(self):
        for name in (
            "bash", "cat", "chmod", "cp", "dirname", "ln", "mkdir", "mktemp", "mv", "readlink",
            "rm", "rmdir", "sed", "sleep", "uname",
        ):
            source = shutil.which(name)
            if source:
                (self.tools / name).symlink_to(source)
        (self.tools / "git").write_text(
            "#!/usr/bin/env bash\n"
            "set -e\n"
            "if [[ ${1:-} == clone ]]; then\n"
            "  shift; [[ ${1:-} == --depth && ${2:-} == 1 ]] || { echo 'clone must be shallow' >&2; exit 3; }; shift 2; url=$1; dest=$2\n"
            "  case $url in\n"
            "    https://github.com/F0und-icu/echidna-agent.git) remote=$TEST_HARNESS_REMOTE ;;\n"
            "    https://github.com/F0und-icu/echidna-web.git) remote=$TEST_WEB_REMOTE ;;\n"
            "    *) echo \"unexpected clone URL: $url\" >&2; exit 2 ;;\n"
            "  esac\n"
            "  if [[ ${TEST_GIT_FAIL_URL:-} == $url ]]; then echo 'fixture clone failure' >&2; exit 29; fi\n"
            f"  exec {REAL_GIT!r} clone --depth 1 \"$remote\" \"$dest\"\n"
            "fi\n"
            f"exec {REAL_GIT!r} \"$@\"\n"
        )
        (self.tools / "cargo").write_text(
            "#!/usr/bin/env bash\n"
            "set -euo pipefail\n"
            "[[ -f Cargo.toml && -f src/main.rs ]] || { echo 'Cargo must run in the Harness root' >&2; exit 36; }\n"
            "[[ $1 == build && $2 == --locked && $3 == --release ]] || exit 36\n"
            "[[ ${STUB_CARGO_FAIL:-0} != 1 ]] || { echo 'fixture cargo build failure' >&2; exit 37; }\n"
            "if [[ -n ${TEST_CARGO_STARTED:-} ]]; then\n"
            "  : > \"$TEST_CARGO_STARTED\"\n"
            "  while [[ ! -e $TEST_CARGO_RELEASE ]]; do \"$TEST_SLEEP\" 0.02; done\n"
            "fi\n"
            "target=''\n"
            "while (($#)); do if [[ $1 == --target ]]; then target=$2; shift 2; else shift; fi; done\n"
            "[[ -n $target && -n ${CARGO_TARGET_DIR:-} ]] || { echo 'missing isolated target' >&2; exit 38; }\n"
            "out=\"$CARGO_TARGET_DIR/$target/release/echidna\"\n"
            "mkdir -p \"$(dirname \"$out\")\"\n"
            "cat > \"$out\" <<'BIN'\n"
            "#!/usr/bin/env bash\n"
            "if [[ ${1:-} == --version ]]; then echo 'echidna 0.0.1'; fi\n"
            "BIN\n"
            "chmod 0755 \"$out\"\n"
        )
        (self.tools / "rustc").write_text(
            "#!/usr/bin/env bash\n"
            "if [[ ${1:-} == -vV ]]; then printf 'release: fixture\\nhost: x86_64-unknown-linux-gnu\\n'; exit 0; fi\n"
            "echo 'unexpected rustc invocation' >&2; exit 2\n"
        )
        (self.tools / "cc").write_text("#!/usr/bin/env bash\nexit 0\n")
        (self.tools / "npm").write_text(
            "#!/usr/bin/env bash\n"
            "set -euo pipefail\n"
            "[[ ${STUB_NPM_FAIL:-0} != 1 ]] || { echo 'fixture npm failure' >&2; exit 39; }\n"
            "[[ $1 == --prefix ]] || exit 2\n"
            "root=$2; action=$3\n"
            "printf '%s\\n' \"$action\" >> \"$TEST_NPM_LOG\"\n"
            "case $action in\n"
            "  ci)\n"
            "    mkdir -p \"$root/node_modules/koffi\" \"$root/node_modules/.fixture-dev\"\n"
            "    printf '%s\\n' '{\"type\":\"module\",\"exports\":\"./index.js\"}' > \"$root/node_modules/koffi/package.json\"\n"
            "    printf '%s\\n' 'export default {load() {return {};}};' > \"$root/node_modules/koffi/index.js\" ;;\n"
            "  run)\n"
            "    mkdir -p \"$root/dist/server\" \"$root/public/assets/generated\" \"$root/assets/chat\" \"$root/assets/mission\"\n"
            "    cat > \"$root/dist/server/main.js\" <<'JS'\n"
            "import {appendFileSync} from 'node:fs';\n"
            "appendFileSync(process.env.TEST_NODE_LOG, [process.env.ECHIDNA_BIN ?? '', ...process.argv.slice(1)].join('\\0') + '\\0');\n"
            "JS\n"
            "    echo built > \"$root/public/assets/generated/app.js\"; echo built > \"$root/assets/chat/view.js\"; echo built > \"$root/assets/mission/view.js\" ;;\n"
            "  prune) rm -rf \"$root/node_modules/.fixture-dev\" ;;\n"
            "  *) echo \"unexpected npm action: $action\" >&2; exit 2 ;;\n"
            "esac\n"
        )
        (self.tools / "node").write_text(
            "#!/usr/bin/env bash\n"
            "set -euo pipefail\n"
            "if [[ ${1:-} == --version && -n ${TEST_NODE_VERSION:-} ]]; then printf '%s\\n' \"$TEST_NODE_VERSION\"; exit 0; fi\n"
            "exec \"$TEST_REAL_NODE\" \"$@\"\n"
        )
        for name in ("git", "cargo", "rustc", "cc", "npm", "node"):
            (self.tools / name).chmod(0o755)
        self.base_env = os.environ.copy()
        self.base_env.update(
            {
                "PATH": str(self.tools),
                "TEST_HARNESS_REMOTE": str(self.harness_remote),
                "TEST_WEB_REMOTE": str(self.web_remote),
                "TEST_REAL_NODE": REAL_NODE,
                "TEST_NODE_LOG": str(self.root / "node-launch.log"),
                "TEST_NPM_LOG": str(self.root / "npm.log"),
                "TEST_SLEEP": shutil.which("sleep") or "/bin/sleep",
            }
        )

    def install(self, prefix, bin_dir, *, env=None, args=(), check=True, timeout=30):
        child_env = self.base_env.copy()
        child_env.update({"TMPDIR": str(self.root)})
        if env:
            child_env.update(env)
        return run(
            ["/bin/bash", str(INSTALLER), "--prefix", str(prefix), "--bin-dir", str(bin_dir), *args],
            env=child_env,
            check=check,
            timeout=timeout,
        )

    def _new_commit(self, work, message):
        marker = work / "fixture-update.txt"
        marker.write_text(message + "\n")
        self._git("-C", work, "add", ".")
        self._git("-C", work, "commit", "-m", message)
        self._git("-C", work, "push", "origin", "main")
        return self._git("-C", work, "rev-parse", "HEAD")

    def test_install_update_receipt_allowlist_and_bound_launchers(self):
        prefix = self.root / "install root with spaces"
        bin_dir = self.root / "command links with spaces"
        result = self.install(prefix, bin_dir, args=("--web-ref", "fixture-v1"))
        self.assertIn("Installed Harness", result.stdout)
        first_target = os.readlink(prefix / "current")
        first_release = prefix / first_target
        receipt = json.loads((first_release / "receipt.json").read_text())
        self.assertEqual(receipt["harness_commit"], self.harness_sha)
        self.assertEqual(receipt["web_commit"], self.web_sha)
        self.assertEqual(receipt["harness_version"], "echidna 0.0.1")
        self.assertEqual(receipt["node_version"], run([REAL_NODE, "--version"], env=self.base_env).stdout.strip())
        self.assertEqual(receipt["platform"], platform.system())
        self.assertEqual(receipt["rust_host"], "x86_64-unknown-linux-gnu")
        self.assertEqual(
            {entry.name for entry in (first_release / "web").iterdir()},
            {"dist", "public", "assets", "package.json", "package-lock.json", "node_modules"},
        )
        self.assertFalse((first_release / "web" / "tests").exists())
        self.assertFalse((first_release / "web" / "config.toml").exists())
        self.assertFalse((first_release / "web" / ".git").exists())
        self.assertFalse((first_release / "web" / "node_modules" / ".fixture-dev").exists())
        self.assertTrue((first_release / "web" / "public" / "assets" / "generated" / "app.js").exists())
        self.assertTrue((first_release / "web" / "assets" / "chat" / "view.js").exists())
        self.assertEqual(
            [line for line in (self.root / "npm.log").read_text().splitlines()],
            ["ci", "run", "prune"],
        )
        self.assertEqual(os.readlink(bin_dir / "echidna"), str(prefix / "current" / "bin" / "echidna"))
        self.assertEqual(os.readlink(bin_dir / "echidna-web"), str(prefix / "current" / "bin" / "echidna-web"))

        old_launcher = first_release / "bin" / "echidna-web"
        next_harness = self._new_commit(self.harness_work, "harness update")
        next_web = self._new_commit(self.web_work, "web update")
        self.install(prefix, bin_dir, args=("--harness-ref", next_harness, "--web-ref", next_web))
        second_release = prefix / os.readlink(prefix / "current")
        self.assertNotEqual(second_release, first_release)
        self.assertTrue(first_release.is_dir(), "previous release must remain installed")
        second_receipt = json.loads((second_release / "receipt.json").read_text())
        self.assertEqual(second_receipt["harness_commit"], next_harness)
        self.assertEqual(second_receipt["web_commit"], next_web)

        node_log = self.root / "node-launch.log"
        node_log.unlink(missing_ok=True)
        args = ("--project", "Project With Space", "--config", "Config Path", "--port", "0")
        run([str(bin_dir / "echidna-web"), *args], env=self.base_env, check=True)
        logged = node_log.read_bytes().split(b"\0")
        self.assertEqual(logged[0], str(second_release / "bin" / "echidna").encode())
        self.assertEqual(logged[1], str(second_release / "web" / "dist" / "server" / "main.js").encode())
        self.assertEqual(logged[2:-1], [arg.encode() for arg in args])

        node_log.unlink(missing_ok=True)
        run([str(old_launcher), "--project", "old", "--config", "old config"], env=self.base_env)
        old_logged = node_log.read_bytes().split(b"\0")
        self.assertEqual(old_logged[0], str(first_release / "bin" / "echidna").encode())

        node_log.unlink(missing_ok=True)
        run([str(bin_dir / "echidna-web")], env=self.base_env)
        no_args = node_log.read_bytes().split(b"\0")
        self.assertEqual(no_args[0], str(second_release / "bin" / "echidna").encode())
        self.assertEqual(no_args[2:-1], [b"--help"])

        current_before_failure = os.readlink(prefix / "current")
        failed = self.install(prefix, bin_dir, env={"STUB_CARGO_FAIL": "1"}, args=("--harness-ref", next_harness, "--web-ref", next_web), check=False)
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("fixture cargo build failure", failed.stderr)
        self.assertEqual(os.readlink(prefix / "current"), current_before_failure)
        self.assertEqual(len([p for p in (prefix / "releases").iterdir() if p.is_dir() and not p.name.startswith(".stage.")]), 2)

    def test_invalid_ref_and_missing_dependency_fail_before_install_paths(self):
        prefix = self.root / "unwritten prefix"
        bin_dir = self.root / "unwritten bin"
        invalid = self.install(prefix, bin_dir, args=("--harness-ref", "--not-a-ref"), check=False)
        self.assertNotEqual(invalid.returncode, 0)
        self.assertIn("must be a branch, tag, or commit", invalid.stderr)
        self.assertFalse(prefix.exists())
        self.assertFalse(bin_dir.exists())

        old_node = self.install(
            prefix,
            bin_dir,
            env={"TEST_NODE_VERSION": "v22.15.9"},
            check=False,
        )
        self.assertNotEqual(old_node.returncode, 0)
        self.assertIn("Node.js >=22.16 is required", old_node.stderr)
        self.assertFalse(prefix.exists())

        no_cc = self.root / "tools without cc"
        no_cc.mkdir()
        for item in self.tools.iterdir():
            if item.name != "cc":
                (no_cc / item.name).symlink_to(item)
        child_env = self.base_env.copy()
        child_env["PATH"] = str(no_cc)
        absent = run(
            ["/bin/bash", str(INSTALLER), "--prefix", str(prefix), "--bin-dir", str(bin_dir)],
            env=child_env,
            check=False,
        )
        self.assertNotEqual(absent.returncode, 0)
        self.assertIn("missing required tools: cc", absent.stderr)
        self.assertFalse(prefix.exists())
        self.assertFalse(bin_dir.exists())

    def test_download_failure_and_unowned_launcher_preserve_current(self):
        prefix = self.root / "preserve prefix"
        bin_dir = self.root / "preserve bin"
        self.install(prefix, bin_dir)
        current = os.readlink(prefix / "current")
        failed = self.install(
            prefix,
            bin_dir,
            env={"TEST_GIT_FAIL_URL": "https://github.com/F0und-icu/echidna-web.git"},
            check=False,
        )
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("fixture clone failure", failed.stderr)
        self.assertEqual(os.readlink(prefix / "current"), current)

        other = self.root / "other install"
        other_bin = self.root / "other bin"
        other_bin.mkdir()
        launcher = other_bin / "echidna"
        launcher.write_text("user-owned launcher\n")
        protected = self.install(other, other_bin, check=False)
        self.assertNotEqual(protected.returncode, 0)
        self.assertIn("refusing to replace unrelated file", protected.stderr)
        self.assertEqual(launcher.read_text(), "user-owned launcher\n")
        self.assertFalse((other / "current").exists())

    def test_install_lock_rejects_concurrent_invocation(self):
        prefix = self.root / "locked install"
        bin_dir = self.root / "locked bin"
        started = self.root / "cargo started"
        release = self.root / "release cargo"
        env = self.base_env.copy()
        env.update(
            {
                "TMPDIR": str(self.root),
                "TEST_CARGO_STARTED": str(started),
                "TEST_CARGO_RELEASE": str(release),
            }
        )
        process = subprocess.Popen(
            ["/bin/bash", str(INSTALLER), "--prefix", str(prefix), "--bin-dir", str(bin_dir)],
            env=env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline and not started.exists() and process.poll() is None:
            time.sleep(0.02)
        self.assertTrue(started.exists(), "first installation did not reach its held build")
        second = self.install(prefix, bin_dir, check=False)
        self.assertNotEqual(second.returncode, 0)
        self.assertIn("could not acquire installation lock", second.stderr)
        self.assertFalse((prefix / "current").exists())
        release.touch()
        stdout, stderr = process.communicate(timeout=30)
        self.assertEqual(process.returncode, 0, f"stdout:\n{stdout}\nstderr:\n{stderr}")
        self.assertTrue((prefix / "current").is_symlink())

    def test_release_collision_keeps_the_preexisting_directory(self):
        prefix, bin_dir = self.root / "collision install", self.root / "collision bin"
        old_release = prefix / "releases" / f"{self.harness_sha}-{self.web_sha}-collision"
        old_release.mkdir(parents=True)
        sentinel = old_release / "existing-data"
        sentinel.write_text("keep this preexisting release\n")
        mktemp = self.tools / "mktemp"
        mktemp.unlink()
        mktemp.write_text(
            "#!/usr/bin/env bash\nset -eu\n"
            "if [[ $2 == */releases/.stage.XXXXXX ]]; then\n"
            "  stage=${2%.XXXXXX}.collision\n"
            "  mkdir \"$stage\"; printf '%s\\n' \"$stage\"\n"
            "else\n"
            f"  exec {shlex.quote(shutil.which('mktemp'))} \"$@\"\n"
            "fi\n"
        )
        mktemp.chmod(0o755)
        failed = self.install(prefix, bin_dir, check=False)
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("release path already exists", failed.stderr)
        self.assertEqual(sentinel.read_text(), "keep this preexisting release\n")
        self.assertFalse((prefix / "current").is_symlink())
        self.assertFalse((bin_dir / "echidna").is_symlink())
        self.assertFalse((bin_dir / "echidna-web").is_symlink())
        self.assertFalse((prefix / ".install.lock").exists())

    def test_interrupt_after_activation_keeps_the_published_release(self):
        prefix, bin_dir = self.root / "interrupted install", self.root / "interrupted bin"
        hook = self.root / "interrupt after activation.cjs"
        hook.write_text(
            "const fs = require('node:fs');\n"
            "const rename = fs.renameSync;\n"
            "fs.renameSync = (from, to) => {\n"
            "  const result = rename(from, to);\n"
            "  if (to.endsWith('/current')) process.kill(process.ppid, 'SIGTERM');\n"
            "  return result;\n"
            "};\n"
        )
        interrupted = self.install(
            prefix, bin_dir,
            env={"NODE_OPTIONS": "--require=" + json.dumps(str(hook))},
            check=False,
        )
        self.assertEqual(interrupted.returncode, 143, interrupted.stderr)
        self.assertTrue((prefix / "current").is_dir(), "published current must not become a dangling link")
        self.assertTrue((bin_dir / "echidna-web").is_file())
        self.assertTrue((bin_dir / "echidna").is_file())
        self.assertFalse((prefix / ".install.lock").exists())


if __name__ == "__main__":
    unittest.main()
