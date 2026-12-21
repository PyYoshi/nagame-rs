//! Nagameの起動とViewer状態、入力、非同期結果の反映、描画。
//! UI補助モジュールも同じViewerへ実装を追加する。設計はdocs/architecture.mdを参照。

mod animation;
mod bindings;
mod compare;
mod compare_ui;
mod diff;
mod failure;
mod gpu_limit;
mod helpers;
mod i18n;
mod memory;
mod menu_ui;
mod model;
mod pdf;
mod pipeline;
mod resample;
mod scrollbar;
mod settings;
mod settings_ui;
mod still;
mod tiles;
#[cfg(feature = "ui-smoke")]
mod ui_smoke;
mod viewer_io;
mod window_frame;
mod window_state;

use gpui::{prelude::*, *};
use i18n::tr;
use model::{Album, Viewport};
use settings::{BoundaryAction, Settings};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// ステータスバーの高さ（論理ピクセル）。
const FOOTER: f32 = 30.;

/// メニュー・キー・ボタンから実行する操作。
#[derive(Clone, Copy, Debug, PartialEq)]
enum Command {
    Open,
    Menu(menu_ui::Menu),
    OpenFolder,
    SaveAs,
    CopyImage,
    CopyPath,
    Reveal,
    Info,
    ReadingDirection,
    Sort(settings::SortOrder),
    ReverseSort,
    Previous,
    Next,
    First,
    Last,
    ZoomIn,
    ZoomOut,
    Fit,
    Actual,
    Rotate,
    Fullscreen,
    Slide,
    Reload,
    Wrap,
    BoundaryFolder,
    Dismiss,
    PreviousFolder,
    NextFolder,
    PreviousSibling,
    NextSibling,
    Parent,
    Settings,
    SaveSettings,
    CancelSettings,
    ResetSettings,
    Manga,
    SkipPrevious,
    SkipNext,
    /// 比較モードに入る（比較中なら出る）。
    Compare,
    CompareLayout(compare::Layout),
    /// 比較中の基準と現在を入れ替える。
    CompareSwap,
    /// 切り替え表示で、組のn番目（基準・現在・差分画像の順）を表示する（比較バー）。
    CompareShow(usize),
    /// 表示方法ごとの調整値を、スライダーの割合（0〜1）の位置にする（比較バー）。
    CompareSlide(f32),
}

/// UI状態の所有者。ワーカーの結果はtick等で世代を照合してから反映する。
struct Viewer {
    focus: FocusHandle,
    album: Album,
    view: Viewport,
    /// 静止画、またはアニメーションの先頭フレーム。保存・コピーの元解像度画像。
    image: Option<Arc<RenderImage>>,
    /// アニメーションの再生状態。静止画ではNone。
    player: Option<animation::Player>,
    /// 表示上の寸法（回転と見開きの合成を反映）。
    dimensions: [f32; 2],
    /// GPUからの解放を待つ画像。2フレーム後に、まだ描画に使う画像を除いて解放する。
    retired: Vec<Arc<RenderImage>>,
    resampling: resample::State,
    /// 元の画像がGPUのテクスチャに載らず、縮めた画像より細かく表示するときの小片（静止画・見開き・
    /// PDFのページ。GIFは縮めた画像だけ）。
    tiles: tiles::Tiles,
    /// GPUが載せられるテクスチャの1辺（`gpu_limit`）。読めなければ `gpu_limit::UNKNOWN`。
    texture_side: u32,
    /// GPUの申告値（読めたとき）。`texture_side` は `ui-smoke` で差し替えることがある。
    gpu_texture_side: Option<u32>,
    /// GPUIが描けなかった画像。`render` がフレームの初めに前のフレームの記録を取り出して
    /// `unshown_shown` にし、ステータスバーに出す。`tick` は記録が変わったら描き直させる。
    unshown: gpu_limit::Unshown,
    unshown_shown: Option<gpu_limit::Failure>,
    ledger: Arc<memory::Ledger>,
    /// 現在のメモリー予算。budget_atは最後に求めた時刻で、1秒ごとに求め直す。
    budget: memory::Budget,
    budget_at: Instant,
    /// 保持中の画像が変わり、台帳の更新が必要。
    live_dirty: bool,
    /// 対応済みのメモリー逼迫の通知数。
    pressure_seen: u64,
    /// 0: 通常、1: キャッシュと先読みを削減、2: 補間結果と保持中のアニメーションも削減。
    /// 新しい通知のたびに1段上げ（最大2）、逼迫が収まったら0に戻す。
    pressure_level: u8,
    /// 解放した小さなバッファをOSへ返す予定時刻。
    release_at: Option<Instant>,
    /// 次の台帳更新で、表示中以外のキャッシュをすべて捨てる。
    trim_aggressive: bool,
    /// 利用者の追加回転（時計回りに90°単位）。
    turns: u8,
    /// 読み込みの世代。古い世代の結果は反映しない。
    generation: u64,
    loading: bool,
    error: Option<String>,
    requests: pipeline::Loader,
    responses: mpsc::Receiver<pipeline::Response>,
    ticker: Option<Task<()>>,
    slide: bool,
    next_slide: Instant,
    last_scroll: Instant,
    drag: Option<(Point<Pixels>, [f32; 2])>,
    /// 次の読み込みでキャッシュを使わない。
    force_reload: bool,
    /// 一覧の端で確認ダイアログを出している向き（-1: 先頭、1: 末尾）。
    boundary: Option<isize>,
    active_menu: Option<menu_ui::Menu>,
    menu_anchor: [f32; 2],
    menu_selected: usize,
    info_visible: bool,
    info_text: Option<String>,
    notice: Option<String>,
    /// 表示中のページ数（見開きなら2）。
    pages: usize,
    /// 表示中の画像がPDFのページなら、その情報。
    pdf: Option<pipeline::PdfPage>,
    /// 表示中の画像ファイルの形式と元の寸法（補助プロセスが調べた値。情報画面に出す）。
    source: Option<pipeline::Source>,
    /// 補助プロセス（静止画・PDF）のクライアント。読み込みのワーカー・比較の読み込み・情報画面・
    /// 表示解像度の描き直し・保存・一覧の解決と共有する。
    helpers: Arc<helpers::Helpers>,
    settings: Settings,
    /// 設定画面で編集中の値。保存するまでsettingsへ反映しない。
    settings_draft: Option<Settings>,
    settings_tab: settings_ui::Tab,
    settings_selected: usize,
    settings_selector: Option<settings_ui::Selector>,
    settings_scroll: ScrollHandle,
    settings_scroll_drag: Option<f32>,
    capture_binding: Option<bindings::Shortcut>,
    settings_error: Option<String>,
    window_state: window_state::WindowState,
    /// クライアント側装飾のタイトル部分を押している間。動かしたらウィンドウの移動を始める。
    title_drag: bool,
    /// 比較モードの状態。Someの間は通常側の画像を持たない。
    compare: Option<compare::Session>,
    /// 比較の組の検出・読み込みの世代。背景の処理も参照し、変わったら中止して結果を捨てる。
    compare_generation: Arc<AtomicU64>,
    /// 読み込んでいる比較の組の世代（`start_compare`）。比較の世代が進んだら待っていない。
    pending_compare: Option<u64>,
    /// 最後に使った比較の表示方法。次に比較へ入るときに使う。
    compare_layout: compare::Layout,
    /// 比較を出た後、通常側の画像をまだ読み直していない。
    compare_left: bool,
    /// 最後の左ボタンの押下が画像領域だった。pressed_viewport_beforeは、今の押下の前の押下。
    /// 画像領域のダブルクリックで全画面にするのは、1回目も画像領域だったときだけ。
    pressed_viewport: bool,
    pressed_viewport_before: bool,
    /// 実ウィンドウのテストが押す部品の、直前のフレームでの位置（`probe`）。
    #[cfg(feature = "ui-smoke")]
    probes: std::rc::Rc<std::cell::RefCell<std::collections::HashMap<String, Bounds<Pixels>>>>,
    /// `render` が呼ばれた回数。テストが、要求した再描画が実際に行われたことを確かめる。
    #[cfg(feature = "ui-smoke")]
    frames: u64,
    /// 最後に `render` が呼ばれた時刻。待ちの時間切れのときに、描画が止まっていたかを出す。
    #[cfg(feature = "ui-smoke")]
    last_frame: Instant,
}

