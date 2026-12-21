//! 通常時のウィンドウの大きさ・位置と最大化の有無を、利用者が編集する設定とは
//! 別のファイルに保存する。
use gpui::{Bounds, Pixels, point, px, size};
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::Path};

/// GPUIがX11で指定した初期位置は、ウィンドウマネージャーの自動配置で上書きされることがある。
/// そのため表示後に、通常のアプリケーションとしてEWMHの移動要求を送る。Waylandでは使わない。
pub fn restore_position(window: &gpui::Window, origin: gpui::Point<Pixels>) -> Result<(), String> {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        use x11rb::{
            connection::Connection,
            protocol::xproto::{AtomEnum, ClientMessageEvent, ConnectionExt, EventMask},
        };
        let send = || -> Result<(), Box<dyn std::error::Error>> {
            let (connection, screen) = x11rb::connect(None)?;
            let root = connection.setup().roots[screen].root;
            // GPUI 0.2.2はX11のraw window handleを実装していなかった（0.3.0では実装されたが、
            // この探索は変えていない）。Nagameは1プロセス1ウィンドウなので、PIDで自分の
            // クライアントだけを特定する。
            let clients = connection
                .intern_atom(false, b"_NET_CLIENT_LIST")?
                .reply()?
                .atom;
            let pid = connection.intern_atom(false, b"_NET_WM_PID")?.reply()?.atom;
            let mut windows = connection
                .get_property(false, root, clients, AtomEnum::WINDOW, 0, 4096)?
                .reply()?
                .value32()
                .map(|values| values.collect::<Vec<_>>())
                .unwrap_or_default();
            if windows.is_empty() {
                windows = connection.query_tree(root)?.reply()?.children;
            }
            let mut id = None;
            for candidate in windows {
                if let Ok(reply) = connection
                    .get_property(false, candidate, pid, AtomEnum::CARDINAL, 0, 1)?
                    .reply()
                    && reply.value32().and_then(|mut values| values.next())
                        == Some(std::process::id())
                {
                    id = Some(candidate);
                    break;
                }
            }
            let id = id.ok_or_else(|| crate::tr!("window-state-x11-not-found"))?;
            let atom = connection
                .intern_atom(false, b"_NET_MOVERESIZE_WINDOW")?
                .reply()?
                .atom;
            let scale = window.scale_factor();
            // StaticGravity、x/yを指定、要求元はアプリケーション。最終的な位置はウィンドウ
            // マネージャーが決める。ページャーの権限やコンポジター固有の規則は使わない。
            let flags = 10 | (1 << 8) | (1 << 9) | (1 << 12);
            let event = ClientMessageEvent::new(
                32,
                id,
                atom,
                [
                    flags,
                    (f32::from(origin.x) * scale).round() as i32 as u32,
                    (f32::from(origin.y) * scale).round() as i32 as u32,
                    0,
                    0,
                ],
            );
            connection
                .send_event(
                    false,
                    root,
                    EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                    event,
                )?
                .check()?;
            connection.flush()?;
            Ok(())
        };
        send().map_err(|error| error.to_string())?;
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    let _ = (window, origin);
    Ok(())
}

