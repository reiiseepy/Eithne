use std::collections::HashMap;
use std::sync::Arc;

use bytemuck::{Pod, Zeroable};
use fontdue::{Font, FontSettings};
use wgpu::util::DeviceExt;
use winit::window::Window;

use crate::terminal::{Terminal, resolve_color};

/// sRGB → linear (the swapchain is *Srgb; shader outputs are linear, so
/// colours fed from Rust must be converted once, here, or they render
/// washed out — spec §7). Applied to every colour this file hands to the
/// GPU: cell fg/bg, cursor, selection, and header/tab text.
fn lin4(c: [f32; 4]) -> [f32; 4] {
    [c[0].powf(2.2), c[1].powf(2.2), c[2].powf(2.2), c[3]]
}

pub const DEFAULT_BG: [f32; 4] = [0.102, 0.071, 0.063, 1.0]; // #1A1210 (well)
pub const DEFAULT_FG: [f32; 4] = [1.0, 0.957, 0.925, 1.0]; // #FFF4EC
const SELECTION_BG: [f32; 4] = [0.851, 0.325, 0.118, 0.70]; // #D9531E @70%
const CURSOR_COLOR: [f32; 4] = [1.0, 0.690, 0.400, 0.90]; // #FFB066
/// Floating-card frame (modelled on the SteamIdPatcher window): a backdrop
/// margin around a sharp-edged frosted panel, header strip with title +
/// caption buttons across the top. When maximised the margin collapses to
/// 0, like there. Every UI radius is 0 (circles only in the backdrop).
///
/// All layout numbers live here once: Rust hit-testing uses them directly
/// and the background shader receives them through `Uniforms` (see
/// `layout_uniforms`), so drawing and hit-testing can never drift apart.
pub const CARD_MARGIN: f32 = 24.0;
const PAD_X: f32 = 62.0; // text left inset (spec R2); well is PAD_X-10 wide of it
const HEADER_H: f32 = 56.0;
const PAD_BOTTOM: f32 = 54.0;
/// Tab bar under the header: rectangles for each terminal tab + a square
/// "+" new-tab button.
pub const TAB_H: f32 = 28.0;
pub const TAB_W: f32 = 150.0;
const TAB_GAP: f32 = 8.0;
/// Vertical offset of the tab bar below the header.
const TAB_TOP_GAP: f32 = 4.0;
/// Horizontal inset of the header/tab content inside the card.
const CONTENT_INSET: f32 = 26.0;
const PAD_TOP: f32 = CARD_MARGIN + HEADER_H + TAB_TOP_GAP + TAB_H + 24.0; // 132
const ATLAS_SIZE: u32 = 1024;

/// Caption buttons in the header (36px circles like SteamIdPatcher's).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromeButton {
    Minimize,
    ToggleMaximize,
    Close,
}

pub fn chrome_button_centers(width: f32, maximized: bool) -> [(f32, f32); 3] {
    let margin = if maximized { 0.0 } else { CARD_MARGIN };
    let cy = margin + 28.0;
    let close_x = width - margin - 44.0;
    [(close_x - 80.0, cy), (close_x - 40.0, cy), (close_x, cy)]
}

pub fn chrome_button_at(
    width: f32,
    maximized: bool,
    x: f32,
    y: f32,
) -> Option<ChromeButton> {
    let [min, max, close] = chrome_button_centers(width, maximized);
    let hit = |c: (f32, f32)| (x - c.0).hypot(y - c.1) <= 18.0;
    if hit(close) {
        Some(ChromeButton::Close)
    } else if hit(max) {
        Some(ChromeButton::ToggleMaximize)
    } else if hit(min) {
        Some(ChromeButton::Minimize)
    } else {
        None
    }
}

pub fn is_title_drag_zone(width: f32, maximized: bool, x: f32, y: f32) -> bool {
    let margin = if maximized { 0.0 } else { CARD_MARGIN };
    y <= margin + HEADER_H && chrome_button_at(width, maximized, x, y).is_none()
}

/// Hit areas in the tab bar (centres must match `fs_bg` in GLASS_WGSL).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabHit {
    Tab(usize),
    Close(usize),
    New,
}

pub fn tab_bar_y(maximized: bool) -> f32 {
    let margin = if maximized { 0.0 } else { CARD_MARGIN };
    margin + HEADER_H + TAB_TOP_GAP
}

pub fn tab_hit(width: f32, maximized: bool, tab_count: usize, x: f32, y: f32) -> Option<TabHit> {
    let _ = width;
    let y0 = tab_bar_y(maximized);
    if y < y0 || y > y0 + TAB_H {
        return None;
    }
    let margin = if maximized { 0.0 } else { CARD_MARGIN };
    let start_x = margin + CONTENT_INSET;
    for i in 0..tab_count {
        let tx = start_x + i as f32 * (TAB_W + TAB_GAP);
        if x >= tx && x <= tx + TAB_W {
            if x >= tx + TAB_W - 26.0 {
                return Some(TabHit::Close(i));
            }
            return Some(TabHit::Tab(i));
        }
    }
    let new_x = start_x + tab_count as f32 * (TAB_W + TAB_GAP);
    if x >= new_x && x <= new_x + TAB_H {
        return Some(TabHit::New);
    }
    None
}

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct Uniforms {
    screen_size: [f32; 2],
    mouse_pos: [f32; 2],
    flags: [f32; 4], // [maximised, active_tab, tab_count, scale]
    layout_a: [f32; 4], // [card_margin, header_h, tab_h, tab_w]
    layout_b: [f32; 4], // [tab_gap, content_inset, pad_x, pad_top]
    layout_c: [f32; 4], // [pad_bottom, tab_top_gap, acrylic, unused]
}

/// The single source of layout truth: everything the background shader
/// needs, taken from the Rust constants above.
fn layout_uniforms(_scale: f32, acrylic: bool) -> ([f32; 4], [f32; 4], [f32; 4]) {
    (
        [CARD_MARGIN, HEADER_H, TAB_H, TAB_W],
        [TAB_GAP, CONTENT_INSET, PAD_X, PAD_TOP],
        [PAD_BOTTOM, TAB_TOP_GAP, if acrylic { 1.0 } else { 0.0 }, 0.0],
    )
}

