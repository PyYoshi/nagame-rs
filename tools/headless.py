#!/usr/bin/env python3
"""コマンドを、画面に出さない表示環境（仮想フレームバッファーのKWinと、その中のXwayland）の中で実行する。

標準出力・標準エラーはそのまま流し、コマンドの終了コードを返す。利用者のデスクトップにウィンドウを
開かず、フォーカスも奪わず、利用者の入力も届かない。実ウィンドウを使う補助ツール（`check_ui.py`、
メモリーの計測など）を包むために使う。

使い方: python3 tools/headless.py [--size 幅x高さ] [--scale 拡大率] コマンド [引数...]
必要なもの: kwin_wayland・dbus-run-session・Xwayland・xrdb（KDE Plasmaの環境なら入っている）。`--scale` には
kscreen-doctorも要る。

`--scale` は、仮想の出力の拡大率（Waylandの分数の拡大率。例 1.25）を、コマンドの前にKWinの出力の設定で変える。
KWinは125%の出力に整数の `wl_output.scale` 2を送るので、実機の分数の拡大率と同じ形を再現できる
（`kwin_wayland --scale` は仮想の出力に効かない）。

終了コード: コマンドのもの（シグナルで終わったら128+番号）。必要なものが無ければ127。コマンドが
始まらなかった、または終わる前に表示環境が終わったときは125（KWinのログの置き場と末尾を出す）。
Ctrl+Cは130、SIGTERM・SIGHUPは143。
"""
import argparse
import ctypes
import json
import os
import re
import select
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from collections import Counter
from pathlib import Path

REQUIRED = ('kwin_wayland', 'dbus-run-session', 'Xwayland', 'xrdb')
DEFAULT_SIZE = (3840, 2160)
# 仮想画面の大きさの上限（8K）。仮想のフレームバッファーは画素数に比例してメモリーを使うので、現実的な値で抑える。
MAX_SIZE = (7680, 4320)
# GPUIはX11で、Xft.dpiから拡大率を決める。120は拡大率1.25で、利用者の画面と同じ。仮想の画面には指定が無く
# 拡大率1になるので、既定のX11の実行はこの値で、小数の拡大率での丸め（物理画素への換算）を確かめ続ける。
# Waylandでは仮想出力の拡大率（1）になる。この2つで、小数の拡大率と拡大率1の両方を覆う。
XFT_DPI = 120
# コマンドが始まらなかった（または表示環境が先に終わった）ときの終了コード。
NOT_STARTED = 125
# 内側のコマンドが始まるまで待つ秒数。過ぎたら表示環境を止める。
START_TIMEOUT = 30
LOG_TAIL_LINES = 40
ENV_MARKER = 'NAGAME_HEADLESS'
SOCKET = 'nagame-headless'
PR_SET_CHILD_SUBREAPER = 36
SIGNALS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)

# 自動起動（D-Busのサービスの活性化）を一切しない、専用のセッションバスの設定。標準の設定は利用者の
# サービスのディレクトリーを含み、portalやksecretdなどが表示の無い環境で起動して異常終了する
# （コアダンプが残り、利用者のセッションのクラッシュ報告にも届く）。
BUS_CONFIG = '''<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <keep_umask/>
  <listen>unix:dir={runtime}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
'''

# KWinが入力メソッド（plasma-keyboard）を起動しないようにする設定。
KWINRC = '[Wayland]\nInputMethod=\n'


def parse_size(text):
    """`幅x高さ` を (幅, 高さ) にする。argparseのtypeとして使う。"""
    match = re.fullmatch(r'([1-9][0-9]{0,4})x([1-9][0-9]{0,4})', text)
    if not match:
        raise argparse.ArgumentTypeError(f'{text!r}: use 幅x高さ, e.g. 1920x1080')
    size = int(match[1]), int(match[2])
    if size[0] > MAX_SIZE[0] or size[1] > MAX_SIZE[1]:
        raise argparse.ArgumentTypeError(f'{text!r}: at most {MAX_SIZE[0]}x{MAX_SIZE[1]}')
    return size


# 拡大率の範囲（KWinの出力の設定が受け付ける範囲の内側）。
SCALE_RANGE = (0.5, 3.0)


