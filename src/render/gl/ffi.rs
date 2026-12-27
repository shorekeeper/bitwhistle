//! WGL, GDI and OpenGL declarations for the fallback renderer.
//! opengl32.dll exports the context functions and the OpenGL 1.1 entry points; those are imported directly. Entry points introduced after 1.1 live in the installed driver and are resolved through wglGetProcAddress while a context is current. Functions keeps them for the lifetime of that context.
//! Every entry point uses the system calling convention. Object names and enumerants are u32, buffer sizes and offsets are pointer-sized signed integers, and GLboolean is one byte. Only declarations the renderer calls are retained.
//! The import makes opengl32.dll a load-time dependency of the executable. It is a Windows system library; the vendor driver behind it is loaded when a pixel format is selected, not at process start.

use std::ffi::{c_char, c_void};

use crate::core::{Error, Result};

pub type Hdc = *mut c_void;
pub type Hglrc = *mut c_void;

const PFD_DOUBLEBUFFER: u32 = 0x0001;
const PFD_DRAW_TO_WINDOW: u32 = 0x0004;
const PFD_SUPPORT_OPENGL: u32 = 0x0020;
const PFD_TYPE_RGBA: u8 = 0;
const PFD_MAIN_PLANE: u8 = 0;

pub const GL_TRIANGLES: u32 = 0x0004;
pub const GL_ONE: u32 = 1;
pub const GL_SRC_ALPHA: u32 = 0x0302;
pub const GL_ONE_MINUS_SRC_ALPHA: u32 = 0x0303;
pub const GL_BLEND: u32 = 0x0BE2;
pub const GL_SCISSOR_TEST: u32 = 0x0C11;
pub const GL_UNPACK_ALIGNMENT: u32 = 0x0CF5;
pub const GL_TEXTURE_2D: u32 = 0x0DE1;
pub const GL_UNSIGNED_BYTE: u32 = 0x1401;
pub const GL_UNSIGNED_INT: u32 = 0x1405;
pub const GL_FLOAT: u32 = 0x1406;
pub const GL_ALPHA: u32 = 0x1906;
pub const GL_RGBA: u32 = 0x1908;
pub const GL_RENDERER: u32 = 0x1F01;
pub const GL_VERSION: u32 = 0x1F02;
pub const GL_NEAREST: u32 = 0x2600;
pub const GL_LINEAR: u32 = 0x2601;
pub const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
pub const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
pub const GL_TEXTURE_WRAP_S: u32 = 0x2802;
pub const GL_TEXTURE_WRAP_T: u32 = 0x2803;
pub const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
pub const GL_ALPHA8: u32 = 0x803C;
pub const GL_RGBA8: u32 = 0x8058;
pub const GL_CLAMP_TO_EDGE: u32 = 0x812F;
pub const GL_STREAM_DRAW: u32 = 0x88E0;
pub const GL_ARRAY_BUFFER: u32 = 0x8892;
pub const GL_ELEMENT_ARRAY_BUFFER: u32 = 0x8893;
pub const GL_FRAGMENT_SHADER: u32 = 0x8B30;
pub const GL_VERTEX_SHADER: u32 = 0x8B31;
pub const GL_COMPILE_STATUS: u32 = 0x8B81;
pub const GL_LINK_STATUS: u32 = 0x8B82;

/// PIXELFORMATDESCRIPTOR, forty bytes. Runs of single-byte fields the renderer leaves at nought are folded into arrays: colour_layout holds the red, green and blue bit counts and shifts, accumulation holds the five accumulation counts.
#[repr(C)]
pub struct PixelFormatDescriptor {
    pub size: u16,
    pub version: u16,
    pub flags: u32,
    pub pixel_type: u8,
    pub colour_bits: u8,
    pub colour_layout: [u8; 6],
    pub alpha_bits: u8,
    pub alpha_shift: u8,
    pub accumulation: [u8; 5],
    pub depth_bits: u8,
    pub stencil_bits: u8,
    pub auxiliary_buffers: u8,
    pub layer_type: u8,
    pub reserved: u8,
    pub layer_mask: u32,
    pub visible_mask: u32,
    pub damage_mask: u32,
}