#[repr(C)]
#[derive(Copy, Clone, Pod, Zeroable)]
struct QuadInstance {
    pos: [f32; 2],
    size: [f32; 2],
    uv_min: [f32; 2],
    uv_max: [f32; 2],
    color: [f32; 4],
    mode: u32,
    _pad: [u32; 3],
}

#[derive(Clone, Copy)]
struct GlyphEntry {
    uv_min: [f32; 2],
    uv_max: [f32; 2],
    width: f32,
    height: f32,
    xmin: f32,
    ymin: f32,
}

struct GlyphAtlas {
    texture: wgpu::Texture,
    next_x: u32,
    next_y: u32,
    row_height: u32,
    entries: HashMap<char, GlyphEntry>,
}

impl GlyphAtlas {
    fn new(device: &wgpu::Device) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("glyph_atlas"),
            size: wgpu::Extent3d {
                width: ATLAS_SIZE,
                height: ATLAS_SIZE,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        Self {
            texture,
            next_x: 1,
            next_y: 1,
            row_height: 0,
            entries: HashMap::new(),
        }
    }

    fn clear(&mut self) {
        self.next_x = 1;
        self.next_y = 1;
        self.row_height = 0;
        self.entries.clear();
    }

    fn get_or_insert(
        &mut self,
        queue: &wgpu::Queue,
        font: &Font,
        font_size: f32,
        ch: char,
    ) -> GlyphEntry {
        if let Some(&entry) = self.entries.get(&ch) {
            return entry;
        }

        let (metrics, bitmap) = font.rasterize(ch, font_size);
        let w = metrics.width as u32;
        let h = metrics.height as u32;

        if w == 0 || h == 0 {
            let empty = GlyphEntry {
                uv_min: [0.0, 0.0],
                uv_max: [0.0, 0.0],
                width: 0.0,
                height: 0.0,
                xmin: 0.0,
                ymin: 0.0,
            };
            self.entries.insert(ch, empty);
            return empty;
        }

        if self.next_x + w + 1 > ATLAS_SIZE {
            self.next_x = 1;
            self.next_y += self.row_height + 1;
            self.row_height = 0;
        }

        if self.next_y + h + 1 > ATLAS_SIZE {
            // Atlas full: reset and reuse.
            self.clear();
        }

        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: self.next_x,
                    y: self.next_y,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            &bitmap,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );

        let inv = 1.0 / ATLAS_SIZE as f32;
        let entry = GlyphEntry {
            uv_min: [self.next_x as f32 * inv, self.next_y as f32 * inv],
            uv_max: [(self.next_x + w) as f32 * inv, (self.next_y + h) as f32 * inv],
            width: w as f32,
            height: h as f32,
            xmin: metrics.xmin as f32,
            ymin: metrics.ymin as f32,
        };

        self.next_x += w + 1;
        self.row_height = self.row_height.max(h);
        self.entries.insert(ch, entry);
        entry
    }
}

pub struct Renderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    bg_pipeline: wgpu::RenderPipeline,
    bg_bind_group: wgpu::BindGroup,
    uniform_buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
    instance_buffer: wgpu::Buffer,
    instance_capacity: usize,
    atlas: GlyphAtlas,
    font: Font,
    pub font_size: f32,
    pub cell_w: f32,
    pub cell_h: f32,
    pub baseline: f32,
    pub scale: f32,
    /// Offscreen target + staging buffer for layered presentation.
    offscreen: Option<wgpu::Texture>,
    staging: Option<wgpu::Buffer>,
    staged_size: (u32, u32),
    /// Per-pixel-alpha layered presenter bound to the HWND.
    presenter: Option<crate::layered::LayeredPresenter>,
    mode: PresentMode,
    /// True when rendering premultiplied alpha for layered presentation
    /// (vs. the opaque fallback path).
    pub acrylic: bool,
}

/// Presentation mode. DirectComposition (real DWM acrylic blur) is
/// unavailable on this machine — `DCompositionCreateDevice2` returns
/// E_NOINTERFACE on Win11 preview builds — so transparency comes from the
/// layered-window presenter instead: live see-through over the desktop
/// (sharp, no DWM blur) with the tint baked into the shader. Any failure
/// falls back to the opaque HWND surface with the procedural scene.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PresentMode {
    /// Offscreen render + UpdateLayeredWindow (true per-pixel alpha).
    Layered,
    /// Plain wgpu surface, opaque procedural scene.
    Opaque,
}

