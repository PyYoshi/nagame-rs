//! Viewerのファイル選択、画像保存・コピー、情報画面。
//! 出力は表示用リサイズ画像を使わず、元解像度のBGRAからRGBAへ戻す。

use crate::i18n::{self, tr};
use crate::{Command, Viewer};
use gpui::{
    AnyElement, Context, PathPromptOptions, RenderImage, div, prelude::*, px, relative, rgb, rgba,
};
use std::{
    io::Cursor,
    path::{Path, PathBuf},
    sync::Arc,
};

/// GIFへ書き出すフレームの出どころ。GIF以外の形式では、`Viewer.image` の先頭フレーム
/// （アニメーションなら最初のコマ）だけを使う。
pub(crate) enum Frames {
    /// 表示中の画像のフレーム（静止画・見開き）。
    Image,
    /// 全フレームを保持したアニメーション。
    Clip(Arc<crate::animation::Clip>),
    /// 全フレームを保持していないアニメーション（1周目のデコード中・逐次デコード中）。
    /// 元ファイルからアニメーションの補助プロセスで順に読み直す（回転、1フレームの展開上限）。
    File {
        helpers: Arc<crate::helpers::Helpers>,
        path: PathBuf,
        turns: u8,
        limit: u64,
    },
}

/// アニメーションの補助プロセスから、保存の読み直しのフレームを順に引く（1回にチャンク1つ分まで。
/// 全フレームを展開した状態では持たない）。種類は「開く」で、再生の引きとは別のデコーダーを使う。
/// 読み直しの間は補助プロセスを使う番人を持つ。
struct Reread<'a> {
    client: &'a nagame_codec::animation::Client,
    _using: crate::animation::Using,
    path: &'a Path,
    turns: u8,
    limit: u64,
    canvas: nagame_codec::animation::Canvas,
    session: nagame_codec::animation::Session,
    position: u64,
    /// 引いたがまだ返していないフレーム。
    frames: std::collections::VecDeque<nagame_codec::animation::Frame>,
    /// 引いた後の状態。Moreでなければ、残りのフレームを返したら終わる（失敗はその後に返す）。
    after: nagame_codec::animation::After,
}

impl<'a> Reread<'a> {
    fn new(
        helpers: &'a Arc<crate::helpers::Helpers>,
        path: &'a Path,
        turns: u8,
        limit: u64,
    ) -> Result<Self, String> {
        let using = crate::animation::Using::new(helpers.clone());
        let client = &helpers.animation;
        let canvas = client
            .probe(path, limit, nagame_codec::Class::Open, || false)
            .map_err(crate::failure::message)?;
        Ok(Self {
            client,
            _using: using,
            path,
            turns,
            limit,
            canvas,
            session: client.session(),
            position: 0,
            frames: Default::default(),
            after: nagame_codec::animation::After::More,
        })
    }
}

impl Iterator for Reread<'_> {
    type Item = RgbaFrame;
    fn next(&mut self) -> Option<RgbaFrame> {
        use nagame_codec::animation::{After, PULL_BYTES};
        if self.frames.is_empty() {
            match std::mem::replace(&mut self.after, After::End) {
                After::More => {}
                After::End => return None,
                After::Failed(failure) => return Some(Err(crate::failure::message(failure))),
            }
            let count = (PULL_BYTES / self.canvas.bytes().max(1)).clamp(1, 16) as u32;
            let pulled = self.client.pull(
                self.path,
                self.session,
                self.position,
                count,
                self.canvas,
                self.limit,
                nagame_codec::Class::Open,
                || false,
            );
            match pulled {
                Ok(pulled) => {
                    self.position += pulled.frames.len() as u64;
                    self.frames.extend(pulled.frames);
                    self.after = pulled.after;
                }
                Err(failure) => return Some(Err(crate::failure::message(failure))),
            }
            if self.frames.is_empty() {
                return self.next();
            }
        }
        let frame = self.frames.pop_front()?;
        let delay = image::Delay::from_numer_denom_ms(frame.delay, 1);
        let pixels =
            image::RgbaImage::from_raw(self.canvas.width, self.canvas.height, frame.pixels)
                .ok_or(tr!("dimensions-invalid"));
        Some(pixels.map(|pixels| {
            let mut pixels = match self.turns % 4 {
                1 => image::imageops::rotate90(&pixels),
                2 => image::imageops::rotate180(&pixels),
                3 => image::imageops::rotate270(&pixels),
                _ => pixels,
            };
            // BGRAからRGBAへ。
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
            (pixels, delay)
        }))
    }
}

