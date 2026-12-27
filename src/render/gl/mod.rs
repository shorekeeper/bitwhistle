//! OpenGL 2.1 renderer for hosts without a usable Vulkan driver.
//! A legacy WGL context is created on the private device context of the window. Legacy creation needs no extension handshake and yields the highest compatibility version the driver offers. The renderer requires 2.1 and uses nothing newer: GLSL 1.20, vertex buffer objects and non-power-of-two textures. The Microsoft software implementation reports 1.1 and is refused with its version in the error.
//! The draw list contract matches the Vulkan path. Positions are framebuffer pixels with the origin at the top left. The vertex stage negates the vertical axis and the scissor box is mirrored, because OpenGL places both origins at the bottom left. Texture rows keep their upload order, so texture coordinates need no flip. Base and top layers share one vertex and one index buffer; the top layer binds byte offsets past the base ranges.
//! Single-channel textures use the ALPHA format and sample as (0, 0, 0, a). A uniform set at each texture bind replaces that colour with white, which reproduces the (1, 1, 1, r) view the Vulkan path gives glyph coverage.
//! Texture updates execute immediately: the context is current on the window thread and OpenGL orders the copy before later draws. Both buffers are respecified every frame, so the driver never waits for storage the previous frame still reads.
//! Presentation maps to the swap interval of WGL_EXT_swap_control when the driver exposes it. There is no compute path under this backend.
//! The context owns every texture, buffer and program, and deleting it releases them; no object is destroyed individually. All calls originate on the window thread, where the context stays current from construction to drop.

mod ffi;

use std::ffi::{c_char, c_void, CStr};
use std::mem::{offset_of, size_of};

use crate::config::settings::{PresentModeCfg, RenderSettings};
use crate::core::error::Category;
use crate::core::{Error, Result};
use crate::platform::win32::ffi::GetLastError;
use crate::platform::Window;
use crate::render::batch::{DrawList, Vertex};
use crate::render::memory::as_bytes;
use crate::render::texture::TextureId;
use crate::render::RenderStats;

use ffi::*;

/// Maps framebuffer pixels to clip space. The vertical axis is negated because clip space points up while draw list coordinates grow downwards.
const VERTEX_SOURCE: &str = "#version 120
uniform vec2 u_viewport;
attribute vec2 a_position;
attribute vec2 a_uv;
attribute vec4 a_color;
varying vec2 v_uv;
varying vec4 v_color;
void main() {
    vec2 ndc = a_position / u_viewport * 2.0 - 1.0;
    gl_Position = vec4(ndc.x, -ndc.y, 0.0, 1.0);
    v_uv = a_uv;
    v_color = a_color;
}
";

/// Multiplies the sampled texel by the vertex colour. u_coverage is one for single-channel textures and replaces their sampled colour with white, leaving alpha as coverage; it is nought for RGBA textures.
const FRAGMENT_SOURCE: &str = "#version 120
uniform sampler2D u_texture;
uniform float u_coverage;
varying vec2 v_uv;
varying vec4 v_color;
void main() {
    vec4 texel = texture2D(u_texture, v_uv);
    texel.rgb = mix(texel.rgb, vec3(1.0), u_coverage);
    gl_FragColor = texel * v_color;
}
";

fn last_error(operation: &str) -> Error {
    let code = unsafe { GetLastError() };
    Error::with_code(Category::Platform, format!("{} failed", operation), code as i64)
}

/// Reads and clears the OpenGL error flags and reports the first one.
/// Flags stay set until read, so one call covers every command since the previous call. The loop bound covers a driver that keeps reporting once its context is unusable.
fn check(operation: &str) -> Result<()> {
    let mut first = 0;
    for _ in 0..8 {
        let code = unsafe { glGetError() };
        if code == 0 {
            break;
        }
        if first == 0 {
            first = code;
        }
    }
    if first == 0 {
        Ok(())
    } else {
        Err(Error::platform(format!("{} raised OpenGL error 0x{:04X}", operation, first)))
    }
}

/// Copies a driver-owned, NUL-terminated string. A null result yields an empty string. A context must be current.
unsafe fn string(name: u32) -> String {
    let pointer = glGetString(name);
    if pointer.is_null() {
        String::new()
    } else {
        CStr::from_ptr(pointer as *const c_char).to_string_lossy().into_owned()
    }
}