impl Renderer {
    pub fn new(window: Arc<Window>) -> Result<Self, String> {
        let size = window.inner_size();
        let scale = window.scale_factor() as f32;

        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::DX12,
            ..Default::default()
        });

        // Transparency route (opt-in): wgpu surfaces are opaque-only on
        // Windows, so layered presentation renders offscreen and presents
        // via UpdateLayeredWindow. This proved unreliable on the target
        // machine (blank/white window), so it is now disabled by default;
        // set EITHNE_LAYERED=1 to experiment. The default path is the
        // proven opaque HWND surface + procedural scene.
        let no_acrylic = std::env::var_os("EITHNE_NO_ACRYLIC").is_some()
            || std::env::var_os("EITHNE_LAYERED").is_none();
        let surface = instance
            .create_surface(window.clone())
            .map_err(|e| format!("create_surface failed: {e}"))?;
        let _acrylic = false; // decided after device creation (below)

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
        }))
        .map_err(|e| format!("request_adapter failed: {e}"))?;

        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("eithne_device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                memory_hints: Default::default(),
                trace: wgpu::Trace::Off,
            },
        ))
        .map_err(|e| format!("request_device failed: {e}"))?;

        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .ok_or_else(|| "Surface unsupported by adapter".to_string())?;
        config.present_mode = wgpu::PresentMode::Fifo;
        surface.configure(&device, &config);

        // Decide presentation mode now that we have a device: layered
        // (offscreen + UpdateLayeredWindow) unless disabled or it fails.
        let (mode, acrylic, presenter) = if no_acrylic {
            (PresentMode::Opaque, false, None)
        } else {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            let hwnd = match window.window_handle() {
                Ok(h) => match h.as_raw() {
                    RawWindowHandle::Win32(w) => w.hwnd.get(),
                    _ => 0,
                },
                Err(_) => 0,
            };
            match crate::layered::LayeredPresenter::new(hwnd) {
                Some(p) => {
                    crate::layered::set_acrylic(hwnd);
                    (PresentMode::Layered, true, Some(p))
                }
                None => (PresentMode::Opaque, false, None),
            }
        };
        let offscreen = (mode == PresentMode::Layered).then(|| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some("eithne_offscreen"),
                size: wgpu::Extent3d {
                    width: config.width.max(1),
                    height: config.height.max(1),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: config.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            })
        });
        let staging = (mode == PresentMode::Layered).then(|| {
            let pitch = ((config.width.max(1) as usize * 4 + 255) & !255) as u64;
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("eithne_staging"),
                size: pitch * config.height.max(1) as u64,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });

        let font = load_system_font()?;
        let font_size = (15.0 * scale).round().max(10.0);
        let (cell_w, cell_h, baseline) = measure_cell(&font, font_size);

        let atlas = GlyphAtlas::new(&device);
        let atlas_view = atlas
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        let (layout_a, layout_b, layout_c) = layout_uniforms(scale, acrylic);
        let uniforms = Uniforms {
            screen_size: [config.width as f32, config.height as f32],
            mouse_pos: [-100.0, -100.0],
            flags: [0.0, 0.0, 1.0, scale],
            layout_a,
            layout_b,
            layout_c,
        };
        let uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("uniforms"),
            contents: bytemuck::bytes_of(&uniforms),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("eithne_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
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
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("eithne_bg"),
            layout: &bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: uniform_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&atlas_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("eithne_shader"),
            source: wgpu::ShaderSource::Wgsl(SHADER_WGSL.into()),
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("eithne_pipeline_layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });

        let instance_layout = wgpu::VertexBufferLayout {
            array_stride: std::mem::size_of::<QuadInstance>() as wgpu::BufferAddress,
            step_mode: wgpu::VertexStepMode::Instance,
            attributes: &[
                wgpu::VertexAttribute {
                    offset: 0,
                    shader_location: 0,
                    format: wgpu::VertexFormat::Float32x2,
                },
                wgpu::VertexAttribute {
                    offset: 8,
                    shader_location: 1,
                    format: wgpu::VertexFormat::Float32x2,
                },
                wgpu::VertexAttribute {
                    offset: 16,
                    shader_location: 2,
                    format: wgpu::VertexFormat::Float32x2,
                },
                wgpu::VertexAttribute {
                    offset: 24,
                    shader_location: 3,
                    format: wgpu::VertexFormat::Float32x2,
                },
                wgpu::VertexAttribute {
                    offset: 32,
                    shader_location: 4,
                    format: wgpu::VertexFormat::Float32x4,
                },
                wgpu::VertexAttribute {
                    offset: 48,
                    shader_location: 5,
                    format: wgpu::VertexFormat::Uint32,
                },
            ],
        };

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("eithne_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[instance_layout],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: config.format,
                    // Premultiplied (acrylic) or straight (opaque fallback):
                    // shaders premultiply when acrylic is on (uniform flag).
                    blend: Some(if acrylic {
                        wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING
                    } else {
                        wgpu::BlendState::ALPHA_BLENDING
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        // Background pass: full-screen Winter mesh gradient + floating card
        // (see GLASS_WGSL). Reuses the same uniform buffer.
        let bg_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("eithne_bg_layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let bg_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("eithne_bg_bind_group"),
            layout: &bg_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });
        let bg_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("eithne_glass_shader"),
            source: wgpu::ShaderSource::Wgsl(GLASS_WGSL.into()),
        });
        let bg_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("eithne_bg_pipeline_layout"),
                bind_group_layouts: &[&bg_layout],
                push_constant_ranges: &[],
            });
        let bg_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("eithne_bg_pipeline"),
            layout: Some(&bg_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &bg_shader,
                entry_point: Some("vs_bg"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &bg_shader,
                entry_point: Some("fs_bg"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: config.format,
                    // Background pass composites internally (over()), so in
                    // acrylic mode it must REPLACE; fallback blends over
                    // the taupe clear colour.
                    blend: Some(if acrylic {
                        wgpu::BlendState {
                            color: wgpu::BlendComponent {
                                src_factor: wgpu::BlendFactor::One,
                                dst_factor: wgpu::BlendFactor::Zero,
                                operation: wgpu::BlendOperation::Add,
                            },
                            alpha: wgpu::BlendComponent {
                                src_factor: wgpu::BlendFactor::One,
                                dst_factor: wgpu::BlendFactor::Zero,
                                operation: wgpu::BlendOperation::Add,
                            },
                        }
                    } else {
                        wgpu::BlendState::ALPHA_BLENDING
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let instance_capacity = 8192;
        let instance_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("instances"),
            size: (instance_capacity * std::mem::size_of::<QuadInstance>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        Ok(Self {
            surface,
            device,
            queue,
            config,
            pipeline,
            bg_pipeline,
            bg_bind_group,
            uniform_buffer,
            bind_group,
            instance_buffer,
            instance_capacity,
            atlas,
            font,
            font_size,
            cell_w,
            cell_h,
            baseline,
            scale,
            offscreen,
            staging,
            staged_size: (0, 0),
            presenter,
            mode,
            acrylic,
        })
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
        if self.mode == PresentMode::Layered {
            self.offscreen = Some(self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("eithne_offscreen"),
                size: wgpu::Extent3d {
                    width: width.max(1),
                    height: height.max(1),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.config.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            }));
            let pitch = ((width.max(1) as usize * 4 + 255) & !255) as u64;
            self.staging = Some(self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("eithne_staging"),
                size: pitch * height.max(1) as u64,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
        }
        let (layout_a, layout_b, layout_c) = layout_uniforms(self.scale, self.acrylic);
        let uniforms = Uniforms {
            screen_size: [width as f32, height as f32],
            mouse_pos: [-100.0, -100.0],
            flags: [0.0, 0.0, 1.0, self.scale],
            layout_a,
            layout_b,
            layout_c,
        };
        self.queue
            .write_buffer(&self.uniform_buffer, 0, bytemuck::bytes_of(&uniforms));
    }

    pub fn grid_dimensions(&self, width: u32, height: u32) -> (u16, u16) {
        let usable_w = (width as f32 - PAD_X * 2.0).max(self.cell_w);
        let usable_h = (height as f32 - PAD_TOP - PAD_BOTTOM).max(self.cell_h);
        let cols = (usable_w / self.cell_w).floor().max(2.0) as u16;
        let rows = (usable_h / self.cell_h).floor().max(2.0) as u16;
        (cols, rows)
    }

    pub fn pixel_to_cell(&self, x: f32, y: f32, cols: usize, rows: usize) -> (usize, usize) {
        let c = ((x - PAD_X) / self.cell_w).floor().max(0.0) as usize;
        let r = ((y - PAD_TOP) / self.cell_h).floor().max(0.0) as usize;
        (c.min(cols.saturating_sub(1)), r.min(rows.saturating_sub(1)))
    }

    pub fn render(
        &mut self,
        term: &Terminal,
        mouse_pos: [f32; 2],
        maximized: bool,
        tab_labels: &[String],
        active_tab: usize,
    ) {
        // Per-frame uniforms for the glass background (card + tab state).
        let (layout_a, layout_b, layout_c) = layout_uniforms(self.scale, self.acrylic);
        self.queue.write_buffer(
            &self.uniform_buffer,
            0,
            bytemuck::bytes_of(&Uniforms {
                screen_size: [self.config.width as f32, self.config.height as f32],
                mouse_pos,
                flags: [
                    if maximized { 1.0 } else { 0.0 },
                    active_tab as f32,
                    tab_labels.len() as f32,
                    self.scale,
                ],
                layout_a,
                layout_b,
                layout_c,
            }),
        );

        let mut instances = Vec::with_capacity(term.cols * term.rows * 2);

        // Pass 1: Cell backgrounds & selection highlights.
        for r in 0..term.rows {
            let row = term.visible_row(r);
            let y = PAD_TOP + r as f32 * self.cell_h;
            for c in 0..term.cols.min(row.len()) {
                let cell = &row[c];
                let x = PAD_X + c as f32 * self.cell_w;

                let mut fg = lin4(resolve_color(cell.attrs.fg, DEFAULT_FG, DEFAULT_BG));
                let mut bg = lin4(resolve_color(cell.attrs.bg, DEFAULT_FG, DEFAULT_BG));
                if cell.attrs.inverse {
                    std::mem::swap(&mut fg, &mut bg);
                }

                let selected = term.selection.is_some_and(|s| s.contains(c, r));
                if selected {
                    bg = lin4(SELECTION_BG);
                }

                if bg != DEFAULT_BG || selected {
                    instances.push(QuadInstance {
                        pos: [x, y],
                        size: [self.cell_w, self.cell_h],
                        uv_min: [0.0, 0.0],
                        uv_max: [0.0, 0.0],
                        color: bg,
                        mode: 0,
                        _pad: [0; 3],
                    });
                }

                if cell.attrs.underline {
                    instances.push(QuadInstance {
                        pos: [x, y + self.cell_h - 2.0],
                        size: [self.cell_w, 1.5],
                        uv_min: [0.0, 0.0],
                        uv_max: [0.0, 0.0],
                        color: fg,
                        mode: 0,
                        _pad: [0; 3],
                    });
                }
            }
        }

        // Cursor (only when viewing bottom of scrollback).
        if term.cursor_visible && term.scroll_offset == 0 {
            let cx = PAD_X + term.cursor_x as f32 * self.cell_w;
            let cy = PAD_TOP + term.cursor_y as f32 * self.cell_h;
            instances.push(QuadInstance {
                pos: [cx, cy],
                size: [self.cell_w.max(2.0), self.cell_h],
                uv_min: [0.0, 0.0],
                uv_max: [0.0, 0.0],
                color: lin4(CURSOR_COLOR),
                mode: 0,
                _pad: [0; 3],
            });
        }

        // Pass 2: Glyphs.
        for r in 0..term.rows {
            let row = term.visible_row(r);
            let y = PAD_TOP + r as f32 * self.cell_h;
            for c in 0..term.cols.min(row.len()) {
                let cell = &row[c];
                if cell.ch == ' ' || cell.ch == '\0' {
                    continue;
                }
                let x = PAD_X + c as f32 * self.cell_w;

                let mut fg = lin4(resolve_color(cell.attrs.fg, DEFAULT_FG, DEFAULT_BG));
                let mut bg = lin4(resolve_color(cell.attrs.bg, DEFAULT_FG, DEFAULT_BG));
                if cell.attrs.inverse {
                    std::mem::swap(&mut fg, &mut bg);
                }
                if cell.attrs.dim {
                    fg[3] *= 0.65;
                }

                let is_cursor_cell =
                    term.cursor_visible && term.scroll_offset == 0 && r == term.cursor_y && c == term.cursor_x;
                if is_cursor_cell {
                    fg = lin4(DEFAULT_BG);
                }

                let glyph = self
                    .atlas
                    .get_or_insert(&self.queue, &self.font, self.font_size, cell.ch);
                if glyph.width == 0.0 || glyph.height == 0.0 {
                    continue;
                }

                let gx = (x + glyph.xmin).round();
                let gy = (y + self.baseline - glyph.ymin - glyph.height).round();

                instances.push(QuadInstance {
                    pos: [gx, gy],
                    size: [glyph.width, glyph.height],
                    uv_min: glyph.uv_min,
                    uv_max: glyph.uv_max,
                    color: fg,
                    mode: 1,
                    _pad: [0; 3],
                });
            }
        }

        // Header text (SteamIdPatcher style): bold-ish title left, muted
        // subtitle under it. White on the dark header tint band (spec R3).
        {
            let margin = if maximized { 0.0 } else { CARD_MARGIN };
            let title_x = margin + CONTENT_INSET;
            let title_top = margin + 7.0;
            let subtitle_top = title_top + self.cell_h * 1.08;
            let texts: [(&str, f32, [f32; 4]); 2] = [
                ("eithne", title_x, lin4([1.0, 1.0, 1.0, 1.0])),
                (
                    "personalized shell",
                    title_x,
                    lin4([0.91, 0.91, 0.92, 0.95]),
                ),
            ];
            let tops = [title_top, subtitle_top];
            for (i, (text, start_x, color)) in texts.iter().enumerate() {
                let top = tops[i];
                let mut x = *start_x;
                for ch in text.chars() {
                    let glyph = self
                        .atlas
                        .get_or_insert(&self.queue, &self.font, self.font_size, ch);
                    if glyph.width > 0.0 && glyph.height > 0.0 {
                        let gx = (x + glyph.xmin).round();
                        let gy = (top + self.baseline - glyph.ymin - glyph.height).round();
                        instances.push(QuadInstance {
                            pos: [gx, gy],
                            size: [glyph.width, glyph.height],
                            uv_min: glyph.uv_min,
                            uv_max: glyph.uv_max,
                            color: *color,
                            mode: 1,
                            _pad: [0; 3],
                        });
                    }
                    x += self.cell_w;
                }
            }
        }

        // Tab bar text: labels + close "x" per tab, "+" for a new tab.
        {
            let margin = if maximized { 0.0 } else { CARD_MARGIN };
            let y0 = tab_bar_y(maximized);
            let top = y0 + (TAB_H - self.cell_h) / 2.0;
            let start_x = margin + CONTENT_INSET;
            let mut draw_text = |instances: &mut Vec<QuadInstance>,
                                 text: &str,
                                 mut x: f32,
                                 color: [f32; 4]| {
                for ch in text.chars() {
                    let glyph = self
                        .atlas
                        .get_or_insert(&self.queue, &self.font, self.font_size, ch);
                    if glyph.width > 0.0 && glyph.height > 0.0 {
                        let gx = (x + glyph.xmin).round();
                        let gy = (top + self.baseline - glyph.ymin - glyph.height).round();
                        instances.push(QuadInstance {
                            pos: [gx, gy],
                            size: [glyph.width, glyph.height],
                            uv_min: glyph.uv_min,
                            uv_max: glyph.uv_max,
                            color,
                            mode: 1,
                            _pad: [0; 3],
                        });
                    }
                    x += self.cell_w;
                }
            };
            for (i, label) in tab_labels.iter().enumerate() {
                let tx = start_x + i as f32 * (TAB_W + TAB_GAP);
                let fg = if i == active_tab {
                    lin4([0.102, 0.071, 0.063, 1.0]) // #1A1210 on orange
                } else {
                    lin4([1.0, 1.0, 1.0, 1.0]) // white on white@14%
                };
                draw_text(&mut instances, label, tx + 14.0, fg);
                // Centre the "x" in its 26px hit zone (tx+124..tx+150).
                draw_text(&mut instances, "x", tx + TAB_W - 26.0 + (26.0 - self.cell_w) / 2.0, fg);
            }
            let new_x = start_x + tab_labels.len() as f32 * (TAB_W + TAB_GAP);
            draw_text(
                &mut instances,
                "+",
                new_x + TAB_H / 2.0 - self.cell_w / 2.0,
                lin4([1.0, 1.0, 1.0, 1.0]),
            );
        }

        if instances.len() > self.instance_capacity {
            self.instance_capacity = instances.len().next_power_of_two();
            self.instance_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("instances"),
                size: (self.instance_capacity * std::mem::size_of::<QuadInstance>()) as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
        }
        if !instances.is_empty() {
            self.queue
                .write_buffer(&self.instance_buffer, 0, bytemuck::cast_slice(&instances));
        }

        // Acquire the render target: surface frame (opaque) or offscreen
        // texture (layered presentation reads it back below).
        let (view_owner, frame) = if self.mode == PresentMode::Layered {
            match &self.offscreen {
                Some(tex) => (
                    tex.create_view(&wgpu::TextureViewDescriptor::default()),
                    None,
                ),
                None => return,
            }
        } else {
            match self.surface.get_current_texture() {
                Ok(f) => {
                    let v = f
                        .texture
                        .create_view(&wgpu::TextureViewDescriptor::default());
                    (v, Some(f))
                }
                Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                    self.surface.configure(&self.device, &self.config);
                    return;
                }
                Err(_) => return,
            }
        };
        let view = &view_owner;
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("eithne_encoder"),
            });

        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("eithne_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(if self.acrylic {
                            // Transparent: DWM acrylic shows through.
                            wgpu::Color { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }
                        } else {
                            wgpu::Color { r: 0.340, g: 0.230, b: 0.198, a: 1.0 }
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });

            pass.set_pipeline(&self.bg_pipeline);
            pass.set_bind_group(0, &self.bg_bind_group, &[]);
            pass.draw(0..3, 0..1);

            if !instances.is_empty() {
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &self.bind_group, &[]);
                pass.set_vertex_buffer(0, self.instance_buffer.slice(..));
                pass.draw(0..6, 0..instances.len() as u32);
            }
        }

        if self.mode == PresentMode::Layered {
            // Copy offscreen -> staging (same encoder, submitted once),
            // map, and push via UpdateLayeredWindow.
            let (w, h) = (self.config.width.max(1), self.config.height.max(1));
            let pitch = ((w as usize * 4 + 255) & !255) as u32;
            if let (Some(tex), Some(staging)) = (&self.offscreen, &self.staging) {
                encoder.copy_texture_to_buffer(
                    wgpu::TexelCopyTextureInfo {
                        texture: tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyBufferInfo {
                        buffer: staging,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(pitch),
                            rows_per_image: Some(h),
                        },
                    },
                    wgpu::Extent3d {
                        width: w,
                        height: h,
                        depth_or_array_layers: 1,
                    },
                );
                self.queue.submit(std::iter::once(encoder.finish()));
                let slice = staging.slice(..);
                let (tx, rx) = std::sync::mpsc::channel();
                slice.map_async(wgpu::MapMode::Read, move |r| {
                    let _ = tx.send(r);
                });
                let _ = self.device.poll(wgpu::PollType::Wait);
                if let Ok(Ok(())) = rx.recv() {
                    let presented = {
                        let data = slice.get_mapped_range();
                        self.presenter
                            .as_mut()
                            .is_some_and(|p| p.present(&data, w, h, pitch as usize))
                    };
                    staging.unmap();
                    if !presented {
                        // Layered present failed: show the frame on the
                        // surface instead (opaque fallback, next redraw
                        // re-renders straight into it via mode switch).
                        self.mode = PresentMode::Opaque;
                        self.acrylic = false;
                    }
                    return;
                }
            }
            return;
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        if let Some(f) = frame {
            f.present();
        }
    }
}