impl Viewer {
    fn new(
        paths: Vec<PathBuf>,
        window_state: window_state::WindowState,
        adapters: &[gpu_limit::Adapter],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (settings, settings_error) =
            match Settings::path().and_then(|path| Settings::read(&path)) {
                Ok(settings) => (settings, None),
                Err(error) => (Settings::default(), Some(error)),
            };
        i18n::activate(settings.language);
        memory::set_limit_mib(settings.memory_limit_mib);
        memory::start_monitor();
        // 補助プロセスを、最初の画像を待たずに起動しておく（libheifの読み込みを隠す）。
        let helpers = Arc::new(helpers::Helpers::new());
        helpers.start();
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let ledger = Arc::new(memory::Ledger::default());
        let (requests, responses) = pipeline::worker(ledger.clone(), helpers.clone());
        let mut viewer = Self {
            focus,
            album: Album::default(),
            view: Viewport {
                fit: settings.fit_on_open,
                fit_upscale: settings.fit_upscale,
                ..Viewport::default()
            },
            image: None,
            player: None,
            dimensions: [1., 1.],
            retired: vec![],
            resampling: resample::State::default(),
            tiles: tiles::Tiles::default(),
            texture_side: gpu_limit::UNKNOWN,
            gpu_texture_side: None,
            unshown: gpu_limit::Unshown::default(),
            unshown_shown: None,
            budget: memory::current(ledger.held()),
            ledger,
            budget_at: Instant::now(),
            live_dirty: false,
            pressure_seen: memory::pressure_events(),
            pressure_level: 0,
            release_at: None,
            trim_aggressive: false,
            turns: 0,
            generation: 0,
            loading: false,
            error: None,
            requests,
            responses,
            ticker: None,
            slide: false,
            next_slide: Instant::now(),
            last_scroll: Instant::now(),
            drag: None,
            force_reload: false,
            boundary: None,
            active_menu: None,
            menu_anchor: menu_ui::Menu::File.anchor(),
            menu_selected: 0,
            info_visible: false,
            info_text: None,
            notice: None,
            pages: 1,
            pdf: None,
            source: None,
            helpers,
            settings,
            settings_draft: None,
            settings_tab: settings_ui::Tab::Navigation,
            settings_selected: 0,
            settings_selector: None,
            settings_scroll: ScrollHandle::new(),
            settings_scroll_drag: None,
            capture_binding: None,
            settings_error,
            window_state,
            title_drag: false,
            compare: None,
            compare_generation: Arc::default(),
            pending_compare: None,
            compare_layout: compare::Layout::default(),
            compare_left: false,
            pressed_viewport: false,
            pressed_viewport_before: false,
            #[cfg(feature = "ui-smoke")]
            probes: Default::default(),
            #[cfg(feature = "ui-smoke")]
            frames: 0,
            #[cfg(feature = "ui-smoke")]
            last_frame: Instant::now(),
        };
        cx.observe_window_bounds(window, |this, window, cx| {
            this.window_state.record(
                window.bounds(),
                window.is_maximized(),
                window.is_fullscreen(),
                cx.compositor_name() != "Wayland",
            );
        })
        .detach();
        cx.on_release(|this, _| this.save_window_state()).detach();
        cx.on_app_quit(|this, _| {
            this.save_window_state();
            std::future::ready(())
        })
        .detach();
        viewer.read_texture_side(adapters, window);
        let executor = cx.background_executor().clone();
        viewer.ticker = Some(cx.spawn(async move |entity, cx| {
            loop {
                executor.timer(Duration::from_millis(8)).await;
                if entity.update(cx, |this, cx| this.tick(cx)).is_err() {
                    break;
                }
            }
        }));
        viewer.open_paths(&paths, cx);
        viewer
    }

    /// GPUIが選んだGPUのテクスチャの上限を、起動時に列挙したアダプターから名前で探す。`ui-smoke`
    /// では `NAGAME_UI_TEXTURE_LIMIT` で決められる（小さい上限の環境を再現する。読んだ値は
    /// `gpu_texture_side` に残す）。
    fn read_texture_side(&mut self, adapters: &[gpu_limit::Adapter], window: &Window) {
        self.gpu_texture_side = window
            .gpu_specs()
            .and_then(|specs| gpu_limit::texture_side(adapters, &specs));
        if std::env::var_os("NAGAME_PROFILE").is_some() {
            match self.gpu_texture_side {
                Some(side) => eprintln!("gpu texture side: {side}"),
                None => eprintln!("gpu texture side: unknown"),
            }
        }
        self.texture_side = self.gpu_texture_side.unwrap_or(gpu_limit::UNKNOWN);
        #[cfg(feature = "ui-smoke")]
        if let Some(side) = std::env::var("NAGAME_UI_TEXTURE_LIMIT")
            .ok()
            .and_then(|value| value.parse().ok())
        {
            self.texture_side = side;
        }
    }

    fn save_window_state(&self) {
        let result = window_state::WindowState::path().and_then(|path| {
            self.window_state
                .save(&path)
                .map_err(|error| error.to_string())
        });
        if let Err(error) = result {
            eprintln!("{}", tr!("window-state-save-error", error = error));
        }
    }

    /// 画像領域の寸法。比較中は比較バーの分だけ低い。
    fn area(&self, window: &Window) -> [f32; 2] {
        let size = window.viewport_size();
        let bar = if self.compare.is_some() {
            compare_ui::BAR_HEIGHT
        } else {
            0.
        };
        [
            f32::from(size.width).max(1.),
            (f32::from(size.height) - menu_ui::HEIGHT - FOOTER - bar).max(1.),
        ]
    }

    /// 表示中の画像・アニメーション・補間結果を、GPUからの解放待ちへ移す。
    fn clear_image(&mut self) {
        let held = self.live_images().map(|(_, bytes)| bytes).sum::<u64>();
        self.resampling.clear(&mut self.retired);
        self.tiles.clear(&mut self.retired);
        if let Some(player) = self.player.take() {
            player.retire(&mut self.retired);
        }
        if let Some(image) = self.image.take() {
            self.retired.push(image);
        }
        self.pdf = None;
        self.source = None;
        self.live_dirty = true;
        self.release_later(held);
    }

    /// heldバイトの画像を手放した。32 MiB以上なら、解放したヒープをOSへ返す予定を入れる。
    /// 退役した画像は2フレーム後に解放されるので、その後で返す。
    fn release_later(&mut self, held: u64) {
        if held >= 32 * memory::MIB {
            self.release_at = Some(Instant::now() + Duration::from_millis(500));
        }
    }

    /// 倍率・パンの操作対象（比較中は組で共有する表示）と、その画像の寸法・描く領域。
    fn active_view(&mut self, window: &Window) -> (&mut Viewport, [f32; 2], [f32; 2]) {
        let area = self.area(window);
        match &mut self.compare {
            Some(session) => {
                let (frame, pane) = (session.frame(), session.pane(area));
                (&mut session.view, frame, pane)
            }
            None => (&mut self.view, self.dimensions, area),
        }
    }

