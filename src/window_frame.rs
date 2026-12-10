//! クライアント側のウィンドウ装飾。サーバー側装飾（xdg-decoration）を提供しないWaylandの
//! コンポジター（GNOMEのMutterなど）では、GPUIはタイトルバーも枠も描かない。その場合だけ、
//! メニューバーの右端に最小化・最大化・閉じるボタンを、空き部分に移動用の領域を置き、
//! ウィンドウの縁でリサイズを始める。サーバー側装飾が得られる環境では何も描かない。

use crate::Viewer;
use crate::menu_ui::HEIGHT;
use gpui::{prelude::*, *};

/// 操作ボタン1つの幅。
const BUTTON_WIDTH: f32 = 40.;
/// リサイズを受け付ける縁の幅と、角として扱う範囲。
const EDGE: f32 = 5.;
const CORNER: f32 = 8.;
/// ボタンの記号の大きさ（正方形の一辺）。
const GLYPH: f32 = 10.;

#[derive(Clone, Copy)]
enum Control {
    Minimize,
    Maximize,
    Close,
}

/// 開くウィンドウに要求する装飾。GPUI 0.2.2は未指定ならサーバー側装飾を要求し、コンポジターが
/// xdg-decorationを提供しなくても `Decorations::Server` を返し続けた（タイトルバーは誰も描かない）。
/// Waylandで装飾マネージャーが見つからない場合だけ、クライアント側装飾を要求する。GPUI 0.3.0は
/// 装飾マネージャーが無ければ自分でクライアント側装飾に戻るが、この確認は残している。
pub fn requested_decorations(cx: &App) -> Option<WindowDecorations> {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    if cx.compositor_name() == "Wayland" && matches!(server_decorations(), Ok(false)) {
        return Some(WindowDecorations::Client);
    }
    let _ = cx;
    None
}

/// Waylandのレジストリに `zxdg_decoration_manager_v1` があるか。GPUIとは別の短い接続で調べる。
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn server_decorations() -> Result<bool, Box<dyn std::error::Error>> {
    use wayland_client::{
        Connection, Dispatch, QueueHandle,
        globals::{GlobalListContents, registry_queue_init},
        protocol::wl_registry::{self, WlRegistry},
    };
    struct Registry;
    impl Dispatch<WlRegistry, GlobalListContents> for Registry {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }
    let connection = Connection::connect_to_env()?;
    let (globals, _queue) = registry_queue_init::<Registry>(&connection)?;
    Ok(globals.contents().with_list(|list| {
        list.iter()
            .any(|global| global.interface == "zxdg_decoration_manager_v1")
    }))
}

/// クライアント側装飾が必要な場合のタイリング（最大化・全画面・端への吸着）の状態。
fn client_tiling(window: &Window) -> Option<Tiling> {
    match window.window_decorations() {
        Decorations::Client { tiling } => Some(tiling),
        Decorations::Server => None,
    }
}

impl Viewer {
    /// メニューバーの見出しの右側に置く、移動用の領域と操作ボタン。
    pub(super) fn title_controls(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        client_tiling(window)?;
        let supported = window.window_controls();
        let drag = div()
            .id("window-drag")
            .flex_1()
            .h_full()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.title_drag = true),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.title_drag = false),
            )
            .on_mouse_down_out(cx.listener(|this, _, _, _| this.title_drag = false))
            // 押しただけで移動を始めると、コンポジターがポインターを掴んでダブルクリックが届かない。
            // 押したまま動かしたときに移動を始める。
            .on_mouse_move(cx.listener(|this, _, window, _| {
                if this.title_drag {
                    this.title_drag = false;
                    window.start_window_move();
                }
            }))
            .on_click(|event, window, _| {
                if event.click_count() == 2 {
                    window.zoom_window();
                }
            })
            .when(supported.window_menu, |drag| {
                drag.on_mouse_down(MouseButton::Right, |event, window, cx| {
                    cx.stop_propagation();
                    window.show_window_menu(event.position);
                })
            });
        let controls = [
            (Control::Minimize, supported.minimize),
            (Control::Maximize, supported.maximize),
            (Control::Close, true),
        ];
        Some(
            div()
                .flex_1()
                .h_full()
                .flex()
                .child(drag)
                .children(
                    controls
                        .into_iter()
                        .filter(|(_, supported)| *supported)
                        .map(|(control, _)| control_button(control, window.is_maximized())),
                )
                .into_any_element(),
        )
    }

    /// ウィンドウの縁と角に重ねるリサイズ用の領域。最大化・全画面・吸着した辺には置かない。
    pub(super) fn resize_edges(&self, window: &Window) -> Option<AnyElement> {
        let tiling = client_tiling(window)?;
        if window.is_maximized() || window.is_fullscreen() || tiling.is_tiled() {
            return None;
        }
        let edges = [
            (ResizeEdge::Top, !tiling.top),
            (ResizeEdge::Bottom, !tiling.bottom),
            (ResizeEdge::Left, !tiling.left),
            (ResizeEdge::Right, !tiling.right),
            (ResizeEdge::TopLeft, !(tiling.top || tiling.left)),
            (ResizeEdge::TopRight, !(tiling.top || tiling.right)),
            (ResizeEdge::BottomLeft, !(tiling.bottom || tiling.left)),
            (ResizeEdge::BottomRight, !(tiling.bottom || tiling.right)),
        ];
        Some(
            div()
                .absolute()
                .size_full()
                .top_0()
                .left_0()
                .children(
                    edges
                        .into_iter()
                        .filter(|(_, enabled)| *enabled)
                        .map(|(edge, _)| resize_handle(edge)),
                )
                .into_any_element(),
        )
    }
}

