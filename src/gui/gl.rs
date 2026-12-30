//! Drawing a frame with the GPU (OpenGL 3.3 or OpenGL ES 3.0, loaded at run
//! time). Everything is a rectangle with a few parameters, drawn many at a
//! time; one small shader does plain fills, round corners, lines, glyphs and
//! images. Glyphs live together in one texture, images in their own.

use std::collections::HashMap;
use std::ffi::CString;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::{Arc, Weak};

use anyhow::{Context as _, Result, anyhow, bail};
use cosmic_text::{CacheKey, SwashContent};
use glow::HasContext;
use glutin::config::{ConfigTemplateBuilder, GlConfig};
use glutin::context::{
    ContextApi, ContextAttributesBuilder, NotCurrentGlContext, PossiblyCurrentContext, Version,
};
use glutin::display::{GetGlDisplay, GlDisplay};
use glutin::surface::{GlSurface, Surface, SurfaceAttributesBuilder, SwapInterval, WindowSurface};
use tiny_skia::Pixmap;
use winit::event_loop::ActiveEventLoop;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Window, WindowAttributes};

use super::paint::{Canvas, Cmd, Rect, Rgba};
use super::text::Fonts;

/// The glyph texture's side.
const ATLAS: i32 = 2048;
/// The largest image shown (the image viewer's limit).
const MAX_IMAGE: i32 = 4096;

const VERTEX: &str = r#"
layout(location = 0) in vec4 dst;
layout(location = 1) in vec4 uv;
layout(location = 2) in vec4 color;
layout(location = 3) in vec4 shape;
layout(location = 4) in vec4 params;
uniform vec2 size;
out vec2 v_pos;
out vec2 v_uv;
flat out vec4 v_color;
flat out vec4 v_shape;
flat out vec4 v_params;
void main() {
    vec2 corner = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    v_pos = dst.xy + corner * dst.zw;
    v_uv = uv.xy + corner * uv.zw;
    v_color = color;
    v_shape = shape;
    v_params = params;
    vec2 p = v_pos / size * 2.0 - 1.0;
    gl_Position = vec4(p.x, -p.y, 0.0, 1.0);
}
"#;

/// Colours are premultiplied throughout.
const FRAGMENT: &str = r#"
in vec2 v_pos;
in vec2 v_uv;
flat in vec4 v_color;
flat in vec4 v_shape;
flat in vec4 v_params; // kind, radius, stroke
uniform sampler2D tex;
out vec4 frag;
// Distance to a box with round corners; negative inside.
float box_distance(vec4 box, float radius) {
    vec2 half_size = box.zw * 0.5;
    vec2 q = abs(v_pos - box.xy - half_size) - half_size + radius;
    return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - radius;
}
// Distance to the line from ends.xy to ends.zw.
float line_distance(vec4 ends) {
    vec2 ab = ends.zw - ends.xy;
    vec2 ap = v_pos - ends.xy;
    float t = clamp(dot(ap, ab) / max(dot(ab, ab), 0.0001), 0.0, 1.0);
    return length(ap - ab * t);
}
void main() {
    vec4 texel = texture(tex, v_uv);
    int kind = int(v_params.x);
    float radius = v_params.y;
    float stroke = v_params.z;
    if (kind == 0) {
        frag = v_color;
    } else if (kind == 1) {
        frag = v_color * texel.a;
    } else if (kind == 2) {
        float cover = radius > 0.0 ? clamp(0.5 - box_distance(v_shape, radius), 0.0, 1.0) : 1.0;
        frag = texel * v_color.a * cover;
    } else if (kind == 3) {
        float d = box_distance(v_shape, radius);
        float cover = clamp(0.5 - d, 0.0, 1.0);
        if (stroke > 0.0) cover *= clamp(0.5 + d + stroke, 0.0, 1.0);
        frag = v_color * cover;
    } else {
        frag = v_color * clamp(0.5 + stroke * 0.5 - line_distance(v_shape), 0.0, 1.0);
    }
}
"#;

const FILL: f32 = 0.0;
const MASK: f32 = 1.0;
const IMAGE: f32 = 2.0;
const ROUND: f32 = 3.0;
const LINE: f32 = 4.0;

/// Floats per rectangle: five vec4.
const FLOATS: usize = 20;

