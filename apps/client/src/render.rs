//! Headless render verification.
//!
//! Renders one egui frame to an offscreen RGBA texture with wgpu and reads the
//! pixels back. This exercises the exact tessellate → upload-buffers → render
//! path used by the live event loop (the path whose `RedrawRequested` arm was
//! previously unreachable), without needing a window or Screen Recording
//! permission in tests. Runtime helpers in this module convert decoded video
//! frames into egui textures so egui-wgpu uploads them through the live render
//! path.

use anyhow::{anyhow, Result};
use egui::Color32;

use crate::media::{DecodedVideoFrame, VideoPixelFormat};

#[derive(Default)]
pub struct VideoTexture {
    texture: Option<egui::TextureHandle>,
    /// Pixels currently in `texture`. Holding the buffer keeps its address from
    /// being reused, so comparing pointers is enough to spot a new frame.
    uploaded: Option<bytes::Bytes>,
}

impl VideoTexture {
    pub fn show_frame(
        &mut self,
        ui: &mut egui::Ui,
        frame: &DecodedVideoFrame,
    ) -> Result<egui::Response> {
        // The UI repaints at the display rate, usually more often than a new
        // frame arrives. Convert and upload each decoded frame once.
        if !self.is_uploaded(frame) {
            let image = decoded_frame_to_color_image(frame)?;
            let options = egui::TextureOptions::LINEAR;
            if let Some(texture) = &mut self.texture {
                texture.set(image, options);
            } else {
                self.texture = Some(ui.ctx().load_texture("remote-video", image, options));
            }
            self.uploaded = Some(frame.data.clone());
        }

        let texture = self
            .texture
            .as_ref()
            .ok_or_else(|| anyhow!("video texture was not created"))?;
        let size = fitted_video_size(
            egui::vec2(frame.width as f32, frame.height as f32),
            ui.available_size(),
        );
        Ok(ui.add(egui::Image::new(texture).fit_to_exact_size(size)))
    }

    fn is_uploaded(&self, frame: &DecodedVideoFrame) -> bool {
        self.uploaded.as_ref().is_some_and(|uploaded| {
            uploaded.as_ptr() == frame.data.as_ptr() && uploaded.len() == frame.data.len()
        })
    }
}

fn fitted_video_size(video: egui::Vec2, available: egui::Vec2) -> egui::Vec2 {
    if video.x <= 0.0 || video.y <= 0.0 {
        return egui::vec2(1.0, 1.0);
    }
    let max_width = available.x.max(1.0);
    let max_height = available.y.max(1.0);
    let scale = (max_width / video.x).min(max_height / video.y).min(1.0);
    egui::vec2((video.x * scale).max(1.0), (video.y * scale).max(1.0))
}

/// Convert straight into egui's pixel type. Decoded video is always opaque, so
/// the fourth byte of packed formats is ignored.
fn decoded_frame_to_color_image(frame: &DecodedVideoFrame) -> Result<egui::ColorImage> {
    let width = frame.width as usize;
    let height = frame.height as usize;
    if width == 0 || height == 0 {
        anyhow::bail!("decoded video frame has zero dimensions");
    }
    let pixels = width
        .checked_mul(height)
        .ok_or_else(|| anyhow!("decoded video frame dimensions overflow"))?;
    let pixels = match frame.format {
        VideoPixelFormat::Rgba8 => packed_pixels(&frame.data, pixels, "RGBA")?
            .map(|p| Color32::from_rgb(p[0], p[1], p[2]))
            .collect(),
        VideoPixelFormat::Bgra8 => packed_pixels(&frame.data, pixels, "BGRA")?
            .map(|p| Color32::from_rgb(p[2], p[1], p[0]))
            .collect(),
        VideoPixelFormat::Nv12 => nv12_to_pixels(&frame.data, width, height)?,
        VideoPixelFormat::I420 => i420_to_pixels(&frame.data, width, height)?,
    };
    Ok(egui::ColorImage {
        size: [width, height],
        pixels,
    })
}