    /// 表示のために保持している画像と容量。チャンクは先頭画像と重複し得る。
    fn live_images(&self) -> impl Iterator<Item = (ImageId, u64)> + '_ {
        self.image
            .iter()
            .map(|image| (image.id, memory::image_bytes(image)))
            .chain(
                self.player
                    .iter()
                    .flat_map(|player| player.chunks())
                    .map(|chunk| (chunk.image.id, chunk.bytes)),
            )
            .chain(
                self.resampling
                    .ready_images()
                    .chain(self.tiles.ready_images())
                    .map(|image| (image.id, memory::image_bytes(image))),
            )
            .chain(self.compare.iter().flat_map(compare::Session::images))
    }

    /// 台帳を更新し、キャッシュに予算の再計算を求める。
    fn publish_live(&mut self) {
        self.live_dirty = false;
        let images: Vec<_> = self.live_images().collect();
        self.ledger.replace(memory::Holder::Viewer, images);
        // 画像以外の保持量: 比較モードの不一致度と、補助プロセス（静止画・PDF）との転送バッファー。
        self.ledger.set_other(
            self.compare
                .as_ref()
                .map_or(0, compare::Session::other_bytes)
                + self.helpers.transfer_bytes(),
        );
        // 画面に残る画像を台帳へ反映してから、キャッシュを削る（例えば逐次デコードへ
        // 移ったばかりのGIFは、先頭と現在のチャンクだけを持つ）。
        self.requests
            .trim(std::mem::take(&mut self.trim_aggressive));
        self.refresh_budget();
    }

    fn refresh_budget(&mut self) {
        self.budget = memory::current(self.ledger.held());
        self.budget_at = Instant::now();
        let base = memory::base();
        self.helpers.set_budget(&self.budget, &base);
    }

    /// メモリー逼迫の通知に段階的に応じ、逼迫が収まったら戻す。
    fn respond_to_pressure(&mut self, cx: &mut Context<Self>) {
        let events = memory::pressure_events();
        if events != self.pressure_seen {
            self.pressure_seen = events;
            self.pressure_level = (self.pressure_level + 1).min(2);
            self.trim_aggressive = true;
            self.refresh_budget();
            let limits = self.animation_limits();
            // 段階1ではデコードを抑える（先読みと、全フレーム保持の試み）。段階2では、
            // 全フレームを保持したGIFも逐次デコードへ移す。
            if let Some(player) = &mut self.player
                && (self.pressure_level >= 2 || player.decoding())
            {
                player.reduce(&self.helpers, limits, &mut self.retired);
                // 逐次デコードへ移るために始めた復号スレッドも、ワーカーが次のGIFを始めるときに止める。
                if let Some(stopper) = player.stopper() {
                    self.requests.playing(stopper);
                }
            }
            // GPUのテクスチャの上限に収めて縮めた画像は、描ける唯一の画像なので残す。小片は手放す
            // （段階2の間は作らない）。
            if self.pressure_level >= 2 && self.resampling.reduced.is_none() {
                self.resampling.disable(true, &mut self.retired);
            }
            if self.pressure_level >= 2 {
                self.tiles.clear(&mut self.retired);
            }
            if self.pressure_level >= 2
                && let Some(session) = &mut self.compare
            {
                session.reduce(&mut self.retired);
            }
            // 補助プロセス（静止画・PDF）は、転送バッファーを手放して停止し、内部のメモリーを返す
            // （次の要求で起動し直す。手放したバッファーのマッピングを持ち続けさせないため、段階1
            // でも止める）。
            self.helpers.trim();
            self.notice = Some(tr!("memory-reduced"));
            self.live_dirty = true;
            self.release_at = Some(Instant::now() + Duration::from_millis(500));
            if std::env::var_os("NAGAME_PROFILE").is_some() {
                eprintln!("memory pressure: level {}", self.pressure_level);
            }
            cx.notify();
        } else if self.pressure_level > 0 && !memory::under_pressure() {
            self.pressure_level = 0;
            if let Some(player) = &mut self.player {
                player.relax();
            }
            self.refresh_budget();
            cx.notify();
        }
    }

    fn animation_limits(&self) -> animation::Limits {
        animation::Limits {
            frame: self.budget.still,
            resident: self.budget.resident,
            ahead: self.budget.ahead,
        }
    }

    /// GPU画像の退役時に除外する、まだ描画に使う画像。
    fn live_ids(&self) -> std::collections::HashSet<ImageId> {
        self.live_images().map(|(id, _)| id).collect()
    }

    /// 起動引数・ドロップしたパスを開く。2〜3枚の画像なら比較に入る（`compare::opening`）。
    fn open_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if let Some((path, request)) = compare::opening(paths, &|path| path.is_file()) {
            self.open_with(path, request, cx);
        }
    }

    /// pathを開く。比較には入らない（読み直しや、ダイアログでフォルダを開く場合）。
    fn open(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.open_with(path, compare::Request::None, cx);
    }

    /// pathを開き、requestに従って比較に入る。
    fn open_with(&mut self, path: PathBuf, request: compare::Request, cx: &mut Context<Self>) {
        self.close_compare();
        let settings = self.settings.clone();
        // 設定が無効なら、組になる画像を探さない（ディレクトリーを走査しない）。
        let detect = request == compare::Request::Detect && settings.compare_on_open;
        let helpers = self.helpers.clone();
        self.resolve(
            move |superseded| {
                let folder = path.is_dir();
                let mut album = Album::open_selected(&path, &helpers, superseded)?;
                album.sort(&settings);
                if folder {
                    album.index = 0;
                }
                let pair = match request {
                    compare::Request::Explicit(pair) => Some(pair),
                    // 一覧のパスは正規化済みなので、相対パスで開いても隣のファイルを探せる。
                    _ if detect && !folder => album
                        .current_path()
                        .and_then(|path| compare::detect(path, &compare::files)),
                    _ => None,
                };
                Ok((album, pair))
            },
            cx,
        );
    }

    fn resolve_album(
        &mut self,
        work: impl FnOnce(&dyn Fn() -> bool) -> Result<Album, String> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        self.resolve(move |superseded| Ok((work(superseded)?, None)), cx);
    }

    /// 背景で一覧を作って表示する。組も返れば、続けて比較に入る（組を読む間は通常の表示で、
    /// 読めなければそのまま残る）。workには、別の操作に置き換えられたらtrueを返す判定を渡す
    /// （待つ必要のなくなった補助プロセスの仕事をやめるため）。
    fn resolve(
        &mut self,
        work: impl FnOnce(&dyn Fn() -> bool) -> Result<(Album, Option<compare::Pair>), String>
        + Send
        + 'static,
        cx: &mut Context<Self>,
    ) {
        // 通常の表示では、別の画像へ移るので待っている比較の組の検出・読み込みを中止する。
        // 比較中は設定の保存もここを通るので、F5・入れ替えの読み直しを取り消さない。
        if self.compare.is_none() {
            self.next_compare_generation();
        }
        self.generation += 1;
        let generation = self.generation;
        self.requests.cancel(generation);
        let superseded = self.requests.superseded(generation);
        self.boundary = None;
        self.loading = true;
        self.error = None;
        let task = cx
            .background_executor()
            .spawn(async move { work(&superseded) });
        cx.spawn(async move |viewer, cx| {
            let result = task.await;
            let _ = viewer.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                match result {
                    Ok((album, pair)) => {
                        this.album = album;
                        this.load(true, cx);
                        // 開けないPDFへ隣接移動した場合は、空の一覧とその理由を示す。
                        if let Some(failure) = &this.album.failure {
                            this.error = Some(failure.clone());
                        }
                        if let Some(pair) = pair {
                            this.start_compare(pair, cx);
                        }
                    }
                    Err(error) => {
                        this.loading = false;
                        // 比較を出てからの移動が失敗した場合は、元の画像を表示し直す。
                        if this.compare_left {
                            this.load(false, cx);
                        }
                        this.error = Some(error);
                        this.slide = false;
                        cx.notify();
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn load(&mut self, reset: bool, cx: &mut Context<Self>) {
        // 比較中は通常側の画像を読まない（設定の保存が、並べ替えの後にここを呼ぶ）。
        if self.compare.is_some() {
            self.loading = false;
            cx.notify();
            return;
        }
        // 別の画像を読むので、待っている比較の組の検出・読み込みを中止する。
        self.next_compare_generation();
        self.compare_left = false;
        let Some(entry) = self.album.current().cloned() else {
            self.clear_image();
            self.generation += 1;
            self.requests.cancel(self.generation);
            self.loading = false;
            self.error = None;
            cx.notify();
            return;
        };
        self.clear_image();
        self.pages = 1;
        if reset {
            self.turns = 0;
            if !self.settings.lock_zoom {
                self.view = self.initial_view();
            }
        }
        self.drag = None;
        self.boundary = None;
        self.generation += 1;
        self.loading = true;
        self.error = None;
        self.notice = None;
        if self
            .requests
            .send(pipeline::Request {
                generation: self.generation,
                entry,
                turns: self.turns,
                neighbours: if self.settings.prefetch {
                    self.album.neighbours(self.settings.manga)
                } else {
                    vec![]
                },
                reload: std::mem::take(&mut self.force_reload),
                second: self.album.second(self.settings.manga).cloned(),
                rtl: self.settings.right_to_left,
                landscape_single: self.settings.landscape_single,
            })
            .is_err()
        {
            self.loading = false;
            self.error = Some(tr!("loader-stopped"));
        }
        cx.notify();
    }

    /// 比較の世代を進める。進行中の検出・読み込みは中止され、結果は捨てられる。
    fn next_compare_generation(&mut self) -> u64 {
        self.compare_generation.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// 比較の組の読み込み（F5・入れ替えの読み直しを含む）を待っている。
    fn compare_pending(&self) -> bool {
        self.pending_compare == Some(self.compare_generation.load(Ordering::Relaxed))
    }

    /// 開いている画像と組になる画像を命名規則から探し、見つかれば比較に入る。見つからなければ、
    /// 比べる画像をダイアログで選ばせる。
    fn detect_compare(&mut self, cx: &mut Context<Self>) {
        if self.album.document {
            self.notice = Some(tr!("compare-pdf"));
            return;
        }
        // 読み込み中は始めず、読み込みの後でもう一度押すよう通知する。ステータスバーは読み込み中の
        // 表示を優先するので、通知は画像を表示した後に見える。
        if self.loading {
            self.notice = Some(tr!("compare-busy"));
            return;
        }
        let Some(path) = self.album.current_path().map(PathBuf::from) else {
            self.notice = Some(tr!("no-open-image"));
            return;
        };
        // 拡張子のない画像（一覧には中身を見分けて載る）は組にしないので、相方を選ばせない。
        if model::extensionless(&path) {
            self.notice = Some(tr!(
                "compare-extensionless",
                filename = compare::file_name(&path)
            ));
            return;
        }
        let compare_generation = self.next_compare_generation();
        let generation = self.generation;
        let baseline = path.clone();
        let task = cx
            .background_executor()
            .spawn(async move { compare::detect(&path, &compare::files) });
        cx.spawn(async move |viewer, cx| {
            let pair = task.await;
            let _ = viewer.update(cx, |this, cx| {
                if this.compare_generation.load(Ordering::Relaxed) != compare_generation
                    || this.generation != generation
                {
                    return;
                }
                match pair {
                    Some(pair) => this.start_compare(pair, cx),
                    None => this.prompt_partner(baseline, compare_generation, generation, cx),
                }
            });
        })
        .detach();
    }

    /// 比べる画像をダイアログで選ばせ、開いている画像（baseline）を基準、選んだ画像を現在として
    /// 比較に入る。選ぶ間に比較の世代か通常側の世代が進んだら（別の画像へ移った、比較を始めた）、
    /// 選んだ画像を使わない。
    fn prompt_partner(
        &mut self,
        baseline: PathBuf,
        compare_generation: u64,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        // ダイアログの題は固定なので、何を選ぶかをステータスバーで示す。
        self.notice = Some(tr!("compare-choose-current"));
        let selection = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr!("compare-choose").into()),
        });
        cx.spawn(async move |viewer, cx| {
            let result = selection.await;
            let _ = viewer.update(cx, |this, cx| {
                if this.compare_generation.load(Ordering::Relaxed) != compare_generation
                    || this.generation != generation
                {
                    return;
                }
                this.notice = None;
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(current) = paths.into_iter().next() {
                            let pair = compare::Pair {
                                baseline,
                                current,
                                diff: None,
                            };
                            this.start_compare(pair, cx);
                        }
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(error)) => this.error = Some(error.to_string()),
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 組を背景で読み、準備ができてから比較の表示へ切り替える。失敗した場合は通知だけを
    /// 出し、今の表示を残す。比較中に呼ぶと、同じ表示方法・倍率のまま組を差し替える。
    fn start_compare(&mut self, pair: compare::Pair, cx: &mut Context<Self>) {
        let compare_generation = self.next_compare_generation();
        let generation = self.generation;
        let active = self.compare_generation.clone();
        let budget = self.budget;
        let helpers = self.helpers.clone();
        self.pending_compare = Some(compare_generation);
        self.notice = Some(tr!("compare-loading"));
        let task = cx.background_executor().spawn(async move {
            let loaded = compare::load(&pair, budget, &helpers.still, || {
                active.load(Ordering::Relaxed) != compare_generation
            });
            (pair, loaded)
        });
        cx.spawn(async move |viewer, cx| {
            let (pair, loaded) = task.await;
            let _ = viewer.update(cx, |this, cx| {
                // 待つ間に別の比較を始めた・比較を出た・通常側で別の画像へ移った場合は捨てる。
                // 比較中は設定の保存でも通常側の世代が進むので、比較の世代だけを見る。
                if this.compare_generation.load(Ordering::Relaxed) != compare_generation
                    || (this.compare.is_none() && this.generation != generation)
                {
                    return;
                }
                this.pending_compare = None;
                match loaded {
                    Ok(loaded) => this.show_compare(pair, loaded),
                    Err(error) => this.notice = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 読み込んだ組を表示する。比較に入るときは、ここで通常側の画像と要求を手放す。
    fn show_compare(&mut self, pair: compare::Pair, loaded: compare::Loaded) {
        let view = Viewport {
            fit: self.settings.fit_on_open,
            fit_upscale: self.settings.fit_upscale,
            ..Viewport::default()
        };
        let mut session = compare::Session::new(pair, loaded, self.compare_layout, view);
        if let Some(previous) = self.compare.take() {
            session.inherit(&previous);
            self.retire_compare(previous);
        } else {
            self.slide = false;
            self.boundary = None;
            self.drag = None;
            self.info_visible = false;
            self.clear_image();
            self.generation += 1;
            self.requests.cancel(self.generation);
            self.loading = false;
        }
        // 通常側のエラーはステータスバーで比較の表示より優先されるので、残さない。
        self.error = None;
        self.notice = None;
        self.compare = Some(session);
        self.live_dirty = true;
    }

    /// 比較中の組を読み直す（VRTを再実行した後の確認）。
    fn reload_compare(&mut self, cx: &mut Context<Self>) {
        if let Some(pair) = self.compare.as_ref().map(|session| session.pair.clone()) {
            // 組の画像で記録した異常終了・時間切れを消す（通常の再読み込みと同じ）。
            for path in [
                Some(&pair.baseline),
                Some(&pair.current),
                pair.diff.as_ref(),
            ]
            .into_iter()
            .flatten()
            {
                self.helpers.forget(path);
            }
            self.start_compare(pair, cx);
        }
    }

    /// 比較を終える。通常側の画像は読み直さない（呼び出し側が次の画像を読む）。
    fn close_compare(&mut self) {
        self.next_compare_generation();
        let Some(session) = self.compare.take() else {
            return;
        };
        self.retire_compare(session);
        self.compare_left = true;
    }

    /// 比較のセッション（比較を出る・読み直した前の組）を手放す。
    fn retire_compare(&mut self, session: compare::Session) {
        let held = session.images().map(|(_, bytes)| bytes).sum::<u64>() + session.other_bytes();
        session.retire(&mut self.retired);
        self.live_dirty = true;
        self.release_later(held);
    }

    /// 比較を終えて、元の画像の通常表示へ戻る。
    fn leave_compare(&mut self, cx: &mut Context<Self>) {
        self.close_compare();
        self.load(false, cx);
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        // GPUIが描けなかった画像の記録が、ステータスバーに出しているものと変わったら（描けなく
        // なった・描かなくなった）描き直す。描き続けて失敗する間は同じ記録が続くので、描き直さない。
        if self.unshown.get() != self.unshown_shown {
            cx.notify();
        }
        if self.resampling.tick(&mut self.retired) {
            self.live_dirty = true;
            cx.notify();
        }
        let held = self.tiles.bytes();
        if self.tiles.tick(&mut self.retired) {
            // 上限を超えて退役させた小片の分も、解放したヒープをOSへ返す。
            self.release_later(held.saturating_sub(self.tiles.bytes()));
            self.live_dirty = true;
            cx.notify();
        }
        if let Some(session) = &mut self.compare
            && session.tick(&mut self.retired)
        {
            self.live_dirty = true;
            cx.notify();
        }
        self.request_diff_map(cx);
        while let Ok(response) = self.responses.try_recv() {
            if response.generation != self.generation {
                continue;
            }
            self.loading = false;
            match response.result {
                Ok(decoded) => {
                    self.dimensions = decoded.dimensions;
                    self.pages = decoded.pages;
                    self.clear_image();
                    self.image = Some(decoded.image.clone());
                    self.pdf = decoded.pdf.clone();
                    self.source = decoded.source.clone();
                    self.view.fit_upscale = self.fit_upscale();
                    let now = Instant::now();
                    self.player = decoded.animation.as_ref().map(|a| match &a.motion {
                        pipeline::Motion::Clip(clip) => {
                            animation::Player::from_clip(clip.clone(), a.path.clone(), a.turns, now)
                        }
                        pipeline::Motion::Stream(stream) => animation::Player::from_stream(
                            stream.clone(),
                            a.path.clone(),
                            a.turns,
                            now,
                        ),
                    });
                    if std::env::var_os("NAGAME_PROFILE").is_some() {
                        eprintln!(
                            "load {} ms cached={} animation={}",
                            response.elapsed.as_millis(),
                            response.cached,
                            self.player.is_some()
                        );
                    }
                    self.next_slide = Instant::now()
                        + Duration::from_secs(u64::from(self.settings.slideshow_seconds));
                }
                Err(error) => {
                    self.error = Some(error);
                    self.slide = false;
                }
            }
            cx.notify();
        }
        if let Some(player) = &mut self.player {
            let complete = player.clip().is_some();
            if player.tick(Instant::now(), &mut self.retired) {
                cx.notify();
            }
            if let Some(error) = player.take_error() {
                self.error = Some(error);
                cx.notify();
            }
            // 全フレームの保持が完了したら（デコードスレッドは先にキャッシュへ登録済み）、
            // 台帳を更新してキャッシュに数え直しを求める。
            if player.take_chunks_changed() || complete != player.clip().is_some() {
                self.live_dirty = true;
            }
        }
        self.respond_to_pressure(cx);
        if self.live_dirty {
            self.publish_live();
            if std::env::var_os("NAGAME_PROFILE").is_some() {
                eprintln!(
                    "memory: held {} MiB, budget {} MiB, still helper {} MiB, animation helper {} MiB, pdf helper {} MiB, animation {}",
                    self.ledger.held() / memory::MIB,
                    self.budget.total / memory::MIB,
                    self.helpers.still.helper_rss() / memory::MIB,
                    self.helpers.animation.helper_rss() / memory::MIB,
                    self.helpers.pdf.helper_rss() / memory::MIB,
                    match &self.player {
                        Some(p) if p.streaming() => "streaming",
                        Some(p) if p.clip().is_some() => "resident",
                        Some(_) => "decoding",
                        None => "none",
                    }
                );
            }
        } else if self.budget_at.elapsed() >= Duration::from_secs(1) {
            self.refresh_budget();
        }
        if self.release_at.is_some_and(|at| Instant::now() >= at) {
            self.release_at = None;
            cx.background_executor()
                .spawn(async { nagame_helper::release_free_memory() })
                .detach();
        }
        if self.slide
            && !self.loading
            && self.album.entries.len() > 1
            && Instant::now() >= self.next_slide
        {
            if self.album.index + self.pages >= self.album.entries.len() {
                self.at_boundary(1, cx);
            } else {
                self.album.step(self.pages as isize);
                self.load(true, cx);
            }
        }
    }

    fn prompt(&mut self, cx: &mut Context<Self>) {
        let selection = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(tr!("open-image").into()),
        });
        cx.spawn(async move |entity, cx| {
            let result = selection.await;
            let _ = entity.update(cx, |this, cx| match result {
                Ok(Ok(Some(paths))) => {
                    if let Some(path) = paths.into_iter().next() {
                        this.open_with(path, compare::Request::Detect, cx);
                    }
                }
                Ok(Ok(None)) => {}
                Ok(Err(error)) => {
                    this.error = Some(error.to_string());
                    cx.notify();
                }
                Err(error) => {
                    this.error = Some(error.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn command(&mut self, command: Command, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        if !matches!(command, Command::Menu(_)) {
            self.active_menu = None;
        }
        if self.compare_command(command, cx) {
            cx.notify();
            return;
        }
        match command {
            Command::Menu(menu) => {
                self.active_menu = if self.active_menu == Some(menu) {
                    None
                } else {
                    Some(menu)
                };
                self.menu_selected = 0;
                self.menu_anchor = menu.anchor();
            }
            Command::OpenFolder => self.prompt_folder(cx),
            Command::SaveAs => self.save_as(cx),
            Command::CopyImage => self.copy_image(cx),
            Command::CopyPath => {
                if let Some(path) = self.album.current_path() {
                    cx.write_to_clipboard(ClipboardItem::new_string(path.display().to_string()));
                    self.notice = Some(tr!("path-copied"));
                }
            }
            Command::Reveal => {
                if let Some(location) = self.album.location() {
                    cx.open_with_system(location);
                }
            }
            Command::Info => self.show_information(cx),
            Command::ReadingDirection => {
                let mut settings = self.settings.clone();
                settings.right_to_left = !settings.right_to_left;
                self.settings_draft = Some(settings);
                self.apply_settings(cx);
            }
            Command::Sort(sort) => {
                let mut settings = self.settings.clone();
                settings.sort = sort;
                self.settings_draft = Some(settings);
                self.apply_settings(cx);
            }
            Command::ReverseSort => {
                let mut settings = self.settings.clone();
                settings.reverse = !settings.reverse;
                self.settings_draft = Some(settings);
                self.apply_settings(cx);
            }
            Command::Settings => {
                self.settings_selector = None;
                self.settings_scroll_drag = None;
                self.slide = false;
                self.settings_draft = Some(self.settings.clone());
                self.capture_binding = None;
            }
            Command::SaveSettings => {
                self.settings_selector = None;
                self.capture_binding = None;
                self.apply_settings(cx);
            }
            Command::CancelSettings => {
                self.settings_selector = None;
                self.settings_scroll_drag = None;
                self.settings_draft = None;
                self.capture_binding = None;
                self.settings_error = None;
            }
            Command::ResetSettings => {
                self.settings_selector = None;
                self.capture_binding = None;
                self.settings_draft = Some(Settings::default());
                self.settings_error = None;
            }
            Command::Manga => {
                let mut settings = self.settings.clone();
                settings.manga = !settings.manga;
                self.settings_draft = Some(settings);
                self.apply_settings(cx);
            }
            Command::SkipPrevious | Command::SkipNext => {
                let delta = if matches!(command, Command::SkipPrevious) {
                    -(self.settings.skip_count as isize)
                } else {
                    self.settings.skip_count as isize
                };
                if !self.album.entries.is_empty() {
                    self.album.index = (self.album.index as isize + delta)
                        .clamp(0, self.album.entries.len() as isize - 1)
                        as usize;
                    self.load(true, cx);
                }
            }
            Command::Open => self.prompt(cx),
            Command::PreviousFolder
            | Command::NextFolder
            | Command::PreviousSibling
            | Command::NextSibling
            | Command::Parent => {
                let album = self.album.clone();
                let settings = self.settings.clone();
                let helpers = self.helpers.clone();
                self.resolve_album(
                    move |superseded| {
                        let previous =
                            matches!(command, Command::PreviousFolder | Command::PreviousSibling);
                        let mut target = match command {
                            Command::Parent => album.parent(&helpers, superseded),
                            _ => album.folder(
                                if previous { -1 } else { 1 },
                                matches!(command, Command::PreviousSibling | Command::NextSibling),
                                &helpers,
                                superseded,
                            ),
                        }?;
                        target.sort(&settings);
                        target.index = if (matches!(command, Command::Parent)
                            && !settings.parent_folder_first)
                            || (previous && !settings.previous_folder_first)
                        {
                            target.entries.len().saturating_sub(1)
                        } else {
                            0
                        };
                        Ok(target)
                    },
                    cx,
                );
            }

            Command::Dismiss => {
                self.boundary = None;
            }
            Command::BoundaryFolder => {
                if let Some(direction) = self.boundary.take() {
                    self.continue_to_folder(direction, cx);
                }
            }
            Command::Wrap => {
                if let Some(direction) = self.boundary.take() {
                    self.album.index = if direction > 0 {
                        0
                    } else {
                        self.album.entries.len().saturating_sub(1)
                    };
                    self.load(true, cx);
                }
            }
            Command::Previous | Command::Next => {
                let direction = if matches!(command, Command::Next) {
                    1
                } else {
                    -1
                };
                if !self.album.entries.is_empty()
                    && ((direction > 0
                        && self.album.index + self.pages >= self.album.entries.len())
                        || (direction < 0 && self.album.index == 0))
                {
                    self.at_boundary(direction, cx);
                } else {
                    if direction < 0 && self.settings.manga {
                        let mut album = self.album.clone();
                        let landscape_single = self.settings.landscape_single;
                        let helpers = self.helpers.clone();
                        self.resolve_album(
                            move |superseded| {
                                // 見開きでは2ページ戻る。横長のページは単独で表示するので、
                                // 戻る先の2ページに横長があれば1ページだけ戻る。別の操作に
                                // 置き換えられたら、調べるのをやめる。
                                let mut step = 2.min(album.index);
                                if landscape_single {
                                    for offset in 1..=step {
                                        let [w, h] = album.entries[album.index - offset]
                                            .proportions(
                                                &helpers.still,
                                                still::Class::Open,
                                                superseded,
                                            )?;
                                        if w > h {
                                            step = 1;
                                            break;
                                        }
                                    }
                                }
                                album.index = album.index.saturating_sub(step);
                                Ok(album)
                            },
                            cx,
                        );
                    } else {
                        self.album.step(direction * self.pages as isize);
                        self.load(true, cx);
                    }
                }
            }
            Command::First | Command::Last => {
                self.album.index = if matches!(command, Command::First) {
                    0
                } else {
                    self.album.entries.len().saturating_sub(1)
                };
                self.load(true, cx);
            }
            Command::ZoomIn | Command::ZoomOut => {
                let factor = if matches!(command, Command::ZoomIn) {
                    1.25
                } else {
                    0.8
                };
                let (view, dimensions, area) = self.active_view(window);
                view.zoom_by(factor, dimensions, area);
            }
            Command::Fit => {
                let fit_upscale = self.fit_upscale();
                *self.active_view(window).0 = Viewport {
                    fit: true,
                    fit_upscale,
                    ..Viewport::default()
                }
            }
            Command::Actual => {
                let fit_upscale = self.fit_upscale();
                *self.active_view(window).0 = Viewport {
                    fit: false,
                    zoom: 1.,
                    fit_upscale,
                    pan: [0.; 2],
                }
            }
            Command::Rotate => {
                self.turns = (self.turns + 1) % 4;
                self.view = self.initial_view();
                self.load(false, cx);
            }
            Command::Fullscreen => window.toggle_fullscreen(),
            Command::Slide => {
                self.slide = !self.slide && !self.album.entries.is_empty();
                self.next_slide = Instant::now()
                    + Duration::from_secs(u64::from(self.settings.slideshow_seconds));
            }
            Command::Reload => {
                self.force_reload = true;
                if self.album.document {
                    // PDFは文書を開き直し、表示中のページを保つ。異常終了・時間切れの記録も消す。
                    self.helpers.forget(&self.album.directory);
                    let (path, index) = (self.album.directory.clone(), self.album.index);
                    let helpers = self.helpers.clone();
                    self.resolve_album(
                        move |superseded| {
                            let mut album = Album::open(&path, &helpers, superseded)?;
                            album.index = index.min(album.entries.len().saturating_sub(1));
                            Ok(album)
                        },
                        cx,
                    );
                } else if let Some(path) =
                    self.album.current_path().map(PathBuf::from).or_else(|| {
                        (!self.album.directory.as_os_str().is_empty())
                            .then(|| self.album.directory.clone())
                    })
                {
                    // 表示しようとする画像（見開きでは読み込みの要求と同じ規則の2ページ。2ページ目
                    // だけが失敗して1ページも表示できていなくても）で記録した異常終了・時間切れを消す。
                    for entry in self
                        .album
                        .current()
                        .into_iter()
                        .chain(self.album.second(self.settings.manga))
                    {
                        self.helpers.forget(&entry.path);
                    }
                    self.open(path, cx);
                }
            }
            Command::Compare => self.detect_compare(cx),
            Command::CompareLayout(layout) => self.compare_layout = layout,
            // 比較中だけ働く（`compare_command`）。
            Command::CompareSwap | Command::CompareShow(_) | Command::CompareSlide(_) => {}
        }
        cx.notify();
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let mods = &event.keystroke.modifiers;
        if self.settings_draft.is_some() {
            self.settings_key(event, window, cx);
            return;
        }
        if self.active_menu.is_some() {
            self.menu_key(key, window, cx);
            return;
        }
        if self.info_visible {
            if matches!(key, "escape" | "enter") {
                self.info_visible = false;
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }
        if self.compare_key(event, window, cx) {
            return;
        }
        if let Some(action) = self
            .settings
            .shortcuts
            .get(&event.keystroke.unparse(crate::bindings::KEY_OS))
            .copied()
        {
            self.command(self.shortcut_command(action), window, cx);
            cx.stop_propagation();
            return;
        }
        if !(mods.control || mods.platform || mods.alt)
            && (matches!(key, "pageup" | "pagedown" | "home" | "end")
                || (mods.shift && matches!(key, "left" | "right" | "up" | "down")))
        {
            let area = self.active_view(window).2;
            let axis = if matches!(key, "left" | "right")
                || (mods.shift && matches!(key, "pageup" | "pagedown" | "home" | "end"))
            {
                0
            } else {
                1
            };
            let offset = match key {
                "home" => f32::MAX,
                "end" => f32::MIN,
                "pageup" => area[axis] * 0.5,
                "pagedown" => -area[axis] * 0.5,
                "left" | "up" => 32.,
                _ => -32.,
            };
            let (view, dimensions, area) = self.active_view(window);
            view.pan[axis] += offset;
            view.clamp(dimensions, area);
            cx.notify();
            cx.stop_propagation();
            return;
        }
        let command = match key {
            "f10" => Some(Command::Menu(menu_ui::Menu::File)),
            "escape" => {
                self.slide = false;
                self.boundary = None;
                // 待っている比較の組の読み込みを取り消す。
                if self.compare_pending() {
                    self.next_compare_generation();
                    self.notice = None;
                }
                if window.is_fullscreen() {
                    window.toggle_fullscreen();
                }
                cx.notify();
                None
            }
            _ => None,
        };
        if let Some(command) = command {
            self.command(command, window, cx);
            cx.stop_propagation();
        }
    }

    fn shortcut_command(&self, action: bindings::Shortcut) -> Command {
        use bindings::Shortcut::*;
        match action {
            Open => Command::Open,
            OpenFolder => Command::OpenFolder,
            Previous => {
                if self.reversed_manga_controls() {
                    Command::Next
                } else {
                    Command::Previous
                }
            }
            Next => {
                if self.reversed_manga_controls() {
                    Command::Previous
                } else {
                    Command::Next
                }
            }
            Advance => Command::Next,
            First => Command::First,
            Last => Command::Last,
            PreviousFolder => Command::PreviousFolder,
            NextFolder => Command::NextFolder,
            PreviousSibling => Command::PreviousSibling,
            NextSibling => Command::NextSibling,
            Parent => Command::Parent,
            SkipPrevious => Command::SkipPrevious,
            SkipNext => Command::SkipNext,
            ZoomIn => Command::ZoomIn,
            ZoomOut => Command::ZoomOut,
            Fit => Command::Fit,
            Actual => Command::Actual,
            Rotate => Command::Rotate,
            Fullscreen => Command::Fullscreen,
            Slide => Command::Slide,
            Manga => Command::Manga,
            Settings => Command::Settings,
            Info => Command::Info,
            Reload => Command::Reload,
            SaveAs => Command::SaveAs,
            CopyImage => Command::CopyImage,
            CopyPath => Command::CopyPath,
            Compare => Command::Compare,
        }
    }

    /// 漫画モードで左右のキーを入れ替えるか。比較中の左右は調整値の増減なので入れ替えない。
    fn reversed_manga_controls(&self) -> bool {
        self.settings.manga
            && self.settings.right_to_left
            && self.settings.manga_reverse_controls
            && self.compare.is_none()
    }

    fn initial_view(&self) -> Viewport {
        Viewport {
            fit: self.settings.fit_on_open,
            fit_upscale: self.fit_upscale(),
            ..Viewport::default()
        }
    }

    /// フィットで元の大きさより拡大するか。文字・図形を含むPDFのページは固有の画素寸法が
    /// ないため、設定によらず画面に合わせる（表示解像度で描き直す）。比較中はPDFを持たない。
    fn fit_upscale(&self) -> bool {
        self.settings.fit_upscale || self.pdf.as_ref().is_some_and(|pdf| pdf.vector)
    }

    fn at_boundary(&mut self, direction: isize, cx: &mut Context<Self>) {
        match self.settings.boundary {
            BoundaryAction::Ask => {
                self.slide = false;
                self.boundary = Some(direction);
            }
            BoundaryAction::Stop => {
                self.slide = false;
            }
            BoundaryAction::Wrap => {
                self.album.index = if direction > 0 {
                    0
                } else {
                    self.album.entries.len().saturating_sub(1)
                };
                self.load(true, cx);
            }
            BoundaryAction::Folder => self.continue_to_folder(direction, cx),
        }
        cx.notify();
    }

    fn continue_to_folder(&mut self, direction: isize, cx: &mut Context<Self>) {
        let album = self.album.clone();
        let settings = self.settings.clone();
        let helpers = self.helpers.clone();
        self.resolve_album(
            move |superseded| {
                let mut target = album.folder(direction, false, &helpers, superseded)?;
                target.sort(&settings);
                target.index = if direction < 0 {
                    target.entries.len().saturating_sub(1)
                } else {
                    0
                };
                Ok(target)
            },
            cx,
        );
    }

    fn apply_settings(&mut self, cx: &mut Context<Self>) {
        let Some(mut settings) = self.settings_draft.clone() else {
            return;
        };
        settings.normalize();
        if let Err(error) = Settings::path().and_then(|path| settings.save(&path)) {
            self.settings_error = Some(error);
            cx.notify();
            return;
        }
        let album = self.album.clone();
        let sorting = settings.clone();
        i18n::activate(settings.language);
        memory::set_limit_mib(settings.memory_limit_mib);
        self.live_dirty = true;
        self.settings = settings;
        self.settings_draft = None;
        self.settings_error = None;
        self.resolve_album(
            move |_| {
                let mut album = album;
                album.sort(&sorting);
                Ok(album)
            },
            cx,
        );
    }

    fn button<L: Into<SharedString>>(
        &self,
        label: L,
        command: Command,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<L> {
        let label = label.into();
        div()
            .id(SharedString::from(format!("{command:?}")))
            .flex_none()
            .px_3()
            .py_1()
            .rounded_sm()
            .cursor_pointer()
            .hover(|style| style.bg(rgb(0x363a42)))
            .child(label)
            .on_click(cx.listener(move |this, _, window, cx| this.command(command, window, cx)))
    }

    /// ウィンドウのどこかで左ボタンを押した（`mouse_tracker` が、画像領域の処理より前に呼ぶ）。
    fn mouse_pressed(&mut self) {
        self.pressed_viewport_before = std::mem::take(&mut self.pressed_viewport);
    }

    /// ウィンドウのどこかで左ボタンを離した。パンと境界のドラッグは、画像領域の外で離しても終える
    /// （画像領域の要素は、カーソルがその上にあるときだけ解放と移動を受け取る）。
    fn mouse_released(&mut self) {
        self.drag = None;
        self.compare_mouse_up();
    }

    /// 画像領域で左ボタンを押した。スワイプの境界をつかむか、パンを始める。全画面を切り替える
    /// ダブルクリックならtrue。1回目の押下も画像領域だったときに限る（比較バーの「終了」や
    /// メニューの項目を続けて2回押すと、2回目はバーやメニューが消えた後の画像領域に届く）。
    fn viewport_mouse_down(&mut self, event: &MouseDownEvent, window: &Window) -> bool {
        let double = event.click_count == 2 && self.pressed_viewport_before;
        self.pressed_viewport = true;
        if self.compare_mouse_down(event, window) {
            return false;
        }
        let pan = self.active_view(window).0.pan;
        self.drag = Some((event.position, pan));
        double
    }

    /// 画像領域の上でマウスを動かした。境界のドラッグかパンをしたらtrue。
    fn viewport_mouse_move(&mut self, event: &MouseMoveEvent, window: &Window) -> bool {
        if event.pressed_button != Some(MouseButton::Left) {
            self.mouse_released();
            return false;
        }
        if self.compare_mouse_move(event, window) {
            return true;
        }
        let Some((origin, pan)) = self.drag else {
            return false;
        };
        let (view, dimensions, area) = self.active_view(window);
        view.pan = [
            pan[0] + f32::from(event.position.x - origin.x),
            pan[1] + f32::from(event.position.y - origin.y),
        ];
        view.clamp(dimensions, area);
        true
    }

    /// ウィンドウ全体の左ボタンの押下と解放を、カーソルの位置によらず受ける要素。
    fn mouse_tracker(cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let pressed = entity.clone();
                window.on_mouse_event(move |event: &MouseDownEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                        pressed.update(cx, |viewer, _| viewer.mouse_pressed());
                    }
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                        entity.update(cx, |viewer, _| viewer.mouse_released());
                    }
                });
            },
        )
        .absolute()
        .size_0()
    }

    /// 実ウィンドウのテスト（`ui-smoke`）が部品の位置を名前で知るための、親と同じ大きさの透明な
    /// 要素。描画もヒットテストもしない。
    #[cfg(feature = "ui-smoke")]
    fn probe(&self, name: impl FnOnce() -> String) -> Option<AnyElement> {
        let (probes, name) = (self.probes.clone(), name());
        Some(
            canvas(
                move |bounds, _, _| {
                    probes.borrow_mut().insert(name, bounds);
                },
                |_, _, _, _| {},
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .into_any_element(),
        )
    }

    /// 通常のビルドでは何も足さない。
    #[cfg(not(feature = "ui-smoke"))]
    fn probe(&self, _: impl FnOnce() -> String) -> Option<AnyElement> {
        None
    }
}

impl Render for Viewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(feature = "ui-smoke")]
        {
            self.probes.borrow_mut().clear();
            self.frames += 1;
            self.last_frame = Instant::now();
        }
        // 前のフレームでGPUIが描けなかった画像を取り出し、このフレームの記録を始める。
        self.unshown_shown = self.unshown.take();
        let area = self.area(window);
        self.view.clamp(self.dimensions, area);
        let scale = self.view.scale(self.dimensions, area);
        let device_scale = window.scale_factor();
        let target = [
            (self.dimensions[0] * scale * device_scale).round().max(1.) as u32,
            (self.dimensions[1] * scale * device_scale).round().max(1.) as u32,
        ];
        let algorithm = if scale * device_scale < 1. {
            self.settings.shrink_algorithm
        } else {
            self.settings.enlarge_algorithm
        };
        let limits = resample::Limits {
            bytes: self.budget.resample,
            side: self.texture_side,
        };
        // 描画する画像とフレーム番号。アニメーションはチャンクの画像とその中のフレーム番号。
        // 元の画像がGPUのテクスチャに載らず、縮めた画像を待っている間はNone（何も描かない）。
        let display_image = if let Some(player) = &self.player {
            let (index, chunk, frame) = player.current();
            let scaled = match player.clip() {
                // テクスチャに載らない元の画像は、逼迫の段階2でも縮める（元の画像は描けない）。
                Some(clip)
                    if self.pressure_level < 2 || resample::exceeds(&clip.images, limits.side) =>
                {
                    self.resampling.prepare(
                        &clip.images,
                        target,
                        algorithm,
                        limits,
                        None,
                        &mut self.retired,
                    )
                }
                // 全フレームを保持していない間（1周目のデコード中・逐次デコード中）と、逼迫の
                // 段階2では、補間せずGPUで拡大縮小する。
                // 逐次デコードは再生済みのフレームを捨てるため、補間しても使い回せない。
                _ => {
                    self.resampling.disable(
                        algorithm != resample::Algorithm::Gpu
                            && (player.streaming() || self.pressure_level >= 2),
                        &mut self.retired,
                    );
                    None
                }
            };
            match scaled {
                Some(images) => Some((images[index].clone(), frame)),
                None if self.resampling.reduced.is_some() => None,
                None => Some((chunk.clone(), frame)),
            }
        } else if let Some(image) = &self.image {
            let scaled = if self.pressure_level < 2
                || resample::exceeds(std::slice::from_ref(image), limits.side)
            {
                // 文字・図形を含むPDFのページ（見開きを含む）は、拡大時に表示解像度で描き直す。
                let vector = self
                    .pdf
                    .as_ref()
                    .filter(|pdf| pdf.vector && (self.pages == 1 || pdf.spread.is_some()))
                    .map(|pdf| resample::Vector {
                        path: pdf.path.clone(),
                        page: pdf.page,
                        size: pdf.size,
                        spread: pdf.spread.filter(|_| self.pages == 2),
                        turns: self.turns,
                    });
                self.resampling.prepare(
                    std::slice::from_ref(image),
                    target,
                    algorithm,
                    limits,
                    vector.as_ref().map(|vector| (vector, &self.helpers)),
                    &mut self.retired,
                )
            } else {
                self.resampling
                    .disable(algorithm != resample::Algorithm::Gpu, &mut self.retired);
                None
            };
            match scaled {
                Some(images) => Some((images[0].clone(), 0)),
                None if self.resampling.reduced.is_some() => None,
                None => Some((image.clone(), 0)),
            }
        } else {
            None
        };
        // 元の画像がテクスチャに載らず、縮めた画像より大きく表示するなら、元の画像の小片で描く
        // （元の細かさを見せる）。GIFと逼迫の段階2は、縮めた画像だけ。
        let retiring = self.retired.len();
        let tiled = match (&self.image, self.resampling.reduced_size()) {
            (Some(image), Some(reduced))
                if self.player.is_none()
                    && self.pressure_level < 2
                    && (target[0] > reduced[0] || target[1] > reduced[1]) =>
            {
                Some(self.tiles.prepare(
                    image,
                    limits.side,
                    self.budget.resample,
                    &mut self.retired,
                ))
            }
            _ => None,
        };
        if tiled.is_none() && self.tiles.active() {
            let held = self.tiles.bytes();
            self.tiles.clear(&mut self.retired);
            self.release_later(held);
        }
        // 小片を手放した（元の画像・格子が替わった、縮めた画像以下へ戻した）なら、台帳を直す。
        self.live_dirty |= self.retired.len() > retiring;
        let reducing = display_image.is_none() && self.resampling.reduced.is_some();
        // 比較中は通常側の画像を持たない。比較の内容は全メンバーの補間を準備する。
        let compared = self.compare_content(area, device_scale);
        if compared.is_some() {
            self.resampling.disable(false, &mut self.retired);
        }
        let tiles_shown = match &self.compare {
            Some(session) => session.tiled(),
            None => tiled.is_some() && self.tiles.shown(),
        };
        // フレームを決めてから退役させる。prepare・disableも画像を退役させることがある。
        if !self.retired.is_empty() {
            // 表示とその次の1フレームまで保ってから解放する。GPUI 0.2.2（Blade）で、待機中の
            // アトラスへの転送と前回のGPU送信の同期を通すために入れた。0.3.0では
            // drop_imageが自分で遅らせる（docs/architecture.mdの「テクスチャの退役」）。
            let retired = std::mem::take(&mut self.retired);
            let viewer = cx.weak_entity();
            window.on_next_frame(move |window, _| {
                window.refresh();
                window.on_next_frame(move |window, cx| {
                    let mut live = viewer
                        .upgrade()
                        .map(|viewer| viewer.read(cx).live_ids())
                        .unwrap_or_default();
                    for image in retired {
                        // 解放までの間に、デコード済み画像のキャッシュから同じ画像が再び
                        // 表示されていることがある。そのアトラスはまだ使用中なので残す。
                        // insertは退役リスト内の重複も除く（先頭チャンクの画像はViewerのimageと
                        // 同じで、二重に退役することがある）。
                        if live.insert(image.id) {
                            let _ = window.drop_image(image);
                        }
                    }
                });
            });
        }
        let filename = self
            .album
            .current_path()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .or_else(|| {
                (!self.album.directory.as_os_str().is_empty())
                    .then(|| self.album.directory.display().to_string())
            });
        let title = match &self.compare {
            Some(session) => Some(session.title()),
            None => filename.clone(),
        };
        window.set_window_title(&format!(
            "{}Nagame",
            title.map(|n| format!("{n} — ")).unwrap_or_default()
        ));
        let mut status = if self.loading {
            tr!("loading")
        } else if let Some(error) = &self.error {
            i18n::error_status(error)
        } else if let Some(failure) = self.unshown_shown {
            i18n::image_unshown(failure.size)
        } else if let Some(error) = &self.settings_error {
            i18n::settings_error_status(error)
        } else if let Some(notice) = &self.notice {
            notice.clone()
        } else if let Some(status) = self.compare_status(area) {
            status
        } else if self.image.is_some() {
            let page_range = if self.pages > 1 {
                format!("{}–{}", self.album.index + 1, self.album.index + self.pages)
            } else {
                (self.album.index + 1).to_string()
            };
            i18n::image_status(i18n::ImageStatus {
                page_range: &page_range,
                total: self.album.entries.len(),
                dimensions: self.dimensions,
                percent: scale * 100.,
                fit: self.view.fit,
                filename: &filename.unwrap_or_default(),
                slideshow: self.slide,
            })
        } else {
            tr!("status-open-hint")
        };

        let (fallback, resampling_error, pending) = match &self.compare {
            Some(session) => session.resampling(),
            None => (
                self.resampling.fallback,
                self.resampling.error.as_ref(),
                self.resampling.pending(),
            ),
        };
        let reduced = match &self.compare {
            Some(session) => session.reduced(),
            None => self.resampling.reduced,
        };
        if let Some(side) = reduced {
            status.push_str(&if tiles_shown {
                i18n::texture_tiled(side)
            } else {
                i18n::texture_reduced(side)
            });
        }
        if fallback {
            status.push_str(&tr!("resampling-fallback"));
        } else if let Some(error) = resampling_error {
            status.push_str(&i18n::resampling_error(error));
        } else if pending {
            status.push_str(&tr!("resampling-pending"));
        }
        // GPUIのimgは、画像に含まれる全フレームを自前でコマ送りし、描けなかったことをログへ
        // 出すだけなので使わない。描くフレームはPlayerが選び（静止画は0）、描けなければ記録する。
        let drawing = match (tiled, display_image) {
            (Some(view), reduced) => Some(gpu_limit::tiled(
                view,
                reduced.map(|(image, _)| image),
                false,
                self.unshown.clone(),
            )),
            (None, Some((image, frame))) => Some(gpu_limit::picture(
                Some(image),
                frame,
                false,
                self.unshown.clone(),
            )),
            (None, None) => None,
        };
        let content = if let Some(content) = compared {
            content
        } else if let Some(drawing) = drawing {
            let w = target[0] as f32 / device_scale;
            let h = target[1] as f32 / device_scale;
            let left =
                px((((area[0] - w) / 2. + self.view.pan[0]) * device_scale).round() / device_scale);
            let top =
                px((((area[1] - h) / 2. + self.view.pan[1]) * device_scale).round() / device_scale);
            drawing
                .absolute()
                .left(left)
                .top(top)
                .w(px(w))
                .h(px(h))
                .into_any_element()
        } else if reducing {
            // 元の画像はテクスチャに載らない。縮めた画像ができるまで何も描かない（ステータスバーに
            // 補間中と出る）。
            div().into_any_element()
        } else {
            div()
                .size_full()
                .flex()
                .flex_col()
                .justify_center()
                .items_center()
                .gap_3()
                .text_color(rgb(0x9299a5))
                .child(div().text_3xl().child(if self.loading {
                    tr!("loading")
                } else {
                    if self.album.directory.as_os_str().is_empty() {
                        "Nagame".to_owned()
                    } else {
                        tr!("empty-folder")
                    }
                }))
                .child(match self.command_key(Command::Open) {
                    Some(key) => tr!("empty-hint-key", key = key),
                    None => tr!("empty-hint"),
                })
                .child(tr!("key-hint"))
                .into_any_element()
        };

        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(self.settings.background))
            .text_color(rgb(0xe3e6ec))
            .text_sm()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                if this.settings_draft.is_some() || this.info_visible {
                    cx.stop_propagation();
                    return;
                }
                this.open_paths(paths.paths(), cx);
            }))
            .child(Self::mouse_tracker(cx))
            .child(self.menu_bar(window, cx))
            // 比較中だけ、メニューバーの下に比較バーを出す。画像領域はその分だけ低い（`area`）。
            .children(self.compare_bar(cx))
            .child(
                div()
                    .id("viewport")
                    .relative()
                    .w_full()
                    .h(px(area[1]))
                    .overflow_hidden()
                    .children(self.probe(|| "viewport".into()))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, window, cx| {
                            window.focus(&this.focus, cx);
                            if this.viewport_mouse_down(event, window) {
                                window.toggle_fullscreen();
                            }
                        }),
                    )
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, event: &MouseDownEvent, _, cx| {
                            if this.settings_draft.is_none() && !this.info_visible {
                                this.open_context_menu([
                                    f32::from(event.position.x),
                                    f32::from(event.position.y),
                                ]);
                                cx.notify();
                            }
                        }),
                    )
                    .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                        if this.viewport_mouse_move(event, window) {
                            cx.notify();
                        }
                    }))
                    .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                        if this.settings_draft.is_some() {
                            cx.stop_propagation();
                            return;
                        }
                        let delta = f32::from(event.delta.pixel_delta(px(24.)).y);
                        if delta == 0. {
                            return;
                        }
                        if event.modifiers.control != this.settings.wheel_zoom {
                            let (view, dimensions, area) = this.active_view(window);
                            view.zoom_by(if delta > 0. { 1.1 } else { 1. / 1.1 }, dimensions, area);
                            cx.notify();
                        } else if this.last_scroll.elapsed() > Duration::from_millis(140) {
                            this.last_scroll = Instant::now();
                            this.command(
                                if delta > 0. {
                                    Command::Previous
                                } else {
                                    Command::Next
                                },
                                window,
                                cx,
                            );
                        }
                        cx.stop_propagation();
                    }))
                    .child(content),
            )
            .child(
                div()
                    .h(px(FOOTER))
                    .flex_none()
                    .flex()
                    .items_center()
                    .px_3()
                    .bg(rgb(0x25282f))
                    .overflow_hidden()
                    .text_xs()
                    .child(status),
            )
            .when(self.active_menu.is_some(), |root| {
                root.child(self.menu_panel(cx))
            })
            .when(self.info_visible, |root| {
                root.child(self.information_panel(cx))
            })
            .when(self.settings_draft.is_some(), |root| {
                root.child(self.settings_panel(cx))
            })
            .when_some(
                self.boundary.filter(|_| self.settings_draft.is_none()),
                |root, direction| {
                    root.child(
                        div()
                            .absolute()
                            .top(px(100.))
                            .left(px(100.))
                            .p_4()
                            .rounded_md()
                            .bg(rgb(0x30343c))
                            .border_1()
                            .border_color(rgb(0x707785))
                            .child(if direction > 0 {
                                tr!("last-image-prompt")
                            } else {
                                tr!("first-image-prompt")
                            })
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .mt_3()
                                    .child(self.button(
                                        if direction > 0 {
                                            tr!("go-next-folder")
                                        } else {
                                            tr!("go-previous-folder")
                                        },
                                        Command::BoundaryFolder,
                                        cx,
                                    ))
                                    .child(self.button(
                                        if direction > 0 {
                                            tr!("wrap-first")
                                        } else {
                                            tr!("wrap-last")
                                        },
                                        Command::Wrap,
                                        cx,
                                    ))
                                    .child(self.button(tr!("cancel"), Command::Dismiss, cx)),
                            ),
                    )
                },
            )
            .when_some(self.resize_edges(window), |root, edges| root.child(edges))
    }
}

