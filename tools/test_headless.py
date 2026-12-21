#!/usr/bin/env python3
"""tools/headless.py の自己テスト（画面には何も出さない）。実行: python3 tools/test_headless.py"""
import os
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import headless

SCRIPT = str(Path(headless.__file__).resolve())


def running(marker):
    """コマンド行に marker を含む sleep の数。"""
    count = 0
    for entry in os.listdir('/proc'):
        if entry.isdigit() and int(entry) != os.getpid():
            try:
                argv = Path(f'/proc/{entry}/cmdline').read_bytes().split(b'\0')
            except OSError:
                continue
            count += argv[0].endswith(b'sleep') and marker.encode() in argv
    return count


def kill_sleeps(marker):
    for entry in os.listdir('/proc'):
        if entry.isdigit():
            try:
                argv = Path(f'/proc/{entry}/cmdline').read_bytes().split(b'\0')
                if argv[0].endswith(b'sleep') and marker.encode() in argv:
                    os.kill(int(entry), signal.SIGKILL)
            except OSError:
                continue


def wait_until(condition, seconds=20):
    deadline = time.monotonic() + seconds
    while not condition() and time.monotonic() < deadline:
        time.sleep(0.05)
    return condition()


def run_capturing_stderr(command, **kwargs):
    with tempfile.TemporaryFile() as err:
        saved = os.dup(2)
        os.dup2(err.fileno(), 2)
        try:
            code = headless.run(command, **kwargs)
        finally:
            os.dup2(saved, 2)
            os.close(saved)
        err.seek(0)
        return code, err.read().decode()


