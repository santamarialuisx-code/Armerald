//! Vulkan/wgpu backend for the reconstructed GBA display.

use std::borrow::Cow;
use std::sync::mpsc;

use crate::{FrameImage, FrameState, NATIVE_HEIGHT, NATIVE_WIDTH, Renderer};

const SHADER: &str = include_str!("gba.wgsl");

/// Runtime rules the shader does not model yet; such frames return `Ok(None)` and are drawn
/// by the software PPU instead.
fn unsupported(frame: &FrameState) -> bool {
    let mode = frame.dispcnt & 7;
    if mode > 2 || frame.dispcnt & 0xE000 != 0 || frame.effects.mosaic != 0 {
        return true;
    }
    for (index, &cnt) in frame.bgcnt.iter().enumerate() {
        let size = (cnt >> 14) & 3;
        if size > 0 && !(mode == 1 && index == 2) {
            // Larger text/affine maps need the block layout; keep the first backend to
            // 256x256 layers so parity is testable.
            return true;
        }
    }
    // Affine sprites are skipped by the shader.
    for index in 0..128 {
        let base = index * 8;
        let a0 = u16::from_le_bytes([frame.oam[base], frame.oam[base + 1]]);
        if a0 & 0x0100 != 0 && a0 & 0x0200 == 0 {
            return true;
        }
    }
    false
}

/// A `wgpu` renderer that reconstructs the GBA layers at 240x160.
pub struct WgpuRenderer {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    bind_group: wgpu::BindGroup,
    uniform_buffer: wgpu::Buffer,
    vram_texture: wgpu::Texture,
    palette_texture: wgpu::Texture,
    oam_buffer: wgpu::Buffer,
    output_texture: wgpu::Texture,
    readback: wgpu::Buffer,
    padded_bytes_per_row: u32,
}

impl WgpuRenderer {
    /// Creates the Vulkan device and the first pipeline.
    ///
    /// # Errors
    ///
    /// Returns a description when no Vulkan adapter/device is available.
    pub fn new() -> Result<Self, String> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN,
            ..wgpu::InstanceDescriptor::default()
        });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
        }))
        .map_err(|error| format!("no Vulkan adapter: {error}"))?;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("armerald-gfx device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            ..wgpu::DeviceDescriptor::default()
        }))
        .map_err(|error| format!("no Vulkan device: {error}"))?;

        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("gba registers"),
            size: 96,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let palette_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("gba palette"),
            size: wgpu::Extent3d {
                width: 256,
                height: 2,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let vram_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("gba vram"),
            size: wgpu::Extent3d {
                width: 256,
                height: 384,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let oam_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("gba oam"),
            size: 1024,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let output_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("gba frame"),
            size: wgpu::Extent3d {
                width: NATIVE_WIDTH,
                height: NATIVE_HEIGHT,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let padded_bytes_per_row = (NATIVE_WIDTH * 4).div_ceil(256) * 256;
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("gba readback"),
            size: u64::from(padded_bytes_per_row) * u64::from(NATIVE_HEIGHT),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("gba bind group layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let palette_view = palette_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let vram_view = vram_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("gba bind group"),
            layout: &bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&palette_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&vram_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: oam_buffer.as_entire_binding(),
                },
            ],
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("gba reconstruction"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(SHADER)),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("gba pipeline layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("gba pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            multiview: None,
            cache: None,
        });

        Ok(Self {
            device,
            queue,
            pipeline,
            bind_group,
            uniform_buffer,
            vram_texture,
            palette_texture,
            oam_buffer,
            output_texture,
            readback,
            padded_bytes_per_row,
        })
    }

    fn upload(&self, frame: &FrameState) {
        let mut registers = [0u8; 96];
        let count = frame.io.len().min(registers.len());
        registers[..count].copy_from_slice(&frame.io[..count]);
        // BGxX/BGxY are not stored in the raw I/O array: reads are synthesised from the PPU's
        // internal 28-bit reference. Put the real values in the uniform so the shader sees them.
        for (background, reference) in frame.bg_reference.iter().enumerate() {
            let base = 0x28 + background * 0x10;
            for (axis, value) in reference.iter().enumerate() {
                let value = *value;
                let low = (value as u32 & 0xFFFF) as u16;
                let high = ((value as u32 >> 16) as u16) & 0x0FFF;
                let offset = base + axis * 4;
                registers[offset..offset + 2].copy_from_slice(&low.to_le_bytes());
                registers[offset + 2..offset + 4].copy_from_slice(&high.to_le_bytes());
            }
        }
        self.queue.write_buffer(&self.uniform_buffer, 0, &registers);

        let mut palette = vec![0u8; 256 * 2 * 4];
        for (index, color) in frame.palette.iter().take(512).enumerate() {
            let red = u8::try_from((color & 0x1F) << 3).unwrap_or(0);
            let green = u8::try_from(((color >> 5) & 0x1F) << 3).unwrap_or(0);
            let blue = u8::try_from(((color >> 10) & 0x1F) << 3).unwrap_or(0);
            let offset = index * 4;
            palette[offset..offset + 4].copy_from_slice(&[red, green, blue, 255]);
        }
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.palette_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &palette,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(256 * 4),
                rows_per_image: Some(2),
            },
            wgpu::Extent3d {
                width: 256,
                height: 2,
                depth_or_array_layers: 1,
            },
        );

        let mut vram = vec![0u8; 256 * 384];
        let count = frame.vram.len().min(vram.len());
        vram[..count].copy_from_slice(&frame.vram[..count]);
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.vram_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &vram,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(256),
                rows_per_image: Some(384),
            },
            wgpu::Extent3d {
                width: 256,
                height: 384,
                depth_or_array_layers: 1,
            },
        );

        let mut oam = [0u8; 1024];
        let count = frame.oam.len().min(oam.len());
        oam[..count].copy_from_slice(&frame.oam[..count]);
        self.queue.write_buffer(&self.oam_buffer, 0, &oam);
    }
}