/// Where a glyph is in the atlas, and relative to its origin.
#[derive(Clone, Copy)]
struct Slot {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    left: i32,
    top: i32,
    color: bool,
}

pub struct Painter {
    gl: glow::Context,
    program: glow::Program,
    size_uniform: Option<glow::UniformLocation>,
    buffer: glow::Buffer,
    atlas: glow::Texture,
    /// None: nothing to draw (a space).
    glyphs: HashMap<CacheKey, Option<Slot>>,
    /// Free space in the atlas: rows filled left to right, (x, y, height).
    shelf: (i32, i32, i32),
    /// By address; the weak reference keeps the address from being reused.
    images: HashMap<usize, (Weak<Pixmap>, glow::Texture)>,
    batch: Vec<f32>,
    /// The texture the batch uses (none yet: any will do).
    bound: Option<glow::Texture>,
    size: (u32, u32),
    /// Showing a frame waits for the screen (vsync, or the compositor).
    pub paced: bool,
    surface: Surface<WindowSurface>,
    context: PossiblyCurrentContext,
    /// Last: the surface is on it.
    _window: Rc<Window>,
}

impl Painter {
    /// Open the window with an OpenGL surface. Fails if there's no OpenGL,
    /// or (unless `force`) if it's only emulated.
    pub fn open(
        el: &ActiveEventLoop,
        attrs: WindowAttributes,
        force: bool,
    ) -> Result<(Rc<Window>, Painter)> {
        let template = ConfigTemplateBuilder::new()
            .with_alpha_size(0)
            .with_depth_size(0)
            .with_stencil_size(0);
        let (window, config) = glutin_winit::DisplayBuilder::new()
            .with_window_attributes(Some(attrs))
            .build(el, template, |configs| {
                // Edges are smoothed by the shader: no multisampling.
                configs
                    .min_by_key(|c| (c.num_samples(), c.alpha_size(), c.depth_size()))
                    .expect("at least one configuration")
            })
            .map_err(|e| anyhow!("{e}"))
            .context("finding OpenGL")?;
        let window = Rc::new(window.context("creating the window")?);
        let handle = window.window_handle().context("the window")?.as_raw();
        let display = config.display();

        let size = window.inner_size();
        let dim = |v: u32| NonZeroU32::new(v).unwrap_or(NonZeroU32::MIN);
        let surface_attrs = SurfaceAttributesBuilder::<WindowSurface>::new().build(
            handle,
            dim(size.width),
            dim(size.height),
        );
        let context_attrs = |api| {
            ContextAttributesBuilder::new()
                .with_context_api(api)
                .build(Some(handle))
        };
        // SAFETY: `handle` is the live window's, which outlives the surface
        // and the context (see the fields' order).
        let (context, surface) = unsafe {
            let context = display
                .create_context(
                    &config,
                    &context_attrs(ContextApi::OpenGl(Some(Version::new(3, 3)))),
                )
                .or_else(|_| {
                    display.create_context(
                        &config,
                        &context_attrs(ContextApi::Gles(Some(Version::new(3, 0)))),
                    )
                })
                .context("OpenGL 3.3 or ES 3.0")?;
            let surface = display
                .create_window_surface(&config, &surface_attrs)
                .context("drawing in the window")?;
            (context, surface)
        };
        let context = context.make_current(&surface).context("starting to draw")?;
        // On Wayland winit already waits for the compositor before the
        // next frame, and waiting here too would hang while the window is
        // hidden. Elsewhere: vsync.
        let paced = if matches!(handle, RawWindowHandle::Wayland(_)) {
            let _ = surface.set_swap_interval(&context, SwapInterval::DontWait);
            true
        } else {
            match surface.set_swap_interval(&context, SwapInterval::Wait(NonZeroU32::MIN)) {
                Ok(()) => true,
                Err(e) => {
                    tracing::info!("no vsync: {e}");
                    false
                }
            }
        };

        // SAFETY: the context is current on this thread, and stays so.
        let gl = unsafe {
            glow::Context::from_loader_function(|name| {
                CString::new(name).map_or(std::ptr::null(), |n| display.get_proc_address(&n))
            })
        };
        let renderer = unsafe { gl.get_parameter_string(glow::RENDERER) };
        let emulated = ["llvmpipe", "softpipe", "swrast", "software"]
            .iter()
            .any(|s| renderer.to_lowercase().contains(s));
        if emulated && !force {
            bail!("OpenGL is emulated here ({renderer})");
        }
        let setup = unsafe { setup(&gl) }?;
        tracing::info!("drawing with the GPU: {renderer}");
        let painter = Painter {
            gl,
            program: setup.program,
            size_uniform: setup.size,
            buffer: setup.buffer,
            atlas: setup.atlas,
            glyphs: HashMap::new(),
            shelf: (0, 0, 0),
            images: HashMap::new(),
            batch: Vec::new(),
            bound: None,
            paced,
            size: (size.width, size.height),
            surface,
            context,
            _window: window.clone(),
        };
        Ok((window, painter))
    }