/// Major and minor numbers at the start of a GL_VERSION string such as "4.6.0 NVIDIA 531.41".
fn version(text: &str) -> Option<(u32, u32)> {
    let mut numbers = text.split(|ch: char| !ch.is_ascii_digit());
    Some((numbers.next()?.parse().ok()?, numbers.next()?.parse().ok()?))
}

/// Trimmed text of a driver info log. written is the byte count the driver reported and is clamped to the buffer.
fn log_text(buffer: &[u8], written: i32) -> String {
    let length = (written.max(0) as usize).min(buffer.len());
    String::from_utf8_lossy(&buffer[..length]).trim().to_string()
}

/// Swap interval for a presentation preference. FIFO modes wait for one vertical blank. Mailbox and immediate do not wait, since WGL has no closer equivalent. Automatic selection follows the vsync flag.
fn swap_interval(mode: PresentModeCfg, vsync: bool) -> i32 {
    match mode {
        PresentModeCfg::Auto => i32::from(vsync),
        PresentModeCfg::Fifo | PresentModeCfg::FifoRelaxed => 1,
        PresentModeCfg::Mailbox | PresentModeCfg::Immediate => 0,
    }
}

/// Converts a top-left clip rectangle (x0, y0, x1, y1) into a scissor box (x, y, width, height) whose origin is the lower left corner. Returns None when no part of the rectangle lies inside the framebuffer.
fn scissor(clip: [i32; 4], width: i32, height: i32) -> Option<[i32; 4]> {
    let x = clip[0].clamp(0, width);
    let y = clip[1].clamp(0, height);
    let w = clip[2].min(width) - x;
    let h = clip[3].min(height) - y;
    (w > 0 && h > 0).then(|| [x, height - y - h, w, h])
}

/// Compiles one shader stage. The explicit source length makes a terminator unnecessary.
unsafe fn shader(gl: &Functions, kind: u32, source: &str) -> Result<u32> {
    let shader = (gl.create_shader)(kind);
    let (text, length) = (source.as_ptr() as *const c_char, source.len() as i32);
    (gl.shader_source)(shader, 1, &text, &length);
    (gl.compile_shader)(shader);

    let mut compiled = 0;
    (gl.get_shader_iv)(shader, GL_COMPILE_STATUS, &mut compiled);
    if compiled == 0 {
        let (mut log, mut written) = ([0u8; 512], 0i32);
        (gl.get_shader_info_log)(shader, log.len() as i32, &mut written, log.as_mut_ptr() as *mut c_char);
        return Err(Error::platform(format!(
            "OpenGL shader compilation failed: {}", log_text(&log, written),
        )));
    }
    Ok(shader)
}

/// Links the interface program, leaves it in use and returns the viewport and coverage uniform locations.
/// Attribute locations are fixed before linking, so vertex layout calls need no queries: nought is position, one is texture coordinates, two is colour. The sampler reads texture unit nought, which is the only unit used.
unsafe fn program(gl: &Functions) -> Result<(i32, i32)> {
    let program = (gl.create_program)();
    (gl.attach_shader)(program, shader(gl, GL_VERTEX_SHADER, VERTEX_SOURCE)?);
    (gl.attach_shader)(program, shader(gl, GL_FRAGMENT_SHADER, FRAGMENT_SOURCE)?);
    for (location, name) in ["a_position\0", "a_uv\0", "a_color\0"].iter().enumerate() {
        (gl.bind_attrib_location)(program, location as u32, name.as_ptr() as *const c_char);
    }
    (gl.link_program)(program);

    let mut linked = 0;
    (gl.get_program_iv)(program, GL_LINK_STATUS, &mut linked);
    if linked == 0 {
        let (mut log, mut written) = ([0u8; 512], 0i32);
        (gl.get_program_info_log)(program, log.len() as i32, &mut written, log.as_mut_ptr() as *mut c_char);
        return Err(Error::platform(format!(
            "OpenGL program link failed: {}", log_text(&log, written),
        )));
    }

    (gl.use_program)(program);
    (gl.uniform_1i)((gl.get_uniform_location)(program, "u_texture\0".as_ptr() as *const c_char), 0);
    Ok((
        (gl.get_uniform_location)(program, "u_viewport\0".as_ptr() as *const c_char),
        (gl.get_uniform_location)(program, "u_coverage\0".as_ptr() as *const c_char),
    ))
}

/// Device context and rendering context of one window, current on the constructing thread.
/// Drop detaches and deletes the rendering context, which releases every object created in it, then releases the device context. The window must outlive this value.
struct Context {
    hwnd: *mut c_void,
    dc: Hdc,
    handle: Hglrc,
}

