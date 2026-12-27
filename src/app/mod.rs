//! Native application lifetime and frame scheduling.
//! The window thread owns all Win32, GUI, font and Vulkan state. Codec work runs on a separate CPU thread and publishes immutable completed buffers.
//! Configuration is read beside the executable before native resources are constructed. Explicit save and normal window closure persist the current settings, including the last restored client dimensions.
//! Frame pacing measures the complete frame, including presentation waits. The software limiter sleeps only for its remaining budget. A minimized window pumps messages and worker completions only.

mod audio_view;
mod signal_view;
mod signal_spectrum;
mod exchange;
mod session_view;
mod conversation;
mod conversation_queue;
mod conversation_commands;
mod conversation_tags;
mod conversation_library;
mod jobs;
mod live;
mod app_journal;

mod scan;
mod scan_edit;
mod scan_map;
mod scan_gallery;
mod launch;
mod view;

use std::time::{Duration, Instant};

use crate::audio::Audio;
use crate::config::ConfigFile;
use crate::core::Result;
use crate::font::FontSystem;
use crate::gui::theme::Theme;
use crate::gui::{Frame, Ui};
use crate::platform::{Event, Window};
use crate::platform::desktop::{choose_file, FileKind};
use crate::render::{Color, DrawList, Rect, Renderer};

use jobs::Worker;
use view::{Diagnostics, FileAction, View};

pub fn run() -> Result<()> {
    let launch = launch::Launch::from_environment()?;
    if let Err(error) = crate::core::log::initialize(&launch.config_path) {
        crate::log_warn!("app", "session file unavailable: {}", error);
    }
    crate::log_info!(
        "app", "start pid={} configuration={} version={}",
        std::process::id(), launch.config_path.display(), env!("CARGO_PKG_VERSION"),
    );

    let mut config = ConfigFile::load(&launch.config_path)?;
    crate::platform::fatal::set_accent(config.settings.accent_rgb);
    crate::log_info!(
        "app", "configuration language={} profile={} RX={:?}/{:?} output_gain_db={:.1}",
        config.settings.language.code(), config.settings.profile.code(),
        config.settings.receiver.physical, config.settings.receiver.transport,
        config.settings.audio.output_gain_db,
    );
    if config.settings.terminal.id == 0 {
        config.settings.terminal.id = crate::terminal::new_id();
    }
    crate::i18n::initialize(config.settings.language)?;
    crate::log_info!(
        "dialog", "terminal id={:08X} callsign={} peer={:08X}",
        config.settings.terminal.id,
        config.settings.terminal.callsign,
        config.settings.terminal.peer,
    );

    let mut window = Window::new(
        &launch.title, config.settings.window.width, config.settings.window.height,
    )?;
    if config.settings.window.maximized {
        window.toggle_maximized();
    }

    // Declaration order makes renderer destruction precede window destruction. Font cache destruction releases CPU storage; textures belong to Renderer.
    let mut renderer = Renderer::new(&window, &config.settings.render)?;
    let mut fonts = FontSystem::new(
        &config.settings.font.ui_path,
        &config.settings.font.mono_path,
        config.settings.font.atlas_size,
        config.settings.font.gamma,
        &mut renderer,
    )?;
    let worker = Worker::new()?;
    let audio = Audio::new(config.settings.audio.backend)?;
    let mut view = View::new(&config.settings, &launch.config_path)?;
    view.set_caption(&launch.title);
    if let Some(reason) = renderer.fallback_reason() {
        view.set_render_note(reason);
    }
    let mut ui = Ui::new(Theme::dark(Color::hex(config.settings.accent_rgb)));

    let result = run_loop(
        &mut config, &mut window, &mut renderer, &mut fonts,
        &worker, &audio, &mut view, &mut ui,
    );

    let normal = window.normal_size();
    if normal.0 > 0 && normal.1 > 0 {
        config.settings.window.width = normal.0;
        config.settings.window.height = normal.1;
    }
    config.settings.window.maximized = window.is_maximized();

    // Frame and controller admission ends when the loop returns. Decoder and transfer workers release their retained sessions before Audio resets and closes its native streams.
    drop(ui);
    drop(view);
    drop(audio);
    drop(worker);

    // FontSystem owns CPU cache storage; its GPU texture belongs to Renderer. Renderer releases presentation and device resources while HWND is alive.
    drop(fonts);
    drop(renderer);
    drop(window);

    // Exit settings are written only after native playback has stopped. After a fatal runtime error the retained configuration file stays as it was.
    if result.is_ok() {
        if let Err(error) = config.save() {
            crate::log_error!("app", "configuration save failed: {}", error);
            crate::core::log::flush();
            return Err(error);
        }
    }
    crate::log_info!("app", "exit successful={}", result.is_ok());
    crate::core::log::flush();
    result
}

