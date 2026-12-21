#!/usr/bin/env python3
"""GPUIの実ウィンドウで回帰テストを行う。

キー入力はアプリ内で発行し、設定と画像は一時ディレクトリに用意する。

先にビルド: cargo build --locked --features ui-smoke
実行: python3 tools/check_ui.py [target/debug/nagame]
既定では、画面に出さない表示環境（tools/headless.py）の中で実行する。利用者のデスクトップには
ウィンドウを開かず、利用者の入力も届かない。--visible を付けたときだけ、今のセッションの画面で実行する
（実行中はキーボードとマウスに触れないこと）。デスクトップ全体への入力は送らない。
"""
import os
import argparse
import shutil
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import threading
import time
import zlib

sys.path.insert(0, str(Path(__file__).resolve().parent))
import headless

ROOT = Path(__file__).resolve().parent.parent
# ビューアーが待ちの時間切れで止まるときに出す行の始まり（`ui_smoke::timed_out`）。
TIMED_OUT = 'Timed out waiting for '


def x_windows(pid):
    """今のDISPLAYの窓の木と、各窓の状態を標準エラーへ出す（待ちの時間切れ・異常終了の手掛かり。pidは
    ビューアー）。xwininfo・xpropが無ければ、その分は黙って飛ばす。"""
    def run(*command):
        if shutil.which(command[0]) is None:
            return None
        try:
            return subprocess.run(command, text=True, capture_output=True, timeout=10).stdout
        except (OSError, subprocess.SubprocessError):
            return None
    print(f'--- X windows on {os.environ.get("DISPLAY")} (viewer pid {pid})', file=sys.stderr, flush=True)
    tree = run('xwininfo', '-root', '-tree')
    if tree is not None:
        print(tree, file=sys.stderr, flush=True)
    clients = run('xprop', '-root', '_NET_CLIENT_LIST', '_NET_CLIENT_LIST_STACKING', '_NET_ACTIVE_WINDOW')
    if clients is None:
        return
    print(clients, file=sys.stderr, flush=True)
    listed = clients.split('_NET_ACTIVE_WINDOW')[0]
    for window in dict.fromkeys(word.rstrip(',') for word in listed.split() if word.startswith('0x')):
        state = run('xprop', '-id', window, 'WM_STATE', '_NET_WM_STATE', 'WM_NAME', '_NET_WM_PID')
        print(f'window {window}:\n{state}', file=sys.stderr, flush=True)