fn measure_cell(font: &Font, font_size: f32) -> (f32, f32, f32) {
    let m = font.metrics('M', font_size);
    let cell_w = m.advance_width.ceil().max(6.0);
    if let Some(lm) = font.horizontal_line_metrics(font_size) {
        let cell_h = (lm.ascent - lm.descent + lm.line_gap).ceil().max(10.0);
        let baseline = lm.ascent.ceil();
        (cell_w, cell_h, baseline)
    } else {
        let cell_h = (font_size * 1.25).ceil();
        (cell_w, cell_h, (font_size * 0.9).ceil())
    }
}

fn load_system_font() -> Result<Font, String> {
    let candidates = [
        r"C:\Windows\Fonts\CascadiaMono.ttf",
        r"C:\Windows\Fonts\consola.ttf",
        r"C:\Windows\Fonts\lucon.ttf",
        r"C:\Windows\Fonts\cour.ttf",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path)
            && let Ok(font) = Font::from_bytes(bytes, FontSettings::default()) {
                return Ok(font);
            }
    }
    Err("Could not load any monospace font from C:\\Windows\\Fonts".to_string())
}

const SHADER_WGSL: &str = r#"
struct Uniforms {
    screen_size: vec2<f32>,
    mouse_pos: vec2<f32>,
    flags: vec4<f32>,
    layout_a: vec4<f32>,
    layout_b: vec4<f32>,
    layout_c: vec4<f32>,
};

