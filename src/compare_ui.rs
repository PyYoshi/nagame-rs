//! 比較モードの描画・キー・コマンドの振り分け。状態は `compare::Session` が持ち、
//! 入る・出る・読み直す処理はViewer（main.rs）にある。

use crate::i18n::{self, tr};
use crate::{Command, Viewer, compare, resample};
use gpui::{prelude::*, *};

/// 画像の役割を示す小さな札。
fn badge(label: String) -> Div {
    div()
        .absolute()
        .top(px(6.))
        .left(px(6.))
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
        // 通知は画像の読み込みでしか消えないので、次の操作で消す。
        if self.notice.take().is_some() {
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

    /// 比較中のコマンドを振り分ける。trueなら処理済みで、通常の処理へ進まない。
    pub(super) fn compare_command(&mut self, command: Command, cx: &mut Context<Self>) -> bool {
        let Some(session) = &mut self.compare else {
            return false;
        };
        self.notice = None;
        match command {
            // 前へ・次へは、表示方法ごとの調整に読み替える。
            Command::Previous => session.adjust(-1),
            Command::Next => session.adjust(1),
            // 次に比較へ入るときも同じ表示方法にする。
            Command::CompareLayout(layout) => {
                session.layout = layout;
                self.compare_layout = layout;
            }
            Command::Reload => self.reload_compare(cx),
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
            // 比較中もそのまま働く。開く操作はダイアログの確定後に `open` が比較を終える。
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
        let limit = self.budget.resample / session.members.len() as u64;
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
        let content = div()
            .absolute()
            .left_0()
            .top_0()
            .w(px(area[0]))
            .h(px(area[1]));
        Some(match session.layout {
            compare::Layout::Toggle => content
                .child(images.swap_remove(session.shown))
                .child(badge(session.members[session.shown].role.label()))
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
                            .child(badge(member.role.label()))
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
        })
    }

    /// 比較中のステータスバー。
    pub(super) fn compare_status(&self, area: [f32; 2]) -> Option<String> {
        let session = self.compare.as_ref()?;
        let frame = session.frame();
        let (baseline, current) = (&session.members[0], &session.members[1]);
        let name = |member: &compare::Member| compare::file_name(&member.path);
        let shown = session.members[session.shown].role.label();
        Some(i18n::compare_status(i18n::CompareStatus {
            layout: &session.layout.label(),
            frame,
            percent: session.view.scale(frame, session.pane(area)) * 100.,
            fit: session.view.fit,
            adjustment: match session.layout {
                compare::Layout::Toggle => i18n::CompareAdjustment::Shown(&shown),
                compare::Layout::SideBySide => i18n::CompareAdjustment::None,
            },
            differing: session.field.differing(0),
            total: session.field.total(),
            sizes: (baseline.size != current.size).then_some([baseline.size, current.size]),
            baseline: &name(baseline),
            current: &name(current),
            diff: session.members.get(2).map(name).as_deref(),
        }))
    }
}