fn packed_pixels<'a>(
    data: &'a [u8],
    pixels: usize,
    name: &str,
) -> Result<std::slice::ChunksExact<'a, u8>> {
    let expected = pixels * 4;
    if data.len() != expected {
        anyhow::bail!(
            "{name} frame size mismatch: got {}, expected {expected}",
            data.len()
        );
    }
    Ok(data.chunks_exact(4))
}

fn nv12_to_pixels(data: &[u8], width: usize, height: usize) -> Result<Vec<Color32>> {
    let y_len = width * height;
    let uv_height = height.div_ceil(2);
    // NV12 chroma is interleaved (U,V per 2x2 block) with one chroma sample per
    // pair of luma columns, so each chroma row is `2 * ceil(width / 2)` bytes —
    // i.e. width rounded up to an even number. Using a bare `width` stride
    // under-sizes the plane for odd widths and reads one byte past the buffer.
    let uv_stride = width.div_ceil(2) * 2;
    let expected = y_len + uv_stride * uv_height;
    if data.len() < expected {
        anyhow::bail!(
            "NV12 frame too small: got {}, expected at least {expected}",
            data.len()
        );
    }

    let (luma, chroma) = data.split_at(y_len);
    let mut pixels = vec![Color32::BLACK; y_len];
    let rows = pixels.chunks_exact_mut(width).zip(luma.chunks_exact(width));
    for (y, (out, luma)) in rows.enumerate() {
        let uv = &chroma[(y / 2) * uv_stride..][..uv_stride];
        write_yuv_row(out, luma, uv.chunks_exact(2).map(|uv| (uv[0], uv[1])));
    }
    Ok(pixels)
}

fn i420_to_pixels(data: &[u8], width: usize, height: usize) -> Result<Vec<Color32>> {
    let y_len = width * height;
    let chroma_width = width.div_ceil(2);
    let chroma_height = height.div_ceil(2);
    let chroma_len = chroma_width * chroma_height;
    let expected = y_len + chroma_len * 2;
    if data.len() < expected {
        anyhow::bail!(
            "I420 frame too small: got {}, expected at least {expected}",
            data.len()
        );
    }

    let (luma, chroma) = data.split_at(y_len);
    let (u_plane, v_plane) = chroma.split_at(chroma_len);
    let mut pixels = vec![Color32::BLACK; y_len];
    let rows = pixels.chunks_exact_mut(width).zip(luma.chunks_exact(width));
    for (y, (out, luma)) in rows.enumerate() {
        let start = (y / 2) * chroma_width;
        let u = &u_plane[start..][..chroma_width];
        let v = &v_plane[start..][..chroma_width];
        write_yuv_row(out, luma, u.iter().copied().zip(v.iter().copied()));
    }
    Ok(pixels)
}

/// Video-range BT.601 to full-range RGB: luma runs from 16 to 235 and chroma
/// from 16 to 240, which is what the agents encode. Works in 16.16 fixed point.
/// Each (U, V) sample covers two luma columns.
fn write_yuv_row(out: &mut [Color32], luma: &[u8], chroma: impl Iterator<Item = (u8, u8)>) {
    const Y: i32 = 76_309; // 255 / 219
    const R_V: i32 = 104_597; // 1.402 * 255 / 224
    const G_U: i32 = -25_675; // -0.344136 * 255 / 224
    const G_V: i32 = -53_279; // -0.714136 * 255 / 224
    const B_U: i32 = 132_201; // 1.772 * 255 / 224
    const HALF: i32 = 1 << 15;

    for ((out, luma), (u, v)) in out.chunks_mut(2).zip(luma.chunks(2)).zip(chroma) {
        let u = i32::from(u) - 128;
        let v = i32::from(v) - 128;
        let r = R_V * v + HALF;
        let g = G_U * u + G_V * v + HALF;
        let b = B_U * u + HALF;
        for (pixel, &y) in out.iter_mut().zip(luma) {
            let y = Y * (i32::from(y) - 16);
            let channel = |offset: i32| ((y + offset) >> 16).clamp(0, 255) as u8;
            *pixel = Color32::from_rgb(channel(r), channel(g), channel(b));
        }
    }
}