/// Waylandの各出力の論理の矩形（`xdg_output` の位置と大きさ。論理ピクセル）。GPUIとは別の短い
/// 接続で読む。xdg-outputが無い・読めない・矩形が1つも無ければNone（理由は `NAGAME_PROFILE` で
/// 標準エラーへ出す）。
///
/// GPUI 0.3.0の画面の大きさ（`cx.displays()`）は、出力のモード（物理の画素）を整数の
/// `wl_output.scale` で割ったものなので、分数の拡大率では本当の論理の大きさより小さくなる
/// （KWinは125%の出力に `scale` 2を送るので、3840×2160の画面が1920×1080になる）。窓の大きさを
/// 画面に収めるときは、こちらを使う。
pub fn wayland_displays() -> Option<Vec<Bounds<Pixels>>> {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    {
        use wayland_client::{
            Connection, Dispatch, QueueHandle, delegate_noop,
            globals::{GlobalListContents, registry_queue_init},
            protocol::{
                wl_output::WlOutput,
                wl_registry::{self, WlRegistry},
            },
        };
        use wayland_protocols::xdg::xdg_output::zv1::client::{
            zxdg_output_manager_v1::ZxdgOutputManagerV1,
            zxdg_output_v1::{self, ZxdgOutputV1},
        };
        /// 出力ごとの論理の位置と大きさ（届いたものだけ）。
        struct Outputs(Vec<Logical>);
        delegate_noop!(Outputs: ignore WlOutput);
        delegate_noop!(Outputs: ignore ZxdgOutputManagerV1);
        impl Dispatch<WlRegistry, GlobalListContents> for Outputs {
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
        impl Dispatch<ZxdgOutputV1, usize> for Outputs {
            fn event(
                outputs: &mut Self,
                _: &ZxdgOutputV1,
                event: zxdg_output_v1::Event,
                index: &usize,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                let Some(output) = outputs.0.get_mut(*index) else {
                    return;
                };
                match event {
                    zxdg_output_v1::Event::LogicalPosition { x, y } => {
                        output.position = Some([x, y]);
                    }
                    zxdg_output_v1::Event::LogicalSize { width, height } => {
                        output.size = Some([width, height]);
                    }
                    _ => {}
                }
            }
        }
        let read = || -> Result<Vec<Logical>, Box<dyn std::error::Error>> {
            let connection = Connection::connect_to_env()?;
            let (globals, mut queue) = registry_queue_init::<Outputs>(&connection)?;
            let handle = queue.handle();
            let manager: ZxdgOutputManagerV1 = globals.bind(&handle, 1..=3, ())?;
            let outputs: Vec<WlOutput> = globals.contents().with_list(|list| {
                list.iter()
                    .filter(|global| global.interface == "wl_output")
                    .map(|global| globals.registry().bind(global.name, 1, &handle, ()))
                    .collect()
            });
            let mut state = Outputs(vec![Logical::default(); outputs.len()]);
            for (index, output) in outputs.iter().enumerate() {
                manager.get_xdg_output(output, &handle, index);
            }
            // 論理の位置と大きさは、xdg_outputを作った直後に送られる。作ったオブジェクトは、
            // 接続を閉じればコンポジターが片付ける。
            queue.roundtrip(&mut state)?;
            Ok(state.0)
        };
        let displays = match read() {
            Ok(outputs) => logical_bounds(&outputs),
            Err(error) => {
                if std::env::var_os("NAGAME_PROFILE").is_some() {
                    eprintln!("wayland outputs: {error}");
                }
                Vec::new()
            }
        };
        (!displays.is_empty()).then_some(displays)
    }
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    None
}

/// xdg_outputから届いた、1つの出力の論理の位置と大きさ。
#[derive(Clone, Copy, Debug, Default)]
struct Logical {
    position: Option<[i32; 2]>,
    size: Option<[i32; 2]>,
}

/// 位置と大きさの両方が届き、大きさが正の出力の矩形。
fn logical_bounds(outputs: &[Logical]) -> Vec<Bounds<Pixels>> {
    outputs
        .iter()
        .filter_map(|output| {
            let ([x, y], [width, height]) = output.position.zip(output.size)?;
            (width > 0 && height > 0).then(|| {
                Bounds::new(
                    point(px(x as f32), px(y as f32)),
                    size(px(width as f32), px(height as f32)),
                )
            })
        })
        .collect()
}

/// 次回の起動で復元するウィンドウの状態。最大化・全画面の間も、通常時の大きさと位置を保つ。
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WindowState {
    /// 通常時の大きさ（論理ピクセル）。
    pub size: [f32; 2],
    /// ウィンドウのグローバル座標を取得できる環境でだけ記録する（Waylandでは記録しない）。
    pub position: Option<[f32; 2]>,
    pub maximized: bool,
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            size: [1000., 740.],
            position: None,
            maximized: false,
        }
    }
}

impl WindowState {
    pub fn path() -> Result<std::path::PathBuf, String> {
        crate::settings::Settings::path().map(|path| path.with_file_name("window-state.json"))
    }

    /// 読めない・壊れたファイルは既定値に、不正な大きさは既定の大きさに戻す。
    pub fn load(path: &Path) -> Self {
        let mut state: Self = fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        for (value, fallback) in state.size.iter_mut().zip(Self::default().size) {
            if !value.is_finite() || *value <= 0. {
                *value = fallback;
            }
        }
        state.position = state
            .position
            .filter(|position| position.iter().all(|value| value.is_finite()));
        state
    }