def parse_scale(text):
    """`1.25` のような拡大率。argparseのtypeとして使う。"""
    try:
        scale = float(text)
    except ValueError:
        raise argparse.ArgumentTypeError(f'{text!r}: use a number, e.g. 1.25') from None
    if not SCALE_RANGE[0] <= scale <= SCALE_RANGE[1]:
        raise argparse.ArgumentTypeError(f'{text!r}: use {SCALE_RANGE[0]:g} to {SCALE_RANGE[1]:g}')
    return scale


def inside():
    """このプロセスが、`run` が作った表示環境の中で動いているか。"""
    return (os.environ.get(ENV_MARKER) == '1' and os.environ.get('WAYLAND_DISPLAY') == SOCKET
            and os.path.basename(os.environ.get('XDG_RUNTIME_DIR', '')).startswith('nh-'))


def missing_tools(scale=None):
    required = REQUIRED + (('kscreen-doctor',) if scale is not None else ())
    return [name for name in required if shutil.which(name) is None]


def set_scale(scale):
    """表示環境の中で、仮想の出力（1つ）の拡大率をscaleにし、反映されたことを確かめる。

    専用のセッションバスはサービスを自動起動しないので、kscreen-doctorの後端（KWayland）を
    プロセスの中で動かす。一覧は標準出力か標準エラーに色付きで出るので、両方を読んで色を除く。
    KWinは拡大率を1/120の刻みに丸めるので、その差までは同じとみなす。失敗したときは、kscreen-doctorの
    出力を例外の文言に含める。
    """
    env = dict(os.environ, KSCREEN_BACKEND='KWayland', KSCREEN_BACKEND_INPROCESS='1')

    def doctor(*arguments):
        result = subprocess.run(['kscreen-doctor', *arguments], env=env, stdin=subprocess.DEVNULL,
                                capture_output=True, text=True, errors='replace', timeout=20)
        text = re.sub(r'\x1b\[[0-9;]*m', '', result.stdout + result.stderr)
        if result.returncode:
            raise RuntimeError(f'kscreen-doctor {" ".join(arguments)} exited with {result.returncode}: {text.strip()}')
        return text

    listing = doctor('-o')
    names = re.findall(r'^Output: \d+ (\S+)', listing, re.M)
    if len(names) != 1:
        raise RuntimeError(f'expected one virtual output in kscreen-doctor -o: {listing.strip()}')
    doctor(f'output.{names[0]}.scale.{scale:g}')
    listing = doctor('-o')
    applied = re.findall(r'^\s*Scale: (\S+)', listing, re.M)
    if len(applied) != 1 or abs(float(applied[0]) - scale) > 1 / 120:
        raise RuntimeError(f'the output scale is not {scale:g}: {listing.strip()}')


def _stat(pid):
    """(ppid, 状態, comm)。読めなければNone。commには括弧が入りうるので、最後の ')' で分ける。"""
    try:
        data = Path(f'/proc/{pid}/stat').read_bytes()
    except OSError:
        return None
    head, tail = data.rsplit(b')', 1)
    comm = head.split(b'(', 1)[1].decode(errors='replace')
    fields = tail.split()
    return int(fields[1]), fields[0].decode(), comm


def _children():
    """自分の子（孤児になった孫を含む。subreaperなので）のpidと名前。"""
    me = os.getpid()
    found = {}
    for entry in os.listdir('/proc'):
        if entry.isdigit() and (info := _stat(int(entry))) and info[0] == me:
            found[int(entry)] = info
    return found


def _alive():
    """子のうち終わっていないものを {pid: 名前} で返す。終わったものは回収する。"""
    alive = {}
    for pid, (_, _, comm) in _children().items():
        try:
            if os.waitpid(pid, os.WNOHANG)[0]:
                continue
        except ChildProcessError:
            continue
        alive[pid] = comm
    return alive


def _reap(interrupted):
    """表示環境の子孫が終わるのを待ち、残っていれば止めて回収する。(止めたものの名前, 止められなかったものの名前) を返す。

    見張り役はsubreaperなので、孫は親が終わると自分の子になる。
    """
    stopped = {}
    now = time.monotonic()
    natural = now + (0.3 if interrupted else 3)
    while _alive() and time.monotonic() < natural:
        time.sleep(0.05)
    deadline = time.monotonic() + 8
    sent = {}
    while time.monotonic() < deadline:
        alive = _alive()
        if not alive:
            return list(stopped.values()), []
        for pid, comm in alive.items():
            # 1回目はSIGTERM、1秒たっても残っていればSIGKILL。
            if pid not in sent:
                sig = signal.SIGTERM
            elif time.monotonic() - sent[pid] > 1:
                sig = signal.SIGKILL
            else:
                continue
            try:
                os.kill(pid, sig)
                sent.setdefault(pid, time.monotonic())
                stopped[pid] = comm
            except OSError:
                pass
        time.sleep(0.05)
    return list(stopped.values()), list(_alive().values())