impl Context {
    fn new(hwnd: *mut c_void) -> Result<Context> {
        unsafe {
            let dc = GetDC(hwnd);
            if dc.is_null() {
                return Err(Error::platform("GetDC returned no device context for the window"));
            }
            // From here Drop releases whatever has been acquired on every return path.
            let mut context = Context { hwnd, dc, handle: std::ptr::null_mut() };

            // A window accepts one pixel format for its lifetime. Selecting the same format again succeeds; a window that already carries another one is refused here.
            let descriptor = PixelFormatDescriptor::window();
            let format = ChoosePixelFormat(dc, &descriptor);
            if format == 0 || SetPixelFormat(dc, format, &descriptor) == 0 {
                return Err(last_error("OpenGL pixel format selection"));
            }

            context.handle = wglCreateContext(dc);
            if context.handle.is_null() || wglMakeCurrent(dc, context.handle) == 0 {
                return Err(last_error("OpenGL context creation"));
            }
            Ok(context)
        }
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        unsafe {
            wglMakeCurrent(std::ptr::null_mut(), std::ptr::null_mut());
            if !self.handle.is_null() {
                wglDeleteContext(self.handle);
            }
            ReleaseDC(self.hwnd, self.dc);
        }
    }
}

/// One texture object. format is GL_RGBA with four bytes per texel or GL_ALPHA with one.
#[derive(Clone, Copy)]
struct Texture {
    name: u32,
    width: u32,
    height: u32,
    format: u32,
}

impl Texture {
    fn bytes_per_texel(self) -> usize {
        if self.format == GL_ALPHA { 1 } else { 4 }
    }
}

/// OpenGL owner of the window framebuffer, the interface program and all textures.
pub struct GlRenderer {
    context: Context,
    gl: Functions,
    viewport_uniform: i32,
    coverage_uniform: i32,
    textures: Vec<Texture>,
    /// Texture count limit, taken from render.max_textures like the Vulkan descriptor pool.
    capacity: usize,
    white: TextureId,
    /// Client size in pixels; the window framebuffer follows it without recreation.
    size: (u32, u32),
    vsync: bool,
    present_mode: PresentModeCfg,
    /// Interval last requested from the driver; None before the first request.
    applied_interval: Option<i32>,
    present_label: String,
    clear_colour: [f32; 3],
    name: String,
    /// Texture copies executed since the last presented frame, reported through stats.
    uploads: u32,
    upload_bytes: u32,
    stats: RenderStats,
    /// True while SwapBuffers keeps failing, so a run of failures is logged once.
    swap_failed: bool,
}