    /// 先頭のディスプレイを主ディスプレイとする。モニターの取り外しや拡大率の変更で
    /// ウィンドウが画面外に出ないよう、復元する位置と大きさをディスプレイ内に収める。
    pub fn restored_bounds(
        &self,
        displays: &[Bounds<Pixels>],
        position_supported: bool,
    ) -> Bounds<Pixels> {
        let fallback = Bounds::new(point(px(0.), px(0.)), size(px(1000.), px(740.)));
        let primary = displays.first().copied().unwrap_or(fallback);
        let requested = self
            .size
            .map(|v| if v.is_finite() && v > 0. { v } else { 0. });
        let requested = [
            if requested[0] > 0. {
                requested[0]
            } else {
                1000.
            },
            if requested[1] > 0. {
                requested[1]
            } else {
                740.
            },
        ];
        // Waylandでは、Application::runの開始時点で出力がまだ通知されていないことがある。
        // 最初のconfigureが届いた時点で、コンポジターに大きさを制限させる。
        if displays.is_empty() {
            return Bounds::new(
                point(px(0.), px(0.)),
                size(
                    px(requested[0].clamp(1000., 16384.)),
                    px(requested[1].clamp(300., 16384.)),
                ),
            );
        }
        let position = self
            .position
            .filter(|p| position_supported && p.iter().all(|v| v.is_finite()));
        let mut display = primary;
        // 位置を指定できない環境（Wayland）で主ディスプレイに収まらない大きさなら、収まる最初の
        // ディスプレイ、なければ最も広いディスプレイを基準に大きさを制限する。
        if !position_supported
            && (requested[0] > f32::from(primary.size.width)
                || requested[1] > f32::from(primary.size.height))
        {
            display = displays
                .iter()
                .find(|display| {
                    requested[0] <= f32::from(display.size.width)
                        && requested[1] <= f32::from(display.size.height)
                })
                .or_else(|| {
                    displays.iter().max_by(|a, b| {
                        (f32::from(a.size.width) * f32::from(a.size.height))
                            .total_cmp(&(f32::from(b.size.width) * f32::from(b.size.height)))
                    })
                })
                .copied()
                .unwrap_or(primary);
        }
        let mut overlap = 0.;
        if let Some([x, y]) = position {
            for candidate in displays {
                let width = ((x + requested[0]).min(candidate.right().into())
                    - x.max(candidate.left().into()))
                .max(0.);
                let height = ((y + requested[1]).min(candidate.bottom().into())
                    - y.max(candidate.top().into()))
                .max(0.);
                let area = width * height;
                if area > overlap {
                    display = *candidate;
                    overlap = area;
                }
            }
        }
        let available = [
            f32::from(display.size.width).max(1.),
            f32::from(display.size.height).max(1.),
        ];
        let width = requested[0].clamp(1000_f32.min(available[0]), available[0]);
        let height = requested[1].clamp(300_f32.min(available[1]), available[1]);
        let origin = if let Some([x, y]) = position.filter(|_| overlap > 0.) {
            point(
                px(x.clamp(display.left().into(), f32::from(display.right()) - width)),
                px(y.clamp(display.top().into(), f32::from(display.bottom()) - height)),
            )
        } else {
            point(
                display.left() + px((available[0] - width) / 2.),
                display.top() + px((available[1] - height) / 2.),
            )
        };
        Bounds::new(origin, size(px(width), px(height)))
    }

    /// 現在の状態を記録する。全画面中は何も変えず、最大化中は通常時の大きさと位置を残す。
    pub fn record(
        &mut self,
        bounds: Bounds<Pixels>,
        maximized: bool,
        fullscreen: bool,
        position_supported: bool,
    ) {
        if fullscreen {
            return;
        }
        self.maximized = maximized;
        if maximized {
            return;
        }
        let measured = [f32::from(bounds.size.width), f32::from(bounds.size.height)];
        if measured.iter().all(|v| v.is_finite() && *v > 0.) {
            self.size = measured;
        }
        let origin = [f32::from(bounds.origin.x), f32::from(bounds.origin.y)];
        if position_supported && origin.iter().all(|v| v.is_finite()) {
            self.position = Some(origin);
        }
    }