def _forward(path, sink, stop):
    """追記されるファイルを、止められるまでsinkへ写す（止められたあとに残りも写す）。"""
    with open(path, 'rb') as source:
        while True:
            chunk = source.read(65536)
            if chunk:
                sink.write(chunk)
                sink.flush()
                continue
            if stop.is_set():
                return
            time.sleep(0.05)


def run(command, size=DEFAULT_SIZE, cwd=None, scale=None):
    """commandを画面に出さない表示環境の中で実行し、終了コードを返す。scaleは仮想の出力の拡大率（`set_scale`）。

    表示環境の起動と後片付けは、専用の子プロセス（見張り役。`supervise`）が行う。見張り役だけがsubreaperに
    なり、表示環境の孤児になった子孫を集めて、終了後に止めて回収する。呼び出し側のプロセスの性質は変えず、
    呼び出し側が持っていた子プロセスとその子孫には触れない。標準出力・標準エラーは見張り役がそのまま流す。
    割り込み（Ctrl+C、SIGTERM、SIGHUP）は見張り役へ渡し、後片付けが済んでから、130（SIGINT）か143を返す。
    終了後に残った子孫を止めたときは、その数と名前を見張り役が標準エラーへ出す。
    """
    missing = missing_tools(scale)
    if missing:
        print(f'headless: required commands not found: {", ".join(missing)}', file=sys.stderr)
        return 127
    spec = json.dumps({'argv': list(command), 'size': list(size), 'cwd': os.fspath(cwd or os.getcwd()),
                       'caller': os.getpid(), 'scale': scale})
    process = subprocess.Popen([sys.executable, str(Path(__file__).resolve()), '--supervise', spec],
                               stdin=subprocess.DEVNULL)
    previous = {sig: signal.signal(sig, lambda number, _: process.send_signal(number))
                for sig in (signal.SIGTERM, signal.SIGHUP)}
    try:
        while True:
            try:
                code = process.wait()
                break
            except KeyboardInterrupt:
                process.send_signal(signal.SIGINT)
    finally:
        for sig, handler in previous.items():
            signal.signal(sig, handler)
    return 128 - code if code < 0 else code


