//! 比較モードの描画・キー・コマンドの振り分け。状態は `compare::Session` が持ち、
//! 入る・出る・読み直す処理はViewer（main.rs）にある。

use crate::i18n::{self, tr};
use crate::{Command, Viewer, compare, resample};
use gpui::{prelude::*, *};
use std::sync::{Arc, atomic::Ordering};

/// 差分マップの下に敷く、無彩色にした現在の不透明度。
const DIFFERENCE_BACKDROP: f32 = 0.35;

/// 差分の枠の、表示上の最小の辺（論理ピクセル）。1画素の差も見つけられるようにする。
const OUTLINE_MIN: f32 = 8.;

/// 差分の枠と、囲む差分画素の間の余白（論理ピクセル）。枠が差分画素を隠さないようにする。
const OUTLINE_MARGIN: f32 = 3.;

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
        let width = Self::area(window)[0];
        self.compare
            .as_mut()
            .is_some_and(|session| session.grab_split(f32::from(event.position.x), width))
    }

    /// 比較中のドラッグ。境界のドラッグ中なら境界を動かし、trueを返す。
    pub(super) fn compare_mouse_move(&mut self, event: &MouseMoveEvent, window: &Window) -> bool {
        let width = Self::area(window)[0];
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
                self.compare_layout = layout;
            }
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
        let limit = self.budget.resample / (session.members.len() as u64 + 1);
        // 表示寸法（物理画素）。位置も物理画素へ丸め、GPUでの再補間を避ける。
        let physical = |side: f32| (side * scale * device_scale).round().max(1.);
        // 枠の左上。全メンバーをここへ同じ倍率で置き、画素を1対1に対応させる。
        let origin = [0, 1].map(|axis| {
            let offset = (pane[axis] - physical(frame[axis]) / device_scale) / 2.;
            ((offset + session.view.pan[axis]) * device_scale).round() / device_scale
        });
        // 隠れているメンバーも毎フレーム準備し、切り替えたときに補間を待たせない。
        let mut images = Vec::with_capacity(session.members.len());
        for member in &mut session.members {
            let target = member.size.map(|side| physical(side as f32) as u32);
            let scaled = if self.pressure_level < 2 {
                member.resampling.prepare(
                    std::slice::from_ref(&member.image),
                    target,
                    algorithm,
                    limit,
                    None,
                    &mut self.retired,
                )
            } else {
                member
                    .resampling
                    .disable(algorithm != resample::Algorithm::Gpu, &mut self.retired);
                None
            };
            let image = scaled.map_or_else(|| member.image.clone(), |scaled| scaled[0].clone());
            images.push(
                // 既定のContainは、丸め誤差で1画素未満の縮小と中央寄せを入れる。IDは付けない
                // （同じ親に同じIDを並べると状態を共有する）。
                img(image)
                    .object_fit(ObjectFit::Fill)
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
                let percent = i18n::compare_opacity(session.opacity);
                content
                    .child(baseline)
                    .child(current.opacity(session.opacity))
                    .child(badge(tr!("compare-overlay-label", percent = percent)).left(px(6.)))
                    .into_any_element()
            }
            compare::Layout::Difference => {
                let current = images
                    .swap_remove(1)
                    .grayscale(true)
                    .opacity(DIFFERENCE_BACKDROP);
                let field = [session.field.width, session.field.height];
                // Fieldの表示寸法（物理画素）。差分マップは、これとFieldの寸法の小さい方で作る
                // （縮小は最大値で間引くので、1画素の差も消えない）。
                let shown = field.map(|side| physical(side as f32) as u32);
                session.map.want(compare::MapKey {
                    size: [shown[0].min(field[0]), shown[1].min(field[1])],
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
                            limit,
                            None,
                            &mut self.retired,
                        )
                    } else {
                        session.map.resampling.disable(true, &mut self.retired);
                        None
                    };
                    // 作り直す前の寸法の画像は、届くまで引き伸ばして表示する。
                    img(scaled.map_or(image, |scaled| scaled[0].clone()))
                        .object_fit(ObjectFit::Fill)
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

    /// 比較中のステータスバー。
    pub(super) fn compare_status(&self, area: [f32; 2]) -> Option<String> {
        let session = self.compare.as_ref()?;
        let frame = session.frame();
        let (baseline, current) = (&session.members[0], &session.members[1]);
        let name = |member: &compare::Member| compare::file_name(&member.path);
        let shown = session.members[session.shown].role.label();
        let threshold = match session.layout {
            compare::Layout::Difference => session.threshold,
            _ => 0,
        };
        Some(i18n::compare_status(i18n::CompareStatus {
            layout: &session.layout.label(),
            frame,
            percent: session.view.scale(frame, session.pane(area)) * 100.,
            fit: session.view.fit,
            adjustment: match session.layout {
                compare::Layout::Toggle => i18n::CompareAdjustment::Shown(&shown),
                compare::Layout::SideBySide => i18n::CompareAdjustment::None,
                compare::Layout::Swipe => i18n::CompareAdjustment::Split(session.split),
                compare::Layout::Overlay => i18n::CompareAdjustment::Opacity(session.opacity),
                compare::Layout::Difference => i18n::CompareAdjustment::Threshold {
                    threshold,
                    max: session.field.max(),
                    omitted: matches!(session.map.regions(), Some(None)),
                },
            },
            differing: session.field.differing(threshold),
            total: session.field.total(),
            sizes: (baseline.size != current.size).then_some([baseline.size, current.size]),
            baseline: &name(baseline),
            current: &name(current),
            diff: session.members.get(2).map(name).as_deref(),
        }))
    }
}