def png(path, width, height, color, rectangles=()):
    """単色のRGBA PNGを書く。rectanglesは (x, y, 幅, 高さ, 色) で、後のものが上に重なる。"""
    def chunk(kind, data):
        return struct.pack('>I', len(data)) + kind + data + struct.pack('>I', zlib.crc32(kind + data))
    rows = []
    for y in range(height):
        row = bytearray(bytes(color) * width)
        for left, top, w, h, fill in rectangles:
            if top <= y < top + h:
                row[left * 4:(left + w) * 4] = bytes(fill) * w
        rows.append(b'\0' + bytes(row))
    path.write_bytes(b'\x89PNG\r\n\x1a\n' + chunk(b'IHDR', struct.pack('>IIBBBBB', width, height, 8, 6, 0, 0, 0))
                     + chunk(b'IDAT', zlib.compress(b''.join(rows))) + chunk(b'IEND', b''))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', nargs='?', default='target/debug/nagame')
    parser.add_argument('--window-state-only', action='store_true', help='ウィンドウの大きさ・位置・最大化の保存と復元だけを確かめる')
    parser.add_argument('--wayland', action='store_true',
                        help='X11ではなくWaylandで実行する（ヘッドレスでは、その中のKWinのWayland）')
    parser.add_argument('--visible', action='store_true',
                        help='画面に出さず実行する代わりに、今のセッションの画面で実行する（実行中は入力に触れず、ウィンドウを最小化・覆わない）')
    parser.add_argument('--size', type=headless.parse_size, metavar='幅x高さ',
                        help='ヘッドレスの仮想画面の大きさ（既定: %d×%d）' % headless.DEFAULT_SIZE)
    parser.add_argument('--scale', type=headless.parse_scale, metavar='拡大率',
                        help='ヘッドレスの仮想の出力の拡大率（例 1.25。Waylandの分数の拡大率の確認に使う。kscreen-doctorが要る）')
    args = parser.parse_args()
    if args.visible and (args.size or args.scale):
        parser.error('--size and --scale only apply to the headless run')
    if args.scale and not args.wayland:
        parser.error('--scale only applies with --wayland')
    if not args.visible and not headless.inside():
        # 画面に出さない表示環境の中で、自分自身を実行し直す。
        script = str(Path(__file__).resolve())
        code = headless.run([sys.executable, script, *sys.argv[1:]], args.size or headless.DEFAULT_SIZE,
                            scale=args.scale)
        # Waylandでは、分数の拡大率でも窓が縮まないことも確かめる（GPUIの画面は物理の画素を切り上げた整数の
        # 拡大率で割るので、論理の画面より小さい。1100×620は、1920×1080の125%の論理の画面（1536×864）に
        # 収まり、GPUIの画面（960×540）には収まらない）。
        if code == 0 and args.wayland and args.scale is None:
            if shutil.which('kscreen-doctor'):
                code = headless.run([sys.executable, script, args.binary, '--window-state-only', '--wayland'],
                                    (1920, 1080), scale=1.25)
            else:
                print('SKIP: window state at a fractional scale (kscreen-doctor not found)', flush=True)
        sys.exit(code)
    binary = Path(args.binary).resolve()
    with tempfile.TemporaryDirectory(prefix='nagame-window-check-') as temporary:
        root = Path(temporary)
        images = root / 'images'
        images.mkdir()
        source = root / 'source.png'
        png(source, 1600, 1200, (50, 80, 180, 255))
        # 高速な画像送りの負荷試験用に、同じPNGへのハードリンクを並べる。
        for i in range(501):
            os.link(source, images / f'{i:04}.png')
        env = dict(os.environ, NAGAME_UI_SMOKE='1', RUST_BACKTRACE='1', XDG_CONFIG_HOME=str(root / 'config'))
        # このスクリプトが使うシナリオの指定は外から引き継がず、各runで明示する。
        env.pop('NAGAME_UI_RESTART', None)
        env.pop('NAGAME_UI_STRESS', None)
        env.pop('NAGAME_UI_FOLDER_NAVIGATION', None)
        env.pop('NAGAME_UI_WINDOW_STATE', None)
        env.pop('NAGAME_UI_ANIMATION', None)
        env.pop('NAGAME_UI_PDF', None)
        env.pop('NAGAME_UI_STILL', None)
        env.pop('NAGAME_UI_TEXTURE', None)
        env.pop('NAGAME_UI_TEXTURE_LIMIT', None)
        env.pop('NAGAME_UI_COMPARE', None)
        env.pop('NAGAME_UI_COMPARE_LAUNCH', None)
        env.pop('NAGAME_UI_COMPARE_BAR', None)
        # PDFの補助プロセスが使う、`just pdfium` で取得した固定版のPDFium。
        if 'NAGAME_PDFIUM_LIBRARY' not in env:
            library = subprocess.run([sys.executable, str(ROOT / 'tools/fetch_pdfium.py')], check=True,
                                     text=True, stdout=subprocess.PIPE).stdout.strip()
            env['NAGAME_PDFIUM_LIBRARY'] = library
        if args.wayland:
            if not (env.get('WAYLAND_DISPLAY') or env.get('WAYLAND_SOCKET')):
                raise RuntimeError('A Wayland session is required')
        else:
            env.pop('WAYLAND_DISPLAY', None)
            env.pop('WAYLAND_SOCKET', None)

        # Xの窓の状態は、ヘッドレスのX11で実行するときだけ出す（Waylandではビューアーの窓がXに無く、
        # --visibleでは利用者の画面の窓を読んでしまう）。
        x_state = not args.wayland and headless.inside()

        def run(paths, extra, cwd=None):
            """pathsは1つのパスか、起動引数に並べるパスのリスト。cwdは作業ディレクトリー。"""
            paths = paths if isinstance(paths, list) else [paths]
            started = time.monotonic()
            process = subprocess.Popen([str(binary), *map(str, paths)], env=dict(env, **extra), cwd=cwd,
                                       stderr=subprocess.PIPE, text=True, errors='replace')
            dumped = threading.Event()

            def forward():
                # 標準エラーをそのまま流し、待ちの時間切れの行が来たら、窓がまだあるうちに状態を出す
                # （ビューアーは時間切れの行を出した後、少し待ってから止まる）。
                for line in process.stderr:
                    sys.stderr.write(line)
                    sys.stderr.flush()
                    if x_state and line.startswith(TIMED_OUT) and not dumped.is_set():
                        dumped.set()
                        x_windows(process.pid)
            reader = threading.Thread(target=forward, daemon=True)
            reader.start()
            try:
                result = process.wait(timeout=40)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
                raise RuntimeError('UI check timed out: build with --features ui-smoke') from None
            finally:
                reader.join(timeout=15)
            if result:
                if x_state and not dumped.is_set():
                    x_windows(process.pid)
                raise RuntimeError(f'Viewer exited with status {result}')
            scenario = ','.join(key for key in extra if key.startswith('NAGAME_UI_')) or 'default'
            print(f'TIME: {scenario} {time.monotonic() - started:.2f} s', flush=True)

        geometry_config = root / 'window-config'
        for mode in ('resize', 'restore', 'maximized'):
            run(source, {'NAGAME_UI_WINDOW_STATE': mode, 'XDG_CONFIG_HOME': str(geometry_config)})
        if args.window_state_only:
            print('PASS: window state save/restart/maximize/fullscreen regression')
            return
        folders = root / 'folders'
        for folder in ('01', '02'):
            directory = folders / folder
            directory.mkdir(parents=True)
            for name in ('01.png', '02.png', '03.png'):
                png(directory / name, 64, 64, (50, 80, 180, 255))
        run(folders / '02/01.png', {'NAGAME_UI_FOLDER_NAVIGATION': '1'})
        run(images / '0000.png', {'NAGAME_UI_STRESS': '1'})
        run(source, {'NAGAME_UI_ANIMATION': '1'})
        run(source, {'NAGAME_UI_PDF': '1'})
        # 静止画の補助プロセス: 正常・壊れた画像・展開上限を超える画像・補助プロセスを異常終了させる
        # 画像（ui-smokeのビルドだけが持つ試験用の仕組み）・正常・正常・拡張子のない画像。拡張子の
        # ない、中身が画像でないファイル（notes）は一覧に載らない。
        stills = root / 'stills'
        stills.mkdir()
        for name in ('01.png', '05.png', '06.png'):
            png(stills / name, 64, 48, (50, 80, 180, 255))
        (stills / '02.png').write_bytes(b'\x89PNG\r\n\x1a\n' + b'\0' * 64)
        png(stills / '03.png', 800, 800, (200, 40, 40, 255))
        (stills / '04.png').write_bytes(b'NAGAME-FAULT-INJECTION' + b'\0' * 64)
        png(stills / '07', 40, 30, (30, 160, 90, 255))
        (stills / 'notes').write_text('not an image\n')
        run(stills / '01.png', {'NAGAME_UI_STILL': '1'})
        # GPUのテクスチャの上限を64に下げ、それを超える200×120の画像を縮めて描くこと。続けて実際の
        # 上限を超える画像をGPUIに描かせ、文言が出ること。
        textures = root / 'textures'
        textures.mkdir()
        png(textures / 'wide.png', 200, 120, (200, 120, 40, 255), [(10, 10, 20, 12, (30, 60, 200, 255))])
        run(textures / 'wide.png', {'NAGAME_UI_TEXTURE': '1', 'NAGAME_UI_TEXTURE_LIMIT': '64'})
        # 比較モード: 基準、矩形（10×6）と離れた1画素だけ違う現在、差分画像の組。
        shots = root / 'shots'
        shots.mkdir()
        white, changed = (250, 250, 250, 255), (200, 40, 40, 255)
        marks = [(20, 30, 10, 6, changed), (150, 90, 1, 1, changed)]
        png(shots / 'first.png', 64, 64, (50, 80, 180, 255))
        png(shots / 'shot-expected.png', 200, 120, white)
        png(shots / 'shot-actual.png', 200, 120, white, marks)
        png(shots / 'shot-diff.png', 200, 120, white, [(*mark[:4], (255, 0, 0, 255)) for mark in marks])
        run(shots / 'shot-actual.png', {'NAGAME_UI_COMPARE': '1'})
        # 比較バー。ボタンは描いた位置を確かめてからクリックと同じ処理を、スライダーと画像領域は
        # マウスのリスナーと同じメソッドを直接呼ぶ（GPUI 0.2.2はアプリ内でマウスの入力を発行できなかった。
        # 0.3.0ではできるが、方式は変えていない）。
        run(shots / 'shot-actual.png', {'NAGAME_UI_COMPARE_BAR': '1'})
        # 起動引数の組。役割は名前から決まることを確かめるため、現在を先に渡す。端末での使い方に
        # 合わせ、組のフォルダで相対パスを渡す。兄弟フォルダの無いフォルダの組（フォルダ移動の
        # 失敗から比較の前の画像へ戻ること）も使う。
        lonely = root / 'lonely' / 'only'
        lonely.mkdir(parents=True)
        png(lonely / 'old.png', 32, 32, white)
        png(lonely / 'new.png', 32, 32, white, [(4, 4, 2, 2, changed)])
        run(['shot-actual.png', 'shot-expected.png', 'shot-diff.png'], {'NAGAME_UI_COMPARE_LAUNCH': '1'}, cwd=shots)
        pages = root / 'pages'
        pages.mkdir()
        png(pages / '01.png', 400, 600, (255, 0, 0, 255))
        png(pages / '02.png', 400, 600, (0, 0, 255, 255))
        png(pages / '03.png', 800, 400, (0, 255, 0, 255))
        png(pages / '04.png', 400, 600, (255, 255, 0, 255))
        png(pages / '05.png', 400, 600, (180, 0, 180, 255))
        run(pages / '01.png', {})
        run(pages / '01.png', {'NAGAME_UI_RESTART': '1'})
        print('PASS: real-window regression and process shutdown')


if __name__ == '__main__':
    main()