    /// 一時ファイルに書いてから置き換える。書き込みの失敗で既存のファイルを壊さない。
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let parent = path
            .parent()
            .ok_or_else(|| std::io::Error::other(crate::tr!("window-state-directory-missing")))?;
        fs::create_dir_all(parent)?;
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(std::io::Error::other)?
            .as_nanos();
        let temporary = parent.join(format!(".window-state-{}-{stamp}.tmp", std::process::id()));
        let result = (|| {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)?;
            file.write_all(&serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            fs::rename(&temporary, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temporary);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn bounds(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
    }

    #[test]
    fn restore_handles_monitors_scaling_and_wayland_position_limits() {
        let displays = [
            bounds(0., 0., 1920., 1080.),
            bounds(-1600., 0., 1600., 900.),
        ];
        let mut state = WindowState {
            size: [1100., 600.],
            position: Some([-1500., 60.]),
            maximized: false,
        };
        assert_eq!(
            state.restored_bounds(&displays, true),
            bounds(-1500., 60., 1100., 600.)
        );
        assert_eq!(
            state.restored_bounds(&displays, false),
            bounds(410., 240., 1100., 600.)
        );
        assert_eq!(
            state.restored_bounds(&displays[..1], true),
            bounds(410., 240., 1100., 600.)
        );
        assert_eq!(
            state.restored_bounds(&[], false),
            bounds(0., 0., 1100., 600.)
        );
        assert_eq!(
            state.restored_bounds(&[bounds(0., 0., 800., 600.), displays[0]], false),
            bounds(410., 240., 1100., 600.)
        );
        state.position = Some([1800., 1000.]);
        assert_eq!(
            state.restored_bounds(&displays, true),
            bounds(820., 480., 1100., 600.)
        );
        state.size = [10000., 10000.];
        assert_eq!(
            state.restored_bounds(&[bounds(0., 0., 800., 600.)], true),
            bounds(0., 0., 800., 600.)
        );
        state.size = [f32::NAN, -1.];
        state.position = Some([f32::INFINITY, 0.]);
        assert_eq!(
            state.restored_bounds(&displays, true),
            bounds(460., 170., 1000., 740.)
        );
        // Waylandの分数の拡大率（1920×1080の出力を125%）。GPUIの画面は物理の画素を整数の拡大率2で
        // 割った960×540で、それに収めると縮む。xdg_outputの論理の大きさ（1536×864）なら保つ。
        let wayland = WindowState {
            size: [1100., 620.],
            position: None,
            maximized: false,
        };
        assert_eq!(
            wayland.restored_bounds(&[bounds(0., 0., 1536., 864.)], false),
            bounds(218., 122., 1100., 620.)
        );
        assert_eq!(
            wayland
                .restored_bounds(&[bounds(0., 0., 960., 540.)], false)
                .size,
            size(px(960.), px(540.))
        );
    }

    #[test]
    fn logical_outputs_need_a_position_and_a_positive_size() {
        let outputs = [
            Logical {
                position: Some([0, 0]),
                size: Some([3072, 1728]),
            },
            Logical {
                position: Some([3072, 0]),
                size: Some([1536, 864]),
            },
            // 届かなかった・大きさが0の出力は除く。
            Logical {
                position: None,
                size: Some([800, 600]),
            },
            Logical {
                position: Some([0, 0]),
                size: None,
            },
            Logical {
                position: Some([0, 0]),
                size: Some([0, 600]),
            },
        ];
        assert_eq!(
            logical_bounds(&outputs),
            [bounds(0., 0., 3072., 1728.), bounds(3072., 0., 1536., 864.)]
        );
        assert!(logical_bounds(&[]).is_empty());
    }

    #[test]
    fn normal_geometry_survives_maximize_fullscreen_and_restart() {
        let directory =
            std::env::temp_dir().join(format!("nagame-window-state-{}", std::process::id()));
        let path = directory.join("window-state.json");
        let mut state = WindowState::load(&path);
        state.record(bounds(120., 80., 1100., 600.), false, false, true);
        state.record(bounds(0., 0., 1920., 1080.), true, false, true);
        assert_eq!(state.size, [1100., 600.]);
        assert_eq!(state.position, Some([120., 80.]));
        assert!(state.maximized);
        state.record(bounds(0., 0., 1920., 1080.), false, true, true);
        assert!(state.maximized);
        state.save(&path).unwrap();
        assert_eq!(WindowState::load(&path), state);
        state.record(bounds(0., 0., 1200., 650.), false, false, false);
        assert_eq!(state.position, Some([120., 80.]));
        assert_eq!(state.size, [1200., 650.]);
        assert!(!state.maximized);
        fs::write(&path, b"broken JSON").unwrap();
        assert_eq!(WindowState::load(&path), WindowState::default());
        fs::remove_dir_all(directory).unwrap();
    }
}