fn rgba_pixels(image: &RenderImage, index: usize) -> Result<image::RgbaImage, String> {
    let size = image.size(index);
    let mut bytes = image
        .as_bytes(index)
        .ok_or(tr!("image-data-missing"))?
        .to_vec();
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    image::RgbaImage::from_raw(u32::from(size.width), u32::from(size.height), bytes)
        .ok_or(tr!("dimensions-invalid"))
}
fn png(image: &RenderImage) -> Result<Vec<u8>, String> {
    let mut output = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(rgba_pixels(image, 0)?)
        .write_to(&mut output, image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(output.into_inner())
}
type RgbaFrame = Result<(image::RgbaImage, image::Delay), String>;
/// 先頭からフレームをRGBAと遅延で返す。逐次デコード中のアニメーションはファイルから
/// 1フレームずつ読み直すため、全フレームを展開した状態では持たない。
fn rgba_frames<'a>(
    image: &'a RenderImage,
    frames: &'a Frames,
) -> Result<Box<dyn Iterator<Item = RgbaFrame> + 'a>, String> {
    let of = |image: &'a RenderImage| {
        (0..image.frame_count())
            .map(move |index| Ok((rgba_pixels(image, index)?, image.delay(index))))
    };
    Ok(match frames {
        Frames::Image => Box::new(of(image)),
        Frames::Clip(clip) => Box::new(clip.images.iter().flat_map(move |image| of(image))),
        Frames::File {
            helpers,
            path,
            turns,
            limit,
        } => Box::new(Reread::new(helpers, path, *turns, *limit)?),
    })
}
/// PDFのページを基準解像度（limitまで）で描き直し、追加回転を反映する。
fn full_page(
    client: &crate::pdf::Client,
    path: &Path,
    page: u32,
    turns: u8,
    limit: u64,
) -> Result<Arc<RenderImage>, String> {
    let rendered = client
        .render(
            path,
            page,
            crate::pdf::Mode::Base { limit },
            crate::pdf::Class::Open,
            || false,
        )
        .map_err(crate::failure::message)?;
    let pixels = match turns % 4 {
        1 => image::imageops::rotate90(&rendered.pixels),
        2 => image::imageops::rotate180(&rendered.pixels),
        3 => image::imageops::rotate270(&rendered.pixels),
        _ => rendered.pixels,
    };
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}
/// 書いた量がlimitバイトを超えると書けない出力（超えたらexceeded）。
struct Capped {
    bytes: Vec<u8>,
    limit: u64,
    exceeded: bool,
}