fn control_button(control: Control, maximized: bool) -> AnyElement {
    let (id, hover) = match control {
        Control::Minimize => ("window-minimize", 0x404b60),
        Control::Maximize => ("window-maximize", 0x404b60),
        Control::Close => ("window-close", 0xc42b1c),
    };
    div()
        .id(id)
        .w(px(BUTTON_WIDTH))
        .h(px(HEIGHT))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .hover(move |style| style.bg(rgb(hover)))
        // 移動用の領域・メニューバーへ押下を渡さない。
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, window, _| match control {
            Control::Minimize => window.minimize_window(),
            Control::Maximize => window.zoom_window(),
            // ウィンドウを閉じると、Viewerの解放時に状態を保存し、最後のウィンドウなら終了する。
            Control::Close => window.remove_window(),
        })
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, _| paint_glyph(control, maximized, bounds, window),
            )
            .size(px(GLYPH)),
        )
        .into_any_element()
}

/// ボタンの記号を線で描く。フォントに記号の字形があるとは限らないため。
fn paint_glyph(control: Control, maximized: bool, bounds: Bounds<Pixels>, window: &mut Window) {
    let color = rgb(0xe3e6ec);
    let at = |x: f32, y: f32| bounds.origin + point(px(x), px(y));
    let line = |window: &mut Window, from: Point<Pixels>, to: Point<Pixels>| {
        let mut builder = PathBuilder::stroke(px(1.));
        builder.move_to(from);
        builder.line_to(to);
        if let Ok(path) = builder.build() {
            window.paint_path(path, color);
        }
    };
    let square = |window: &mut Window, origin: Point<Pixels>, side: f32| {
        window.paint_quad(
            outline(
                Bounds::new(origin, size(px(side), px(side))),
                transparent_black(),
                BorderStyle::Solid,
            )
            .border_widths(px(1.))
            .border_color(color),
        );
    };
    let g = GLYPH;
    match control {
        Control::Minimize => line(window, at(0., g / 2.), at(g, g / 2.)),
        Control::Maximize if maximized => {
            // 元に戻す：重なった2つの四角。
            square(window, at(0., 2.), g - 2.);
            line(window, at(2., 0.), at(g, 0.));
            line(window, at(g, 0.), at(g, g - 2.));
        }
        Control::Maximize => square(window, at(0., 0.), g),
        Control::Close => {
            line(window, at(0., 0.), at(g, g));
            line(window, at(g, 0.), at(0., g));
        }
    }
}

fn resize_handle(edge: ResizeEdge) -> AnyElement {
    let (id, cursor) = match edge {
        ResizeEdge::Top => ("resize-top", CursorStyle::ResizeUpDown),
        ResizeEdge::Bottom => ("resize-bottom", CursorStyle::ResizeUpDown),
        ResizeEdge::Left => ("resize-left", CursorStyle::ResizeLeftRight),
        ResizeEdge::Right => ("resize-right", CursorStyle::ResizeLeftRight),
        ResizeEdge::TopLeft => ("resize-top-left", CursorStyle::ResizeUpLeftDownRight),
        ResizeEdge::BottomRight => ("resize-bottom-right", CursorStyle::ResizeUpLeftDownRight),
        ResizeEdge::TopRight => ("resize-top-right", CursorStyle::ResizeUpRightDownLeft),
        ResizeEdge::BottomLeft => ("resize-bottom-left", CursorStyle::ResizeUpRightDownLeft),
    };
    let handle = div().id(id).absolute().cursor(cursor).occlude();
    let handle = match edge {
        ResizeEdge::Top => handle
            .top_0()
            .left(px(CORNER))
            .right(px(CORNER))
            .h(px(EDGE)),
        ResizeEdge::Bottom => handle
            .bottom_0()
            .left(px(CORNER))
            .right(px(CORNER))
            .h(px(EDGE)),
        ResizeEdge::Left => handle
            .left_0()
            .top(px(CORNER))
            .bottom(px(CORNER))
            .w(px(EDGE)),
        ResizeEdge::Right => handle
            .right_0()
            .top(px(CORNER))
            .bottom(px(CORNER))
            .w(px(EDGE)),
        ResizeEdge::TopLeft => handle.top_0().left_0().size(px(CORNER)),
        ResizeEdge::TopRight => handle.top_0().right_0().size(px(CORNER)),
        ResizeEdge::BottomLeft => handle.bottom_0().left_0().size(px(CORNER)),
        ResizeEdge::BottomRight => handle.bottom_0().right_0().size(px(CORNER)),
    };
    handle
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            cx.stop_propagation();
            window.start_window_resize(edge);
        })
        .into_any_element()
}