    pub fn draw(&mut self, c: &Canvas, fonts: &mut Fonts, window: &Window) -> Result<()> {
        let (w, h) = c.size();
        if self.size != (w, h)
            && let (Some(nw), Some(nh)) = (NonZeroU32::new(w), NonZeroU32::new(h))
        {
            self.surface.resize(&self.context, nw, nh);
            self.size = (w, h);
        }
        let [r, g, b, _] = premultiplied(c.background);
        // SAFETY: plain OpenGL calls on the current context, as below.
        unsafe {
            self.gl.viewport(0, 0, w as i32, h as i32);
            self.gl.clear_color(r, g, b, 1.0);
            self.gl.clear(glow::COLOR_BUFFER_BIT);
            self.gl.use_program(Some(self.program));
            self.gl
                .uniform_2_f32(self.size_uniform.as_ref(), w as f32, h as f32);
        }
        for cmd in &c.cmds {
            match cmd {
                Cmd::Fill(r, c) => self.push(*r, NONE, premultiplied(*c), NONE, [FILL, 0.0, 0.0]),
                Cmd::Round {
                    r,
                    radius,
                    stroke,
                    c,
                } => self.push(
                    r.inset(-1.0),
                    NONE,
                    premultiplied(*c),
                    *r,
                    [ROUND, *radius, *stroke],
                ),
                Cmd::Line { a, b, width, c } => {
                    let pad = width / 2.0 + 1.0;
                    let (x, y) = (a.0.min(b.0), a.1.min(b.1));
                    let (dx, dy) = ((a.0 - b.0).abs(), (a.1 - b.1).abs());
                    self.push(
                        Rect::new(x, y, dx, dy).inset(-pad),
                        NONE,
                        premultiplied(*c),
                        Rect::new(a.0, a.1, b.0, b.1),
                        [LINE, 0.0, *width],
                    );
                }
                Cmd::Image {
                    img,
                    r,
                    radius,
                    alpha,
                    clip,
                } => {
                    let tex = self.image(img)?;
                    self.bind(tex);
                    let uv = Rect::new(
                        (clip.x - r.x) / r.w,
                        (clip.y - r.y) / r.h,
                        clip.w / r.w,
                        clip.h / r.h,
                    );
                    self.push(
                        *clip,
                        uv,
                        [0.0, 0.0, 0.0, *alpha],
                        *r,
                        [IMAGE, *radius, 0.0],
                    );
                }
                Cmd::Glyph { key, x, y, c, clip } => self.glyph(fonts, *key, (*x, *y), *c, clip),
            }
        }
        self.flush();
        self.forget_images();
        let error = unsafe { self.gl.get_error() };
        if error != glow::NO_ERROR {
            tracing::warn!("OpenGL error {error:#x}");
        }
        window.pre_present_notify();
        self.surface
            .swap_buffers(&self.context)
            .context("showing the frame")
    }

    fn push(&mut self, dst: Rect, uv: Rect, color: [f32; 4], shape: Rect, params: [f32; 3]) {
        for r in [dst, uv] {
            self.batch.extend([r.x, r.y, r.w, r.h]);
        }
        self.batch.extend(color);
        self.batch.extend([shape.x, shape.y, shape.w, shape.h]);
        self.batch.extend(params);
        self.batch.push(0.0);
    }

