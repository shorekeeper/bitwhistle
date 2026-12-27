//! Renderer backend selection and dispatch.
//! Renderer is the only renderer type the application sees. It owns either the Vulkan or the OpenGL implementation, chosen once during construction from render.backend, and forwards every call. Both implementations take the same draw lists and texture calls, so nothing above this module depends on the choice.
//! Automatic selection constructs Vulkan first. When that fails, the reason is logged, OpenGL is constructed on the same window and the reason stays available through fallback_reason. An explicitly selected backend is constructed alone and its failure is returned.
//! The fallback covers construction only. A failure while frames are being rendered is returned to the caller, because textures already handed out belong to the failed implementation. VulkanRenderer::new releases its surface and instance when no device can be used, which leaves the window free for a pixel format. A failure after swapchain creation keeps Vulkan objects alive and the driver may then refuse the pixel format; the returned error carries both reasons.
//! The OpenGL implementation has no compute pipeline. submit_signal_spectrum reports that as an error, which the signal view treats as the instruction to analyse on the CPU.

use crate::config::settings::{PresentModeCfg, RenderBackend, RenderSettings};
use crate::core::{Error, Result};
use crate::platform::Window;

use super::gl::GlRenderer;
use super::{DrawList, RenderStats, TextureId, VulkanRenderer};

enum Backend {
    Vulkan(VulkanRenderer),
    OpenGl(GlRenderer),
}

/// Forwards one call to whichever implementation is present. Both arms receive the same expression, so the two method sets must agree in name and signature.
macro_rules! dispatch {
    ($backend:expr, $inner:ident => $call:expr) => {
        match $backend {
            Backend::Vulkan($inner) => $call,
            Backend::OpenGl($inner) => $call,
        }
    };
}

/// Constructs the Vulkan implementation unless BITWHISTLE_FAKE_VULKAN_FAILURE is set in the environment.
/// With the variable set to any value no Vulkan object is created and an error is returned, which exercises the automatic fallback and the explicit-backend failure path on a host whose Vulkan driver works.
fn create_vulkan(window: &Window, settings: &RenderSettings) -> Result<VulkanRenderer> {
    if std::env::var_os("BITWHISTLE_FAKE_VULKAN_FAILURE").is_some() {
        return Err(Error::vulkan(
            "simulated initialisation failure (BITWHISTLE_FAKE_VULKAN_FAILURE is set)",
        ));
    }
    VulkanRenderer::new(window, settings)
}

/// Owner of the active rendering implementation and of every texture created through it.
pub struct Renderer {
    backend: Backend,
    fallback: Option<String>,
}

impl Renderer {
    /// Constructs the configured implementation on the window, which must outlive the returned value.
    pub fn new(window: &Window, settings: &RenderSettings) -> Result<Renderer> {
        let (backend, fallback) = match settings.backend {
            RenderBackend::Vulkan => (Backend::Vulkan(create_vulkan(window, settings)?), None),
            RenderBackend::OpenGl => (Backend::OpenGl(GlRenderer::new(window, settings)?), None),
            RenderBackend::Auto => match create_vulkan(window, settings) {
                Ok(renderer) => (Backend::Vulkan(renderer), None),
                Err(vulkan) => {
                    crate::log_warn!("render", "Vulkan unavailable, trying OpenGL: {}", vulkan);
                    match GlRenderer::new(window, settings) {
                        Ok(renderer) => (
                            Backend::OpenGl(renderer),
                            Some(format!("OpenGL fallback active: {}", vulkan)),
                        ),
                        Err(opengl) => return Err(Error::platform(format!(
                            "no usable renderer; {}; {}", vulkan, opengl,
                        ))),
                    }
                }
            },
        };
        Ok(Renderer { backend, fallback })
    }

    /// Reason automatic selection left Vulkan, or None when the preferred or configured backend is active.
    pub fn fallback_reason(&self) -> Option<&str> {
        self.fallback.as_deref()
    }

    pub fn submit_signal_spectrum(&mut self, ticket: u64, samples: &[i16]) -> Result<bool> {
        match &mut self.backend {
            Backend::Vulkan(renderer) => renderer.submit_signal_spectrum(ticket, samples),
            Backend::OpenGl(_) => Err(Error::platform(
                "the OpenGL backend has no compute pipeline; spectrum analysis stays on the CPU",
            )),
        }
    }

    pub fn poll_signal_spectrum(&mut self) -> Result<Option<(u64, Vec<[f32; 257]>)>> {
        match &mut self.backend {
            Backend::Vulkan(renderer) => renderer.poll_signal_spectrum(),
            Backend::OpenGl(_) => Ok(None),
        }
    }

    pub fn device_name(&self) -> &str {
        dispatch!(&self.backend, renderer => renderer.device_name())
    }

    pub fn white_texture(&self) -> TextureId {
        dispatch!(&self.backend, renderer => renderer.white_texture())
    }

    pub fn surface_size(&self) -> (u32, u32) {
        dispatch!(&self.backend, renderer => renderer.surface_size())
    }

    pub fn set_vsync(&mut self, enabled: bool) {
        dispatch!(&mut self.backend, renderer => renderer.set_vsync(enabled))
    }

    pub fn set_present_mode(&mut self, mode: PresentModeCfg) {
        dispatch!(&mut self.backend, renderer => renderer.set_present_mode(mode))
    }

    pub fn active_present_mode(&self) -> &str {
        dispatch!(&self.backend, renderer => renderer.active_present_mode())
    }

    pub fn stats(&self) -> RenderStats {
        dispatch!(&self.backend, renderer => renderer.stats())
    }

    pub fn set_background_rgb(&mut self, rgb: u32) {
        dispatch!(&mut self.backend, renderer => renderer.set_background_rgb(rgb))
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        dispatch!(&mut self.backend, renderer => renderer.resize(width, height))
    }

    pub fn create_texture_rgba8(&mut self, width: u32, height: u32, data: &[u8], nearest: bool) -> Result<TextureId> {
        dispatch!(&mut self.backend, renderer => renderer.create_texture_rgba8(width, height, data, nearest))
    }

    pub fn create_texture_r8(&mut self, width: u32, height: u32, data: &[u8], nearest: bool) -> Result<TextureId> {
        dispatch!(&mut self.backend, renderer => renderer.create_texture_r8(width, height, data, nearest))
    }

    /// Schedules a tightly packed region copy that later draws observe. Vulkan records it into the next frame; OpenGL executes it at once.
    pub fn queue_texture_update(&mut self, texture: TextureId, x: u32, y: u32, width: u32, height: u32, data: &[u8]) -> Result<()> {
        dispatch!(&mut self.backend, renderer => renderer.queue_texture_update(texture, x, y, width, height, data))
    }

    /// Draws the base list, then the top list, and presents. Returns false when no frame was presented.
    pub fn render(&mut self, base: &DrawList, top: &DrawList) -> Result<bool> {
        dispatch!(&mut self.backend, renderer => renderer.render(base, top))
    }
}