impl PixelFormatDescriptor {
    /// Request for a double-buffered RGBA window format without depth, stencil or destination alpha. The interface is drawn in painter order and blends with source alpha only.
    pub fn window() -> PixelFormatDescriptor {
        PixelFormatDescriptor {
            size: std::mem::size_of::<PixelFormatDescriptor>() as u16,
            version: 1,
            flags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
            pixel_type: PFD_TYPE_RGBA,
            colour_bits: 32,
            colour_layout: [0; 6],
            alpha_bits: 0,
            alpha_shift: 0,
            accumulation: [0; 5],
            depth_bits: 0,
            stencil_bits: 0,
            auxiliary_buffers: 0,
            layer_type: PFD_MAIN_PLANE,
            reserved: 0,
            layer_mask: 0,
            visible_mask: 0,
            damage_mask: 0,
        }
    }
}

#[link(name = "user32.dll", kind = "raw-dylib", modifiers = "+verbatim")]
extern "system" {
    pub fn GetDC(hwnd: *mut c_void) -> Hdc;
    pub fn ReleaseDC(hwnd: *mut c_void, dc: Hdc) -> i32;
}

#[link(name = "gdi32.dll", kind = "raw-dylib", modifiers = "+verbatim")]
extern "system" {
    pub fn ChoosePixelFormat(dc: Hdc, descriptor: *const PixelFormatDescriptor) -> i32;
    pub fn SetPixelFormat(dc: Hdc, format: i32, descriptor: *const PixelFormatDescriptor) -> i32;
    pub fn SwapBuffers(dc: Hdc) -> i32;
}

#[link(name = "opengl32.dll", kind = "raw-dylib", modifiers = "+verbatim")]
extern "system" {
    pub fn wglCreateContext(dc: Hdc) -> Hglrc;
    pub fn wglDeleteContext(context: Hglrc) -> i32;
    pub fn wglMakeCurrent(dc: Hdc, context: Hglrc) -> i32;
    fn wglGetProcAddress(name: *const c_char) -> *const c_void;

    pub fn glGetString(name: u32) -> *const u8;
    pub fn glGetError() -> u32;
    pub fn glEnable(capability: u32);
    pub fn glDisable(capability: u32);
    pub fn glViewport(x: i32, y: i32, width: i32, height: i32);
    pub fn glScissor(x: i32, y: i32, width: i32, height: i32);
    pub fn glClearColor(red: f32, green: f32, blue: f32, alpha: f32);
    pub fn glClear(mask: u32);
    pub fn glPixelStorei(name: u32, value: i32);
    pub fn glGenTextures(count: i32, names: *mut u32);
    pub fn glBindTexture(target: u32, name: u32);
    pub fn glTexParameteri(target: u32, name: u32, value: i32);
    pub fn glTexImage2D(
        target: u32, level: i32, internal_format: i32, width: i32, height: i32,
        border: i32, format: u32, kind: u32, pixels: *const c_void,
    );
    pub fn glTexSubImage2D(
        target: u32, level: i32, x: i32, y: i32, width: i32, height: i32,
        format: u32, kind: u32, pixels: *const c_void,
    );
    pub fn glDrawElements(mode: u32, count: i32, kind: u32, indices: *const c_void);
}

/// Looks up one driver entry point by its NUL-terminated name. A missing name is null by contract; drivers have also returned 1, 2, 3 and -1, so all five values count as absent.
unsafe fn resolve(name: &str) -> *const c_void {
    let raw = wglGetProcAddress(name.as_ptr() as *const c_char);
    if raw as usize <= 3 || raw as usize == usize::MAX {
        std::ptr::null()
    } else {
        raw
    }
}

/// Resolves a required entry point into the function pointer type of the field it initialises.
macro_rules! load {
    ($name:literal) => {{
        let raw = resolve(concat!($name, "\0"));
        if raw.is_null() {
            return Err(Error::platform(concat!("OpenGL entry point ", $name, " is missing")));
        }
        std::mem::transmute(raw)
    }};
}