fn main() {
    // 補助プロセスとして起動された場合は、GPUIを初期化せずにその処理だけを行う。
    if let Some(code) = nagame_codec::helper_main() {
        std::process::exit(code);
    }
    nagame_helper::tune_allocator();
    let paths: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    // ヘルプと、ウィンドウを開く前のエラーにも保存した言語の指定を使う（Viewer::newでも設定を
    // 読み直して適用する）。
    let language = Settings::path()
        .and_then(|path| Settings::read(&path))
        .map(|settings| settings.language)
        .unwrap_or_default();
    i18n::activate(language);
    if paths
        .first()
        .is_some_and(|p| p == std::path::Path::new("--help") || p == std::path::Path::new("-h"))
    {
        println!("{}", tr!("cli-help"));
        return;
    }
    // GPUのアダプターとテクスチャの上限を、GPUIが自分のインスタンスを作る前（最初の窓を開く
    // 前）に列挙しておく（gpu_limit::adapters。描画中に並行して作ると異常終了しうる）。
    let adapters = std::thread::spawn(gpu_limit::adapters);
    // ウィンドウを開けなかった。イベントループを終えた後、0以外の終了コードで終える。
    let failed = std::rc::Rc::new(std::cell::Cell::new(false));
    let failed_in_app = failed.clone();
    gpui_platform::application().run(move |cx: &mut App| {
        // GPUI 0.3.0は表示サーバーが無いとヘッドレスで起動し、描かないウィンドウを開けてしまう。
        // ウィンドウを開けないエラーとして終える。終了はイベントループの中で頼む（ループの
        // 開始前のquitは、calloopが開始時に取り消す。0.2.2はエラーを出したまま残っていた）。
        if cx.compositor_name() == "headless" {
            // GPUI_HEADLESSでも、表示サーバーがあってもヘッドレスになる。
            let reason = if std::env::var_os("GPUI_HEADLESS").is_some() {
                tr!("window-open-headless-requested")
            } else {
                tr!("window-open-no-display")
            };
            eprintln!("{}", i18n::window_open_error(&reason));
            failed_in_app.set(true);
            cx.spawn(async move |cx| cx.update(|cx| cx.quit())).detach();
            return;
        }
        cx.on_window_closed(|cx, _| {
            // X11はイベントループの状態を借用したままこのフックを呼ぶ。
            // 借用が外れた後の周回で終了する。
            let executor = cx.background_executor().clone();
            cx.spawn(async move |cx| {
                executor.timer(Duration::from_millis(1)).await;
                cx.update(|cx| {
                    if cx.windows().is_empty() {
                        cx.quit();
                    }
                });
            })
            .detach();
        })
        .detach();
        let mut window_state = window_state::WindowState::path()
            .map(|path| window_state::WindowState::load(&path))
            .unwrap_or_default();
        let mut displays = Vec::new();
        if let Some(primary) = cx.primary_display() {
            displays.push(primary.bounds());
        }
        for display in cx.displays() {
            let bounds = display.bounds();
            if !displays.contains(&bounds) {
                displays.push(bounds);
            }
        }
        let position_supported = cx.compositor_name() != "Wayland";
        let restore_position = position_supported && window_state.position.is_some();
        // WaylandのGPUIの画面の大きさは、分数の拡大率では本当の論理の大きさより小さい（物理の
        // 画素を整数の拡大率で割る）。xdg_outputの論理の大きさで収め、読めなければ画面では収めず
        // コンポジターに任せる（`restored_bounds` の画面の一覧が無い場合）。
        let logical = (!position_supported).then(window_state::wayland_displays);
        #[cfg(feature = "ui-smoke")]
        if std::env::var_os("NAGAME_UI_WINDOW_STATE").is_some() {
            eprintln!(
                "Window restore: {window_state:?}, displays: {displays:?}, logical: {logical:?}"
            );
        }
        if let Some(logical) = logical {
            displays = logical.unwrap_or_default();
        }
        let bounds = window_state.restored_bounds(&displays, position_supported);
        window_state.size = [bounds.size.width.into(), bounds.size.height.into()];
        if position_supported {
            window_state.position = Some([bounds.origin.x.into(), bounds.origin.y.into()]);
        }
        let waiting = Instant::now();
        let adapters = adapters.join().unwrap_or_default();
        if std::env::var_os("NAGAME_PROFILE").is_some() {
            eprintln!(
                "gpu adapters: {} (waited {} ms before opening the window)",
                adapters.len(),
                waiting.elapsed().as_millis()
            );
        }
        let opening = cx.open_window(
            WindowOptions {
                app_id: Some("nagame".into()),
                window_decorations: window_frame::requested_decorations(cx),
                window_bounds: Some(if window_state.maximized {
                    WindowBounds::Maximized(bounds)
                } else {
                    WindowBounds::Windowed(bounds)
                }),
                window_min_size: Some(size(
                    px(1000_f32.min(bounds.size.width.into())),
                    px(300_f32.min(bounds.size.height.into())),
                )),
                ..Default::default()
            },
            move |window, cx| cx.new(|cx| Viewer::new(paths, window_state, &adapters, window, cx)),
        );
        // GPUI 0.3.0はウィンドウを次の周回で開く。結果を受け取ってから、0.2.2と同じく
        // 位置の復元・ui-smokeの開始・activateの順に進める。
        cx.spawn(async move |cx| {
            let result = opening.await;
            cx.update(|cx| {
                match result {
                    Ok(_handle) => {
                        if restore_position || window_state.maximized {
                            let executor = cx.background_executor().clone();
                            cx.spawn(async move |cx| {
                                executor.timer(Duration::from_millis(100)).await;
                                let _ = _handle.update(cx, |_, window, _| {
                                    if restore_position
                                        && !window.is_maximized()
                                        && !window.is_fullscreen()
                                        && let Err(error) =
                                            window_state::restore_position(window, bounds.origin)
                                    {
                                        eprintln!(
                                            "{}",
                                            tr!("window-state-restore-error", error = error)
                                        );
                                    }
                                    if window_state.maximized
                                        && !window.is_maximized()
                                        && !window.is_fullscreen()
                                    {
                                        window.zoom_window();
                                    }
                                });
                            })
                            .detach();
                        }
                        #[cfg(feature = "ui-smoke")]
                        if std::env::var_os("NAGAME_UI_SMOKE").is_some() {
                            ui_smoke::start(_handle, cx);
                        }
                    }
                    Err(error) => {
                        eprintln!("{}", i18n::window_open_error(&error.to_string()));
                        failed_in_app.set(true);
                        cx.quit();
                    }
                }
                cx.activate(true);
            });
        })
        .detach();
    });
    if failed.get() {
        std::process::exit(1);
    }
}