    /// Use this texture from here on.
    fn bind(&mut self, tex: glow::Texture) {
        if self.bound != Some(tex) {
            if self.bound.is_some() {
                self.flush();
            }
            self.bound = Some(tex);
        }
    }

    /// Draw what's waiting.
    fn flush(&mut self) {
        let n = self.batch.len() / FLOATS;
        if n > 0 {
            let bytes: Vec<u8> = self.batch.iter().flat_map(|f| f.to_ne_bytes()).collect();
            unsafe {
                self.gl
                    .bind_texture(glow::TEXTURE_2D, Some(self.bound.unwrap_or(self.atlas)));
                self.gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.buffer));
                self.gl
                    .buffer_data_u8_slice(glow::ARRAY_BUFFER, &bytes, glow::STREAM_DRAW);
                self.gl
                    .draw_arrays_instanced(glow::TRIANGLE_STRIP, 0, 4, n as i32);
            }
        }
        self.batch.clear();
        self.bound = None;
    }

    fn glyph(
        &mut self,
        fonts: &mut Fonts,
        key: CacheKey,
        (x, y): (i32, i32),
        c: Rgba,
        clip: &Rect,
    ) {
        let slot = match self.glyphs.get(&key) {
            Some(s) => *s,
            None => {
                let s = self.add_glyph(fonts, key);
                self.glyphs.insert(key, s);
                s
            }
        };
        let Some(s) = slot else { return };
        let full = Rect::new(
            (x + s.left) as f32,
            (y - s.top) as f32,
            s.w as f32,
            s.h as f32,
        );
        let r = full.intersect(clip);
        if r.w <= 0.0 || r.h <= 0.0 {
            return;
        }
        self.bind(self.atlas);
        let side = ATLAS as f32;
        let uv = Rect::new(
            (s.x as f32 + r.x - full.x) / side,
            (s.y as f32 + r.y - full.y) / side,
            r.w / side,
            r.h / side,
        );
        let kind = if s.color { IMAGE } else { MASK };
        self.push(r, uv, premultiplied(c), NONE, [kind, 0.0, 0.0]);
    }

    /// Draw a glyph into the atlas.
    fn add_glyph(&mut self, fonts: &mut Fonts, key: CacheKey) -> Option<Slot> {
        let img = fonts.glyph_once(key)?;
        let (w, h) = (img.placement.width as i32, img.placement.height as i32);
        if w == 0 || h == 0 || w >= ATLAS || h >= ATLAS {
            return None;
        }
        let color = match img.content {
            SwashContent::Mask => false,
            SwashContent::Color => true,
            SwashContent::SubpixelMask => return None,
        };
        let data: Vec<u8> = if color {
            img.data
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|&[r, g, b, a]| {
                    let p = |c: u8| ((c as u32 * a as u32 + 127) / 255) as u8;
                    [p(r), p(g), p(b), a]
                })
                .collect()
        } else {
            img.data.iter().flat_map(|&a| [a; 4]).collect()
        };

        let (mut x, mut y, mut row) = self.shelf;
        if x + w > ATLAS {
            (x, y, row) = (0, y + row + 1, 0);
        }
        if y + h > ATLAS {
            // Full: draw what uses it, then start over.
            self.flush();
            self.glyphs.clear();
            (x, y, row) = (0, 0, 0);
        }
        self.shelf = (x + w + 1, y, row.max(h));
        // SAFETY: `data` holds w × h pixels of 4 bytes.
        unsafe {
            self.gl.bind_texture(glow::TEXTURE_2D, Some(self.atlas));
            self.gl.tex_sub_image_2d(
                glow::TEXTURE_2D,
                0,
                x,
                y,
                w,
                h,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(Some(&data)),
            );
        }
        Some(Slot {
            x,
            y,
            w,
            h,
            left: img.placement.left,
            top: img.placement.top,
            color,
        })
    }

    fn image(&mut self, img: &Arc<Pixmap>) -> Result<glow::Texture> {
        let key = Arc::as_ptr(img) as usize;
        if let Some((_, tex)) = self.images.get(&key) {
            return Ok(*tex);
        }
        // SAFETY: a pixmap holds width × height pixels of 4 bytes.
        let tex = unsafe {
            let tex = texture(
                &self.gl,
                (img.width() as i32, img.height() as i32),
                Some(img.data()),
                (glow::LINEAR_MIPMAP_LINEAR, glow::LINEAR),
            )?;
            self.gl.generate_mipmap(glow::TEXTURE_2D);
            tex
        };
        self.images.insert(key, (Arc::downgrade(img), tex));
        Ok(tex)
    }

    /// Free the textures of images nobody has any more.
    fn forget_images(&mut self) {
        let gl = &self.gl;
        self.images.retain(|_, (img, tex)| {
            let alive = img.strong_count() > 0;
            if !alive {
                unsafe { gl.delete_texture(*tex) };
            }
            alive
        });
    }
}