/// Driver entry points of OpenGL 1.4 through 2.0 and the optional swap control extension.
pub struct Functions {
    pub blend_func_separate: unsafe extern "system" fn(u32, u32, u32, u32),
    pub gen_buffers: unsafe extern "system" fn(i32, *mut u32),
    pub bind_buffer: unsafe extern "system" fn(u32, u32),
    pub buffer_data: unsafe extern "system" fn(u32, isize, *const c_void, u32),
    pub buffer_sub_data: unsafe extern "system" fn(u32, isize, isize, *const c_void),
    pub create_shader: unsafe extern "system" fn(u32) -> u32,
    pub shader_source: unsafe extern "system" fn(u32, i32, *const *const c_char, *const i32),
    pub compile_shader: unsafe extern "system" fn(u32),
    pub get_shader_iv: unsafe extern "system" fn(u32, u32, *mut i32),
    pub get_shader_info_log: unsafe extern "system" fn(u32, i32, *mut i32, *mut c_char),
    pub create_program: unsafe extern "system" fn() -> u32,
    pub attach_shader: unsafe extern "system" fn(u32, u32),
    pub bind_attrib_location: unsafe extern "system" fn(u32, u32, *const c_char),
    pub link_program: unsafe extern "system" fn(u32),
    pub get_program_iv: unsafe extern "system" fn(u32, u32, *mut i32),
    pub get_program_info_log: unsafe extern "system" fn(u32, i32, *mut i32, *mut c_char),
    pub use_program: unsafe extern "system" fn(u32),
    pub get_uniform_location: unsafe extern "system" fn(u32, *const c_char) -> i32,
    pub uniform_1i: unsafe extern "system" fn(i32, i32),
    pub uniform_1f: unsafe extern "system" fn(i32, f32),
    pub uniform_2f: unsafe extern "system" fn(i32, f32, f32),
    pub enable_vertex_attrib_array: unsafe extern "system" fn(u32),
    pub vertex_attrib_pointer: unsafe extern "system" fn(u32, i32, u32, u8, i32, *const c_void),
    /// wglSwapIntervalEXT. None when the driver lacks WGL_EXT_swap_control; the swap interval then stays at the driver default.
    pub swap_interval: Option<unsafe extern "system" fn(i32) -> i32>,
}

impl Functions {
    /// Resolves the table. A context must be current on the calling thread, and the pointers are valid only while that context exists.
    pub unsafe fn load() -> Result<Functions> {
        Ok(Functions {
            blend_func_separate: load!("glBlendFuncSeparate"),
            gen_buffers: load!("glGenBuffers"),
            bind_buffer: load!("glBindBuffer"),
            buffer_data: load!("glBufferData"),
            buffer_sub_data: load!("glBufferSubData"),
            create_shader: load!("glCreateShader"),
            shader_source: load!("glShaderSource"),
            compile_shader: load!("glCompileShader"),
            get_shader_iv: load!("glGetShaderiv"),
            get_shader_info_log: load!("glGetShaderInfoLog"),
            create_program: load!("glCreateProgram"),
            attach_shader: load!("glAttachShader"),
            bind_attrib_location: load!("glBindAttribLocation"),
            link_program: load!("glLinkProgram"),
            get_program_iv: load!("glGetProgramiv"),
            get_program_info_log: load!("glGetProgramInfoLog"),
            use_program: load!("glUseProgram"),
            get_uniform_location: load!("glGetUniformLocation"),
            uniform_1i: load!("glUniform1i"),
            uniform_1f: load!("glUniform1f"),
            uniform_2f: load!("glUniform2f"),
            enable_vertex_attrib_array: load!("glEnableVertexAttribArray"),
            vertex_attrib_pointer: load!("glVertexAttribPointer"),
            swap_interval: {
                let raw = resolve("wglSwapIntervalEXT\0");
                if raw.is_null() { None } else { Some(std::mem::transmute(raw)) }
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use std::mem::{offset_of, size_of};

    use super::*;

    #[test]
    fn pixel_format_descriptor_matches_the_windows_layout() {
        assert_eq!(size_of::<PixelFormatDescriptor>(), 40);
        assert_eq!(offset_of!(PixelFormatDescriptor, flags), 4);
        assert_eq!(offset_of!(PixelFormatDescriptor, pixel_type), 8);
        assert_eq!(offset_of!(PixelFormatDescriptor, alpha_bits), 16);
        assert_eq!(offset_of!(PixelFormatDescriptor, depth_bits), 23);
        assert_eq!(offset_of!(PixelFormatDescriptor, layer_type), 26);
        assert_eq!(offset_of!(PixelFormatDescriptor, layer_mask), 28);
        assert_eq!(PixelFormatDescriptor::window().size, 40);
    }
}