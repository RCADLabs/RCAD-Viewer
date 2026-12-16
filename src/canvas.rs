//! Offscreen wgpu target the drawing is rendered into, shown by egui as a texture.

use acadrust::render::{Renderer, RendererConfig, Scene, View};
use eframe::egui;
use eframe::egui_wgpu::RenderState;

const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

pub struct Canvas {
    renderer: Renderer,
    target: Option<(wgpu::Texture, wgpu::TextureView)>,
    tex_id: Option<egui::TextureId>,
    size: (u32, u32),
    background: [f32; 4],
}

impl Canvas {
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, background: [f32; 4]) -> Self {
        Self {
            renderer: make_renderer(device, queue, background),
            target: None,
            tex_id: None,
            size: (0, 0),
            background,
        }
    }

    /// Returns true when the renderer was rebuilt and the scene must be prepared again.
    pub fn set_background(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        background: [f32; 4],
    ) -> bool {
        if self.background == background {
            return false;
        }
        self.background = background;
        self.renderer = make_renderer(device, queue, background);
        if self.size.0 > 0 {
            self.renderer.resize(device, self.size.0, self.size.1);
        }
        true
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn texture_id(&self) -> Option<egui::TextureId> {
        self.tex_id
    }

    /// Match the on-screen size and (re)register the target with egui.
    pub fn resize(&mut self, rs: &RenderState, width: u32, height: u32) {
        let size = (width.max(1), height.max(1));
        if size == self.size && self.target.is_some() {
            return;
        }
        self.size = size;
        let (texture, view) = make_target(&rs.device, size);
        self.renderer.resize(&rs.device, size.0, size.1);
        // egui blends in gamma space and expects the stored bytes as they are, so it gets a
        // plain view of the same pixels; sampling the sRGB view would darken everything twice.
        let shown = texture.create_view(&wgpu::TextureViewDescriptor {
            format: Some(wgpu::TextureFormat::Rgba8Unorm),
            ..Default::default()
        });
        let mut egui_renderer = rs.renderer.write();
        match self.tex_id {
            Some(id) => egui_renderer.update_egui_texture_from_wgpu_texture(
                &rs.device,
                &shown,
                wgpu::FilterMode::Linear,
                id,
            ),
            None => {
                self.tex_id = Some(egui_renderer.register_native_texture(
                    &rs.device,
                    &shown,
                    wgpu::FilterMode::Linear,
                ));
            }
        }
        if let Some((old, _)) = self.target.replace((texture, view)) {
            old.destroy();
        }
    }

    pub fn set_selection(&mut self, handles: impl IntoIterator<Item = acadrust::types::Handle>) {
        self.renderer.set_selection(handles);
    }

    /// Upload the scene. Needed after the scene or the selection changes.
    ///
    /// Text is rasterised for `view` at `size` pixels, so upload again after a large zoom
    /// change (or before rendering at another resolution) to keep it sharp.
    pub fn prepare(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        scene: &Scene,
        view: &View,
        size: (u32, u32),
    ) {
        self.renderer.prepare(device, queue, scene, view, size);
    }

    pub fn draw(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, view: &View) {
        let Some((_, target)) = self.target.as_ref() else {
            return;
        };
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        self.renderer
            .render(&mut encoder, target, view, self.size, queue);
        queue.submit(Some(encoder.finish()));
    }

    /// Render the view at another resolution and read the pixels back (tightly packed RGBA8).
    pub fn snapshot(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        view: &View,
        width: u32,
        height: u32,
    ) -> anyhow::Result<Vec<u8>> {
        let size = (width.max(1), height.max(1));
        let (texture, target) = make_target(device, size);
        self.renderer.resize(device, size.0, size.1);
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        self.renderer
            .render(&mut encoder, &target, view, size, queue);

        let row = size.0 as u64 * 4;
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as u64;
        let padded = row.div_ceil(align) * align;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("snapshot"),
            size: padded * size.1 as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded as u32),
                    rows_per_image: Some(size.1),
                },
            },
            wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
        );
        queue.submit(Some(encoder.finish()));

        let slice = buffer.slice(..);
        let (sender, receiver) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            sender.send(result).ok();
        });
        device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|e| anyhow::anyhow!("GPU poll failed: {e}"))?;
        receiver.recv()??;
        let mapped = slice
            .get_mapped_range()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut pixels = vec![0u8; (row * size.1 as u64) as usize];
        for y in 0..size.1 as usize {
            let src = y * padded as usize;
            let dst = y * row as usize;
            pixels[dst..dst + row as usize].copy_from_slice(&mapped[src..src + row as usize]);
        }
        drop(mapped);
        buffer.unmap();
        texture.destroy();

        // Put the on-screen size back.
        if self.size.0 > 0 {
            self.renderer.resize(device, self.size.0, self.size.1);
        }
        Ok(pixels)
    }
}

fn make_renderer(device: &wgpu::Device, queue: &wgpu::Queue, background: [f32; 4]) -> Renderer {
    Renderer::new(
        device,
        queue,
        &RendererConfig {
            format: FORMAT,
            samples: 4,
            background,
        },
    )
}

fn make_target(device: &wgpu::Device, size: (u32, u32)) -> (wgpu::Texture, wgpu::TextureView) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("canvas"),
        size: wgpu::Extent3d {
            width: size.0,
            height: size.1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[wgpu::TextureFormat::Rgba8Unorm],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (texture, view)
}