@group(0) @binding(0) var<uniform> uniforms: Uniforms;
@group(0) @binding(1) var atlas_tex: texture_2d<f32>;
@group(0) @binding(2) var atlas_samp: sampler;

struct Instance {
    @location(0) pos: vec2<f32>,
    @location(1) size: vec2<f32>,
    @location(2) uv_min: vec2<f32>,
    @location(3) uv_max: vec2<f32>,
    @location(4) color: vec4<f32>,
    @location(5) mode: u32,
};

struct VsOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) @interpolate(flat) mode: u32,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32, inst: Instance) -> VsOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    let corner = corners[vid];
    let px = inst.pos + corner * inst.size;
    let ndc = vec2<f32>(
        (px.x / uniforms.screen_size.x) * 2.0 - 1.0,
        1.0 - (px.y / uniforms.screen_size.y) * 2.0,
    );

    var out: VsOut;
    out.clip_pos = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = mix(inst.uv_min, inst.uv_max, corner);
    out.color = inst.color;
    out.mode = inst.mode;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let acrylic = uniforms.layout_c.z > 0.5;
    if (in.mode == 0u) {
        if (acrylic) {
            return vec4<f32>(in.color.rgb * in.color.a, in.color.a);
        }
        return in.color;
    }
    let alpha = textureSample(atlas_tex, atlas_samp, in.uv).r;
    let a = in.color.a * alpha;
    if (acrylic) {
        return vec4<f32>(in.color.rgb * a, a);
    }
    return vec4<f32>(in.color.rgb, a);
}
"#;