#[cfg(test)]
use egui::Context;

/// Render `run_ui` to a `width`×`height` RGBA8 texture; return the raw pixels.
#[cfg(test)]
pub fn render_to_rgba(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    renderer: &mut egui_wgpu::Renderer,
    ctx: &Context,
    width: u32,
    height: u32,
    run_ui: impl FnOnce(&Context),
) -> Vec<u8> {
    let raw_input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(width as f32, height as f32),
        )),
        ..Default::default()
    };
    let output = ctx.run(raw_input, run_ui);
    let primitives = ctx.tessellate(output.shapes, 1.0);
    let screen = egui_wgpu::ScreenDescriptor {
        size_in_pixels: [width, height],
        pixels_per_point: 1.0,
    };

    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("offscreen"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());

    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    for (id, delta) in &output.textures_delta.set {
        renderer.update_texture(device, queue, *id, delta);
    }
    renderer.update_buffers(device, queue, &mut encoder, &primitives, &screen);
    {
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("offscreen_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color {
                        r: 0.1,
                        g: 0.1,
                        b: 0.1,
                        a: 1.0,
                    }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        renderer.render(&mut pass, &primitives, &screen);
    }

    let bytes_per_row = width * 4; // 256-aligned for width multiples of 64
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("readback"),
        size: (bytes_per_row * height) as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    encoder.copy_texture_to_buffer(
        wgpu::ImageCopyTexture {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::ImageCopyBuffer {
            buffer: &buffer,
            layout: wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(bytes_per_row),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(Some(encoder.finish()));

    let slice = buffer.slice(..);
    let (tx, rx) = std::sync::mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    device.poll(wgpu::Maintain::Wait);
    rx.recv().unwrap().unwrap();
    let data = slice.get_mapped_range().to_vec();
    buffer.unmap();
    data
}

#[cfg(test)]
pub(crate) async fn headless_device() -> Option<(wgpu::Device, wgpu::Queue)> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        ..Default::default()
    });
    let adapter = instance
        .request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
        })
        .await?;
    let (device, queue) = adapter
        .request_device(
            &wgpu::DeviceDescriptor {
                label: Some("headless"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
            },
            None,
        )
        .await
        .ok()?;
    Some((device, queue))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    fn decoded_frame_to_rgba(frame: &DecodedVideoFrame) -> Result<Vec<u8>> {
        let image = decoded_frame_to_color_image(frame)?;
        Ok(image.pixels.iter().flat_map(|p| p.to_array()).collect())
    }

    #[test]
    fn yuv_conversion_matches_the_bt601_formula() {
        fn reference(y: u8, u: u8, v: u8) -> [u8; 4] {
            let y = (y as f32 - 16.0) * 255.0 / 219.0;
            let u = (u as f32 - 128.0) * 255.0 / 224.0;
            let v = (v as f32 - 128.0) * 255.0 / 224.0;
            let channel = |value: f32| value.round().clamp(0.0, 255.0) as u8;
            [
                channel(y + 1.402 * v),
                channel(y - 0.344_136 * u - 0.714_136 * v),
                channel(y + 1.772 * u),
                255,
            ]
        }

        let luma: Vec<u8> = (0..=255).step_by(17).collect();
        let mut row = vec![Color32::BLACK; luma.len()];
        for u in 0..=255 {
            for v in 0..=255 {
                write_yuv_row(&mut row, &luma, std::iter::repeat((u, v)));
                for (&y, pixel) in luma.iter().zip(&row) {
                    // Values that land on a half may round the other way.
                    let (got, want) = (pixel.to_array(), reference(y, u, v));
                    let close = got.iter().zip(want).all(|(&a, b)| a.abs_diff(b) <= 1);
                    assert!(close, "y={y} u={u} v={v}: got {got:?}, want {want:?}");
                }
            }
        }
    }

    #[test]
    fn colours_encoded_by_the_windows_agent_come_back_unchanged() {
        // The agent's `bgra_to_nv12`, for one flat colour.
        fn encode([r, g, b]: [u8; 3]) -> [u8; 3] {
            let (r, g, b) = (r as f32, g as f32, b as f32);
            [
                0.257 * r + 0.504 * g + 0.098 * b + 16.0,
                -0.148 * r - 0.291 * g + 0.439 * b + 128.0,
                0.439 * r - 0.368 * g - 0.071 * b + 128.0,
            ]
            .map(|value| value.round() as u8)
        }

        for colour in [
            [0, 0, 0],
            [255, 255, 255],
            [128, 128, 128],
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [30, 144, 255],
        ] {
            let [y, u, v] = encode(colour);
            let frame = DecodedVideoFrame {
                width: 2,
                height: 2,
                format: VideoPixelFormat::Nv12,
                pts: None,
                data: Bytes::copy_from_slice(&[y, y, y, y, u, v]),
            };
            let shown = decoded_frame_to_rgba(&frame).unwrap();
            let close = shown
                .chunks_exact(4)
                .all(|pixel| pixel.iter().zip(colour).all(|(a, b)| a.abs_diff(b) <= 3));
            assert!(close, "{colour:?} is shown as {:?}", &shown[..3]);
        }
    }

    #[test]
    fn i420_and_nv12_layouts_agree() {
        // 3x3 exercises odd widths and heights: 9 luma, then 2x2 U and V.
        let luma = [10, 20, 30, 40, 50, 60, 70, 80, 90];
        let frame = |format, chroma: [u8; 8]| DecodedVideoFrame {
            width: 3,
            height: 3,
            format,
            pts: None,
            data: Bytes::from([&luma[..], &chroma[..]].concat()),
        };
        let nv12 = frame(VideoPixelFormat::Nv12, [90, 200, 91, 201, 92, 202, 93, 203]);
        let i420 = frame(VideoPixelFormat::I420, [90, 91, 92, 93, 200, 201, 202, 203]);

        let pixels = decoded_frame_to_rgba(&nv12).unwrap();
        assert_eq!(pixels.len(), 3 * 3 * 4);
        assert_eq!(pixels, decoded_frame_to_rgba(&i420).unwrap());
    }

    #[test]
    fn repaints_upload_each_video_frame_once() {
        let frame = |luma: u8| DecodedVideoFrame {
            width: 2,
            height: 2,
            format: VideoPixelFormat::Bgra8,
            pts: None,
            data: Bytes::from(vec![luma; 16]),
        };
        let ctx = Context::default();
        let mut video = VideoTexture::default();
        let mut video_uploads = |frame: &DecodedVideoFrame| {
            let output = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    video.show_frame(ui, frame).unwrap();
                });
            });
            let id = video.texture.as_ref().unwrap().id();
            let set = &output.textures_delta.set;
            set.iter().filter(|(uploaded, _)| *uploaded == id).count()
        };

        let first = frame(1);
        assert_eq!(video_uploads(&first), 1);
        assert_eq!(video_uploads(&first), 0, "unchanged frame was re-uploaded");
        // A new buffer is a new frame even when the pixels are the same.
        assert_eq!(video_uploads(&frame(1)), 1);
        assert_eq!(video_uploads(&frame(2)), 1);
    }

    #[test]
    fn bgra_frame_converts_to_rgba() {
        let frame = DecodedVideoFrame {
            width: 1,
            height: 1,
            format: VideoPixelFormat::Bgra8,
            pts: None,
            data: Bytes::from_static(&[10, 20, 30, 255]),
        };

        assert_eq!(
            decoded_frame_to_rgba(&frame).unwrap(),
            vec![30, 20, 10, 255]
        );
    }

    #[test]
    fn nv12_neutral_chroma_converts_luma_to_gray() {
        let frame = DecodedVideoFrame {
            width: 2,
            height: 2,
            format: VideoPixelFormat::Nv12,
            pts: None,
            data: Bytes::from_static(&[16, 126, 235, 255, 128, 128]),
        };

        assert_eq!(
            decoded_frame_to_rgba(&frame).unwrap(),
            vec![0, 0, 0, 255, 128, 128, 128, 255, 255, 255, 255, 255, 255, 255, 255, 255]
        );
    }

    #[test]
    fn nv12_odd_width_does_not_read_past_buffer() {
        // Odd width: the interleaved chroma row is padded to an even byte
        // width (2 * ceil(3/2) = 4), not `width` (3). A bare-`width` stride
        // panicked reading `data[uv_index + 1]` one byte past the plane.
        let frame = DecodedVideoFrame {
            width: 3,
            height: 2,
            format: VideoPixelFormat::Nv12,
            pts: None,
            // 6 luma bytes + one 4-byte neutral chroma row (2 chroma samples).
            data: Bytes::from_static(&[16, 17, 18, 19, 20, 235, 128, 128, 128, 128]),
        };

        // Neutral chroma => gray, from black at 16 to white at 235.
        let rgba = decoded_frame_to_rgba(&frame).unwrap();
        assert_eq!(rgba.len(), 3 * 2 * 4);
        assert_eq!(&rgba[0..4], &[0, 0, 0, 255]);
        assert_eq!(&rgba[20..24], &[255, 255, 255, 255]);
    }

    #[test]
    fn nv12_undersized_buffer_is_rejected_not_panicked() {
        // A 3x2 NV12 frame needs 10 bytes; a short buffer must error, not panic.
        let frame = DecodedVideoFrame {
            width: 3,
            height: 2,
            format: VideoPixelFormat::Nv12,
            pts: None,
            data: Bytes::from_static(&[0, 1, 2, 3, 4, 5, 128, 128, 128]),
        };
        assert!(decoded_frame_to_rgba(&frame).is_err());
    }

    #[tokio::test]
    async fn egui_frame_renders_non_blank_content() {
        let Some((device, queue)) = headless_device().await else {
            eprintln!("no GPU adapter available; skipping render test");
            return;
        };
        let ctx = Context::default();
        let mut renderer =
            egui_wgpu::Renderer::new(&device, wgpu::TextureFormat::Rgba8Unorm, None, 1);

        let (w, h) = (256u32, 256u32);
        // Draw a representative login-style frame (themed panel + heading +
        // button) — the same egui→wgpu path the live app uses.
        let pixels = render_to_rgba(&device, &queue, &mut renderer, &ctx, w, h, |ctx| {
            let mut visuals = egui::Visuals::dark();
            visuals.panel_fill = egui::Color32::from_rgb(15, 23, 42);
            ctx.set_visuals(visuals);
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.heading("RemoteKVM");
                ui.label("Sign in to access your remote machines");
                let _ = ui.button("Continue with Anchras");
            });
        });

        assert_eq!(pixels.len(), (w * h * 4) as usize);

        // The frame must not be a single flat color: a rendered panel + text
        // produces a spread of distinct pixel values. (A never-drawn frame
        // would be uniformly the clear color — the symptom of the old bug.)
        let mut distinct = std::collections::HashSet::new();
        for px in pixels.chunks_exact(4) {
            distinct.insert([px[0], px[1], px[2]]);
            if distinct.len() > 8 {
                break;
            }
        }
        assert!(
            distinct.len() > 8,
            "render produced a near-uniform image ({} distinct colors) — \
             egui content was not drawn",
            distinct.len()
        );

        // And the themed panel fill (slate-900-ish) should dominate, proving the
        // CentralPanel actually painted rather than leaving the clear color.
        let clear = [26u8, 26, 26]; // 0.1 * 255
        let panelish = pixels
            .chunks_exact(4)
            .filter(|px| {
                let near = |a: u8, b: u8| (a as i16 - b as i16).abs() < 16;
                !(near(px[0], clear[0]) && near(px[1], clear[1]) && near(px[2], clear[2]))
            })
            .count();
        assert!(
            panelish > (w * h / 2) as usize,
            "themed panel did not cover the frame ({panelish} non-clear px)"
        );
    }
}