const NONE: Rect = Rect::new(0.0, 0.0, 0.0, 0.0);

fn premultiplied(c: Rgba) -> [f32; 4] {
    let a = c.3 as f32 / 255.0;
    let p = |v: u8| v as f32 / 255.0 * a;
    [p(c.0), p(c.1), p(c.2), a]
}

struct Setup {
    program: glow::Program,
    size: Option<glow::UniformLocation>,
    buffer: glow::Buffer,
    atlas: glow::Texture,
}

/// The shader, the buffer and the glyph texture.
///
/// # Safety
/// `gl`'s context must be current.
unsafe fn setup(gl: &glow::Context) -> Result<Setup> {
    unsafe {
        let max = gl.get_parameter_i32(glow::MAX_TEXTURE_SIZE);
        if max < MAX_IMAGE {
            bail!("textures are limited to {max} pixels");
        }
        let header = if gl.version().is_embedded {
            "#version 300 es\nprecision highp float;\n"
        } else {
            "#version 330 core\n"
        };
        let program = gl.create_program().map_err(|e| anyhow!(e))?;
        for (kind, source) in [
            (glow::VERTEX_SHADER, VERTEX),
            (glow::FRAGMENT_SHADER, FRAGMENT),
        ] {
            let shader = gl.create_shader(kind).map_err(|e| anyhow!(e))?;
            gl.shader_source(shader, &format!("{header}{source}"));
            gl.compile_shader(shader);
            if !gl.get_shader_compile_status(shader) {
                bail!("shader: {}", gl.get_shader_info_log(shader));
            }
            gl.attach_shader(program, shader);
            // Freed with the program.
            gl.delete_shader(shader);
        }
        gl.link_program(program);
        if !gl.get_program_link_status(program) {
            bail!("shader: {}", gl.get_program_info_log(program));
        }

        // Stays bound: it's the only one.
        let array = gl.create_vertex_array().map_err(|e| anyhow!(e))?;
        gl.bind_vertex_array(Some(array));
        let buffer = gl.create_buffer().map_err(|e| anyhow!(e))?;
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(buffer));
        for i in 0..5 {
            gl.enable_vertex_attrib_array(i);
            gl.vertex_attrib_pointer_f32(
                i,
                4,
                glow::FLOAT,
                false,
                (FLOATS * 4) as i32,
                i as i32 * 16,
            );
            gl.vertex_attrib_divisor(i, 1);
        }
        gl.enable(glow::BLEND);
        gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
        let atlas = texture(gl, (ATLAS, ATLAS), None, (glow::NEAREST, glow::NEAREST))?;
        Ok(Setup {
            program,
            size: gl.get_uniform_location(program, "size"),
            buffer,
            atlas,
        })
    }
}

/// A new texture, left bound.
///
/// # Safety
/// `gl`'s context must be current, and `data` hold w × h pixels of 4 bytes.
unsafe fn texture(
    gl: &glow::Context,
    (w, h): (i32, i32),
    data: Option<&[u8]>,
    (min, mag): (u32, u32),
) -> Result<glow::Texture> {
    unsafe {
        let tex = gl.create_texture().map_err(|e| anyhow!(e))?;
        gl.bind_texture(glow::TEXTURE_2D, Some(tex));
        for (name, value) in [
            (glow::TEXTURE_MIN_FILTER, min),
            (glow::TEXTURE_MAG_FILTER, mag),
            (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
            (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
        ] {
            gl.tex_parameter_i32(glow::TEXTURE_2D, name, value as i32);
        }
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA8 as i32,
            w,
            h,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(data),
        );
        Ok(tex)
    }
}