/// Full-screen background modelled on the SteamIdPatcher floating card:
/// borderless sharp-cornered window over a warm taupe backdrop with glossy
/// orange spheres and rings, a frosted glass panel (blurred scene inside),
/// a dark recessed well behind the terminal text, and caption buttons
/// (— ▢ ✕) in the header. Centres must match `chrome_button_centers`
/// above. Values are linear (the surface is *Srgb), converted from the
/// sRGB palette hexes via `lin()`.
const GLASS_WGSL: &str = r#"
struct Uniforms {
    screen_size: vec2<f32>,
    mouse_pos: vec2<f32>,
    flags: vec4<f32>,
    layout_a: vec4<f32>,
    layout_b: vec4<f32>,
    layout_c: vec4<f32>,
};

@group(0) @binding(0) var<uniform> uniforms: Uniforms;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_bg(@builtin(vertex_index) vid: u32) -> VsOut {
    var corners = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    let xy = corners[vid];
    var out: VsOut;
    out.pos = vec4<f32>(xy, 0.0, 1.0);
    out.uv = xy * 0.5 + 0.5;
    return out;
}

fn over(dst: vec4<f32>, src: vec4<f32>) -> vec4<f32> {
    let a = src.a + dst.a * (1.0 - src.a);
    if (a <= 0.0001) { return vec4<f32>(0.0); }
    let rgb = (src.rgb * src.a + dst.rgb * dst.a * (1.0 - src.a)) / a;
    return vec4<f32>(rgb, a);
}

fn noise(p: vec2<f32>) -> f32 {
    // Cheap deterministic hash → [-1, 1], for the panel's faint grain.
    let n = sin(dot(p, vec2<f32>(127.1, 311.7)) * 43758.5453);
    return fract(n) * 2.0 - 1.0;
}