impl Renderer for WgpuRenderer {
    fn name(&self) -> &'static str {
        "wgpu/vulkan reconstructed GBA"
    }

    fn draw(&mut self, frame: &FrameState) -> Result<Option<FrameImage>, String> {
        if unsupported(frame) {
            return Ok(None);
        }
        self.upload(frame);
        let view = self
            .output_texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("gba frame"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("gba reconstruction"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.output_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &self.readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.padded_bytes_per_row),
                    rows_per_image: Some(NATIVE_HEIGHT),
                },
            },
            wgpu::Extent3d {
                width: NATIVE_WIDTH,
                height: NATIVE_HEIGHT,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(Some(encoder.finish()));

        let slice = self.readback.slice(..);
        let (sender, receiver) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = sender.send(result);
        });
        self.device
            .poll(wgpu::PollType::Wait)
            .map_err(|error| format!("poll: {error}"))?;
        receiver
            .recv()
            .map_err(|error| format!("readback channel: {error}"))?
            .map_err(|error| format!("readback map: {error}"))?;
        let data = slice.get_mapped_range();
        let mut pixels = Vec::with_capacity((NATIVE_WIDTH * NATIVE_HEIGHT) as usize);
        for row in 0..NATIVE_HEIGHT {
            let start = (row * self.padded_bytes_per_row) as usize;
            for column in 0..NATIVE_WIDTH {
                let offset = start + (column * 4) as usize;
                pixels.push(
                    (u32::from(data[offset]) << 16)
                        | (u32::from(data[offset + 1]) << 8)
                        | u32::from(data[offset + 2]),
                );
            }
        }
        drop(data);
        self.readback.unmap();
        Ok(Some(FrameImage {
            width: NATIVE_WIDTH,
            height: NATIVE_HEIGHT,
            pixels,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EffectState;

    fn solid_red_bg0() -> FrameState {
        let mut io = vec![0u8; 96];
        io[0..2].copy_from_slice(&0x0100u16.to_le_bytes()); // mode 0, BG0 enabled
        io[8..10].copy_from_slice(&0x0004u16.to_le_bytes()); // char base 1, map base 0
        let mut vram = vec![0u8; 0x18000];
        vram[0x4000] = 0x11; // tile 0, 4bpp, pixel 0 = palette index 1
        let mut palette = vec![0u16; 512];
        palette[1] = 0x001F; // red
        FrameState {
            dispcnt: 0x0100,
            bgcnt: [0x0004, 0, 0, 0],
            bg_offset: [[0; 2]; 4],
            bg_affine: [[0; 4]; 2],
            bg_reference: [[0; 2]; 2],
            effects: EffectState::default(),
            palette,
            vram,
            oam: vec![0u8; 1024],
            io,
            reference: vec![0; (NATIVE_WIDTH * NATIVE_HEIGHT) as usize],
            _reserved: (),
        }
    }

    #[test]
    fn draws_a_reconstructed_background_tile() {
        let mut renderer = match WgpuRenderer::new() {
            Ok(renderer) => renderer,
            Err(error) => {
                eprintln!("skipping GPU test: {error}");
                return;
            }
        };
        let image = renderer
            .draw(&solid_red_bg0())
            .expect("render")
            .expect("supported frame");
        assert_eq!(image.width, 240);
        assert_eq!(image.height, 160);
        assert_eq!(image.pixels[0], 0x00F8_0000);
    }
}