impl GlRenderer {
    /// Creates the context on the window and brings it to the fixed drawing state.
    /// settings supplies the texture limit, the presentation preference and the clear colour; device selection and Vulkan allocation sizes do not apply. On failure the partially built context is released. The pixel format selected for the window stays in place either way.
    pub fn new(window: &Window, settings: &RenderSettings) -> Result<GlRenderer> {
        let context = Context::new(window.hwnd())?;

        let (version_text, device) = unsafe { (string(GL_VERSION), string(GL_RENDERER)) };
        let Some((major, minor)) = version(&version_text).filter(|found| *found >= (2, 1)) else {
            return Err(Error::platform(format!(
                "OpenGL 2.1 is required; the driver reports '{}' ({})", version_text, device,
            )));
        };

        let gl = unsafe { Functions::load()? };
        let (viewport_uniform, coverage_uniform) = unsafe { program(&gl)? };
        unsafe {
            // Both buffers stay bound for the context lifetime; attribute pointers and draws refer to them implicitly.
            let mut buffers = [0u32; 2];
            (gl.gen_buffers)(2, buffers.as_mut_ptr());
            (gl.bind_buffer)(GL_ARRAY_BUFFER, buffers[0]);
            (gl.bind_buffer)(GL_ELEMENT_ARRAY_BUFFER, buffers[1]);
            for location in 0..3 {
                (gl.enable_vertex_attrib_array)(location);
            }

            // Straight alpha over an opaque target, the same factors as the Vulkan pipeline.
            glEnable(GL_BLEND);
            (gl.blend_func_separate)(GL_SRC_ALPHA, GL_ONE_MINUS_SRC_ALPHA, GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
            // Texture rows are tightly packed. The default row alignment of four bytes would skew single-channel widths that are not multiples of four.
            glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
        }

        let mut renderer = GlRenderer {
            context,
            gl,
            viewport_uniform,
            coverage_uniform,
            textures: Vec::new(),
            capacity: settings.max_textures.max(1) as usize,
            white: TextureId::INVALID,
            size: window.client_size(),
            vsync: settings.vsync,
            present_mode: settings.present_mode,
            applied_interval: None,
            present_label: String::new(),
            clear_colour: [0.0; 3],
            name: format!("{} (OpenGL {}.{})", device, major, minor),
            uploads: 0,
            upload_bytes: 0,
            stats: RenderStats::default(),
            swap_failed: false,
        };
        renderer.set_background_rgb(settings.background_rgb);
        renderer.white = renderer.create_texture_rgba8(1, 1, &[255; 4], true)?;
        renderer.apply_swap_interval();
        check("OpenGL setup")?;

        crate::log_info!(
            "render", "OpenGL ready: {} version '{}' present {}",
            device, version_text, renderer.present_label,
        );
        Ok(renderer)
    }

    pub fn device_name(&self) -> &str {
        &self.name
    }

    pub fn white_texture(&self) -> TextureId {
        self.white
    }

    pub fn surface_size(&self) -> (u32, u32) {
        self.size
    }

    pub fn set_vsync(&mut self, enabled: bool) {
        self.vsync = enabled;
        self.apply_swap_interval();
    }

    pub fn set_present_mode(&mut self, mode: PresentModeCfg) {
        self.present_mode = mode;
        self.apply_swap_interval();
    }

    pub fn active_present_mode(&self) -> &str {
        &self.present_label
    }

    pub fn stats(&self) -> RenderStats {
        self.stats
    }

    /// Stores the clear colour as written. The window framebuffer applies no transfer curve, so the value reaches the display as it does through a UNORM swapchain.
    pub fn set_background_rgb(&mut self, rgb: u32) {
        self.clear_colour = [
            ((rgb >> 16) & 0xFF) as f32 / 255.0,
            ((rgb >> 8) & 0xFF) as f32 / 255.0,
            (rgb & 0xFF) as f32 / 255.0,
        ];
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        self.size = (width, height);
    }

    /// Hands the wanted swap interval to the driver when it differs from the last request. Callers repeat the preference every frame, so an unchanged value returns at once.
    fn apply_swap_interval(&mut self) {
        let wanted = swap_interval(self.present_mode, self.vsync);
        if self.applied_interval == Some(wanted) {
            return;
        }
        self.applied_interval = Some(wanted);
        self.present_label = match self.gl.swap_interval {
            Some(set) if unsafe { set(wanted) } != 0 => format!("swap interval {}", wanted),
            _ => "driver default".to_string(),
        };
    }

    pub fn create_texture_rgba8(&mut self, width: u32, height: u32, data: &[u8], nearest: bool) -> Result<TextureId> {
        self.create(width, height, GL_RGBA, data, nearest)
    }

    pub fn create_texture_r8(&mut self, width: u32, height: u32, data: &[u8], nearest: bool) -> Result<TextureId> {
        self.create(width, height, GL_ALPHA, data, nearest)
    }

    /// Allocates one texture without mipmaps and uploads tightly packed rows, first row at v = 0.
    /// An empty slice allocates storage with undefined contents for later updates. A size the driver refuses surfaces as an OpenGL error from this call.
    fn create(&mut self, width: u32, height: u32, format: u32, data: &[u8], nearest: bool) -> Result<TextureId> {
        if width == 0 || height == 0 {
            return Err(Error::platform("OpenGL texture extent is empty"));
        }
        if self.textures.len() >= self.capacity {
            return Err(Error::platform("texture limit render.max_textures is exhausted"));
        }
        let mut texture = Texture { name: 0, width, height, format };
        let expected = width as usize * height as usize * texture.bytes_per_texel();
        if !data.is_empty() && data.len() < expected {
            return Err(Error::platform("texture data is shorter than its extent"));
        }

        let filter: u32 = if nearest { GL_NEAREST } else { GL_LINEAR };
        let internal: u32 = if format == GL_ALPHA { GL_ALPHA8 } else { GL_RGBA8 };
        let pixels = if data.is_empty() { std::ptr::null() } else { data.as_ptr() as *const c_void };
        unsafe {
            glGenTextures(1, &mut texture.name);
            glBindTexture(GL_TEXTURE_2D, texture.name);
            // The default minification filter expects mipmaps and would leave the texture incomplete.
            for (parameter, value) in [
                (GL_TEXTURE_MIN_FILTER, filter), (GL_TEXTURE_MAG_FILTER, filter),
                (GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE), (GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE),
            ] {
                glTexParameteri(GL_TEXTURE_2D, parameter, value as i32);
            }
            glTexImage2D(
                GL_TEXTURE_2D, 0, internal as i32, width as i32, height as i32,
                0, format, GL_UNSIGNED_BYTE, pixels,
            );
        }
        check("OpenGL texture creation")?;

        self.textures.push(texture);
        Ok(TextureId(self.textures.len() as u32 - 1))
    }

    /// Copies a tightly packed region into a texture at once. Coordinates are texels from the first uploaded row; data holds width * height texels in the texture format.
    pub fn queue_texture_update(&mut self, texture: TextureId, x: u32, y: u32, width: u32, height: u32, data: &[u8]) -> Result<()> {
        if width == 0 || height == 0 {
            return Ok(());
        }
        let target = *self.textures.get(texture.0 as usize)
            .ok_or_else(|| Error::platform("texture update names an unknown texture"))?;
        if x.checked_add(width).map_or(true, |end| end > target.width)
            || y.checked_add(height).map_or(true, |end| end > target.height)
        {
            return Err(Error::platform("texture update leaves the image"));
        }
        let bytes = width as usize * height as usize * target.bytes_per_texel();
        if data.len() < bytes {
            return Err(Error::platform("texture update data is too short"));
        }

        unsafe {
            glBindTexture(GL_TEXTURE_2D, target.name);
            glTexSubImage2D(
                GL_TEXTURE_2D, 0, x as i32, y as i32, width as i32, height as i32,
                target.format, GL_UNSIGNED_BYTE, data.as_ptr() as *const c_void,
            );
        }
        self.uploads = self.uploads.saturating_add(1);
        self.upload_bytes = self.upload_bytes.saturating_add(bytes as u32);
        Ok(())
    }

    /// Clears, draws the base list and then the top list, and swaps buffers.
    /// Returns false without drawing while the client area is empty, and false after drawing when the swap is refused. An OpenGL error raised by the frame is returned.
    pub fn render(&mut self, base: &DrawList, top: &DrawList) -> Result<bool> {
        let (width, height) = self.size;
        if width == 0 || height == 0 {
            return Ok(false);
        }

        let (base_vertices, top_vertices) = (as_bytes(&base.vertices), as_bytes(&top.vertices));
        let (base_indices, top_indices) = (as_bytes(&base.indices), as_bytes(&top.indices));
        unsafe {
            // The scissor box of the previous frame would otherwise restrict the clear.
            glDisable(GL_SCISSOR_TEST);
            glViewport(0, 0, width as i32, height as i32);
            glClearColor(self.clear_colour[0], self.clear_colour[1], self.clear_colour[2], 1.0);
            glClear(GL_COLOR_BUFFER_BIT);

            self.upload(GL_ARRAY_BUFFER, base_vertices, top_vertices);
            self.upload(GL_ELEMENT_ARRAY_BUFFER, base_indices, top_indices);
            (self.gl.uniform_2f)(self.viewport_uniform, width as f32, height as f32);

            glEnable(GL_SCISSOR_TEST);
            self.draw(base, 0, 0);
            self.draw(top, base_vertices.len(), base_indices.len());
        }
        check("OpenGL frame")?;

        // A refused swap counts as a frame that was not presented. It is logged at the transition only, so a display that stays unavailable does not flood the log.
        if unsafe { SwapBuffers(self.context.dc) } == 0 {
            if !self.swap_failed {
                crate::log_warn!("render", "{}", last_error("SwapBuffers"));
                self.swap_failed = true;
            }
            return Ok(false);
        }
        self.swap_failed = false;

        self.stats = RenderStats {
            draw_calls: (base.commands.len() + top.commands.len()) as u32,
            vertices: (base.vertices.len() + top.vertices.len()) as u32,
            uploads: self.uploads,
            upload_bytes: self.upload_bytes,
        };
        (self.uploads, self.upload_bytes) = (0, 0);
        Ok(true)
    }

    /// Replaces the storage of a bound buffer with two consecutive byte ranges.
    /// The null data pointer allocates fresh storage first, so the driver does not wait for draws that still read the previous contents.
    unsafe fn upload(&self, target: u32, first: &[u8], second: &[u8]) {
        (self.gl.buffer_data)(target, (first.len() + second.len()) as isize, std::ptr::null(), GL_STREAM_DRAW);
        if !first.is_empty() {
            (self.gl.buffer_sub_data)(target, 0, first.len() as isize, first.as_ptr() as *const c_void);
        }
        if !second.is_empty() {
            (self.gl.buffer_sub_data)(target, first.len() as isize, second.len() as isize, second.as_ptr() as *const c_void);
        }
    }

    /// Draws one list whose vertices and indices begin at the given byte offsets of the shared buffers.
    /// Indices stay relative to the list's own vertex range because the attribute pointers carry the vertex offset. An unknown texture identifier draws with the white texture.
    unsafe fn draw(&self, list: &DrawList, vertex_offset: usize, index_offset: usize) {
        if list.indices.is_empty() {
            return;
        }
        let stride = size_of::<Vertex>() as i32;
        let attribute = |offset: usize| (vertex_offset + offset) as *const c_void;
        (self.gl.vertex_attrib_pointer)(0, 2, GL_FLOAT, 0, stride, attribute(offset_of!(Vertex, pos)));
        (self.gl.vertex_attrib_pointer)(1, 2, GL_FLOAT, 0, stride, attribute(offset_of!(Vertex, uv)));
        (self.gl.vertex_attrib_pointer)(2, 4, GL_UNSIGNED_BYTE, 1, stride, attribute(offset_of!(Vertex, color)));

        let (width, height) = (self.size.0 as i32, self.size.1 as i32);
        let mut bound = TextureId::INVALID;
        for command in &list.commands {
            if command.index_count == 0 {
                continue;
            }
            let Some([x, y, w, h]) = scissor(command.clip, width, height) else {
                continue;
            };
            glScissor(x, y, w, h);

            if command.texture != bound {
                let texture = self.textures.get(command.texture.0 as usize)
                    .unwrap_or(&self.textures[self.white.0 as usize]);
                glBindTexture(GL_TEXTURE_2D, texture.name);
                (self.gl.uniform_1f)(self.coverage_uniform, if texture.format == GL_ALPHA { 1.0 } else { 0.0 });
                bound = command.texture;
            }

            let first = index_offset + command.index_offset as usize * size_of::<u32>();
            glDrawElements(GL_TRIANGLES, command.index_count as i32, GL_UNSIGNED_INT, first as *const c_void);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_strings_yield_their_leading_numbers() {
        assert_eq!(version("4.6.0 NVIDIA 531.41"), Some((4, 6)));
        assert_eq!(version("2.1"), Some((2, 1)));
        assert_eq!(version("1.1.0"), Some((1, 1)));
        assert_eq!(version("OpenGL ES 3.0"), None);
        assert_eq!(version(""), None);
        assert!(version("1.1.0").unwrap() < (2, 1));
        assert!(version("3.0 Mesa").unwrap() >= (2, 1));
    }

    #[test]
    fn scissor_boxes_are_mirrored_and_clipped_to_the_framebuffer() {
        assert_eq!(scissor([10, 20, 110, 70], 200, 100), Some([10, 30, 100, 50]));
        assert_eq!(scissor([-5, -5, 10, 10], 200, 100), Some([0, 90, 10, 10]));
        assert_eq!(scissor([0, 0, 200, 100], 200, 100), Some([0, 0, 200, 100]));
        assert_eq!(scissor([50, 50, 50, 60], 200, 100), None);
        assert_eq!(scissor([300, 0, 400, 10], 200, 100), None);
    }

    #[test]
    fn swap_interval_follows_the_presentation_preference() {
        assert_eq!(swap_interval(PresentModeCfg::Auto, true), 1);
        assert_eq!(swap_interval(PresentModeCfg::Auto, false), 0);
        assert_eq!(swap_interval(PresentModeCfg::Fifo, false), 1);
        assert_eq!(swap_interval(PresentModeCfg::FifoRelaxed, false), 1);
        assert_eq!(swap_interval(PresentModeCfg::Mailbox, true), 0);
        assert_eq!(swap_interval(PresentModeCfg::Immediate, true), 0);
    }

    #[test]
    fn info_log_length_is_clamped_to_the_buffer() {
        assert_eq!(log_text(b"error \0\0", 6), "error");
        assert_eq!(log_text(b"abc", 100), "abc");
        assert_eq!(log_text(b"abc", -1), "");
    }
}