fn run_loop(
    config: &mut ConfigFile,
    window: &mut Window,
    renderer: &mut Renderer,
    fonts: &mut FontSystem,
    worker: &Worker,
    audio: &Audio,
    view: &mut View,
    ui: &mut Ui,
) -> Result<()> {
    let mut events = Vec::with_capacity(64);
    let mut base = DrawList::new();
    let mut top = DrawList::new();
    let epoch = Instant::now();
    let mut frame_ms = 0.0f32;
    let mut presented_fps = 0.0f32;
    let mut fps_started = Instant::now();
    let mut fps_frames = 0u32;

    while window.poll_events(&mut events) {
        let started = Instant::now();
        for event in &events {
            ui.on_event(event);
            if let Event::Resized { width, height } = *event {
                renderer.resize(width, height);
            }
        }
        view.poll(worker, audio, &config.settings)?;

        let size = window.client_size();
        renderer.resize(size.0, size.1);
        if size.0 == 0 || size.1 == 0 {
            std::thread::sleep(Duration::from_millis(16));
            continue;
        }

        let settings = &mut config.settings;
        if ui.language() != settings.language.code() {
            crate::i18n::set_language(settings.language);
            ui.set_catalog(crate::i18n::current());
            view.relocalize()?;
        }
        renderer.set_vsync(settings.render.vsync);
        renderer.set_present_mode(settings.render.present_mode);
        renderer.set_background_rgb(settings.render.background_rgb);
        ui.theme.apply(Color::hex(settings.accent_rgb), &settings.appearance);
        view.upload_images(renderer)?;

        let scale = window.dpi_scale() * settings.ui_scale;
        let viewport = Rect::new(0.0, 0.0, size.0 as f32, size.1 as f32);
        ui.starts_frame(
            viewport, scale,
            settings.ui_font_px * scale,
            (settings.ui_font_px + 1.0) * scale,
            epoch.elapsed().as_secs_f32(),
        );

        let device = renderer.device_name();
        let present = renderer.active_present_mode();
        let diagnostics = Diagnostics {
            device,
            present,
            surface: renderer.surface_size(),
            frame_ms,
            presented_fps,
            render: renderer.stats(),
        };
        let actions = {
            let mut frame = Frame::new(ui, fonts);
            view.build(
                &mut frame, settings, worker, audio, &diagnostics,
                window.is_maximized(), window.hwnd(),
            )
        };
        ui.ends_frame();

        let white = renderer.white_texture();
        base.begin(viewport.w, viewport.h, white);
        ui.draw_tree(fonts, &mut base);
        view.draw_data(ui, fonts, &mut base);
        base.end();

        top.begin(viewport.w, viewport.h, white);
        view.draw_overlays(ui, fonts, &mut top);
        ui.draw_top(fonts, &mut top);
        top.stroke_rect(
            viewport, 1.0,
            if ui.window_focused() { ui.theme.accent } else { ui.theme.border_strong },
        );
        top.end();

        fonts.flush(renderer)?;
        let presented = renderer.render(&base, &top)?;
        if presented {
            fps_frames = fps_frames.saturating_add(1);
        }
        if fps_started.elapsed() >= Duration::from_millis(500) {
            presented_fps = fps_frames as f32
                / fps_started.elapsed().as_secs_f32().max(0.001);
            fps_frames = 0;
            fps_started = Instant::now();
        }
        if !presented {
            // A one-millisecond sleep bounds the polling rate while GPU resources are unavailable.
            std::thread::sleep(Duration::from_millis(1));
        }
        window.set_cursor(ui.cursor());

        if actions.save {
            match config.save() {
                Ok(()) => {
                    view.notice = {
                        let __i18n_argument_0 = &(config.path().display());
                        crate::i18n::format("gui.f.f1434645ef8730dcd9b5", &[
                            format!("{}", __i18n_argument_0 ),
                        ])
                    };
                }
                Err(error) => view.notice = error.to_string(),
            }
        }

        if let Some(action) = actions.file {
            // The native dialog runs a modal message loop. Release GUI gesture state before entering it; file I/O starts only after selection.
            ui.release_pointer();
            let (save, kind, suggested) = match action {
                FileAction::OpenPayload => (false, FileKind::Text, ""),
                FileAction::OpenScanImage => (false, FileKind::Bitmap, ""),
                FileAction::SaveScanImage => (true, FileKind::Bitmap, "scan-partial.bmp"),
                FileAction::SaveScanSource => (true, FileKind::Bitmap, "scan-edited.bmp"),
                FileAction::SaveScanCollection => (true, FileKind::Bitmap, "scan-stored.bmp"),
                FileAction::SavePayload => (true, FileKind::Text, "message.txt"),
                FileAction::SaveDecoded => (true, FileKind::Text, "decoded.txt"),
                FileAction::SaveWave => (true, FileKind::Wave, "bitwhistle.wav"),
                FileAction::SaveSignalWave => (true, FileKind::Wave, "received-signal.wav"),
            };
            match choose_file(window.hwnd(), save, kind, suggested) {
                Ok(Some(path)) => {
                    if let Err(error) =
                        view.file_action(action, path, worker)
                    {
                        view.notice = error.to_string();
                    }
                }
                Ok(None) => {}
                Err(error) => view.notice = error.to_string(),
            }
        }

        if actions.minimize {
            ui.release_pointer();
            window.minimize();
        }
        if actions.toggle_maximized {
            ui.release_pointer();
            window.toggle_maximized();
        } else if actions.drag {
            ui.release_pointer();
            window.begin_drag();
        }
        if actions.close {
            ui.release_pointer();
            window.close();
        }

        let limit = config.settings.frame_limit;
        if limit > 0 {
            let budget = Duration::from_secs_f64(1.0 / limit as f64);
            if let Some(remaining) = budget.checked_sub(started.elapsed()) {
                std::thread::sleep(remaining);
            }
        }
        frame_ms = started.elapsed().as_secs_f32() * 1000.0;
    }
    Ok(())
}