def supervise(spec):
    """見張り役。表示環境を起動し、コマンドの終了を待ち、子孫を片付けて、終了コードを返す。

    シグナルは「受けたことを覚えるだけ」にし、後片付けは途中で止まらない。出力を写すスレッドは
    最初からシグナルをブロックして作る（処理関数は主スレッドで動くため、受け手を主スレッドだけにする）。
    """
    command, size, cwd = spec['argv'], spec['size'], spec['cwd']
    received = []
    for sig in SIGNALS:
        signal.signal(sig, lambda number, _: received.append(number))
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0:
        print('headless: prctl(PR_SET_CHILD_SUBREAPER) failed', file=sys.stderr)
        return NOT_STARTED
    # 呼び出し側の消滅も、割り込みとして扱う。
    parent = os.pidfd_open(spec['caller'])
    if os.getppid() != spec['caller']:
        # 起動する前に呼び出し側が終わっていた（親が別のプロセスに替わった）。
        os.close(parent)
        print('headless: the caller exited before the session started', file=sys.stderr)
        return NOT_STARTED
    base = runtime = None
    keep = False
    code = NOT_STARTED
    stop = threading.Event()
    threads = []
    process = None
    signal.pthread_sigmask(signal.SIG_BLOCK, SIGNALS)
    try:
        try:
            base = Path(tempfile.mkdtemp(prefix='nagame-headless-'))
            runtime_parent = os.environ.get('XDG_RUNTIME_DIR') or f'/run/user/{os.getuid()}'
            # Unixソケットのパスは108バイトまで、KWinの `--exit-with-session` の値は空白で分けられる。
            # このディレクトリーに内側の起動用のファイルも置くので、短く空白の無い名前で作る（モードは0700）。
            runtime = Path(tempfile.mkdtemp(prefix='nh-', dir=runtime_parent))
        except OSError as error:
            print(f'headless: cannot create a temporary directory: {error}', file=sys.stderr)
            return NOT_STARTED
        if re.search(r'\s', str(runtime)):
            print(f'headless: the runtime directory path contains whitespace: {runtime}', file=sys.stderr)
            return NOT_STARTED
        for name in ('config', 'cache', 'state', 'data'):
            (base / name).mkdir()
        (base / 'config' / 'kwinrc').write_text(KWINRC)
        for name in ('out', 'err'):
            (base / name).touch()
        # 制御用のファイルは、コマンドの `XDG_RUNTIME_DIR` の直下ではなく下位のディレクトリーに置く。
        control = runtime / '.headless'
        control.mkdir(mode=0o700)
        started, status, abort = control / 'started', control / 'status', control / 'abort'
        (control / 'spec.json').write_text(json.dumps({
            'argv': command, 'cwd': cwd, 'supervisor': os.getpid(), 'dpi': XFT_DPI, 'scale': spec.get('scale'),
            'base': str(base),
            'runtime': str(runtime), 'started': str(started), 'abort': str(abort),
            'out': str(base / 'out'), 'err': str(base / 'err'), 'status': str(status),
        }))
        (control / 'bus.conf').write_text(BUS_CONFIG.format(runtime=runtime))
        inner = control / 'inner.sh'
        inner.write_text(f'#!/bin/sh\nexec {shlex.quote(sys.executable)} {shlex.quote(str(Path(__file__).resolve()))}'
                         f' --inner {shlex.quote(str(control / "spec.json"))}\n')
        inner.chmod(0o700)
        env = {k: v for k, v in os.environ.items() if k not in ('DISPLAY', 'WAYLAND_DISPLAY', 'WAYLAND_SOCKET')}
        env.update(XDG_CONFIG_HOME=str(base / 'config'), XDG_CACHE_HOME=str(base / 'cache'),
                   XDG_STATE_HOME=str(base / 'state'), XDG_DATA_HOME=str(base / 'data'),
                   XDG_RUNTIME_DIR=str(runtime),
                   # KWinが落ちたときに、利用者の画面へクラッシュの報告ダイアログを出させない。
                   KDE_DEBUG='1', **{ENV_MARKER: '1'})
        kwin = ['dbus-run-session', f'--config-file={control / "bus.conf"}', '--', 'kwin_wayland', '--virtual',
                '--width', str(size[0]), '--height', str(size[1]), '--xwayland', '--socket', SOCKET,
                '--no-lockscreen', '--no-global-shortcuts', '--no-kactivities', '--exit-with-session', str(inner)]
        for name, sink in (('out', sys.stdout), ('err', sys.stderr)):
            threads.append(threading.Thread(target=_forward, args=(base / name, sink.buffer, stop), daemon=True))
            threads[-1].start()
        # 子プロセスへシグナルのマスクを引き継がないよう、スレッドを作った後に戻す。
        signal.pthread_sigmask(signal.SIG_UNBLOCK, SIGNALS)
        kwin_log = base / 'kwin.log'
        with open(kwin_log, 'wb') as log:
            process = subprocess.Popen(kwin, env=env, cwd=cwd, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                                       start_new_session=True)
        begin = time.monotonic()
        timed_out = False
        while process.poll() is None and not received:
            if select.select([parent], [], [], 0.05)[0]:
                received.append(signal.SIGTERM)
            elif not started.exists() and time.monotonic() - begin > START_TIMEOUT:
                timed_out = True
                break
        interrupted = bool(received)
        if process.poll() is None:
            # 内側へ知らせてコマンドを止めさせる。表示環境は内側が終われば終わる。
            abort.touch()
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                pass
        if interrupted:
            code = 130 if received[0] == signal.SIGINT else 143
        elif status.exists():
            code = int(status.read_text())
        else:
            keep = True
            if timed_out:
                reason = f'the command did not start within {START_TIMEOUT} s'
            elif started.exists():
                reason = 'the headless session ended before the command finished'
            else:
                reason = f'the command did not start (KWin exit status {process.poll()})'
            tail = kwin_log.read_text(errors='replace').splitlines()[-LOG_TAIL_LINES:]
            print(f'headless: {reason}; kept {base}, last lines of {kwin_log}:', file=sys.stderr)
            print('\n'.join(tail), file=sys.stderr)
        return code
    finally:
        try:
            if process is not None and process.poll() is None:
                for sig in (signal.SIGTERM, signal.SIGKILL):
                    try:
                        os.killpg(process.pid, sig)
                    except OSError:
                        pass
                    try:
                        process.wait(timeout=3)
                        break
                    except subprocess.TimeoutExpired:
                        pass
            stopped, left = _reap(bool(received))
            if stopped and not received:
                names = ', '.join(f'{name} x{n}' for name, n in Counter(stopped).items())
                print(f'headless: stopped {len(stopped)} process(es) left after the session: {names}',
                      file=sys.stderr)
            if left:
                names = ', '.join(f'{name} x{n}' for name, n in Counter(left).items())
                print(f'headless: {len(left)} process(es) could not be stopped: {names}', file=sys.stderr)
            stop.set()
            for thread in threads:
                thread.join()
            if runtime is not None:
                shutil.rmtree(runtime, ignore_errors=True)
            if base is not None and not keep:
                shutil.rmtree(base, ignore_errors=True)
        finally:
            os.close(parent)


