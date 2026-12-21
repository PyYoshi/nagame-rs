//! 比較モードの描画・キー・コマンドの振り分け。状態は `compare::Session` が持ち、
//! 入る・出る・読み直す処理はViewer（main.rs）にある。

use crate::i18n::{self, tr};
use crate::{
    Command, Viewer,
    compare::{self, Layout},
    diff, gpu_limit, resample,
};
use gpui::{prelude::*, *};
use std::sync::{Arc, atomic::Ordering};

/// 差分マップの下に敷く、無彩色にした現在の不透明度。
const DIFFERENCE_BACKDROP: f32 = 0.35;

/// 差分の枠の、表示上の最小の辺（論理ピクセル）。1画素の差も見つけられるようにする。
const OUTLINE_MIN: f32 = 8.;

/// 差分の枠と、囲む差分画素の間の余白（論理ピクセル）。枠が差分画素を隠さないようにする。
const OUTLINE_MARGIN: f32 = 3.;

/// 比較バーの高さ（論理ピクセル）。比較中だけ、メニューバーの下に出す。
pub const BAR_HEIGHT: f32 = 34.;

/// 比較バーのスライダーの帯の幅と高さ（論理ピクセル）。幅が足りなければ帯から縮む。
const SLIDER_WIDTH: f32 = 200.;
const SLIDER_HEIGHT: f32 = 16.;

/// 比較バーの補助の文字（キーの表示・ラベル）の色。
const DIM: u32 = 0x9299a5;

/// 比較バーの、segmentを並べる枠。
fn segments() -> Div {
    div()
        .flex_none()
        .flex()
        .p(px(2.))
        .gap(px(2.))
        .rounded(px(4.))
        .bg(rgb(0x2c323d))
}

/// 比較バーの補助の文字。
fn dim(text: impl Into<SharedString>) -> Div {
    div().flex_none().text_color(rgb(DIM)).child(text.into())
}

/// スライダーの帯を描く。差分マップでは、帯を差分マップの色表の凡例にし、つまみより左（隠して
/// いる差）を暗くし、組の最大差の位置に縦線を引く（maxが最大の不一致度）。
fn paint_slider(bounds: Bounds<Pixels>, fraction: f32, max: Option<u8>, window: &mut Window) {
    let scale = window.scale_factor();
    // 帯の上の割合の位置（x座標）を物理画素へ丸める。隣り合う区間の間に隙間を作らない。
    let at = |fraction: f32| {
        let x = f32::from(bounds.left()) + fraction * f32::from(bounds.size.width);
        (x * scale).round() / scale
    };
    let top = f32::from(bounds.top());
    let band = |from: f32, to: f32, height: f32| {
        Bounds::new(
            point(px(at(from)), px(top + (SLIDER_HEIGHT - height) / 2.)),
            size(px(at(to) - at(from)), px(height)),
        )
    };
    match max {
        Some(max) => {
            for pair in diff::COLOUR_STOPS.windows(2) {
                let [(from, low), (to, high)] = [pair[0], pair[1]];
                let colour = |[r, g, b]: [u8; 3]| rgb(u32::from_be_bytes([0, r, g, b]));
                window.paint_quad(fill(
                    band(f32::from(from) / 255., f32::from(to) / 255., 8.),
                    linear_gradient(
                        90.,
                        linear_color_stop(colour(low), 0.),
                        linear_color_stop(colour(high), 1.),
                    ),
                ));
            }
            window.paint_quad(fill(band(0., fraction, 8.), rgba(0x14171ccc)));
            let line = at(f32::from(max) / 255.);
            window.paint_quad(fill(
                Bounds::new(
                    point(px(line.min(at(1.) - 1.)), px(top)),
                    size(px(1.), px(SLIDER_HEIGHT)),
                ),
                rgba(0xffffffb0),
            ));
        }
        None => {
            window.paint_quad(fill(band(0., 1., 4.), rgb(0x4a5466)).corner_radii(px(2.)));
            window.paint_quad(fill(band(0., fraction, 4.), rgb(0x8b9dbb)).corner_radii(px(2.)));
        }
    }
    // つまみ。
    window.paint_quad(
        fill(
            Bounds::new(
                point(px(at(fraction) - 3.), px(top + 1.)),
                size(px(6.), px(SLIDER_HEIGHT - 2.)),
            ),
            rgb(0xffffff),
        )
        .corner_radii(px(2.))
        .border_widths(px(1.))
        .border_color(rgba(0x00000088)),
    );
}