impl std::io::Write for Capped {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len() as u64 + buf.len() as u64 > self.limit {
            self.exceeded = true;
            return Err(std::io::Error::other("the output exceeds the limit"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 全フレームを無限ループのGIFとしてoutputへ符号化する（終わりの印はエンコーダーの破棄で書く）。
fn encode_gif(image: &RenderImage, frames: &Frames, output: &mut Capped) -> Result<(), String> {
    let mut encoder = image::codecs::gif::GifEncoder::new(output);
    encoder
        .set_repeat(image::codecs::gif::Repeat::Infinite)
        .map_err(|e| e.to_string())?;
    for frame in rgba_frames(image, frames)? {
        let (pixels, delay) = frame?;
        encoder
            .encode_frame(image::Frame::from_parts(pixels, 0, 0, delay))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 拡張子から形式を決めて保存する。GIFは全フレームを無限ループで、それ以外は先頭フレームを
/// 書き出す。
fn save(image: &RenderImage, frames: &Frames, path: &Path) -> Result<(), String> {
    let format = if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jpe"))
    {
        image::ImageFormat::Jpeg
    } else {
        image::ImageFormat::from_path(path).map_err(|_| tr!("save-extension"))?
    };
    if !matches!(
        format,
        image::ImageFormat::Png
            | image::ImageFormat::Jpeg
            | image::ImageFormat::Gif
            | image::ImageFormat::Bmp
            | image::ImageFormat::WebP
            | image::ImageFormat::Tiff
            | image::ImageFormat::Ico
    ) {
        return Err(tr!("save-unsupported"));
    }
    let mut output = Cursor::new(Vec::new());
    if format == image::ImageFormat::Gif {
        // ファイルから読み直すときは、符号化の結果の大きさも予算から決めた上限（1フレームの展開
        // 上限）までにする（小さいファイルに多数のフレームを持つGIFでも、本体のメモリーに際限なく
        // 溜めない）。
        let limit = match frames {
            Frames::File { limit, .. } => *limit,
            Frames::Image | Frames::Clip(_) => u64::MAX,
        };
        let mut capped = Capped {
            bytes: Vec::new(),
            limit,
            exceeded: false,
        };
        let encoded = encode_gif(image, frames, &mut capped);
        if capped.exceeded {
            let limit = limit / (1024 * 1024);
            return Err(tr!("save-size-limit", limit = limit));
        }
        encoded?;
        output = Cursor::new(capped.bytes);
    } else {
        let pixels = image::DynamicImage::ImageRgba8(rgba_pixels(image, 0)?);
        if format == image::ImageFormat::Jpeg {
            image::DynamicImage::ImageRgb8(pixels.into_rgb8()).write_to(&mut output, format)
        } else {
            pixels.write_to(&mut output, format)
        }
        .map_err(|e| e.to_string())?;
    }
    // 保存先に触れる前にすべてエンコードし、一時ファイルから置き換える。エンコードや書き込みに
    // 失敗しても、既存のファイルが途中で切れることはない。
    let parent = path.parent().ok_or(tr!("save-path-invalid"))?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let temporary = parent.join(format!(".nagame-export-{}-{stamp}.tmp", std::process::id()));
    let result = (|| {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        file.write_all(output.get_ref())?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|e| e.to_string())
}
// GPUI 0.2.2は、Linuxで他のアプリにクリップボードの内容をテキストとしてしか提示しない。
// image/pngの実データは、デスクトップのクリップボードツール（wl-copy・xclip）で渡す。
#[cfg(target_os = "linux")]
fn publish_png(bytes: &[u8]) -> Result<(), String> {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v == "wayland");
    let (program, args): (&str, &[&str]) = if wayland {
        ("wl-copy", &["--type", "image/png"])
    } else {
        (
            "xclip",
            &["-selection", "clipboard", "-t", "image/png", "-i"],
        )
    };
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            i18n::clipboard_tool_error(
                if wayland { "wl-clipboard" } else { "xclip" },
                &e.to_string(),
            )
        })?;
    let write = child
        .stdin
        .take()
        .ok_or(tr!("clipboard-input-failed"))?
        .write_all(bytes);
    let output = child.wait_with_output().map_err(|e| e.to_string())?;
    write.map_err(|e| i18n::clipboard_write_error(&e.to_string()))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(i18n::clipboard_copy_error(
            String::from_utf8_lossy(&output.stderr).trim(),
        ))
    }
}
impl Viewer {
    pub(super) fn prompt_folder(&mut self, cx: &mut Context<Self>) {
        let selection = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(tr!("open-folder").into()),
        });
        cx.spawn(async move |viewer, cx| {
            let result = selection.await;
            let _ = viewer.update(cx, |this, cx| {
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            this.open(path, cx);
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
    }
    pub(super) fn copy_image(&mut self, cx: &mut Context<Self>) {
        let Some(image) = self.image.clone() else {
            self.notice = Some(tr!("no-open-image"));
            return;
        };
        let task = cx.background_executor().spawn(async move {
            let bytes = png(&image)?;
            #[cfg(target_os = "linux")]
            publish_png(&bytes)?;
            Ok::<_, String>(bytes)
        });
        cx.spawn(async move |viewer, cx| {
            let result = task.await;
            let _ = viewer.update(cx, |this, cx| {
                match result {
                    Ok(_bytes) => {
                        #[cfg(not(target_os = "linux"))]
                        {
                            let image = gpui::Image::from_bytes(gpui::ImageFormat::Png, _bytes);
                            cx.write_to_clipboard(gpui::ClipboardItem::new_image(&image));
                        }
                        this.notice = Some(tr!("image-copied"));
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }
    pub(super) fn save_as(&mut self, cx: &mut Context<Self>) {
        let Some(image) = self.image.clone() else {
            self.notice = Some(tr!("no-open-image"));
            return;
        };
        let frames = match &self.player {
            None => Frames::Image,
            Some(player) => match player.clip() {
                Some(clip) => Frames::Clip(clip.clone()),
                None => {
                    // 1フレームの展開上限は、再生と同じく現在の予算から（逼迫で予算が下がって
                    // いれば、再生できた大きさのフレームでも上限のエラーになることがある）。
                    let (path, turns) = player.source();
                    Frames::File {
                        helpers: self.helpers.clone(),
                        path: path.to_path_buf(),
                        turns,
                        limit: self.budget.still,
                    }
                }
            },
        };
        let stem = self
            .album
            .current_path()
            .and_then(|p| p.file_stem())
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let name = if self.pdf.is_some() {
            // PDFはページ番号を含める。桁は総ページ数に合わせ、最低3桁にする。
            let digits = self.album.entries.len().to_string().len().max(3);
            let first = self.album.index + 1;
            if self.pages > 1 {
                format!("{stem}_p{first:0digits$}-{:0digits$}_view.png", first + 1)
            } else {
                format!("{stem}_p{first:0digits$}_view.png")
            }
        } else {
            format!("{stem}_view.png")
        };
        let parent = self
            .album
            .location()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        // 逼迫中に縮めて描いたPDFのページは、逼迫が収まっていれば現在の予算で描き直して保存する
        // （逼迫中は表示中の画像を保存する）。
        let redraw = self
            .pdf
            .as_ref()
            .filter(|pdf| pdf.reduced && self.pages == 1 && !crate::memory::under_pressure())
            .map(|pdf| (pdf.path.clone(), pdf.page, self.turns, self.budget.still));
        let helpers = self.helpers.clone();
        let selection = cx.prompt_for_new_path(&parent, Some(&name));
        let executor = cx.background_executor().clone();
        cx.spawn(async move |viewer, cx| {
            let path = match selection.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) => return,
                Ok(Err(error)) => {
                    let _ = viewer.update(cx, |this, cx| {
                        this.error = Some(error.to_string());
                        cx.notify();
                    });
                    return;
                }
                Err(error) => {
                    let _ = viewer.update(cx, |this, cx| {
                        this.error = Some(error.to_string());
                        cx.notify();
                    });
                    return;
                }
            };
            let output = path.clone();
            let task = executor.spawn(async move {
                let image = match redraw {
                    Some((path, page, turns, limit)) => {
                        full_page(&helpers.pdf, &path, page, turns, limit)?
                    }
                    None => image,
                };
                save(&image, &frames, &output)
            });
            let result = task.await;
            let _ = viewer.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.notice = Some(i18n::saved_image(&path)),
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }
    pub(super) fn show_information(&mut self, cx: &mut Context<Self>) {
        if self.info_visible {
            self.info_visible = false;
            return;
        }
        let Some(entry) = self.album.current().cloned() else {
            self.notice = Some(tr!("no-open-image"));
            return;
        };
        // 描けなかったPDFのページには、画像として読む情報がない。
        if entry.page.is_some() && self.pdf.is_none() {
            self.notice = Some(tr!("no-open-image"));
            return;
        }
        let path = entry.path.clone();
        self.info_visible = true;
        self.info_text = Some(tr!("loading-info"));
        let dimensions = self.dimensions;
        if let (Some(page), Some(pdf)) = (entry.page, &self.pdf) {
            let bytes = std::fs::metadata(&path).map_or(0, |metadata| metadata.len());
            self.info_text = Some(i18n::pdf_information(i18n::PdfInformation {
                path: &path,
                bytes,
                page: page.index as usize + 1,
                total: self.album.entries.len(),
                size: page.size,
                displayed: dimensions,
                dpi: pdf.scale * 72.,
                vector: pdf.vector,
                pages: self.pages,
            }));
            return;
        }
        let frames = match &self.player {
            Some(player) => player.frames(),
            None => self.image.as_ref().map(|p| p.frame_count()),
        };
        let pages = self.pages;
        // 形式と元の寸法は、読み込んだときに補助プロセスが調べた値を使う（開き直さない）。
        // 表示できなかった画像は、補助プロセスで調べ直す（別の画像へ移ったら待つのをやめる）。
        let source = self.source.clone();
        let helpers = self.helpers.clone();
        let superseded = self.requests.superseded(self.generation);
        let task = cx.background_executor().spawn(async move {
            let metadata = std::fs::metadata(&path).map_err(|e| e.to_string())?;
            let source = match source {
                Some(source) => source,
                None => helpers
                    .still
                    .probe(
                        &path,
                        crate::memory::current(0).still,
                        crate::still::Class::Open,
                        superseded,
                    )
                    .map(|probed| crate::pipeline::Source::from(&probed))
                    .map_err(crate::failure::message)?,
            };
            Ok::<_, String>(i18n::image_information(i18n::ImageInformation {
                path: &path,
                format: &source.format,
                bytes: metadata.len(),
                original: source.size,
                displayed: dimensions,
                frames,
                pages,
            }))
        });
        cx.spawn(async move |viewer, cx| {
            let result = task.await;
            let _ = viewer.update(cx, |this, cx| {
                this.info_text = Some(result.unwrap_or_else(|e| e));
                cx.notify();
            });
        })
        .detach();
    }
    pub(super) fn information_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .absolute()
            .inset_0()
            .bg(rgba(0x00000099))
            .flex()
            .items_center()
            .justify_center()
            .occlude()
            .child(
                div()
                    .id("image-info")
                    .w(px(700.))
                    .max_h(relative(0.9))
                    .overflow_y_scroll()
                    .p_5()
                    .bg(rgb(0x252a33))
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(0x606a79))
                    .child(div().text_xl().mb_4().child(tr!("image-info")))
                    .children(
                        self.info_text
                            .clone()
                            .unwrap_or_default()
                            .lines()
                            .map(|line| div().min_h(px(20.)).child(line.to_owned()))
                            .collect::<Vec<_>>(),
                    )
                    .child(div().flex().justify_end().mt_4().child(self.button(
                        tr!("close"),
                        Command::Info,
                        cx,
                    ))),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    #[test]
    fn exported_png_and_jpeg_have_correct_colors_and_codec_failure_preserves_file() {
        let data = image::RgbaImage::from_pixel(8, 8, image::Rgba([0, 0, 255, 255])); // BGRAの赤
        let image = Arc::new(RenderImage::new(vec![image::Frame::new(data)]));
        let root = std::env::temp_dir().join(format!("nagame-export-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        for name in ["image.png", "image.jpg", "image.JPE"] {
            let path = root.join(name);
            save(&image, &Frames::Image, &path).unwrap();
            let decoded = image::load_from_memory(&std::fs::read(&path).unwrap())
                .unwrap()
                .into_rgba8();
            let color = decoded.get_pixel(3, 3).0;
            assert!(color[0] > 240 && color[2] < 10);
        }
        let unsupported = root.join("keep.heic");
        std::fs::write(&unsupported, b"keep original").unwrap();
        assert!(save(&image, &Frames::Image, &unsupported).is_err());
        assert_eq!(std::fs::read(unsupported).unwrap(), b"keep original");
        let clipboard = image::load_from_memory(&png(&image).unwrap())
            .unwrap()
            .into_rgba8();
        assert_eq!(clipboard.get_pixel(0, 0).0, [255, 0, 0, 255]);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn animations_export_every_frame_from_memory_or_by_redecoding_the_file() {
        use crate::animation::{Limits, Player, Resume, Stream};
        let root = std::env::temp_dir().join(format!("nagame-export-gif-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("source.gif");
        {
            let mut encoder =
                image::codecs::gif::GifEncoder::new(std::fs::File::create(&source).unwrap());
            for (color, ms) in [([255, 0, 0, 255], 40), ([0, 0, 255, 255], 80)] {
                encoder
                    .encode_frame(image::Frame::from_parts(
                        image::RgbaImage::from_pixel(3, 2, image::Rgba(color)),
                        0,
                        0,
                        image::Delay::from_numer_denom_ms(ms, 1),
                    ))
                    .unwrap();
            }
        }
        let limits = Limits {
            frame: crate::memory::STILL_MAX,
            resident: u64::MAX,
            ahead: u64::MAX,
        };
        let helpers = Arc::new(crate::helpers::Helpers::new());
        let (sender, stored) = std::sync::mpsc::channel();
        let stream = Stream::start(
            helpers.clone(),
            source.clone(),
            1,
            limits,
            Resume::default(),
            false,
            move |c| sender.send(c).unwrap(),
        );
        let first = stream.first(|| false).unwrap().unwrap();
        let clip = stored
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        drop(Player::from_clip(
            clip.clone(),
            source.clone(),
            1,
            std::time::Instant::now(),
        ));
        for (name, frames) in [
            ("clip.gif", Frames::Clip(clip)),
            (
                "file.gif",
                Frames::File {
                    helpers: helpers.clone(),
                    path: source.clone(),
                    turns: 1,
                    limit: crate::memory::STILL_MAX,
                },
            ),
        ] {
            let path = root.join(name);
            save(&first.image, &frames, &path).unwrap();
            // 書き出したGIFも、アニメーションの補助プロセスで読み直して確かめる（RGBAで返る）。
            let frames: Vec<_> = Reread::new(&helpers, &path, 0, crate::memory::STILL_MAX)
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(frames.len(), 2, "{name}");
            // 90°回転、元の色、遅延が保たれている。
            assert_eq!(frames[0].0.dimensions(), (2, 3), "{name}");
            assert_eq!(frames[0].0.get_pixel(0, 0).0, [255, 0, 0, 255]);
            assert_eq!(frames[1].1.numer_denom_ms(), (80, 1));
        }
        // 1フレームの展開上限（3×2×4＝24バイト）を超える読み直しは、上限のエラーで保存しない。
        let refused = root.join("refused.gif");
        let small = Frames::File {
            helpers: helpers.clone(),
            path: source.clone(),
            turns: 0,
            limit: 23,
        };
        assert!(save(&first.image, &small, &refused).is_err());
        // 符号化の結果も、読み直しの上限（ここでは1フレームちょうどの24バイト）を超えたら保存しない。
        // 既存のファイルは書き換えない。
        let existing = root.join("existing.gif");
        std::fs::write(&existing, b"keep").unwrap();
        let tight = Frames::File {
            helpers: helpers.clone(),
            path: source.clone(),
            turns: 0,
            limit: 24,
        };
        assert_eq!(
            save(&first.image, &tight, &existing),
            Err(tr!("save-size-limit", limit = 0u64))
        );
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep");
        // 途中で壊れたGIFは、読めたフレームの後に失敗して保存しない（壊れたGIFを、読めた所までの
        // 短いGIFとして書き出さない）。
        let bytes = std::fs::read(&source).unwrap();
        let broken = root.join("broken.gif");
        std::fs::write(&broken, &bytes[..bytes.len() - 8]).unwrap();
        let frames = Frames::File {
            helpers,
            path: broken,
            turns: 0,
            limit: crate::memory::STILL_MAX,
        };
        assert!(save(&first.image, &frames, &root.join("partial.gif")).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    /// 保存の読み直しは番人を持つ。読み直しだけなら終われば補助プロセスは居なくなり、再生中なら
    /// 終わっても再生の補助プロセス（とそのデコーダー）は残る。
    #[test]
    fn rereading_for_a_save_holds_the_animation_helper_only_while_it_runs() {
        use std::os::unix::fs::FileExt;
        let root = std::env::temp_dir().join(format!("nagame-export-users-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let write = |name: &str| {
            let path = root.join(name);
            let mut encoder =
                image::codecs::gif::GifEncoder::new(std::fs::File::create(&path).unwrap());
            for color in [[255, 0, 0, 255], [0, 0, 255, 255], [0, 255, 0, 255]] {
                encoder
                    .encode_frame(image::Frame::from_parts(
                        image::RgbaImage::from_pixel(3, 2, image::Rgba(color)),
                        0,
                        0,
                        image::Delay::from_numer_denom_ms(40, 1),
                    ))
                    .unwrap();
            }
            path
        };
        let (playing, source) = (write("playing.gif"), write("source.gif"));
        let helpers = Arc::new(crate::helpers::Helpers::new());
        let image = RenderImage::new(vec![image::Frame::new(image::RgbaImage::new(1, 1))]);
        let frames = || Frames::File {
            helpers: helpers.clone(),
            path: source.clone(),
            turns: 0,
            limit: crate::memory::STILL_MAX,
        };
        let wait = |done: &dyn Fn() -> bool| {
            let start = std::time::Instant::now();
            while !done() && start.elapsed() < std::time::Duration::from_secs(10) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(done());
        };
        // 読み直しだけ。
        save(&image, &frames(), &root.join("alone.gif")).unwrap();
        wait(&|| helpers.animation.helper_rss() == 0);
        // 再生中（番人を持つ再生の代わり）。再生のデコーダーで1枚引いてから、同一性を変えずに
        // 先頭を壊す（続きから読めれば、補助プロセスは止まっていない）。
        let client = &helpers.animation;
        let playback = crate::animation::Using::new(helpers.clone());
        let limit = crate::memory::STILL_MAX;
        let open = nagame_codec::Class::Open;
        let canvas = client.probe(&playing, limit, open, || false).unwrap();
        let session = client.session();
        let pull = |position| {
            client.pull(&playing, session, position, 1, canvas, limit, open, || {
                false
            })
        };
        pull(0).unwrap();
        let modified = std::fs::metadata(&playing).unwrap().modified().unwrap();
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&playing)
            .unwrap();
        file.write_all_at(b"XXXXXX", 0).unwrap();
        file.set_modified(modified).unwrap();
        drop(file);
        save(&image, &frames(), &root.join("while-playing.gif")).unwrap();
        assert_eq!(
            pull(1).unwrap().frames.len(),
            1,
            "the playback helper was kept"
        );
        drop(playback);
        wait(&|| helpers.animation.helper_rss() == 0);
        std::fs::remove_dir_all(root).unwrap();
    }
}