fn sd_rbox(p: vec2<f32>, b: vec2<f32>, r: f32) -> f32 {
    let q = abs(p) - b + vec2<f32>(r);
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

fn sd_seg(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = p - a;
    let ba = b - a;
    let h = clamp(dot(pa, ba) / dot(ba, ba), 0.0, 1.0);
    return length(pa - ba * h);
}

fn blob(p: vec2<f32>, c: vec2<f32>, r: f32) -> f32 {
    let d = length(p - c) / r;
    return exp(-d * d * 2.6);
}

fn inv_step(edge0: f32, edge1: f32, x: f32) -> f32 {
    return 1.0 - smoothstep(edge0, edge1, x);
}

fn draw_button(p: vec2<f32>, c: vec2<f32>, kind: u32, _mouse: vec2<f32>) -> vec4<f32> {
    // Plain default-style caption glyphs: no hover disc, no colour effects.
    var acc = vec4<f32>(0.0);
    var g = 0.0;
    if (kind == 0u) {
        g = inv_step(-1.0, 1.0, sd_rbox(p - c, vec2<f32>(5.0, 1.4), 0.0));
    } else if (kind == 1u) {
        g = inv_step(0.5, 1.4, abs(sd_rbox(p - c, vec2<f32>(4.6, 4.6), 0.0)));
    } else {
        let d1 = sd_seg(p, c + vec2<f32>(-4.6, -4.6), c + vec2<f32>(4.6, 4.6));
        let d2 = sd_seg(p, c + vec2<f32>(-4.6, 4.6), c + vec2<f32>(4.6, -4.6));
        g = inv_step(0.4, 1.3, min(d1, d2));
    }
    acc = over(acc, vec4<f32>(vec3<f32>(1.0), g * 0.95));
    return acc;
}

fn lin(hex: vec3<f32>) -> vec3<f32> {
    // hex holds sRGB 0..1 components; convert to linear for the *Srgb surface.
    return pow(hex, vec3<f32>(2.2));
}

fn sphere_col(p: vec2<f32>, c: vec2<f32>, r: f32) -> vec3<f32> {
    let hi = lin(vec3<f32>(1.0, 0.769, 0.420));       // #FFC46B
    let body = lin(vec3<f32>(1.0, 0.541, 0.180));     // #FF8A2E
    let shadow = lin(vec3<f32>(0.851, 0.325, 0.118)); // #D9531E

    let n = p - c;
    let hl = exp(-dot(n - vec2<f32>(r * 0.38, -r * 0.38), n - vec2<f32>(r * 0.38, -r * 0.38)) / (r * r * 0.55));
    let shade = clamp(0.5 + (n.x * 0.7 - n.y) / max(r, 1.0), 0.0, 1.0);
    var col = mix(body, shadow, smoothstep(0.15, 0.85, shade));
    col = mix(col, hi, clamp(hl * 1.15, 0.0, 1.0));
    return col;
}

fn sphere_mask(p: vec2<f32>, c: vec2<f32>, r: f32, softness: f32) -> f32 {
    return inv_step(r - softness, r + softness, length(p - c));
}

fn ring(p: vec2<f32>, c: vec2<f32>, r: f32, tube: f32, softness: f32) -> vec3<f32> {
    let body = lin(vec3<f32>(1.0, 0.541, 0.180));     // #FF8A2E
    let hi = lin(vec3<f32>(1.0, 0.769, 0.420));       // #FFC46B
    let d = abs(length(p - c) - r);
    let mask = inv_step(tube - softness, tube + softness, d);
    let n = p - c;
    let hl = exp(-dot(n - vec2<f32>(r * 0.38, -r * 0.38), n - vec2<f32>(r * 0.38, -r * 0.38)) / (r * r * 0.55));
    return mix(body, hi, clamp(hl * 1.1, 0.0, 1.0)) * mask;
}

/// The whole warm backdrop: taupe gradient + orange spheres and rings.
/// Positions are fractions of window size; radii are fractions of height.
/// `softness` feathers every shape edge (1.5 crisp outside the panel,
/// scaled blur reach inside it — see fs_bg).
fn scene(p: vec2<f32>, size: vec2<f32>, softness: f32) -> vec3<f32> {
    let t = p.y / max(size.y, 1.0);
    let col_tl = lin(vec3<f32>(0.725, 0.706, 0.682)); // #B9B4AE
    let col_bot = lin(vec3<f32>(0.612, 0.514, 0.478)); // #9C837A
    var col = mix(col_tl, col_bot, smoothstep(0.05, 1.0, t));

    let h = max(size.y, 1.0);
    col = mix(col, sphere_col(p, vec2<f32>(size.x * 0.80, size.y * 0.02), h * 0.32), sphere_mask(p, vec2<f32>(size.x * 0.80, size.y * 0.02), h * 0.32, softness));
    col = mix(col, sphere_col(p, vec2<f32>(size.x * 0.10, size.y * 0.92), h * 0.24), sphere_mask(p, vec2<f32>(size.x * 0.10, size.y * 0.92), h * 0.24, softness));
    col = mix(col, sphere_col(p, vec2<f32>(size.x * 0.07, size.y * 0.50), h * 0.06), sphere_mask(p, vec2<f32>(size.x * 0.07, size.y * 0.50), h * 0.06, softness));
    col = mix(col, sphere_col(p, vec2<f32>(size.x * 0.97, size.y * 0.62), h * 0.07), sphere_mask(p, vec2<f32>(size.x * 0.97, size.y * 0.62), h * 0.07, softness));
    col = mix(col, ring(p, vec2<f32>(size.x * 0.36, size.y * 0.10), h * 0.14, h * 0.035, softness), 0.9);
    col = mix(col, ring(p, vec2<f32>(size.x * 0.60, size.y * 0.86), h * 0.13, h * 0.035, softness), 0.9);
    return col;
}

@fragment
fn fs_bg(in: VsOut) -> @location(0) vec4<f32> {
    let size = uniforms.screen_size;
    let p = vec2<f32>(in.uv.x, 1.0 - in.uv.y) * size;
    let maxi = uniforms.flags.x;
    let active_tab = uniforms.flags.y;
    let tab_count = uniforms.flags.z;
    let mouse = uniforms.mouse_pos;

    // Panel geometry (4px nearly-sharp corners). Layout comes from the
    // shared uniforms (layout_uniforms in Rust) — margin 0 when maximised.
    let margin = mix(uniforms.layout_a.x, 0.0, maxi);
    let acrylic = uniforms.layout_c.z > 0.5;
    let d = sd_rbox(p - size * 0.5, size * 0.5 - vec2<f32>(margin), 4.0);
    let inside = inv_step(-1.0, 1.0, d);

    // Real acrylic: outside the panel is fully transparent (DWM blurs the
    // live desktop behind it); inside is a dark frosted tint over that
    // blur. Opaque fallback keeps the procedural warm scene.
    let crisp = scene(p, size, 1.5);
    var out = select(vec4<f32>(crisp, 1.0), vec4<f32>(0.0), acrylic);
    if (!acrylic) {
        let shadow = exp(-max(d, 0.0) * 0.055) * (1.0 - inside) * (1.0 - maxi);
        out = over(out, vec4<f32>(vec3<f32>(0.0), shadow * 0.5));
        var panel_col = mix(crisp, vec3<f32>(1.0), 0.12);
        panel_col *= 1.0 + noise(floor(p)) * 0.015;
        out = over(out, vec4<f32>(panel_col, inside));
    } else {
        // Medium frost: dark #1A1210 tint at 55% over the live acrylic.
        out = over(out, vec4<f32>(
            lin(vec3<f32>(0.102, 0.071, 0.063)),
            inside * 0.55,
        ));
    }

    // Dark recessed well behind the terminal text: x PAD_X-10..w-PAD_X+10,
    // y PAD_TOP-12..h-PAD_BOTTOM+10 in both window states (spec R2), so the
    // text grid never leaves it.
    let pad_x = uniforms.layout_b.z;
    let pad_top = uniforms.layout_b.w;
    let pad_bottom = uniforms.layout_c.x;
    let well_c = vec2<f32>(size.x * 0.5, (pad_top - 12.0 + size.y - pad_bottom + 10.0) * 0.5);
    let well_h = vec2<f32>((size.x - 2.0 * (pad_x - 10.0)) * 0.5, (size.y - pad_bottom + 10.0 - (pad_top - 12.0)) * 0.5);
    let wd = sd_rbox(p - well_c, well_h, 4.0);
    let well_a = select(0.62, 0.70, acrylic);
    out = over(out, vec4<f32>(lin(vec3<f32>(0.102, 0.071, 0.063)), inv_step(-1.0, 1.0, wd) * well_a)); // #1A1210
    let wring = inv_step(0.5, 1.3, abs(wd + 0.5));
    out = over(out, vec4<f32>(vec3<f32>(1.0), wring * 0.16));

    // Dark tint band behind header + tab bar: white text on light taupe
    // would be unreadable (spec R3).
    let header_h = uniforms.layout_a.y;
    let tab_h = uniforms.layout_a.z;
    let tab_w = uniforms.layout_a.w;
    let tab_gap = uniforms.layout_b.x;
    let content_inset = uniforms.layout_b.y;
    let tab_top_gap = uniforms.layout_c.y;
    let band_h = header_h + tab_top_gap + tab_h;
    let band_d = sd_rbox(
        p - vec2<f32>(size.x * 0.5, margin + band_h * 0.5),
        vec2<f32>(size.x * 0.5 - margin, band_h * 0.5),
        4.0,
    );
    let band_a = select(0.30, 0.75, acrylic);
    out = over(out, vec4<f32>(
        lin(vec3<f32>(0.102, 0.071, 0.063)),
        inv_step(-1.0, 1.0, band_d) * band_a * inside,
    ));

    // Tab bar rectangles + square new-tab button (match tab_hit in Rust).
    let tab_cy = margin + header_h + tab_top_gap + tab_h * 0.5;
    let tab_start_x = margin + content_inset;
    for (var i = 0u; i < 16u; i++) {
        if (f32(i) >= tab_count) { break; }
        let tc = vec2<f32>(tab_start_x + f32(i) * (tab_w + tab_gap) + tab_w * 0.5, tab_cy);
        let td = sd_rbox(p - tc, vec2<f32>(tab_w * 0.5, tab_h * 0.5), 4.0);
        var fill = vec3<f32>(1.0);
        var fa = 0.14; // inactive fallback: white at 14%
        var ring_a = 0.45;
        if (acrylic) {
            // Glass mode: dark fill so white labels pass contrast over
            // bright wallpaper (audit: white@14% tops out ~3.5:1).
            fill = lin(vec3<f32>(0.102, 0.071, 0.063));
            fa = 0.30;
        }
        if (f32(i) == active_tab) {
            fill = lin(vec3<f32>(1.0, 0.541, 0.180)); // #FF8A2E
            fa = 0.95;
            ring_a = 0.25;
        }
        out = over(out, vec4<f32>(fill, inv_step(-1.0, 1.0, td) * fa));
        let tring = inv_step(0.5, 1.2, abs(td + 0.5));
        out = over(out, vec4<f32>(vec3<f32>(1.0), tring * ring_a));
    }
    let new_c = vec2<f32>(tab_start_x + tab_count * (tab_w + tab_gap) + tab_h * 0.5, tab_cy);
    let nd = sd_rbox(p - new_c, vec2<f32>(tab_h * 0.5, tab_h * 0.5), 4.0);
    let new_fill = select(vec3<f32>(1.0), lin(vec3<f32>(0.102, 0.071, 0.063)), acrylic);
    let new_a = select(0.14, 0.30, acrylic);
    out = over(out, vec4<f32>(new_fill, inv_step(-1.0, 1.0, nd) * new_a));
    let nring = inv_step(0.5, 1.2, abs(nd + 0.5));
    out = over(out, vec4<f32>(vec3<f32>(1.0), nring * 0.45));

    // Caption buttons in the header (centres match chrome_button_centers).
    let close_c = vec2<f32>(size.x - margin - 44.0, margin + 28.0);
    out = over(out, draw_button(p, close_c - vec2<f32>(80.0, 0.0), 0u, mouse));
    out = over(out, draw_button(p, close_c - vec2<f32>(40.0, 0.0), 1u, mouse));
    out = over(out, draw_button(p, close_c, 2u, mouse));

    // Card border LAST (after the header band it would otherwise erase
    // the top edge), then premultiply for the composition swapchain.
    let ring = inv_step(0.3, 0.9, abs(d + 0.4));
    out = over(out, vec4<f32>(vec3<f32>(1.0), ring * 0.45));

    if (acrylic) {
        return vec4<f32>(out.rgb * out.a, out.a);
    }
    return out;
}
"#;