/// 画像の役割を示す小さな札。左右の位置は呼び出し側が決める。
fn badge(label: String) -> Div {
    div()
        .absolute()
        .top(px(6.))
        .px(px(6.))
        .py(px(1.))
        .rounded_sm()
        .bg(rgba(0x000000a8))
        .text_xs()
        .text_color(rgb(0xe3e6ec))
        .child(label)
}

impl Viewer {
    /// 比較中の固定キー（Tabで表示方法、Escで終了）。処理したらtrue。
    pub(super) fn compare_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.compare.is_none() {
            return false;
        }
        // 通知とエラーは画像の読み込みでしか消えないので、次の操作で消す。組の読み直し（F5・
        // 入れ替え）を待つ間は「読み込み中」の通知を残す（後で画像が黙って切り替わらないように）。
        let pending = self.compare_pending();
        if (!pending && self.notice.take().is_some()) | self.error.take().is_some() {
            cx.notify();
        }
        let mods = &event.keystroke.modifiers;
        if mods.control || mods.alt || mods.platform {
            return false;
        }
        match event.keystroke.key.as_str() {
            "tab" => {
                let layout = self.compare_layout.next(if mods.shift { -1 } else { 1 });
                self.command(Command::CompareLayout(layout), window, cx);
            }
            // 比較を終えるだけにする。全画面は次のEscで解除する。
            "escape" => self.leave_compare(cx),
            _ => return false,
        }
        cx.notify();
        cx.stop_propagation();
        true
    }

    /// 比較中に画像領域を押した。スワイプの境界線の近くなら境界のドラッグを始め、trueを返す
    /// （呼び出し側はパンを始めない）。画像領域はウィンドウの左端から始まるので、xは
    /// ウィンドウ座標のまま使える。
    pub(super) fn compare_mouse_down(&mut self, event: &MouseDownEvent, window: &Window) -> bool {
        let width = self.area(window)[0];
        self.compare
            .as_mut()
            .is_some_and(|session| session.grab_split(f32::from(event.position.x), width))
    }

    /// 比較中のドラッグ。境界のドラッグ中なら境界を動かし、trueを返す。
    pub(super) fn compare_mouse_move(&mut self, event: &MouseMoveEvent, window: &Window) -> bool {
        let width = self.area(window)[0];
        self.compare
            .as_mut()
            .is_some_and(|session| session.drag_split(f32::from(event.position.x), width))
    }

    /// ボタンを離したら、境界のドラッグを終える。
    pub(super) fn compare_mouse_up(&mut self) {
        if let Some(session) = &mut self.compare {
            session.split_drag = false;
        }
    }

    /// 比較中のコマンドを振り分ける。trueなら処理済みで、通常の処理へ進まない。
    pub(super) fn compare_command(&mut self, command: Command, cx: &mut Context<Self>) -> bool {
        if self.compare.is_none() {
            return false;
        }
        // 組の読み直しを待つ間は「読み込み中」の通知を残す（`compare_key` と同じ）。
        if !self.compare_pending() {
            self.notice = None;
        }
        self.error = None;
        let Some(session) = &mut self.compare else {
            return false;
        };
        match command {
            // 前へ・次へは、表示方法ごとの調整に読み替える。
            Command::Previous => session.adjust(-1),
            Command::Next => session.adjust(1),
            // 次に比較へ入るときも同じ表示方法にする。
            Command::CompareLayout(layout) => {
                session.layout = layout;
                session.split_drag = false;
                session.slider_drag = false;
                self.compare_layout = layout;
            }
            Command::CompareShow(index) => session.shown = index.min(session.members.len() - 1),
            Command::CompareSlide(fraction) => session.slide(fraction),
            Command::Reload => self.reload_compare(cx),
            // 組を読み直して差し替える。表示方法・倍率・調整値は `Session::inherit` で引き継ぐ。
            Command::CompareSwap => {
                let pair = session.pair.clone().swapped();
                self.start_compare(pair, cx);
            }
            Command::Compare => self.leave_compare(cx),
            // 別の画像へ移る操作は、比較を終えてから通常どおり行う。
            Command::First
            | Command::Last
            | Command::SkipPrevious
            | Command::SkipNext
            | Command::PreviousFolder
            | Command::NextFolder
            | Command::PreviousSibling
            | Command::NextSibling
            | Command::Parent => {
                self.close_compare();
                return false;
            }
            // 1枚の画像に対する操作は、比較中は行わない。
            Command::Rotate
            | Command::Slide
            | Command::Manga
            | Command::ReadingDirection
            | Command::SaveAs
            | Command::CopyImage
            | Command::Info => self.notice = Some(tr!("compare-unavailable")),
            // 比較中もそのまま働く。開く操作はダイアログの確定後に `open_with` が比較を終える。
            // 一覧の端の確認（Wrap・BoundaryFolder・Dismiss）は比較中に出ない。
            Command::Open
            | Command::OpenFolder
            | Command::Menu(_)
            | Command::CopyPath
            | Command::Reveal
            | Command::Sort(_)
            | Command::ReverseSort
            | Command::ZoomIn
            | Command::ZoomOut
            | Command::Fit
            | Command::Actual
            | Command::Fullscreen
            | Command::Settings
            | Command::SaveSettings
            | Command::CancelSettings
            | Command::ResetSettings
            | Command::Wrap
            | Command::BoundaryFolder
            | Command::Dismiss => return false,
        }
        true
    }

    /// 比較バーの、選んだ項目を色で示すボタン（表示方法・表示する画像）。
    fn segment(
        &self,
        id: (&'static str, usize),
        label: String,
        selected: bool,
        command: Command,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .flex_none()
            .px(px(7.))
            .py(px(2.))
            .rounded_sm()
            .cursor_pointer()
            .when(selected, |item| {
                item.bg(rgb(0x465574)).text_color(rgb(0xffffff))
            })
            .when(!selected, |item| {
                item.text_color(rgb(0xc3c9d4))
                    .hover(|style| style.bg(rgb(0x3a4252)))
            })
            .child(label)
            .children(self.probe(|| format!("{command:?}")))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                // 2回目以降のクリック（ダブルクリック）は無視する。「入れ替え」などが、読み込みの
                // 速さによって1回にも2回にもならないようにする。
                if event.click_count() < 2 {
                    this.command(command, window, cx)
                }
            }))
    }

    /// 比較バーの操作ボタン。keyはラベルの右に添える、その操作のキー。
    fn bar_button(
        &self,
        id: &'static str,
        label: String,
        key: Option<String>,
        command: Command,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        div()
            .id(id)
            .flex_none()
            .flex()
            .items_center()
            .gap(px(5.))
            .px(px(8.))
            .py(px(2.))
            .rounded_sm()
            .cursor_pointer()
            .bg(rgb(0x2c323d))
            .hover(|style| style.bg(rgb(0x3a4252)))
            .child(label)
            .children(key.map(dim))
            .children(self.probe(|| format!("{command:?}")))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                // 2回目以降のクリック（ダブルクリック）は無視する。「入れ替え」などが、読み込みの
                // 速さによって1回にも2回にもならないようにする。
                if event.click_count() < 2 {
                    this.command(command, window, cx)
                }
            }))
    }

    /// 比較中だけメニューバーの下に出す比較バー。左から、モードの札、表示方法、表示方法ごとの
    /// 調整欄（切り替えでは表示する画像、スワイプ・重ねる・差分マップではスライダー）、右寄せの
    /// 操作ボタン。幅が足りなければ調整欄から縮み、はみ出した分は切る。
    pub(super) fn compare_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session = self.compare.as_ref()?;
        let layouts = segments().children(Layout::ALL.iter().enumerate().map(|(index, layout)| {
            self.segment(
                ("compare-layout", index),
                layout.label(),
                session.layout == *layout,
                Command::CompareLayout(*layout),
                cx,
            )
        }));
        let value = |text: String| div().flex_none().min_w(px(32.)).child(text);
        let adjustment = match session.layout {
            Layout::SideBySide => None,
            Layout::Toggle => Some(div().flex().items_center().gap(px(6.)).child(
                segments().children(session.members.iter().enumerate().map(|(index, member)| {
                    self.segment(
                        ("compare-show", index),
                        member.role.label(),
                        session.shown == index,
                        Command::CompareShow(index),
                        cx,
                    )
                })),
            )),
            Layout::Swipe | Layout::Overlay => {
                let fraction = session.slider().unwrap_or_default();
                Some(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(dim(compare::Role::Baseline.label()))
                        .child(self.slider(fraction, None, cx))
                        .child(dim(compare::Role::Current.label()))
                        .child(value(tr!(
                            "compare-bar-percent",
                            percent = i18n::compare_percent(fraction)
                        ))),
                )
            }
            Layout::Difference => Some(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(dim(tr!("compare-bar-threshold")))
                    .child(self.slider(
                        session.slider().unwrap_or_default(),
                        Some(session.field.max()),
                        cx,
                    ))
                    .child(value(i18n::magnitude_fraction(session.threshold))),
            ),
        };
        // 前へ・次へに割り当てたキー（メニューと同じ表示）。割り当てが無ければ出さない。
        let keys = [Command::Previous, Command::Next]
            .into_iter()
            .filter_map(|command| self.command_key(command))
            .collect::<Vec<_>>()
            .join(" ");
        let adjustment = adjustment.map(|adjustment| {
            // 縮めてよいのは調整欄だけ（中のスライダーの帯から縮む）。
            adjustment
                .min_w_0()
                .overflow_hidden()
                .when(!keys.is_empty(), |adjustment| adjustment.child(dim(keys)))
        });
        Some(
            div()
                .h(px(BAR_HEIGHT))
                .flex_none()
                .flex()
                .items_center()
                .gap(px(6.))
                .px(px(8.))
                .bg(rgb(0x232831))
                .border_b_1()
                .border_color(rgb(0x2f3644))
                .overflow_hidden()
                .text_xs()
                .children(self.probe(|| "compare-bar".into()))
                .child(
                    div()
                        .flex_none()
                        .px(px(8.))
                        .py(px(1.))
                        .rounded_sm()
                        .bg(rgb(0x4fb3a5))
                        .text_color(rgb(0x0f1a19))
                        .font_weight(FontWeight::BOLD)
                        .child(tr!("compare-mode"))
                        .children(self.probe(|| "compare-mode".into())),
                )
                .child(layouts)
                .child(dim("Tab"))
                .when_some(adjustment, |bar, adjustment| {
                    bar.child(div().flex_none().w(px(1.)).h(px(18.)).bg(rgb(0x3a4252)))
                        .child(adjustment)
                })
                .child(div().flex_1())
                .child(self.bar_button(
                    "compare-swap",
                    tr!("compare-bar-swap"),
                    None,
                    Command::CompareSwap,
                    cx,
                ))
                .child(self.bar_button(
                    "compare-reload",
                    tr!("compare-bar-reload"),
                    self.command_key(Command::Reload),
                    Command::Reload,
                    cx,
                ))
                .child(self.bar_button(
                    "compare-leave",
                    tr!("compare-bar-leave"),
                    Some("Esc".into()),
                    Command::Compare,
                    cx,
                ))
                .into_any_element(),
        )
    }

    /// 比較バーのスライダー。帯を押すとその位置へ、ドラッグで続けて動かす（`Command::CompareSlide`）。
    /// ドラッグはウィンドウ全体のマウスの移動で追い、カーソルが帯やバーの外へ出ても続け、ボタンを
    /// 離すと終える。スワイプの境界線のドラッグ（`Session.split_drag`）とは状態を分ける。
    /// maxがあれば差分マップのしきい値で、帯を凡例として描く。
    fn slider(&self, fraction: f32, max: Option<u8>, cx: &mut Context<Self>) -> AnyElement {
        let entity = cx.entity();
        #[cfg(feature = "ui-smoke")]
        let probes = self.probes.clone();
        div()
            .w(px(SLIDER_WIDTH))
            .min_w_0()
            .h(px(SLIDER_HEIGHT))
            .cursor_pointer()
            .child(
                canvas(
                    move |bounds, window, _| {
                        #[cfg(feature = "ui-smoke")]
                        probes.borrow_mut().insert("compare-slider".into(), bounds);
                        window.insert_hitbox(bounds, HitboxBehavior::Normal)
                    },
                    move |track, hitbox, window, _| {
                        paint_slider(track, fraction, max, window);
                        // 帯の上で押したときだけ始める（メニュー・設定画面に覆われていれば押せない）。
                        let down = entity.clone();
                        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                            if phase == DispatchPhase::Bubble
                                && event.button == MouseButton::Left
                                && hitbox.is_hovered(window)
                            {
                                cx.stop_propagation();
                                down.update(cx, |viewer, cx| {
                                    viewer.slider_down(event.position, track, window, cx)
                                });
                            }
                        });
                        let moved = entity.clone();
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                            if phase == DispatchPhase::Bubble
                                && moved.update(cx, |viewer, cx| {
                                    viewer.slider_move(
                                        event.position,
                                        event.dragging(),
                                        track,
                                        window,
                                        cx,
                                    )
                                })
                            {
                                cx.stop_propagation();
                            }
                        });
                        window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                            if phase == DispatchPhase::Bubble {
                                entity.update(cx, |viewer, _| viewer.slider_up());
                            }
                        });
                    },
                )
                .size_full(),
            )
            .into_any_element()
    }

    /// 比較バーのスライダーの帯（track）の上で左ボタンを押した。押した位置へ動かし、ドラッグを
    /// 始める。パンとスワイプの境界線のドラッグは終える（画像領域の外で離すと残ることがあるため）。
    pub(super) fn slider_down(
        &mut self,
        position: Point<Pixels>,
        track: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.drag = None;
        if let Some(session) = &mut self.compare {
            session.split_drag = false;
            session.slider_drag = true;
        }
        self.slide_to(position, track, window, cx);
    }

    /// ウィンドウの上でマウスを動かした。スライダーのドラッグ中なら、カーソルが帯やバーの外に
    /// あっても横の位置を追う。ボタンを離していれば（draggingがfalse）、または設定画面・情報画面・
    /// メニューが開いていれば、ドラッグを終える。追ったらtrue（ほかの要素へ渡さない）。
    pub(super) fn slider_move(
        &mut self,
        position: Point<Pixels>,
        dragging: bool,
        track: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self
            .compare
            .as_ref()
            .is_some_and(|session| session.slider_drag)
        {
            return false;
        }
        let covered =
            self.settings_draft.is_some() || self.info_visible || self.active_menu.is_some();
        if !dragging || covered {
            self.slider_up();
            return false;
        }
        self.slide_to(position, track, window, cx);
        true
    }

    /// スライダーを、帯（track）の上の横の位置に当たる値にする。
    fn slide_to(
        &mut self,
        position: Point<Pixels>,
        track: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let fraction = compare::slider_fraction(
            f32::from(position.x - track.left()),
            f32::from(track.size.width),
        );
        self.command(Command::CompareSlide(fraction), window, cx);
    }

    /// ボタンを離したら、スライダーのドラッグを終える。
    pub(super) fn slider_up(&mut self) {
        if let Some(session) = &mut self.compare {
            session.slider_drag = false;
        }
    }

    /// 比較中の画像領域。全メンバーの表示用リサイズを準備するので（画像を退役させることが
    /// ある）、`render` の退役の処理より前に呼ぶ。
    pub(super) fn compare_content(
        &mut self,
        area: [f32; 2],
        device_scale: f32,
    ) -> Option<AnyElement> {
        let session = self.compare.as_mut()?;
        let frame = session.frame();
        let pane = session.pane(area);
        session.view.clamp(frame, pane);
        let scale = session.view.scale(frame, pane);
        let algorithm = if scale * device_scale < 1. {
            self.settings.shrink_algorithm
        } else {
            self.settings.enlarge_algorithm
        };
        // 補間の上限は、メンバーと差分マップの拡大で等分する。
        let limits = resample::Limits {
            bytes: self.budget.resample / (session.members.len() as u64 + 1),
            side: self.texture_side,
        };
        // 表示寸法（物理画素）。位置も物理画素へ丸め、GPUでの再補間を避ける。
        let physical = |side: f32| (side * scale * device_scale).round().max(1.);
        // 枠の左上。全メンバーをここへ同じ倍率で置き、画素を1対1に対応させる。
        let origin = [0, 1].map(|axis| {
            let offset = (pane[axis] - physical(frame[axis]) / device_scale) / 2.;
            ((offset + session.view.pan[axis]) * device_scale).round() / device_scale
        });
        // 隠れているメンバーも毎フレーム準備し、切り替えたときに補間を待たせない。
        let mut images = Vec::with_capacity(session.members.len());
        for (index, member) in session.members.iter_mut().enumerate() {
            let target = member.size.map(|side| physical(side as f32) as u32);
            // テクスチャに載らない元の画像は、逼迫の段階2でも縮める（元の画像は描けない）。
            let scaled = if self.pressure_level < 2
                || resample::exceeds(std::slice::from_ref(&member.image), limits.side)
            {
                member.resampling.prepare(
                    std::slice::from_ref(&member.image),
                    target,
                    algorithm,
                    limits,
                    None,
                    &mut self.retired,
                )
            } else {
                member
                    .resampling
                    .disable(algorithm != resample::Algorithm::Gpu, &mut self.retired);
                None
            };
            // 縮めた画像を待っている間は何も描かない。
            let image = match scaled {
                Some(scaled) => Some(scaled[0].clone()),
                None if member.resampling.reduced.is_some() => None,
                None => Some(member.image.clone()),
            };
            // 差分マップの表示では、現在の画像を灰色にして下地に敷く。
            let grayscale = session.layout == compare::Layout::Difference && index == 1;
            // 元の画像がテクスチャに載らず、縮めた画像より大きく表示するなら、元の画像の小片で
            // 描く（通常の表示と同じ規則。逼迫の段階2は縮めた画像だけ）。
            let tiled = member.resampling.reduced_size().filter(|reduced| {
                self.pressure_level < 2 && (target[0] > reduced[0] || target[1] > reduced[1])
            });
            let drawing = if tiled.is_some() {
                let retiring = self.retired.len();
                let view = member.tiles.prepare(
                    &member.image,
                    limits.side,
                    limits.bytes,
                    &mut self.retired,
                );
                // 元の画像・格子が替わって小片を手放したなら、台帳を直す。
                self.live_dirty |= self.retired.len() > retiring;
                gpu_limit::tiled(view, image, grayscale, self.unshown.clone())
            } else {
                if member.tiles.active() {
                    member.tiles.clear(&mut self.retired);
                    self.live_dirty = true;
                }
                // 範囲いっぱいに描く（`img` の既定のContainは、丸め誤差で1画素未満の縮小と
                // 中央寄せを入れる）。
                gpu_limit::picture(image, 0, grayscale, self.unshown.clone())
            };
            images.push(
                drawing
                    .absolute()
                    .left(px(origin[0]))
                    .top(px(origin[1]))
                    .w(px(target[0] as f32 / device_scale))
                    .h(px(target[1] as f32 / device_scale)),
            );
        }
        // 差分マップの拡大は差分マップの表示でだけ使う。ほかの表示方法では手放す。
        if session.layout != compare::Layout::Difference {
            let held = session.map.resampling.ready_images().next().is_some();
            session.map.resampling.disable(false, &mut self.retired);
            self.live_dirty |= held;
        }
        let content = div()
            .absolute()
            .left_0()
            .top_0()
            .w(px(area[0]))
            .h(px(area[1]));
        Some(match session.layout {
            compare::Layout::Toggle => content
                .child(images.swap_remove(session.shown))
                .child(badge(session.members[session.shown].role.label()).left(px(6.)))
                .into_any_element(),
            compare::Layout::SideBySide => {
                // ペインの左端も物理画素へ丸める。画像はペインの中で同じ位置に置くので、
                // どのペインでも同じ画素が同じ場所に来る。
                let count = images.len() as f32;
                let edge = |index: usize| {
                    (area[0] * index as f32 / count * device_scale).round() / device_scale
                };
                let panes = images.into_iter().zip(&session.members).enumerate();
                content
                    .children(panes.map(|(index, (image, member))| {
                        div()
                            .absolute()
                            .left(px(edge(index)))
                            .top_0()
                            .w(px(edge(index + 1) - edge(index)))
                            .h(px(area[1]))
                            .overflow_hidden()
                            .child(image)
                            .child(badge(member.role.label()).left(px(6.)))
                            // ペインの間の区切り線。
                            .when(index > 0, |pane| {
                                pane.child(
                                    div()
                                        .absolute()
                                        .left_0()
                                        .top_0()
                                        .w(px(1.))
                                        .h(px(area[1]))
                                        .bg(rgb(0x4a5466)),
                                )
                            })
                    }))
                    .into_any_element()
            }
            // 差分画像がある組でも、スワイプと重ねる表示は基準と現在の2枚を使う。
            compare::Layout::Swipe => {
                let mut images = images.into_iter();
                let (baseline, current) = (images.next()?, images.next()?);
                let boundary = (session.split * area[0] * device_scale).round() / device_scale;
                let bar = |left: f32, width: f32, color: u32| {
                    div()
                        .absolute()
                        .left(px(left))
                        .top_0()
                        .w(px(width))
                        .h(px(area[1]))
                        .bg(rgb(color))
                };
                content
                    // 現在を全面に描き、原点が同じラッパーで基準を境界まで切り抜く。2枚の位置が
                    // 同じ親・同じ値になるので、物理画素への丸めがずれない。
                    .child(current)
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .w(px(boundary))
                            .h(px(area[1]))
                            .overflow_hidden()
                            .child(baseline),
                    )
                    // 境界線は明暗の2本にして、どの色の画像の上でも見えるようにする。
                    .child(bar(boundary - 1., 1., 0x20242b))
                    .child(bar(boundary, 1., 0xe3e6ec))
                    .child(
                        div()
                            .absolute()
                            .left(px(boundary - 5.))
                            .top(px(area[1] / 2. - 16.))
                            .w(px(10.))
                            .h(px(32.))
                            .rounded_sm()
                            .bg(rgb(0xe3e6ec))
                            .border_1()
                            .border_color(rgb(0x20242b)),
                    )
                    // 境界線をつかめる範囲では、カーソルを左右の矢印にする。
                    .child(
                        bar(boundary - compare::SPLIT_GRAB, compare::SPLIT_GRAB * 2., 0)
                            .bg(transparent_black())
                            .cursor_col_resize(),
                    )
                    .child(badge(compare::Role::Baseline.label()).left(px(6.)))
                    .child(badge(compare::Role::Current.label()).right(px(6.)))
                    .into_any_element()
            }
            compare::Layout::Overlay => {
                let mut images = images.into_iter();
                let (baseline, current) = (images.next()?, images.next()?);
                let percent = i18n::compare_percent(session.opacity);
                content
                    .child(baseline)
                    .child(current.opacity(session.opacity))
                    .child(badge(tr!("compare-overlay-label", percent = percent)).left(px(6.)))
                    .into_any_element()
            }
            compare::Layout::Difference => {
                let current = images.swap_remove(1).opacity(DIFFERENCE_BACKDROP);
                let field = [session.field.width, session.field.height];
                // Fieldの表示寸法（物理画素）。差分マップは、これとFieldの寸法の小さい方で作る
                // （縮小は最大値で間引くので、1画素の差も消えない）。GPUのテクスチャの1辺を
                // 超えるなら、縦横比を保って収まる寸法で作り、GPUで引き伸ばす。
                let shown = field.map(|side| physical(side as f32) as u32);
                let wanted = [shown[0].min(field[0]), shown[1].min(field[1])];
                let fit = (limits.side as f32 / wanted[0].max(1) as f32)
                    .min(limits.side as f32 / wanted[1].max(1) as f32)
                    .min(1.);
                session.map.want(compare::MapKey {
                    size: wanted.map(|side| ((side as f32 * fit) as u32).max(1)),
                    threshold: session.threshold,
                });
                let map = session.map.image().cloned().map(|image| {
                    // Fieldの寸法で作った画像をFieldより大きく表示するときは、最近傍で拡大した
                    // 画像を使う。
                    let size = image.size(0);
                    let enlarged = [u32::from(size.width), u32::from(size.height)] == field
                        && (shown[0] > field[0] || shown[1] > field[1]);
                    let scaled = if !enlarged {
                        session.map.resampling.disable(false, &mut self.retired);
                        None
                    } else if self.pressure_level < 2 {
                        session.map.resampling.prepare(
                            std::slice::from_ref(&image),
                            shown,
                            resample::Algorithm::Nearest,
                            limits,
                            None,
                            &mut self.retired,
                        )
                    } else {
                        session.map.resampling.disable(true, &mut self.retired);
                        None
                    };
                    // 作り直す前の寸法の画像は、届くまで引き伸ばして表示する。
                    let image = scaled.map_or(image, |scaled| scaled[0].clone());
                    gpu_limit::picture(Some(image), 0, false, self.unshown.clone())
                        .absolute()
                        .left(px(origin[0]))
                        .top(px(origin[1]))
                        .w(px(shown[0] as f32 / device_scale))
                        .h(px(shown[1] as f32 / device_scale))
                });
                // 枠の位置は、差分マップの表示と同じ倍率でFieldの画素から求め、物理画素へ丸める。
                let factor =
                    [0, 1].map(|axis| shown[axis] as f32 / device_scale / field[axis] as f32);
                let snap = |value: f32| (value * device_scale).round() / device_scale;
                let edges = |axis: usize, start: u32, length: u32| {
                    let mut low = origin[axis] + start as f32 * factor[axis] - OUTLINE_MARGIN;
                    let mut high =
                        origin[axis] + (start + length) as f32 * factor[axis] + OUTLINE_MARGIN;
                    let short = OUTLINE_MIN - (high - low);
                    if short > 0. {
                        low -= short / 2.;
                        high += short / 2.;
                    }
                    (snap(low), snap(high))
                };
                let regions = session.map.regions().flatten().unwrap_or_default();
                let outlines = regions.iter().map(|&[x, y, width, height]| {
                    let (left, right) = edges(0, x, width);
                    let (top, bottom) = edges(1, y, height);
                    div()
                        .absolute()
                        .left(px(left))
                        .top(px(top))
                        .w(px(right - left))
                        .h(px(bottom - top))
                        .border_2()
                        .border_color(rgb(0xff00ff))
                });
                content
                    .child(current)
                    .children(map)
                    .children(outlines)
                    .into_any_element()
            }
        })
    }

    /// 差分マップの作り直しが必要なら、背景で作る。作成は比較の世代が進むか、差分マップの新しい
    /// 要求に置き換えると中止する。結果は、今のセッションの不一致度から作ったもので、キーが今の
    /// 表示に合うときだけ反映する（`DiffMap::accept`）。比較の世代は中止にだけ使い、読み直しを
    /// 始めた後に作り終えた同じ組の結果も反映する。
    pub(super) fn request_diff_map(&mut self, cx: &mut Context<Self>) {
        let Some(session) = &mut self.compare else {
            return;
        };
        let Some(request) = session.map.due(&session.field) else {
            return;
        };
        let (field, map_generation) = (request.field.clone(), request.generation);
        let generation = self.compare_generation.load(Ordering::Relaxed);
        let active = self.compare_generation.clone();
        let task = cx.background_executor().spawn(async move {
            compare::draw_map(request, || active.load(Ordering::Relaxed) != generation)
        });
        cx.spawn(async move |viewer, cx| {
            let drawn = task.await;
            let _ = viewer.update(cx, |this, cx| {
                let Some(session) = this
                    .compare
                    .as_mut()
                    .filter(|session| Arc::ptr_eq(&session.field, &field))
                else {
                    return;
                };
                match drawn {
                    Some(drawn) => {
                        let threshold = session.threshold;
                        if session
                            .map
                            .accept(drawn, &field, threshold, &mut this.retired)
                        {
                            this.live_dirty = true;
                            cx.notify();
                        }
                    }
                    // 中止された。読み直しを始めて比較の世代が進んだが、まだ同じ組を表示している
                    // （読み直しの失敗を含む）なら送り直す。新しい要求に置き換えた場合は何もしない。
                    None => session.map.retry(map_generation),
                }
            });
        })
        .detach();
    }

    /// 比較中のステータスバー（読み取り値）。表示方法と調整値は比較バーに出す。
    pub(super) fn compare_status(&self, area: [f32; 2]) -> Option<String> {
        let session = self.compare.as_ref()?;
        let frame = session.frame();
        let (baseline, current) = (&session.members[0], &session.members[1]);
        let name = |member: &compare::Member| compare::file_name(&member.path);
        // 差分の画素数は、差分マップではしきい値を超える数、ほかの表示方法ではしきい値0での数。
        let difference = session.layout == Layout::Difference;
        let threshold = if difference { session.threshold } else { 0 };
        Some(i18n::compare_status(i18n::CompareStatus {
            frame,
            percent: session.view.scale(frame, session.pane(area)) * 100.,
            fit: session.view.fit,
            differing: session.field.differing(threshold),
            total: session.field.total(),
            threshold,
            max: session.field.max(),
            omitted: difference && matches!(session.map.regions(), Some(None)),
            sizes: (baseline.size != current.size).then_some([baseline.size, current.size]),
            baseline: &name(baseline),
            current: &name(current),
            diff: session.members.get(2).map(name).as_deref(),
        }))
    }
}
