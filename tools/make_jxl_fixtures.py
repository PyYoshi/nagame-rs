#!/usr/bin/env python3
"""JPEG XLの回帰テストに使う合成画像（tests/fixtures/jxl/）を作り直す。

システムのlibjxl（0.11系の共有ライブラリー）のエンコーダーをctypesで呼ぶ。中身は色を並べた
だけの合成データで、期待値は crates/codec/src/decode/tests.rs（補助プロセスを通る経路は
crates/codec/src/still/tests.rs）のテストに書いてある。エンコーダーの版が変わるとバイト列は
変わるが、可逆のものは復号結果が変わらない。

    python3 tools/make_jxl_fixtures.py
"""
import ctypes as C
import pathlib

L = C.CDLL('libjxl.so.0.11')


class Animation(C.Structure):
    _fields_ = [('tps_numerator', C.c_uint32), ('tps_denominator', C.c_uint32),
                ('num_loops', C.c_uint32), ('have_timecodes', C.c_int)]


class BasicInfo(C.Structure):
    _fields_ = [('have_container', C.c_int), ('xsize', C.c_uint32), ('ysize', C.c_uint32),
                ('bits_per_sample', C.c_uint32), ('exponent_bits_per_sample', C.c_uint32),
                ('intensity_target', C.c_float), ('min_nits', C.c_float),
                ('relative_to_max_display', C.c_int), ('linear_below', C.c_float),
                ('uses_original_profile', C.c_int), ('have_preview', C.c_int),
                ('have_animation', C.c_int), ('orientation', C.c_int),
                ('num_color_channels', C.c_uint32), ('num_extra_channels', C.c_uint32),
                ('alpha_bits', C.c_uint32), ('alpha_exponent_bits', C.c_uint32),
                ('alpha_premultiplied', C.c_int), ('preview', C.c_uint32 * 2),
                ('animation', Animation), ('intrinsic_xsize', C.c_uint32),
                ('intrinsic_ysize', C.c_uint32), ('padding', C.c_uint8 * 100)]


class PixelFormat(C.Structure):
    _fields_ = [('num_channels', C.c_uint32), ('data_type', C.c_int),
                ('endianness', C.c_int), ('align', C.c_size_t)]


class FrameHeader(C.Structure):
    # JxlFrameHeader。layer_info と blend_info は並べて書いてある。
    _fields_ = [('duration', C.c_uint32), ('timecode', C.c_uint32), ('name_length', C.c_uint32),
                ('is_last', C.c_int), ('have_crop', C.c_int), ('crop_x0', C.c_int32),
                ('crop_y0', C.c_int32), ('xsize', C.c_uint32), ('ysize', C.c_uint32),
                ('blendmode', C.c_int), ('source', C.c_uint32), ('alpha', C.c_uint32),
                ('clamp', C.c_int), ('save_as_reference', C.c_uint32)]


L.JxlEncoderCreate.restype = C.c_void_p
L.JxlEncoderFrameSettingsCreate.restype = C.c_void_p
L.JxlEncoderFrameSettingsCreate.argtypes = [C.c_void_p, C.c_void_p]
L.JxlEncoderFrameSettingsSetOption.argtypes = [C.c_void_p, C.c_int, C.c_int64]
L.JxlEncoderSetFrameDistance.argtypes = [C.c_void_p, C.c_float]
L.JxlEncoderSetFrameLossless.argtypes = [C.c_void_p, C.c_int]
L.JxlEncoderSetFrameHeader.argtypes = [C.c_void_p, C.POINTER(FrameHeader)]
L.JxlEncoderAddImageFrame.argtypes = [C.c_void_p, C.POINTER(PixelFormat), C.c_char_p, C.c_size_t]
L.JxlEncoderProcessOutput.argtypes = [C.c_void_p, C.POINTER(C.c_void_p), C.POINTER(C.c_size_t)]
L.JxlEncoderInitBasicInfo.argtypes = [C.POINTER(BasicInfo)]
L.JxlEncoderInitFrameHeader.argtypes = [C.POINTER(FrameHeader)]
L.JxlEncoderUseContainer.argtypes = [C.c_void_p, C.c_int]
L.JxlEncoderSetBasicInfo.argtypes = [C.c_void_p, C.POINTER(BasicInfo)]
L.JxlColorEncodingSetToSRGB.argtypes = [C.c_char_p, C.c_int]
L.JxlEncoderSetColorEncoding.argtypes = [C.c_void_p, C.c_char_p]
L.JxlEncoderCloseInput.argtypes = [C.c_void_p]
L.JxlEncoderDestroy.argtypes = [C.c_void_p]


def check(status, what):
    if status != 0:
        raise RuntimeError(f'{what}: {status}')