class Headless(unittest.TestCase):
    def setUp(self):
        # 一時ディレクトリーと実行時ディレクトリーを、このテストだけの場所にして、残りを調べられるようにする。
        self.temporary = tempfile.TemporaryDirectory(prefix='headless-test-')
        self.addCleanup(self.temporary.cleanup)
        self.tmp = Path(self.temporary.name, 'tmp')
        self.tmp.mkdir()
        # Unixソケットのパスは108バイトまでなので、実行時ディレクトリーの置き場は短い場所に作る。
        parent = os.environ.get('XDG_RUNTIME_DIR') or f'/run/user/{os.getuid()}'
        runtime = tempfile.TemporaryDirectory(prefix='ht-', dir=parent)
        self.addCleanup(runtime.cleanup)
        self.runtime = Path(runtime.name)
        self.env = dict(os.environ, TMPDIR=str(self.tmp), XDG_RUNTIME_DIR=str(self.runtime))

    def leftovers(self):
        return list(self.tmp.iterdir()) + list(self.runtime.iterdir())

    def start(self, marker):
        """CLIをsleepの実行で起動し、コマンドが動き出すまで待つ。"""
        outer = subprocess.Popen([sys.executable, SCRIPT, 'sleep', marker], env=self.env)
        self.assertTrue(wait_until(lambda: running(marker)))
        return outer

    def test_exit_code_and_arguments(self):
        self.assertEqual(headless.run(['true']), 0)
        self.assertEqual(headless.run(['sh', '-c', 'exit 7']), 7)
        self.assertEqual(headless.run(['sh', '-c', 'test "$1" = "a b \'c\'"', 'x', "a b 'c'"]), 0)

    def test_leftovers_are_stopped(self):
        code, err = run_capturing_stderr(
            ['sh', '-c', 'sleep 62.92 & env -i setsid sleep 62.93 </dev/null >/dev/null 2>&1 &'])
        self.assertEqual(code, 0)
        self.assertIn('stopped 2 process(es)', err)
        self.assertEqual(running('62.92') + running('62.93'), 0)

    def test_callers_other_children_and_their_descendants_are_untouched(self):
        # 実行前からの子の子孫が、実行中に孤児になる。subreaperは見張り役だけなので、触れられない。
        parent = subprocess.Popen(['sh', '-c', 'sleep 62.91 & sleep 1.5'])
        unrelated = subprocess.Popen(['sleep', '62.90'])
        try:
            self.assertEqual(headless.run(['sleep', '4']), 0)
            self.assertEqual(running('62.91'), 1)
            self.assertIsNone(unrelated.poll())
        finally:
            kill_sleeps('62.91')
            unrelated.kill()
            parent.wait()
            unrelated.wait()

    def test_outer_sigkill_stops_the_command_and_removes_directories(self):
        outer = self.start('62.94')
        outer.kill()
        outer.wait()
        self.assertTrue(wait_until(lambda: not running('62.94'), 10))
        self.assertTrue(wait_until(lambda: not self.leftovers(), 15), self.leftovers())

    def test_signals_stop_quickly_and_clean_up(self):
        for sig, expected in ((signal.SIGTERM, 143), (signal.SIGHUP, 143), (signal.SIGINT, 130)):
            outer = self.start('62.95')
            begin = time.monotonic()
            outer.send_signal(sig)
            self.assertEqual(outer.wait(timeout=30), expected, sig)
            self.assertLess(time.monotonic() - begin, 4, sig)
            self.assertEqual(running('62.95'), 0)
            self.assertEqual(self.leftovers(), [])

    def test_second_signal_during_cleanup(self):
        for sig in (signal.SIGINT, signal.SIGTERM):
            outer = self.start('62.96')
            outer.send_signal(sig)
            time.sleep(1)
            outer.send_signal(sig)
            self.assertIn(outer.wait(timeout=30), (130, 143))
            self.assertEqual(running('62.96'), 0)
            self.assertEqual(self.leftovers(), [])

    def test_whitespace_in_runtime_directory_is_refused(self):
        with tempfile.TemporaryDirectory(prefix='a b ') as parent:
            old = os.environ.get('XDG_RUNTIME_DIR')
            os.environ['XDG_RUNTIME_DIR'] = parent
            try:
                code, err = run_capturing_stderr(['true'])
            finally:
                if old is None:
                    os.environ.pop('XDG_RUNTIME_DIR')
                else:
                    os.environ['XDG_RUNTIME_DIR'] = old
            self.assertEqual(code, headless.NOT_STARTED)
            self.assertIn('whitespace', err)

    def test_missing_runtime_directory_is_a_message(self):
        env = dict(self.env, XDG_RUNTIME_DIR=str(self.runtime / 'missing'))
        result = subprocess.run([sys.executable, SCRIPT, 'true'], env=env, capture_output=True, text=True)
        self.assertEqual(result.returncode, headless.NOT_STARTED)
        self.assertIn('cannot create a temporary directory', result.stderr)
        self.assertNotIn('Traceback', result.stderr)
        self.assertEqual(self.leftovers(), [])

    def test_supervisor_refuses_when_the_caller_is_already_gone(self):
        spec = '{"argv": ["true"], "size": [800, 600], "cwd": "/", "caller": 1}'
        result = subprocess.run([sys.executable, SCRIPT, '--supervise', spec], env=self.env,
                                capture_output=True, text=True)
        self.assertEqual(result.returncode, headless.NOT_STARTED)
        self.assertIn('caller exited', result.stderr)
        self.assertEqual(self.leftovers(), [])

    def test_size_is_validated(self):
        self.assertEqual(headless.parse_size('1920x1080'), (1920, 1080))
        self.assertEqual(headless.parse_size('7680x4320'), (7680, 4320))
        for bad in ('1920', '0x10', 'axb', '1x2x3', '7681x10', '99999x99999'):
            with self.assertRaises(Exception):
                headless.parse_size(bad)

    def test_scale_is_validated(self):
        self.assertEqual(headless.parse_scale('1.25'), 1.25)
        self.assertEqual(headless.parse_scale('3'), 3.0)
        for bad in ('', 'x', '0.4', '3.5', 'nan', '-1'):
            with self.assertRaises(Exception):
                headless.parse_scale(bad)

    @unittest.skipUnless(headless.shutil.which('kscreen-doctor') and headless.shutil.which('wayland-info'),
                         'kscreen-doctor and wayland-info are required')
    def test_scale_reaches_wayland_clients_as_a_rounded_up_integer(self):
        # 125%の出力は、論理の大きさが1/1.25になり、wl_outputの整数の拡大率は2に切り上がる（実機のKWinと同じ形）。
        code, err = run_capturing_stderr(
            ['sh', '-c', 'wayland-info | grep -q "scale: 2," && wayland-info | grep -q "logical_width: 1536, logical_height: 864"'],
            size=(1920, 1080), scale=1.25)
        self.assertEqual(code, 0, err)


if __name__ == '__main__':
    unittest.main()