def inner(spec_path):
    """KWinの中で動く側。Xft.dpi（と指定があれば出力の拡大率）を設定してコマンドを実行し、終了コードをファイルへ書く。

    見張り役が `abort` を作る、または消えたら、コマンドのプロセスグループを止めて終わる。消えた場合
    （強制終了）は、誰も片付けないので、表示環境が終わった後（最大60秒待つ）に一時ディレクトリーも消す。
    見張り役だけが強制終了されたとき、`setsid` で外へ出た子孫は止められない（設計上の限界）。
    """
    spec = json.loads(Path(spec_path).read_text())
    Path(spec['started']).touch()
    pidfd = os.pidfd_open(spec['supervisor'])
    with open(spec['out'], 'ab') as out, open(spec['err'], 'ab') as err:
        try:
            subprocess.run(['xrdb', '-merge'], input=f'Xft.dpi: {spec["dpi"]}\n'.encode(), check=True)
            if spec.get('scale') is not None:
                set_scale(spec['scale'])
                # 拡大率の設定は `started` の後なので、その間の中止と見張り役の消滅をここで見る。
                if Path(spec['abort']).exists() or select.select([pidfd], [], [], 0)[0]:
                    raise RuntimeError('aborted while setting the output scale')
            process = subprocess.Popen(spec['argv'], cwd=spec['cwd'], stdin=subprocess.DEVNULL, stdout=out,
                                       stderr=err, start_new_session=True)
        except (OSError, subprocess.SubprocessError, RuntimeError, ValueError) as error:
            err.write(f'headless: {error}\n'.encode())
            Path(spec['status']).write_text(str(NOT_STARTED))
            return
        orphaned = False
        while process.poll() is None:
            orphaned = bool(select.select([pidfd], [], [], 0.1)[0])
            if orphaned or Path(spec['abort']).exists():
                for sig in (signal.SIGTERM, signal.SIGKILL):
                    try:
                        os.killpg(process.pid, sig)
                    except OSError:
                        pass
                    try:
                        process.wait(timeout=2)
                        break
                    except subprocess.TimeoutExpired:
                        pass
                break
        code = process.returncode
    if orphaned:
        subprocess.Popen(['sh', '-c', 'i=0; while kill -0 "$1" 2>/dev/null && [ $i -lt 300 ]; do sleep 0.2; i=$((i+1)); done; rm -rf "$2" "$3"',
                          'sh', str(os.getppid()), spec['runtime'], spec['base']],
                         stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                         start_new_session=True)
        return
    # シグナルで終わったときは、シェルの慣例に合わせて128+番号にする。
    Path(spec['status']).write_text(str(128 - code if code < 0 else code))


def main():
    if len(sys.argv) == 3 and sys.argv[1] == '--inner':
        inner(sys.argv[2])
        return
    if len(sys.argv) == 3 and sys.argv[1] == '--supervise':
        sys.exit(supervise(json.loads(sys.argv[2])))
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--size', type=parse_size, default=DEFAULT_SIZE, metavar='幅x高さ',
                        help='仮想画面の大きさ（既定: %d×%d、上限 %d×%d）' % (DEFAULT_SIZE + MAX_SIZE))
    parser.add_argument('--scale', type=parse_scale, metavar='拡大率',
                        help='仮想の出力の拡大率（例 1.25。既定は1。kscreen-doctorが要る）')
    parser.add_argument('command', nargs=argparse.REMAINDER, help='実行するコマンドと引数')
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ['--'] else args.command
    if not command:
        parser.error('a command is required')
    sys.exit(run(command, args.size, scale=args.scale))


if __name__ == '__main__':
    main()