def encode(width, height, frames, *, channels=3, alpha=False, bits=8, distance=0.0,
           container=False, orientation=1, ticks=None, effort=7):
    """frames: [(画素, フレームの設定)]。画素は channels（とアルファ）を bits ビットで並べたもの
    （16ビットはリトルエンディアン）。distance が0なら可逆。"""
    encoder = L.JxlEncoderCreate(None)
    info = BasicInfo()
    L.JxlEncoderInitBasicInfo(C.byref(info))
    info.xsize, info.ysize, info.bits_per_sample = width, height, bits
    info.uses_original_profile = 1 if distance == 0 else 0
    info.num_color_channels, info.orientation = channels, orientation
    if alpha:
        info.num_extra_channels, info.alpha_bits = 1, bits
    if ticks:
        info.have_animation = 1
        info.animation.tps_numerator, info.animation.tps_denominator = ticks, 1
    check(L.JxlEncoderUseContainer(encoder, 1 if container else 0), 'container')
    check(L.JxlEncoderSetBasicInfo(encoder, C.byref(info)), 'basic info')
    colour = C.create_string_buffer(256)
    L.JxlColorEncodingSetToSRGB(colour, 1 if channels == 1 else 0)
    check(L.JxlEncoderSetColorEncoding(encoder, colour), 'colour')
    pixel = PixelFormat(channels + (1 if alpha else 0), 2 if bits == 8 else 3, 1, 0)
    for pixels, options in frames:
        settings = L.JxlEncoderFrameSettingsCreate(encoder, None)
        check(L.JxlEncoderFrameSettingsSetOption(settings, 0, effort), 'effort')
        if distance == 0:
            check(L.JxlEncoderSetFrameLossless(settings, 1), 'lossless')
        else:
            check(L.JxlEncoderSetFrameDistance(settings, distance), 'distance')
        header = FrameHeader()
        L.JxlEncoderInitFrameHeader(C.byref(header))
        header.duration = options.get('duration', 0)
        header.save_as_reference = options.get('reference', 0)
        header.blendmode = options.get('blend', 0)
        check(L.JxlEncoderSetFrameHeader(settings, C.byref(header)), 'frame header')
        check(L.JxlEncoderAddImageFrame(settings, C.byref(pixel), pixels, len(pixels)), 'frame')
    L.JxlEncoderCloseInput(encoder)
    data, chunk = bytearray(), C.create_string_buffer(1 << 16)
    while True:
        position, left = C.c_void_p(C.addressof(chunk)), C.c_size_t(len(chunk))
        status = L.JxlEncoderProcessOutput(encoder, C.byref(position), C.byref(left))
        data += chunk.raw[:len(chunk) - left.value]
        if status != 2:  # JXL_ENC_NEED_MORE_OUTPUT
            check(status, 'output')
            break
    L.JxlEncoderDestroy(encoder)
    return bytes(data)


RED, GREEN, BLUE, WHITE, BLACK, GREY = (
    [255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 255], [0, 0, 0], [128, 128, 128])


def flat(colour, count):
    return bytes(colour) * count


def main():
    out = pathlib.Path(__file__).resolve().parent.parent / 'tests' / 'fixtures' / 'jxl'
    out.mkdir(parents=True, exist_ok=True)
    grid = bytes(RED + GREEN + BLUE + WHITE + BLACK + GREY)  # 3×2。上の行が赤・緑・青。
    side = 1024
    layer = flat([40, 80, 160, 255], side * side)
    images = {
        # コンテナーなしの可逆。
        'grid.jxl': encode(3, 2, [(grid, {})]),
        # コンテナーに入れた可逆。乗算していないアルファ。
        'alpha.jxl': encode(2, 1, [(bytes([255, 0, 0, 64, 0, 0, 255, 255]), {})],
                            alpha=True, container=True),
        # 非可逆（XYB）。左半分が赤、右半分が青。
        'lossy.jxl': encode(32, 16, [(b''.join(flat(RED, 16) + flat(BLUE, 16) for _ in range(16)), {})],
                            distance=1.0),
        # 向き6（時計回りに90°回して表示する）。
        'turned.jxl': encode(3, 2, [(grid, {})], orientation=6),
        # 2フレームのアニメーション。1枚目が赤、2枚目が青。
        'animated.jxl': encode(2, 2, [(flat(RED, 4), {'duration': 5}), (flat(BLUE, 4), {'duration': 5})],
                               ticks=10),
        # 16ビットのグレースケール。0x4000と0xffff。
        'grey16.jxl': encode(2, 1, [(bytes([0x00, 0x40, 0xff, 0xff]), {})], channels=1, bits=16),
        # 塗りつぶした1024×1024。
        'flat.jxl': encode(side, side, [(layer, {})], alpha=True),
        # 同じ絵を5枚重ね（アルファで合成）、前の4枚を参照フレームの1・2・3・0番に残す。
        # libjxl 0.11.2は、この構成をeffort 2以上でエンコードできない。展開後は flat.jxl と
        # 同じ4 MiBで、復号は参照フレームのぶんだけ多くメモリーを使う。
        'layers.jxl': encode(side, side, [(layer, {'reference': slot, 'blend': 2}) for slot in (1, 2, 3, 0)]
                             + [(layer, {'blend': 2})], alpha=True, effort=1),
        # 塗りつぶした4096×4096の非可逆。復号は1 MiB以上のバッファーを確保する。
        'large.jxl': encode(4096, 4096, [(flat([40, 80, 160], 4096 * 4096), {})], distance=1.0, effort=1),
    }
    for name, data in images.items():
        (out / name).write_bytes(data)
        print(f'{name}: {len(data)} bytes')


if __name__ == '__main__':
    main()
