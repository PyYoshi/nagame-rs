//! GPUが載せられるテクスチャの1辺の上限と、画像を描く要素。
//!
//! GPUI 0.3.0の描画（wgpu）は、デバイスをアダプターの申告値（`max_texture_dimension_2d`）で作り、
//! それを超える画像を描かない（`Window::paint_image` が `failed to allocate` を返す）。GPUIは上限の
//! 値をアプリへ公開しないので、GPUIが選んだアダプターを `Window::gpu_specs()` の名前で探し、同じ
//! wgpuで申告値を読む。理由と挙動は docs/architecture.md の「GPUのテクスチャの上限」を参照。

use gpui::{Corners, Div, GpuSpecs, ImageId, ParentElement, RenderImage, Styled, canvas, div};
use std::{cell::Cell, rc::Rc, sync::Arc};

/// 上限が分からないときの値。画像の1辺の上限（`decode::MAX_SIDE`）と同じで、従来の前提のまま
/// 元の画像をGPUへ渡す。
pub const UNKNOWN: u32 = 16384;

/// wgpuが下位の互換（`Limits::downlevel_defaults`）でも保証する1辺。これより小さい申告値は
/// 読み違いとみなして使わない。
const SMALLEST: u32 = 2048;

/// アダプターの名前と、テクスチャの1辺の上限。
#[derive(Clone, Debug)]
pub struct Adapter {
    name: String,
    driver: String,
    side: u32,
}

/// GPUIと同じ後端のアダプターを列挙する。まずVulkanを列挙し、1つも無ければGL（表示のハンドルが
/// 無いのでEGLのsurfaceless）を列挙する。wgpuのパニックは受け止めて、空にする。
///
/// GPUIが自分のVulkanのインスタンスを作る前（最初の窓を開く前）に済ませる。描画中のGPUIと
/// 並行して別のインスタンスを作る・破棄すると、Vulkanのローダーの全体の一覧が競合し、GPUIの
/// デバイスの呼び出し（`SetDebugUtilsObjectNameEXT` 等）が異常終了することがある（ヘッドレスの
/// X11で、`loader_get_icd_and_device` のSIGSEGVを確かめた）。
pub fn adapters() -> Vec<Adapter> {
    let list = |backends: wgpu::Backends| {
        std::panic::catch_unwind(|| {
            let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
            descriptor.backends = backends;
            let instance = wgpu::Instance::new(descriptor);
            pollster::block_on(instance.enumerate_adapters(backends))
                .iter()
                .map(|adapter| {
                    let info = adapter.get_info();
                    Adapter {
                        name: info.name,
                        driver: info.driver,
                        side: adapter.limits().max_texture_dimension_2d,
                    }
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
    };
    let vulkan = list(wgpu::Backends::VULKAN);
    if vulkan.is_empty() {
        list(wgpu::Backends::GL)
    } else {
        vulkan
    }
}

/// GPUIが描画に使っているアダプター（`Window::gpu_specs()` のデバイス名・ドライバー名が一致
/// するもの。複数あれば小さいほう）の、テクスチャの1辺の上限。見つからなければNone。
pub fn texture_side(adapters: &[Adapter], specs: &GpuSpecs) -> Option<u32> {
    adapters
        .iter()
        .filter(|adapter| adapter.name == specs.device_name && adapter.driver == specs.driver_name)
        .map(|adapter| adapter.side)
        .min()
        .filter(|side| *side >= SMALLEST)
}

/// GPUIが描けなかった画像（テクスチャの上限を超えた等）。描画の中で記録し、`Viewer::render` が
/// フレームの初めに取り出してステータスバーに出す（`take`）。描き続けて失敗する間は毎フレーム
/// 記録し直されるので、描かなくなれば（縮めた画像に替わる・別の画像へ移る）消える。
#[derive(Clone, Default)]
pub struct Unshown {
    failed: Rc<Cell<Option<Failure>>>,
    /// 最後に描けた画像（`ui-smoke` で、実際に描いた画像を確かめる）。
    #[cfg(feature = "ui-smoke")]
    pub drawn: Rc<Cell<Option<ImageId>>>,
}

/// 描けなかった画像とその寸法（画素）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure {
    pub image: ImageId,
    pub size: [u32; 2],
}

impl Unshown {
    /// 前のフレームから記録されている失敗。
    pub fn get(&self) -> Option<Failure> {
        self.failed.get()
    }
    /// 前のフレームの失敗を取り出し、このフレームの記録を始める。
    pub fn take(&self) -> Option<Failure> {
        self.failed.take()
    }
}

/// imageのframeを、要素の範囲いっぱいに描く（`img` の `ObjectFit::Fill` と同じ）。GPUIが
/// 描けなければ（`paint_image` のエラー）、unshownに記録する。`img` はエラーをログへ出すだけ。
/// imageがNoneなら何も描かない（縮めた画像を待っている間）。
///
/// 位置・大きさ・不透明度は返すDivに付ける。描画の要素（`canvas`）はDivの中で範囲いっぱいに
/// 置く。GPUI 0.3.0では、要素の不透明度を掛けるのはDivと `img` だけで、`canvas` に直接
/// `opacity` を付けても効かない。
pub fn picture(
    image: Option<Arc<RenderImage>>,
    frame: usize,
    grayscale: bool,
    unshown: Unshown,
) -> Div {
    div().child(
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let Some(image) = image else {
                    return;
                };
                let size = image.size(frame);
                let id = image.id;
                match window.paint_image(
                    bounds,
                    bounds,
                    Corners::default(),
                    image,
                    frame,
                    grayscale,
                ) {
                    Ok(()) => {
                        #[cfg(feature = "ui-smoke")]
                        unshown.drawn.set(Some(id));
                    }
                    Err(_) => unshown.failed.set(Some(Failure {
                        image: id,
                        size: [u32::from(size.width), u32::from(size.height)],
                    })),
                }
            },
        )
        .size_full(),
    )
}
